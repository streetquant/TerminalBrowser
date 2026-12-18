#!/usr/bin/env python3
"""Exercise Ctrl+L through Chromium, an authenticated server, private tmux and real Codex."""

import argparse
import json
import os
from pathlib import Path
import select
import shlex
import sqlite3
import subprocess
import tempfile
import uuid

from playwright.sync_api import sync_playwright

import check_web_browser_e2e as web
from check_web_codex_scroll import conversation
from check_web_touch_scrollback import swipe


def exercise(page, tmux, command, screen):
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))
    web.wait_live(page)
    page.touchscreen.tap(102, 301)
    web.wait_mine(page, True)
    page.evaluate(r"""() => {
        const term = document.querySelector('#terminal-xterm').termdeckTerminal.terminal;
        window.buf = () => term.buffer.active;
        window.line = i => buf().getLine(i)?.translateToString(true);
        window.visibleRows = () => Array.from({length: term.rows}, (_, i) =>
            line(buf().viewportY + i)?.match(/CODEX_SCROLL_ROW_(\d+)/)?.[1])
            .filter(Boolean).map(Number);
        window.acks = () => __termdeckTestEvents.filter(e => e.event.type === 'ack').length;
    }""")
    # Ctrl+L must still reach Readline on this very same connection.
    page.keyboard.type("PS1='fixture$ '; seq 1 90; echo SHELL-ROW")
    page.keyboard.press("Enter")
    page.wait_for_function("() => line(buf().baseY + buf().cursorY - 1) === 'SHELL-ROW'")
    page.keyboard.press("Control+l")
    page.wait_for_function("""() => buf().baseY > 0 && line(buf().baseY).startsWith('fixture$')
        && Array.from({length: buf().baseY}, (_, i) => line(i)).includes('SHELL-ROW')""")

    # Other fullscreen applications on this same pane still get the key.
    probe = r"""
import os, tty
tty.setraw(0)
os.write(1, b'\x1b[?1049h\x1b[HALT-READY')
key = os.read(0, 1)
os.write(1, b'\x1b[?1049l\r\nRECEIVED-' + key.hex().encode() + b'\r\n')
"""
    tmux("send-keys", "-l", shlex.join(["/usr/bin/python3", "-c", probe]))
    tmux("send-keys", "Enter")
    page.wait_for_function("() => buf().type === 'alternate' && line(0).startsWith('ALT-READY')")
    page.keyboard.press("Control+l")
    page.wait_for_function("""() => buf().type === 'normal' &&
        line(buf().baseY + buf().cursorY - 1) === 'RECEIVED-0c'""")

    tmux("send-keys", "-l", shlex.join(command))
    tmux("send-keys", "Enter")
    page.wait_for_function("s => buf().type === s && visibleRows().includes(249)", arg=screen)
    initial = page.evaluate("visibleRows()")
    print("Codex", screen, initial)
    # A burst of keys must not become one unguarded raw write.
    count = page.evaluate("acks()")
    page.keyboard.press("Control+l")
    page.keyboard.press("Control+l")
    page.wait_for_function("n => acks() >= n + 2", arg=count)
    if screen == "alternate":
        page.locator(".terminal-scroll-status", has_text="Codex history kept.").wait_for(timeout=5000)
    else:
        page.wait_for_function("() => !visibleRows().length", timeout=5000)
    page.mouse.move(100, 310)
    if screen == "normal":
        # Scroll past the cleared screen and the current composer.
        for _ in range(18):
            page.mouse.wheel(0, -180)
    else:
        page.mouse.wheel(0, -180)
    page.wait_for_function("first => visibleRows()[0] < first", arg=initial[0], timeout=5000)
    wheel = page.evaluate("visibleRows()")
    swipe(page.context.new_cdp_session(page))
    page.wait_for_function("first => visibleRows()[0] < first", arg=wheel[0], timeout=5000)
    touch = page.evaluate("visibleRows()")
    assert touch[0] < wheel[0] < initial[0] and initial[-1] == 249
    assert not errors, errors
    print(json.dumps({"screen": screen, "before": initial, "wheel": wheel, "touch": touch}))


