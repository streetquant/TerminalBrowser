#!/usr/bin/env python3
"""Disposable browser, server, and GTK check for hardened clipboard copy & screenshot paste."""
from __future__ import annotations

import argparse
import base64
import hashlib
import http.cookiejar
import json
import os
import shlex
import shutil
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from types import SimpleNamespace
from typing import Any

from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / "web/crates/termdeck-web-server/assets"


def make_png(width: int = 4, height: int = 4, extra_padding: int = 0) -> bytes:
    """Create a valid PNG image (optionally padded with a valid tEXt chunk)."""
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack("!I", len(data)) + tag + data + struct.pack("!I", crc)

    raw_rows = b"".join(b"\x00" + b"\x20\x80\xff" * width for _ in range(height))
    ihdr = struct.pack("!IIBBBBB", width, height, 8, 2, 0, 0, 0)
    parts = [
        b"\x89PNG\r\n\x1a\n",
        chunk(b"IHDR", ihdr),
        chunk(b"IDAT", zlib.compress(raw_rows)),
    ]
    if extra_padding > 0:
        parts.append(chunk(b"tEXt", b"Comment\x00" + (b"A" * extra_padding)))
    parts.append(chunk(b"IEND", b""))
    return b"".join(parts)


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def wait_until(predicate, timeout: float = 15.0, detail: str = "condition") -> Any:
    deadline = time.monotonic() + timeout
    last_error: Exception | None = None
    while time.monotonic() < deadline:
        try:
            value = predicate()
            if value:
                return value
        except Exception as exc:  # noqa: BLE001
            last_error = exc
        time.sleep(0.05)
    suffix = f": {last_error}" if last_error else ""
    raise RuntimeError(f"timed out waiting for {detail}{suffix}")


def launch_browser(playwright):
    isolated_env = {k: v for k, v in os.environ.items() if k not in ("DISPLAY", "WAYLAND_DISPLAY")}
    env_browser = os.environ.get("BROWSER_EXE")
    candidates = ([env_browser] if env_browser else []) + ["/usr/bin/brave", "/usr/bin/chromium"]
    for exe in candidates:
        if exe and Path(exe).exists():
            return playwright.chromium.launch(
                executable_path=exe,
                headless=True,
                env=isolated_env,
                args=["--no-sandbox", "--disable-dev-shm-usage"],
            )
    return playwright.chromium.launch(headless=True, env=isolated_env, args=["--no-sandbox", "--disable-dev-shm-usage"])


def default_binary() -> Path:
    candidates = [
        ROOT / "web/target/debug/termdeck-web-server",
        ROOT / "web/target/release/termdeck-web-server",
    ]
    existing = [p for p in candidates if p.exists()]
    if not existing:
        raise FileNotFoundError("termdeck-web-server binary not found under web/target/{debug,release}")
    return max(existing, key=lambda p: p.stat().st_mtime)


def start_asset_server() -> tuple[ThreadingHTTPServer, int]:
    files = {
        "/terminal.js": (ASSETS / "terminal.js", "text/javascript"),
        "/terminal.css": (ASSETS / "terminal.css", "text/css"),
        "/terminal-copy.js": (ASSETS / "terminal-copy.js", "text/javascript"),
        "/app.css": (ASSETS / "app.css", "text/css"),
    }
    html = (
        b"<!doctype html><html><head>"
        b'<link rel="stylesheet" href="/terminal.css">'
        b'<link rel="stylesheet" href="/app.css">'
        b"<style>#terminal{position:relative;width:720px;height:240px;margin:24px}</style>"
        b"</head><body>"
        b'<div id="terminal"></div>'
        b'<script src="/terminal.js"></script>'
        b'<script src="/terminal-copy.js"></script>'
        b"</body></html>"
    )

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path in files:
                path, ctype = files[self.path]
                body = path.read_bytes()
            else:
                ctype = "text/html"
                body = html
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_address[1]


