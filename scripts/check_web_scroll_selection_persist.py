#!/usr/bin/env python3
"""Multi-screen scroll-selection and hover preservation check in real codex-local & Bash:
1. drag_plus_wheel_up_keeps_selection_visible: dragging + wheeling UP in codex-local
   keeps xterm selection visible immediately after wheel while mouse is still held.
2. drag_plus_wheel_up_copies_full_multiscreen_range: releasing mouse copies stitched
   multi-screen text including both newly scrolled-in top rows and scrolled-off anchor rows.
3. drag_above_top_edge_autoscrolls_and_copies: dragging above the top edge auto-scrolls
   codex-local up and copies both scrolled-in top rows and original bottom anchor rows.
4. post_select_hover_and_wheel_preserve_selection: after release, hovering and wheeling
   preserve selection, Ctrl+Shift+C copies it, and a plain click dismisses it.
5. bash_normal_scroll_selection_unchanged: normal-buffer Bash drag + wheel keeps selection
   and copies properly.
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


def xclip_get() -> str:
    r = subprocess.run(
        ["xclip", "-o", "-selection", "clipboard", "-t", "text/plain"],
        capture_output=True, text=True,
    )
    return r.stdout if r.returncode == 0 else ""


def xclip_set(text: str, timeout: float = 3.0) -> None:
    subprocess.run(
        ["xclip", "-i", "-selection", "clipboard"],
        input=text, text=True, check=True,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if xclip_get() == text:
            return
        time.sleep(0.02)
    raise RuntimeError(f"xclip_set timed out setting sentinel {text!r}; got {xclip_get()[:40]!r}")


def xclip_wait_not(sentinel: str, timeout: float = 2.0) -> str:
    deadline = time.monotonic() + timeout
    val = xclip_get()
    while time.monotonic() < deadline:
        if val and val != sentinel:
            return val
        time.sleep(0.05)
        val = xclip_get()
    return val


def extract_rows(text: str, prefix: str = "CODEX_SCROLL_ROW_") -> list[int]:
    return [int(m.group(1)) for m in re.finditer(rf"{re.escape(prefix)}(\d+)", text or "")]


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


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server-binary", type=Path, required=True)
    parser.add_argument("--codex-binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--chromium", type=Path, default=Path("/usr/bin/brave"))
    args = parser.parse_args()
    binary, codex = args.server_binary.resolve(), args.codex_binary.resolve()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    runtime = proof.ROOT / ".termdeck/qa"
    runtime.mkdir(mode=0o700, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="ssp-", dir=runtime))
    result = {
        "checks": {},
        "binary_sha256": proof.sha256_file(binary),
        "codex_sha256": proof.sha256_file(codex),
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
        bash_stub = root / "bash_stub.py"
        bash_stub.write_text(
            "import os,sys,tty\ntty.setraw(0)\n"
            "out = ['\\x1b[?1049l']\n"
            "for i in range(120):\n"
            "    out.append(f'BASH_SCROLL_ROW_{i:04d} normal buffer line text alpha beta\\r\\n')\n"
            "os.write(1, ''.join(out).encode())\n"
            "while True:\n"
            "    b = os.read(0, 65536)\n"
            "    if not b: break\n"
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
        codex_cmd = (
            shlex.join([str(codex), "--no-daemon", "resume", identity])
            + "; exec "
            + shlex.join([sys.executable, str(logger), str(root / "stale.raw")])
        )
        bash_cmd = shlex.join([sys.executable, str(bash_stub)])
        tabs = {}
        for label, cmd in [("Codex", codex_cmd), ("Bash", bash_cmd)]:
            payload = proof.run_json([
                str(t1000), "new", "--db", str(db), "--cwd", str(root),
                "--window-id", "win-ssp", "--window-title", "ScrollSel",
                "--name", label, "--command", cmd,
            ], env=env)
            tabs[label] = payload["tabs"][0]["id"]
        result["codex_version"] = subprocess.run(
            [str(codex), "--version"], env=env, text=True, capture_output=True, check=True,
        ).stdout.strip()
        origin = f"http://127.0.0.1:{proof.free_port()}"
        secret = proof.invitation(binary, auth, "ScrollSel fixture")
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
            page = ctx.new_page()
            page.set_default_timeout(20000)
            errors: list[str] = []
            page.on("pageerror", lambda e: errors.append(str(e)[:200]))
            flow = result["flow"] = {}

            def snap(prefix: str = "CODEX_SCROLL_ROW_"):
                return page.evaluate("""(prefix) => {
                  const host = document.querySelector('#terminal-xterm');
                  const a = host.termdeckTerminal;
                  const t = a.terminal;
                  const txt = a.readBuffer();
                  const re = new RegExp(prefix + '(\\\\d+)', 'g');
                  const rows = [...txt.matchAll(re)].map(m => Number(m[1]));
                  const sel = a.selection() || '';
                  const noticeEl = document.querySelector('.terminal-copy-notice span');
                  const noticeWrap = document.querySelector('.terminal-copy-notice');
                  return {
                    cols: t.cols,
                    rows: t.rows,
                    state: document.querySelector('#terminal-status').dataset.state,
                    mouse: t.modes.mouseTrackingMode,
                    buf: t.buffer.active.type,
                    hasSel: typeof t.hasSelection === 'function' ? t.hasSelection() : Boolean(sel),
                    selLen: sel.length,
                    selSample: sel.slice(0, 120),
                    rowCount: rows.length,
                    minRow: rows.length ? Math.min(...rows) : -1,
                    maxRow: rows.length ? Math.max(...rows) : -1,
                    notice: noticeEl ? noticeEl.textContent : '',
                    noticeHidden: noticeWrap ? noticeWrap.hidden : true,
                  };
                }""", prefix)

            def row_bounds(prefix: str = "CODEX_SCROLL_ROW_"):
                return page.evaluate("""(prefix) => {
                  const host = document.querySelector('#terminal-xterm');
                  const a = host.termdeckTerminal;
                  const t = a.terminal;
                  const b = t.buffer.active;
                  const hRect = host.getBoundingClientRect();
                  const sRect = t.element.querySelector('.xterm-screen').getBoundingClientRect();
                  const cw = sRect.width / t.cols;
                  const rh = sRect.height / t.rows;
                  const re = new RegExp(prefix + '(\\\\d+)');
                  const visible = [];
                  for (let y = 0; y < t.rows; y += 1) {
                    const cy = sRect.top + (y + 0.5) * rh;
                    if (cy < hRect.top + 4 || cy > hRect.bottom - 4) continue;
                    const text = b.getLine(b.viewportY + y)?.translateToString(true) || '';
                    const m = text.match(re);
                    if (m) visible.push({y, row: Number(m[1])});
                  }
                  return {x: sRect.left, y: sRect.top, width: sRect.width, height: sRect.height, cw, rh, visible};
                }""", prefix)

            # Open Codex tab and wait for rows to render.
            page.goto(origin + "/scrollsel/t/" + tabs["Codex"])
            proof.wait_until(
                lambda: page.evaluate("() => !!document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer().includes('CODEX_SCROLL_ROW_024')"),
                timeout=30, detail="codex ready",
            )
            page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.focus()")
            proof.wait_until(
                lambda: page.evaluate("document.querySelector('#terminal-status').dataset.state") == "live",
                timeout=20, detail="codex live",
            )
            page.wait_for_timeout(800)

            # Scroll slightly up first so we are away from bottom live lock / footer bounce.
            mb = page.locator("#terminal-xterm .xterm-screen").bounding_box()
            page.mouse.move(mb["x"] + mb["width"] * 0.4, mb["y"] + mb["height"] * 0.4)
            for _ in range(5):
                page.mouse.wheel(0, -120)
                page.wait_for_timeout(50)
            page.wait_for_timeout(600)

            # Path 1 & 2: Drag UP + wheel UP while mouse button is HELD, then release and verify stitched clipboard.
            pre1 = snap()
            rb1 = row_bounds()
            vis1 = rb1["visible"]
            anchor1 = vis1[-2]
            head1 = vis1[2]
            xclip_set("BEFORE_DRAG_WHEEL")
            page.mouse.move(rb1["x"] + rb1["cw"] * 42, rb1["y"] + rb1["rh"] * (anchor1["y"] + 0.5))
            page.mouse.down()
            page.mouse.move(rb1["x"] + rb1["cw"] * 4, rb1["y"] + rb1["rh"] * (head1["y"] + 0.5), steps=12)
            page.wait_for_timeout(150)
            before_wheel = snap()

            for _ in range(10):
                page.mouse.wheel(0, -120)
                page.wait_for_timeout(60)
            page.wait_for_timeout(400)
            after_wheel_held = snap()

            page.mouse.up()
            clip1 = xclip_wait_not("BEFORE_DRAG_WHEEL")
            page.wait_for_timeout(200)
            after_up1 = snap()
            clip1_rows = extract_rows(clip1)
            flow["path1_2"] = {
                "pre": pre1,
                "anchor": anchor1,
                "head": head1,
                "before_wheel": before_wheel,
                "after_wheel_held": after_wheel_held,
                "after_up": after_up1,
                "clip_min_row": min(clip1_rows) if clip1_rows else -1,
                "clip_max_row": max(clip1_rows) if clip1_rows else -1,
                "clip_row_count": len(clip1_rows),
                "clip_len": len(clip1),
            }
            flow["drag_plus_wheel_up_keeps_selection_visible"] = (
                before_wheel["hasSel"]
                and after_wheel_held["hasSel"]
                and after_wheel_held["selLen"] > 0
                and after_wheel_held["minRow"] <= pre1["minRow"] - 12
            )
            flow["drag_plus_wheel_up_copies_full_multiscreen_range"] = (
                bool(clip1_rows)
                and min(clip1_rows) <= pre1["minRow"] - 8
                and max(clip1_rows) >= anchor1["row"] - 1
                and "Selection copied" in after_up1["notice"]
            )

            # Path 3: Drag above top edge auto-scrolls UP and copies both scrolled-in top and original bottom anchor.
            page.wait_for_timeout(300)
            pre3 = snap()
            rb3 = row_bounds()
            vis3 = rb3["visible"]
            anchor3 = vis3[-2]
            xclip_set("BEFORE_EDGE_AUTO")
            page.mouse.move(rb3["x"] + rb3["cw"] * 42, rb3["y"] + rb3["rh"] * (anchor3["y"] + 0.5))
            page.mouse.down()
            page.mouse.move(rb3["x"] + rb3["cw"] * 8, max(2, rb3["y"] - 25), steps=12)
            page.wait_for_timeout(1000)
            held3 = snap()
            page.mouse.up()
            clip3 = xclip_wait_not("BEFORE_EDGE_AUTO")
            page.wait_for_timeout(200)
            after3 = snap()
            clip3_rows = extract_rows(clip3)
            flow["path3"] = {
                "pre": pre3,
                "anchor": anchor3,
                "held": held3,
                "after": after3,
                "clip_min_row": min(clip3_rows) if clip3_rows else -1,
                "clip_max_row": max(clip3_rows) if clip3_rows else -1,
                "clip_row_count": len(clip3_rows),
            }
            flow["drag_above_top_edge_autoscrolls_and_copies"] = (
                held3["hasSel"]
                and after3["minRow"] <= pre3["minRow"] - 4
                and bool(clip3_rows)
                and min(clip3_rows) <= pre3["minRow"] - 3
                and max(clip3_rows) >= anchor3["row"] - 1
                and "Selection copied" in after3["notice"]
            )

            # Path 4: Post-select hover + wheel preserve selection, Ctrl+Shift+C copies it, plain click dismisses it.
            page.wait_for_timeout(300)
            rb4 = row_bounds()
            vis4 = rb4["visible"]
            r4_lo = vis4[2]
            r4_hi = vis4[6]
            xclip_set("BEFORE_POST_SEL")
            page.mouse.move(rb4["x"] + rb4["cw"] * 42, rb4["y"] + rb4["rh"] * (r4_hi["y"] + 0.5))
            page.mouse.down()
            page.mouse.move(rb4["x"] + rb4["cw"] * 4, rb4["y"] + rb4["rh"] * (r4_lo["y"] + 0.5), steps=10)
            page.mouse.up()
            clip4_init = xclip_wait_not("BEFORE_POST_SEL")
            page.wait_for_timeout(200)
            sel4_init = snap()
            sel4_rows = extract_rows(clip4_init)

            # Hover 10+ cells away without holding buttons.
            page.mouse.move(rb4["x"] + rb4["cw"] * 55, rb4["y"] + rb4["rh"] * (r4_lo["y"] + 2.5), steps=6)
            page.wait_for_timeout(250)
            sel4_hover = snap()

            # Wheel UP 3 ticks after release.
            for _ in range(3):
                page.mouse.wheel(0, -120)
                page.wait_for_timeout(60)
            page.wait_for_timeout(400)
            sel4_wheel = snap()

            # Ctrl+Shift+C must still copy the preserved selection.
            xclip_set("BEFORE_CSC")
            page.keyboard.press("Control+Shift+C")
            clip4_csc = xclip_wait_not("BEFORE_CSC")
            clip4_csc_rows = extract_rows(clip4_csc)

            # Plain click must dismiss the preserved selection.
            page.mouse.click(rb4["x"] + rb4["cw"] * 20, rb4["y"] + rb4["rh"] * (r4_lo["y"] + 1.5))
            page.wait_for_timeout(300)
            sel4_click = snap()

            flow["path4"] = {
                "init": sel4_init,
                "init_rows": sel4_rows,
                "after_hover": sel4_hover,
                "after_wheel": sel4_wheel,
                "csc_rows": clip4_csc_rows,
                "after_click": sel4_click,
            }
            flow["post_select_hover_and_wheel_preserve_selection"] = (
                sel4_init["hasSel"]
                and bool(sel4_rows)
                and sel4_hover["hasSel"]
                and sel4_wheel["hasSel"]
                and bool(clip4_csc_rows)
                and min(clip4_csc_rows) == min(sel4_rows)
                and max(clip4_csc_rows) == max(sel4_rows)
                and not sel4_click["hasSel"]
            )

            # Path 5: Normal-buffer Bash tab scroll + selection remains intact.
            page.goto(origin + "/scrollsel/t/" + tabs["Bash"])
            proof.wait_until(
                lambda: page.evaluate("() => !!document.querySelector('#terminal-xterm')?.termdeckTerminal?.readBuffer().includes('BASH_SCROLL_ROW_0119')"),
                timeout=20, detail="bash ready",
            )
            page.evaluate("document.querySelector('#terminal-xterm').termdeckTerminal.focus()")
            proof.wait_until(
                lambda: page.evaluate("document.querySelector('#terminal-status').dataset.state") == "live",
                timeout=15, detail="bash live",
            )
            page.wait_for_timeout(400)
            rb5 = row_bounds("BASH_SCROLL_ROW_")
            vis5 = rb5["visible"]
            b_hi = vis5[-2]
            b_lo = vis5[2]
            xclip_set("BEFORE_BASH")
            page.mouse.move(rb5["x"] + rb5["cw"] * 38, rb5["y"] + rb5["rh"] * (b_hi["y"] + 0.5))
            page.mouse.down()
            page.mouse.move(rb5["x"] + rb5["cw"] * 4, rb5["y"] + rb5["rh"] * (b_lo["y"] + 0.5), steps=10)
            page.wait_for_timeout(150)
            for _ in range(3):
                page.mouse.wheel(0, -120)
                page.wait_for_timeout(60)
            page.wait_for_timeout(250)
            bash_held = snap("BASH_SCROLL_ROW_")
            page.mouse.up()
            clip5 = xclip_wait_not("BEFORE_BASH")
            page.wait_for_timeout(200)
            bash_up = snap("BASH_SCROLL_ROW_")
            clip5_rows = extract_rows(clip5, "BASH_SCROLL_ROW_")
            flow["path5"] = {
                "held": bash_held,
                "up": bash_up,
                "clip_sample": clip5[:80],
                "clip_rows": [min(clip5_rows), max(clip5_rows)] if clip5_rows else [],
            }
            flow["bash_normal_scroll_selection_unchanged"] = (
                bash_held["hasSel"]
                and bool(clip5_rows)
                and len(clip5_rows) >= 4
                and "Selection copied" in bash_up["notice"]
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
        "drag_plus_wheel_up_keeps_selection_visible",
        "drag_plus_wheel_up_copies_full_multiscreen_range",
        "drag_above_top_edge_autoscrolls_and_copies",
        "post_select_hover_and_wheel_preserve_selection",
        "bash_normal_scroll_selection_unchanged",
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
