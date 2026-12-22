#!/usr/bin/env python3
"""Real-Brave verifier for t1000-a7u: plain drag copies in mouse-reporting apps.

Paths (failed_paths is the hill-climb metric):
  plain_drag_copies          Plain drag while the app has mouse tracking (1003+1006) selects and the
                             real X11 clipboard holds exactly the selection.
  click_reaches_app          A plain click sends press+release to the app and selects/copies nothing.
  drag_not_reported_to_app   The same drag is never reported to the app (no button press, drag motion
                             or release): TermDeck owns selection and copy, the app's own copy never runs.
  wheel_reaches_app          A wheel gesture still reports wheel events to the app.
  click_after_drag_works     A click right after a drag still reaches the app (no stuck state).
  no_shift_report_leak       No mouse report carries the Shift modifier bit (the forced selection must
                             never be reported to the app as a shift-press).
  shift_drag_copies_once     Shift+drag still copies the selection (existing behaviour).

  env -u DISPLAY -u WAYLAND_DISPLAY xvfb-run -a python3 scripts/check_web_mouse_mode_drag_copy.py
"""
import http.server
import json
import os
import re
import subprocess
import threading
import time
from pathlib import Path

from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / "web/crates/termdeck-web-server/assets"
HTML = """<!doctype html><html><head><link rel="stylesheet" href="/terminal.css"></head>
<body style="margin:0;background:#111;color:#eee">
<div id="host" style="position:fixed;left:20px;top:20px;width:720px;height:360px"></div>
<script src="/terminal.js"></script><script src="/terminal-copy.js"></script></body></html>"""
INSTALL = """() => {
    window.sent = [];
    window.api = window.TermDeckTerminal.createTerminal(document.getElementById("host"), {webgl: false});
    window.api.terminal.onData(data => window.sent.push(data));
    window.disposeCopy = window.T1000TerminalCopy.install(document.getElementById("host"), window.api, {
        isController: () => true,
    });
    window.api.write("\\x1b[?1049h\\x1b[?1003h\\x1b[?1006h\\x1b[HMOUSE_MODE_TOKEN_ABC\\r\\nSECOND_LINE_TEXT\\r\\n");
    window.api.focus(false);
}"""


def serve():
    files = {
        "/": (HTML.encode(), "text/html"),
        "/terminal.js": ((ASSETS / "terminal.js").read_bytes(), "text/javascript"),
        "/terminal-copy.js": ((ASSETS / "terminal-copy.js").read_bytes(), "text/javascript"),
        "/terminal.css": ((ASSETS / "terminal.css").read_bytes(), "text/css"),
    }

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            data, kind = files.get(self.path, (b"missing", "text/plain"))
            self.send_response(200 if self.path in files else 404)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def xclip_get():
    result = subprocess.run(["xclip", "-o", "-selection", "clipboard", "-t", "text/plain"],
                            capture_output=True, text=True)
    return result.stdout if result.returncode == 0 else ""


def xclip_set(text):
    subprocess.run(["xclip", "-i", "-selection", "clipboard"], input=text, text=True, check=True)
    for _ in range(20):
        if xclip_get() == text:
            return
        time.sleep(0.05)


def reports(page):
    """Parse SGR mouse reports sent to the app: (code, x, y, final)."""
    found = []
    for chunk in page.evaluate("window.sent"):
        for match in re.finditer(r"\x1b\[<(\d+);(\d+);(\d+)([Mm])", chunk):
            found.append((int(match.group(1)), int(match.group(2)), int(match.group(3)), match.group(4)))
    return found


def open_page(browser, port):
    context = browser.new_context()
    page = context.new_page()
    page.goto(f"http://127.0.0.1:{port}/", wait_until="load")
    page.evaluate(INSTALL)
    page.wait_for_timeout(250)
    box = page.locator(".xterm-screen").bounding_box()
    cell = box["width"] / page.evaluate("api.dimensions().cols")
    row = box["height"] / page.evaluate("api.dimensions().rows")
    return context, page, box, cell, row


