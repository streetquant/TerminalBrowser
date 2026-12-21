import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const source = readFileSync(new URL("../../crates/termdeck-web-server/assets/terminal-copy.js", import.meta.url), "utf8");

function fixture({mode = "any"} = {}) {
  class El {
    constructor(tag = "div") { this.tag = tag; this.listeners = new Map(); this.children = []; this.hidden = false; this.textContent = ""; this.value = ""; this.className = ""; }
    addEventListener(type, fn, cap = false) { const k = `${type}:${!!cap}`; (this.listeners.get(k) || this.listeners.set(k, new Set()).get(k)).add(fn); }
    removeEventListener(type, fn, cap = false) { this.listeners.get(`${type}:${!!cap}`)?.delete(fn); }
    emit(type, extra = {}, cap = false) {
      const ev = {target: this, button: 0, buttons: 1, detail: 0, defaultPrevented: false, preventDefault() {}, stopPropagation() {}, stopImmediatePropagation() {}, ...extra};
      for (const fn of [...(this.listeners.get(`${type}:${!!cap}`) || [])]) fn(ev);
      return ev;
    }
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
  const timers = [];
  window.setTimeout = fn => { timers.push(fn); return timers.length; };
  window.clearTimeout = () => {};
  const writes = [];
  const host = new El("div");
  const screen = {getBoundingClientRect: () => ({left: 0, top: 0, width: 800, height: 240})};
  const selections = [];
  let selectedText = "";
  const lines = ["MOUSE_MODE_TOKEN_ABC".padEnd(80), "SECOND_LINE".padEnd(80)];
  const terminal = {
    cols: 80, rows: 24, modes: {mouseTrackingMode: mode},
    buffer: {active: {viewportY: 0}},
    element: {querySelector: () => screen},
    attachCustomKeyEventHandler() {},
    select(col, row, length) {
      selections.push({col, row, length});
      const flat = lines.join("");
      const begin = row * 80 + col;
      selectedText = flat.slice(begin, begin + length);
    },
    clearSelection() { selectedText = ""; },
  };
  const api = {terminal, selection: () => selectedText, focus() {}, paste() {}};
  const navigator = {platform: "Linux x86_64", userAgent: "X11", clipboard: {writeText(v) { writes.push(v); return Promise.resolve(); }}};
  vm.runInNewContext(source, {window, document, navigator, Uint8Array, Array, TextDecoder, atob});
  window.T1000TerminalCopy.install(host, api, {isController: () => true});
  const flush = async () => { while (timers.length) timers.shift()(); for (let i = 0; i < 4; i += 1) await new Promise(r => setImmediate(r)); };
  return {host, window, writes, selections, flush, terminal, clearByReport: () => { selectedText = ""; }};
}

// cell is 10x10 px: x/10 = col, y/10 = row.
const press = (f, x, y, extra = {}) => { f.host.emit("pointerdown", {clientX: x, clientY: y, ...extra}); f.host.emit("mousedown", {clientX: x, clientY: y, ...extra}, true); f.host.emit("mousedown", {clientX: x, clientY: y, ...extra}); };
const move = (f, x, y, extra = {}) => f.window.emit("mousemove", {clientX: x, clientY: y, ...extra}, true);
const release = (f, x, y, extra = {}) => f.window.emit("mouseup", {clientX: x, clientY: y, buttons: 0, ...extra});

test("plain drag in a mouse-reporting app selects the range and copies it on release", async () => {
  const f = fixture();
  press(f, 5, 5);
  move(f, 60, 5);
  f.clearByReport(); // the app's mouse report cleared xterm's selection
  await f.flush();
  release(f, 125, 5);
  await f.flush();
  assert.deepEqual(f.writes, ["MOUSE_MODE_TO"]);
  assert.equal(f.selections.at(-1).length, 13);
});

test("reverse and multi-row drags are normalised", async () => {
  const f = fixture();
  press(f, 125, 15);
  move(f, 5, 5);
  release(f, 5, 5);
  await f.flush();
  const last = f.selections.at(-1);
  assert.deepEqual(last, {col: 0, row: 0, length: 80 + 12 + 1});
});

test("a click without movement and Shift+drag never use the drag mirror", async () => {
  const f = fixture();
  press(f, 5, 5);
  move(f, 7, 6);
  release(f, 7, 6);
  press(f, 5, 5, {shiftKey: true});
  move(f, 90, 5, {shiftKey: true});
  release(f, 90, 5, {shiftKey: true});
  await f.flush();
  assert.deepEqual(f.selections, []);
  assert.deepEqual(f.writes, []);
});

test("without mouse reporting the drag mirror stays out of xterm's native selection", async () => {
  const f = fixture({mode: "none"});
  press(f, 5, 5);
  move(f, 90, 5);
  release(f, 90, 5);
  await f.flush();
  assert.deepEqual(f.selections, []);
});

test("releasing the button elsewhere before moving cancels the mirror", async () => {
  const f = fixture();
  press(f, 5, 5);
  move(f, 60, 5, {buttons: 0});
  release(f, 60, 5);
  await f.flush();
  assert.deepEqual(f.selections, []);
});
