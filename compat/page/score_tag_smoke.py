#!/usr/bin/env python3
"""Page smoke of the "scoring" tag: a run started with `job run --score` shows the tag beside its title, at 390 px, on the
live (waiting), held and finished job cards; a job without the flag shows none.

    score_tag_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]

Starts `job serve --port 0` on the synthetic fixture state (never port 8765) with its job records marked `"score": true` or not.
Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, shutil, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the 390 px screenshot here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="score_tag_smoke_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    state = fx / "state"
    scored, plain = {}, {}   # card kind -> job id
    for f in sorted((state / "jobs").glob("*.json")):
        rec = json.loads(f.read_text())
        kind = {"waiting": "live", "held": "held", "done": "ended", "failed": "ended", "stopped": "ended"}.get(rec["state"])
        if kind is None:
            continue
        if kind not in scored:
            scored[kind] = rec["id"]
            f.write_text(json.dumps(dict(rec, score=True)))
        else:
            plain.setdefault(kind, rec["id"])
    assert set(scored) == {"live", "held", "ended"}, f"the fixture lacks a kind of job: {scored}"
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(state), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    errors, rep = [], {}
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 844})
            def open_at(anchor):
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
                pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
                pg.goto(f"http://127.0.0.1:{port}/#{anchor}", wait_until="load")
                return pg
            # the text of every "scoring" tag under each place a title is drawn
            tags = "(sel) => [...document.querySelectorAll(sel)].map((e) => [...e.querySelectorAll('.scoretag')].map((t) => t.textContent))"
            pg = open_at(f"job-{scored['live']}")   # the job's sheet on the Map: the live and held cards
            pg.wait_for_selector(f"#job-{scored['live']}", state="visible", timeout=10000)
            pg.wait_for_selector(".arow.held", state="attached", timeout=10000)
            live = lambda part: pg.evaluate(tags, f"#job-{scored['live']} {part}")
            rep["live_closed"] = live(".jp1")
            rep["live_open"] = live(".jhead")
            rep["held"] = pg.evaluate(tags, f'.arow.held[data-hid="{scored["held"]}"] .atop')
            if a.shot:
                pg.screenshot(path=a.shot)
            pg = open_at("storage")   # the Machine tab: the finished jobs
            pg.wait_for_selector("#recent .arow", state="attached", timeout=10000)
            rep["ended"] = [t for t in pg.evaluate(tags, "#recent .arow .atop") if t]
            if a.shot:
                pg.screenshot(path=a.shot.replace(".png", "_ended.png"))
            br.close()
    finally:
        srv.terminate()
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)
    one = [["scoring"]]
    # one tag per title of a scoring job (the live card's closed and open titles, the held row, the finished row), none on the other finished rows
    bad = [k for k in ("live_closed", "live_open", "held", "ended") if rep[k] != one]
    print(json.dumps(dict(rep, js_errors=errors), indent=1))
    if bad or errors:
        sys.exit(f"score_tag_smoke: FAILED {bad} {errors}")
    print("score_tag_smoke: ok")


if __name__ == "__main__":
    main()