def check_client_copy_paths(browser) -> dict[str, dict[str, Any]]:
    server, port = start_asset_server()
    results: dict[str, dict[str, Any]] = {}
    url = f"http://127.0.0.1:{port}/"
    try:
        # Path 1: stubbed writeText recovery + honest failure + manual fallback
        try:
            ctx = browser.new_context(permissions=["clipboard-read", "clipboard-write"])
            page = ctx.new_page()
            page.set_default_timeout(8000)
            page.goto(url)
            page.evaluate("""async () => {
                window._nativeReadText = Clipboard.prototype.readText.bind(navigator.clipboard);
                window._nativeWriteText = Clipboard.prototype.writeText.bind(navigator.clipboard);
                await window._nativeWriteText('BEFORE_STUB');
                const host = document.querySelector('#terminal');
                window.api = TermDeckTerminal.createTerminal(host, {fontSize: 16, webgl: false});
                window.disposeCopy = T1000TerminalCopy.install(host, window.api);
                await new Promise(resolve => window.api.write('ALPHA BETA GAMMA\\r\\nSECOND LINE TEXT\\r\\n', resolve));
                Object.defineProperty(navigator.clipboard, 'writeText', {
                    configurable: true,
                    value: () => undefined,
                });
            }""")
            screen = page.locator(".xterm-screen").bounding_box()
            dims = page.evaluate("({cols: api.terminal.cols, rows: api.terminal.rows})")
            cell = screen["width"] / dims["cols"]
            row = screen["height"] / dims["rows"]
            x, y = screen["x"], screen["y"] + row / 2
            page.mouse.move(x + cell / 2, y)
            page.mouse.down()
            page.mouse.move(x + cell * 10.5, y, steps=8)
            page.mouse.up()
            page.wait_for_timeout(150)
            actual_clip = page.evaluate("async () => await Promise.race([window._nativeReadText(), new Promise((_, r) => setTimeout(() => r(new Error('clip-timeout')), 2000))])")
            selected = page.evaluate("() => api.selection()")
            notice_text = page.evaluate("() => document.querySelector('.terminal-copy-notice')?.textContent || ''")
            part_a = bool(selected) and ("ALPHA BETA" in selected) and (actual_clip == selected) and ("Selection copied" in notice_text)

            # Part 1B: both writeText stubbed AND execCommand fails -> no false "Selection copied", Show text available
            page.evaluate("""async () => {
                await window._nativeWriteText('BEFORE_BOTH_FAIL');
                api.terminal.clearSelection();
                document.execCommand = () => false;
            }""")
            page.mouse.move(x + cell / 2, y + row)
            page.mouse.down()
            page.mouse.move(x + cell * 11.5, y + row, steps=8)
            page.mouse.up()
            page.wait_for_timeout(150)
            notice_fail = page.evaluate("() => document.querySelector('.terminal-copy-notice span')?.textContent || ''")
            show_btn = page.get_by_role("button", name="Show text")
            show_visible = show_btn.is_visible()
            manual_val = ""
            if show_visible:
                show_btn.click()
                manual_val = page.evaluate("() => document.querySelector('.terminal-copy-manual textarea')?.value || ''")
            part_b = ("Selection copied" not in notice_fail) and show_visible and ("SECOND LINE" in manual_val)
            ctx.close()
            results["stubbed_write_text_recovery_and_honest_notice"] = {
                "ok": part_a and part_b,
                "part_a_recovered": part_a,
                "part_b_honest_and_manual": part_b,
                "actual_clip": actual_clip,
                "selected": selected,
                "notice_fail": notice_fail,
            }
        except Exception as exc:  # noqa: BLE001
            results["stubbed_write_text_recovery_and_honest_notice"] = {"ok": False, "error": repr(exc)}

        # Path 2: whitespace-only selection & scrollbar drag guard
        try:
            ctx = browser.new_context(permissions=["clipboard-read", "clipboard-write"])
            page = ctx.new_page()
            page.set_default_timeout(8000)
            page.goto(url)
            page.evaluate("""async () => {
                const host = document.querySelector('#terminal');
                window.api = TermDeckTerminal.createTerminal(host, {fontSize: 16, webgl: false});
                window.disposeCopy = T1000TerminalCopy.install(host, window.api);
                await new Promise(resolve => window.api.write('TOP_LINE\\r\\n        \\r\\n        \\r\\nBOTTOM_LINE\\r\\n', resolve));
                await navigator.clipboard.writeText('PRIOR_CLIPBOARD_KEEP');
            }""")
            screen = page.locator(".xterm-screen").bounding_box()
            dims = page.evaluate("({cols: api.terminal.cols, rows: api.terminal.rows})")
            cell = screen["width"] / dims["cols"]
            row = screen["height"] / dims["rows"]
            x, y = screen["x"], screen["y"] + row * 1.5
            page.mouse.move(x + cell, y)
            page.mouse.down()
            page.mouse.move(x + cell * 6, y + row, steps=6)
            page.mouse.up()
            page.wait_for_timeout(150)
            clip_after_ws = page.evaluate("async () => await navigator.clipboard.readText()")
            notice_ws_hidden = page.evaluate("() => document.querySelector('.terminal-copy-notice')?.hidden === true")
            ws_ok = (clip_after_ws == "PRIOR_CLIPBOARD_KEEP") and notice_ws_hidden

            # Scrollbar drag over existing selection must not copy
            page.evaluate("""async () => {
                api.terminal.select(0, 0, 8);
                await navigator.clipboard.writeText('EXTERNAL_CLIP_KEEP');
                const host = document.querySelector('#terminal');
                const bar = document.createElement('div');
                bar.className = 'scrollbar vertical';
                bar.style.cssText = 'position:absolute;right:0;top:0;width:14px;height:120px;z-index:20';
                host.append(bar);
                bar.dispatchEvent(new MouseEvent('mousedown', {bubbles: true, button: 0, clientX: 10, clientY: 10}));
                window.dispatchEvent(new MouseEvent('mouseup', {bubbles: true, button: 0, clientX: 10, clientY: 80}));
            }""")
            page.wait_for_timeout(150)
            clip_after_bar = page.evaluate("async () => await navigator.clipboard.readText()")
            notice_bar_hidden = page.evaluate("() => document.querySelector('.terminal-copy-notice')?.hidden === true")
            bar_ok = (clip_after_bar == "EXTERNAL_CLIP_KEEP") and notice_bar_hidden
            ctx.close()
            results["whitespace_and_scrollbar_guard"] = {
                "ok": ws_ok and bar_ok,
                "ws_ok": ws_ok,
                "bar_ok": bar_ok,
                "clip_after_ws": clip_after_ws,
                "clip_after_bar": clip_after_bar,
            }
        except Exception as exc:  # noqa: BLE001
            results["whitespace_and_scrollbar_guard"] = {"ok": False, "error": repr(exc)}

        # Path 3: keyboard copy shortcuts & Ctrl+C safety
        try:
            ctx = browser.new_context(permissions=["clipboard-read", "clipboard-write"])
            page = ctx.new_page()
            page.set_default_timeout(8000)
            page.goto(url)
            page.evaluate("""async () => {
                const host = document.querySelector('#terminal');
                window.api = TermDeckTerminal.createTerminal(host, {fontSize: 16, webgl: false});
                window.emitted = [];
                window.api.onData(bytes => window.emitted.push(Array.from(bytes)));
                window.disposeCopy = T1000TerminalCopy.install(host, window.api);
                await new Promise(resolve => window.api.write('ALPHA BETA GAMMA\\r\\n', resolve));
                window.api.focus(false);
            }""")
            # Ctrl+Shift+C with selection
            page.evaluate("async () => { await navigator.clipboard.writeText('BEFORE_CSC'); api.terminal.select(6, 0, 4); }")
            page.keyboard.press("Control+Shift+C")
            page.wait_for_timeout(150)
            clip_csc = page.evaluate("async () => await navigator.clipboard.readText()")
            emitted_csc = page.evaluate("() => window.emitted.slice()")

            # Plain Ctrl+C with selection -> copies & clears selection, no 0x03
            page.evaluate("async () => { window.emitted = []; await navigator.clipboard.writeText('BEFORE_CC'); api.terminal.select(11, 0, 5); }")
            page.keyboard.press("Control+c")
            page.wait_for_timeout(150)
            clip_cc = page.evaluate("async () => await navigator.clipboard.readText()")
            sel_after_cc = page.evaluate("() => api.selection()")
            emitted_cc = page.evaluate("() => window.emitted.slice()")

            # Plain Ctrl+C without selection -> sends 0x03
            page.evaluate("() => { window.emitted = []; }")
            page.keyboard.press("Control+c")
            page.wait_for_timeout(100)
            emitted_interrupt = page.evaluate("() => window.emitted.slice()")
            ctx.close()
            ok = (
                clip_csc == "BETA"
                and emitted_csc == []
                and clip_cc == "GAMMA"
                and sel_after_cc == ""
                and emitted_cc == []
                and emitted_interrupt == [[3]]
            )
            results["keyboard_copy_shortcuts_and_ctrl_c_safety"] = {
                "ok": ok,
                "clip_csc": clip_csc,
                "emitted_csc": emitted_csc,
                "clip_cc": clip_cc,
                "sel_after_cc": sel_after_cc,
                "emitted_cc": emitted_cc,
                "emitted_interrupt": emitted_interrupt,
            }
        except Exception as exc:  # noqa: BLE001
            results["keyboard_copy_shortcuts_and_ctrl_c_safety"] = {"ok": False, "error": repr(exc)}
    finally:
        server.shutdown()
        server.server_close()
    return results


