#!/usr/bin/env python3
"""The side routes (Go card, desk commands, voice acts, cluster machines) are fetched when the status names a new version of
their answer, not at every tick.

    side_smoke.py [--web DIR]

The server is stub_server.py in this process, so it needs no `job` binary. Checked at 390 px:
- the load fetches each route once, and with a status that is slow or fails, asks each within a second;
- a version that changes, or changes and comes back, while a fetch of its route travels is fetched again;
- a failed fetch is retried at the next tick, not after the fallback period;
- a redraw after a fetch keeps what the user opened;
- with the status polled 5 s apart (round trips over 300 ms) the routes are polled every 2 s as before;
- at rest for 30 s each route is fetched at most as often as its fallback period says (30 s: twice; the machines, 10 s: four times);
- a new version of one route fetches that route within a status poll, and draws the new answer;
- the page shown again fetches them;
- a status that stops answering, and a server that names no version, leave the page polling every 2 s as before.
"""
import argparse, sys, threading, time
from collections import Counter
from http.server import ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import stub_server

REST_S = 30
# the fallback periods of web/index.html and web/map.js give these many fetches at most in REST_S
AT_REST = {"/api/session-go": 2, "/api/commands": 2, "/api/voice-acts": 2, "/api/cluster/nodes": 4}
NOW = time.time()
# a cluster of one made-up machine: with none the Map stops asking
NODES = {"t": NOW, "cluster_nodes": ["quietnode"], "cluster_label": "CLUSTER", "nodes": {"quietnode": {"ok": False, "err": "timed out"}}}
# per route: its version field, a new answer, where the page draws it, and a text of that answer
CHANGES = {
    "/api/session-go": ("session_go_ver", {"records": [{"id": "g1", "status": "ready", "title": "Made-up proposal", "prompt": "do it", "place": "wsl", "dir": "/made/up",
                        "model": "claude-opus-5-5", "mode": "auto", "why": "a test", "by": "a test", "created": NOW}], "wsl_cli": {"version": "2.1.345"}, "new_dir": "/made/up/folder"},
                        "#sg-list", "Made-up proposal"),
    "/api/commands": ("commands_ver", {"cards": [{"id": "c1", "status": "done", "title": "Made-up card", "by": "a test", "done_t": NOW, "created": NOW, "result": "done"}], "jobs": []},
                      "#cc-list", "Made-up card"),
    "/api/voice-acts": ("voice_acts_ver", {"acts": [], "recent": [{"title": "made-up voice act", "t": NOW, "by": "voice"}], "now": NOW}, "#vruns", "made-up voice act"),
    # a machine that does not answer is one line, which says when it was last seen
    "/api/cluster/nodes": ("nodes_ver", {**NODES, "nodes": {"quietnode": {"ok": False, "err": "timed out", "last_seen": NOW}}}, "#cl-map", "last seen"),
}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--web", default=str(HERE.parents[1] / "web"))
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    base_handler = stub_server.handler(Path(a.web), stub_server.goldens())
    down = threading.Event()
    lag: dict[str, float] = {}   # path: seconds its answer is held back
    failing: Counter = Counter()   # path: how many of its next answers fail

    class H(base_handler):
        def do_GET(self):
            path = urlsplit(self.path).path
            if down.is_set() and path == "/api/status":
                return self.send(500, b"made-up failure", "text/plain")
            if failing[path] > 0:
                failing[path] -= 1
                return self.send(500, b"made-up failure", "text/plain")
            if path in lag:
                time.sleep(lag[path])
            return super().do_GET()

    stub_server.SIDE["/api/cluster/nodes"] = NODES
    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{srv.server_address[1]}/"
    fails: list[str] = []

    def want(ok: bool, what: str) -> None:
        print(("ok    " if ok else "FAIL  ") + what, flush=True)
        if not ok:
            fails.append(what)

    with sync_playwright() as p:
        br = p.chromium.launch()

        load: Counter = Counter()   # the requests of the last page's first 5 s

        def open_page():
            pg = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block").new_page()
            seen: Counter = Counter()
            errors: list[str] = []
            pg.on("request", lambda r: seen.update([urlsplit(r.url).path]))
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(url)
            pg.wait_for_timeout(5000)
            load.clear()
            load.update(seen)
            return pg, seen, errors

        def over(pg, seen, ms) -> Counter:
            seen.clear()
            pg.wait_for_timeout(ms)
            return Counter(seen)

        pg, seen, errors = open_page()
        for route in AT_REST:
            want(load[route] == 1, f"the load fetches {route} once ({load[route]})")
        rest = over(pg, seen, REST_S * 1000)
        want(rest["/api/status"] >= REST_S // 2, f"the status is still polled: {rest['/api/status']} in {REST_S} s")
        for route, most in AT_REST.items():
            want(rest[route] <= most, f"at rest {route}: {rest[route]} fetches in {REST_S} s (at most {most})")
        for route, (field, answer, where, text) in CHANGES.items():
            stub_server.SIDE[route] = answer
            seen.clear()
            stub_server.SIDE_VERS[field] = "v2"
            try:
                # one status poll (1 s) and the fetch; textContent: the text counts also in a part that is scrolled away
                pg.wait_for_function("([w, t]) => (document.querySelector(w)?.textContent || '').includes(t)", arg=[where, text], timeout=2500)
                drawn = True
            except Exception:
                drawn = False
            want(drawn and seen[route] >= 1, f"a new {field}: {route} fetched ({seen[route]}) and drawn within 2.5 s")
        # what the user opened stays open over a redraw
        pg.click("#sg-list [data-sg-read]")
        stub_server.SIDE["/api/session-go"]["records"][0]["why"] = "a second reason"
        stub_server.SIDE_VERS["session_go_ver"] = "v3"
        pg.wait_for_function("() => document.querySelector('#sg-list').textContent.includes('a second reason')", timeout=3000)
        want(pg.evaluate("() => !!document.querySelector('#sg-list pre.sgp.open')"), "the prompt the user opened is still open after the redraw")
        # changes while a fetch travels: to a new version, and there and back
        for what, versions in (("changed", ["v4", "v5"]), ("changed and came back", ["v6", "v7", "v6"])):
            lag["/api/commands"] = 5
            seen.clear()
            stub_server.SIDE_VERS["commands_ver"] = versions[0]
            with pg.expect_request("**/api/commands"):
                pass
            for v in versions[1:]:
                pg.wait_for_timeout(1300)   # one status poll names it
                stub_server.SIDE_VERS["commands_ver"] = v
            pg.wait_for_timeout(1300)
            del lag["/api/commands"]
            pg.wait_for_timeout(4000)
            want(seen["/api/commands"] == 2, f"a version that {what} in flight: fetched again ({seen['/api/commands']} fetches, 2 expected)")
        # a failed fetch is retried
        failing["/api/voice-acts"] = 1
        seen.clear()
        stub_server.SIDE_VERS["voice_acts_ver"] = "v3"
        pg.wait_for_timeout(4000)
        want(seen["/api/voice-acts"] == 2, f"a failed fetch is retried within 4 s ({seen['/api/voice-acts']} fetches, 2 expected)")
        # hidden, then shown again: each route is fetched without waiting for its fallback
        hide = "(h) => { Object.defineProperty(document, 'hidden', { configurable: true, get: () => h }); document.dispatchEvent(new Event('visibilitychange')); }"
        pg.evaluate(hide, True)
        hidden = over(pg, seen, 4000)
        want(not any(hidden[r] for r in AT_REST), f"hidden: no side route is fetched ({dict(hidden)})")
        stub_server.SIDE_VERS["commands_ver"] = "v8"
        seen.clear()
        pg.evaluate(hide, False)
        pg.wait_for_timeout(900)
        want(seen["/api/commands"] >= 1, f"shown again after its version moved: fetched at once ({seen['/api/commands']} within 0.9 s)")
        pg.wait_for_timeout(1700)
        for route in AT_REST:
            want(seen[route] >= 1, f"shown again: {route} fetched within 2.6 s")
        down.set()
        pg.wait_for_timeout(2000)
        lost = over(pg, seen, 8000)
        down.clear()
        for route in AT_REST:
            want(lost[route] >= 3, f"status not answering: {route} polled, {lost[route]} in 8 s")
        want(not errors, f"no JavaScript error {errors}")
        pg.context.close()

        # a slow link: round trips over 300 ms space the status polls 5 s apart, and the side routes are polled every 2 s as before
        lag["/api/status"] = 0.4
        pg, seen, errors = open_page()
        pg.wait_for_timeout(5000)
        slow = over(pg, seen, 20000)
        want(slow["/api/status"] <= 5, f"the status is polled 5 s apart: {slow['/api/status']} in 20 s")
        for route in AT_REST:
            want(slow[route] >= 9, f"slow link: {route} polled every 2 s ({slow[route]} in 20 s)")
        print(f"slow link, side requests in 20 s: {sum(slow[r] for r in AT_REST)}")
        want(not errors, f"no JavaScript error {errors}")
        pg.context.close()
        del lag["/api/status"]

        # at load, a status that does not come in time, or fails: the routes are asked directly
        for what, held, fail in (("slow status", 10.0, 0), ("failing status", 0.0, 1000)):
            if held:
                lag["/api/status"] = held
            failing["/api/status"] = fail
            pg = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block").new_page()
            asked: dict[str, float] = {}
            pg.on("request", lambda r: asked.setdefault(urlsplit(r.url).path, time.monotonic()))
            pg.goto(url, wait_until="commit")
            pg.wait_for_timeout(4000)
            for route in AT_REST:
                after = asked.get(route, float("inf")) - asked["/"]
                # a second of waiting, and the page's own load
                want(after <= 1.6, f"{what} at load: {route} asked {after:.2f} s after the page (at most 1.6 s)")
            pg.context.close()
            lag.pop("/api/status", None)
            failing["/api/status"] = 0

        stub_server.SIDE_VERS = None   # an older server
        pg, seen, errors = open_page()
        old = over(pg, seen, 10000)
        for route in AT_REST:
            want(old[route] >= 4, f"a server with no versions: {route} polled as before, {old[route]} in 10 s")
        want(not errors, f"no JavaScript error {errors}")
        br.close()
    srv.shutdown()
    print("side_smoke: " + (f"{len(fails)} FAILED" if fails else "ok"))
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
