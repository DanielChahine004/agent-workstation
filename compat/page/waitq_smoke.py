#!/usr/bin/env python3
"""The one "Waiting on you" list at 390 and 1280 px, on two made-up projects: the groups in order with their counts, the Map's pill
equals the list, the batch button approves the in-repo plans only, a redraw keeps the scroll, an outside item's Done removes its line.
The open selector question is put into the status answer by this script (a scratch server has no Claude session).

    waitq_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path
from playwright.sync_api import sync_playwright

QUESTION = {"open": [{"id": "q1", "session": "s1", "agent": "Gamma manager", "open_url": None, "t": 0, "questions": [{"question": "Switch the made-up model?", "header": "", "options": []}]}]}
GROUPS = [("Answer", 2), ("Approve a plan", 5), ("Review", 1), ("Reply or fetch", 2)]
TOTAL = 11   # the four groups and one item of alpha's correspondence.md


def seed(t):
    plan = lambda i, q, **k: dict({"id": i, "parent": "r", "state": "planned", "title": "A made-up plan", "short": q, "question": q, "plan": "Rerun the made-up fit.", "decides": "which made-up method the draft keeps", "in_repo": True}, **k)
    root = {"id": "r", "parent": None, "state": "kept", "title": "Start", "short": "Start", "result": "ok"}
    item = lambda i, kind, title, **k: dict({"id": i, "kind": kind, "title": title, "reaches_others": False, "t": 1790000000}, **k)
    projects = {
        "alpha": ([root, plan("p1", "Is one image enough?"), plan("p2", "Try a finer grid?"), plan("p3", "Send the draft?", decides="whether to submit the made-up paper"),
                   {"id": "w1", "parent": "r", "state": "open", "title": "Grid", "short": "Which grid?", "result": "built", "wait": "Which grid should the made-up run use?", "options": ["Fine"]}],
                  [item("rev1", "review", "Review the made-up draft: 4 of 9 items untapped", url="https://example.org/review"),
                   item("rep1", "reply", "Reply owed to a made-up collaborator about the gaps in the made-up list", file="plan/draft.txt", reaches_others=True)]),
        "beta": ([root, plan("b1", "Is there real data?"), plan("b2", "Not marked in repo?", in_repo=False)], [item("get1", "fetch", "A made-up paper does not load: download it", url="https://example.org/paper")]),
    }
    (t / "home").mkdir()
    for name, (steps, items) in projects.items():
        d = t / "code" / name
        (d / "plan").mkdir(parents=True)
        waiting = "\n### Waiting on you\n\n- Approve the made-up widget design.\n" if name == "alpha" else ""
        (d / "correspondence.md").write_text(f"# {name}\n\n## Work\nNow: made-up work.\n{waiting}")
        (d / "plan" / "tree.jsonl").write_text("".join(json.dumps(s) + "\n" for s in steps))
        (d / "plan" / "waiting.jsonl").write_text("".join(json.dumps(i) + "\n" for i in items))
    (t / "code/alpha/plan/draft.txt").write_text("made-up draft\n")


def step(t, project, i):
    return next(s for s in map(json.loads, (t / "code" / project / "plan/tree.jsonl").read_text().splitlines()) if s["id"] == i)


def add_question(route):
    r = route.fetch(headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})
    body = r.json()
    body["questions"] = QUESTION
    if "waiting" in body:   # a slow part: left out when the page holds it, with the question already in it
        body["waiting"].append({"kind": "question", "id": "q1#0", "project": "", "text": "Switch the made-up model?", "agent": "Gamma manager"})
    route.fulfill(response=r, body=json.dumps(body))


def run(job, br, width, shots, want):
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        seed(t)
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t))
        srv = subprocess.Popen([job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            errors = []
            ctx = br.new_context(viewport={"width": width, "height": 844}, device_scale_factor=2, color_scheme="dark", service_workers="block")
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.route("**/api/status*", add_question)
            pg.goto(base, wait_until="load")
            pill = '.mpill[data-sh="wait"]'
            pg.wait_for_selector(pill, timeout=15000)
            count = lambda: int(pg.inner_text(pill).split()[0])
            rows = lambda: pg.locator("#wait-body .wg .wr, #wait-body .wrow").count()
            pg.wait_for_function("n => (document.querySelector('.mpill[data-sh=\"wait\"]') || {}).innerText === n", arg=f"{TOTAL} waiting on you", timeout=15000)
            pg.click(pill)
            pg.wait_for_selector("#wait-body .wg", state="visible")
            groups = lambda: [(g.locator(".wgt").inner_text(), int(g.locator(".wgh .wn").inner_text()), g.locator(".wr").count()) for g in pg.locator("#wait-body .wg").all()]
            want(groups() == [(a, n, n) for a, n in GROUPS], f"{width}: the groups in order with their counts: {groups()}")
            want(rows() == TOTAL == count(), f"{width}: the list has {rows()} rows, the pill says {count()}")
            one = [r.inner_text().replace("\n", " ") for r in pg.locator("#wait-body .wr:has(.w1)").all()]
            want(len(one) == 3 and "Send the draft?" in one[0] and "Open" in one[0] and "Not marked in repo?" in one[1] and "Reply owed" in one[2] and "Read draft" in one[2], f"{width}: one at a time: the submit plan and the reply: {one}")
            want(pg.locator("#wait-body [data-wbatch]").inner_text() == "Approve the 3 in-repo plans", f"{width}: the batch button counts 3")
            sideways = "(() => [document.documentElement, document.getElementById('wait-body'), document.getElementById('wait-body').closest('.sh')].every((e) => e.scrollWidth <= e.clientWidth + 1))()"
            want(pg.evaluate(sideways), f"{width}: nothing scrolls sideways")
            if shots:
                pg.set_viewport_size({"width": width, "height": 2000})
                pg.wait_for_timeout(500)
                pg.locator("#wait-body").screenshot(path=str(Path(shots) / f"waitq_built_{width}.png"))
                pg.set_viewport_size({"width": width, "height": 844})
            scroller = "(() => { let e = document.getElementById('wait-body'); while (e && !(e.scrollHeight > e.clientHeight && /auto|scroll/.test(getComputedStyle(e).overflowY))) e = e.parentElement; return e; })()"
            pg.set_viewport_size({"width": width, "height": 500})
            pg.wait_for_timeout(500)
            pg.evaluate(f"{scroller}.scrollTop = 150")
            pg.wait_for_timeout(5000)   # several polls
            top = pg.evaluate(f"{scroller}.scrollTop")
            want(top == 150, f"{width}: the redraw keeps the scroll: {top}")
            pg.set_viewport_size({"width": width, "height": 844})
            pg.click("#wait-body [data-wbatch]")
            pg.wait_for_function("!document.querySelector('#wait-body [data-wok]')", timeout=10000)
            oks = {f"{p}/{i}": step(t, p, i).get("ok", {}).get("batch") for p, i in [("alpha", "p1"), ("alpha", "p2"), ("alpha", "p3"), ("beta", "b1"), ("beta", "b2")]}
            want(oks == {"alpha/p1": True, "alpha/p2": True, "alpha/p3": None, "beta/b1": True, "beta/b2": None}, f"{width}: the batch approved the in-repo plans only: {oks}")
            want("ok" not in step(t, "alpha", "p3"), f"{width}: the submit plan has no ok")
            pg.wait_for_timeout(3000)
            want(rows() == TOTAL - 3 == count(), f"{width}: after the batch, rows {rows()}, pill {count()}")
            want(pg.locator("#wait-body [data-wbatch]").count() == 0, f"{width}: no batch button for fewer than 2 plans")
            pg.click('#wait-body [data-witem="rev1"]')
            pg.wait_for_function("!document.querySelector('#wait-body [data-witem=\"rev1\"]')", timeout=5000)
            pg.wait_for_timeout(3000)
            left = (t / "code/alpha/plan/waiting.jsonl").read_text()
            want("rev1" not in left and "rep1" in left, f"{width}: Done removed the review's line only")
            want(rows() == TOTAL - 4 == count(), f"{width}: after Done, rows {rows()}, pill {count()}")
            pg.click('#wait-body button.wr[data-step="p3"]')
            pg.wait_for_selector('#tr-node [data-tr="ok"]', timeout=8000)
            want("ok" not in step(t, "alpha", "p3"), f"{width}: a one-at-a-time row opens its step and approves nothing")
            want(not errors, f"{width}: no JavaScript error: {errors}")
            pg.unroute_all(behavior="wait")   # a status poll still in add_question would read a response the close has dropped
            ctx.close()
        finally:
            srv.terminate()
            srv.wait(10)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the screenshots in this folder")
    a = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with sync_playwright() as p:
        br = p.chromium.launch()
        for width in (390, 1280):
            run(a.job, br, width, a.shots, want)
        br.close()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
