#!/usr/bin/env python3
"""The Map's "N waiting on you" at 390 px counts the server's list: on made-up projects with one of each kind, the pill and the rows of
the list equal the records of `/api/status` `waiting` that are not command cards (those have their own button). The question, disk
and VPN records are put into the answer by this script (a scratch server has no Claude session, low disk or VPN).

    waitlist_smoke.py --job JOB
"""
import argparse, json, os, subprocess, sys, tempfile, time
from pathlib import Path
from playwright.sync_api import sync_playwright

QUESTION = {"open": [{"id": "q1", "session": "s1", "agent": "Gamma manager", "open_url": None, "t": 0, "questions": [{"question": "Switch the made-up model?", "header": "", "options": []}]}]}
ADDED = [{"kind": "question", "id": "q1#0", "project": "", "text": "Switch the made-up model?", "agent": "Gamma manager"},
         {"kind": "disk", "id": "disk:C:", "fixed": True, "project": "", "project_label": "Disk space low", "text": "A made-up drive is nearly full.", "t": 1790000000},
         {"kind": "vpn", "id": "vpn:down", "fixed": True, "project": "", "project_label": "Cluster VPN", "text": "The made-up VPN is down.", "t": 1790000000}]
ONCE = {"item", "step", "plan", "wait_item", "wait_error", "command", "question", "disk", "vpn"}


def seed(t):
    root = {"id": "r", "parent": None, "state": "kept", "title": "Start", "short": "Start", "result": "ok"}
    (t / "home").mkdir()
    (t / "state").mkdir()
    for name in ("alpha", "beta"):
        (t / "code" / name / "plan").mkdir(parents=True)
    a = t / "code/alpha"
    (a / "correspondence.md").write_text("# alpha\n\n## Waiting on you\n\n- Approve the made-up widget design.\n")
    steps = [root, {"id": "w", "parent": "r", "state": "open", "title": "Grid", "short": "Which grid?", "result": "built", "wait": "Which made-up grid?"},
             {"id": "p", "parent": "r", "state": "planned", "title": "A made-up plan", "short": "Finer grid?", "plan": "Rerun the made-up fit.", "decides": "which grid"}]
    (a / "plan/tree.jsonl").write_text("".join(json.dumps(s) + "\n" for s in steps))
    (a / "plan/waiting.jsonl").write_text(json.dumps({"id": "i", "kind": "review", "title": "Review the made-up draft", "reaches_others": False, "t": 1790000000}) + "\n")
    (t / "code/beta/correspondence.md").write_text("# beta\n")
    (t / "code/beta/plan/waiting.jsonl").write_text("not JSON\n")
    card = {"id": "c1", "title": "Remove the made-up folder", "why": "w", "back": "b", "by": "x", "session": None, "dir": str(a), "text": "true", "to": "", "does": [], "effect": None,
            "risk": "", "when": "now", "created": time.time(), "status": "ready"}
    (t / "state/command_cards.json").write_text(json.dumps([card]))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    args = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t, sync_playwright() as p:
        t = Path(t)
        seed(t)
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DISK_WARN="0", JOB_DISK_FLOOR="0")
        srv = subprocess.Popen([args.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 844}, service_workers="block")
            pg = ctx.new_page()
            errors, served = [], []

            def add(route):
                r = route.fetch()
                body = r.json()
                body["questions"] = QUESTION
                if "waiting" in body:   # a slow part: left out when the page holds it
                    body["waiting"] += ADDED
                    served[:] = body["waiting"]
                route.fulfill(response=r, body=json.dumps(body))

            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.route("**/api/status*", add)
            pg.goto(base, wait_until="load")
            pill = '.mpill[data-sh="wait"]'
            pg.wait_for_selector(pill, timeout=15000)
            pg.wait_for_timeout(6000)
            kinds = {w["kind"] for w in served}
            want(kinds == ONCE, f"one of each kind is served: {sorted(kinds)}")
            listed = [w for w in served if w["kind"] != "command"]
            want(int(pg.inner_text(pill).split()[0]) == len(listed) == 8, f"the pill says {pg.inner_text(pill)!r}, the server lists {len(listed)} beside {len(served) - len(listed)} command card")
            pg.click(pill)
            pg.wait_for_selector("#wait-body .wg", state="visible")
            rows = pg.locator("#wait-body .wg .wr, #wait-body .wrow").count()
            want(rows == len(listed), f"the list has {rows} rows for {len(listed)} records")
            want(not errors, f"no JavaScript error: {errors}")
            pg.unroute_all(behavior="wait")
            br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
