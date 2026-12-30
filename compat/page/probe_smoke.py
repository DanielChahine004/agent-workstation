#!/usr/bin/env python3
"""The field probe, page side (src/web/probe.rs): a summary of numbers and fixed labels is posted each minute of visible use and
when the page is hidden; a missing route changes nothing a person sees and the lost send is counted in the next summary.

    probe_smoke.py [--web DIR]

The server is stub_server.py (it needs no `job` binary); `/api/probe` is answered here. The page's minute is cut to EVERY_MS by
`window.__probeEveryMs`, which only this test sets. The schema below is the server's, written again; its lists of names are read
from the Rust source. --web takes the page from another folder (to run the check on another version of web/index.html).
"""
import argparse, json, re, subprocess, sys, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
EVERY_MS = 8000
BUILD = "0123456789abcdef0123456789abcdef01234567"


def listed(name: str) -> set[str]:
    """A list of names of the server, read from the Rust source so that the two cannot drift."""
    src = (HERE.parents[1] / "src" / "web" / "probe.rs").read_text()
    m = re.search(rf"pub const {name}: \[&str; (\d+)\] = \[(.*?)\];", src, re.S)
    assert m, f"no {name} in src/web/probe.rs"
    names = re.findall(r'"([^"]+)"', m.group(2))
    assert len(names) == int(m.group(1)) == len(set(names)), names
    return set(names)


def schema(body: str) -> list[str]:
    """What the server would refuse in `body`; empty when it would take it."""
    bad: list[str] = []
    tabs, routes, nets = listed("TABS"), listed("ROUTE_KEYS"), listed("NETS")

    def num(x, what: str, top: float = 1e7, whole: bool = True) -> None:
        """A number from 0 to `top`, an integer unless `whole` is False."""
        if isinstance(x, bool) or not isinstance(x, int if whole else (int, float)) or not 0 <= x <= top:
            bad.append(f"{what}: {x!r}")

    def keys(d: dict, need: set, may: set, what: str) -> None:
        """Every needed key and no other than these."""
        if not need <= set(d) <= need | may:
            bad.append(f"{what} keys: {sorted(d)}")

    if len(body.encode()) > 4096:
        bad.append(f"{len(body.encode())} bytes")
    s = json.loads(body)
    keys(s, {"v", "build", "visible_s", "ctx", "tabs", "polls"}, {"lost"}, "summary")
    if s["v"] != 1 or not re.fullmatch(r"([0-9a-f]{40})?", s["build"]):
        bad.append(f"v or build: {s['v']!r} {s['build']!r}")
    num(s["visible_s"], "visible_s", 3600, False)
    c = s["ctx"]
    keys(c, {"w", "h", "dpr", "app"}, {"cores", "mem", "net", "rtt"}, "ctx")
    for k in ("w", "h", "cores", "rtt"):
        if k in c:
            num(c[k], k)
    num(c["dpr"], "dpr", 16, False)
    if "mem" in c:
        num(c["mem"], "mem", 4096, False)
    if not isinstance(c["app"], bool) or ("net" in c and c["net"] not in nets):
        bad.append(f"ctx: {c}")
    for name, t in s["tabs"].items():
        if name not in tabs:
            bad.append(f"tab {name!r}")
        keys(t, {"rest_s", "active_s"}, {"long", "loaf", "frames", "anims"}, name)
        num(t["rest_s"], "rest_s", 3600, False)
        num(t["active_s"], "active_s", 3600, False)
        for key, rows, width in (("long", 2, 2), ("loaf", 2, 4)):
            if key in t:
                if len(t[key]) != rows or any(len(r) != width for r in t[key]):
                    bad.append(f"{key} shape: {t[key]}")
                for x in (x for r in t[key] for x in r):
                    num(x, key)
        if "frames" in t:
            if len(t["frames"]) != 6:
                bad.append(f"frames: {t['frames']}")
            for x in t["frames"]:
                num(x, "frames", 1e6)
        if "anims" in t:
            num(t["anims"], "anims", 1e6)
    for name, p in s["polls"].items():
        if name not in routes or len(p) != 5:
            bad.append(f"poll {name!r}: {p}")
        for x in p:
            num(x, "poll", 1e12)
    if "lost" in s:
        num(s["lost"], "lost", 1e6)

    def strings(v) -> list[str]:
        """Every string value in the JSON."""
        if isinstance(v, str):
            return [v]
        return [x for y in (v.values() if isinstance(v, dict) else v if isinstance(v, list) else []) for x in strings(y)]

    free = [x for x in strings(s) if x not in nets and x != s["build"]]
    if free:
        bad.append(f"strings outside the fixed lists: {free}")
    return bad


