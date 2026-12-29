"use strict";

window.T1000TerminalCopy = {
  install(host, terminalApi, options = {}) {
    const MAX_IMAGE_BYTES = 16 * 1024 * 1024;
    const CHUNK_BYTES = 1024 * 1024;
    const MAX_DROP_IMAGES = 4;
    const MAX_SYNC_EXEC_COPY_BYTES = 256 * 1024;
    const IMAGE_NAME_RE = /^[^\r\n]+\.(png|jpe?g|webp|gif|bmp|tiff?)$/i;
    const DROP_IMAGE_NAME_RE = /\.(png|jpe?g|webp|gif|bmp|tiff?)$/i;
    const NON_SELECT_TARGET = "button, input, select, a, .scrollbar, .terminal-copy-notice, .terminal-copy-manual";

    const element = (tag, className, content) => {
      const value = document.createElement(tag);
      value.className = className;
      if (content) value.textContent = content;
      return value;
    };

    const copyNotice = element("div", "terminal-copy-notice");
    const copyLabel = element("span", "", "");
    const copyRetry = element("button", "", "Copy selection");
    copyRetry.type = "button";
    const copyManual = element("button", "", "Show text");
    copyManual.type = "button";
    copyNotice.hidden = true;
    copyRetry.hidden = true;
    copyManual.hidden = true;
    copyNotice.append(copyLabel, copyRetry, copyManual);

    const manualPanel = element("div", "terminal-copy-manual");
    manualPanel.hidden = true;
    const manualHint = element("span", "terminal-copy-manual-hint", "Press Ctrl+C / Cmd+C to copy");
    const manualClose = element("button", "", "Close");
    manualClose.type = "button";
    const manualHeader = element("div", "terminal-copy-manual-header");
    manualHeader.append(manualHint, manualClose);
    const manualBox = element("textarea", "terminal-copy-manual-text");
    manualBox.readOnly = true;
    manualBox.rows = 4;
    manualPanel.append(manualHeader, manualBox);

    host.append(copyNotice);
    host.append(manualPanel);

    let copyNoticeTimer = 0;
    let selectionStart = null;
    let selectionTimer = 0;
    let disposed = false;
    let lastCopyText = "";
    let copyAttemptId = 0;
    let clipboardWritePermission = "prompt";
    let retryText = "";

    const queryPermission = name => {
      try {
        if (typeof navigator !== "undefined" && typeof navigator.permissions?.query === "function") {
          return Promise.resolve(navigator.permissions.query({name})).catch(() => null);
        }
      } catch (_ignored) {}
      return Promise.resolve(null);
    };

    queryPermission("clipboard-write").then(status => {
      if (!disposed && status && typeof status.state === "string") {
        clipboardWritePermission = status.state;
        try {
          status.onchange = () => {
            if (!disposed && typeof status.state === "string") clipboardWritePermission = status.state;
          };
        } catch (_ignored) {}
      }
    });

    const hideManualPanel = (refocus = false) => {
      manualPanel.hidden = true;
      manualBox.value = "";
      if (refocus && !disposed) terminalApi.focus?.(false);
    };

    const showManualPanel = () => {
      if (disposed || !lastCopyText) return;
      manualBox.value = lastCopyText;
      manualPanel.hidden = false;
      try {
        manualBox.focus?.();
        manualBox.select?.();
      } catch (_ignored) {}
    };

    const showCopyNotice = (message, retry, allowManual = false) => {
      if (disposed) return;
      copyLabel.textContent = message;
      copyRetry.hidden = !retry;
      copyManual.hidden = !allowManual;
      copyNotice.hidden = false;
      window.clearTimeout(copyNoticeTimer);
      if (!retry && !allowManual) {
        copyNoticeTimer = window.setTimeout(() => { copyNotice.hidden = true; }, 1800);
      }
    };

    const syncExecCopy = text => {
      if (typeof document.execCommand !== "function" || typeof document.addEventListener !== "function") {
        return false;
      }
      let wrote = false;
      const onCopy = event => {
        if (!event.clipboardData) return;
        event.clipboardData.setData("text/plain", text);
        event.preventDefault();
        event.stopImmediatePropagation?.();
        wrote = true;
      };
      document.addEventListener("copy", onCopy, true);
      try {
        let ok = Boolean(document.execCommand("copy"));
        if (!wrote) {
          const ta = terminalApi.terminal?.textarea;
          if (ta && typeof ta.select === "function") {
            const prev = ta.value;
            try {
              ta.value = text;
              ta.select();
              ok = Boolean(document.execCommand("copy"));
            } finally {
              ta.value = prev || "";
            }
          }
        }
        return Boolean(ok && wrote);
      } catch (_ignored) {
        return false;
      } finally {
        document.removeEventListener("copy", onCopy, true);
      }
    };

    const verifyClipboardIfGranted = (expected, attempt) => {
      if (typeof navigator.clipboard?.readText !== "function") {
        showCopyNotice("Selection copied", false, false);
        return;
      }
      queryPermission("clipboard-read").then(status => {
        if (disposed || attempt !== copyAttemptId) return;
        if (!status || status.state !== "granted") {
          showCopyNotice("Selection copied", false, false);
          return;
        }
        Promise.resolve(navigator.clipboard.readText()).then(
          actual => {
            if (disposed || attempt !== copyAttemptId) return;
            if (typeof actual === "string" && actual !== expected) {
              showCopyNotice("Selection could not be verified in clipboard.", true, true);
            } else {
              showCopyNotice("Selection copied", false, false);
            }
          },
          () => {
            if (!disposed && attempt === copyAttemptId) showCopyNotice("Selection copied", false, false);
          },
        );
      });
    };

    const copySelection = override => {
      if (disposed) return false;
      const fromApp = typeof override === "string";
      const selected = fromApp ? override : terminalApi.selection();
      if (!selected || !selected.trim()) return false;
      lastCopyText = selected;
      retryText = fromApp ? override : "";
      const attempt = ++copyAttemptId;
      hideManualPanel(false);
      if (!window.isSecureContext || typeof navigator.clipboard?.writeText !== "function") {
        if (syncExecCopy(selected)) {
          showCopyNotice("Selection copied", false, false);
        } else {
          showCopyNotice("Clipboard access unavailable. Use the browser Copy command.", false, true);
        }
        return true;
      }
      const denied = () => {
        if (!disposed && attempt === copyAttemptId) {
          showCopyNotice("Clipboard permission denied. Use the browser Copy command.", true, true);
        }
      };
      let pending;
      try {
        pending = navigator.clipboard.writeText(selected);
      } catch (_ignored) {
        denied();
        return true;
      }
      if (pending == null || typeof pending.then !== "function") {
        if (clipboardWritePermission !== "denied" && syncExecCopy(selected)) {
          showCopyNotice("Selection copied", false, false);
        } else {
          denied();
        }
        return true;
      }
      let execOk = false;
      if (clipboardWritePermission !== "denied" && selected.length <= MAX_SYNC_EXEC_COPY_BYTES) {
        execOk = syncExecCopy(selected);
      }
      Promise.resolve(pending).then(
        () => {
          if (disposed || attempt !== copyAttemptId) return;
          verifyClipboardIfGranted(selected, attempt);
        },
        () => {
          // Firefox rejects writeText without activation although the
          // synchronous copy already reached the clipboard: report truthfully.
          if (execOk && !disposed && attempt === copyAttemptId) showCopyNotice("Selection copied", false, false);
          else denied();
        },
      );
      return true;
    };

    const onManualClick = () => showManualPanel();
    const onManualClose = () => hideManualPanel(true);
    const onRetryClick = () => { copySelection(retryText || undefined); };
    copyRetry.addEventListener("click", onRetryClick);
    copyManual.addEventListener("click", onManualClick);
    manualClose.addEventListener("click", onManualClose);

    // Mouse-reporting apps (codex, agy, omp, tmux) copy through OSC 52, which
    // xterm ignores unless handled. Write-only: queries are never answered.
    const MAX_OSC52_BASE64 = 1400000;
    const handleOsc52 = data => {
      if (disposed || typeof data !== "string") return;
      if (typeof options.isController === "function" && !options.isController()) return;
      const split = data.indexOf(";");
      const payload = split < 0 ? "" : data.slice(split + 1);
      if (!payload || payload === "?" || payload.length > MAX_OSC52_BASE64) return;
      let text;
      try {
        const binary = atob(payload);
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
        text = new TextDecoder().decode(bytes);
      } catch (_ignored) { return; }
      if (text.trim()) copySelection(text);
    };
    let oscHandler = null;
    const oscParser = terminalApi.terminal?.parser;
    if (oscParser && typeof oscParser.registerOscHandler === "function") {
      oscHandler = oscParser.registerOscHandler(52, data => { handleOsc52(data); return true; });
    }

    const cancelSelection = () => {
      selectionStart = null;
      window.clearTimeout(selectionTimer);
    };
    const selectionDown = event => {
      cancelSelection();
      clearPinned();
      if (event.button === 0 && !event.target?.closest?.(NON_SELECT_TARGET)) {
        selectionStart = {x: event.clientX, y: event.clientY};
      }
    };
    // Mouse-reporting apps (codex, agy, omp) run their own selection and copy,
    // which lands on the server's clipboard rather than this browser's. In that
    // mode TermDeck owns a plain left drag: the press is held back from the app,
    // a drag becomes an xterm range selection copied on release and is never
    // reported, and a plain click replays press then release so TUI clicks work.
    // While dragging or after release, wheel and hover SGR reports trigger
    // xterm's onUserInput -> clearSelection(). We track shifted lines in a
    // bounded virtual document so multi-screen scroll-selections stitch cleanly
    // and highlights survive wheeling and hover without flicker.
    const DRAG_SELECT_PX = 4;
    const MAX_VDOC_LINES = 4000;
    const SCROLL_EXPECT_MS = 900;
    const EDGE_SCROLL_MS = 90;
    const MODIFIER_KEYS = new Set(["Shift", "Control", "Alt", "Meta", "CapsLock", "NumLock", "ScrollLock"]);
    let press = null;
    let pinnedSel = null;
    let pinnedWriteFrame = 0;
    let edgeTimer = 0;
    let replaying = false;
    const subscriptions = [];
    // Only apps that track motion (1002/1003) run their own drag selection. Click-only
    // reporting (1000, plain tmux mouse) keeps forwarding press and release unchanged.
    const mouseReporting = () => {
      const mode = terminalApi.terminal?.modes?.mouseTrackingMode;
      return mode === "drag" || mode === "any";
    };
    const isController = () => typeof options.isController !== "function" || options.isController() === true;
    const setDraggingAttr = active => {
      if (!host.dataset) return;
      if (active) host.dataset.termdeckDragging = "true";
      else delete host.dataset.termdeckDragging;
    };
    const stopEdgeScroll = () => {
      if (edgeTimer) {
        window.clearInterval?.(edgeTimer);
        edgeTimer = 0;
      }
    };
    const cancelPinnedWriteFrame = () => {
      if (pinnedWriteFrame) {
        window.cancelAnimationFrame?.(pinnedWriteFrame);
        pinnedWriteFrame = 0;
      }
    };
    const clearPinned = () => {
      cancelPinnedWriteFrame();
      pinnedSel = null;
    };
    const screenRect = () => {
      const screen = terminalApi.terminal?.element?.querySelector?.(".xterm-screen");
      const rect = screen?.getBoundingClientRect?.();
      return rect && rect.width > 0 && rect.height > 0 ? {screen, rect} : null;
    };
    const cellAt = (x, y) => {
      const terminal = terminalApi.terminal;
      const sr = screenRect();
      if (!sr || !(terminal.cols > 0) || !(terminal.rows > 0)) return null;
      const col = Math.max(0, Math.min(terminal.cols - 1, Math.floor((x - sr.rect.left) / (sr.rect.width / terminal.cols))));
      const line = Math.max(0, Math.min(terminal.rows - 1, Math.floor((y - sr.rect.top) / (sr.rect.height / terminal.rows))));
      return {col, row: line + (terminal.buffer?.active?.viewportY || 0), line};
    };
    const selectRange = (start, end) => {
      const terminal = terminalApi.terminal;
      if (disposed || !start || !end || typeof terminal?.select !== "function") return;
      let [from, to] = [start, end];
      if (to.row < from.row || (to.row === from.row && to.col < from.col)) [from, to] = [to, from];
      terminal.select(from.col, from.row, (to.row - from.row) * terminal.cols + (to.col - from.col) + 1);
    };
    const snapshotScreen = () => {
      const terminal = terminalApi.terminal;
      const buf = terminal?.buffer?.active;
      if (!buf || typeof buf.getLine !== "function" || !(terminal.rows > 0)) return null;
      const base = buf.viewportY || 0;
      const rows = new Array(terminal.rows);
      for (let y = 0; y < terminal.rows; y += 1) {
        rows[y] = buf.getLine(base + y)?.translateToString(true) || "";
      }
      return rows;
    };
    const detectSlice = (rows, col, cols) => {
      const minHits = Math.max(4, Math.floor(rows.length * 0.4));
      const counts = new Map();
      for (let y = 0; y < rows.length; y += 1) {
        const line = rows[y];
        for (let c = 1; c < line.length && c < cols - 1; c += 1) {
          if (line.charCodeAt(c) === 0x2502) counts.set(c, (counts.get(c) || 0) + 1);
        }
      }
      let left = 0;
      let right = cols;
      for (const [sep, hits] of counts) {
        if (hits < minHits) continue;
        if (sep < col && sep + 1 > left) left = sep + 1;
        else if (sep > col && sep < right) right = sep;
      }
      return {left, right};
    };
    const sliceLine = (line, slice) => {
      if (!line) return "";
      if (slice.left === 0 && slice.right >= line.length) return line;
      return line.slice(slice.left, slice.right).trimEnd();
    };
    const detectScrollShift = (prevRows, nextRows, slice, expectDir) => {
      const nRows = Math.min(prevRows.length, nextRows.length);
      if (nRows < 4) return null;
      const p = new Array(nRows);
      const n = new Array(nRows);
      let anyDiff = false;
      for (let y = 0; y < nRows; y += 1) {
        p[y] = sliceLine(prevRows[y], slice);
        n[y] = sliceLine(nextRows[y], slice);
        if (p[y] !== n[y]) anyDiff = true;
      }
      if (!anyDiff) return null;
      const maxK = Math.max(1, nRows - 3);
      const candidates = [];
      if (expectDir <= 0) {
        for (let k = 1; k <= maxK; k += 1) candidates.push(k);
      }
      if (expectDir >= 0) {
        for (let k = 1; k <= maxK; k += 1) candidates.push(-k);
      }
      let best = null;
      for (let ci = 0; ci < candidates.length; ci += 1) {
        const k = candidates[ci];
        let runStart = -1;
        for (let y = 0; y <= nRows; y += 1) {
          const src = y - k;
          const ok = y < nRows && src >= 0 && src < nRows && n[y] === p[src];
          if (ok) {
            if (runStart < 0) runStart = y;
          } else if (runStart >= 0) {
            let s = runStart;
            let e = y - 1;
            while (s <= e && n[s] === p[s] && n[s].trim() !== "") s += 1;
            while (e >= s && n[e] === p[e] && n[e].trim() !== "") e -= 1;
            const runLen = e - s + 1;
            if (runLen >= 2) {
              let nonEmpty = 0;
              const distinct = new Set();
              for (let r = s; r <= e; r += 1) {
                const t = n[r].trim();
                if (t) { nonEmpty += 1; distinct.add(t); }
              }
              if (nonEmpty >= 2 && (runLen >= 3 || distinct.size >= 2)) {
                const score = distinct.size * 8 + nonEmpty * 4 + runLen - Math.abs(k) * 0.05;
                if (!best || score > best.score) {
                  const bandTop = k > 0 ? s - k : s;
                  const bandBot = k > 0 ? e : e - k;
                  if (bandTop >= 0 && bandBot < nRows && bandBot >= bandTop) {
                    best = {k, bandTop, bandBot, score};
                  }
                }
              }
            }
            runStart = -1;
          }
        }
      }
      return best;
    };
    const createVdoc = (col, screen) => {
      const terminal = terminalApi.terminal;
      if (!screen || !(terminal?.cols > 0)) return null;
      const slice = detectSlice(screen, col, terminal.cols);
      const lines = new Map();
      for (let y = 0; y < screen.length; y += 1) lines.set(y, sliceLine(screen[y], slice));
      return {
        lines,
        topVrow: 0,
        bandTop: 0,
        bandBot: screen.length - 1,
        slice,
        prevScreen: screen,
        scrolled: false,
      };
    };
    const applyVdocShift = (vdoc, nextScreen, shift, anchorVrow, headVrow) => {
      const {k, bandTop, bandBot} = shift;
      for (let y = bandTop; y <= bandBot; y += 1) {
        const key = vdoc.topVrow + y;
        if (!vdoc.lines.has(key)) vdoc.lines.set(key, sliceLine(vdoc.prevScreen[y], vdoc.slice));
      }
      vdoc.topVrow -= k;
      vdoc.bandTop = bandTop;
      vdoc.bandBot = bandBot;
      for (let y = bandTop; y <= bandBot; y += 1) {
        vdoc.lines.set(vdoc.topVrow + y, sliceLine(nextScreen[y], vdoc.slice));
      }
      vdoc.scrolled = true;
      vdoc.prevScreen = nextScreen;
      if (vdoc.lines.size > MAX_VDOC_LINES) {
        const lo = Math.min(anchorVrow, headVrow) - 100;
        const hi = Math.max(anchorVrow, headVrow) + 100;
        const excess = vdoc.lines.size - MAX_VDOC_LINES;
        const keys = Array.from(vdoc.lines.keys()).sort((a, b) => {
          const da = a < lo ? lo - a : a > hi ? a - hi : 0;
          const db = b < lo ? lo - b : b > hi ? b - hi : 0;
          return db - da;
        });
        for (let i = 0; i < excess && i < keys.length; i += 1) {
          if (keys[i] < lo || keys[i] > hi) vdoc.lines.delete(keys[i]);
        }
      }
    };
    const normalizeVdocPoints = (a, b) => (
      b.vrow < a.vrow || (b.vrow === a.vrow && b.col < a.col) ? [b, a] : [a, b]
    );
    const extractVdocText = (vdoc, anchor, head) => {
      const [from, to] = normalizeVdocPoints(anchor, head);
      const out = [];
      for (let v = from.vrow; v <= to.vrow; v += 1) {
        const raw = vdoc.lines.get(v) || "";
        const c0 = v === from.vrow ? Math.max(0, from.col - vdoc.slice.left) : 0;
        const c1 = v === to.vrow ? Math.max(0, to.col - vdoc.slice.left + 1) : raw.length;
        out.push(raw.slice(c0, c1).trimEnd());
      }
      return out.join("\n");
    };
    const renderVdocHighlight = (vdoc, anchor, head) => {
      const terminal = terminalApi.terminal;
      if (disposed || !vdoc || !anchor || !head || !terminal) return;
      const [from, to] = normalizeVdocPoints(anchor, head);
      const visTop = vdoc.scrolled ? vdoc.bandTop : 0;
      const visBot = vdoc.scrolled ? vdoc.bandBot : terminal.rows - 1;
      const startY = from.vrow - vdoc.topVrow;
      const endY = to.vrow - vdoc.topVrow;
      if (endY < visTop || startY > visBot) {
        terminal.clearSelection?.();
        return;
      }
      const viewportY = terminal.buffer?.active?.viewportY || 0;
      const cStartY = Math.max(visTop, startY);
      const cStartCol = startY < visTop ? vdoc.slice.left : Math.max(vdoc.slice.left, Math.min(vdoc.slice.right - 1, from.col));
      const cEndY = Math.min(visBot, endY);
      const cEndCol = endY > visBot ? Math.max(vdoc.slice.left, vdoc.slice.right - 1) : Math.max(vdoc.slice.left, Math.min(vdoc.slice.right - 1, to.col));
      selectRange({col: cStartCol, row: cStartY + viewportY}, {col: cEndCol, row: cEndY + viewportY});
    };
    const ensureDragStarted = () => {
      if (!press || press.dragging) return;
      press.dragging = true;
      setDraggingAttr(true);
      const screen = snapshotScreen();
      if (screen) {
        press.vdoc = createVdoc(press.cell.col, screen);
        press.anchor = {vrow: press.cell.line, col: press.cell.col};
        press.head = {vrow: press.end.line, col: press.end.col};
      }
    };
    const renderPressHighlight = () => {
      if (!press || !press.dragging) return;
      if (press.vdoc && press.anchor && press.head) {
        renderVdocHighlight(press.vdoc, press.anchor, press.head);
      } else {
        selectRange(press.cell, press.end);
      }
    };
    const updatePressHeadFromCell = cell => {
      if (!press || !cell) return;
      press.end = cell;
      if (!press.vdoc) return;
      let line = cell.line;
      let col = cell.col;
      if (press.vdoc.scrolled) {
        if (press.edgeDir < 0) {
          line = press.vdoc.bandTop;
          col = press.vdoc.slice.left;
        } else if (press.edgeDir > 0) {
          line = press.vdoc.bandBot;
          col = Math.max(press.vdoc.slice.left, press.vdoc.slice.right - 1);
        } else {
          line = Math.max(press.vdoc.bandTop, Math.min(press.vdoc.bandBot, line));
        }
      }
      press.head = {vrow: press.vdoc.topVrow + line, col};
    };
    const tickEdgeScroll = () => {
      if (disposed || !press || !press.dragging || !press.edgeDir || !mouseReporting() || !isController()) {
        stopEdgeScroll();
        return;
      }
      const sr = screenRect();
      if (!sr || typeof window.WheelEvent !== "function") {
        stopEdgeScroll();
        return;
      }
      const cx = Math.max(sr.rect.left + 8, Math.min(sr.rect.right - 8, press.lastX));
      const cy = sr.rect.top + sr.rect.height * 0.5;
      press.expectDir = press.edgeDir;
      press.expectUntil = Date.now() + SCROLL_EXPECT_MS;
      try {
        sr.screen.dispatchEvent(new window.WheelEvent("wheel", {
          bubbles: true, cancelable: true, deltaMode: 1, deltaY: press.edgeDir * 2, clientX: cx, clientY: cy,
        }));
      } catch (_ignored) {}
    };
    const updateEdgeScroll = (clientX, clientY) => {
      if (!press || !press.dragging) { stopEdgeScroll(); return; }
      press.lastX = clientX;
      press.lastY = clientY;
      const sr = screenRect();
      let dir = 0;
      if (sr && mouseReporting() && isController()) {
        if (clientY <= sr.rect.top + 2 && clientY < press.y - DRAG_SELECT_PX) dir = -1;
        else if (clientY >= sr.rect.bottom - 2 && clientY > press.y + DRAG_SELECT_PX) dir = 1;
      }
      press.edgeDir = dir;
      if (dir !== 0) {
        if (!edgeTimer && typeof window.setInterval === "function") {
          edgeTimer = window.setInterval(tickEdgeScroll, EDGE_SCROLL_MS);
        }
      } else {
        stopEdgeScroll();
      }
    };
    const finalizeDrag = held => {
      stopEdgeScroll();
      setDraggingAttr(false);
      if (held.vdoc && held.anchor && held.head) {
        renderVdocHighlight(held.vdoc, held.anchor, held.head);
      } else {
        selectRange(held.cell, held.end);
      }
      cancelSelection();
      const stitched = held.vdoc?.scrolled ? extractVdocText(held.vdoc, held.anchor, held.head) : "";
      const copied = stitched ? copySelection(stitched) : copySelection();
      if (!copied) {
        clearPinned();
        showCopyNotice("Nothing to copy in that selection", false, false);
        return;
      }
      const text = stitched || terminalApi.selection() || lastCopyText;
      pinnedSel = {
        vdoc: held.vdoc,
        anchor: held.anchor,
        head: held.head,
        start: held.cell,
        end: held.end,
        text,
        expectDir: 0,
        expectUntil: 0,
      };
    };
    const pressDown = event => {
      stopEdgeScroll();
      setDraggingAttr(false);
      press = null;
      if (replaying || disposed || event.button !== 0 || event.shiftKey || event.altKey || event.ctrlKey || event.metaKey) return;
      if (!mouseReporting() || event.target?.closest?.(NON_SELECT_TARGET)) return;
      const cell = cellAt(event.clientX, event.clientY);
      if (!cell) return;
      clearPinned();
      cancelSelection();
      press = {
        x: event.clientX, y: event.clientY, lastX: event.clientX, lastY: event.clientY,
        target: event.target, cell, end: cell, dragging: false, detail: event.detail || 1,
        vdoc: null, anchor: null, head: null, edgeDir: 0, expectDir: 0, expectUntil: 0,
      };
      event.stopImmediatePropagation();
      event.preventDefault?.();
      terminalApi.focus?.(false);
    };
    const pressMove = event => {
      if (!press || disposed) return;
      if (typeof event.buttons === "number" && !(event.buttons & 1)) {
        const held = press;
        press = null;
        if (held.dragging) finalizeDrag(held);
        else { stopEdgeScroll(); setDraggingAttr(false); }
        return;
      }
      if (!press.dragging && Math.abs(event.clientX - press.x) <= DRAG_SELECT_PX
          && Math.abs(event.clientY - press.y) <= DRAG_SELECT_PX) return;
      ensureDragStarted();
      updateEdgeScroll(event.clientX, event.clientY);
      const end = cellAt(event.clientX, event.clientY);
      if (end) updatePressHeadFromCell(end);
      event.stopImmediatePropagation();
      renderPressHighlight();
    };
    const pressUp = event => {
      if (!press || event.button !== 0) return;
      const held = press;
      press = null;
      if (held.dragging) {
        event.stopImmediatePropagation();
        event.preventDefault?.();
        const end = cellAt(event.clientX, event.clientY);
        if (end) {
          held.end = end;
          if (held.vdoc && !held.edgeDir) {
            const line = held.vdoc.scrolled
              ? Math.max(held.vdoc.bandTop, Math.min(held.vdoc.bandBot, end.line))
              : end.line;
            held.head = {vrow: held.vdoc.topVrow + line, col: end.col};
          }
        }
        finalizeDrag(held);
        return;
      }
      stopEdgeScroll();
      setDraggingAttr(false);
      clearPinned();
      terminalApi.terminal?.clearSelection?.();
      terminalApi.focus?.(true);
      if (typeof window.MouseEvent !== "function") return;
      replaying = true;
      try {
        held.target.dispatchEvent(new window.MouseEvent("mousedown", {
          bubbles: true, cancelable: true, composed: true, view: window, button: 0, buttons: 1,
          clientX: held.x, clientY: held.y, detail: held.detail,
        }));
      } catch (_ignored) {
      } finally {
        replaying = false;
      }
    };
    const restorePinnedHighlight = () => {
      if (!pinnedSel || disposed) return;
      if (pinnedSel.vdoc && pinnedSel.anchor && pinnedSel.head) {
        renderVdocHighlight(pinnedSel.vdoc, pinnedSel.anchor, pinnedSel.head);
      } else if (pinnedSel.start && pinnedSel.end) {
        selectRange(pinnedSel.start, pinnedSel.end);
      }
    };
    let restoreQueued = false;
    const scheduleRestore = () => {
      if (restoreQueued) return;
      restoreQueued = true;
      Promise.resolve().then(() => {
        restoreQueued = false;
        if (disposed || !mouseReporting()) return;
        if (press && press.dragging) renderPressHighlight();
        else if (!press && pinnedSel) restorePinnedHighlight();
      });
    };
    const onHostWheelCapture = event => {
      if (disposed || !mouseReporting()) return;
      const dir = Math.sign(event.deltaY || 0);
      if (press) {
        ensureDragStarted();
        if (dir) {
          press.expectDir = dir;
          press.expectUntil = Date.now() + SCROLL_EXPECT_MS;
        }
        scheduleRestore();
      } else if (pinnedSel) {
        if (dir) {
          pinnedSel.expectDir = dir;
          pinnedSel.expectUntil = Date.now() + SCROLL_EXPECT_MS;
        }
        scheduleRestore();
      }
    };
    const onHostHoverBubble = event => {
      if (disposed || press || !pinnedSel || !mouseReporting()) return;
      if (typeof event.buttons === "number" && (event.buttons & 1)) return;
      restorePinnedHighlight();
    };
    const runWriteParsed = () => {
      if (disposed || !mouseReporting()) return;
      const active = press && press.dragging ? press : pinnedSel;
      if (!active || !active.vdoc) return;
      const nextScreen = snapshotScreen();
      if (!nextScreen) return;
      const now = Date.now();
      const expecting = now <= active.expectUntil;
      if (expecting) {
        const shift = detectScrollShift(active.vdoc.prevScreen, nextScreen, active.vdoc.slice, active.expectDir);
        if (shift) {
          applyVdocShift(active.vdoc, nextScreen, shift, active.anchor.vrow, active.head.vrow);
          if (active === press) {
            updatePressHeadFromCell(press.end);
            renderPressHighlight();
          } else {
            restorePinnedHighlight();
          }
        }
        // While expecting a scroll redraw, never overwrite prevScreen on a partial frame.
        return;
      }
      active.vdoc.prevScreen = nextScreen;
      if (active === press) renderPressHighlight();
      else restorePinnedHighlight();
    };
    const onWriteParsed = () => {
      if (disposed || !mouseReporting()) return;
      if (press && press.dragging) {
        runWriteParsed();
        return;
      }
      if (!pinnedSel || !pinnedSel.vdoc) return;
      if (typeof window.requestAnimationFrame !== "function") {
        runWriteParsed();
        return;
      }
      if (pinnedWriteFrame) return;
      pinnedWriteFrame = window.requestAnimationFrame(() => {
        pinnedWriteFrame = 0;
        runWriteParsed();
      });
    };
    const terminalRef = terminalApi.terminal;
    if (typeof terminalRef?.onWriteParsed === "function") {
      subscriptions.push(terminalRef.onWriteParsed(onWriteParsed));
    }
    if (typeof terminalRef?.onResize === "function") {
      subscriptions.push(terminalRef.onResize(() => {
        clearPinned();
        if (press) press.vdoc = null;
      }));
    }
    if (typeof terminalRef?.buffer?.onBufferChange === "function") {
      subscriptions.push(terminalRef.buffer.onBufferChange(() => {
        clearPinned();
        if (press) press.vdoc = null;
      }));
    }
    const cancelOnBlur = () => {
      stopEdgeScroll();
      setDraggingAttr(false);
      press = null;
      cancelSelection();
    };
    const finishSelection = event => {
      if (!selectionStart || event.button !== 0) return;
      const selectedByDrag = Math.abs(event.clientX - selectionStart.x) > 3
        || Math.abs(event.clientY - selectionStart.y) > 3;
      cancelSelection();
      if (selectedByDrag || event.detail >= 2) {
        // xterm finalizes mouse selection on document mouseup. At window
        // bubble time its selection is ready and the user gesture is active.
        if (!copySelection()) selectionTimer = window.setTimeout(copySelection, 0);
        if (mouseReporting()) {
          const t = terminalApi.terminal;
          const pos = typeof t?.getSelectionPosition === "function" ? t.getSelectionPosition() : null;
          const screen = snapshotScreen();
          const selText = terminalApi.selection();
          if (pos && screen && selText && selText.trim()) {
            const vp = t.buffer?.active?.viewportY || 0;
            const anchor = {vrow: Math.max(0, pos.start.y - vp), col: pos.start.x};
            const head = {vrow: Math.max(0, pos.end.y - vp), col: Math.max(0, pos.end.x - 1)};
            pinnedSel = {
              vdoc: createVdoc(anchor.col, screen),
              anchor, head,
              start: {col: anchor.col, row: pos.start.y},
              end: {col: head.col, row: pos.end.y},
              text: selText,
              expectDir: 0, expectUntil: 0,
            };
          }
        }
      }
    };
    const pointerUp = event => {
      // Pointerup precedes mouseup, and its detail does not count clicks.
      // Keep a fallback for pointer-only gestures; a real mouseup cancels it.
      if (selectionStart && event.button === 0) {
        selectionTimer = window.setTimeout(() => finishSelection(event), 0);
      }
    };

    const isMac = /mac|iphone|ipad|ipod/i.test(
      (typeof navigator !== "undefined" && (navigator.platform || navigator.userAgent)) || "",
    );
    const hasKeyHandler = typeof terminalApi.terminal?.attachCustomKeyEventHandler === "function";
    if (hasKeyHandler) {
      terminalApi.terminal.attachCustomKeyEventHandler(event => {
        if (disposed) return true;
        if (event.type !== "keydown" && event.type !== "keypress") return true;
        const key = (event.key || "").toLowerCase();
        const activeSel = () => (pinnedSel && pinnedSel.text) ? pinnedSel.text : terminalApi.selection();
        // Ctrl+Shift+C copies selection instead of opening browser DevTools.
        if (event.ctrlKey && event.shiftKey && !event.altKey && !event.metaKey && key === "c") {
          const sel = activeSel();
          if (sel && sel.trim()) {
            if (event.type === "keydown") {
              event.preventDefault?.();
              copySelection(pinnedSel?.text || undefined);
            }
            return false;
          }
          return true;
        }
        // Selection-aware plain Ctrl+C copies & clears selection; without a selection sends ^C.
        if (event.ctrlKey && !event.shiftKey && !event.altKey && !event.metaKey && key === "c") {
          const sel = activeSel();
          if (sel && sel.trim()) {
            if (event.type === "keydown") {
              event.preventDefault?.();
              copySelection(pinnedSel?.text || undefined);
              clearPinned();
              terminalApi.terminal?.clearSelection?.();
            }
            return false;
          }
          return true;
        }
        // On non-Mac, let Ctrl+V and Ctrl+Shift+V reach the browser so native paste runs.
        if (!isMac && event.ctrlKey && !event.altKey && !event.metaKey && key === "v") {
          return false;
        }
        if (event.type === "keydown" && pinnedSel && !event.ctrlKey && !event.altKey && !event.metaKey
            && !MODIFIER_KEYS.has(event.key)) {
          clearPinned();
        }
        return true;
      });
    }

    const csrfToken = () => {
      const cookies = (typeof document.cookie === "string" ? document.cookie : "").split(";");
      for (const part of cookies) {
        const [name, ...rest] = part.trim().split("=");
        if (name === "termdeck_csrf" || name === "__Host-termdeck_csrf") {
          return decodeURIComponent(rest.join("="));
        }
      }
      return "";
    };

    const randomUploadId = () => {
      const bytes = new Uint8Array(16);
      if (typeof crypto !== "undefined" && typeof crypto.getRandomValues === "function") {
        crypto.getRandomValues(bytes);
      } else {
        for (let i = 0; i < 16; i += 1) bytes[i] = Math.floor(Math.random() * 256);
      }
      return Array.from(bytes, b => b.toString(16).padStart(2, "0")).join("");
    };

    const isSupportedMagic = bytes => {
      if (bytes.length >= 8 && bytes[0] === 0x89 && bytes[1] === 0x50 && bytes[2] === 0x4e
          && bytes[3] === 0x47 && bytes[4] === 0x0d && bytes[5] === 0x0a && bytes[6] === 0x1a && bytes[7] === 0x0a) {
        return "image/png";
      }
      if (bytes.length >= 3 && bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff) {
        return "image/jpeg";
      }
      if (bytes.length >= 12 && bytes[0] === 0x52 && bytes[1] === 0x49 && bytes[2] === 0x46 && bytes[3] === 0x46
          && bytes[8] === 0x57 && bytes[9] === 0x45 && bytes[10] === 0x42 && bytes[11] === 0x50) {
        return "image/webp";
      }
      if (bytes.length >= 6 && bytes[0] === 0x47 && bytes[1] === 0x49 && bytes[2] === 0x46 && bytes[3] === 0x38
          && (bytes[4] === 0x37 || bytes[4] === 0x39) && bytes[5] === 0x61) {
        return "image/gif";
      }
      return "";
    };

    const normalizeImageBytes = async file => {
      const raw = new Uint8Array(await file.arrayBuffer());
      const detected = isSupportedMagic(raw);
      if (detected) return {bytes: raw, mediaType: detected};
      if (typeof createImageBitmap === "function" && typeof document.createElement === "function") {
        const bitmap = await createImageBitmap(file);
        try {
          const canvas = document.createElement("canvas");
          canvas.width = bitmap.width;
          canvas.height = bitmap.height;
          const ctx = canvas.getContext("2d");
          if (ctx) {
            ctx.drawImage(bitmap, 0, 0);
            const blob = await new Promise(resolve => canvas.toBlob(resolve, "image/png"));
            if (blob) {
              const converted = new Uint8Array(await blob.arrayBuffer());
              if (isSupportedMagic(converted)) return {bytes: converted, mediaType: "image/png"};
            }
          }
        } finally {
          bitmap.close?.();
        }
      }
      throw new Error("Unsupported image format.");
    };

    const uploadSingleFile = async (file, index, total) => {
      if (!file || !file.size) throw new Error("Clipboard image is empty.");
      if (file.size > MAX_IMAGE_BYTES) throw new Error("Image is too large (max 16 MiB).");
      const {bytes, mediaType} = await normalizeImageBytes(file);
      if (!bytes.length) throw new Error("Clipboard image is empty.");
      if (bytes.length > MAX_IMAGE_BYTES) throw new Error("Image is too large (max 16 MiB).");

      const url = options.uploadImageUrl();
      const csrf = csrfToken();
      const prefix = total > 1 ? `Uploading image ${index + 1}/${total}…` : "Uploading image…";

      if (bytes.length <= CHUNK_BYTES) {
        showCopyNotice(prefix, false, false);
        const headers = {"Content-Type": mediaType, Accept: "application/json"};
        if (csrf) headers["X-TermDeck-CSRF"] = csrf;
        const response = await window.fetch(url, {
          method: "POST",
          credentials: "same-origin",
          cache: "no-store",
          headers,
          body: bytes,
        });
        const payload = await response.json().catch(() => ({}));
        if (!response.ok || payload.ok !== true || typeof payload.path !== "string") {
          throw new Error(payload.error || `Upload failed (${response.status})`);
        }
        return payload.path;
      }

      const uploadId = randomUploadId();
      let offset = 0;
      let finalPath = "";
      while (offset < bytes.length) {
        if (disposed) throw new Error("Terminal closed during upload.");
        const end = Math.min(bytes.length, offset + CHUNK_BYTES);
        const isFinal = end >= bytes.length;
        const pct = Math.min(99, Math.round((offset / bytes.length) * 100));
        showCopyNotice(`${prefix} ${pct}%`, false, false);
        const headers = {
          "Content-Type": "application/octet-stream",
          Accept: "application/json",
          "X-TermDeck-Upload-Id": uploadId,
          "X-TermDeck-Upload-Offset": String(offset),
          "X-TermDeck-Upload-Final": isFinal ? "1" : "0",
        };
        if (csrf) headers["X-TermDeck-CSRF"] = csrf;
        const response = await window.fetch(url, {
          method: "POST",
          credentials: "same-origin",
          cache: "no-store",
          headers,
          body: bytes.subarray(offset, end),
        });
        const payload = await response.json().catch(() => ({}));
        if (!response.ok || payload.ok !== true) {
          throw new Error(payload.error || `Upload failed (${response.status})`);
        }
        offset = end;
        if (isFinal) {
          if (typeof payload.path !== "string") throw new Error("Upload did not return a path.");
          finalPath = payload.path;
        }
      }
      return finalPath;
    };

    const uploadAndPasteImages = async files => {
      if (disposed || !files.length || typeof options.uploadImageUrl !== "function") return;
      if (typeof options.isController === "function" && !options.isController()) {
        showCopyNotice("Click the terminal to take control before pasting an image.", false, false);
        return;
      }
      try {
        const paths = [];
        for (let i = 0; i < files.length; i += 1) {
          if (disposed) return;
          paths.push(await uploadSingleFile(files[i], i, files.length));
        }
        if (disposed) return;
        if (typeof options.isController === "function" && !options.isController()) {
          showCopyNotice("Terminal control changed before image could be pasted.", false, false);
          return;
        }
        terminalApi.paste?.(paths.join(" "));
        showCopyNotice(paths.length === 1 ? "Image pasted" : `${paths.length} images pasted`, false, false);
      } catch (error) {
        if (!disposed) {
          const message = error && typeof error.message === "string" ? error.message : "upload error";
          showCopyNotice(`Image paste failed: ${message}`, false, false);
        }
      }
    };

    const extractClipboardImages = data => {
      if (!data) return [];
      const found = [];
      const items = Array.from(data.items || []);
      for (const item of items) {
        if (item && item.kind === "file" && typeof item.type === "string" && item.type.startsWith("image/")) {
          const file = item.getAsFile?.();
          if (file) found.push(file);
        }
      }
      if (!found.length) {
        for (const file of Array.from(data.files || [])) {
          if (file && ((typeof file.type === "string" && file.type.startsWith("image/"))
              || (typeof file.name === "string" && DROP_IMAGE_NAME_RE.test(file.name)))) {
            found.push(file);
          }
        }
      }
      return found;
    };

    const readClipboardApiImages = async () => {
      if (typeof navigator.clipboard?.read !== "function") return [];
      const found = [];
      for (const item of await navigator.clipboard.read()) {
        const type = (item.types || []).find(value => typeof value === "string" && value.startsWith("image/"));
        if (type) found.push(await item.getType(type));
      }
      return found;
    };

    const onPaste = event => {
      if (disposed || typeof options.uploadImageUrl !== "function") return;
      const data = event.clipboardData;
      if (!data) return;
      const images = extractClipboardImages(data);
      if (!images.length) {
        // Ctrl+Shift+V pastes plain text only: browsers hide an image-only
        // clipboard from the event, so read it through the Clipboard API.
        const bare = typeof data.getData === "function" ? (data.getData("text/plain") || "") : "";
        if (!bare.trim() && typeof navigator.clipboard?.read === "function") {
          readClipboardApiImages().then(
            files => { if (files.length) void uploadAndPasteImages(files.slice(0, MAX_DROP_IMAGES)); },
            () => showCopyNotice("Browser blocked screenshot paste. Allow clipboard access or press Ctrl+V.", false, false),
          );
        }
        return;
      }
      const plainText = typeof data.getData === "function" ? (data.getData("text/plain") || "") : "";
      const trimmed = plainText.trim();
      // Preserve rich-text / spreadsheet pastes (e.g. Excel) that place both real text and an image preview.
      if (trimmed && !IMAGE_NAME_RE.test(trimmed)) return;
      event.preventDefault?.();
      event.stopImmediatePropagation?.();
      void uploadAndPasteImages(images.slice(0, MAX_DROP_IMAGES));
    };

    const onDragOver = event => {
      if (disposed || typeof options.uploadImageUrl !== "function") return;
      const types = Array.from(event.dataTransfer?.types || []);
      if (types.includes("Files")) {
        event.preventDefault?.();
        if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
      }
    };

    const onDrop = event => {
      if (disposed || typeof options.uploadImageUrl !== "function") return;
      const files = Array.from(event.dataTransfer?.files || []).filter(
        file => file && ((typeof file.type === "string" && file.type.startsWith("image/"))
          || (typeof file.name === "string" && DROP_IMAGE_NAME_RE.test(file.name))),
      );
      if (!files.length) return;
      event.preventDefault?.();
      event.stopPropagation?.();
      void uploadAndPasteImages(files.slice(0, MAX_DROP_IMAGES));
    };

    host.addEventListener("pointerdown", selectionDown);
    host.addEventListener("mousedown", selectionDown);
    host.addEventListener("mousedown", pressDown, true);
    host.addEventListener("wheel", onHostWheelCapture, true);
    host.addEventListener("mousemove", onHostHoverBubble);
    window.addEventListener("mousemove", pressMove, true);
    window.addEventListener("mouseup", pressUp, true);
    if (typeof options.uploadImageUrl === "function") {
      host.addEventListener("paste", onPaste, true);
      host.addEventListener("dragover", onDragOver);
      host.addEventListener("drop", onDrop);
    }
    window.addEventListener("pointerup", pointerUp);
    window.addEventListener("mouseup", finishSelection);
    window.addEventListener("pointercancel", cancelSelection);
    window.addEventListener("blur", cancelOnBlur);

    return () => {
      disposed = true;
      stopEdgeScroll();
      setDraggingAttr(false);
      press = null;
      clearPinned();
      cancelSelection();
      window.clearTimeout(copyNoticeTimer);
      host.removeEventListener("pointerdown", selectionDown);
      host.removeEventListener("mousedown", selectionDown);
      host.removeEventListener("mousedown", pressDown, true);
      host.removeEventListener("wheel", onHostWheelCapture, true);
      host.removeEventListener("mousemove", onHostHoverBubble);
      window.removeEventListener("mousemove", pressMove, true);
      window.removeEventListener("mouseup", pressUp, true);
      if (typeof options.uploadImageUrl === "function") {
        host.removeEventListener("paste", onPaste, true);
        host.removeEventListener("dragover", onDragOver);
        host.removeEventListener("drop", onDrop);
      }
      window.removeEventListener("pointerup", pointerUp);
      window.removeEventListener("mouseup", finishSelection);
      window.removeEventListener("pointercancel", cancelSelection);
      window.removeEventListener("blur", cancelOnBlur);
      if (hasKeyHandler) {
        terminalApi.terminal.attachCustomKeyEventHandler(() => true);
      }
      for (const sub of subscriptions) {
        try { sub?.dispose?.(); } catch (_ignored) {}
      }
      copyRetry.removeEventListener("click", onRetryClick);
      try { oscHandler?.dispose?.(); } catch (_ignored) {}
      copyManual.removeEventListener("click", onManualClick);
      manualClose.removeEventListener("click", onManualClose);
      copyNotice.remove();
      manualPanel.remove();
    };
  },
};