def write_fixture_db(path: Path, tmux_name: str, cwd: str) -> None:
    conn = sqlite3.connect(path)
    try:
        conn.executescript(
            """
            PRAGMA journal_mode=WAL;
            CREATE TABLE sessions (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL,
              cwd TEXT NOT NULL,
              tmux_name TEXT NOT NULL,
              status TEXT NOT NULL,
              window_id TEXT NOT NULL,
              window_title TEXT NOT NULL,
              tab_index INTEGER NOT NULL,
              visible INTEGER NOT NULL,
              pinned INTEGER NOT NULL,
              last_opened_at TEXT NOT NULL,
              pane_target TEXT
            );
            CREATE TABLE remembered_windows (
              window_id TEXT PRIMARY KEY,
              window_title TEXT NOT NULL
            );
            INSERT INTO remembered_windows VALUES ('win-clip', 'Random');
            """
        )
        conn.execute(
            "INSERT INTO sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
            (
                "td-fixture", "Clipboard fixture", cwd, tmux_name, "running",
                "win-clip", "Random", 0, 1, 1, "2026-08-28T00:00:00Z", None,
            ),
        )
        conn.commit()
    finally:
        conn.close()


def write_pty_fixture(path: Path) -> None:
    path.write_text(
        r'''#!/usr/bin/python3
import json, os, sys, termios, time, tty
from pathlib import Path

log_path = Path(sys.argv[1])
log_path.parent.mkdir(parents=True, exist_ok=True)
old = termios.tcgetattr(0)
tty.setraw(0, when=termios.TCSANOW)
try:
    os.write(1, b"\x1b[2J\x1b[HCLIP_FIXTURE_READY\r\n\x1b[?2004h")
    while True:
        data = os.read(0, 65536)
        if not data:
            time.sleep(0.01)
            continue
        with log_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps({"kind": "input", "hex": data.hex()}) + "\n")
            fh.flush()
finally:
    termios.tcsetattr(0, termios.TCSANOW, old)
''',
        encoding="utf-8",
    )
    path.chmod(0o700)


