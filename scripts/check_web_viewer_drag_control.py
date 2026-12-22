#!/usr/bin/env python3
"""Two-client control & alt-screen check (t1000-ljs):
1. A smaller viewer must preserve all alt-screen rows (no fitViewport truncation).
2. A viewer's plain upward drag selects and copies locally without stealing control,
   resizing the pane, resetting either client, or losing rows on either client.
3. A plain click in the viewer claims control and promptly demotes the old controller.
4. A controller's plain upward drag copies without losing rows or leaking SGR drags.

The fixture uses a synthetic saved conversation, private CODEX_HOME, and a local
disabled provider. It never reads login credentials or sends a model request.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import uuid

from playwright.sync_api import sync_playwright

import check_web_terminal_browser as proof

WIRE = r"""(() => {
  const Native = WebSocket;
  window.__wsLog = [];
  window.__resets = 0;
  function Socket(...args) {
    const ws = new Native(...args);
    const rec = {url: args[0], sent: [], recvEvents: []};
    window.__wsLog.push(rec);
    const send = ws.send.bind(ws);
    ws.send = value => {
      if (typeof value === 'string') {
        try { rec.sent.push({kind: 'json', data: JSON.parse(value)}); }
        catch (_) { rec.sent.push({kind: 'text', data: value}); }
      } else {
        const u8 = new Uint8Array(value);
        const body = Array.from(u8.slice(9), b => (b >= 32 && b < 127) ? String.fromCharCode(b) : '\\x' + b.toString(16).padStart(2, '0')).join('');
        rec.sent.push({kind: 'bin', type: u8[0], body: body.slice(0, 120)});
      }
      return send(value);
    };
    ws.addEventListener('message', e => {
      if (typeof e.data === 'string') {
        try {
          const v = JSON.parse(e.data);
          if (v.type === 'reset') window.__resets += 1;
          if (v.type !== 'pong') rec.recvEvents.push(v);
        } catch (_) {}
      }
    });
    return ws;
  }
  Socket.prototype = Native.prototype;
  Object.setPrototypeOf(Socket, Native);
  window.WebSocket = Socket;
})();"""


def xclip_get() -> str:
    r = subprocess.run(
        ["xclip", "-o", "-selection", "clipboard", "-t", "text/plain"],
        capture_output=True, text=True,
    )
    return r.stdout if r.returncode == 0 else ""


def xclip_set(text: str, timeout: float = 3.0) -> None:
    subprocess.run(["xclip", "-i", "-selection", "clipboard"], input=text, text=True, check=True)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if xclip_get() == text:
            return
        time.sleep(0.02)


def conversation(home: Path, cwd: Path) -> str:
    identity = str(uuid.uuid4())
    stamp = "2026-09-30T00:00:00Z"
    message = "\n".join(
        f"CODEX_SCROLL_ROW_{i:04d} disposable conversation text alpha beta"
        for i in range(250)
    )
    records = [
        {"type": "session_meta", "payload": {
            "id": identity, "timestamp": stamp, "cwd": str(cwd),
            "originator": "codex_cli_rs", "cli_version": "0.172.0",
            "source": "cli", "model_provider": "fixture",
        }},
        {"type": "response_item", "payload": {
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "DISPOSABLE_PROMPT_DO_NOT_RECALL"}],
        }},
        {"type": "response_item", "payload": {
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": message}],
        }},
        {"type": "event_msg", "payload": {
            "type": "user_message", "message": "DISPOSABLE_PROMPT_DO_NOT_RECALL",
            "images": [], "local_images": [], "text_elements": [],
        }},
        {"type": "event_msg", "payload": {
            "type": "agent_message", "message": message, "phase": "final_answer",
        }},
    ]
    directory = home / "sessions/2026/09/30"
    directory.mkdir(mode=0o700, parents=True)
    (directory / f"rollout-2026-09-30T00-00-00-{identity}.jsonl").write_text(
        "".join(json.dumps({"timestamp": stamp, **r}) + "\n" for r in records)
    )
    (home / "config.toml").write_text(
        'model_provider="fixture"\nmodel="fixture"\n'
        '[model_providers.fixture]\nname="Fixture"\n'
        'base_url="http://127.0.0.1:1"\nwire_api="responses"\nrequires_openai_auth=false\n'
        '[features]\nremote_models=false\n'
        '[tui]\nscreen_reader_detection_done=true\n'
        'status_line=["model-with-reasoning","current-dir"]\n'
        'status_line_use_colors=true\nsidebar_width_percent=57\n'
        '[projects.' + json.dumps(str(cwd)) + ']\ntrust_level="trusted"\n'
    )
    return identity


FLOOD_TUI = r"""
import os, sys, select, termios, tty
tty.setraw(0)
log = open(sys.argv[1], 'ab', buffering=0)
sys.stdout.write('\x1b[?1049h\x1b[?1003h\x1b[?1006h\x1b[?2004h')
while True:
    try:
        rows = max(4, os.get_terminal_size(1).lines - 2)
    except OSError:
        rows = 20
    lines = ['\x1b[H']
    for i in range(rows):
        lines.append('CODEX_SCROLL_ROW_%04d busy tui static text to select here\x1b[K\r\n' % (i + 200))
    lines.append('\x1b[J')
    sys.stdout.write(''.join(lines))
    sys.stdout.flush()
    r, _, _ = select.select([0], [], [], 0.03)
    if r:
        data = os.read(0, 65536)
        if not data:
            break
        log.write(data)
