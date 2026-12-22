import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const sessionSource = readFileSync(new URL("../../crates/termdeck-web-server/assets/terminal-session.js", import.meta.url), "utf8");
const copySource = readFileSync(new URL("../../crates/termdeck-web-server/assets/terminal-copy.js", import.meta.url), "utf8");

function sessionFixture({mine = false, canonical = {cols: 160, rows: 38}} = {}) {
  let layout, onFocusIntent;
  const sockets = [];
  const focusArgs = [];
  let fitCalls = 0;
  const fitGridCalls = [];
  class Socket {
    static OPEN = 1; static CONNECTING = 0;
    constructor() { this.readyState = 0; this.bufferedAmount = 0; this.events = {}; this.sent = []; sockets.push(this); }
    addEventListener(n, f) { (this.events[n] ||= []).push(f); }
    emit(n, v) { for (const f of this.events[n] || []) f(v); }
    send(v) { this.sent.push(typeof v === "string" ? JSON.parse(v) : v); }
    close() { this.readyState = 3; }
  }
  class El {
    constructor(cls = "") { this.className = cls; this.dataset = {}; this.hidden = true; this.textContent = ""; this.listeners = new Map(); this.clientWidth = 900; this.clientHeight = 520; }
    addEventListener(t, fn, cap = false) { const k = `${t}:${!!cap}`; (this.listeners.get(k) || this.listeners.set(k, new Set()).get(k)).add(fn); }
    removeEventListener(t, fn, cap = false) { this.listeners.get(`${t}:${!!cap}`)?.delete(fn); }
    emit(t, extra = {}, cap = false) {
      const ev = {target: this, button: 0, pointerId: 1, pointerType: "mouse", clientX: 50, clientY: 50, ...extra};
      for (const fn of [...(this.listeners.get(`${t}:${!!cap}`) || [])]) fn(ev);
      return ev;
    }
    closest(sel) { return sel.split(",").map(s => s.trim()).some(s => s.startsWith(".") && this.className.split(/\s+/).includes(s.slice(1))) ? this : null; }
    setAttribute() {} contains() { return false; } append() {} before() {} remove() {} replaceChildren() {}
  }
  const host = new El("xterm-host"), status = new El(), overlay = new El();
  const window = new El("window");
  const api = {
    terminal: {rows: canonical.rows, blur() {}, resize() {}, refresh() {}},
    fit() { fitCalls += 1; return {cols: 111, rows: 22}; },
    dimensions() { return {cols: canonical.cols, rows: canonical.rows}; },
    fitGrid(cols, rows) { fitGridCalls.push({cols, rows}); return {cols, rows}; },
    reset() {}, write(_b, done) { done(); }, onData() {},
    focus(claimControl = true) { focusArgs.push(claimControl); if (claimControl) onFocusIntent?.(); },
    dispose() {}, activateWebgl() {},
  };
  Object.assign(window, {
    fetch: async () => ({ok: false, status: 404}),
    TermDeckTerminal: {createTerminal(_h, opts) { layout = opts.onLayoutChange; onFocusIntent = opts.onFocusIntent; return api; }},
    T1000UI: {preferences: () => ({})},
    T1000TerminalCopy: {install: () => () => {}},
    T1000TerminalScroll: {install: () => ({isWheelInput: () => false, dispose() {}})},
    setTimeout: () => 1, clearTimeout() {}, requestAnimationFrame: () => 1, cancelAnimationFrame() {},
    setInterval: () => 1, clearInterval() {}, navigator: {onLine: true}, location: {protocol: "http:", host: "fixture"},
  });
  const document = {createElement: () => new El(), visibilityState: "visible", hidden: false, body: new El(), addEventListener() {}, removeEventListener() {}, hasFocus: () => false};
  vm.runInNewContext(sessionSource, {window, document, WebSocket: Socket, ResizeObserver: class { observe() {} disconnect() {} }, Uint8Array, ArrayBuffer, TextEncoder, DataView, Map, Date, URLSearchParams});
  const mount = window.T1000TerminalSession.mount("fixture", "td-viewer", host, status, overlay, {
    appPath: s => s, isRecord: v => v && typeof v === "object", nonNegativeInteger: v => v, errorMessage: e => e.message,
  });
  const ws = sockets[0];
  ws.readyState = 1;
  ws.emit("open", {});
  ws.emit("message", {data: JSON.stringify({
    type: "ready", geometry: canonical,
    control: {schema: "termdeck.terminal-control.v1", mine, epoch: 1, next_sequence: 1},
  })});
  fitCalls = 0;
  fitGridCalls.length = 0;
  focusArgs.length = 0;
  ws.sent.length = 0;
  return {host, window, ws, mount, El, triggerLayout: () => layout(), get fitCalls() { return fitCalls; }, fitGridCalls, focusArgs};
}