def read_input_bytes(log_path: Path) -> bytes:
    if not log_path.exists():
        return b""
    out = bytearray()
    for line in log_path.read_text(encoding="utf-8", errors="replace").splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        if row.get("kind") == "input":
            out.extend(bytes.fromhex(row["hex"]))
    return bytes(out)


def create_invitation(binary: Path, auth_dir: Path, label: str) -> str:
    inv_out = subprocess.run(
        [
            str(binary),
            "--auth-dir", str(auth_dir),
            "--host-id", "host-clip-check",
            "--owner-id", "owner-clip-check",
            "--create-invitation", label,
        ],
        text=True, capture_output=True, check=True, timeout=30,
    ).stdout
    return str(json.loads(inv_out)["invitation_secret"])


def pair_device(origin: str, secret: str) -> tuple[list[dict[str, Any]], dict[str, str]]:
    jar = http.cookiejar.CookieJar()
    opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))
    req = urllib.request.Request(
        f"{origin}/_termdeck/pair",
        data=urllib.parse.urlencode({"invitation": secret}).encode(),
        method="POST",
        headers={
            "Content-Type": "application/x-www-form-urlencoded",
            "Origin": origin,
            "Sec-Fetch-Site": "same-origin",
            "Sec-Fetch-Mode": "navigate",
            "Sec-Fetch-Dest": "document",
        },
    )
    with opener.open(req, timeout=20) as resp:
        assert resp.status == 200
    pw_cookies = []
    kv = {}
    for c in jar:
        kv[c.name] = c.value
        pw_cookies.append({
            "name": c.name,
            "value": c.value,
            "domain": "127.0.0.1",
            "path": c.path or "/",
            "httpOnly": c.name.endswith("session"),
            "secure": False,
            "sameSite": "Strict",
        })
    return pw_cookies, kv


