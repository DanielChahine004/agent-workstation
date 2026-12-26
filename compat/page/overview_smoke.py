#!/usr/bin/env python3
"""Page smoke of a project's overview page (plan/overview.html) at 390 px: the "Overview" button under "Decision tree" on the opened
project section (and beside it on the project page), the page opened full-screen in a sandboxed frame where its script does not run
and nothing is loaded from the web, kept across the poll redraw, Back returning; a project without the file has no button.

    overview_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]

Made-up test data only; starts `job serve --port 0` (never port 8765). Runs under a Python with playwright (see run_smoke.sh).
"""
import argparse, json, os, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HITS = []


class Web(BaseHTTPRequestHandler):   # "the web": whatever asks it is a leak
    def do_GET(self):
        HITS.append(self.path)
        self.send_response(404)
        self.end_headers()

    def log_message(self, *a):
        pass


CHART = ("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='320' height='120'%3E%3Crect width='320' height='120' fill='%23eef'/%3E"
         "%3Cpolyline points='10,20 80,58 150,52 220,88 310,100' fill='none' stroke='%23246' stroke-width='4'/%3E%3C/svg%3E")


def overview(web):
    return f"""<!doctype html><meta charset="utf-8"><meta http-equiv="refresh" content="1;url={web}/refresh">
<link rel="stylesheet" href="{web}/sheet.css"><title>Widget overview</title>
<style>body{{font:16px/1.45 system-ui,sans-serif;margin:16px;color:#1b2430;background:#fff}}img{{max-width:100%;height:auto}}
h1{{font-size:1.3rem;margin:0 0 8px}}summary{{font-weight:600;padding:8px 0}}.bg{{background:url({web}/bg.png);height:4px}}</style>
<h1>Widget model: where it stands</h1><p>Made-up test data. The error falls with more samples; the edge case is still open.</p>
<img id="chart" alt="made-up error chart" src="{CHART}"><p>Error against sample count (made-up numbers).</p>
<details id="fold"><summary>What was tried</summary><p>A smarter fit: no gain. Three-point calibration: works.</p></details>
<details><summary>What is next</summary><p>Run the made-up sealed test.</p></details>
<div class="bg"></div><img alt="" src="{web}/pixel.png" width="1" height="1">
<script>document.body.setAttribute("data-ran", "1");</script>
"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save overview_entry_390.png and overview_open_390.png here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    webd = ThreadingHTTPServer(("127.0.0.1", 0), Web)
    threading.Thread(target=webd.serve_forever, daemon=True).start()
    web = f"http://127.0.0.1:{webd.server_address[1]}"
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        tree = json.dumps({"id": "r", "parent": None, "state": "kept", "short": "Can samples predict error?", "title": "Samples to error", "result": "error table"}) + "\n"
        for name in ("alpha", "beta", "gamma"):
            (t / "code" / name / "plan").mkdir(parents=True)
            (t / "code" / name / "correspondence.md").write_text(f"# {name.title()} project\n\n## Widget session\nNow: checking the made-up widget against its reference.\n")
            if name != "gamma":
                (t / "code" / name / "plan/tree.jsonl").write_text(tree)
        (t / "code/gamma/plan/page.json").write_text("{}\n")
        (t / "code/alpha/plan/overview.html").write_text(overview(web))
        stamp = time.mktime((2026, 12, 26, 14, 5, 0, 0, 0, -1))
        (t / "code/gamma/plan/overview.html").write_text(overview(web))
        for name in ("alpha", "gamma"):
            os.utime(t / "code" / name / "plan/overview.html", (stamp, stamp))
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOBRS_TEST_UNITS="1")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            errors = []
            with sync_playwright() as p:
                br = p.chromium.launch()
                ctx = br.new_context(viewport={"width": 390, "height": 844}, has_touch=True, color_scheme="dark")
                # control: opened as an ordinary page, this same text does run its script and ask the web, so the checks below can fail
                c = ctx.new_page()
                c.set_content(overview(web).replace('http-equiv="refresh"', 'name="off"'))
                c.wait_for_timeout(1000)
                want(c.get_attribute("body", "data-ran") == "1" and {"/pixel.png", "/sheet.css", "/bg.png"} <= set(HITS), f"control: unsandboxed, the script runs and the web is asked ({sorted(HITS)})")
                c.close()
                HITS.clear()

                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))

                def section(name):
                    card = f'article[data-doc="{name}"]'
                    pg.wait_for_selector(f"{card} .plhead", timeout=15000)
                    if pg.get_attribute(f"{card} .plhead", "aria-expanded") != "true":
                        pg.click(f"{card} .plhead")
                    pg.wait_for_selector(f"{card} .pptr:not([hidden])", timeout=15000)
                    return card

                pg.goto(base + "/#activity", wait_until="load")
                beta = section("beta")
                pg.wait_for_timeout(1500)
                want(pg.locator(f"{beta} button:visible", has_text="Overview").count() == 0, "a project without the file shows no Overview button")
                pg.click(f"{beta} .plhead")
                alpha = section("alpha")
                btn = f"{alpha} button.ppov"
                pg.wait_for_selector(btn + ":not([hidden])", timeout=15000)
                tb, ob = pg.locator(f"{alpha} .pptr").bounding_box(), pg.locator(btn).bounding_box()
                want(ob["y"] >= tb["y"] + tb["height"] and ob["y"] - tb["y"] - tb["height"] < 16, "Overview sits directly under Decision tree")
                want(abs(ob["height"] - tb["height"]) < 0.5 and abs(ob["width"] - tb["width"]) < 0.5, f"same size as Decision tree ({ob['height']} / {tb['height']} px)")
                text = " ".join(pg.inner_text(btn).split())
                want(text.replace("›", "› ").split() == "Overview › updated 14:05, 26 Dec".split(), f"the button reads {text!r}")
                if a.shots:
                    pg.locator(f"{alpha}").evaluate("e => window.scrollTo(0, e.getBoundingClientRect().top + window.scrollY - 70)")
                    pg.wait_for_timeout(300)
                    pg.screenshot(path=str(Path(a.shots) / "overview_entry_390.png"))

                def opened(back_to):
                    pg.wait_for_selector("#filedlg[open] iframe", timeout=10000)
                    fr = pg.locator("#filedlg iframe")
                    want(fr.get_attribute("sandbox") == "", f"the frame's sandbox is empty (no allow-scripts, no allow-same-origin): {fr.get_attribute('sandbox')!r}")
                    inner = pg.frame_locator("#filedlg iframe")
                    inner.locator("#chart").wait_for(timeout=10000)
                    pg.evaluate("document.querySelector('#filedlg iframe').kept = 1")
                    pg.wait_for_timeout(4000)   # past a poll redraw, and past the page's own 1 s refresh
                    want(pg.evaluate("document.querySelector('#filedlg iframe')?.kept === 1 && document.getElementById('filedlg').open"), "the opened page is kept across the poll redraw")
                    want(inner.locator("body[data-ran]").count() == 0, "the page's script did not run")
                    want(inner.locator("#chart").evaluate("e => e.naturalWidth > 0"), "the data: picture is shown")
                    want(not HITS, f"nothing was asked of the web ({HITS})")
                    head = " ".join(pg.inner_text("#filedlg .fvhead").split())
                    want(head == "‹ Back Overview · updated 14:05, 26 Dec", f"the head reads {head!r}")
                    want(pg.locator("#fv-dl").is_hidden() and pg.locator("#fv-back").is_visible(), "Back is shown, no Download (a saved copy would run unsandboxed)")
                    bx = fr.bounding_box()
                    want(bx["x"] == 0 and bx["width"] == 390, f"the page fills the width ({bx['x']}, {bx['width']})")
                    w = inner.locator("html").evaluate("e => [e.scrollWidth, e.clientWidth]")
                    want(w[0] <= w[1], f"the page scrolls only up and down ({w})")
                    want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth"), "the dashboard does not scroll sideways")

                def back(what, check):
                    pg.click("#fv-back")
                    pg.wait_for_function("!document.getElementById('filedlg').open", timeout=5000)
                    want(pg.locator(check).is_visible(), f"Back returns to {what}")

                pg.click(btn)
                opened("card")
                if a.shots:
                    pg.frame_locator("#filedlg iframe").locator("#fold summary").click()
                    pg.wait_for_timeout(300)
                    pg.screenshot(path=str(Path(a.shots) / "overview_open_390.png"))
                back("the project section", btn)

                # the project page's quiet line has it too (gamma has a page file and no tree: a tree project's page button opens its map)
                pg.goto(base + "/#activity", wait_until="load")
                pg.wait_for_selector('article[data-doc="gamma"] .plhead', timeout=15000)
                pg.click('article[data-doc="gamma"] .plhead')
                pg.click('article[data-doc="gamma"] button.ppgo:not(.pptr):not(.ppov)', timeout=15000)
                pg.wait_for_selector('#pp-body .ppf[data-pp="ov"]', timeout=10000)
                want(pg.inner_text('#pp-body .ppf[data-pp="ov"]') == "Overview", "the project page has the entry")
                pg.click('#pp-body .ppf[data-pp="ov"]')
                opened("sheet")
                back("the project page", '#pp-body .ppf[data-pp="ov"]')

                # opened by its address, outside the frame, the headers still hold the script and the web back
                d = ctx.new_page()
                d.goto(base + "/api/plan-doc/alpha/overview", wait_until="load")
                d.wait_for_timeout(2000)
                want(d.url.endswith("/api/plan-doc/alpha/overview") and d.get_attribute("body", "data-ran") is None and not HITS, f"opened by its address: no script, no refresh, no web ({HITS})")
                d.close()

                # the file removed: the button goes with the next status
                (t / "code/alpha/plan/overview.html").unlink()
                pg.goto(base + "/#activity", wait_until="load")
                alpha = section("alpha")
                pg.wait_for_selector(f"{alpha} button.ppov", state="hidden", timeout=15000)
                want(pg.locator(f"{alpha} button:visible", has_text="Overview").count() == 0, "without the file there is no button")
                br.close()
            want(not errors, f"no JavaScript error ({errors})")
        finally:
            srv.terminate()
            srv.wait(10)
            webd.shutdown()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
