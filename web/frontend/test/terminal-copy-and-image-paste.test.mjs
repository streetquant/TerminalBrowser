import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const source = readFileSync(
  process.env.TERMINAL_COPY_SOURCE || new URL("../../crates/termdeck-web-server/assets/terminal-copy.js", import.meta.url),
  "utf8",
);

function makePng(extra = 0) {
  const bytes = new Uint8Array(16 + extra);
  bytes.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52], 0);
  return bytes;
}

function makeFile(bytes, name = "shot.png", type = "image/png") {
  return {
    name,
    type,
    size: bytes.length,
    async arrayBuffer() {
      return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
    },
  };
}

function fixture(opts = {}) {
  class Element {
    constructor(tag = "div") {
      this.tag = tag;
      this.className = "";
      this.listeners = new Map();
      this.children = [];
      this.hidden = false;
      this.textContent = "";
      this.value = "";
    }
    addEventListener(type, fn, capture = false) {
      const key = `${type}:${Boolean(capture)}`;
      const set = this.listeners.get(key) || new Set();
      set.add(fn);
      this.listeners.set(key, set);
    }
    removeEventListener(type, fn, capture = false) {
      this.listeners.get(`${type}:${Boolean(capture)}`)?.delete(fn);
    }
    emit(type, extra = {}, capture = false) {
      const event = {
        button: 0,
        clientX: 1,
        clientY: 1,
        detail: 0,
        target: this,
        defaultPrevented: false,
        stopped: false,
        preventDefault() { this.defaultPrevented = true; },
        stopPropagation() { this.stopped = true; },
        stopImmediatePropagation() { this.stopped = true; },
        ...extra,
      };
      for (const fn of [...(this.listeners.get(`${type}:${Boolean(capture)}`) || [])]) fn(event);
      return event;
    }
    append(...children) { this.children.push(...children); }
    remove() { this.removed = true; }
    focus() { this.focused = true; }
    select() { this.selectedText = this.value; }
    closest(selector) {
      if (["button", "input", "select", "a"].includes(this.tag)) return this;
      if (selector && selector.includes(".scrollbar") && this.className.includes("scrollbar")) return this;
      return null;
    }
  }

  const window = new Element("window");
  const document = new Element("document");
  document.cookie = opts.cookie ?? "termdeck_csrf=tok123";
  document.createElement = tag => new Element(tag);
  let execCopyResult = opts.execCopyResult ?? false;
  let execCopied = [];
  if (opts.enableExecCommand) {
    document.execCommand = cmd => {
      if (cmd !== "copy") return false;
      if (!execCopyResult) return false;
      const ev = document.emit("copy", {
        clipboardData: {setData(mime, val) { if (mime === "text/plain") execCopied.push(val); }},
      }, true);
      return ev.defaultPrevented;
    };
  }

  const timers = new Map();
  let timerId = 0;
  window.isSecureContext = opts.isSecureContext ?? true;
  window.setTimeout = (fn, delay) => { timers.set(++timerId, {fn, delay}); return timerId; };
  window.clearTimeout = id => timers.delete(id);

  const fetches = [];
  window.fetch = opts.fetch || (async (url, init) => {
    fetches.push({url, init});
    const finalHeader = init.headers?.["X-TermDeck-Upload-Final"];
    if (init.headers?.["X-TermDeck-Upload-Id"] && finalHeader !== "1") {
      return {ok: true, status: 200, json: async () => ({ok: true, received: init.body.length})};
    }
    return {ok: true, status: 200, json: async () => ({ok: true, path: "/state/clipboard-images/clip-1.png", bytes: init.body.length, media_type: "image/png"})};
  });

  const host = new Element("div");
  const writes = [];
  const pastes = [];
  let selected = "";
  let cleared = 0;
  let keyHandler = null;
  const navigator = {
    platform: opts.platform ?? "Linux x86_64",
    userAgent: opts.userAgent ?? "Mozilla/5.0 (X11; Linux x86_64)",
    clipboard: opts.clipboard ?? {
      writeText(value) { writes.push(value); return Promise.resolve(); },
    },
  };

  const terminal = {
    textarea: new Element("textarea"),
    clearSelection() { cleared += 1; selected = ""; },
    attachCustomKeyEventHandler(fn) { keyHandler = fn; },
  };
  const api = {
    terminal,
    selection: () => selected,
    paste(text) { pastes.push(text); },
    focus() {},
  };

  vm.runInNewContext(source, {window, document, navigator, Uint8Array, Array, crypto: {getRandomValues(b) { b.fill(0xab); return b; }}});
  const dispose = window.T1000TerminalCopy.install(host, api, opts.installOptions || {});

  return {
    window, document, host, writes, execCopied, pastes, fetches, dispose,
    get keyHandler() { return keyHandler; },
    get cleared() { return cleared; },
    set selected(v) { selected = v; },
    set execCopyResult(v) { execCopyResult = v; },
    notice: host.children[0],
    manualPanel: host.children[1],
    down(extra = {}) { host.emit("pointerdown", extra); host.emit("mousedown", extra); },
    up(extra = {}) { window.emit("mouseup", {clientX: 40, ...extra}); },
    async flush() {
      for (const [id, timer] of [...timers]) {
        if (timer.delay === 0) { timers.delete(id); timer.fn(); }
      }
      await new Promise(resolve => setImmediate(resolve));
      await new Promise(resolve => setImmediate(resolve));
    },
  };
}

