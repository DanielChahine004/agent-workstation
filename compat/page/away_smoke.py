#!/usr/bin/env python3
"""Page smoke of the Away sheet's switch of the stand-in, at 390 px: type a return time 4 days ahead, confirm, see on how many
projects the stand-in is on and why one is skipped, open the report (the switch is listed first), switch off; nothing scrolls
sideways, no JavaScript error.

    away_smoke.py --job PATH_TO_JOB_BINARY [--shots FOLDER]

Starts `job serve --port 0` on scratch projects and state (never port 8765). Runs under a Python with playwright
(PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path

SIDEWAYS = """() => [document.documentElement, ...document.querySelectorAll('#sec-away, #logdlg[open], #logdlg[open] pre, .sh-body')]
  .map((e) => e.scrollWidth - e.clientWidth)"""


def run(br, a, tmp):
    state, code = tmp / "state", tmp / "Code"
    (state / "jobs").mkdir(parents=True)
    for name, objective in (("alpha", True), ("beta", True), ("bare", False)):
        (code / name).mkdir(parents=True)
        (code / name / "correspondence.md").write_text(f"# {name}\n\n## Work\nNow: made-up work.\n")
        if objective:
            (code / name / "CLAUDE.md").write_text("## Objective\nObjective: a.\nConstraints: b.\nMeasures: c.\n")
    (tmp / "config.toml").write_text(f'state_dir = "{state}"\nproject_roots = ["{code}"]\nopt_root = "{tmp}/opt"\naway_file = "{tmp}/away.md"\n'
                                     f'away_log = "{tmp}/away-log.md"\nroster = "{tmp}/roster.md"\n')
    env = dict(os.environ, HOME=str(tmp), JOBS_STATE=str(state), JOB_CONFIG=str(tmp / "config.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"), JOB_BACKEND="posix")
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, start_new_session=True)
    errors, rep = [], {}
    loops = lambda: json.loads((state / "loops.json").read_text())
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        ctx = br.new_context(viewport={"width": 390, "height": 844}, color_scheme="dark")
        pg = ctx.new_page()
        pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
        pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
        pg.goto(f"http://127.0.0.1:{port}/", wait_until="load")
        pg.wait_for_function("!!(window.__lastStatus && window.openSheet)", timeout=30000)  # `!!`: a function as the value would be called
        pg.evaluate("window.openSheet({ t: 'away' })")
        pg.wait_for_selector("#aw-when", state="visible", timeout=10000)
        when = time.strftime("%Y-%m-%dT%H:%M", time.localtime(time.time() + 4 * 86400))
        pg.fill("#aw-when", when)
        pg.click("#aw-go")
        pg.wait_for_selector("#confirm[open]", timeout=10000)
        rep["asked"] = pg.inner_text("#cf-body")
        rep["not_yet"] = not (tmp / "away.md").exists() and not (state / "loops.json").exists()
        pg.click("#cf-yes")
        pg.wait_for_selector("#aw-sisum:has-text('Stand-in on for 2 projects')", timeout=15000)
        pg.click("#aw-sisum")
        rep["line"] = pg.inner_text("#aw-sisum")
        rep["list"] = pg.inner_text("#aw-silist")
        rep["counts"] = pg.inner_text("#aw-sicount")
        rep["loops_on"] = sorted(n for n, x in loops()["projects"].items() if x["on"])
        rep["sideways"] = pg.evaluate(SIDEWAYS)
        if a.shots:
            pg.wait_for_timeout(3500)  # the passing notices go
            pg.screenshot(path=f"{a.shots}/away_sheet_on.png")
        pg.click("#aw-report")
        pg.wait_for_selector("#ld-pre:has-text('Switches (check that each is yours)')", timeout=10000)
        rep["report"] = pg.inner_text("#ld-pre")
        rep["sideways"] += pg.evaluate(SIDEWAYS)
        if a.shots:
            pg.screenshot(path=f"{a.shots}/away_sheet_report.png")
        pg.click("#ld-close")
        pg.click("#aw-off")
        pg.wait_for_selector("#aw-sisum", state="hidden", timeout=15000)
        pg.wait_for_function("document.getElementById('aw-state').textContent === 'Away mode is off.'", timeout=15000)
        rep["off"] = [(tmp / "away.md").exists(), [x["on"] for x in loops()["projects"].values()]]
        ctx.close()
        ok = ("for 2 projects until " in rep["asked"] and "everything outward is parked" in rep["asked"] and rep["not_yet"] and "; 1 skipped" in rep["line"]
              and "bare: skipped, " in rep["list"] and "calls 0 of 150" in rep["counts"] and rep["loops_on"] == ["alpha", "beta"]
              and "away on until" in rep["report"] and "by route" in rep["report"] and not any(rep["sideways"]) and rep["off"] == [False, [False, False]])
        rep["js_errors"] = errors
        print(json.dumps(rep))
        return ok and not errors
    finally:
        os.killpg(srv.pid, signal.SIGKILL)
        srv.wait()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the screenshots in this folder")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="away_smoke_"))
    try:
        with sync_playwright() as p:
            br = p.chromium.launch()
            ok = run(br, a, tmp)
            br.close()
        return 0 if ok else 1
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
