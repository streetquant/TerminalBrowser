import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const copySource = readFileSync(new URL("../../crates/termdeck-web-server/assets/terminal-copy.js", import.meta.url), "utf8");
const scrollSource = readFileSync(new URL("../../crates/termdeck-web-server/assets/terminal-scroll.js", import.meta.url), "utf8");

function makeElClass() {
  return class El {
    constructor(tag = "div") {
      this.tag = tag;
      this.listeners = new Map();
      this.children = [];
      this.hidden = false;
      this.textContent = "";
      this.value = "";
      this.className = "";
      this.dataset = {};
      this.attributes = new Map();
      this.dispatched = [];
      this.parentElement = null;
      this.scrollHeight = 200;
      this.clientHeight = 200;
      this.scrollTop = 0;
    }
    addEventListener(t, fn, opt = false) {
      const cap = typeof opt === "object" ? Boolean(opt.capture) : Boolean(opt);
      const k = `${t}:${cap}`;
      (this.listeners.get(k) || this.listeners.set(k, new Set()).get(k)).add(fn);
    }
    removeEventListener(t, fn, opt = false) {
      const cap = typeof opt === "object" ? Boolean(opt.capture) : Boolean(opt);
      this.listeners.get(`${t}:${cap}`)?.delete(fn);
    }
    emit(t, extra = {}, cap = false) {
      const ev = {
        type: t, target: this, button: 0, buttons: 1, detail: 1, deltaY: 0, deltaX: 0, deltaMode: 1,
        defaultPrevented: false, immediateStopped: false, stopped: false, eventPhase: 2,
        preventDefault() { this.defaultPrevented = true; },
        stopPropagation() { this.stopped = true; },
        stopImmediatePropagation() { this.immediateStopped = true; },
        ...extra,
      };
      for (const fn of [...(this.listeners.get(`${t}:${Boolean(cap)}`) || [])]) {
        if (ev.immediateStopped && cap) break;
        fn(ev);
      }
      return ev;
    }
    dispatchEvent(ev) { this.dispatched.push(ev); return true; }
    setAttribute(k, v) { this.attributes.set(k, String(v)); }
    removeAttribute(k) { this.attributes.delete(k); }
    append(...c) { this.children.push(...c); }
    remove() {}
    focus() {}
    select() {}
    closest() { return null; }
  };
}

