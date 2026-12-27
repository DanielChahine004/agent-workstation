#!/usr/bin/env python3
"""The Map's "N waiting on you" at 390 px, on made-up decision trees: it counts steps that ask something and plans not yet approved, its
list opens each step, a comment on a plan is stored and approves nothing, Back returns to the list with one row fewer, and the count
leaves the tab title's number alone.

    waiting_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path
from playwright.sync_api import sync_playwright

TEXT = "Use two images, not one."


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

    plan = lambda i, q, **k: dict({"id": i, "parent": "r", "state": "planned", "title": "A made-up plan", "short": q, "question": q, "plan": "Rerun it.", "decides": "The method."}, **k)
    trees = {
        "alpha": [{"id": "r", "parent": None, "state": "kept", "title": "Start", "short": "Start", "result": "ok"},
                  plan("p1", "Is one image enough?"), plan("p2", "Already approved?", ok={"at": "2026-12-01T10:00:00+11:00"}),
                  {"id": "w1", "parent": "r", "state": "open", "title": "Send it", "short": "Send the app?", "result": "built", "wait": "May it go out?", "options": ["Yes"]}],
        "beta": [{"id": "r", "parent": None, "state": "kept", "title": "Start", "short": "Start", "result": "ok"}, plan("b1", "Try a finer grid?")],
    }
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        for name, steps in trees.items():
            d = t / "code" / name
            (d / "plan").mkdir(parents=True)
            (d / "correspondence.md").write_text(f"# {name}\n\n## Work\nNow: made-up work.\n")
            (d / "plan" / "tree.jsonl").write_text("".join(json.dumps(s) + "\n" for s in steps))
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t))
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            errors = []
            with sync_playwright() as p:
                br = p.chromium.launch()
                pg = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2).new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.goto(base, wait_until="load")
                pill = '.mpill[data-sh="wait"]'
                pg.wait_for_selector(pill, timeout=15000)
                want(pg.inner_text(pill) == "3 waiting on you", f"the Map counts the question and the two open plans: {pg.inner_text(pill)}")
                want("(" not in pg.title(), f"the tab's number does not count them: {pg.title()}")
                pg.click(pill)
                rows = pg.locator("[data-wtree]")
                rows.first.wait_for(state="visible")
                said = [r.replace("\n", " ") for r in rows.all_inner_texts()]
                want(len(said) == 3 and any("Is one image enough?" in r and "decides: The method." in r for r in said) and any("Answer" in r for r in said), f"one row for each: {said}")
                want(pg.evaluate("document.documentElement.scrollWidth") <= 390, "nothing scrolls sideways")
                if a.shots:
                    pg.screenshot(path=str(Path(a.shots) / "waiting_list.png"))
                pg.click('[data-wtree="alpha"][data-step="p1"]')
                pg.wait_for_selector("#tr-ans", timeout=8000)
                pg.fill("#tr-ans", TEXT)
                pg.wait_for_timeout(6000)   # a refetch of the tree and several redraws
                want(pg.input_value("#tr-ans") == TEXT, "the typed comment survives the redraws")
                pg.click('#tr-node [data-tr="ans"]')
                pg.wait_for_function("document.getElementById('tr-node').innerText.includes('Your comment: ')", timeout=8000)
                step = next(s for s in map(json.loads, (t / "code/alpha/plan/tree.jsonl").read_text().splitlines()) if s["id"] == "p1")
                want(step["reply"]["text"] == TEXT and "ok" not in step, "the comment is on the step and approves nothing")
                want(pg.locator('#tr-node [data-tr="ok"]').is_visible(), "the plan can still be approved")
                want(pg.locator("#tr-err").is_hidden(), "the tree is still valid")
                pg.click("#tr-back")
                pg.wait_for_function("document.querySelectorAll('[data-wtree]').length === 2", timeout=15000)
                want(rows.first.is_visible(), "Back returns to the list, one row fewer")
                pg.click('[data-wtree="alpha"][data-step="w1"]')
                pg.wait_for_selector('#tr-node [data-tr="ans"][data-v="Yes"]', timeout=8000)
                want(True, "a question opens with its answers")
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
