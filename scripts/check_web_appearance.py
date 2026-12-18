#!/usr/bin/env python3
"""Exercise real xterm appearance controls in a disposable Brave page."""

import json
import os
from pathlib import Path

from playwright.sync_api import sync_playwright


ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / "web/crates/termdeck-web-server/assets"


def attach(page):
    page.evaluate("""() => {
        window.T1000Backdrop = () => {};
        window.T1000Files = {
            configure: () => {}, id: () => '0'.repeat(32),
            management: async () => ({}),
        };
        window.T1000Management.configure({});
        const host = document.querySelector('#terminal');
        const settings = window.T1000UI.preferences();
        window.term = window.TermDeckTerminal.createTerminal(host, {...settings, webgl: false});
        window.term.fitGrid(160, 45);
        const tools = window.T1000UI.attachWorkspace({
            root: document.querySelector('#root'),
            toolbar: document.querySelector('#toolbar'),
            menu: document.querySelector('#menu'),
            getPanes: () => [{id:'one',title:'one',cwd:'/home/arch',status:'running'}],
            selectPane: () => {}, getTerminal: () => window.term,
            newTab: () => {}, runAction: () => {}, loadHidden: async () => [],
            restoreHidden: async () => {}, getWindow: () => ({id:'window'}),
            refresh: async () => {}, snapshot: async () => ({windows:[]}),
            appPath: path => '/t1000' + path,
        });
        const panel = document.querySelector('#menu .workspace-action-panel');
        panel.append(...tools.tabMenuItems(), ...tools.menuItems(), Object.assign(document.createElement('a'), {textContent:'All windows', className:'workspace-action-link workspace-menu-window workspace-menu-mobile-only'}));
        tools.updateTabs([{id:'one',title:'one',cwd:'/home/arch',status:'running'}], 'one');
    }""")


def state(page):
    return page.evaluate("""() => ({
        fontSize: window.term.terminal.options.fontSize,
        cursorStyle: window.term.terminal.options.cursorStyle,
        palette: window.term.terminal.options.theme.background,
        cursorColor: window.term.terminal.options.theme.cursor,
        fontFamily: window.term.terminal.options.fontFamily,
        blink: window.term.terminal.options.cursorBlink,
        scrollback: window.term.terminal.options.scrollback,
        overflow: document.querySelector('#terminal').dataset.termdeckOverflow,
        clientWidth: document.querySelector('#terminal').clientWidth,
        scrollWidth: document.querySelector('#terminal').scrollWidth,
        columns: window.term.terminal.cols,
        rows: window.term.terminal.rows,
        saved: JSON.parse(localStorage.getItem('t1000.appearance') || '{}'),
    })""")


