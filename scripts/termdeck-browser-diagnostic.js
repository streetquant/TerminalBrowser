// Paste into the browser console (F12) on a TermDeck terminal tab, then reproduce the problem:
// scroll with the wheel, drag-select text, Shift+drag, and press Ctrl+Shift+C. Afterwards run
//   tdReport()
// and send the printed JSON. It records state and event counts only, never terminal text.
(() => {
  if (window.tdReport) { console.log("tdReport already installed; run tdReport()"); return; }
  const host = document.querySelector("#terminal-xterm");
  const api = host && host.termdeckTerminal;
  if (!api) { console.log("No terminal found: open a terminal tab first."); return; }
  const t0 = performance.now();
  const log = [];
  const push = (kind, extra = {}) => {
    if (log.length < 400) log.push({ms: Math.round(performance.now() - t0), kind, ...extra});
  };
  const state = () => {
    const status = document.querySelector("#terminal-status");
    const notice = document.querySelector(".terminal-copy-notice:not([hidden])");
    return {
      status: status && status.dataset.state,
      statusText: status && status.textContent,
      connection: document.body.dataset.termdeckConnection,
      buffer: api.terminal.buffer.active.type,
      mouse: api.terminal.modes.mouseTrackingMode,
      selectionChars: api.selection().length,
      scrollOwner: host.dataset.termdeckScrollOwner,
      overflow: host.dataset.termdeckOverflow,
      cols: api.terminal.cols, rows: api.terminal.rows,
      notice: notice ? notice.firstChild && notice.firstChild.textContent : "",
      focused: document.hasFocus(),
      visible: document.visibilityState,
    };
  };
  const on = (target, type, opts) => target.addEventListener(type, e => {
    push(type, {button: e.button, buttons: e.buttons, shift: e.shiftKey, ctrl: e.ctrlKey,
      prevented: e.defaultPrevented, target: (e.target.className || e.target.tagName || "").toString().slice(0, 40),
      dy: e.deltaY, mode: e.deltaMode});
  }, opts);
  ["wheel", "mousedown", "mouseup", "copy", "paste", "contextmenu"].forEach(type => on(window, type, true));
  window.addEventListener("keydown", e => {
    if (e.ctrlKey && ["c", "C", "v", "V"].includes(e.key)) push("key", {key: e.key, shift: e.shiftKey});
  }, true);
  window.addEventListener("error", e => push("js-error", {message: String(e.message).slice(0, 160), where: `${(e.filename || "").split("/").pop()}:${e.lineno}`}));
  window.addEventListener("unhandledrejection", e => push("promise-rejection", {message: String(e.reason && e.reason.message || e.reason).slice(0, 160)}));
  if (navigator.clipboard && navigator.clipboard.writeText) {
    const original = navigator.clipboard.writeText.bind(navigator.clipboard);
    navigator.clipboard.writeText = text => {
      push("writeText-call", {chars: String(text).length});
      return original(text).then(
        value => { push("writeText-ok"); return value; },
        error => { push("writeText-rejected", {error: String(error && error.name)}); throw error; });
    };
  }
  window.addEventListener("pageshow", () => push("pageshow"));
  document.addEventListener("visibilitychange", () => push("visibility", {state: document.visibilityState}));
  window.tdReport = async () => {
    const permissions = {};
    for (const name of ["clipboard-write", "clipboard-read"]) {
      try { permissions[name] = (await navigator.permissions.query({name})).state; }
      catch (error) { permissions[name] = "n/a"; }
    }
    const counts = log.reduce((acc, item) => (acc[item.kind] = (acc[item.kind] || 0) + 1, acc), {});
    const report = {
      userAgent: navigator.userAgent, platform: navigator.platform, secureContext: isSecureContext,
      origin: location.origin, devicePixelRatio: devicePixelRatio, permissions,
      now: state(), counts, events: log.slice(-60),
    };
    const text = JSON.stringify(report, null, 1);
    console.log(text);
    if (typeof copy === "function") { copy(text); console.log("(report copied to your clipboard)"); }
    return report;
  };
  console.log("TermDeck diagnostic installed. Reproduce the problem, then run tdReport()");
})();
