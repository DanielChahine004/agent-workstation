#!/usr/bin/env python3
"""A repeat visit's first status request travels while the page is being read: the offline copy (web/sw.js) asks for it when the
navigation starts and hands that answer to the page's first request. Orders and counts, no times:

- repeat: with the page's main thread held for 2 s before its first script, the server has the request before the hold ends, the
  page asks the server nothing more for it, and the Map is drawn.
- again: the next visit gets a request of its own, never an earlier visit's answer.
- lost: when that request fails, the page asks itself and draws the Map.
- first visit (no worker yet): one request, the page's own.
- viewer: the worker's request says X-Not-A-Viewer (the page may never ask); a shown page's next poll counts it.
- mark: the worker's requests also say X-Early-Status (the server then reads and builds once more); none of the page's does.
- hidden: a page opened hidden takes no answer, the worker drops it, and shown later it asks then.
- bad: a 500 or a cut body is not handed over; like a dropped connection it makes the page ask at once, with no failed poll.
- late and hung answers, two tabs, reload, back, a redirect, no stored copy: one request a page load, the Map drawn.
- killed: the worker stopped before the page asks, or while it waits: the page draws the Map, no error.
- drift: a worker asking another address than the page: the page asks itself, the worker drops its answer after 15 s.
- never in Cache Storage.

    early_status_smoke.py [--web DIR]

The server is this script over stub_server.py's handler, so it needs no `job` binary.
"""
import argparse
import http.server
import shutil
import sys
import tempfile
import threading
import time
from pathlib import Path

from playwright.sync_api import sync_playwright

import stub_server

HOLD_MS = 2000
FIRST = "/api/status?slim=1"
# Before the page's scripts, when this visit is marked: hold the main thread, and say when the hold ended.
HOLD = """if (location.search !== "?go") {} else { const until = Date.now() + %d; while (Date.now() < until) {} window.__held = Date.now(); }""" % HOLD_MS

