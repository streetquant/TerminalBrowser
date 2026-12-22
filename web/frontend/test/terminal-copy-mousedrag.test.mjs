import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const source = readFileSync(new URL("../../crates/termdeck-web-server/assets/terminal-copy.js", import.meta.url), "utf8");

function fixture({mode = "any"} = {}) {
  class El {
    constructor(tag = "div") { this.tag = tag; this.listeners = new Map(); this.children = []; this.hidden = false; this.textContent = ""; this.value = ""; this.className = ""; this.dispatched = []; }
    addEventListener(type, fn, cap = false) { const k = `${type}:${!!cap}`; (this.listeners.get(k) || this.listeners.set(k, new Set()).get(k)).add(fn); }
    removeEventListener(type, fn, cap = false) { this.listeners.get(`${type}:${!!cap}`)?.delete(fn); }
    emit(type, extra = {}, cap = false) {
      const ev = {target: this, button: 0, buttons: 1, detail: 0, defaultPrevented: false, immediateStopped: false,
        preventDefault() { this.defaultPrevented = true; }, stopPropagation() {}, stopImmediatePropagation() { this.immediateStopped = true; }, ...extra};
      for (const fn of [...(this.listeners.get(`${type}:${!!cap}`) || [])]) { if (ev.immediateStopped && cap) break; fn(ev); }
      return ev;
    }
    dispatchEvent(ev) { this.dispatched.push(ev); return true; }
    append(...c) { this.children.push(...c); }
    remove() {}
    focus() {}
    select() {}
    closest() { return null; }
  }
  const window = new El("window");
  const document = new El("document");
  document.createElement = tag => new El(tag);
  document.cookie = "";
  window.isSecureContext = true;
  window.setTimeout = () => 1;
  window.clearTimeout = () => {};
  window.MouseEvent = class { constructor(type, init) { this.type = type; Object.assign(this, init); } };
  const writes = [];
  const host = new El("div");
  const target = new El("canvas");
  const replays = [];
  target.dispatchEvent = ev => { target.dispatched.push(ev); replays.push(host.emit("mousedown", {...ev, target, preventDefault() {}}, true)); return true; };
  const screen = {getBoundingClientRect: () => ({left: 0, top: 0, width: 800, height: 240})};
  const selections = [];
  let selectedText = "";
  const lines = ["MOUSE_MODE_TOKEN_ABC".padEnd(80), "SECOND_LINE".padEnd(80)];
  let focusCalls = 0;
  const terminal = {
    cols: 80, rows: 24, modes: {mouseTrackingMode: mode},
    buffer: {active: {viewportY: 0}},
    element: {querySelector: () => screen},
    attachCustomKeyEventHandler() {},
    select(col, row, length) {
      selections.push({col, row, length});
      selectedText = lines.join("").slice(row * 80 + col, row * 80 + col + length).trimEnd();
    },
    clearSelection() { selectedText = ""; },
  };
  const api = {terminal, selection: () => selectedText, focus() { focusCalls += 1; }, paste() {}};
  const navigator = {platform: "Linux x86_64", userAgent: "X11", clipboard: {writeText(v) { writes.push(v); return Promise.resolve(); }}};
  vm.runInNewContext(source, {window, document, navigator, Uint8Array, Array, TextDecoder, atob});
  window.T1000TerminalCopy.install(host, api, {isController: () => true});
  const flush = async () => { for (let i = 0; i < 4; i += 1) await new Promise(r => setImmediate(r)); };
  return {host, window, target, replays, writes, selections, flush, get focusCalls() { return focusCalls; },
    notice: host.children[0]};
}

// Cells are 10x10 px: x/10 = col, y/10 = row.
const press = (f, x, y, extra = {}) => {
  f.host.emit("pointerdown", {clientX: x, clientY: y, target: f.target, ...extra});
  return f.host.emit("mousedown", {clientX: x, clientY: y, target: f.target, ...extra}, true);
};
const move = (f, x, y, extra = {}) => f.window.emit("mousemove", {clientX: x, clientY: y, target: f.target, ...extra}, true);
const release = (f, x, y, extra = {}) => f.window.emit("mouseup", {clientX: x, clientY: y, buttons: 0, target: f.target, ...extra}, true);

