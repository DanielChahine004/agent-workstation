#!/usr/bin/env python3
"""Page smoke of the "last changed" times on the Activity tab: a project card and its session heading count every edit, so an edit of the
decision tree or of the `Now:` line alone makes an old project recent.

    ages_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]

Starts `job serve --port 0` on the synthetic fixture state (never port 8765). Runs under a Python with playwright (see run_smoke.sh).
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
OLD = time.time() - 3 * 86400


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the 390 px screenshot here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="ages_smoke_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    code = fx / "home/Code"
    step = {"id": "r", "parent": None, "state": "kept", "short": "Does it work?", "title": "It", "result": "yes"}
    docs = {}
    for i, name in enumerate(("treeproj", "nowproj")):   # both three days old
        (code / name / "plan").mkdir(parents=True)
        docs[name] = code / name / "correspondence.md"
        docs[name].write_text(f"# {name}\n\n## Made-up session {i}\n<!-- session: 00000000-0000-4000-8000-0000000000e{i} -->\nNow: a made-up line.\n")
        os.utime(docs[name], (OLD, OLD))
    tree = code / "treeproj/plan/tree.jsonl"
    tree.write_text(json.dumps(step) + "\n")
    os.utime(tree, (OLD, OLD))
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(fx / "state"), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    errors, rep = [], {}
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 844}).new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
            pg.goto(f"http://127.0.0.1:{port}/#activity", wait_until="load")
            card = lambda n: pg.locator(f'[data-doc="{n}"]')
            for n in docs:
                card(n).locator(".plhead").click(timeout=20000)
            times = lambda: {n: [card(n).locator(".plchgd").inner_text(), card(n).locator("summary .pdage").first.inner_text()] for n in docs}
            pg.wait_for_timeout(1000)
            rep["before"] = times()
            tree.write_text(json.dumps(dict(step, result="yes, twice")) + "\n")
            docs["nowproj"].write_text(docs["nowproj"].read_text().replace("a made-up line", "another made-up line"))
            pg.wait_for_timeout(9000)
            rep["after"] = times()
            if a.shot:
                card("nowproj").scroll_into_view_if_needed()
                pg.screenshot(path=a.shot)
            br.close()
    finally:
        srv.terminate()
        srv.wait(timeout=10)
        shutil.rmtree(tmp, ignore_errors=True)
    print(json.dumps(dict(rep, js_errors=errors)))
    ok = not errors and all("d" in t and "just" not in t for v in rep["before"].values() for t in v) and all(t.startswith("just now") for v in rep["after"].values() for t in v)
    print("ages_smoke:", "ok" if ok else "FAILED: an edit of the tree or the Now line did not make its card and heading recent")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