def http_post_raw(url: str, origin: str, cookie_kv: dict[str, str], body: bytes, *, include_csrf: bool = True, content_type: str = "image/png") -> int:
    headers = {
        "Content-Type": content_type,
        "Origin": origin,
        "Sec-Fetch-Site": "same-origin",
        "Sec-Fetch-Mode": "cors",
        "Cookie": f"termdeck_session={cookie_kv['termdeck_session']}; termdeck_csrf={cookie_kv['termdeck_csrf']}",
    }
    if include_csrf:
        headers["X-TermDeck-CSRF"] = cookie_kv["termdeck_csrf"]
    req = urllib.request.Request(url, data=body, method="POST", headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return int(resp.status)
    except urllib.error.HTTPError as err:
        return int(err.code)


def check_server_image_paste_paths(browser, binary: Path) -> dict[str, dict[str, Any]]:
    results: dict[str, dict[str, Any]] = {}
    run_parent = ROOT / ".ai-bridge/tmp"
    run_parent.mkdir(parents=True, exist_ok=True)
    run_root = Path(tempfile.mkdtemp(prefix="termdeck-clip-check-", dir=run_parent))
    os.chmod(run_root, 0o700)
    socket_name = f"termdeck-clip-check-{os.getpid()}"
    tmux_name = "termdeck_clip_fixture"
    log_path = run_root / "pty.jsonl"
    fixture_py = run_root / "fixture.py"
    tmux_wrapper = run_root / "tmux"
    state_dir = run_root / "state"
    state_dir.mkdir(mode=0o700)
    db_path = state_dir / "sessions.sqlite3"
    auth_parent = run_root / "auth-parent"
    auth_parent.mkdir(mode=0o700)
    auth_dir = auth_parent / "auth"
    t1000_stub = run_root / "t1000"
    port = free_port()
    origin = f"http://127.0.0.1:{port}"
    server: subprocess.Popen[bytes] | None = None
    try:
        write_pty_fixture(fixture_py)
        tmux_wrapper.write_text(f'#!/bin/sh\nexec /usr/bin/tmux -L {socket_name} "$@"\n', encoding="utf-8")
        tmux_wrapper.chmod(0o700)
        t1000_stub.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        t1000_stub.chmod(0o700)
        server_env = {
            k: v for k, v in os.environ.items()
            if not k.startswith("TERMDECK_") and not k.startswith("TMUX")
        }
        subprocess.run(
            ["/usr/bin/tmux", "-L", socket_name, "-f", "/dev/null", "new-session", "-d", "-s", tmux_name,
             "-x", "100", "-y", "30", "/usr/bin/python3", str(fixture_py), str(log_path)],
            env=server_env,
            check=True, timeout=20,
        )
        write_fixture_db(db_path, tmux_name, str(ROOT))
        inv_one = create_invitation(binary, auth_dir, "Controller")
        inv_two = create_invitation(binary, auth_dir, "Viewer")
        server = subprocess.Popen(
            [
                str(binary),
                "--db", str(db_path),
                "--listen", f"127.0.0.1:{port}",
                "--auth-dir", str(auth_dir),
                "--allow-insecure-loopback-auth",
                "--host-id", "host-clip-check",
                "--owner-id", "owner-clip-check",
                "--tmux", str(tmux_wrapper),
                "--t1000", str(t1000_stub),
                "--refresh-ms", "250",
            ],
            env=server_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if server.poll() is not None:
                err = server.stderr.read().decode("utf-8", errors="replace") if server.stderr else ""
                out = server.stdout.read().decode("utf-8", errors="replace") if server.stdout else ""
                raise RuntimeError(f"termdeck-web-server exited early ({server.returncode}): stderr={err!r} stdout={out!r}")
            try:
                if urllib.request.urlopen(f"{origin}/_termdeck/readyz", timeout=1).status == 200:
                    break
            except Exception:  # noqa: BLE001
                pass
            time.sleep(0.05)
        else:
            raise RuntimeError("timed out waiting for readyz")
        cookies_one, kv_one = pair_device(origin, inv_one)
        cookies_two, kv_two = pair_device(origin, inv_two)

        ctx_one = browser.new_context(viewport={"width": 1280, "height": 800}, permissions=["clipboard-read", "clipboard-write"])
        ctx_one.add_cookies(cookies_one)
        page_one = ctx_one.new_page()
        page_one.goto(f"{origin}/random/t/td-fixture")
        page_one.wait_for_function("() => document.querySelector('#terminal-status')?.textContent === 'Live'", timeout=15000)
        page_one.locator("#terminal-xterm").click(position={"x": 40, "y": 40})
        page_one.wait_for_function("() => document.querySelector('#terminal-status')?.dataset?.state === 'live'", timeout=10000)

        ctx_two = browser.new_context(viewport={"width": 1280, "height": 800})
        ctx_two.add_cookies(cookies_two)
        page_two = ctx_two.new_page()
        page_two.goto(f"{origin}/random/t/td-fixture")
        page_two.wait_for_function("() => document.querySelector('#terminal-status')?.dataset?.state === 'viewer'", timeout=15000)

        images_dir = state_dir / "clipboard-images"
        small_png = make_png(8, 8)
        large_png = make_png(8, 8, extra_padding=1_250_000)

        # Path 4: single-shot PNG paste, chunked >1.2 MiB PNG paste, Ctrl+V no 0x16, Excel text+image prefers text
        try:
            b64_small = base64.b64encode(small_png).decode("ascii")
            before_bytes = len(read_input_bytes(log_path))
            page_one.evaluate(
                """(b64) => {
                  const raw = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
                  const file = new File([raw], 'shot.png', {type: 'image/png'});
                  const dt = new DataTransfer();
                  dt.items.add(file);
                  const host = document.querySelector('#terminal-xterm .xterm-helper-textarea') || document.querySelector('#terminal-xterm');
                  host.dispatchEvent(new ClipboardEvent('paste', {bubbles: true, cancelable: true, clipboardData: dt}));
                }""",
                b64_small,
            )
            wait_until(lambda: b"clipboard-images/clip-" in read_input_bytes(log_path)[before_bytes:], 6, "small image paste path")
            pasted_slice = read_input_bytes(log_path)[before_bytes:]
            notice_small = page_one.evaluate("() => document.querySelector('#terminal-xterm .terminal-copy-notice span')?.textContent || ''")
            saved_files = sorted(images_dir.glob("clip-*.png")) if images_dir.exists() else []
            small_ok = (
                len(saved_files) == 1
                and saved_files[0].read_bytes() == small_png
                and (stat.S_IMODE(saved_files[0].stat().st_mode) == 0o600)
                and (b"\x1b[200~" + str(saved_files[0]).encode() + b"\x1b[201~") in pasted_slice
                and ("Image pasted" in notice_small)
            )

            # Chunked >1.2 MiB PNG
            b64_large = base64.b64encode(large_png).decode("ascii")
            before_large = len(read_input_bytes(log_path))
            page_one.evaluate(
                """(b64) => {
                  const raw = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
                  const file = new File([raw], 'big.png', {type: 'image/png'});
                  const dt = new DataTransfer();
                  dt.items.add(file);
                  const host = document.querySelector('#terminal-xterm .xterm-helper-textarea') || document.querySelector('#terminal-xterm');
                  host.dispatchEvent(new ClipboardEvent('paste', {bubbles: true, cancelable: true, clipboardData: dt}));
                }""",
                b64_large,
            )
            wait_until(lambda: len(list(images_dir.glob("clip-*.png"))) >= 2 if images_dir.exists() else False, 10, "chunked large image")
            all_pngs = sorted(images_dir.glob("clip-*.png"), key=lambda p: p.stat().st_mtime_ns)
            newest = all_pngs[-1]
            wait_until(lambda: str(newest).encode() in read_input_bytes(log_path)[before_large:], 6, "chunked image paste path")
            large_ok = (
                newest.read_bytes() == large_png
                and (stat.S_IMODE(newest.stat().st_mode) == 0o600)
            )

            # Ctrl+V does not send literal 0x16 to PTY on non-Mac
            before_ctrlv = len(read_input_bytes(log_path))
            ta = page_one.locator("#terminal-xterm .xterm-helper-textarea")
            ta.focus()
            ta.press("Control+v")
            page_one.wait_for_timeout(150)
            ctrlv_delta = read_input_bytes(log_path)[before_ctrlv:]
            ctrlv_ok = b"\x16" not in ctrlv_delta

            # Excel-style text/plain + image/png pastes text and does NOT upload image
            count_before_excel = len(list(images_dir.glob("clip-*"))) if images_dir.exists() else 0
            before_excel = len(read_input_bytes(log_path))
            page_one.evaluate(
                """(b64) => {
                  const raw = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
                  const file = new File([raw], 'preview.png', {type: 'image/png'});
                  const dt = new DataTransfer();
                  dt.setData('text/plain', 'col1\\tcol2');
                  dt.items.add(file);
                  const host = document.querySelector('#terminal-xterm .xterm-helper-textarea') || document.querySelector('#terminal-xterm');
                  host.dispatchEvent(new ClipboardEvent('paste', {bubbles: true, cancelable: true, clipboardData: dt}));
                }""",
                b64_small,
            )
            wait_until(lambda: b"col1\tcol2" in read_input_bytes(log_path)[before_excel:], 5, "excel text paste")
            count_after_excel = len(list(images_dir.glob("clip-*"))) if images_dir.exists() else 0
            excel_ok = count_after_excel == count_before_excel

            results["web_screenshot_paste_single_and_chunked"] = {
                "ok": small_ok and large_ok and ctrlv_ok and excel_ok,
                "small_ok": small_ok,
                "large_ok": large_ok,
                "ctrlv_ok": ctrlv_ok,
                "excel_ok": excel_ok,
            }
        except Exception as exc:  # noqa: BLE001
            results["web_screenshot_paste_single_and_chunked"] = {"ok": False, "error": repr(exc)}

        # Path 5: drag-and-drop image + viewer fencing + HTTP negative checks
        try:
            drop_png = make_png(6, 6, extra_padding=17)
            b64_drop = base64.b64encode(drop_png).decode("ascii")
            count_before_drop = len(list(images_dir.glob("clip-*"))) if images_dir.exists() else 0
            before_drop = len(read_input_bytes(log_path))
            page_one.evaluate(
                """(b64) => {
                  const raw = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
                  const file = new File([raw], 'dropped.png', {type: 'image/png'});
                  const dt = new DataTransfer();
                  dt.items.add(file);
                  const host = document.querySelector('#terminal-xterm');
                  host.dispatchEvent(new DragEvent('drop', {bubbles: true, cancelable: true, dataTransfer: dt}));
                }""",
                b64_drop,
            )
            wait_until(lambda: (len(list(images_dir.glob("clip-*"))) if images_dir.exists() else 0) > count_before_drop, 6, "dropped image file")
            newest_drop = sorted(images_dir.glob("clip-*.png"), key=lambda p: p.stat().st_mtime_ns)[-1]
            wait_until(lambda: str(newest_drop).encode() in read_input_bytes(log_path)[before_drop:], 6, "dropped image path")
            drop_ok = newest_drop.read_bytes() == drop_png

            # Viewer paste refused client-side without uploading
            count_before_viewer = len(list(images_dir.glob("clip-*"))) if images_dir.exists() else 0
            page_two.evaluate(
                """(b64) => {
                  const raw = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
                  const file = new File([raw], 'viewer.png', {type: 'image/png'});
                  const dt = new DataTransfer();
                  dt.items.add(file);
                  const host = document.querySelector('#terminal-xterm');
                  host.dispatchEvent(new ClipboardEvent('paste', {bubbles: true, cancelable: true, clipboardData: dt}));
                }""",
                b64_drop,
            )
            page_two.wait_for_timeout(200)
            viewer_notice = page_two.evaluate("() => document.querySelector('#terminal-xterm .terminal-copy-notice span')?.textContent || ''")
            count_after_viewer = len(list(images_dir.glob("clip-*"))) if images_dir.exists() else 0
            viewer_client_ok = ("take control" in viewer_notice.lower()) and (count_after_viewer == count_before_viewer)

            upload_url = f"{origin}/_termdeck/api/v1/windows/random/panes/td-fixture/clipboard-image"
            status_no_csrf = http_post_raw(upload_url, origin, kv_one, drop_png, include_csrf=False)
            status_viewer_http = http_post_raw(upload_url, origin, kv_two, drop_png, include_csrf=True)
            status_bad_magic = http_post_raw(upload_url, origin, kv_one, b"NOT_AN_IMAGE_PAYLOAD", include_csrf=True)
            http_ok = (status_no_csrf == 403) and (status_viewer_http == 409) and (status_bad_magic == 400)

            results["web_image_drop_and_viewer_fencing"] = {
                "ok": drop_ok and viewer_client_ok and http_ok,
                "drop_ok": drop_ok,
                "viewer_client_ok": viewer_client_ok,
                "http_ok": http_ok,
                "statuses": {"no_csrf": status_no_csrf, "viewer": status_viewer_http, "bad_magic": status_bad_magic},
            }
        except Exception as exc:  # noqa: BLE001
            results["web_image_drop_and_viewer_fencing"] = {"ok": False, "error": repr(exc)}

        ctx_one.close()
        ctx_two.close()
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
        subprocess.run(
            ["/usr/bin/tmux", "-L", socket_name, "kill-server"],
            env={k: v for k, v in os.environ.items() if not k.startswith("TERMDECK_") and not k.startswith("TMUX")},
            check=False, capture_output=True,
        )
        shutil.rmtree(run_root, ignore_errors=True)
    return results


def check_gtk_paste_path() -> dict[str, Any]:
    os.environ.pop("DISPLAY", None)
    os.environ.pop("WAYLAND_DISPLAY", None)
    sys.path.insert(0, str(ROOT))
    from termdeck import gtk_app
    from termdeck.gtk_app import AttachTerminal

    class TerminalStub:
        def __init__(self) -> None:
            self.calls: list[Any] = []

        def get_has_selection(self) -> bool:
            return False

        def unselect_all(self) -> None:
            self.calls.append("unselect_all")

        def paste_text(self, text: str) -> None:
            self.calls.append(("paste_text", text))

        def paste_clipboard(self) -> None:
            self.calls.append("paste_clipboard")

        def paste_primary(self) -> None:
            self.calls.append("paste_primary")

    class TargetAtom:
        def __init__(self, name: str) -> None:
            self._name = name

        def name(self) -> str:
            return self._name

    class SelectionDataStub:
        def __init__(self, raw: bytes | None) -> None:
            self._raw = raw

        def get_data(self) -> bytes | None:
            return self._raw

        def get_length(self) -> int:
            return len(self._raw) if self._raw is not None else -1

    class TargetClipboardStub:
        def __init__(self, *, text: str = "", image=None, targets: list[str] | None = None, raw_by_mime: dict[str, bytes] | None = None) -> None:
            self.text = text
            self.image = image
            self.targets = targets or []
            self.raw_by_mime = raw_by_mime or {}

        def request_targets(self, callback, *_args) -> None:
            callback(self, [TargetAtom(t) for t in self.targets], None)

        def request_text(self, callback, *_args) -> None:
            callback(self, self.text, None)

        def request_image(self, callback, *_args) -> None:
            callback(self, self.image, None)

        def request_contents(self, atom, callback, *_args) -> None:
            mime = atom.name() if hasattr(atom, "name") else str(atom)
            callback(self, SelectionDataStub(self.raw_by_mime.get(mime)), None)

    def build_attach(clip, last_text: str = ""):
        term = TerminalStub()
        attach = SimpleNamespace(terminal=term, _last_copied_text=last_text, _clipboard_image_paths=set())
        attach._system_clipboard = lambda sel: clip if sel == gtk_app.Gdk.SELECTION_CLIPBOARD else None
        attach._feed_text = lambda text: AttachTerminal._feed_text(attach, text)
        attach._paste_clipboard_image = lambda image: AttachTerminal._paste_clipboard_image(attach, image)
        if hasattr(AttachTerminal, "_paste_clipboard_image_bytes"):
            attach._paste_clipboard_image_bytes = lambda payload, **kw: AttachTerminal._paste_clipboard_image_bytes(attach, payload, **kw)
        return attach, term

    tmp_dir = Path(tempfile.mkdtemp(prefix="termdeck-gtk-clip-check-"))
    try:
        png_bytes = make_png(4, 4)
        spaced_png = tmp_dir / "shot 1.png"
        spaced_png.write_bytes(png_bytes)

        # 6a: file:// URI pointing to local image decodes to shell-safe path
        uri = f"file://{urllib.parse.quote(str(spaced_png))}"
        clip_a = TargetClipboardStub(text=uri, targets=["UTF8_STRING", "text/uri-list"])
        attach_a, term_a = build_attach(clip_a)
        AttachTerminal._paste_from_selection(attach_a, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)
        uri_ok = term_a.calls == [("paste_text", shlex.quote(str(spaced_png)))]

        # 6b: image/png target without plain text where request_image returns None -> request_contents fallback
        clip_b = TargetClipboardStub(text="", image=None, targets=["image/png"], raw_by_mime={"image/png": png_bytes})
        attach_b, term_b = build_attach(clip_b, last_text="STALE_TEXT")
        AttachTerminal._paste_from_selection(attach_b, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)
        raw_ok = False
        if len(attach_b._clipboard_image_paths) == 1:
            saved = Path(next(iter(attach_b._clipboard_image_paths)))
            raw_ok = saved.exists() and saved.read_bytes() == png_bytes and term_b.calls == [("paste_text", shlex.quote(str(saved)))]
            AttachTerminal._cleanup_clipboard_images(attach_b)

        # 6c: image/png target where both request_image & request_contents fail -> must NOT paste stale _last_copied_text
        clip_c = TargetClipboardStub(text="", image=None, targets=["image/png"], raw_by_mime={})
        attach_c, term_c = build_attach(clip_c, last_text="STALE_DO_NOT_PASTE")
        AttachTerminal._paste_from_selection(attach_c, gtk_app.Gdk.SELECTION_CLIPBOARD, prefer_last=True)
        no_stale_ok = ("paste_text", "STALE_DO_NOT_PASTE") not in term_c.calls

        return {
            "ok": uri_ok and raw_ok and no_stale_ok,
            "uri_ok": uri_ok,
            "raw_ok": raw_ok,
            "no_stale_ok": no_stale_ok,
            "term_a": term_a.calls,
            "term_b": term_b.calls,
            "term_c": term_c.calls,
        }
    except Exception as exc:  # noqa: BLE001
        return {"ok": False, "error": repr(exc)}
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=None)
    parser.add_argument("--report-only", action="store_true")
    args = parser.parse_args()

    binary = args.binary or default_binary()
    with sync_playwright() as pw:
        browser = launch_browser(pw)
        try:
            checks = {}
            checks.update(check_client_copy_paths(browser))
            checks.update(check_server_image_paste_paths(browser, binary))
        finally:
            browser.close()
    checks["gtk_screenshot_uri_and_image_target_hardening"] = check_gtk_paste_path()
    failed = sum(1 for item in checks.values() if not item.get("ok"))
    summary = {"failed_paths": failed, "total_paths": len(checks), "checks": checks}
    print(json.dumps(summary, sort_keys=True), flush=True)
    if args.report_only:
        return 0
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
