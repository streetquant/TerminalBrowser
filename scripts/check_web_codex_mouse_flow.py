#!/usr/bin/env python3
"""Real Codex mouse flow (wheel, plain drag, Shift+drag, copy) in a disposable authenticated web app.

The fixture has a synthetic saved conversation, private CODEX_HOME and a local
disabled provider. It never reads login credentials or sends a model request.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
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
  window.scrollSockets = [];
  function Socket(...args) {
    const ws = new Native(...args); scrollSockets.push(ws); ws.frames = []; ws.events = []; ws.timings = [];
    const send = ws.send.bind(ws);
    ws.send = value => { if (typeof value !== 'string') { ws.frames.push([...new Uint8Array(value)]); ws.timings.push({kind:"sent",at:performance.now()}); } send(value); };
    ws.addEventListener('message', e => {
      ws.timings.push({kind:typeof e.data === 'string'?'event':'output',at:performance.now()});
      if (typeof e.data === 'string') { const v = JSON.parse(e.data); ws.events.push(v); if(v.control) ws.control=v.control; }
    });
    return ws;
  }
  Socket.prototype = Native.prototype; Object.setPrototypeOf(Socket, Native);
  window.WebSocket = Socket;
})();"""


def conversation(home: Path, cwd: Path) -> str:
    identity = str(uuid.uuid4())
    stamp = "2026-09-30T00:00:00Z"
    message = "\n".join(f"CODEX_SCROLL_ROW_{i:04d} disposable conversation text" for i in range(250))
    records = [
        {"type": "session_meta", "payload": {"id": identity, "timestamp": stamp, "cwd": str(cwd),
            "originator": "codex_cli_rs", "cli_version": "0.159.0", "source": "cli", "model_provider": "fixture"}},
        {"type": "response_item", "payload": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "DISPOSABLE_PROMPT_DO_NOT_RECALL"}]}},
        {"type": "response_item", "payload": {"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": message}]}},
        {"type": "event_msg", "payload": {"type": "user_message", "message": "DISPOSABLE_PROMPT_DO_NOT_RECALL",
            "images": [], "local_images": [], "text_elements": []}},
        {"type": "event_msg", "payload": {"type": "agent_message", "message": message, "phase": "final_answer"}},
    ]
    directory = home / "sessions/2026/09/30"
    directory.mkdir(mode=0o700, parents=True)
    (directory / f"rollout-2026-09-30T00-00-00-{identity}.jsonl").write_text(
        "".join(json.dumps({"timestamp": stamp, **r}) + "\n" for r in records))
    (home / "config.toml").write_text(
        'model_provider="fixture"\nmodel="fixture"\n[model_providers.fixture]\nname="Fixture"\n'
        'base_url="http://127.0.0.1:1"\nwire_api="responses"\nrequires_openai_auth=false\n'
        '[features]\nremote_models=false\n[projects.' + json.dumps(str(cwd)) + ']\ntrust_level="trusted"\n')
    return identity