test("viewer fitViewport preserves canonical alt-screen grid without calling fit()", () => {
  const f = sessionFixture({mine: false, canonical: {cols: 160, rows: 38}});
  f.triggerLayout();
  assert.equal(f.fitCalls, 0, "viewer layout update must never shrink xterm via fit()");
  assert.deepEqual(f.fitGridCalls, [{cols: 160, rows: 38}]);
  assert.deepEqual(f.ws.sent, []);
  f.mount.dispose();
});

test("viewer left-button drag focuses locally without claiming control; click claims on pointerup", () => {
  const f = sessionFixture({mine: false});
  f.host.emit("pointerdown", {button: 0, pointerId: 7, clientX: 100, clientY: 200});
  f.window.emit("pointermove", {button: 0, pointerId: 7, clientX: 100, clientY: 120}, true);
  f.window.emit("pointerup", {button: 0, pointerId: 7, clientX: 100, clientY: 120}, true);
  assert.deepEqual(f.focusArgs, [false], "drag only focuses locally");
  assert.deepEqual(f.ws.sent, [], "drag must not send focus or resize frames");

  f.host.emit("pointerdown", {button: 0, pointerId: 8, clientX: 100, clientY: 200});
  f.window.emit("pointermove", {button: 0, pointerId: 8, clientX: 102, clientY: 198}, true);
  f.window.emit("pointerup", {button: 0, pointerId: 8, clientX: 102, clientY: 198}, true);
  assert.deepEqual(f.focusArgs, [false, false, true], "non-drag click claims control on release");
  assert.deepEqual(f.ws.sent, [{type: "focus"}]);
  f.mount.dispose();
});

test("non-left button claims immediately while UI overlays never claim control", () => {
  const f = sessionFixture({mine: false});
  const notice = new f.El("terminal-copy-notice");
  f.host.emit("pointerdown", {button: 0, pointerId: 9, target: notice, clientX: 10, clientY: 10});
  f.window.emit("pointerup", {button: 0, pointerId: 9, target: notice, clientX: 10, clientY: 10}, true);
  assert.deepEqual(f.focusArgs, []);
  assert.deepEqual(f.ws.sent, []);

  f.host.emit("pointerdown", {button: 2, pointerId: 10, clientX: 20, clientY: 20});
  assert.deepEqual(f.focusArgs, [true]);
  assert.deepEqual(f.ws.sent, [{type: "focus"}]);
  f.mount.dispose();
});