function copyScrollFixture({rows = 12, cols = 80, lines = null, controller = true} = {}) {
  const El = makeElClass();
  const window = new El("window");
  const document = new El("document");
  document.createElement = tag => new El(tag);
  document.cookie = "";
  window.isSecureContext = true;
  window.setTimeout = () => 1;
  window.clearTimeout = () => {};
  const intervals = new Map();
  let nextInterval = 1;
  window.setInterval = (fn, ms) => { const id = nextInterval++; intervals.set(id, {fn, ms}); return id; };
  window.clearInterval = id => intervals.delete(id);
  window.MouseEvent = class { constructor(type, init) { this.type = type; Object.assign(this, init); } };
  window.WheelEvent = class { constructor(type, init) { this.type = type; Object.assign(this, init); } };

  const host = new El("div");
  const screen = new El("div");
  screen.getBoundingClientRect = () => ({left: 0, top: 0, right: cols * 10, bottom: rows * 10, width: cols * 10, height: rows * 10});

  let screenLines = lines ? [...lines] : Array.from({length: rows}, (_, i) =>
    i === 0 ? "PINNED_HEADER_PROMPT"
      : i === rows - 1 ? "STATUS_FOOTER_BAR"
        : `ROW_${String(100 + i).padStart(4, "0")} transcript content`
  );

  let writeParsedCb = null;
  let resizeCb = null;
  let bufChangeCb = null;
  let keyHandler = null;
  let selectionRange = null;
  let selectedText = "";
  const writes = [];
  const wheelEventsOnScreen = [];

  screen.dispatchEvent = ev => {
    wheelEventsOnScreen.push(ev);
    // Simulate capture phase on host before xterm's wheel handler stops propagation and clears selection.
    host.emit("wheel", ev, true);
    selectionRange = null;
    selectedText = "";
    return true;
  };

  const terminal = {
    cols,
    rows,
    modes: {mouseTrackingMode: "any"},
    buffer: {
      active: {
        type: "alternate",
        viewportY: 0,
        getLine(idx) {
          const text = screenLines[idx] ?? "";
          return {translateToString: () => text.trimEnd()};
        },
      },
      onBufferChange(cb) { bufChangeCb = cb; return {dispose() { bufChangeCb = null; }}; },
    },
    element: {querySelector: () => screen},
    attachCustomKeyEventHandler(fn) { keyHandler = fn; },
    onWriteParsed(cb) { writeParsedCb = cb; return {dispose() { writeParsedCb = null; }}; },
    onResize(cb) { resizeCb = cb; return {dispose() { resizeCb = null; }}; },
    select(col, row, length) {
      selectionRange = {col, row, length};
      const flat = screenLines.map(l => l.padEnd(cols)).join("");
      selectedText = flat.slice(row * cols + col, row * cols + col + length)
        .replace(/ +\n/g, "\n").trimEnd();
    },
    clearSelection() { selectionRange = null; selectedText = ""; },
    hasSelection() { return selectionRange !== null; },
  };
  const api = {
    terminal,
    selection: () => selectedText,
    focus() {},
    paste() {},
  };
  const navigator = {
    platform: "Linux x86_64",
    userAgent: "X11",
    clipboard: {writeText(v) { writes.push(v); return Promise.resolve(); }},
  };

  vm.runInNewContext(copySource, {
    window, document, navigator, Uint8Array, Array, TextDecoder, atob, Date, Map, Set, Math,
  });
  const dispose = window.T1000TerminalCopy.install(host, api, {isController: () => controller});
  const flush = async () => { for (let i = 0; i < 4; i += 1) await new Promise(r => setImmediate(r)); };

  return {
    host, window, screen, terminal, writes, intervals, wheelEventsOnScreen, dispose, flush,
    get selectionRange() { return selectionRange; },
    get selectedText() { return selectedText; },
    get keyHandler() { return keyHandler; },
    setScreen(next) { screenLines = [...next]; writeParsedCb?.(); },
    async simulateXtermClearAndWheel(deltaY) {
      host.emit("wheel", {deltaY}, true);
      selectionRange = null;
      selectedText = "";
      await Promise.resolve();
    },
    simulateXtermClearAndHover() {
      selectionRange = null;
      selectedText = "";
      host.emit("mousemove", {buttons: 0, clientX: 50, clientY: 50}, false);
    },
    triggerResize() { resizeCb?.(); },
    triggerBufferChange() { bufChangeCb?.(); },
  };
}

