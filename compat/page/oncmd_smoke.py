#!/usr/bin/env python3
"""An `--on` job shows the command as given (spec plan/specs/oncmd.md): at 390 px the job's Details hold the words after `--`
and a closed fold "What the tool ran on MACHINE" with the generated script; an opened fold stays open across the poll redraw;
a record without the words says the script is in the log. `job show` and `job ls --json` print the same command and name.

    oncmd_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]

Starts `job serve --port 0` on the synthetic fixture state (never port 8765) with two made-up cluster jobs.
"""
import argparse, json, os, shutil, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
WORDS = "-e engine env 'PYTHONPATH=$JOB_CODE/code' python '$JOB_CODE/tools/cluster_check.py' --out '$JOB_CODE/results/check.json'"
SCRIPT = "ssh -o BatchMode=yes bigbox 'set -e; " + "export GENERATED=1; mkdir -p \"$HOME/work/demo/.job\"; " * 120 + "exit 0'"
NO_WORDS = "ran on bigbox (generated script in the log)"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save oncmd_390.png and oncmd_390_open.png here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="oncmd_smoke_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    jobs = fx / "state" / "jobs"
    base = next(r for r in (json.loads(f.read_text()) for f in sorted(jobs.glob("*.json"))) if r["state"] == "waiting")
    new, old = "1201-090000-0c01", "1201-090000-0c02"
    on = dict(base, on="bigbox", cmd=SCRIPT, name="-e engine", name_set=True, why="Short demo run on the cluster", score=False, cwd="/work/demo")
    (jobs / f"{new}.json").write_text(json.dumps(dict(on, id=new, run_cmd=WORDS)))
    (jobs / f"{old}.json").write_text(json.dumps(dict(on, id=old)))
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(fx / "state"), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    bad, errors = [], []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    def cli(*args):
        return json.loads(subprocess.run([a.job, *args], env=env, check=True, capture_output=True, text=True).stdout)

    srv = None
    try:
        show = cli("show", new)
        want((show["cmd"], show["name"]) == (WORDS, "cluster_check.py"), f"job show: {show['name']!r} {show['cmd'][:80]!r}")
        want(cli("show", old)["cmd"] == NO_WORDS, "job show of a record without the words")
        row = next(r for r in cli("ls", "--json") if r["id"] == new)
        want((row["cmd"], row["name"]) == (WORDS, "cluster_check.py"), f"job ls --json: {row['name']!r} {row['cmd'][:80]!r}")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2)
            for jid, words, name in ((new, WORDS, "cluster"), (old, NO_WORDS, "engine")):
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.goto(f"http://127.0.0.1:{port}/#job-{jid}", wait_until="load")
                card = f"#job-{jid}"
                pg.wait_for_selector(f"{card} .jname", state="visible", timeout=20000)
                title = pg.inner_text(f"{card} .jname")
                pg.click(f"{card} details[data-id] > summary")
                shown = pg.inner_text(f"{card} details[data-id] > pre:not(.log)")
                fold = f"{card} details.onscript"
                if not pg.query_selector(fold):
                    want(False, f"{jid}: no fold for the script; Details show {shown[:80]!r}")
                    continue
                want(shown.split("\n\n")[0] == words, f"{jid}: Details show {shown[:100]!r}")
                want(name in title, f"{jid}: title {title!r}")
                label = pg.inner_text(f"{fold} > summary")
                want(label == "What the tool ran on bigbox", f"{jid}: fold label {label!r}")
                want(not pg.is_visible(f"{fold} > pre"), f"{jid}: fold closed")
                mark = pg.eval_on_selector(f"{fold} > summary", "e => getComputedStyle(e, '::before').content")
                want(mark == '"\u25b8"', f"{jid}: the closed fold's arrow points right ({mark})")
                pg.eval_on_selector(f"{fold} > summary", "e => e.scrollIntoView({block: 'center'})")
                if a.shots and jid == new:
                    pg.screenshot(path=str(Path(a.shots) / "oncmd_390.png"))
                pg.click(f"{fold} > summary")
                want(pg.inner_text(f"{fold} > pre").strip() == SCRIPT, f"{jid}: the fold holds the script")
                # a changed record makes the poll redraw the cards: the opened fold must still be open
                pg.evaluate("s => { window.was = document.querySelector(s); }", fold)
                rec = jobs / f"{jid}.json"
                rec.write_text(json.dumps(dict(json.loads(rec.read_text()), why="Short demo run on the cluster, redrawn")))
                pg.wait_for_function("() => !window.was.isConnected", timeout=30000)
                want(pg.is_visible(f"{fold} > pre"), f"{jid}: fold still open after a redraw")
                width = pg.evaluate("[document.documentElement.scrollWidth, document.getElementById('job-" + jid + "').scrollWidth, innerWidth]")
                want(width[0] <= width[2] and width[1] <= width[2], f"{jid}: no sideways scroll {width}")
                if a.shots and jid == new:
                    pg.eval_on_selector(f"{fold} > summary", "e => e.scrollIntoView({block: 'center'})")
                    pg.screenshot(path=str(Path(a.shots) / "oncmd_390_open.png"))
                pg.close()
            br.close()
    finally:
        if srv:
            srv.terminate()
            srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)
    want(not errors, f"no JavaScript error: {errors}")
    print("oncmd_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