def check(args, root):
    codex_home = root / "codex-home"
    identity = conversation(codex_home, root)
    scratch = root / "tmp"
    scratch.mkdir()
    # No inherited Codex credentials, account home, agent socket or external provider.
    env = dict(HOME=str(root), CODEX_HOME=str(codex_home), TMPDIR=str(scratch),
               TMUX_TMPDIR=str(root), TERM="xterm-256color", PATH="/usr/bin:/bin",
               SHELL="/usr/bin/bash", LANG="C.UTF-8", HISTFILE="/dev/null",
               LD_LIBRARY_PATH=os.environ.get("LD_LIBRARY_PATH", ""))
    command = [str(args.codex_binary.resolve()), "--no-daemon"]
    if args.screen == "normal":
        command.append("--no-alt-screen")
    command.extend(["resume", identity])
    if args.screen == "alternate":
        # Match a launcher whose foreground process group leader stays Bash.
        command = ["/usr/bin/bash", "-c", '"$@"; exit $?', "launcher",
                   "/usr/bin/python3", "-c",
                   "import subprocess, sys; raise SystemExit(subprocess.call(sys.argv[1:]))", *command]
    socket_name = "clear-" + uuid.uuid4().hex[:10]
    wrapper = root / "tmux"
    web.write_tmux_wrapper(wrapper, socket_name)

    def tmux(*argv):
        subprocess.run([wrapper, *argv], env=env, cwd=root, check=True)

    binary = args.server_binary.resolve()
    db, auth = root / "sessions.sqlite3", root / "auth"
    web.write_database(db, "tdshell", "spare", str(root))
    with sqlite3.connect(db) as conn:
        conn.execute("DELETE FROM sessions WHERE id='td-stress'")
    invitation = web.create_invitation(binary, auth, "Disposable clear history test")
    addr = f"127.0.0.1:{web.free_port()}"
    origin = "http://" + addr
    tmux("-f", "/dev/null", "new-session", "-d", "-s", "tdshell", "-x", "88", "-y", "26",
         "/usr/bin/bash", "--norc", "--noprofile", "-i")
    try:
        with subprocess.Popen([
            binary, "--db", db, "--listen", addr, "--tmux", wrapper, "--auth-dir", auth,
            "--host-id", "host-browser-e2e", "--owner-id", "owner-browser-e2e",
            "--allow-insecure-loopback-auth",
        ], env=env, stdout=subprocess.DEVNULL) as server:
            try:
                web.wait_http(origin + "/_termdeck/healthz")
                cookies = web.pair(origin, invitation)
                with sync_playwright() as pw:
                    browser = pw.chromium.launch(executable_path=args.browser, headless=True)
                    context = browser.new_context(viewport={"width": 390, "height": 800},
                                                  has_touch=True, is_mobile=True)
                    context.add_init_script(web.SOCKET_CAPTURE_INIT)
                    context.add_cookies(cookies)
                    page = context.new_page()
                    page.goto(origin + "/random/t/td-fixture")
                    exercise(page, tmux, command, args.screen)
                    browser.close()
            finally:
                server.terminate()
    finally:
        # The private socket can outlive the server. Wait for the process itself.
        pid = int(subprocess.check_output([wrapper, "display-message", "-p", "#{pid}"], env=env))
        with os.fdopen(os.pidfd_open(pid), "rb", buffering=0) as handle:
            tmux("kill-server")
            assert select.select([handle], [], [], 5)[0], "private tmux did not exit"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", default=os.environ.get("BROWSER_EXE", "/usr/bin/chromium"))
    parser.add_argument("--server-binary", type=Path, required=True)
    parser.add_argument("--codex-binary", type=Path, required=True)
    parser.add_argument("--screen", choices=("normal", "alternate"), required=True)
    with tempfile.TemporaryDirectory(prefix="tc-") as directory:
        check(parser.parse_args(), Path(directory))