function copyFixture() {
  class El {
    constructor(tag = "div") { this.tag = tag; this.listeners = new Map(); this.children = []; this.hidden = false; this.textContent = ""; this.value = ""; this.className = ""; this.dispatched = []; }
    addEventListener(t, fn, cap = false) { const k = `${t}:${!!cap}`; (this.listeners.get(k) || this.listeners.set(k, new Set()).get(k)).add(fn); }
    removeEventListener(t, fn, cap = false) { this.listeners.get(`${t}:${!!cap}`)?.delete(fn); }
    emit(t, extra = {}, cap = false) {
      const ev = {target: this, button: 0, buttons: 1, detail: 1, defaultPrevented: false, immediateStopped: false,
        preventDefault() { this.defaultPrevented = true; }, stopPropagation() {}, stopImmediatePropagation() { this.immediateStopped = true; }, ...extra};
      for (const fn of [...(this.listeners.get(`${t}:${!!cap}`) || [])]) { if (ev.immediateStopped && cap) break; fn(ev); }
      return ev;
    }
    dispatchEvent(ev) { this.dispatched.push(ev); return true; }
    append(...c) { this.children.push(...c); }
    remove() {} focus() {} select() {} closest() { return null; }
  }
  const window = new El("window"), document = new El("document"), host = new El("div"), target = new El("canvas");
  document.createElement = tag => new El(tag);
  document.cookie = "";
  window.isSecureContext = true;
  window.setTimeout = () => 1;
  window.clearTimeout = () => {};
  window.MouseEvent = class { constructor(type, init) { this.type = type; Object.assign(this, init); } };
  const writes = [], focusArgs = [];
  let clearCount = 0, selectedText = "";
  const lines = ["ROW_ZERO_TOKEN_12345".padEnd(80), "ROW_ONE_TOKEN_67890".padEnd(80)];
  const screen = {getBoundingClientRect: () => ({left: 0, top: 0, width: 800, height: 240})};
  const terminal = {
    cols: 80, rows: 24, modes: {mouseTrackingMode: "any"},
    buffer: {active: {viewportY: 0}},
    element: {querySelector: () => screen},
    attachCustomKeyEventHandler() {},
    select(col, row, length) { selectedText = lines.join("").slice(row * 80 + col, row * 80 + col + length).trimEnd(); },
    clearSelection() { clearCount += 1; selectedText = ""; },
  };
  const api = {terminal, selection: () => selectedText, focus(claim = true) { focusArgs.push(claim); }, paste() {}};
  const navigator = {platform: "Linux x86_64", userAgent: "X11", clipboard: {writeText(v) { writes.push(v); return Promise.resolve(); }}};
  vm.runInNewContext(copySource, {window, document, navigator, Uint8Array, Array, TextDecoder, atob});
  const dispose = window.T1000TerminalCopy.install(host, api, {isController: () => false});
  const flush = async () => { for (let i = 0; i < 4; i += 1) await new Promise(r => setImmediate(r)); };
  return {host, window, target, writes, focusArgs, flush, dispose, get clearCount() { return clearCount; }};
}

test("terminal-copy drag in mouse-any mode never claims control, clears stale selection on click, and copies on external release", async () => {
  const f = copyFixture();
  f.host.emit("pointerdown", {clientX: 155, clientY: 15, target: f.target});
  f.host.emit("mousedown", {clientX: 155, clientY: 15, target: f.target}, true);
  f.window.emit("mousemove", {clientX: 5, clientY: 5, target: f.target}, true);
  f.window.emit("mouseup", {clientX: 5, clientY: 5, buttons: 0, target: f.target}, true);
  await f.flush();
  assert.deepEqual(f.focusArgs, [false], "drag must only call focus(false)");
  assert.equal(f.writes.length, 1);
  assert.match(f.writes[0], /ROW_ZERO_TOKEN_12345/);

  // Double-click after a drag must clear stale selection, claim control, and not re-copy old text.
  f.host.emit("pointerdown", {clientX: 25, clientY: 5, detail: 2, target: f.target});
  f.host.emit("mousedown", {clientX: 25, clientY: 5, detail: 2, target: f.target}, true);
  f.window.emit("mouseup", {clientX: 25, clientY: 5, buttons: 0, detail: 2, target: f.target}, true);
  f.window.emit("mouseup", {clientX: 25, clientY: 5, buttons: 0, detail: 2, target: f.target}, false);
  await f.flush();
  assert.equal(f.clearCount, 1);
  assert.deepEqual(f.focusArgs, [false, false, true]);
  assert.equal(f.writes.length, 1, "double-click must not re-copy stale selection");

  // Dragging and releasing outside the browser (next mousemove sees buttons===0) still copies.
  f.host.emit("mousedown", {clientX: 155, clientY: 5, target: f.target}, true);
  f.window.emit("mousemove", {clientX: 5, clientY: 5, buttons: 1, target: f.target}, true);
  f.window.emit("mousemove", {clientX: 5, clientY: 5, buttons: 0, target: f.target}, true);
  await f.flush();
  assert.equal(f.writes.length, 2);
  f.dispose();
});