def drag(page, box, cell, row, shift=False):
    if shift:
        page.keyboard.down("Shift")
    page.mouse.move(box["x"] + cell * 0.5, box["y"] + row * 0.5)
    page.mouse.down()
    page.mouse.move(box["x"] + cell * 12.5, box["y"] + row * 0.5, steps=10)
    page.mouse.up()
    if shift:
        page.keyboard.up("Shift")
    page.wait_for_timeout(600)


def check(browser, port, name):
    context, page, box, cell, row = open_page(browser, port)
    try:
        xclip_set("BEFORE_MOUSE_MODE")
        if name == "click_reaches_app":
            page.mouse.click(box["x"] + cell * 3.5, box["y"] + row * 0.5)
            page.wait_for_timeout(500)
            seen = reports(page)
            presses = [r for r in seen if r[3] == "M" and r[0] == 0]
            releases = [r for r in seen if r[3] == "m"]
            ok = bool(presses) and bool(releases) and not page.evaluate("api.selection()") \
                and xclip_get() == "BEFORE_MOUSE_MODE"
            return {"ok": ok, "reports": seen[:6], "selection": page.evaluate("api.selection()")}
        if name == "wheel_reaches_app":
            page.mouse.move(box["x"] + cell * 3.5, box["y"] + row * 0.5)
            page.mouse.wheel(0, -240)
            page.wait_for_timeout(500)
            wheel = [r for r in reports(page) if r[0] in (64, 65)]
            return {"ok": bool(wheel), "wheel_reports": len(wheel)}
        if name == "click_after_drag_works":
            drag(page, box, cell, row)
            before = len(reports(page))
            page.mouse.click(box["x"] + cell * 3.5, box["y"] + row * 1.5)
            page.wait_for_timeout(500)
            tail = reports(page)[before:]
            presses = [r for r in tail if r[3] == "M" and r[0] == 0]
            releases = [r for r in tail if r[3] == "m"]
            return {"ok": len(presses) == 1 and len(releases) == 1, "presses": len(presses), "releases": len(releases)}
        shift = name == "shift_drag_copies_once"
        drag(page, box, cell, row, shift=shift)
        selection = page.evaluate("api.selection()")
        clipboard = xclip_get()
        seen = reports(page)
        if name in ("plain_drag_copies", "shift_drag_copies_once"):
            ok = bool(selection) and "MOUSE" in selection and clipboard == selection
            return {"ok": ok, "selection": selection, "clipboard": clipboard}
        if name == "drag_not_reported_to_app":
            buttoned = [r for r in seen if (r[3] == "M" and (r[0] & 3) != 3 and (r[0] < 64)) or r[3] == "m"]
            return {"ok": not buttoned and bool(selection), "button_reports": buttoned[:6], "total": len(seen)}
        if name == "no_shift_report_leak":
            leaked = [r for r in seen if r[0] & 4]
            return {"ok": not leaked and bool(seen), "leaked": leaked[:5], "total": len(seen)}
        raise AssertionError(name)
    finally:
        context.close()


def main():
    import argparse
    parser = argparse.ArgumentParser()
    parser.add_argument("--contract", default="", help="label of the bead whose contract measures this run")
    parser.parse_args()
    server = serve()
    port = server.server_address[1]
    names = ["plain_drag_copies", "click_reaches_app", "drag_not_reported_to_app",
             "no_shift_report_leak", "shift_drag_copies_once", "wheel_reaches_app", "click_after_drag_works"]
    checks = {}
    with sync_playwright() as playwright:
        for name in names:
            browser = playwright.chromium.launch(
                executable_path=os.environ.get("BROWSER_EXE", "/usr/bin/brave"), headless=False,
                args=["--no-sandbox", "--disable-dev-shm-usage"],
            )
            try:
                checks[name] = check(browser, port, name)
            finally:
                browser.close()
    server.shutdown()
    failed = sum(1 for value in checks.values() if not value["ok"])
    print(json.dumps({"checks": checks, "failed_paths": failed, "total_paths": len(checks)}, indent=2))
    return 1 if failed else 0


if __name__ == "__main__":
    os.environ.pop("WAYLAND_DISPLAY", None)
    raise SystemExit(main())