test("drag + wheel up preserves selection immediately and stitches scrolled-off anchor rows on release", async () => {
  const f = copyScrollFixture({rows: 12});
  // Initial transcript on rows 1..10: ROW_0101 .. ROW_0110 (header row 0, footer row 11).
  f.host.emit("mousedown", {clientX: 300, clientY: 105, target: f.screen}, true); // row 10 (ROW_0110), col 30
  f.window.emit("mousemove", {clientX: 15, clientY: 25, target: f.screen}, true);  // row 2 (ROW_0102), col 1
  assert.equal(f.host.dataset.termdeckDragging, "true");
  assert.ok(f.terminal.hasSelection());

  // Wheel UP #1: shifts 4 rows down (ROW_0097..ROW_0106 now on rows 1..10; ROW_0107..ROW_0110 scrolled off!)
  await f.simulateXtermClearAndWheel(-1);
  assert.ok(f.terminal.hasSelection(), "selection restored via microtask before paint even when xterm calls stopPropagation");
  f.setScreen([
    "PINNED_HEADER_PROMPT",
    "ROW_0097 transcript content",
    "ROW_0098 transcript content",
    "ROW_0099 transcript content",
    "ROW_0100 transcript content",
    "ROW_0101 transcript content",
    "ROW_0102 transcript content",
    "ROW_0103 transcript content",
    "ROW_0104 transcript content",
    "ROW_0105 transcript content",
    "ROW_0106 transcript content",
    "STATUS_FOOTER_BAR",
  ]);
  assert.ok(f.terminal.hasSelection());

  // Wheel UP #2: shifts another 4 rows down (ROW_0093..ROW_0102 now on rows 1..10).
  await f.simulateXtermClearAndWheel(-1);
  f.setScreen([
    "PINNED_HEADER_PROMPT",
    "ROW_0093 transcript content",
    "ROW_0094 transcript content",
    "ROW_0095 transcript content",
    "ROW_0096 transcript content",
    "ROW_0097 transcript content",
    "ROW_0098 transcript content",
    "ROW_0099 transcript content",
    "ROW_0100 transcript content",
    "ROW_0101 transcript content",
    "ROW_0102 transcript content",
    "STATUS_FOOTER_BAR",
  ]);

  // Release at row 2 (now ROW_0094) -> stitched clipboard must include ROW_0094 through ROW_0110!
  f.window.emit("mouseup", {clientX: 15, clientY: 25, buttons: 0, target: f.screen}, true);
  await f.flush();
  assert.equal(f.host.dataset.termdeckDragging, undefined);
  assert.equal(f.writes.length, 1);
  const copied = f.writes[0];
  assert.match(copied, /OW_0094 transcript content/);
  assert.match(copied, /ROW_0105 transcript content/);
  assert.match(copied, /ROW_0110 transcript content/);
  assert.doesNotMatch(copied, /PINNED_HEADER_PROMPT/);
  assert.doesNotMatch(copied, /STATUS_FOOTER_BAR/);
  f.dispose();
});

test("scrolling up then back down keeps virtual alignment exact", async () => {
  const f = copyScrollFixture({rows: 10});
  // Rows 1..8: ROW_0101..ROW_0108
  f.host.emit("mousedown", {clientX: 250, clientY: 85, target: f.screen}, true); // row 8 (ROW_0108)
  f.window.emit("mousemove", {clientX: 0, clientY: 25, target: f.screen}, true);  // row 2 (ROW_0102)
  // Scroll UP 3 rows -> ROW_0098..ROW_0105
  await f.simulateXtermClearAndWheel(-1);
  f.setScreen([
    "PINNED_HEADER_PROMPT",
    "ROW_0098 transcript content",
    "ROW_0099 transcript content",
    "ROW_0100 transcript content",
    "ROW_0101 transcript content",
    "ROW_0102 transcript content",
    "ROW_0103 transcript content",
    "ROW_0104 transcript content",
    "ROW_0105 transcript content",
    "STATUS_FOOTER_BAR",
  ]);
  // Scroll DOWN 2 rows -> ROW_0100..ROW_0107
  await f.simulateXtermClearAndWheel(1);
  f.setScreen([
    "PINNED_HEADER_PROMPT",
    "ROW_0100 transcript content",
    "ROW_0101 transcript content",
    "ROW_0102 transcript content",
    "ROW_0103 transcript content",
    "ROW_0104 transcript content",
    "ROW_0105 transcript content",
    "ROW_0106 transcript content",
    "ROW_0107 transcript content",
    "STATUS_FOOTER_BAR",
  ]);
  f.window.emit("mouseup", {clientX: 0, clientY: 25, buttons: 0, target: f.screen}, true); // row 2 is now ROW_0101
  await f.flush();
  assert.equal(f.writes.length, 1);
  assert.match(f.writes[0], /^ROW_0101/);
  assert.match(f.writes[0], /ROW_0108/);
  f.dispose();
});

