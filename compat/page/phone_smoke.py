#!/usr/bin/env python3
"""The page stays smooth on a phone (plan/specs/opt_phone_smoothness.md), checked on a made-up state of the size that was
measured (7 agents, 5 running jobs) at 390 px with touch:

- fonts: what a sheet draws with is loaded with the page, so no tap on a tile fetches a font.
- tap: a tap on a tile shows its sheet without restyling the whole page over and over, and without asking the browser for the
  animations of one redrawn part after another. Both are counts, so a loaded machine does not move them.
- swipe: the swipe back onto the Map, likewise.
The times are checked too, with the CPU slowed 4 times, against limits far above the budgets of the spec (200 ms to paint,
100 ms a frame, on a quiet machine): they catch a return of the old seconds-long stalls and do not flake on a loaded machine.

    phone_smoke.py --job JOB [--web DIR]     --web: serve DIR's page files (in the server's frame) in place of the built ones
"""
import argparse
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Callable
import json

from playwright.sync_api import Page, Route, sync_playwright

VIEW = {"width": 390, "height": 844}
NAMES = ["Alpha manager", "Beta builder", "Gamma model", "Delta coordinator", "Epsilon optimiser", "Zeta reviewer", "Eta writer"]


def agent(i: int, now: float) -> dict:
    """One made-up session, working."""
    return {"id": f"00000000-0000-4000-8000-0000000000a{i}", "name": NAMES[i], "cwd": f"/made/up/p{i % 4}", "host": "pc", "entrypoint": "cli",
            "pid": 100 + i, "started": now - 3600, "status_t": now, "model": "claude-opus-4", "ctx": 50000 + 9000 * i, "ctx_limit": 200000, "state": "working",
            "activity": {"tool": "Bash", "arg": "a made-up command", "t": now - 3, "pending": False}, "jobs": [f"j{i}"] if i < 5 else [],
            "summary": "made-up work on a made-up project", "doing": "reading made-up files", "asked": "make something up", "closed": False,
            "project": f"p{i % 4}", "project_label": f"Project {i % 4}", "last_t": now - 5, "last_text": "A made-up line of `code` and words. " * 6,
            "recent": [{"tool": "Read", "arg": "a.txt", "t": now - 60 * k, "pending": False} for k in range(8)]}


def job(i: int, now: float) -> dict:
    """One made-up running job with a progress bar."""
    return {"id": f"j{i}", "state": "running", "name": f"made-up run {i}", "why": "A made-up run that shows what a long job looks like", "cmd": ["true"],
            "cwd": f"/made/up/p{i % 4}", "project": f"p{i % 4}", "project_label": f"Project {i % 4}", "by": NAMES[i], "session": f"00000000-0000-4000-8000-0000000000a{i}",
            "threads": 4, "gpu": i == 0, "submitted": now - 900, "started": now - 900, "elapsed": 900, "eta": "1h", "cpu_now": 3, "mem_now": 2 ** 30, "has_ended": False,
            "progress": {"done": 10.0 + i, "total": 40.0, "frac": (10 + i) / 40, "label": "", "at": now - 10, "left": 600.0}}


def status(route: Route) -> None:
    """Answer /api/status with the made-up sessions and jobs."""
    r = route.fetch(headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})   # a rewritten answer needs the whole one, not a 304
    body = r.json()
    now = body["t"]
    body["agents"] = [agent(i, now) for i in range(len(NAMES))]
    body["jobs"] = [job(i, now) for i in range(5)]
    route.fulfill(response=r, body=json.dumps(body))


def framed(base: str, web: Path) -> Callable[[Route], None]:
    """Serve web/'s page inside the frame the server puts round its own."""
    def serve(route: Route) -> None:
        live = route.fetch()
        head = live.text()
        head = head[:head.index("<body>") + 6]
        body = (web / "index.html").read_text()
        assert '<script src="/map.js"></script>' in body
        route.fulfill(response=live, body=head + body.replace('<script src="/map.js"></script>', '<script src="/map.js?v=x"></script>') + "</body></html>")
    return serve


# Before the page's scripts: count the getAnimations calls outside the Map, and time each tap to the frame painted after it.
COUNTERS = """
(() => {
  window.__asked = 0;
  const real = Element.prototype.getAnimations;
  Element.prototype.getAnimations = function (o) { if (!this.closest('#sec-map')) window.__asked++; return real.call(this, o); };
  window.__paint = [];
  document.addEventListener('click', () => { const t = performance.now(); requestAnimationFrame(() => setTimeout(() => __paint.push(performance.now() - t), 0)); }, true);
  // Frames are counted only around a gesture: a requestAnimationFrame loop at rest makes the browser restyle every running
  // animation on the main thread, which would be measured too.
  window.__countFrames = () => {
    let last = 0; window.__gaps = []; window.__counting = true;
    const tick = (t) => { if (!window.__counting) return; if (last) window.__gaps.push(t - last); last = t; requestAnimationFrame(tick); };
    requestAnimationFrame(tick);
  };
})();
"""
WHOLE_MAX = 2       # style recalculations of over half the page, per tap or swipe (before the fix: a dozen or more a tap)
ASKED_MAX = 4       # getAnimations calls outside the Map per tap (before: over a dozen)
PAINT_MAX_MS = 2000
GAP_MAX_MS = 700


