"""Exercise real xterm keyboard clears and touch routing without a live session."""

import argparse
import json
import os
from pathlib import Path

from playwright.sync_api import sync_playwright


ASSETS = Path(__file__).resolve().parents[1] / "web/crates/termdeck-web-server/assets"


def swipe(cdp, delta=33, *, horizontal=False):
    for step in range(7):
        offset = delta * step
        point = {"x": 100 + (offset if horizontal else 0), "y": 300 + (0 if horizontal else offset)}
        cdp.send("Input.dispatchTouchEvent", {
            "type": "touchMove" if step else "touchStart", "touchPoints": [point],
        })
    cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})


def check(browser):
    page = browser.new_page(viewport={"width": 390, "height": 800}, is_mobile=True, has_touch=True)
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))
    page.set_content("""<!doctype html><meta name="viewport" content="width=device-width, initial-scale=1">
        <div class="xterm-shell"><div class="xterm-host" id="term"></div></div>""")
    for asset in ("terminal.css", "app.css"):
        page.add_style_tag(path=str(ASSETS / asset))
    for asset in ("terminal.js", "terminal-scroll.js"):
        page.add_script_tag(path=str(ASSETS / asset))
    page.evaluate("""() => {
        const host = document.querySelector('#term');
        window.mine = false;
        window.inputs = [];
        window.pages = [];
        window.api = TermDeckTerminal.createTerminal(host, {webgl: false, scrollback: 500});
        window.termScroll = T1000TerminalScroll.install(host, api, {
            isController: () => mine,
            onApplicationScroll: (direction, count) => pages.push({direction, count}),
        });
        api.onData(bytes => inputs.push({bytes: [...bytes], wheel: termScroll.isWheelInput()}));
        window.write = s => new Promise(resolve => api.write(s, resolve));
        window.buffer = () => api.terminal.buffer.active;
        window.line = i => buffer().getLine(i)?.translateToString(true);
        api.focus(false);
    }""")
    cdp = page.context.new_cdp_session(page)

    def write(text):
        page.evaluate("s => write(s)", text)

    # Bash with TERM=tmux-256color uses home + ED0. Other shells use ED2.
    write("visible-marker\r\n$ ")
    page.keyboard.press("Control+l")
    write("\x1b[H\x1b[")
    write("J$ ")
    clear = page.evaluate("[inputs, buffer().baseY, line(0), line(buffer().baseY)]")
    write("history\r\n" * 120)
    start = page.evaluate("buffer().viewportY")
    swipe(cdp)
    up = page.evaluate("buffer().viewportY")
    print(json.dumps({"ctrl_l": clear, "start": start, "swipe": up}), flush=True)
    assert clear == [[{"bytes": [12], "wheel": False}], 2, "visible-marker", "$ "], clear
    assert 0 < up < start
    assert page.evaluate("inputs.length === 1 && !pages.length")
    swipe(cdp, -33)
    assert page.evaluate("buffer().viewportY") == start
    swipe(cdp, horizontal=True)
    assert page.evaluate("buffer().viewportY") == start

    write("second-marker")
    page.keyboard.press("Control+l")
    write("\x1b[2J\x1b[Hnext")
    assert page.evaluate("line(buffer().baseY - 1) === 'second-marker' && line(buffer().baseY) === 'next'")
    assert page.evaluate("line(0)") == "visible-marker"
    # Ordinary redraws must not spam scrollback. An explicit history purge still works.
    base = page.evaluate("buffer().baseY")
    write("\x1b[H\x1b[Jredraw\x1b[2J\x1b[H")
    assert page.evaluate("buffer().baseY") == base
    write("\x1b[3J")
    assert page.evaluate("buffer().baseY") == 0
    # Inline Codex sends ED2 followed by ED3, sometimes split across writes.
    # Retain both older history and the last visible row, then disarm.
    write("old-row\r\n" + "line\r\n" * 60 + "last-row")
    page.keyboard.press("Control+l")
    write("\x1b[r\x1b[0m\x1b[H\x1b[2J\x1b[")
    write("3J\x1b[Hprompt")
    assert page.evaluate("line(0) === 'old-row' && line(buffer().baseY - 1) === 'last-row'")
    assert page.evaluate("line(buffer().baseY) === 'prompt'")
    write("\x1b[3J")
    assert page.evaluate("buffer().baseY") == 0
    page.evaluate("inputs.length = 0")
    write("\x1b[?1049h")
    swipe(cdp)
    assert page.evaluate("!inputs.length && !pages.length"), "viewer sent input"
    page.evaluate("mine = true")
    swipe(cdp)
    pages = page.evaluate("pages")
    assert pages and all(p["direction"] == "up" and 1 <= p["count"] <= 3 for p in pages), pages
    assert page.evaluate("!inputs.length && !buffer().baseY")
    write("\x1b[?1000h\x1b[?1006h")
    swipe(cdp, -33)
    reports = page.evaluate("inputs")
    assert reports and all(r["wheel"] and bytes(r["bytes"]).startswith(b"\x1b[<65;") for r in reports), reports
    assert page.evaluate("pages") == pages
    write("\x1b[?1000l\x1b[?1049l")
    page.evaluate("api.reset()")
    write("latency\r\n" * 120)
    latency = page.evaluate("""async () => {
        const samples = [];
        for (let i = 0; i < 80; i++) {
            const start = performance.now();
            await write('X');
            samples.push(performance.now() - start);
        }
        samples.sort((a, b) => a - b);
        return {p50_ms: samples[40], p95_ms: samples[75]};
    }""")
    page.evaluate("termScroll.dispose()")
    base = page.evaluate("buffer().viewportY")
    swipe(cdp)
    assert page.evaluate("buffer().viewportY") == base
    assert not errors, errors
    page.evaluate("api.dispose()")
    page.close()
    return {"failed_scroll_paths": 0, "writes": latency, "app_pages": pages, "mouse_reports": len(reports)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", default=os.environ.get("BROWSER_EXE", "/usr/bin/brave"))
    args = parser.parse_args()
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=args.browser, headless=True)
        try:
            print(json.dumps(check(browser)))
        finally:
            browser.close()


if __name__ == "__main__":
    main()