# A page opened with ?hidden reads as hidden until the script says otherwise.
HIDDEN = """if (location.search === "?hidden") { window.__hidden = true;
Object.defineProperty(document, "hidden", { get: () => window.__hidden });
Object.defineProperty(document, "visibilityState", { get: () => (window.__hidden ? "hidden" : "visible") }); }"""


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
    viewer: list[bool] = []   # of each first status request: does the server count its sender as someone looking
    polls: list[bool] = []    # the same of every other status request
    marks: list[tuple[bool, str | None]] = []   # of every status request: (counted as a viewer, its X-Early-Status)
    fault = [""]              # what happens to the next first status request
    gold = stub_server.goldens()

    def serve(web: Path) -> http.server.ThreadingHTTPServer:
        """A stand-in server over `web`, on a free port, that notes and spoils status requests."""
        base_h = stub_server.handler(web, gold)

        class H(base_h):
            def handle(self) -> None:
                """A page that leaves mid-answer (closed tab, stopped worker, abort) is part of these cases, not an error."""
                try:
                    super().handle()
                except (BrokenPipeError, ConnectionResetError):
                    print("note a client left before its answer was written", flush=True)

            def do_GET(self) -> None:
                """Notes each status request; spoils a first one when told to; /go redirects to the page."""
                if self.path == "/go":
                    self.send_response(302)
                    self.send_header("Location", "/")
                    self.end_headers()
                    return None
                counted = self.headers.get("X-Not-A-Viewer") is None
                if self.path.startswith("/api/status"):
                    marks.append((counted, self.headers.get("X-Early-Status")))
                if self.path != FIRST:
                    if self.path.startswith("/api/status"):
                        polls.append(counted)
                    return super().do_GET()
                asked.append(time.time())
                viewer.append(counted)
                what, fault[0] = fault[0], ""
                if what == "drop":
                    self.close_connection = True
                    return None
                if what == "500":
                    return self.send(500, b"made-up failure", "text/plain")
                if what == "cut":
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "100000")
                    self.end_headers()
                    self.wfile.write(b'{"t": 1')
                    self.close_connection = True
                    return None
                if what in ("late", "hang"):
                    time.sleep(3 if what == "late" else 25)
                return super().do_GET()

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        return srv

    srv = serve(a.web)
    base = f"http://127.0.0.1:{srv.server_address[1]}"
    errors: list[str] = []
    failed_polls: list[str] = []

    def clear() -> None:
        """Forgets the requests and failures noted so far."""
        for seen in (asked, viewer, polls, failed_polls):
            seen.clear()

    def tab(ctx):
        """A new page whose errors and failed status polls are noted."""
        p = ctx.new_page()
        p.on("pageerror", lambda e: errors.append(str(e)))
        p.on("console", lambda m: failed_polls.append(m.text) if m.text.startswith("status pull failed") else None)
        return p

    def install(pg, url: str) -> None:
        """A first visit, up to the worker controlling the page with the page stored."""
        pg.goto(url + "/")
        pg.wait_for_selector("g.mn", timeout=60000)
        pg.evaluate("navigator.serviceWorker.ready.then(() => 1)")
        pg.wait_for_function("navigator.serviceWorker.controller && true", timeout=30000)
        pg.wait_for_function("caches.open('offline-v1').then((c) => c.match('/')).then((r) => !!r)", timeout=30000)

    def drawn(pg) -> None:
        """Waits for the Map."""
        pg.wait_for_selector("g.mn", timeout=60000)

    with sync_playwright() as pw:
        br = pw.chromium.launch()
        ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=3, has_touch=True, is_mobile=True)
        ctx.add_init_script(HOLD)
        ctx.add_init_script(HIDDEN)
        pg = tab(ctx)
        install(pg, base)
        want(len(asked) == 1, f"first visit: the server was asked for the first status {len(asked)} times (exactly 1)")

        def held_data() -> int:
            """How many first answers the running worker holds."""
            return ctx.service_workers[-1].evaluate("early.size")

        for name in ("repeat", "again"):
            pg.goto("about:blank")
            clear()
            pg.goto(base + "/?go")
            drawn(pg)
            held = pg.evaluate("window.__held") / 1000
            want(pg.evaluate("performance.getEntriesByType('navigation')[0].workerStart") > 0, f"{name}: the page came through the worker")
            want(bool(asked) and asked[0] < held - HOLD_MS / 2000,
                 f"{name}: the first status request reached the server while the page's first script had not run "
                 f"({'never' if not asked else f'{(held - asked[0]) * 1000:.0f} ms before the hold ended'}, at least {HOLD_MS // 2})")
            want(len(asked) == 1, f"{name}: the server was asked for the first status {len(asked)} times (exactly 1)")
        pg.wait_for_timeout(1500)
        want(viewer == [False] and bool(polls) and all(polls), f"viewer: the worker's request does not count as a viewer ({viewer}), the shown page's polls do ({polls[:3]})")

        pg.goto("about:blank")
        clear()
        pg.goto(base + "/?hidden")
        pg.wait_for_timeout(2000)
        want(viewer == [False] and not polls, f"hidden: no request counts as a viewer (first: {viewer}, others: {polls})")
        want(held_data() == 0, f"hidden: the worker dropped the answer ({held_data()} held)")
        clear()
        pg.evaluate("window.__hidden = false; document.dispatchEvent(new Event('visibilitychange'))")
        drawn(pg)
        want(viewer[:1] == [True], f"hidden: shown 2 s later the page asked the server itself ({len(asked)} requests)")

        for what in ("drop", "500", "cut", "late", "hang"):
            pg.goto("about:blank")
            clear()
            fault[0] = what
            pg.goto(base + "/")
            drawn(pg)
            n = 1 if what == "late" else 2
            want(len(asked) == n, f"{what}: {len(asked)} first status requests (exactly {n}), the Map is drawn")
            if what != "hang":
                want(not failed_polls, f"{what}: no failed poll {failed_polls[:1]}")
            else:
                want(len(asked) == 2 and 13 < asked[1] - asked[0] < 20, f"hang: the page asked again after {asked[-1] - asked[0]:.1f} s (13 to 20)")

        pg.goto("about:blank")
        clear()
        other = tab(ctx)
        pg.goto(base + "/", wait_until="commit")
        other.goto(base + "/", wait_until="commit")
        drawn(pg)
        drawn(other)
        want(len(asked) == 2, f"two tabs: {len(asked)} first status requests (exactly 2)")
        other.close()
        clear()
        pg.reload()
        drawn(pg)
        want(len(asked) == 1, f"reload: {len(asked)} first status requests (exactly 1)")
        pg.goto(base + "/manifest.webmanifest")
        clear()
        pg.go_back()
        drawn(pg)
        want(len(asked) <= 1, f"back: {len(asked)} first status requests (at most 1), the Map is drawn")
        pg.goto("about:blank")
        clear()
        pg.goto(base + "/go")
        drawn(pg)
        want(len(asked) == 1 and held_data() == 0, f"redirect: {len(asked)} first status requests (exactly 1), {held_data()} held")
        pg.goto("about:blank")
        pg.goto(base + "/manifest.webmanifest")
        pg.evaluate("caches.open('offline-v1').then((c) => c.delete('/'))")
        clear()
        pg.goto(base + "/")
        drawn(pg)
        want(len(asked) == 1, f"no stored page: {len(asked)} first status requests (exactly 1)")
        stored = pg.evaluate("caches.keys().then((ns) => Promise.all(ns.map((n) => caches.open(n).then((c) => c.keys())))).then((k) => k.flat().map((r) => r.url))")
        want(bool(stored) and not [u for u in stored if "/api/status" in u], f"never stored: {len(stored)} stored entries, none a status")

        killer = ctx.new_page()
        killer.goto(base + "/manifest.webmanifest")
        cdp = ctx.new_cdp_session(killer)
        cdp.send("ServiceWorker.enable")
        for name, url, spoil in (("killed before the page asks", "/?go", ""), ("killed while the page waits", "/", "late")):
            pg.goto("about:blank")
            clear()
            fault[0] = spoil
            pg.goto(base + url, wait_until="commit")
            killer.wait_for_timeout(800)
            cdp.send("ServiceWorker.stopAllWorkers")
            drawn(pg)
            want(len(asked) == 2, f"{name}: {len(asked)} first status requests (exactly 2: the answer was lost and the page asked), the Map is drawn")
        want(not errors, f"no JavaScript error: {errors}")
        ctx.close()

        with tempfile.TemporaryDirectory() as tmp:
            web = Path(tmp) / "web"
            shutil.copytree(a.web, web)
            text = (web / "sw.js").read_text()
            if f'const FIRST_STATUS = "{FIRST}";' not in text:
                raise SystemExit("early_status_smoke: sw.js has no FIRST_STATUS line to drift")
            (web / "sw.js").write_text(text.replace(f'const FIRST_STATUS = "{FIRST}";', f'const FIRST_STATUS = "{FIRST}&drift=1";'))
            other_srv = serve(web)
            url = f"http://127.0.0.1:{other_srv.server_address[1]}"
            ctx = br.new_context()
            pg = tab(ctx)
            install(pg, url)
            pg.goto("about:blank")
            clear()
            pg.goto(url + "/")
            drawn(pg)
            want(len(asked) == 1 and viewer == [True], f"drift: the page asked itself ({len(asked)} requests) and draws the Map")
            want(ctx.service_workers[-1].evaluate("early.size") == 1, "drift: the worker holds its unasked answer")
            pg.wait_for_timeout(16000)
            left = ctx.service_workers[-1].evaluate("early.size")
            want(left == 0, f"drift: dropped after 15 s ({left} held)")
            want(not errors, f"drift: no JavaScript error: {errors}")
            ctx.close()
            other_srv.shutdown()
        br.close()
    srv.shutdown()
    # only the worker asks as no viewer here, so the mark goes exactly with that
    worker = [m for counted, m in marks if not counted]
    page = [m for counted, m in marks if counted]
    want(bool(worker) and set(worker) == {"1"}, f"mark: each of the worker's {len(worker)} requests says X-Early-Status: 1 (seen {set(worker)})")
    want(bool(page) and set(page) == {None}, f"mark: none of the page's {len(page)} requests says X-Early-Status (seen {set(page)})")
    print("early_status_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