FLOOD_TUI = r"""
import os, sys, time, select, termios, tty
tty.setraw(0)
log = open(sys.argv[1], 'ab', buffering=0)
sys.stdout.write('\x1b[?1049h\x1b[?1003h\x1b[?1006h\x1b[?2004h')
n = 0
while True:
    n += 1
    lines = ['\x1b[H']
    for i in range(30):
        lines.append('CODEX_SCROLL_ROW_%04d busy tui frame %06d some padding text to select\r\n' % (i + 200, n))
    sys.stdout.write(''.join(lines)); sys.stdout.flush()
    r, _, _ = select.select([0], [], [], 0.016)
    if r:
        data = os.read(0, 65536)
        if not data: break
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
    out = args.output.resolve(); out.mkdir(parents=True, exist_ok=True)
    runtime = proof.ROOT / ".termdeck/qa"; runtime.mkdir(mode=0o700, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="cs-", dir=runtime))
    result = {"checks": {}, "binary_sha256": proof.sha256_file(binary), "codex_sha256": proof.sha256_file(codex)}
    server = tmux = None
    env = os.environ.copy()
    try:
        home = root / "home"; ch = root / "codex"
        for d in (home / ".config", home / ".local/share", home / ".cache", ch, root / "tmux", root / "auth-parent"):
            d.mkdir(mode=0o700, parents=True, exist_ok=True)
        identity = conversation(ch, root)
        logger = root / "logger.py"
        logger.write_text("import os,tty,sys\nfrom pathlib import Path\ntty.setraw(0)\nos.write(1,b'\\x1b[?1049l\\r\\nSTALE_SHELL_READY\\r\\n')\nwhile True:\n b=os.read(0,65536)\n if not b:break\n with Path(sys.argv[1]).open('ab',buffering=0) as f:f.write(b)\n")
        db, auth = root / "sessions.sqlite3", root / "auth-parent/auth"
        tmux, t1000 = proof.write_wrappers(root / "bin", home=home, tmux_tmpdir=root / "tmux", python=Path(sys.executable))
        env.update(HOME=str(home), CODEX_HOME=str(ch), XDG_CONFIG_HOME=str(home / ".config"),
            XDG_DATA_HOME=str(home / ".local/share"), XDG_CACHE_HOME=str(home / ".cache"), TMUX_TMPDIR=str(root / "tmux"),
            PYTHONPATH=str(proof.ROOT), PATH=f"{root / 'bin'}:/usr/local/bin:/usr/bin:/bin", PYTHONNOUSERSITE="1")
        for k in ("TMUX", "TMUX_PANE", "TERMDECK_STATE_ROOT", "TERMDECK_TMUX_RUNTIME", "TERMDECK_TMUX_IDENTITY", "OPENAI_API_KEY"):
            env.pop(k, None)
        command = shlex.join([str(codex), "--no-daemon", "resume", identity]) + "; exec " + shlex.join([sys.executable, str(logger), str(root / "stale.raw")])
        if args.flood:
            (root / "flood.py").write_text(FLOOD_TUI)
            command = shlex.join([sys.executable, str(root / "flood.py"), str(root / "flood.in")])
        tabs = {}
        for label, cmd in [("Codex", command), ("Other", shlex.join([sys.executable, str(logger), str(root / "other.raw")]))]:
            payload = proof.run_json([str(t1000), "new", "--db", str(db), "--cwd", str(root), "--window-id", "win-scroll",
                "--window-title", "Scroll", "--name", label, "--command", cmd], env=env)
            tabs[label] = payload["tabs"][0]["id"]
        result["codex_version"] = subprocess.run([str(codex), "--version"], env=env, text=True, capture_output=True, check=True).stdout.strip()
        origin = f"http://127.0.0.1:{proof.free_port()}"
        secret = proof.invitation(binary, auth, "Scroll fixture")
        with (out / "server.log").open("wb") as log:
            server = subprocess.Popen([str(binary), "--db", str(db), "--listen", origin[7:], "--refresh-ms", "250",
                "--max-stale-ms", "10000", "--max-connections", "128", "--tmux", str(tmux), "--tmux-timeout-ms", "3000",
                "--t1000", str(t1000), "--auth-dir", str(auth), "--host-id", "host-browser-e2e", "--owner-id", "owner-browser-e2e",
                "--allow-insecure-loopback-auth"], env=env, stdout=log, stderr=log, start_new_session=True)
        proof.wait_http(origin + "/_termdeck/healthz")
        cookies = proof.pair_cookies(origin, secret); secret = ""
        with sync_playwright() as pw:
            browser = pw.chromium.launch(executable_path=str(args.chromium), headless=False, args=["--no-sandbox", "--disable-dev-shm-usage", "--no-first-run"])
            ctx = browser.new_context(viewport={"width": 1200, "height": 700}); ctx.add_cookies(cookies); ctx.add_init_script(WIRE)
            page = ctx.new_page(); page.set_default_timeout(15000)
            errors = []; page.on("pageerror", lambda e: errors.append(str(e)[:200]))
            def check(name, condition=True):
                if not condition:
                    result["diagnostic"] = {"screen": text(), "wire": page.evaluate("scrollSockets.map(s=>({state:s.readyState,frames:s.frames.length,events:s.events.slice(-4)}))")}
                    raise AssertionError(name)
                result["checks"][name] = True
            def wait(js, arg=None):
                proof.wait_until(lambda: page.evaluate(js, arg), timeout=15, detail=js[:100])
            def text():
                return page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.readBuffer()")
            def first_row():
                rows = re.findall(r"CODEX_SCROLL_ROW_(\d+)", text())
                return min(map(int, rows)) if rows else None
            def wheel(delta):
                box = page.locator("#terminal-xterm .xterm-screen").bounding_box()
                page.mouse.move(box["x"] + 60, box["y"] + 100)
                page.mouse.wheel(0, delta); page.wait_for_timeout(100)
            def drag_scroll(edge):
                slider = page.locator(".terminal-scroll-position")
                box = slider.bounding_box()
                if not box: raise AssertionError("application drag track missing")
                x = box["x"] + box["width"] / 2
                page.mouse.move(x, box["y"] + box["height"] / 2)
                page.mouse.down()
                page.mouse.move(x, box["y"] + (8 if edge == "up" else box["height"] - 8), steps=12)
                page.mouse.up()
            def clip():
                r = subprocess.run(["xclip", "-o", "-selection", "clipboard", "-t", "text/plain"], capture_output=True, text=True)
                return r.stdout if r.returncode == 0 else ""
            def box():
                return page.locator("#terminal-xterm .xterm-screen").bounding_box()
            def cell():
                b = box(); cols = page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.dimensions().cols")
                rows = page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.dimensions().rows")
                return b, b["width"] / cols, b["height"] / rows
            def drag(shift=False, row_index=3):
                b, cw, rh = cell()
                if shift: page.keyboard.down("Shift")
                page.mouse.move(b["x"] + cw * 4, b["y"] + rh * (row_index + .5))
                page.mouse.down()
                page.mouse.move(b["x"] + cw * 40, b["y"] + rh * (row_index + .5), steps=12)
                page.mouse.up()
                if shift: page.keyboard.up("Shift")
                page.wait_for_timeout(700)
            def wheel_reports():
                f = root / "flood.in"
                return len(re.findall(rb"\x1b\[<6[45];", f.read_bytes())) if f.exists() else 0
            def scrolls():
                if args.flood:
                    before = wheel_reports()
                    wheel(-240); wheel(-240)
                    page.wait_for_timeout(1500)
                    return wheel_reports() > before
                before = first_row()
                wheel(-240); wheel(-240)
                proof.wait_until(lambda: first_row() != before, timeout=8, detail="wheel moved codex")
                return first_row() != before
            flow = result["flow"] = {}
            page.goto(origin + "/scroll/t/" + tabs["Codex"])
            wait("()=>document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer().includes('%s')" % ("CODEX_SCROLL_ROW_0200" if args.flood else "CODEX_SCROLL_ROW_0249"))
            page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.focus()")
            wait("()=>document.querySelector('#terminal-status').dataset.state==='live'")
            flow["mouse_mode"] = page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.terminal.modes.mouseTrackingMode")
            subprocess.run(["xclip", "-i", "-selection", "clipboard"], input="BEFORE_FLOW", text=True)
            try: flow["wheel_1"] = scrolls()
            except Exception as exc: flow["wheel_1"] = "FAIL " + str(exc)[:80]
            flood_before = (root / "flood.in").stat().st_size if args.flood and (root / "flood.in").exists() else 0
            drag(False)
            if args.flood:
                tail = (root / "flood.in").read_bytes()[flood_before:] if (root / "flood.in").exists() else b""
                flow["app_button_reports_during_plain_drag"] = len([m for m in re.finditer(rb"\x1b\[<(\d+);\d+;\d+([Mm])", tail)
                    if m.group(2) == b"m" or (int(m.group(1)) < 64 and (int(m.group(1)) & 3) != 3)])
            flow["plain_selection"] = page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.selection()")[:60]
            flow["plain_clipboard"] = clip()[:60]
            flow["plain_notice"] = (page.locator(".terminal-copy-notice:visible").first.inner_text() if page.locator(".terminal-copy-notice:visible").count() else "")
            flow["status_after_plain"] = page.evaluate("document.querySelector('#terminal-status').dataset.state")
            try: flow["wheel_2_after_plain_drag"] = scrolls()
            except Exception as exc: flow["wheel_2_after_plain_drag"] = "FAIL " + str(exc)[:80]
            subprocess.run(["xclip", "-i", "-selection", "clipboard"], input="BEFORE_SHIFT", text=True)
            drag(True, 5)
            flow["shift_selection"] = page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.selection()")[:60]
            flow["shift_clipboard"] = clip()[:60]
            try: flow["wheel_3_after_shift_drag"] = scrolls()
            except Exception as exc: flow["wheel_3_after_shift_drag"] = "FAIL " + str(exc)[:80]
            flow["page_errors"] = errors
            browser.close()
    except Exception as exc:
        result["failure"] = type(exc).__name__ + ": " + str(exc).splitlines()[0][:300]
    finally:
        if server:
            os.killpg(server.pid, signal.SIGTERM); server.wait(timeout=15)
        if tmux:
            subprocess.run([str(tmux), "kill-server"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
        shutil.rmtree(root)
        (out / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result.get("flow", result), indent=2) if "failure" not in result else json.dumps(result, indent=2)[:3000])
    return int("failure" in result)


if __name__ == "__main__":
    raise SystemExit(main())
