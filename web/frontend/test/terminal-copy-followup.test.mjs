import test from "node:test";
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import vm from "node:vm";

const source = readFileSync(new URL("../../crates/termdeck-web-server/assets/terminal-copy.js", import.meta.url), "utf8");

function fixture({clipboard, execOk = false, controller = true} = {}) {
  class El {
    constructor(tag = "div") { this.tag = tag; this.listeners = new Map(); this.children = []; this.hidden = false; this.textContent = ""; this.value = ""; this.className = ""; }
    addEventListener(type, fn, cap = false) { const k = `${type}:${!!cap}`; (this.listeners.get(k) || this.listeners.set(k, new Set()).get(k)).add(fn); }
    removeEventListener(type, fn, cap = false) { this.listeners.get(`${type}:${!!cap}`)?.delete(fn); }
    emit(type, extra = {}, cap = false) {
      const ev = {target: this, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; }, stopImmediatePropagation() {}, stopPropagation() {}, ...extra};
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
  const copied = [];
  document.createElement = tag => new El(tag);
  document.cookie = "";
  document.execCommand = () => {
    if (!execOk) return false;
    const ev = document.emit("copy", {clipboardData: {setData(m, v) { if (m === "text/plain") copied.push(v); }}}, true);
    return ev.defaultPrevented;
  };
  window.isSecureContext = true;
  window.setTimeout = () => 1;
  window.clearTimeout = () => {};
  window.fetch = async () => ({ok: true, json: async () => ({ok: true, path: "/x/clip.png"})});
  const host = new El("div");
  let selected = "";
  let keyHandler = null;
  let oscHandler = null;
  const pasted = [];
  const navigator = {platform: "Linux x86_64", userAgent: "X11", clipboard};
  const terminal = {
    textarea: new El("textarea"),
    clearSelection() { selected = ""; },
    attachCustomKeyEventHandler(fn) { keyHandler = fn; },
    parser: {registerOscHandler(id, fn) { if (id === 52) oscHandler = fn; return {dispose() { oscHandler = null; }}; }},
  };
  const api = {terminal, selection: () => selected, paste: t => pasted.push(t), focus() {}};
  vm.runInNewContext(source, {window, document, navigator, Uint8Array, Array, TextDecoder, atob, crypto: {getRandomValues(b) { return b; }}});
  const dispose = window.T1000TerminalCopy.install(host, api, {isController: () => controller, uploadImageUrl: () => "/up"});
  return {host, copied, pasted, navigator, dispose, notice: host.children[0],
    get keyHandler() { return keyHandler; }, get oscHandler() { return oscHandler; },
    set selected(v) { selected = v; }, document, window};
}

const flush = async () => { for (let i = 0; i < 4; i += 1) await new Promise(r => setImmediate(r)); };
const b64 = s => Buffer.from(s, "utf8").toString("base64");

test("OSC 52 write from an application reaches the clipboard and is reported", async () => {
  const writes = [];
  const f = fixture({clipboard: {writeText(v) { writes.push(v); return Promise.resolve(); }}});
  assert.equal(typeof f.oscHandler, "function");
  assert.equal(f.oscHandler(`c;${b64("héllo from app")}`), true);
  await flush();
  assert.deepEqual(writes, ["héllo from app"]);
  assert.equal(f.notice.children[0].textContent, "Selection copied");
  f.dispose();
  assert.equal(f.oscHandler, null);
});

test("OSC 52 queries, empty and invalid payloads never touch the clipboard", async () => {
  const writes = [];
  const f = fixture({clipboard: {writeText(v) { writes.push(v); return Promise.resolve(); }}});
  for (const data of ["c;?", "c;", "c", "c;!!!notbase64!!!", `c;${b64("   ")}`]) assert.equal(f.oscHandler(data), true);
  await flush();
  assert.deepEqual(writes, []);
  f.dispose();
});

test("OSC 52 from a viewer that does not control the pane is ignored", async () => {
  const writes = [];
  const f = fixture({controller: false, clipboard: {writeText(v) { writes.push(v); return Promise.resolve(); }}});
  f.oscHandler(`c;${b64("secret")}`);
  await flush();
  assert.deepEqual(writes, []);
  f.dispose();
});

test("denied OSC 52 write offers retry that copies the application text", async () => {
  let allow = false;
  const writes = [];
  const f = fixture({clipboard: {writeText(v) { if (!allow) return Promise.reject(new Error("blocked")); writes.push(v); return Promise.resolve(); }}});
  f.oscHandler(`c;${b64("from app")}`);
  await flush();
  assert.match(f.notice.children[0].textContent, /denied/);
  allow = true;
  f.notice.children[1].emit("click");
  await flush();
  assert.deepEqual(writes, ["from app"]);
  f.dispose();
});

test("writeText rejection after a successful synchronous copy is not reported as denied", async () => {
  const f = fixture({execOk: true, clipboard: {writeText: () => Promise.reject(new Error("no activation"))}});
  f.selected = "picked text";
  f.oscHandler(`c;${b64("picked text")}`);
  await flush();
  assert.deepEqual(f.copied, ["picked text"]);
  assert.equal(f.notice.children[0].textContent, "Selection copied");
  f.dispose();
});

test("Ctrl+Shift+V and Ctrl+V reach the browser paste path on non-Mac", () => {
  const f = fixture({clipboard: {writeText: () => Promise.resolve()}});
  const press = (extra) => f.keyHandler({type: "keydown", key: "V", ctrlKey: true, shiftKey: false, altKey: false, metaKey: false, preventDefault() {}, ...extra});
  assert.equal(press({}), false);
  assert.equal(press({shiftKey: true}), false);
  assert.equal(press({altKey: true}), true);
  f.dispose();
});

test("Ctrl+Shift+V with an image-only clipboard reads it through the Clipboard API", async () => {
  const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0]);
  const blob = {size: png.length, type: "image/png", async arrayBuffer() { return png.buffer.slice(0); }};
  const posts = [];
  const f = fixture({clipboard: {
    writeText: () => Promise.resolve(),
    read: async () => [{types: ["image/png"], getType: async () => blob}],
  }});
  f.window.fetch = async (url, init) => { posts.push({url, type: init.headers["Content-Type"]}); return {ok: true, json: async () => ({ok: true, path: "/x/clip.png"})}; };
  f.host.emit("paste", {clipboardData: {items: [], files: [], getData: () => ""}}, true);
  await flush();
  assert.deepEqual(posts, [{url: "/up", type: "image/png"}]);
  assert.deepEqual(f.pasted, ["/x/clip.png"]);
  f.dispose();
});

test("an empty paste with text present never calls the Clipboard API", async () => {
  let reads = 0;
  const f = fixture({clipboard: {writeText: () => Promise.resolve(), read: async () => { reads += 1; return []; }}});
  f.host.emit("paste", {clipboardData: {items: [], files: [], getData: () => "plain text"}}, true);
  await flush();
  assert.equal(reads, 0);
  f.dispose();
});