test("post-release hover and wheel preserve selection; Ctrl+Shift+C copies; click and typing dismiss", async () => {
  const f = copyScrollFixture({rows: 12});
  f.host.emit("mousedown", {clientX: 280, clientY: 55, target: f.screen}, true); // row 5 (ROW_0105)
  f.window.emit("mousemove", {clientX: 0, clientY: 25, target: f.screen}, true); // row 2 (ROW_0102)
  f.window.emit("mouseup", {clientX: 0, clientY: 25, buttons: 0, target: f.screen}, true);
  await f.flush();
  assert.equal(f.writes.length, 1);

  // Hover clears xterm selection -> bubble listener restores it immediately.
  f.simulateXtermClearAndHover();
  assert.ok(f.terminal.hasSelection(), "hover must not clear selection");

  // Wheel UP after release shifts highlight down along with text.
  await f.simulateXtermClearAndWheel(-1);
  assert.ok(f.terminal.hasSelection(), "wheel must keep selection visible immediately");
  f.setScreen([
    "PINNED_HEADER_PROMPT",
    "ROW_0098 transcript content",
    "ROW_0099 transcript content",
    "ROW_0100 transcript content",
    "ROW_0101 transcript content",
    "ROW_0102 transcript content",
    "ROW_0103 transcript content",
    "ROW_0104 transcript content",
    "ROW_0105 transcript content",
    "ROW_0106 transcript content",
    "ROW_0107 transcript content",
    "STATUS_FOOTER_BAR",
  ]);
  assert.ok(f.terminal.hasSelection());
  assert.equal(f.selectionRange.row, 5, "highlight shifted down by 3 rows with text (2 -> 5)");

  // Ctrl+Shift+C copies the pinned text even after wheeling.
  f.keyHandler({type: "keydown", ctrlKey: true, shiftKey: true, altKey: false, metaKey: false, key: "C", preventDefault() {}});
  await f.flush();
  assert.equal(f.writes.length, 2);
  assert.match(f.writes[1], /ROW_0102/);
  assert.match(f.writes[1], /ROW_0105/);

  // Non-modifier typing dismisses pinned selection so subsequent hover does not resurrect it.
  f.keyHandler({type: "keydown", ctrlKey: false, shiftKey: false, altKey: false, metaKey: false, key: "a", preventDefault() {}});
  f.simulateXtermClearAndHover();
  assert.equal(f.terminal.hasSelection(), false, "typing dismissed pinned selection");
  f.dispose();
});

test("split-sidebar layout isolates vertical slice on box-drawing divider", async () => {
  const splitRows = [
    "HEADER LEFT           │ SIDEBAR HDR",
    "LEFT_0101 alpha       │ SIDE_A",
    "LEFT_0102 alpha       │ SIDE_B",
    "LEFT_0103 alpha       │ SIDE_C",
    "LEFT_0104 alpha       │ SIDE_D",
    "LEFT_0105 alpha       │ SIDE_E",
    "LEFT_0106 alpha       │ SIDE_F",
    "LEFT_0107 alpha       │ SIDE_G",
    "FOOTER LEFT           │ SIDEBAR FTR",
  ];
  const f = copyScrollFixture({rows: 9, cols: 40, lines: splitRows});
  f.host.emit("mousedown", {clientX: 180, clientY: 75, target: f.screen}, true); // row 7, col 18 (left pane)
  f.window.emit("mousemove", {clientX: 0, clientY: 15, target: f.screen}, true);  // row 1, col 0
  await f.simulateXtermClearAndWheel(-1);
  f.setScreen([
    "HEADER LEFT           │ SIDEBAR HDR",
    "LEFT_0098 alpha       │ SIDE_A",
    "LEFT_0099 alpha       │ SIDE_B",
    "LEFT_0100 alpha       │ SIDE_C",
    "LEFT_0101 alpha       │ SIDE_D",
    "LEFT_0102 alpha       │ SIDE_E",
    "LEFT_0103 alpha       │ SIDE_F",
    "LEFT_0104 alpha       │ SIDE_G",
    "FOOTER LEFT           │ SIDEBAR FTR",
  ]);
  f.window.emit("mouseup", {clientX: 0, clientY: 15, buttons: 0, target: f.screen}, true);
  await f.flush();
  assert.equal(f.writes.length, 1);
  assert.match(f.writes[0], /LEFT_0098/);
  assert.match(f.writes[0], /LEFT_0107/);
  assert.doesNotMatch(f.writes[0], /SIDE_/);
  f.dispose();
});

