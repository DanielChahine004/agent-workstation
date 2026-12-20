#!/usr/bin/env python3
"""Page smoke of the Setup view: `/#setup` at 390 px, no JavaScript error, every row drawn, the Install button runs a stub installer.

    setup_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]

Starts `job serve --port 0` on a scratch state folder and HOME (never port 8765), with PATH limited to /usr/bin:/bin, so Claude Code
is not found. The installer is a stub script (JOB_SETUP_INSTALLER_URL, honoured only with JOBRS_TEST_UNITS): the real one never runs.
Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, shutil, stat, subprocess, sys, tempfile
from pathlib import Path

STUB = """#!/bin/sh
mkdir -p "$HOME/.local/bin"
printf '#!/bin/sh\\necho "9.9.9 (Claude Code)"\\n' > "$HOME/.local/bin/claude"
chmod +x "$HOME/.local/bin/claude"
echo installed
"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the 390 px screenshot of the page (before the install) here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="setup_smoke_"))
    (tmp / "home").mkdir()
    stub = tmp / "installer.sh"
    stub.write_text(STUB)
    stub.chmod(stub.stat().st_mode | stat.S_IXUSR)
    env = dict(os.environ, HOME=str(tmp / "home"), JOBS_STATE=str(tmp / "state"), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1",
               JOB_BACKUPS=str(tmp / "backups"), PATH="/usr/bin:/bin", JOB_SETUP_INSTALLER_URL=f"file://{stub}")
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    errors, report = [], {}
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        base = f"http://127.0.0.1:{port}"
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 844}).new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
            pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
            pg.goto(base + "/#setup", wait_until="load")
            pg.wait_for_selector("#sec-setup .su-row", timeout=10000)
            pg.wait_for_function("document.querySelectorAll('#sec-setup .su-row').length === 6", timeout=5000)
            rows = pg.eval_on_selector_all("#sec-setup .su-row", "els => els.map(e => ({name: e.querySelector('.su-name').textContent, state: (e.querySelector('.su-state') || {}).textContent || null, button: (e.querySelector('.su-btn') || {}).textContent || null}))")
            report["rows"] = rows
            report["setup_shown"] = pg.eval_on_selector("#sec-setup", "e => !e.hidden")
            report["other_tabs_hidden"] = pg.eval_on_selector_all("[data-tab]:not([data-tab=setup])", "els => els.every(e => e.hidden || e.getClientRects().length === 0)")
            report["fits_width"] = pg.evaluate("document.documentElement.scrollWidth <= innerWidth + 1")
            report["fits_height"] = pg.evaluate("document.documentElement.scrollHeight <= innerHeight + 1")
            if a.shot:
                pg.screenshot(path=a.shot)
            pg.click("#su-install")
            pg.wait_for_function("[...document.querySelectorAll('#sec-setup .su-row')].some(r => r.querySelector('.su-name').textContent === 'Claude Code' && r.querySelector('.su-state').textContent.includes('found · 9.9.9'))", timeout=40000)
            report["after_install"] = pg.eval_on_selector_all("#sec-setup .su-row", "els => els.map(e => ({name: e.querySelector('.su-name').textContent, state: (e.querySelector('.su-state') || {}).textContent || null, button: (e.querySelector('.su-btn') || {}).textContent || null}))")[1]
            # the Machine tab links to the page, and Done goes back to the Map
            pg.goto(base + "/#storage", wait_until="load")
            pg.click("#su-link")
            report["link_opens_setup"] = pg.wait_for_selector("#sec-setup .su-row", timeout=5000) is not None and pg.url.endswith("#setup")
            pg.click("#su-done")
            report["done_leaves"] = pg.eval_on_selector("#sec-setup", "e => e.hidden")
            br.close()
        names = [r["name"] for r in report["rows"]]
        claude = report["rows"][1]
        ok = (names == ["Workstation", "Claude Code", "Tailscale", "Add a machine", "Your phone", "Python 3"] and claude["button"] == "Install" and claude["state"] == "not found"
              and report["setup_shown"] and report["other_tabs_hidden"] and report["fits_width"]
              and "sign in: open a terminal and type claude" in report["after_install"]["state"] and report["after_install"]["button"] is None
              and report["link_opens_setup"] and report["done_leaves"])
        report["js_errors"] = errors
        print(json.dumps(report, indent=1))
        return 0 if ok and not errors else 1
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