def main():
    evidence = os.environ.get("TERMDECK_APPEARANCE_EVIDENCE_DIR")
    evidence_dir = Path(evidence) if evidence else None
    if evidence_dir:
        evidence_dir.mkdir(parents=True, exist_ok=True)
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(
            executable_path=os.environ.get("BROWSER_EXE", "/usr/bin/brave"), headless=not os.environ.get("DISPLAY"),
            args=["--no-sandbox", "--disable-dev-shm-usage"],
        )
        try:
            page = browser.new_page(viewport={"width": 1200, "height": 800})
            page.route("https://termdeck.test/**", lambda route: route.fulfill(
                status=200, content_type="text/html", body="""<!doctype html><html><body>
                <div id='root'><div class='workspace-title'>Fixture</div>
                <div class='workspace-tabbar'></div>
                <div class='workspace-shell'><div id='terminal'></div></div></div>
                <div id='toolbar'></div><div style='position:fixed;top:8px;right:8px;z-index:20'>
                <details id='menu' class='workspace-actions'><summary>Actions</summary>
                <div class='workspace-action-panel'></div></details></div>
                </body></html>"""))
            page.goto("https://termdeck.test/")
            page.add_style_tag(path=str(ASSETS / "app.css"))
            page.add_style_tag(path=str(ASSETS / "terminal.css"))
            page.add_style_tag(content="""
                #terminal {width: min(1185px, calc(100vw - 16px));
                    height: min(685px, calc(100vh - 16px)); overflow: auto;}
                #terminal .xterm {height: max-content; width: max-content;}
            """)
            for asset in ("terminal.js", "app.js", "codex-palette.js", "workspace-ui.js"):
                page.add_script_tag(path=str(ASSETS / asset))
            page.evaluate("localStorage.setItem('t1000.appearance', JSON.stringify({cursorBlink:true}))")
            attach(page)
            assert state(page)["blink"] is False
            menu_names = page.locator("#menu button").all_text_contents()
            assert menu_names == [
                "Move to window…", "Find in terminal", "Show sidebar", "All tabs", "Settings",
            ], menu_names
            home_names = page.evaluate("""() => {
                const header = document.createElement('header');
                T1000Management.home(header);
                return [...header.querySelectorAll('button')].map(button => button.textContent);
            }""")
            assert "Codex accounts" in home_names and "Client files" in home_names, home_names
            assert not any(name in {"Terminal appearance", "Settings · themes and fonts"} for name in menu_names), menu_names
            page.locator("#menu summary").focus()
            page.keyboard.press("Enter")
            assert page.evaluate("""() => {
                const panel = document.querySelector('#menu .workspace-action-panel');
                const settings = [...panel.querySelectorAll('button')]
                    .find(item => item.textContent === 'Settings');
                const panelRect = panel.getBoundingClientRect();
                const itemRect = settings.getBoundingClientRect();
                return panel.scrollTop === 0 && panel.scrollHeight <= panel.clientHeight
                    && itemRect.top >= panelRect.top
                    && itemRect.bottom <= Math.min(panelRect.bottom, innerHeight);
            }"""), "Settings is outside the initial visible menu viewport or menu scrolls"
            if evidence_dir:
                page.screenshot(path=str(evidence_dir / "settings-menu-desktop.png"))
            page.get_by_role("button", name="Settings", exact=True).click()
            page.get_by_role("button", name="Keyboard shortcuts", exact=True).click()
            page.get_by_text("Ctrl + Alt + T", exact=True).wait_for()
            page.get_by_role("button", name="Back to settings", exact=True).click()
            assert "Current here:" in page.get_by_role("status").first.inner_text()
            page.get_by_label("Terminal text size (px)").fill("24")
            page.get_by_label("Terminal text size (px)").dispatch_event("change")
            page.get_by_label("Cursor shape").select_option("bar")
            page.get_by_label("Scrollback lines").fill("1200")
            page.get_by_label("Scrollback lines").dispatch_event("change")
            page.get_by_label("Terminal palette").select_option("nord")
            page.get_by_label("Terminal font", exact=True).select_option("system")
            page.get_by_label("Interface theme").select_option("light")
            page.get_by_label("Interface font", exact=True).fill("Liberation Sans")
            page.get_by_label("Interface font", exact=True).dispatch_event("change")
            assert "Applied here:" in page.get_by_role("status").first.inner_text()
            assert page.locator("html").get_attribute("data-chrome") == "light"
            assert page.get_by_label("Cursor color").is_disabled()
            assert page.get_by_label("Cursor color").input_value() == "#ffffff"
            assert page.get_by_label("Cursor color").get_attribute("placeholder") == "Always white"
            assert page.get_by_label("Blink cursor").count() == 0
            applied = state(page)
            assert applied["fontSize"] == 24 and applied["saved"]["fontSize"] == 24, applied
            assert applied["columns"] == 160 and applied["rows"] == 45, applied
            assert applied["overflow"] == "true", applied
            assert applied["cursorStyle"] == "bar" and applied["scrollback"] == 1200, applied
            assert applied["fontFamily"] == "monospace" and not applied["blink"], applied
            assert applied["palette"] == "#2e3440", applied
            assert applied["cursorColor"] == "#ffffff", applied
            switched = page.evaluate("""() => {
                const host = document.createElement('div');
                host.style.cssText = 'width:760px;height:400px;overflow:auto';
                document.body.append(host);
                const next = window.TermDeckTerminal.createTerminal(host,
                    {...window.T1000UI.preferences(), webgl: false});
                next.fitGrid(160, 45);
                const result = {fontSize: next.terminal.options.fontSize,
                    palette: next.terminal.options.theme.background,
                    cursor: next.terminal.options.cursorStyle,
                    scrollback: next.terminal.options.scrollback};
                next.dispose(); host.remove();
                return result;
            }""")
            assert switched == {"fontSize": 24, "palette": "#2e3440",
                                "cursor": "bar", "scrollback": 1200}, switched
            page.get_by_label("Terminal text size (px)").fill("9")
            page.get_by_label("Terminal text size (px)").dispatch_event("change")
            assert state(page)["fontSize"] == 24, "invalid size changed terminal"
            page.get_by_label("Terminal text size (px)").fill("24")
            page.get_by_role("button", name="Close").first.click()
            page.set_viewport_size({"width": 760, "height": 640})
            narrow = state(page)
            assert narrow["fontSize"] == 24 and narrow["scrollWidth"] > narrow["clientWidth"], narrow
            page.reload()
            page.add_style_tag(path=str(ASSETS / "app.css"))
            page.add_style_tag(path=str(ASSETS / "terminal.css"))
            page.add_style_tag(content="""
                #terminal {width: min(1185px, calc(100vw - 16px));
                    height: min(685px, calc(100vh - 16px)); overflow: auto;}
                #terminal .xterm {height: max-content; width: max-content;}
            """)
            for asset in ("terminal.js", "app.js", "codex-palette.js", "workspace-ui.js"):
                page.add_script_tag(path=str(ASSETS / asset))
            attach(page)
            restored = state(page)
            assert restored["fontSize"] == 24 and restored["cursorStyle"] == "bar", restored
            assert restored["palette"] == "#2e3440" and restored["scrollback"] == 1200, restored
            assert restored["cursorColor"] == "#ffffff" and restored["fontFamily"] == "monospace", restored
            page.locator("#menu summary").click()
            assert page.evaluate("""() => {
                const panel = document.querySelector('#menu .workspace-action-panel');
                const settings = [...panel.querySelectorAll('button')]
                    .find(item => item.textContent === 'Settings');
                return panel.scrollTop === 0 && panel.scrollHeight <= panel.clientHeight
                    && settings.getBoundingClientRect().bottom <= Math.min(
                        panel.getBoundingClientRect().bottom, innerHeight);
            }"""), "Settings is outside the compact visible menu viewport"
            if evidence_dir:
                page.screenshot(path=str(evidence_dir / "settings-menu-compact.png"))
            page.get_by_role("button", name="Settings", exact=True).click()
            assert "Warm paper" in page.get_by_role("status").first.inner_text()
            assert "Liberation Sans" in page.get_by_role("status").first.inner_text()
            page.get_by_role("button", name="Reset to defaults").click()
            reset = state(page)
            assert reset["blink"] is False and reset["saved"]["cursorBlink"] is False, reset
            assert reset["fontSize"] == 13 and reset["cursorStyle"] == "block", reset
            assert reset["scrollback"] == 20000 and reset["saved"]["fontSize"] == 13, reset
            print(json.dumps({"ok": True, "applied": applied, "restored": restored, "reset": reset}))
        finally:
            browser.close()


if __name__ == "__main__":
    main()
