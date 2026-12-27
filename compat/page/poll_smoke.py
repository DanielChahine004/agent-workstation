#!/usr/bin/env python3
"""The status poll on a phone, at 390 px: an answer of 304 (nothing new) redraws nothing, so the scroll, the open sheet and typed
text stay, while the age mark keeps counting from the data's own time; a poll that hangs is the only one until it ends.

    poll_smoke.py --job JOB [--page FILE]

--page serves FILE as the page in place of the one built into JOB (to run the check on another version of web/index.html).
"""
import argparse, os, shutil, subprocess, sys, tempfile
from pathlib import Path

# counts the page's redraws (each one dispatches `status`) from before its own script runs
COUNT = "window.__draws = 0; window.addEventListener('status', () => { window.__draws++; });"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--page")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    t = Path(tempfile.mkdtemp(prefix="poll_smoke_"))
    bad, errors = [], []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    (t / "state").mkdir()
    (t / "home").mkdir()
    (t / "code").mkdir()
    (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
    env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(t / "backups"))
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
        assert not base.endswith(":8765")
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 600}, service_workers="block").new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            if a.page:
                html = Path(a.page).read_text()
                pg.route(base + "/", lambda route: route.fulfill(status=200, content_type="text/html; charset=utf-8", body=html))
            mode, seen, held = ["pass"], [], []

            def status(route):
                seen.append(route.request.headers.get("if-none-match"))
                if mode[0] == "unchanged" and seen[-1]:
                    route.fulfill(status=304, headers={"ETag": seen[-1]})
                elif mode[0] == "hang":
                    held.append(route)   # never answered until released below
                else:
                    route.continue_()

            pg.route("**/api/status*", status)
            pg.add_init_script(COUNT)
            pg.goto(base + "/#map", wait_until="load")
            pg.wait_for_function("window.__draws > 1", timeout=60000)
            pg.evaluate("document.querySelector('section[data-sh], .pgauge[data-sh]').click()")
            pg.wait_for_selector("#sh.on", state="attached", timeout=30000)
            pg.wait_for_timeout(1000)
            # a box with typed text and room to scroll, put into the open sheet: a redraw of the sheet or page would drop them
            pg.evaluate("""() => { const b = document.getElementById('sh-body'); const i = document.createElement('input'); i.id = 'poll-typed';
              b.append(i); const d = document.createElement('div'); d.style.height = '2000px'; b.append(d); }""")
            pg.fill("#poll-typed", "half a sentence")
            mode[0] = "unchanged"
            pg.wait_for_timeout(2500)   # the poll in flight when the mode changed ends
            pg.evaluate("document.getElementById('sh-body').scrollTop = 40")
            draws, n = pg.evaluate("window.__draws"), len(seen)
            pg.wait_for_timeout(10000)
            want(len(seen) - n >= 3 and all(seen[n:]), f"polls name the answer they hold: {len(seen) - n} polls, {sum(1 for x in seen[n:] if x)} with If-None-Match")
            want(pg.evaluate("window.__draws") == draws, f"a 304 redraws nothing: {draws} draws before, {pg.evaluate('window.__draws')} after")
            kept = pg.evaluate("[document.querySelector('#poll-typed')?.value, document.getElementById('sh-body').scrollTop, document.getElementById('sh').classList.contains('on')]")
            want(kept == ["half a sentence", 40, True], f"typed text, scroll and open sheet kept: {kept}")
            words = pg.evaluate("document.getElementById('livetext').textContent")
            want(words.endswith(" old"), f"after 10 s of nothing new the age mark says how old the data is: {words!r}")
            mode[0] = "hang"
            pg.wait_for_timeout(2500)
            n = len(seen)
            pg.wait_for_timeout(6000)
            want(len(held) == 1 and len(seen) == n, f"one poll in flight while it hangs: {len(held)} hanging, {len(seen) - n} started behind it")
            mode[0] = "pass"
            draws = pg.evaluate("window.__draws")
            held[0].abort("failed")
            pg.wait_for_function(f"window.__draws > {draws}", timeout=30000)
            want(seen[n] is None, f"after the failed poll the next one asks for the whole answer: {seen[n:][:3]}")
            br.close()
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(t, ignore_errors=True)
    want(not errors, f"no JavaScript error: {errors}")
    print("poll_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