test("plain drag is held back from the app, selected and copied by TermDeck", async () => {
  const f = fixture();
  const down = press(f, 5, 5);
  assert.equal(down.immediateStopped, true, "press is not reported to the app");
  const m1 = move(f, 60, 5);
  assert.equal(m1.immediateStopped, true, "drag motion is not reported to the app");
  const up = release(f, 125, 5);
  assert.equal(up.immediateStopped, true, "release is not reported to the app");
  await f.flush();
  assert.deepEqual(f.writes, ["MOUSE_MODE_TO"]);
  assert.equal(f.selections.at(-1).length, 13);
  assert.equal(f.target.dispatched.length, 0, "no replayed click after a drag");
});

test("a click without movement replays press then lets the real release through", async () => {
  const f = fixture();
  const down = press(f, 5, 5, {detail: 1});
  assert.equal(down.immediateStopped, true);
  const small = move(f, 7, 6);
  assert.equal(small.immediateStopped, false, "tiny jitter is not a drag");
  const up = release(f, 7, 6);
  assert.equal(up.immediateStopped, false, "release continues to the app");
  assert.equal(f.target.dispatched.length, 1);
  const replay = f.target.dispatched[0];
  assert.deepEqual([replay.type, replay.button, replay.clientX, replay.clientY], ["mousedown", 0, 5, 5]);
  assert.deepEqual(f.selections, []);
  assert.deepEqual(f.writes, []);
});

test("reverse and multi-row drags are normalised", async () => {
  const f = fixture();
  press(f, 125, 15);
  move(f, 5, 5);
  release(f, 5, 5);
  await f.flush();
  assert.deepEqual(f.selections.at(-1), {col: 0, row: 0, length: 80 + 12 + 1});
});

test("the replayed press passes through the capture handler instead of being held again", () => {
  const f = fixture();
  press(f, 5, 5);
  release(f, 5, 5);
  assert.equal(f.replays.length, 1);
  assert.equal(f.replays[0].immediateStopped, false);
});

test("Shift, Alt and Ctrl drags and non-reporting terminals are left to xterm", async () => {
  const f = fixture();
  for (const extra of [{shiftKey: true}, {altKey: true}, {ctrlKey: true}]) {
    const down = press(f, 5, 5, extra);
    assert.equal(down.immediateStopped, false);
    assert.equal(move(f, 90, 5, extra).immediateStopped, false);
    assert.equal(release(f, 90, 5, extra).immediateStopped, false);
  }
  const plain = fixture({mode: "none"});
  assert.equal(press(plain, 5, 5).immediateStopped, false);
  assert.equal(move(plain, 90, 5).immediateStopped, false);
  assert.equal(release(plain, 90, 5).immediateStopped, false);
  await f.flush();
  assert.deepEqual(f.selections, []);
  assert.deepEqual(plain.selections, []);
});

test("click-only mouse reporting (vt200, plain tmux mouse) keeps forwarding press and release", () => {
  const f = fixture({mode: "vt200"});
  assert.equal(press(f, 5, 5).immediateStopped, false);
  assert.equal(move(f, 90, 5).immediateStopped, false);
  assert.equal(release(f, 90, 5).immediateStopped, false);
  assert.deepEqual(f.selections, []);
});

test("drag-tracking apps (1002) are owned like motion-tracking apps (1003)", async () => {
  const f = fixture({mode: "drag"});
  assert.equal(press(f, 5, 5).immediateStopped, true);
  move(f, 60, 5);
  release(f, 125, 5);
  await f.flush();
  assert.deepEqual(f.writes, ["MOUSE_MODE_TO"]);
});

test("a drag over blank cells says there is nothing to copy instead of a false success", async () => {
  const f = fixture();
  press(f, 5, 105);
  move(f, 300, 105);
  release(f, 300, 105);
  await f.flush();
  assert.deepEqual(f.writes, []);
  assert.equal(f.notice.children[0].textContent, "Nothing to copy in that selection");
});

test("a button released elsewhere before moving cancels the held press", () => {
  const f = fixture();
  press(f, 5, 5);
  const m = move(f, 60, 5, {buttons: 0});
  assert.equal(m.immediateStopped, false);
  assert.equal(release(f, 60, 5).immediateStopped, false);
  assert.deepEqual(f.target.dispatched, []);
});