def main() -> None:
    """A visit of a shortened minute, a tap, a hide, a missing route; exit 1 on any failed check."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--web", default=str(HERE.parents[1] / "web"))
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    bad, errors = [], []
    posts: list[tuple[str, dict, str]] = []   # method, headers, body of each /api/probe
    answer = {"status": 200}

    def want(ok: bool, what: str) -> None:
        """Print one check and count a failure."""
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    def probe(route) -> None:
        """Record the post and answer it as told."""
        r = route.request
        posts.append((r.method, r.headers, r.post_data or ""))
        route.fulfill(status=answer["status"], content_type="application/json", body="{}")

    srv = subprocess.Popen([sys.executable, str(HERE / "stub_server.py"), a.web], stdout=subprocess.PIPE, text=True)
    try:
        base = srv.stdout.readline().split()[-1]
        assert base.startswith("http://127.0.0.1:") and not base.endswith(":8765"), base
        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block")
            ctx.route("**/api/probe", probe)
            ctx.add_init_script(f"window.__probeEveryMs = {EVERY_MS};")
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(base + "/#map", wait_until="load")
            pg.wait_for_function("!!window.__lastStatus", timeout=30000)

            def arrives(n: int, ms: int) -> bool:
                """Wait up to `ms` for the n-th post."""
                end = time.monotonic() + ms / 1000
                while len(posts) < n and time.monotonic() < end:
                    pg.wait_for_timeout(200)
                return len(posts) >= n

            def hide(on: bool) -> None:
                """Tell the page it is hidden, or shown again."""
                pg.evaluate("""(on) => { Object.defineProperty(document, 'hidden', { configurable: true, get: () => on });
                    document.dispatchEvent(new Event('visibilitychange')); }""", on)

            want(arrives(1, EVERY_MS + 6000), "a summary arrives after a minute of visible use")
            if posts:
                method, headers, body = posts[0]
                want(method == "POST" and headers.get("x-requested-by") == "jobs-dashboard", "a POST with the page's header")
                found = schema(body)
                want(not found, f"the first summary passes the schema ({len(body)} bytes): {found}")
                print("     " + body)
                s = json.loads(body)
                m = s["tabs"].get("map", {})
                want(m.get("rest_s", 0) > 5 and sum(m.get("frames", [])) > 10, f"the Map at rest, with one burst of frames: {m}")
                want("long" in m and "loaf" in m and "anims" in m, f"long tasks, long animation frames and animations: {sorted(m)}")
                want(s["polls"].get("/api/status", [0])[0] >= 1, f"the status polls: {s['polls']}")
                pg.evaluate("(b) => document.head.insertAdjacentHTML('beforeend', `<meta name=build content=${b}>`)", BUILD)
                pg.click('.tab[data-go="apps"]')
                pg.wait_for_timeout(2500)
                n = len(posts)
                hide(True)
                want(arrives(n + 1, 1500), "a second summary arrives on hiding the page")
                if len(posts) > n:
                    found = schema(posts[n][2])
                    s = json.loads(posts[n][2])
                    apps = s["tabs"].get("apps", {})
                    want(not found and s["build"] == BUILD, f"it passes the schema and names the build: {found}")
                    want(1.5 < apps.get("active_s", 0) <= 2.3 and apps.get("rest_s", 0) > 0, f"2 s after a tap is active time, the rest is at rest: {apps}")
                n = len(posts)
                pg.wait_for_timeout(EVERY_MS + 1000)
                want(len(posts) == n, "nothing is sent while hidden")
                answer["status"] = 404
                hide(False)
                pg.wait_for_timeout(2000)
                hide(True)
                want(arrives(n + 1, 1500), "a summary is sent to a missing route")
                answer["status"] = 200
                hide(False)
                pg.wait_for_timeout(2000)
                hide(True)
                want(arrives(n + 2, 1500) and json.loads(posts[-1][2]).get("lost") == 1, f"the lost send is counted in the next one: {posts[-1][2][:120]}")
                hide(False)
                pg.click('.tab[data-go="map"]')
                seen = pg.evaluate("!document.querySelector('section[data-tab=map]').hidden && document.getElementById('toast').hidden")
                want(seen, "after a 404 the page works and shows nothing of it")
            # a burst cut by hiding the page: a hidden browser holds its animation frames and gives them on return, so the old
            # burst must be dropped, not finished with the whole hidden time as one gap
            ctx.close()   # its page posts too
            held = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block")
            held.route("**/api/probe", probe)
            held.add_init_script(f"""window.__probeEveryMs = {EVERY_MS}; const raf = window.requestAnimationFrame.bind(window);
                window.requestAnimationFrame = (cb) => raf(function hold(ts) {{ if (window.__holdRaf) raf(hold); else cb(ts); }});""")
            pg = held.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(base + "/#map", wait_until="load")
            pg.wait_for_function(f"performance.now() > {EVERY_MS / 6 + 900}", timeout=30000)
            pg.evaluate("window.__holdRaf = true")
            hide(True)
            pg.wait_for_timeout(1500)
            n = len(posts)
            hide(False)
            pg.evaluate("window.__holdRaf = false")
            got = arrives(n + 1, EVERY_MS + 6000)
            frames = json.loads(posts[-1][2])["tabs"]["map"].get("frames") if got else None
            want(got and frames is not None and frames[5] == 0 and frames[4] == 0, f"a burst cut by hiding leaves no gap of the hidden time: {frames}")
            held.close()

            # three shortened minutes against a route that is missing, broken or never answers: one post a minute at most, the
            # page's own polls go on, and a post that never ends is given up (a browser has few connections to one server)
            for mode in (404, 500, "hang"):
                sent: list[str] = []
                given_up: list[str] = []

                def answer_as(route) -> None:
                    """Answer with the mode's status, or never."""
                    sent.append(route.request.post_data or "")
                    if mode != "hang":
                        route.fulfill(status=mode, body="")

                c = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block")
                c.route("**/api/probe", answer_as)
                c.add_init_script(f"window.__probeEveryMs = {EVERY_MS};")
                pg = c.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.on("requestfailed", lambda r: r.url.endswith("/api/probe") and given_up.append(r.url))
                pg.goto(base + "/#map", wait_until="load")
                pg.wait_for_timeout(3 * EVERY_MS + 2000)
                want(2 <= len(sent) <= 3, f"{mode}: {len(sent)} posts in 3 minutes")
                late = pg.evaluate("(t) => performance.getEntriesByType('resource').filter((e) => e.name.includes('/api/status') && e.startTime > t).length", 2 * EVERY_MS)
                want(late >= 1, f"{mode}: the status is still polled in the third minute ({late})")
                if mode == "hang":
                    want(len(given_up) >= 1, f"a post that is never answered is given up ({len(given_up)} of {len(sent)})")
                if len(sent) > 1:
                    want(json.loads(sent[-1]).get("lost", 0) >= 1, f"{mode}: the lost sends are counted: {sent[-1][:100]}")
                c.close()
            # no burst while hidden: hidden before the first one is due, then shown
            c = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block")
            c.route("**/api/probe", probe)
            c.add_init_script(f"""window.__probeEveryMs = {EVERY_MS}; window.__steps = 0;
                const raf = window.requestAnimationFrame.bind(window);
                window.requestAnimationFrame = (cb) => {{ if (cb.name === 'step') window.__steps++; return raf(cb); }};""")
            pg = c.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(base + "/#map", wait_until="load")
            hide(True)
            pg.wait_for_timeout(EVERY_MS)
            frames_hidden = pg.evaluate("window.__steps")
            want(frames_hidden == 0, f"no burst while hidden: {frames_hidden} frames asked")
            hide(False)
            pg.wait_for_timeout(EVERY_MS / 6 + 2500)
            frames_shown = pg.evaluate("window.__steps")
            want(frames_shown > 10, f"the burst runs once shown: {frames_shown} frames asked")
            br.close()
    finally:
        srv.kill()
        srv.wait()
    want(not errors, f"no JavaScript error: {errors}")
    print("probe_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
