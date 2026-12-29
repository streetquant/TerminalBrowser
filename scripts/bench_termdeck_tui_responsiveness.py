#!/usr/bin/env python3
"""Isolated end-to-end TermDeck Web + tmux + Chromium responsiveness benchmark.

Measures:
  Part A: Real captured journal ANSI streaming (perplexity, codex_local,
          codex_cli, omp, opencode) through live disposable termdeck-web-server
          + tmux + Playwright Chromium at minimumContrastRatio=4.5.
  Part B: Interactive keystroke echo p95, input ACK p50/max, sent mouse WS
          frames, and received WS output frames/bytes across:
            - Plain_idle (agy-like)
            - CodexLike_hover (?1003h + tiny sync2026 + OSC 0 + hover)
            - HeavyTUI_hover (?1003h + heavy RGB frames + hover)
            - HeavyTUI_hover_4bg (HeavyTUI_hover + 4 warmed background heavy tabs)

Tier-1 composite metric (lower is better, ms):
  termdeck_tui_composite_latency_ms =
    HeavyTUI_hover_4bg.ack_max_ms
    + HeavyTUI_hover_4bg.echo_p95_ms
    + CodexLike_hover.ack_max_ms
    + HeavyTUI_hover.ack_max_ms
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import pwd
import shlex
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time

from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import check_web_terminal_browser as proof  # noqa: E402

JOURNAL_ROOT = ROOT / ".termdeck/state/durability/journals"
LIVE_APPS = {
    "perplexity": "td-4d974aca",
    "codex_local": "td-3c54aa77",
    "codex_cli": "td-5ea38685",
    "omp": "td-ffb960de",
    "opencode": "td-b53dfe3b",
}

ECHO_TUI = r"""
import os, sys, select, termios, tty, time
mode = sys.argv[1]
tty.setraw(0)
if mode in ("mouse_tui", "heavy_tui", "codex_like"):
    os.write(1, b"\x1b[?1049h\x1b[?1003h\x1b[?1006h\x1b[?2004h")
    os.write(1, f"\x1b[1;1HREADY_{mode.upper()}\r\n".encode())
else:
    os.write(1, b"\x1b[?2004h\x1b[1;1HREADY_PLAIN\r\n")
frame = 0
last_anim = time.monotonic()
typed = bytearray()
while True:
    timeout = 0.016 if mode != "plain" else 0.05
    r, _, _ = select.select([0], [], [], timeout)
    now = time.monotonic()
    if mode == "codex_like" and now - last_anim >= 0.025:
        last_anim = now
        frame += 1
        os.write(1, f"\x1b]0;spinner {frame}\x07".encode())
        for part in range(6):
            os.write(1, f"\x1b[?2026h\x1b[2;{1+part*12}H\x1b[38;2;{(frame*5+part*30)%255};180;220mSPN{frame:04d}\x1b[?2026l".encode())
    elif mode in ("mouse_tui", "heavy_tui") and now - last_anim >= 0.016:
        last_anim = now
        frame += 1
        c = 80 + (frame * 7) % 150
        out = [b"\x1b[?2026h\x1b[?25l"]
        cols = 100 if mode == "heavy_tui" else 30
        rows_draw = 18 if mode == "heavy_tui" else 1
        for row in range(6, 6 + rows_draw):
            out.append(f"\x1b[{row};1H".encode())
            for i in range(0, cols, 2):
                r_c = (c + i * 3 + row * 7) % 255
                g_c = (c + i * 5 + row * 3) % 255
                b_c = (c + i * 7 + row * 5) % 255
                out.append(f"\x1b[38;2;{r_c};{g_c};{b_c}mAB".encode())
        out.append(f"\x1b[0m\x1b[3;1HFRAME={frame}\x1b[?25h\x1b[?2026l".encode())
        os.write(1, b"".join(out))
    if r:
        data = os.read(0, 65536)
        if not data:
            break
        clean = bytearray()
        i = 0
        while i < len(data):
            if data[i] == 0x1b and i + 2 < len(data) and data[i+1:i+3] == b"[<":
                end = data.find(b"M", i)
                end2 = data.find(b"m", i)
                stops = [x for x in (end, end2) if x >= 0]
                if stops:
                    i = min(stops) + 1
                    continue
            if 32 <= data[i] <= 126:
                clean.append(data[i])
            i += 1
        if clean:
            typed.extend(clean)
            os.write(1, b"\x1b[?2026h\x1b[4;1HECHO:" + bytes(typed[-40:]) + b"\x1b[K\x1b[?2026l")
