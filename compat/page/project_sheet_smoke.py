#!/usr/bin/env python3
"""The Map names each project once, by the server's label, whether or not its session has a job; a tap on the name (a wide screen: a
phone's Map draws no project names) opens the panel with all that project's sessions, also once the window is 390 px wide. Made-up status.

Folder name and label differ, as they do with a `[project_labels]` entry. One project has two sessions, one with running jobs of its own
and of the other project, and one without; the other has only jobs. A third session, which the server places nowhere, has only read the
other project's files: it is under General.

    project_sheet_smoke.py --job JOB [--shot FILE] [--map-shot FILE]
"""
import argparse, json, os, subprocess, sys, tempfile, time
from pathlib import Path
from urllib.parse import urlsplit
from playwright.sync_api import sync_playwright

ALPHA, ALTO, READER = "00000000-0000-4000-8000-0000000000a1", "00000000-0000-4000-8000-0000000000a2", "00000000-0000-4000-8000-0000000000a3"
NONE = "No sessions are active in this project."


def made_up(body: dict) -> dict:
    """The server's answer with two made-up sessions and two made-up running jobs, each with its project's label."""
    now = body["t"]
    agent = lambda i, name, proj, label, jobs: {
        "id": i, "name": name, "cwd": "/made/up/" + proj, "host": "pc", "entrypoint": "cli", "pid": 1, "started": now - 3600, "status": "busy",
        "status_t": now, "status_since": 5, "projects": [{"name": proj, "label": label}], "project_label": label, "summary": "made-up work",
        "jobs": jobs, "models": {}, "asks": [], "recent": [], "edits": {}, "helpers": []}
    job = lambda i, proj, label, sid: {"id": i, "name": i + ".py", "state": "running", "project": proj, "project_label": label, "session": sid, "submitted": now - 60,
                                "started": now - 60, "elapsed": 60, "cpu_now": 100, "mem_now": 1 << 30, "cpus": 1, "threads": 1}
    body["agents"] = [agent(ALPHA, "Alpha session", "alpha_fit", "Alpha optics", [{"id": "j-alpha", "state": "running", "name": "j-alpha.py"}]),
                      agent(ALTO, "Alto session", "alpha_fit", "Alpha optics", [{"id": "j-gamma", "state": "running", "name": "j-gamma.py"}]),
                      {**agent(READER, "Reader session", "beta_run", None, []), "cwd": "/made/up/code"}]
    body["jobs"] = [job("j-alpha", "alpha_fit", "Alpha optics", ALPHA), job("j-beta", "beta_run", "Beta survey", None), job("j-gamma", "beta_run", "Beta survey", ALTO)]
    for k in ("agents_ver", "static", "static_same", "slow_ver", "slow_keys"):
        body.pop(k, None)
    return body


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save a screenshot of the opened panel at 390 px")
    ap.add_argument("--map-shot", help="save a screenshot of the Map at 1280 px")
    a = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t))
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            errors = []

            def status(route):
                u = urlsplit(route.request.url)
                r = route.fetch(url=f"{u.scheme}://{u.netloc}{u.path}", headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})   # no query: the full answer every poll
                route.fulfill(response=r, body=json.dumps(made_up(r.json())))

            with sync_playwright() as p:
                br = p.chromium.launch()
                pg = br.new_context(viewport={"width": 1280, "height": 900}, device_scale_factor=2, service_workers="block").new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.route("**/api/status*", status)
                pg.goto(base, wait_until="load")

                def open_project(name):
                    pg.click(f'#sec-map .mn.sh-ptag[aria-label^="{name},"], #sec-map .mn.sh-ptag[aria-label^="{name}."]')
                    pg.wait_for_selector("#sh.on", timeout=8000)
                    pg.wait_for_timeout(2500)   # a poll and its redraw
                    title = pg.inner_text("#sh-title")
                    listed = pg.locator("#sh-body #agents > details.agent:visible .aname").all_inner_texts()
                    said = pg.inner_text("#sh-gone") if pg.locator("#sh-gone").is_visible() else ""
                    return title, listed, said

                def narrow() -> list:
                    pg.set_viewport_size({"width": 390, "height": 844})
                    pg.wait_for_timeout(2500)
                    return pg.locator("#sh-body #agents > details.agent:visible .aname").all_inner_texts()

                pg.wait_for_selector("#sec-map .mn.sh-ptag", timeout=15000)
                pg.wait_for_timeout(2500)
                names = sorted(n.split(",")[0].split(".")[0] for n in pg.locator("#sec-map .mn.sh-ptag").evaluate_all("els => els.map(e => e.getAttribute('aria-label'))"))
                want(names == ["Alpha optics", "Beta survey", "General"], f"the Map shows each project once, by its label, and the reader under General: {names}")
                if a.map_shot:
                    pg.screenshot(path=a.map_shot)
                both = ["Alpha session", "Alto session"]
                if "Alpha optics" in names:
                    title, listed, said = open_project("Alpha optics")
                    want(title == "Alpha optics" and sorted(listed) == both and not said, f"its panel lists both sessions, and only them: {title!r} {listed} {said!r}")
                    at390 = narrow()
                    want(sorted(at390) == both, f"the panel at 390 px lists the same sessions: {at390}")
                    if a.shot:
                        pg.screenshot(path=a.shot)
                    pg.set_viewport_size({"width": 1280, "height": 900})
                    pg.click("#sh-x")
                    pg.wait_for_selector("#sh", state="hidden", timeout=8000)
                if "Beta survey" in names:
                    title, listed, said = open_project("Beta survey")
                    want(title == "Beta survey" and not listed and said == NONE, f"the project with no session says none are active: {title!r} {listed} {said!r}")
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
