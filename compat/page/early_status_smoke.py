#!/usr/bin/env python3
"""A repeat visit's first status request travels while the page is being read: the offline copy (web/sw.js) asks for it when the
navigation starts and hands that answer to the page's first request. Orders and counts, no times:

- repeat: with the page's main thread held for 2 s before its first script, the server has the request before the hold ends, the
  page asks the server nothing more for it, and the Map is drawn.
- again: the next visit gets a request of its own, never an earlier visit's answer.
- lost: when that request fails, the page asks itself and draws the Map.
- first visit (no worker yet): one request, the page's own.

    early_status_smoke.py [--web DIR]

The server is this script over stub_server.py's handler, so it needs no `job` binary.
"""
import argparse
import http.server
import sys
import threading
import time
from pathlib import Path

from playwright.sync_api import sync_playwright

import stub_server

HOLD_MS = 2000
FIRST = "/api/status?slim=1"
# Before the page's scripts, when this visit is marked: hold the main thread, and say when the hold ended.
HOLD = """if (location.search !== "?go") {} else { const until = Date.now() + %d; while (Date.now() < until) {} window.__held = Date.now(); }""" % HOLD_MS


def main() -> None:
    """Runs the checks."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--web", type=Path, default=Path(__file__).resolve().parents[2] / "web")
    a = ap.parse_args()
    bad: list[str] = []

    def want(ok: bool, what: str) -> None:
        """Prints one check's outcome and keeps the failures."""
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    asked: list[float] = []
    lose = [0]
    base_h = stub_server.handler(a.web, stub_server.goldens())

    class H(base_h):
        def do_GET(self) -> None:
            """Notes each first status request; drops it when told to."""
            if self.path == FIRST:
                asked.append(time.time())
                if lose[0]:
                    lose[0] -= 1
                    self.close_connection = True
                    return None
            return super().do_GET()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    errors: list[str] = []
    with sync_playwright() as pw:
        br = pw.chromium.launch()
        ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=3, has_touch=True, is_mobile=True)
        ctx.add_init_script(HOLD)
        pg = ctx.new_page()
        pg.on("pageerror", lambda e: errors.append(str(e)))
        pg.goto(base + "/")
        pg.wait_for_selector("g.mn", timeout=60000)
        want(len(asked) == 1, f"first visit: the server was asked for the first status {len(asked)} times (exactly 1)")
        pg.evaluate("navigator.serviceWorker.ready.then(() => 1)")
        pg.wait_for_function("navigator.serviceWorker.controller && true", timeout=30000)
        pg.wait_for_function("caches.open('offline-v1').then((c) => c.match('/')).then((r) => !!r)", timeout=30000)
        for name in ("repeat", "again"):
            pg.goto("about:blank")
            asked.clear()
            pg.goto(base + "/?go")
            pg.wait_for_selector("g.mn", timeout=60000)
            held = pg.evaluate("window.__held") / 1000
            want(pg.evaluate("performance.getEntriesByType('navigation')[0].workerStart") > 0, f"{name}: the page came through the worker")
            want(bool(asked) and asked[0] < held - HOLD_MS / 2000,
                 f"{name}: the first status request reached the server while the page's first script had not run "
                 f"({'never' if not asked else f'{(held - asked[0]) * 1000:.0f} ms before the hold ended'}, at least {HOLD_MS // 2})")
            want(len(asked) == 1, f"{name}: the server was asked for the first status {len(asked)} times (exactly 1)")
        pg.goto("about:blank")
        asked.clear()
        lose[0] = 1
        pg.goto(base + "/?go")
        pg.wait_for_selector("g.mn", timeout=60000)
        want(len(asked) == 2, f"lost: the request failed once and the page asked again ({len(asked)} requests, exactly 2); the Map is drawn")
        want(not errors, f"no JavaScript error: {errors}")
        br.close()
    srv.shutdown()
    print("early_status_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