test("dragging above top edge triggers synthetic wheel auto-scroll ticks", async () => {
  const f = copyScrollFixture({rows: 12});
  f.host.emit("mousedown", {clientX: 250, clientY: 105, target: f.screen}, true);
  f.window.emit("mousemove", {clientX: 20, clientY: -15, target: f.screen}, true);
  assert.equal(f.intervals.size, 1, "edge auto-scroll interval started");
  const {fn} = f.intervals.values().next().value;
  fn();
  assert.equal(f.wheelEventsOnScreen.length, 1);
  assert.equal(f.wheelEventsOnScreen[0].deltaY, -2);
  assert.equal(f.wheelEventsOnScreen[0].clientY, 60, "edge auto-scroll targets transcript vertical center");
  f.window.emit("mouseup", {clientX: 20, clientY: -15, buttons: 0, target: f.screen}, true);
  assert.equal(f.intervals.size, 0, "edge auto-scroll interval stopped on release");
  f.dispose();
});

test("terminal-scroll caps wheel batch during active drag while preserving normal batch size", () => {
  const El = makeElClass();
  const window = new El("window");
  const document = new El("document");
  document.createElement = tag => new El(tag);
  let rafQueue = [];
  window.requestAnimationFrame = fn => { rafQueue.push(fn); return rafQueue.length; };
  window.cancelAnimationFrame = () => {};
  window.setTimeout = () => 1;
  window.clearTimeout = () => {};
  class WheelEvent { constructor(type, init) { this.type = type; Object.assign(this, init); } }

  const host = new El("div");
  const screen = new El("div");
  screen.getBoundingClientRect = () => ({height: 380});
  const dispatched = [];
  screen.dispatchEvent = ev => { dispatched.push(ev); return true; };

  const terminal = {
    rows: 38,
    modes: {mouseTrackingMode: "any"},
    buffer: {active: {type: "alternate", baseY: 0, viewportY: 0}, onBufferChange: () => ({dispose() {}})},
    element: {querySelector: sel => sel === ".xterm-screen" ? screen : null},
    onScroll: () => ({dispose() {}}),
    onWriteParsed: () => ({dispose() {}}),
    onKey: () => ({dispose() {}}),
  };

  vm.runInNewContext(scrollSource, {window, document, WheelEvent, Event: {NONE: 0}, Set, Math, Number});
  const ctrl = window.T1000TerminalScroll.install(host, {terminal, focus() {}}, {isController: () => true});

  // Normal mode (not dragging): 8 ticks in first frame.
  host.emit("wheel", {deltaY: -10, deltaMode: 1, clientX: 50, clientY: 50}, true);
  assert.equal(dispatched.length, 8, "normal scroll keeps MAX_WHEEL_BATCH = 8");

  // Drain remainder.
  while (rafQueue.length) rafQueue.shift()();
  dispatched.length = 0;

  // Dragging mode: capped to 3 ticks per frame on 38-row screen.
  host.dataset.termdeckDragging = "true";
  host.emit("wheel", {deltaY: -10, deltaMode: 1, clientX: 50, clientY: 50}, true);
  assert.equal(dispatched.length, 3, "drag mode caps batch to 3 ticks per frame for row-overlap matching");

  ctrl.dispose();
});
