#!/usr/bin/env python3
"""The page stays smooth on a phone (plan/specs/opt_phone_smoothness.md), checked on a made-up state of the size that was
measured (7 agents, 5 running jobs) at 390 px with touch:

- fonts: what a sheet draws with is loaded with the page, so no tap on a tile fetches a font.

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
    r = route.fetch()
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
                pg = ctx.new_page()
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
