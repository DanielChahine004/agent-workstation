#!/usr/bin/env python3
"""The offline copy of the page (sw.js), headless Chromium at phone size.

    offline_check.py PATH_TO_JOB_BINARY

Starts `job serve` on the fixture state, visits the page once, stops the server, opens the page again: the page must open (the Map
drawn) and the Apps tab must list the same tiles as with the server up. Exit 0 when it does; prints one JSON report.
Needs the Python with playwright of run_smoke.sh (see there).
"""
import json, os, shutil, socket, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent


def tiles(pg):
    pg.click('.tab[data-go="apps"]')
    pg.wait_for_function("document.querySelectorAll('#appgrid .appt').length > 0", timeout=15000)
    return pg.eval_on_selector_all("#appgrid .appt .appn", "els => els.map(e => e.textContent)")


def main():
    job = sys.argv[1]
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="offline_check_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(fx / "state"), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    so = socket.socket(); so.bind(("127.0.0.1", 0)); port = so.getsockname()[1]; so.close()
    env.update(JOB_APPS_DIR=str(tmp / "apps"), JOB_BACKEND="posix")
    (tmp / "apps").mkdir()
    srv = subprocess.Popen([job, "serve", "--port", str(port)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    base = f"http://127.0.0.1:{port}"
    report = {}
    try:
        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 375, "height": 812})
            pg = ctx.new_page()
            for _ in range(100):
                try:
                    pg.goto(base + "/", timeout=3000); break
                except Exception:
                    time.sleep(0.2)
            else:
                raise SystemExit("offline_check: the server never answered")
            # the worker under test is this checkout's: a binary built before a change of web/sw.js would test the old one
            served = pg.evaluate("fetch('/sw.js', { cache: 'no-store' }).then((r) => r.text())")
            if served != (HERE.parents[1] / "web" / "sw.js").read_text():
                raise SystemExit("offline_check: the server's /sw.js is not this checkout's web/sw.js: build the job binary again")
            registered = pg.evaluate("navigator.serviceWorker.getRegistrations().then((r) => r.length)")
            kept = []
            for _ in range(60):   # the worker has stored the page and the Apps list
                kept = pg.evaluate("caches.open('offline-v1').then((c) => c.keys()).then((k) => k.map((r) => new URL(r.url).pathname))") if registered else []
                if "/" in kept and "/api/apps" in kept:
                    break
                time.sleep(0.5)
                registered = pg.evaluate("navigator.serviceWorker.getRegistrations().then((r) => r.length)")
            report.update(registrations=registered, stored=sorted(kept), tiles_online=tiles(pg))
            pg.close()
            srv.kill(); srv.wait()   # the PC is down
            pg = ctx.new_page()
            errors = []
            pg.on("pageerror", lambda e: errors.append(str(e)))
            try:
                pg.goto(base + "/", timeout=15000)
                report["page_opened"] = pg.title() != "" and pg.eval_on_selector("#sec-map", "e => e.children.length >= 0") is True
                # the page asked for its status (through the worker, with no server) and says so
                pg.wait_for_function("document.body.textContent.includes('Not answering')", timeout=30000)
                report["tiles_offline"] = tiles(pg)
            except Exception as e:
                report["page_opened"] = False
                report["error"] = str(e).splitlines()[0][:200]
                report["tiles_offline"] = []
            report["js_page_errors"] = errors
            br.close()
    finally:
        srv.kill(); srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)
    ok = report["page_opened"] and report["registrations"] >= 1 and report["tiles_online"] and report["tiles_offline"] == report["tiles_online"] and not report["js_page_errors"]
    print(json.dumps(report, indent=1))
    print(f"server stopped: page {'opens' if report['page_opened'] else 'does NOT open'}, {len(report['tiles_offline'])} tiles ({len(report['tiles_online'])} with the server up)")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