test("stubbed writeText returning undefined recovers via sync execCommand when available", async () => {
  const f = fixture({
    enableExecCommand: true,
    execCopyResult: true,
    clipboard: {writeText: () => undefined},
  });
  f.selected = "recovered text";
  f.down();
  f.up();
  await f.flush();
  assert.deepEqual(f.execCopied, ["recovered text"]);
  assert.equal(f.notice.children[0].textContent, "Selection copied");
  f.dispose();
});

test("stubbed writeText without execCommand never claims Selection copied and offers Show text", async () => {
  const f = fixture({
    enableExecCommand: true,
    execCopyResult: false,
    clipboard: {writeText: () => undefined},
  });
  f.selected = "manual fallback text";
  f.down();
  f.up();
  await f.flush();
  assert.match(f.notice.children[0].textContent, /permission denied/);
  assert.equal(f.notice.children[2].hidden, false);
  f.notice.children[2].emit("click");
  assert.equal(f.manualPanel.hidden, false);
  assert.equal(f.manualPanel.children[1].value, "manual fallback text");
  f.dispose();
});

test("whitespace-only selection and scrollbar drag never copy", async () => {
  const f = fixture();
  f.selected = "   \n\t  ";
  f.down();
  f.up();
  await f.flush();
  assert.deepEqual(f.writes, []);
  assert.equal(f.notice.hidden, true);

  f.selected = "keep existing";
  const bar = f.document.createElement("div");
  bar.className = "scrollbar vertical";
  f.down({target: bar});
  f.up();
  await f.flush();
  assert.deepEqual(f.writes, []);
  f.dispose();
});

test("keyboard shortcuts: Ctrl+Shift+C, selection-aware Ctrl+C, plain Ctrl+C, and Ctrl+V", async () => {
  const f = fixture({platform: "Linux x86_64"});
  f.selected = "selected word";
  let prevented = false;
  assert.equal(
    f.keyHandler({type: "keydown", ctrlKey: true, shiftKey: true, altKey: false, metaKey: false, key: "C", preventDefault() { prevented = true; }}),
    false,
  );
  await f.flush();
  assert.equal(prevented, true);
  assert.deepEqual(f.writes, ["selected word"]);

  // Selection-aware plain Ctrl+C copies and clears selection without sending ^C.
  f.selected = "copy me";
  prevented = false;
  assert.equal(
    f.keyHandler({type: "keydown", ctrlKey: true, shiftKey: false, altKey: false, metaKey: false, key: "c", preventDefault() { prevented = true; }}),
    false,
  );
  await f.flush();
  assert.equal(prevented, true);
  assert.equal(f.cleared, 1);
  assert.deepEqual(f.writes, ["selected word", "copy me"]);

  // Plain Ctrl+C with NO selection passes through to xterm.
  assert.equal(
    f.keyHandler({type: "keydown", ctrlKey: true, shiftKey: false, altKey: false, metaKey: false, key: "c", preventDefault() {}}),
    true,
  );

  // Non-Mac Ctrl+V returns false without preventDefault so browser fires native paste.
  prevented = false;
  assert.equal(
    f.keyHandler({type: "keydown", ctrlKey: true, shiftKey: false, altKey: false, metaKey: false, key: "v", preventDefault() { prevented = true; }}),
    false,
  );
  assert.equal(prevented, false);

  // Mac Ctrl+V passes through to xterm (Cmd+V handles paste on Mac).
  const mac = fixture({platform: "MacIntel", userAgent: "Macintosh"});
  assert.equal(
    mac.keyHandler({type: "keydown", ctrlKey: true, shiftKey: false, altKey: false, metaKey: false, key: "v", preventDefault() {}}),
    true,
  );
  f.dispose();
  mac.dispose();
});