"""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-binary", type=Path, required=True)
    parser.add_argument("--codex-binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--flood", action="store_true", help="use a busy mouse-reporting TUI instead of codex")
    parser.add_argument("--chromium", type=Path, default=Path("/usr/bin/brave"))
    args = parser.parse_args()
    binary, codex = args.server_binary.resolve(), args.codex_binary.resolve()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    runtime = proof.ROOT / ".termdeck/qa"
    runtime.mkdir(mode=0o700, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="vdc-", dir=runtime))
    result = {
        "checks": {},
        "binary_sha256": proof.sha256_file(binary),
        "codex_sha256": proof.sha256_file(codex),
        "mode": "flood" if args.flood else "codex-local",
    }
    server = tmux = None
    env = os.environ.copy()
    try:
        home = root / "home"
        ch = root / "codex"
        for d in (home / ".config", home / ".local/share", home / ".cache", ch, root / "tmux", root / "auth-parent"):
            d.mkdir(mode=0o700, parents=True, exist_ok=True)
        identity = conversation(ch, root)
        logger = root / "logger.py"
        logger.write_text(
            "import os,tty,sys\nfrom pathlib import Path\ntty.setraw(0)\n"
            "os.write(1,b'\\x1b[?1049l\\r\\nSTALE_SHELL_READY\\r\\n')\n"
            "while True:\n b=os.read(0,65536)\n if not b:break\n"
            " with Path(sys.argv[1]).open('ab',buffering=0) as f:f.write(b)\n"
        )
        db, auth = root / "sessions.sqlite3", root / "auth-parent/auth"
        tmux, t1000 = proof.write_wrappers(root / "bin", home=home, tmux_tmpdir=root / "tmux", python=Path(sys.executable))
        env.update(
            HOME=str(home), CODEX_HOME=str(ch),
            XDG_CONFIG_HOME=str(home / ".config"),
            XDG_DATA_HOME=str(home / ".local/share"),
            XDG_CACHE_HOME=str(home / ".cache"),
            TMUX_TMPDIR=str(root / "tmux"),
            PYTHONPATH=str(proof.ROOT),
            PATH=f"{root / 'bin'}:/usr/local/bin:/usr/bin:/bin",
            PYTHONNOUSERSITE="1",
        )
        for k in ("TMUX", "TMUX_PANE", "TERMDECK_STATE_ROOT", "TERMDECK_TMUX_RUNTIME", "TERMDECK_TMUX_IDENTITY", "OPENAI_API_KEY"):
            env.pop(k, None)
        if args.flood:
            (root / "flood.py").write_text(FLOOD_TUI)
            command = shlex.join([sys.executable, str(root / "flood.py"), str(root / "flood.in")])
        else:
            command = (
                shlex.join([str(codex), "--no-daemon", "resume", identity])
                + "; exec "
                + shlex.join([sys.executable, str(logger), str(root / "stale.raw")])
            )
        tabs = {}
        for label, cmd in [("Codex", command), ("Other", shlex.join([sys.executable, str(logger), str(root / "other.raw")]))]:
            payload = proof.run_json([
                str(t1000), "new", "--db", str(db), "--cwd", str(root),
                "--window-id", "win-scroll", "--window-title", "Scroll",
                "--name", label, "--command", cmd,
            ], env=env)
            tabs[label] = payload["tabs"][0]["id"]
        result["codex_version"] = subprocess.run(
            [str(codex), "--version"], env=env, text=True, capture_output=True, check=True,
        ).stdout.strip()
        origin = f"http://127.0.0.1:{proof.free_port()}"
        secret = proof.invitation(binary, auth, "Scroll fixture")
        with (out / "server.log").open("wb") as log:
            server = subprocess.Popen([
                str(binary), "--db", str(db), "--listen", origin[7:],
                "--refresh-ms", "250", "--max-stale-ms", "10000", "--max-connections", "128",
                "--tmux", str(tmux), "--tmux-timeout-ms", "3000", "--t1000", str(t1000),
                "--auth-dir", str(auth), "--host-id", "host-browser-e2e", "--owner-id", "owner-browser-e2e",
                "--allow-insecure-loopback-auth",
            ], env=env, stdout=log, stderr=log, start_new_session=True)
        proof.wait_http(origin + "/_termdeck/healthz")
        cookies = proof.pair_cookies(origin, secret)
        secret = ""

        with sync_playwright() as pw:
            browser = pw.chromium.launch(
                executable_path=str(args.chromium), headless=False,
                args=["--no-sandbox", "--disable-dev-shm-usage", "--no-first-run"],
            )
            ctx = browser.new_context(viewport={"width": 1280, "height": 800})
            ctx.add_cookies(cookies)
            ctx.add_init_script(WIRE)
            page = ctx.new_page()
            page.set_default_timeout(20000)
            errors: list[str] = []
            page.on("pageerror", lambda e: errors.append(f"main: {str(e)[:200]}"))
            flow = result["flow"] = {}

            codex_tab = tabs["Codex"]

            def info(pg):
                return pg.evaluate("""(tabId) => {
                  const host = document.querySelector('#terminal-xterm');
                  const a = host.termdeckTerminal;
                  const t = a.terminal;
                  const txt = a.readBuffer();
                  const rows = [...txt.matchAll(/CODEX_SCROLL_ROW_(\\d+)/g)].map(m => Number(m[1]));
                  const noticeEl = document.querySelector('.terminal-copy-notice span');
                  const noticeWrap = document.querySelector('.terminal-copy-notice');
                  const rec = (window.__wsLog || []).find(r => r.url.includes(tabId));
                  return {
                    cols: t.cols,
                    rows: t.rows,
                    state: document.querySelector('#terminal-status').dataset.state,
                    mouse: t.modes.mouseTrackingMode,
                    buf: t.buffer.active.type,
                    rowCount: rows.length,
                    minRow: rows.length ? Math.min(...rows) : -1,
                    maxRow: rows.length ? Math.max(...rows) : -1,
                    resets: window.__resets || 0,
                    wsSent: rec ? rec.sent.length : 0,
                    notice: noticeEl ? noticeEl.textContent : '',
                    noticeHidden: noticeWrap ? noticeWrap.hidden : true,
                  };
                }""", codex_tab)

            def ws_since(pg, index: int):
                return pg.evaluate(
                    "([tabId, idx]) => ((window.__wsLog || []).find(r => r.url.includes(tabId))?.sent || []).slice(idx)",
                    [codex_tab, index],
                )

            def row_bounds(pg):
                return pg.evaluate("""() => {
                  const host = document.querySelector('#terminal-xterm');
                  const a = host.termdeckTerminal;
                  const t = a.terminal;
                  const b = t.buffer.active;
                  const hRect = host.getBoundingClientRect();
                  const sRect = t.element.querySelector('.xterm-screen').getBoundingClientRect();
                  const cw = sRect.width / t.cols;
                  const rh = sRect.height / t.rows;
                  const visibleRows = [];
                  for (let y = 0; y < t.rows; y += 1) {
                    const cy = sRect.top + (y + 0.5) * rh;
                    if (cy < hRect.top + 4 || cy > hRect.bottom - 4) continue;
                    const text = b.getLine(b.viewportY + y)?.translateToString(true) || '';
                    if (text.includes('CODEX_SCROLL_ROW_')) visibleRows.push(y);
                  }
                  return {x: sRect.left, y: sRect.top, cw, rh, visibleRows};
                }""")

            def geometry(snap):
                return [snap["cols"], snap["rows"]]

            def row_sig(snap):
                return [snap["rowCount"], snap["minRow"], snap["maxRow"]]

            ready_marker = "CODEX_SCROLL_ROW_0200" if args.flood else "CODEX_SCROLL_ROW_024"
            ready_js = f"() => !!document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer().includes({ready_marker!r})"
            page.goto(origin + "/scroll/t/" + tabs["Codex"])
            proof.wait_until(lambda: page.evaluate(ready_js), timeout=30, detail="main ready")
            page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.focus()")
            proof.wait_until(
                lambda: page.evaluate("document.querySelector('#terminal-status').dataset.state") == "live",
                timeout=20, detail="main live",
            )
            page.wait_for_timeout(800)

            if not args.flood:
                mb = page.locator("#terminal-xterm .xterm-screen").bounding_box()
                page.mouse.move(mb["x"] + mb["width"] * 0.4, mb["y"] + mb["height"] * 0.4)
                for _ in range(15):
                    page.mouse.wheel(0, -120)
                    page.wait_for_timeout(40)
                page.wait_for_timeout(800)

            ctx2 = browser.new_context(viewport={"width": 900, "height": 520})
            ctx2.add_cookies(cookies)
            ctx2.add_init_script(WIRE)
            peer = ctx2.new_page()
            peer.set_default_timeout(20000)
            peer.on("pageerror", lambda e: errors.append(f"peer: {str(e)[:200]}"))
            peer.goto(origin + "/scroll/t/" + tabs["Codex"])
            proof.wait_until(
                lambda: peer.evaluate("() => !!document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer().includes('CODEX_SCROLL_ROW_')"),
                timeout=20, detail="peer ready",
            )
            peer.wait_for_timeout(1500)

            initial_main = info(page)
            initial_peer = info(peer)
            main_geo = geometry(initial_main)
            flow["initial"] = {"main": initial_main, "peer": initial_peer}
            flow["viewer_preserves_alt_screen_rows"] = (
                initial_main["rowCount"] >= 15
                and row_sig(initial_peer) == row_sig(initial_main)
            )

            # Path 2 & 3: Viewer plain upward drag copies locally without stealing control or resizing.
            rb = row_bounds(peer)
            vrows = rb["visibleRows"]
            r_lo = vrows[1] if len(vrows) >= 6 else vrows[0]
            r_hi = vrows[min(len(vrows) - 2, 7)] if len(vrows) >= 3 else vrows[-1]
            xclip_set("BEFORE_VIEWER")
            peer_ws0 = initial_peer["wsSent"]
            peer.mouse.move(rb["x"] + rb["cw"] * 38, rb["y"] + rb["rh"] * (r_hi + 0.5))
            peer.mouse.down()
            peer.mouse.move(rb["x"] + rb["cw"] * 4, rb["y"] + rb["rh"] * (r_lo + 0.5), steps=15)
            peer.wait_for_timeout(300)
            peer.mouse.up()
            peer.wait_for_timeout(1000)

            sel = peer.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.selection()")
            clip_viewer = xclip_get()
            after_drag_main = info(page)
            after_drag_peer = info(peer)
            peer_drag_sent = ws_since(peer, peer_ws0)
            peer_drag_control_frames = [
                f for f in peer_drag_sent
                if f.get("kind") == "json" and f.get("data", {}).get("type") in ("focus", "resize")
            ]
            flow["viewer_drag"] = {
                "rows": [r_hi, r_lo],
                "selection": sel[:80],
                "clipboard": clip_viewer[:80],
                "after": {"main": after_drag_main, "peer": after_drag_peer},
                "control_frames": peer_drag_control_frames,
            }
            flow["viewer_drag_copies"] = (
                bool(sel)
                and "CODEX_SCROLL_ROW_" in sel
                and clip_viewer.startswith(sel[:20])
                and "Selection copied" in after_drag_peer["notice"]
            )
            flow["viewer_drag_keeps_control_and_geometry"] = (
                after_drag_main["state"] == "live"
                and after_drag_peer["state"] == "viewer"
                and geometry(after_drag_main) == main_geo
                and geometry(after_drag_peer) == main_geo
                and row_sig(after_drag_main) == row_sig(initial_main)
                and row_sig(after_drag_peer) == row_sig(initial_peer)
                and after_drag_main["resets"] == initial_main["resets"]
                and after_drag_peer["resets"] == initial_peer["resets"]
                and not peer_drag_control_frames
            )

            # Path 4: Plain click (no drag) in the viewer claims control and demotes main.
            peer.mouse.click(rb["x"] + rb["cw"] * 20, rb["y"] + rb["rh"] * (r_lo + 0.5))
            deadline = time.monotonic() + 4.0
            while time.monotonic() < deadline:
                cur_peer = info(peer)
                cur_main = info(page)
                if cur_peer["state"] == "live" and cur_main["state"] == "viewer":
                    break
                peer.wait_for_timeout(150)
            peer.wait_for_timeout(600)
            after_click = {"main": info(page), "peer": info(peer)}
            flow["viewer_click"] = after_click
            flow["viewer_click_claims_control"] = (
                after_click["peer"]["state"] == "live"
                and after_click["main"]["state"] == "viewer"
            )

            # Path 5: Now as controller, peer plain upward drag copies without row loss or SGR leaks.
            proof.wait_until(
                lambda: peer.evaluate("() => !!document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer().includes('CODEX_SCROLL_ROW_')"),
                timeout=15, detail="controller rows visible",
            )
            peer.wait_for_timeout(500)
            ctrl_pre = info(peer)
            rb2 = row_bounds(peer)
            vrows2 = rb2["visibleRows"]
            c_lo = vrows2[1] if len(vrows2) >= 5 else vrows2[0]
            c_hi = vrows2[min(len(vrows2) - 2, 6)] if len(vrows2) >= 3 else vrows2[-1]
            xclip_set("BEFORE_CTRL")
            ctrl_ws0 = ctrl_pre["wsSent"]
            peer.mouse.move(rb2["x"] + rb2["cw"] * 38, rb2["y"] + rb2["rh"] * (c_hi + 0.5))
            peer.mouse.down()
            peer.mouse.move(rb2["x"] + rb2["cw"] * 4, rb2["y"] + rb2["rh"] * (c_lo + 0.5), steps=15)
            peer.wait_for_timeout(300)
            peer.mouse.up()
            peer.wait_for_timeout(800)

            csel = peer.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.selection()")
            clip_ctrl = xclip_get()
            ctrl_after = info(peer)
            ctrl_sent = ws_since(peer, ctrl_ws0)
            ctrl_sgr_leaks = [
                f for f in ctrl_sent
                if f.get("kind") == "bin" and ("[<0;" in f.get("body", "") or "[<32;" in f.get("body", ""))
            ]
            flow["controller_drag"] = {
                "rows": [c_hi, c_lo],
                "selection": csel[:80],
                "clipboard": clip_ctrl[:80],
                "pre": ctrl_pre,
                "after": ctrl_after,
                "sgr_leaks": ctrl_sgr_leaks,
            }
            flow["controller_drag_up_copies_without_loss"] = (
                bool(csel)
                and "CODEX_SCROLL_ROW_" in csel
                and clip_ctrl.startswith(csel[:20])
                and row_sig(ctrl_after) == row_sig(ctrl_pre)
                and ctrl_after["resets"] == ctrl_pre["resets"]
                and not ctrl_sgr_leaks
            )
            flow["page_errors"] = errors
            if errors:
                result["failure"] = f"page errors: {errors[0]}"
            browser.close()
    except Exception as exc:
        result["failure"] = type(exc).__name__ + ": " + str(exc).splitlines()[0][:300]
    finally:
        if server:
            os.killpg(server.pid, signal.SIGTERM)
            server.wait(timeout=15)
        if tmux:
            subprocess.run([str(tmux), "kill-server"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
        shutil.rmtree(root, ignore_errors=True)
        (out / "result.json").write_text(json.dumps(result, indent=2) + "\n")

    flow = result.get("flow", {})
    path_keys = (
        "viewer_preserves_alt_screen_rows",
        "viewer_drag_copies",
        "viewer_drag_keeps_control_and_geometry",
        "viewer_click_claims_control",
        "controller_drag_up_copies_without_loss",
    )
    paths = {k: bool(flow.get(k)) for k in path_keys}
    print(json.dumps({
        "checks": paths,
        "failed_paths": sum(not v for v in paths.values()),
        "total_paths": len(paths),
        "detail": flow,
        "failure": result.get("failure"),
    }, indent=1))
    return int("failure" in result)


if __name__ == "__main__":
    raise SystemExit(main())
