#!/usr/bin/env python3
"""A poll that fails once, at 390 px: no error line and nothing moves; three failures in a row show it; an answer takes it away.
The voice requests, the sessions ready to start, the desk commands and the status poll, each replayed on its own route.

    pollerr_smoke.py --job JOB [--page FILE]

--page serves FILE as the page in place of the one built into JOB (to run the check on another version of web/index.html).
"""
import argparse, os, shutil, subprocess, sys, tempfile, time
from pathlib import Path

# (name, route, the element that holds the error line, a part of its words)
POLLS = [
    ("voice requests", "**/api/voice-acts", "vacts", "Voice requests could not be read"),
    ("sessions ready", "**/api/session-go", "sg-list", "The session list could not be read"),
    ("desk commands", "**/api/commands", "cc-list", "The desk commands could not be read"),
    ("status", "**/api/status*", "notice", "service is not answering"),
]
# from now on: was the line ever there, and every height the element had
WATCH = """([id, words]) => { const el = document.getElementById(id); window.__seen = false; window.__heights = new Set();
  const look = () => { if (el.textContent.includes(words)) window.__seen = true; window.__heights.add(el.getBoundingClientRect().height); };
  if (window.__obs) window.__obs.disconnect(); window.__obs = new MutationObserver(look);
  window.__obs.observe(el, { childList: true, subtree: true, attributes: true, characterData: true }); look(); }"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--page")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    t = Path(tempfile.mkdtemp(prefix="pollerr_smoke_"))
    bad, errors = [], []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    for d in ("state", "home", "code"):
        (t / d).mkdir()
    (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
    env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(t / "backups"))
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
        assert not base.endswith(":8765")
        with sync_playwright() as p:
            br = p.chromium.launch()
            for name, pattern, box, words in POLLS:
                ctx = br.new_context(viewport={"width": 390, "height": 844}, service_workers="block")
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                if a.page:
                    html = Path(a.page).read_text()
                    pg.route(base + "/", lambda route: route.fulfill(status=200, content_type="text/html; charset=utf-8", body=html))
                left, asked = [0], []   # how many of the next requests fail; one entry a request

                def replay(route):
                    fail = left[0] > 0
                    left[0] -= fail
                    asked.append(fail)
                    if fail:
                        route.fulfill(status=502, body="bad gateway")
                    else:
                        route.continue_(headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})

                pg.route(pattern, replay)
                pg.goto(base + "/#map", wait_until="load")

                def until(cond, seconds=60):
                    end = time.time() + seconds
                    while not cond() and time.time() < end:
                        pg.wait_for_timeout(100)
                    return cond()

                assert until(lambda: len(asked) >= 2), f"{name}: the page does not poll"
                pg.wait_for_timeout(1500)
                pg.evaluate(WATCH, [box, words])
                left[0] = 1
                n = len(asked)
                assert until(lambda: any(asked[n:]) and not asked[-1]), f"{name}: no poll after the failed one"
                pg.wait_for_timeout(800)
                seen, heights = pg.evaluate("[window.__seen, [...window.__heights]]")
                want(not seen and len(heights) == 1, f"{name}: one failed poll shows no line and moves nothing: seen {seen}, heights {heights}")
                left[0] = 10**6
                n = len(asked)
                shown = until(lambda: pg.evaluate("window.__seen"), 90)
                failures = sum(asked[n:])
                want(shown and failures >= 3, f"{name}: the line shows after three failures in a row: shown {shown} after {failures}")
                left[0] = 0
                gone = until(lambda: words not in pg.evaluate(f"document.getElementById('{box}').textContent"), 90)
                want(gone, f"{name}: an answer takes the line away")
                ctx.close()
            br.close()
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(t, ignore_errors=True)
    want(not errors, f"no JavaScript error: {errors}")
    print("pollerr_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
