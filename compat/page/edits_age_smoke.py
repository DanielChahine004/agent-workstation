#!/usr/bin/env python3
"""A card's "Edited in the last hour" goes by the status time, not by what the record holds: the server counts a record's hour of
edits back from its newest edit, so the record of an idle session does not change as they age. Made-up status.

    edits_age_smoke.py [--web DIR]     the page folder, served by stub_server.py
"""
import argparse, json, subprocess, sys
from pathlib import Path
from urllib.parse import urlsplit
from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
SOME, ONLY_OLD = "00000000-0000-4000-8000-0000000000a1", "00000000-0000-4000-8000-0000000000a2"


def made_up(body: dict) -> dict:
    """The server's answer with two made-up sessions: one with a new and an old edit, one with an old edit only."""
    now = body["t"]
    agent = lambda i, name, edits: {
        "id": i, "name": name, "cwd": "/made/up/alpha", "host": "pc", "entrypoint": "cli", "pid": 1, "started": now - 9000, "status": "busy",
        "status_t": now, "status_since": 5, "projects": [{"name": "alpha", "n": 1}], "project_label": "Alpha", "summary": "made-up work",
        "jobs": [], "models": {}, "asks": [], "recent": [], "edits": edits, "helpers": []}
    body["agents"] = [agent(SOME, "Some session", {"/made/up/alpha/new.py": now - 3500, "/made/up/alpha/old.py": now - 3700}),
                      agent(ONLY_OLD, "Old session", {"/made/up/alpha/old.py": now - 3700})]
    for k in ("agents_ver", "static", "static_same", "slow_ver", "slow_keys"):
        body.pop(k, None)
    return body


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--web", default=str(HERE.parents[1] / "web"))
    a = ap.parse_args()
    bad: list[str] = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    srv = subprocess.Popen([sys.executable, str(HERE / "stub_server.py"), a.web], stdout=subprocess.PIPE, text=True)
    try:
        base = srv.stdout.readline().split()[-1]
        assert base.startswith("http://127.0.0.1:") and not base.endswith(":8765"), base
        errors: list[str] = []

        def status(route):
            u = urlsplit(route.request.url)
            r = route.fetch(url=f"{u.scheme}://{u.netloc}{u.path}")   # no query: the full answer every poll
            route.fulfill(response=r, body=json.dumps(made_up(r.json())))

        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 1280, "height": 900}, service_workers="block").new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.route("**/api/status*", status)
            pg.goto(base + "/#map", wait_until="load")
            pg.wait_for_function("!!(window.__lastStatus && window.openSheet)", timeout=30000)

            def edited(sid):
                pg.evaluate("(id) => window.openSheet({t: 'agent', id})", sid)   # a session's card is drawn inside its sheet
                pg.wait_for_selector(f"#agent-{sid}", state="attached", timeout=30000)
                card = pg.locator(f"#agent-{sid}")
                return card.locator(".alist.files span[title]").evaluate_all("els => els.map(e => e.title)"), "Edited in the last hour" in card.text_content()

            files, head = edited(SOME)
            want(files == ["/made/up/alpha/new.py"] and head, f"only the edit under an hour old is listed: {files} {head}")
            files, head = edited(ONLY_OLD)
            want(not files and not head, f"with no edit under an hour old there is no list: {files} {head}")
            want(not errors, f"no JavaScript error: {errors}")
            br.close()
    finally:
        srv.kill()
        srv.wait()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