def restyles(br, pg: Page, act: Callable[[], None]) -> int:
    """How many style recalculations covering over half the page's elements `act` causes."""
    with tempfile.TemporaryDirectory() as t:
        path = Path(t) / "trace.json"
        br.start_tracing(page=pg, path=str(path), categories=["devtools.timeline"])
        act()
        br.stop_tracing()
        events = json.loads(path.read_text())["traceEvents"]
    half = pg.evaluate("document.querySelectorAll('*').length") / 2
    counts = [e["args"]["elementCount"] for e in events if e["name"] == "UpdateLayoutTree" and "elementCount" in e.get("args", {})]
    assert counts, "the trace holds no style recalculation: the count measures nothing"
    return sum(c > half for c in counts)


def taps(br, pg: Page, want: Callable[[bool, str], None]) -> None:
    """The tap budgets, on an agent's and a job's tile."""
    for sel in ("g.mn.sh-agent", "g.mn.sh-job"):
        pg.evaluate("() => { window.__asked = 0; window.__paint = []; }")

        def act() -> None:
            tap(pg, sel)
            pg.wait_for_timeout(1500)
        whole = restyles(br, pg, act)
        asked, paint = pg.evaluate("[window.__asked, window.__paint[0]]")
        want(whole <= WHOLE_MAX, f"tap {sel}: {whole} restyles of the whole page (at most {WHOLE_MAX})")
        want(asked <= ASKED_MAX, f"tap {sel}: {asked} getAnimations calls outside the Map (at most {ASKED_MAX})")
        want(paint is not None and paint <= PAINT_MAX_MS, f"tap {sel}: painted {paint and round(paint)} ms after the click (at most {PAINT_MAX_MS})")
        close(pg)


def swipe(cdp, pg: Page, dx: int) -> None:
    """One finger across the Map's middle, `dx` pixels."""
    x = 300 if dx < 0 else 90
    cdp.send("Input.dispatchTouchEvent", {"type": "touchStart", "touchPoints": [{"x": x, "y": 520}]})
    for i in range(1, 14):
        cdp.send("Input.dispatchTouchEvent", {"type": "touchMove", "touchPoints": [{"x": x + dx * i / 13, "y": 521}]})
        time.sleep(0.016)
    cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
    pg.wait_for_timeout(1200)


def swipes(br, cdp, pg: Page, want: Callable[[bool, str], None]) -> None:
    """The swipe budget, landing back on the Map."""
    swipe(cdp, pg, -230)
    want(pg.evaluate("document.getElementById('sec-map').hidden"), "swipe: a swipe left leaves the Map")
    pg.evaluate("window.__countFrames()")
    whole = restyles(br, pg, lambda: swipe(cdp, pg, 230))
    want(not pg.evaluate("document.getElementById('sec-map').hidden"), "swipe: the swipe right lands on the Map")
    gap = pg.evaluate("(window.__counting = false, Math.max(...window.__gaps))")
    want(whole <= WHOLE_MAX, f"swipe onto the Map: {whole} restyles of the whole page (at most {WHOLE_MAX})")
    want(gap <= GAP_MAX_MS, f"swipe onto the Map: longest frame {round(gap)} ms (at most {GAP_MAX_MS})")


def fonts(pg: Page, seen: list[str], want: Callable[[bool, str], None]) -> None:
    """A tap on an agent's and a job's tile asks for no font the page had not."""
    for sel in ("g.mn.sh-agent", "g.mn.sh-job"):
        before = len(seen)
        tap(pg, sel)
        pg.wait_for_timeout(1500)
        new = [u for u in seen[before:] if u.startswith("/fonts/")]
        want(not new, f"fonts: a tap on {sel} fetches none: {new}")
        close(pg)


def tap(pg: Page, sel: str, n: int = 0) -> None:
    """A finger's tap on the n-th of a Map part; raises when no sheet opens."""
    el = pg.locator(sel).nth(n)
    el.scroll_into_view_if_needed()
    box = el.bounding_box()
    pg.touchscreen.tap(box["x"] + min(box["width"] / 2, 60), box["y"] + min(box["height"] / 2, 20))
    pg.wait_for_selector("#sh.on", timeout=30000)


def close(pg: Page) -> None:
    """The sheet's X, and the slide out."""
    pg.evaluate("document.getElementById('sh-x').click()")
    pg.wait_for_selector("#sh", state="hidden", timeout=30000)


def main() -> None:
    """Start a scratch dashboard server and run the checks."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--web", type=Path)
    a = ap.parse_args()
    bad = []

    def want(ok: bool, what: str) -> None:
        """Print one check's outcome and keep the failures."""
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "code").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DISK_WARN="0", JOB_DISK_FLOOR="0")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                ctx = br.new_context(viewport=VIEW, device_scale_factor=3, has_touch=True, is_mobile=True, service_workers="block")
                ctx.add_init_script(COUNTERS)
                pg = ctx.new_page()
                cdp = ctx.new_cdp_session(pg)
                errors, seen = [], []
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.on("request", lambda r: seen.append(r.url[len(base):]))
                pg.route("**/api/status*", status)
                if a.web:
                    pg.route(base + "/", framed(base, a.web))
                    pg.route("**/map.js*", lambda r: r.fulfill(status=200, content_type="text/javascript", body=(a.web / "map.js").read_text()))
                pg.goto(base + "/", wait_until="load")
                pg.wait_for_function("document.querySelectorAll('g.mn.sh-agent').length >= 7 && document.querySelectorAll('g.mn.sh-job').length >= 1", timeout=60000)
                pg.wait_for_timeout(3000)
                print(f"made-up state: {pg.evaluate('document.querySelectorAll(\"*\").length')} elements")
                fonts(pg, seen, want)
                cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
                taps(br, pg, want)
                swipes(br, cdp, pg, want)
                want(not errors, f"no JavaScript error: {errors}")
                pg.unroute_all(behavior="ignoreErrors")
                ctx.close()
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    print("phone_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