"""

REPLAY_TUI = r"""
import json, os, sys, select, termios, tty, time
tty.setraw(0)
manifest = json.loads(open(sys.argv[1]).read())
os.write(1, b"\x1b[2J\x1b[HREPLAY_READY\r\n")
while True:
    r, _, _ = select.select([0], [], [], 0.2)
    if not r:
        continue
    cmd = os.read(0, 4096)
    if not cmd:
        break
    for ch in cmd.decode("latin1"):
        if ch in manifest:
            for hx in manifest[ch]["chunks"]:
                view = memoryview(bytes.fromhex(hx))
                while view:
                    view = view[os.write(1, view):]
                time.sleep(0.001)
            done = f"\x1b\\\x07\x1b[<u\x1b[?2026l\x1b[?1049l\x1b[r\x1b[0m\x1b[2J\x1b[1;1HDONE_{manifest[ch]['name']}\r\n".encode()
            view = memoryview(done)
            while view:
                view = view[os.write(1, view):]
"""


def extract_journal_chunks(sid: str, max_bytes: int = 80_000, max_chunks: int = 40) -> list[bytes]:
    d = JOURNAL_ROOT / sid
    if not (d / "latest").is_file():
        return []
    p = d / (d / "latest").read_text(encoding="utf-8").strip()
    if not p.is_file():
        return []
    sz = p.stat().st_size
    frames: list[bytes] = []
    with p.open("rb") as f:
        f.read(8)
        pos = 8
        while pos + 5 <= sz:
            hdr = f.read(5)
            if len(hdr) < 5:
                break
            ln, kind = struct.unpack(">IB", hdr)
            if pos + 5 + ln + 32 > sz:
                break
            if sz - pos <= max_bytes * 2:
                payload = f.read(ln)
                f.read(32)
                if kind == 1 and payload:
                    frames.append(payload)
            else:
                f.seek(ln + 32, 1)
            pos += 5 + ln + 32
    selected: list[bytes] = []
    total = 0
    for fr in frames[-max_chunks:]:
        selected.append(fr)
        total += len(fr)
        if total >= max_bytes:
            break
    return selected


def synthetic_chunks(app_name: str) -> list[bytes]:
    out = []
    for i in range(25):
        parts = [b"\x1b[?2026h\x1b[2;1H"]
        for c in range(20):
            parts.append(f"\x1b[38;2;{(i*11+c*7)%255};{(c*13)%255};180m{app_name[:2]}".encode())
        parts.append(b"\x1b[0m\x1b[?2026l")
        out.append(b"".join(parts))
    return out


def p95(values: list[float]) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(len(s) * 0.95)))
    return round(s[idx], 2)


def p50(values: list[float]) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    return round(s[len(s) // 2], 2)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--server-binary",
        type=Path,
        default=ROOT / "web/target/release/termdeck-web-server",
    )
    parser.add_argument("--chromium", type=Path, default=Path("/usr/bin/chromium"))
    parser.add_argument("--iterations", type=int, default=10)
    args = parser.parse_args()
    binary = args.server_binary.resolve()

    root = Path(tempfile.mkdtemp(prefix="td-bench-", dir="/tmp"))
    home = root / "home"
    for d in (home / ".config", home / ".local/share", home / ".cache", root / "tmux", root / "auth-parent", root / "run"):
        d.mkdir(mode=0o700, parents=True, exist_ok=True)
    env = {
        "HOME": str(home),
        "USER": pwd.getpwuid(os.getuid()).pw_name,
        "LOGNAME": pwd.getpwuid(os.getuid()).pw_name,
        "PATH": f"{root / 'bin'}:/usr/local/bin:/usr/bin:/bin",
        "SHELL": "/bin/bash",
        "LANG": "C.UTF-8",
        "TERM": "xterm-256color",
        "COLORTERM": "truecolor",
        "PYTHONPATH": str(ROOT),
        "TMUX_TMPDIR": str(root / "tmux"),
        "XDG_RUNTIME_DIR": str(root / "run"),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "PYTHONNOUSERSITE": "1",
    }
    tmux, t1000 = proof.write_wrappers(root / "bin", home=home, tmux_tmpdir=root / "tmux", python=Path(sys.executable))
    db = root / "sessions.sqlite3"
    auth = root / "auth-parent/auth"
    echo_script = root / "echo_tui.py"
    echo_script.write_text(ECHO_TUI, encoding="utf-8")
    replay_script = root / "replay_tui.py"
    replay_script.write_text(REPLAY_TUI, encoding="utf-8")

    manifest = {}
    keys = "VWXYZ"
    for idx, (app_name, sid) in enumerate(LIVE_APPS.items()):
        chunks = extract_journal_chunks(sid) or synthetic_chunks(app_name)
        manifest[keys[idx]] = {
            "name": app_name,
            "chunks": [c.hex() for c in chunks],
            "bytes": sum(len(c) for c in chunks),
        }
    manifest_path = root / "manifest.json"
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")

    server = None
    try:
        tabs: dict[str, str] = {}
        for name, mode in [
            ("Plain", "plain"),
            ("CodexLike", "codex_like"),
            ("HeavyTUI", "heavy_tui"),
            ("BgHeavy1", "heavy_tui"),
            ("BgHeavy2", "heavy_tui"),
            ("BgHeavy3", "heavy_tui"),
            ("BgHeavy4", "heavy_tui"),
        ]:
            tabs[name] = proof.run_json(
                [str(t1000), "new", "--db", str(db), "--cwd", str(root),
                 "--window-id", "w1", "--window-title", "Bench", "--name", name,
                 "--command", shlex.join([sys.executable, str(echo_script), mode])],
                env=env,
            )["tabs"][0]["id"]
        tabs["Replay"] = proof.run_json(
            [str(t1000), "new", "--db", str(db), "--cwd", str(root),
             "--window-id", "w1", "--window-title", "Bench", "--name", "Replay",
             "--command", shlex.join([sys.executable, str(replay_script), str(manifest_path)])],
            env=env,
        )["tabs"][0]["id"]

        origin = f"http://127.0.0.1:{proof.free_port()}"
        secret = proof.invitation(binary, auth, "Bench")
        log = (root / "server.log").open("wb")
        server = subprocess.Popen(
            [str(binary), "--db", str(db), "--listen", origin[7:], "--refresh-ms", "750",
             "--max-stale-ms", "30000", "--tmux", str(tmux), "--t1000", str(t1000),
             "--auth-dir", str(auth), "--host-id", "host-browser-e2e", "--owner-id", "owner-browser-e2e",
             "--allow-insecure-loopback-auth"],
            env=env, stdout=log, stderr=log, start_new_session=True,
        )
        proof.wait_http(origin + "/_termdeck/healthz", timeout=15)
        cookies = proof.pair_cookies(origin, secret)

        results: dict[str, object] = {
            "binary": str(binary),
            "binary_sha256": proof.sha256_file(binary),
            "journal_stream": {},
            "interactive": {},
        }

        with sync_playwright() as pw:
            browser = pw.chromium.launch(
                executable_path=str(args.chromium),
                headless=True,
                args=["--no-sandbox", "--disable-dev-shm-usage"],
            )
            ctx = browser.new_context(viewport={"width": 1440, "height": 900})
            ctx.add_cookies(cookies)
            ctx.add_init_script("""
            (() => {
              const OrigWS = window.WebSocket;
              window.__wsStats = { openCount: 0, sentBin: 0, sentMouse: 0, sentPause: 0, sentResume: 0, recvBin: 0, recvAck: 0, recvBytes: 0, ackLatencies: [] };
              const sentAt = new Map();
              window.WebSocket = function(...args) {
                const ws = new OrigWS(...args);
                window.__wsStats.openCount++;
                const origSend = ws.send.bind(ws);
                ws.send = (data) => {
                  if (data instanceof Uint8Array || data instanceof ArrayBuffer) {
                    const u8 = data instanceof Uint8Array ? data : new Uint8Array(data);
                    window.__wsStats.sentBin++;
                    const seq = Number(new DataView(u8.buffer, u8.byteOffset, u8.byteLength).getBigUint64(1, false));
                    sentAt.set(seq, performance.now());
                    if (u8.length > 11 && u8[9] === 0x1b && u8[10] === 0x5b && u8[11] === 0x3c) window.__wsStats.sentMouse++;
                  } else if (typeof data === "string") {
                    try {
                      const obj = JSON.parse(data);
                      if (obj.type === "pause") window.__wsStats.sentPause++;
                      if (obj.type === "resume") window.__wsStats.sentResume++;
                    } catch {}
                  }
                  return origSend(data);
                };
                ws.addEventListener("message", (ev) => {
                  if (ev.data instanceof ArrayBuffer) {
                    window.__wsStats.recvBin++;
                    window.__wsStats.recvBytes += ev.data.byteLength;
                  } else if (typeof ev.data === "string") {
                    try {
                      const obj = JSON.parse(ev.data);
                      if (obj.type === "ack") {
                        window.__wsStats.recvAck++;
                        const t0 = sentAt.get(obj.sequence);
                        if (t0 !== undefined) {
                          window.__wsStats.ackLatencies.push(performance.now() - t0);
                          sentAt.delete(obj.sequence);
                        }
                      }
                    } catch {}
                  }
                });
                return ws;
              };
              window.WebSocket.prototype = OrigWS.prototype;
              Object.setPrototypeOf(window.WebSocket, OrigWS);
            })();
            """)
            page = ctx.new_page()

            # Part A: Real captured journal streaming end-to-end
            page.goto(origin + "/bench/t/" + tabs["Replay"])
            proof.wait_until(
                lambda: "REPLAY_READY" in (page.evaluate("()=>document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer()||''")),
                timeout=15, detail="replay ready",
            )
            page.evaluate("()=>document.querySelector('#terminal-xterm').termdeckTerminal.focus()")
            proof.wait_until(
                lambda: page.evaluate("()=>document.querySelector('#terminal-status')?.dataset?.state==='live'"),
                timeout=10, detail="replay live",
            )
            page.wait_for_timeout(200)
            journal_total_ms = 0.0
            for key, info in manifest.items():
                page.evaluate("()=>{ window.__wsStats.recvBin = 0; window.__wsStats.recvBytes = 0; }")
                t0 = time.perf_counter()
                page.keyboard.type(key)
                marker = f"DONE_{info['name']}"
                proof.wait_until(
                    lambda m=marker: m in (page.evaluate("()=>document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer()||''")),
                    timeout=20, detail=f"replay {info['name']}",
                )
                dt_ms = round((time.perf_counter() - t0) * 1000, 2)
                st = page.evaluate("()=>({recvBin: window.__wsStats.recvBin, recvBytes: window.__wsStats.recvBytes})")
                results["journal_stream"][info["name"]] = {
                    "ms": dt_ms,
                    "src_bytes": info["bytes"],
                    "recv_bin": st["recvBin"],
                    "recv_bytes": st["recvBytes"],
                }
                journal_total_ms += dt_ms
            results["journal_stream_total_ms"] = round(journal_total_ms, 2)

            # Part B: Interactive responsiveness under hover & 4 warmed background heavy tabs
            for label, tab_id, do_hover, warm_bg in [
                ("Plain_idle", tabs["Plain"], False, False),
                ("CodexLike_hover", tabs["CodexLike"], True, False),
                ("HeavyTUI_hover", tabs["HeavyTUI"], True, False),
                ("HeavyTUI_hover_4bg", tabs["HeavyTUI"], True, True),
            ]:
                page.goto(origin + "/bench/t/" + tab_id)
                proof.wait_until(
                    lambda: "READY_" in (page.evaluate("()=>document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer()||''")),
                    timeout=15, detail=f"{label} ready",
                )
                page.evaluate("()=>document.querySelector('#terminal-xterm').termdeckTerminal.focus()")
                proof.wait_until(
                    lambda: page.evaluate("()=>document.querySelector('#terminal-status')?.dataset?.state==='live'"),
                    timeout=10, detail=f"{label} live",
                )
                if warm_bg:
                    # Explicitly visit/warm all 4 heavy background tabs so they sit in the LRU cache
                    for bg in ["BgHeavy1", "BgHeavy2", "BgHeavy3", "BgHeavy4"]:
                        page.locator(f".workspace-tab-select[data-pane-id='{tabs[bg]}']").click()
                        proof.wait_until(
                            lambda: "READY_HEAVY_TUI" in (page.evaluate("()=>document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer()||''")),
                            timeout=10, detail=f"visit {bg}",
                        )
                    page.locator(f".workspace-tab-select[data-pane-id='{tab_id}']").click()
                    proof.wait_until(
                        lambda: "READY_HEAVY_TUI" in (page.evaluate("()=>document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer()||''")),
                        timeout=10, detail="return to active heavy tab",
                    )
                    page.evaluate("()=>document.querySelector('#terminal-xterm').termdeckTerminal.focus()")
                page.wait_for_timeout(300)
                cached_n = page.evaluate("()=>Number(document.querySelector('.workspace-shell')?.dataset?.termdeckCachedTerminals||0)")
                page.evaluate("()=>{ window.__wsStats = { openCount: window.__wsStats.openCount, sentBin: 0, sentMouse: 0, sentPause: window.__wsStats.sentPause, sentResume: window.__wsStats.sentResume, recvBin: 0, recvAck: 0, recvBytes: 0, ackLatencies: [] }; }")
                box = page.locator("#terminal-xterm .xterm-screen").bounding_box()
                echo_lats: list[float] = []
                for k in range(args.iterations):
                    if do_hover:
                        for s in range(30):
                            page.mouse.move(box["x"] + 50 + s * 15, box["y"] + 80 + (k % 5) * 20)
                    marker = f"Q{k:02d}"
                    t0 = time.perf_counter()
                    page.keyboard.type(marker)
                    proof.wait_until(
                        lambda m=marker: m in page.evaluate("()=>document.querySelector('#terminal-xterm').termdeckTerminal.readBuffer()"),
                        timeout=10, detail=f"{label} echo {marker}",
                    )
                    echo_lats.append((time.perf_counter() - t0) * 1000)
                ws = page.evaluate("()=>window.__wsStats")
                acks = ws["ackLatencies"]
                results["interactive"][label] = {
                    "cached_tabs": cached_n,
                    "echo_p50_ms": p50(echo_lats),
                    "echo_p95_ms": p95(echo_lats),
                    "ack_p50_ms": p50(acks),
                    "ack_max_ms": round(max(acks), 2) if acks else 0.0,
                    "sent_bin": ws["sentBin"],
                    "sent_mouse": ws["sentMouse"],
                    "sent_pause": ws["sentPause"],
                    "sent_resume": ws["sentResume"],
                    "recv_bin": ws["recvBin"],
                    "recv_kb": round(ws["recvBytes"] / 1024, 1),
                }
            browser.close()

        inter = results["interactive"]
        composite = round(
            inter["HeavyTUI_hover_4bg"]["ack_max_ms"]
            + inter["HeavyTUI_hover_4bg"]["echo_p95_ms"]
            + inter["CodexLike_hover"]["ack_max_ms"]
            + inter["HeavyTUI_hover"]["ack_max_ms"],
            2,
        )
        results["termdeck_tui_composite_latency_ms"] = composite
        print(json.dumps(results, indent=2))
        return 0
    finally:
        if server:
            os.killpg(server.pid, signal.SIGTERM)
            server.wait(timeout=10)
        subprocess.run([str(tmux), "kill-server"], env=env, capture_output=True, timeout=5)
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