test("paste uploads single-shot PNG, chunks >1 MiB PNG, preserves Excel text, and enforces controller", async () => {
  let controller = true;
  const f = fixture({
    installOptions: {
      isController: () => controller,
      uploadImageUrl: () => "/_termdeck/api/v1/windows/w/panes/p/clipboard-image",
    },
  });

  // Single-shot small PNG
  const small = makeFile(makePng(32));
  const ev1 = f.host.emit("paste", {
    clipboardData: {
      items: [{kind: "file", type: "image/png", getAsFile: () => small}],
      getData: () => "",
    },
  }, true);
  assert.equal(ev1.defaultPrevented, true);
  await f.flush();
  assert.equal(f.fetches.length, 1);
  assert.equal(f.fetches[0].init.headers["X-TermDeck-CSRF"], "tok123");
  assert.deepEqual(f.pastes, ["/state/clipboard-images/clip-1.png"]);
  assert.equal(f.notice.children[0].textContent, "Image pasted");

  // Chunked >1 MiB PNG sends two <= 1 MiB requests with Upload-Id/Offset/Final headers
  const big = makeFile(makePng(1_250_000), "big.png");
  f.host.emit("paste", {
    clipboardData: {
      items: [{kind: "file", type: "image/png", getAsFile: () => big}],
      getData: () => "",
    },
  }, true);
  await f.flush();
  assert.equal(f.fetches.length, 3);
  assert.equal(f.fetches[1].init.headers["X-TermDeck-Upload-Offset"], "0");
  assert.equal(f.fetches[1].init.headers["X-TermDeck-Upload-Final"], "0");
  assert.equal(f.fetches[1].init.body.length, 1024 * 1024);
  assert.equal(f.fetches[2].init.headers["X-TermDeck-Upload-Offset"], String(1024 * 1024));
  assert.equal(f.fetches[2].init.headers["X-TermDeck-Upload-Final"], "1");
  assert.equal(f.pastes.length, 2);

  // Rich-text + image preview (Excel style) is NOT intercepted
  const excelEv = f.host.emit("paste", {
    clipboardData: {
      items: [{kind: "file", type: "image/png", getAsFile: () => small}],
      getData: () => "colA\tcolB",
    },
  }, true);
  assert.equal(excelEv.defaultPrevented, false);
  assert.equal(f.fetches.length, 3);

  // Passive viewer cannot upload
  controller = false;
  f.host.emit("paste", {
    clipboardData: {
      items: [{kind: "file", type: "image/png", getAsFile: () => small}],
      getData: () => "",
    },
  }, true);
  await f.flush();
  assert.equal(f.fetches.length, 3);
  assert.match(f.notice.children[0].textContent, /take control/i);

  // Drop uploads when controller
  controller = true;
  const dropEv = f.host.emit("drop", {
    dataTransfer: {files: [small]},
  });
  assert.equal(dropEv.defaultPrevented, true);
  await f.flush();
  assert.equal(f.fetches.length, 4);
  assert.equal(f.pastes.length, 3);

  f.dispose();
  for (const set of f.window.listeners.values()) assert.equal(set.size, 0);
  for (const set of f.host.listeners.values()) assert.equal(set.size, 0);
});
