#!/usr/bin/env python3
"""Real-Brave verifier for t1000-nfn clipboard follow-up (4 paths).

Paths (each must pass; failed_paths is the hill-climb metric):
  ctrl_shift_v_image   Ctrl+Shift+V with an image-only clipboard uploads+pastes the image.
  ctrl_v_image         Ctrl+V with an image-only clipboard still uploads+pastes (regression guard).
  osc52_copy           An application OSC 52 copy ends on the real clipboard (directly or via one click).
  exec_ok_not_denied   writeText rejected but execCommand succeeded -> clipboard holds text and the
                       notice does not claim permission was denied.

Run under a virtual X display, never the shared :100 display:
  env -u DISPLAY -u WAYLAND_DISPLAY xvfb-run -a python3 scripts/check_web_clipboard_followup.py
"""
import base64
import http.server
import json
import os
import subprocess
import tempfile
import threading
from pathlib import Path


from playwright.sync_api import sync_playwright  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / "web/crates/termdeck-web-server/assets"
PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII="
)

HTML = """<!doctype html><html><head><link rel="stylesheet" href="/terminal.css"></head>
<body style="margin:0;background:#111;color:#eee">
<div id="host" style="position:fixed;left:20px;top:20px;width:720px;height:360px"></div>
<script src="/terminal.js"></script><script src="/terminal-copy.js"></script></body></html>"""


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


def xclip_set_text(text):
    subprocess.run(["xclip", "-i", "-selection", "clipboard"], input=text, text=True, check=True)


INSTALL = """(opts) => {
    window.uploads = []; window.pasted = [];
    window.fetch = async (url, init) => {
        window.uploads.push({url, type: init.headers["Content-Type"], size: init.body.length});
        return {ok: true, status: 200, json: async () => ({ok: true, path: "/tmp/uploaded.png"})};
    };
    if (opts.rejectWriteText) {
        Object.defineProperty(navigator.clipboard, "writeText", {configurable: true, value: () =>
            Promise.reject(new DOMException("blocked", "NotAllowedError"))});
    }
    window.api = window.TermDeckTerminal.createTerminal(document.getElementById("host"), {webgl: false});
    const original = window.api.paste.bind(window.api);
    window.api.paste = text => { window.pasted.push(text); original(text); };
    window.disposeCopy = window.T1000TerminalCopy.install(document.getElementById("host"), window.api, {
        isController: () => true, uploadImageUrl: () => "/upload",
    });
    window.api.focus(false);
}"""


def fresh_page(browser, port, **opts):
    context = browser.new_context()
    context.grant_permissions(["clipboard-read", "clipboard-write"], origin=f"http://127.0.0.1:{port}")
    page = context.new_page()
    page.goto(f"http://127.0.0.1:{port}/", wait_until="load")
    page.evaluate(INSTALL, opts)
    page.wait_for_timeout(150)
    return context, page


def image_paste_path(browser, port, combo, png_file):
    context, page = fresh_page(browser, port)
    holder = subprocess.Popen(["xclip", "-selection", "clipboard", "-t", "image/png", "-i", str(png_file)])
    try:
        page.wait_for_timeout(300)
        page.keyboard.press(combo)
        page.wait_for_timeout(1200)
        state = page.evaluate("({uploads: window.uploads, pasted: window.pasted})")
        ok = len(state["uploads"]) == 1 and state["uploads"][0]["type"] == "image/png" \
            and state["pasted"] == ["/tmp/uploaded.png"]
        return {"ok": ok, **state}
    finally:
        holder.terminate()
        context.close()


def osc52_path(browser, port):
    context, page = fresh_page(browser, port)
    try:
        xclip_set_text("BEFORE_OSC52")
        secret = "OSC52_SECRET_FROM_APP"
        encoded = base64.b64encode(secret.encode()).decode()
        # Delivered from a timer: no user gesture, like a WebSocket frame.
        page.evaluate("(e) => setTimeout(() => api.write('\\x1b]52;c;' + e + '\\x07'), 0)", encoded)
        page.wait_for_timeout(900)
        steps = ["direct"] if xclip_get() == secret else []
        if not steps:
            retry = page.get_by_role("button", name="Copy selection")
            if retry.count() and retry.first.is_visible():
                retry.first.click()
                page.wait_for_timeout(500)
                steps.append("click")
        notice = page.locator(".terminal-copy-notice").inner_text() if page.locator(".terminal-copy-notice").is_visible() else ""
        return {"ok": xclip_get() == secret, "steps": steps, "notice": notice, "clipboard": xclip_get()}
    finally:
        context.close()


def exec_ok_path(browser, port):
    context, page = fresh_page(browser, port, rejectWriteText=True)
    try:
        page.evaluate("api.write('EXEC_OK_TOKEN_1234\\r\\n')")
        page.wait_for_timeout(200)
        xclip_set_text("BEFORE_EXEC")
        box = page.locator(".xterm-screen").bounding_box()
        cell = box["width"] / page.evaluate("api.dimensions().cols")
        row = box["height"] / page.evaluate("api.dimensions().rows")
        page.mouse.move(box["x"] + cell * 0.5, box["y"] + row * 0.5)
        page.mouse.down()
        page.mouse.move(box["x"] + cell * 12.5, box["y"] + row * 0.5, steps=8)
        page.mouse.up()
        page.wait_for_timeout(600)
        selected = page.evaluate("api.selection()")
        notice = page.locator(".terminal-copy-notice").inner_text() if page.locator(".terminal-copy-notice").is_visible() else ""
        clipboard = xclip_get()
        ok = bool(selected) and clipboard == selected and "denied" not in notice.lower() and "Selection copied" in notice
        return {"ok": ok, "selection": selected, "notice": notice, "clipboard": clipboard}
    finally:
        context.close()


def main():
    tmp = Path(tempfile.mkdtemp(prefix="clip-followup-"))
    png_file = tmp / "shot.png"
    png_file.write_bytes(PNG)
    server = serve()
    port = server.server_address[1]
    checks = {}
    runners = {
        "ctrl_shift_v_image": lambda b: image_paste_path(b, port, "Control+Shift+KeyV", png_file),
        "ctrl_v_image": lambda b: image_paste_path(b, port, "Control+KeyV", png_file),
        "osc52_copy": lambda b: osc52_path(b, port),
        "exec_ok_not_denied": lambda b: exec_ok_path(b, port),
    }
    with sync_playwright() as playwright:
        for name, run in runners.items():
            # One browser per path: Chromium keeps X11 clipboard ownership across contexts.
            browser = playwright.chromium.launch(
                executable_path=os.environ.get("BROWSER_EXE", "/usr/bin/brave"), headless=False,
                args=["--no-sandbox", "--disable-dev-shm-usage"],
            )
            try:
                checks[name] = run(browser)
            finally:
                browser.close()
    server.shutdown()
    failed = sum(1 for value in checks.values() if not value["ok"])
    print(json.dumps({"checks": checks, "failed_paths": failed, "total_paths": len(checks)}, indent=2))
    return 1 if failed else 0


if __name__ == "__main__":
    os.environ.pop("WAYLAND_DISPLAY", None)
    raise SystemExit(main())
