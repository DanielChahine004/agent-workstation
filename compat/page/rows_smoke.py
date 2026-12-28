#!/usr/bin/env python3
"""Tiles hold their places and long names keep rows whole, on a private dashboard with real `job agent` sessions on a stub model.

Map at 390 px: one of ten local sessions is killed and two `--once` runs end (one done, one failed); no tile changes place.
Sessions list at 320, 375 and 390 px: sessions of 1 to 6 words waiting on jobs named with 5 to 80 characters; nothing scrolls
sideways, the chat mark stays put, the state text keeps to 45% of the row and the name wraps at words.

    rows_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, re, subprocess, sys, tempfile, threading, time, urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path
from playwright.sync_api import sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parent))
from localparity_smoke import HELD, TILE, Model, call, claude, say  # noqa: E402

JOBS = ["chore", "tidy all rows", "sort the old receipts now",
        "copy every recipe card into the shared folder", "copy every recipe card and calendar entry into the shared folder for next summer"]
NAMES = ["Errands", "Garden plan", "Weekly shopping list", "Summer holiday photo album", "Kitchen shelf paint colour choice", "Old family recipe book index tidy"]

PLACES = """() => Object.fromEntries([...document.querySelectorAll('#map-nodes .mn')].filter((n) => n.querySelector('.mdesk')).map((n) => {
    const b = n.getBoundingClientRect(), m = document.getElementById('map-nodes').closest('svg').getBoundingClientRect(); return [n.querySelector('text.t1') ? [...n.querySelectorAll('text.t1')].map((t) => t.textContent).join(' ') : n.textContent,
    [Math.round(b.x - m.x), Math.round(b.y - m.y)]]; }))"""
# every row of the Sessions list: its widths, its mark, and the lines its name is drawn in
MEASURE = """() => [...document.querySelectorAll('#sess-map .sc')].map((r) => {
    const cs = getComputedStyle(r), w = r.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight);
    const box = (s) => r.querySelector(s).getBoundingClientRect(), sn = r.querySelector('.sn'), text = sn.textContent, lines = [];
    let top = null;
    for (let i = 0; i < text.length; i++) {
      const g = document.createRange(); g.setStart(sn.firstChild, i); g.setEnd(sn.firstChild, i + 1);
      const c = g.getBoundingClientRect(); if (!c.width) continue;
      if (top === null || c.top > top + 4) { lines.push(''); top = c.top; }
      lines[lines.length - 1] += text[i];
    }
    const whole = [...r.querySelectorAll('.sg > span:not(.sj)')].every((e) => e.scrollWidth <= e.clientWidth + 1
        && e.getBoundingClientRect().right <= r.getBoundingClientRect().right + 1 && e.getClientRects().length === 1
        && e.getBoundingClientRect().height < 1.8 * parseFloat(getComputedStyle(e).fontSize));
    return { name: text, state: r.querySelector('.sg').textContent, row: w, sg: box('.sg').width, sb: box('.sb').width, mark: [box('.aopen').left, box('.aopen').right], lines, whole };
})"""


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots")
    a = ap.parse_args()
    bad: list[str] = []
    assert [len(j) for j in (JOBS[0], JOBS[1], JOBS[2], JOBS[3], JOBS[4])] == [5, 13, 25, 45, 80], [len(j) for j in JOBS]

    def want(ok, what):
        print(("ok   " if ok else "FAIL ") + what)
        if not ok:
            bad.append(what)

    model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    model.daemon_threads = True
    threading.Thread(target=model.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        work, state, home = t / "code" / "demo", t / "state", t / "home" / ".claude"
        for d in (work, state, home):
            d.mkdir(parents=True)
        (t / "config.toml").write_text(f'state_dir = "{state}"\nproject_roots = ["{t}/code"]\n')
        bindir = t / "bin"
        bindir.mkdir()
        (bindir / "job").symlink_to(Path(a.job).resolve())
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(state), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), no_proxy="127.0.0.1",
                   PATH=f"{bindir}:{env['PATH']}", JOB_BACKEND="posix", JOB_DISK_WARN="0", JOB_DISK_FLOOR="0")
        local = state / "agents" / "local"
        procs, jobs, ids, agents = [], [], {}, {}

        def start(cmd, **kw):
            procs.append(subprocess.Popen(cmd, env=env, **kw))
            return procs[-1]

        def agent(name, script, *flags):
            task = f"Task of {name}."
            Model.scripts[task] = list(script)
            log = (t / f"{name}.log").open("w")
            p = agents[name] = start([a.job, "agent", *flags, "--endpoint", f"http://127.0.0.1:{model.server_port}/v1", "--model", "/srv/models/Qwen3-27B-Q4.gguf", "--name", name,
                                      "--cwd", str(work), task], stdout=log, stderr=log)
            reg = local / "sessions" / f"{p.pid}.json"
            until = time.time() + 30
            while not reg.exists():
                assert time.time() < until, f"{name} never started"
                time.sleep(0.1)
            ids[name] = json.loads(reg.read_text())["sessionId"]

        def claude_session(name, **kw):
            p = start(["sleep", "900"])
            ids[name] = f"00000000-0000-4000-8000-{len(ids):012d}"
            claude(home, work, ids[name], p.pid, name, **kw)

        def job(name):
            r = subprocess.run([a.job, "run", "--by", "Owner", "--why", "made-up run", "--step", "none", "--eta", "10m", "--name", name, "--mem", "16M", "--threads", "1", "--", "sleep", "900"],
                               env=env, cwd=work, capture_output=True, text=True, timeout=60)
            m = re.search(r"\d{4}-\d{6}-[0-9a-f]{4}", r.stdout + r.stderr)
            assert r.returncode == 0 and m, r.stdout + r.stderr
            jobs.append(m.group(0))
            return m.group(0)

        try:
            srv = start([a.job, "serve", "--port", "0"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")

            def listed():
                with urllib.request.urlopen(base + "/api/status", timeout=20) as r:
                    return {x["id"]: x for x in json.load(r)["agents"]}

            def until(what, ok, timeout=60):
                end = time.time() + timeout
                while not ok(listed()):
                    assert time.time() < end, f"never: {what}"
                    time.sleep(0.5)

            # ten local sessions (four working, six done; one of each to be killed) and two `--once` runs
            for i in range(4):
                agent(f"Work {i}", [call("Bash", {"command": f"sleep {910 + i}"})])
            for i in range(6):
                agent(f"Done {i}", [say("Done.")])
            agent("Once good", [HELD], "--once")
            agent("Once bad", ["HOLD BROKEN"], "--once")
            claude_session("C work", status="busy", since=20, step=("Bash", {"command": "pytest -q"}))
            claude_session("C done", status="idle", since=30)
            until("all listed", lambda s: all(v in s for v in ids.values()))
            until("the done ones idle", lambda s: all(s[ids[f"Done {i}"]]["status"] == "idle" for i in range(6)))

            errors: list[str] = []
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                ctx = br.new_context(viewport={"width": 390, "height": 3000}, device_scale_factor=2, color_scheme="dark", service_workers="block", has_touch=True, is_mobile=True)

                def opened(width=390):
                    pg = ctx.new_page()
                    pg.set_viewport_size({"width": width, "height": 3000})
                    pg.on("pageerror", lambda e: errors.append(str(e)))
                    pg.goto(base, wait_until="load")
                    pg.wait_for_function("(window.__lastStatus || {}).agents", timeout=30000)
                    pg.wait_for_timeout(2500)
                    return pg

                def shot(pg, stem):
                    if a.shots:
                        Path(a.shots).mkdir(parents=True, exist_ok=True)
                        pg.screenshot(path=str(Path(a.shots) / f"{stem}.png"))

                pg = opened()
                before = pg.evaluate(PLACES)
                shot(pg, "still_before")
                want(len(before) == 14, f"all fourteen sessions have a tile: {sorted(before)}")

                def settled(what, names, word):
                    pg.wait_for_function("([tile, names, word]) => names.every((n) => ((new Function('return ' + tile)())(n) || {}).words === word)",
                                         arg=[TILE, names, word], timeout=30000)
                    pg.wait_for_timeout(2500)
                    after = pg.evaluate(PLACES)
                    moved = {n: (before[n], after.get(n)) for n in before if after.get(n) != before[n]}
                    want(not moved, f"{what}: no tile changes place: {len(moved)} moved {moved}")

                for name, what in (("Work 1", "a working session killed"), ("Done 1", "a finished session killed")):
                    agents[name].kill()
                    agents[name].wait(10)
                    settled(what, [name], "Stopped")
                Model.release.set()
                for n, code in (("Once good", True), ("Once bad", False)):
                    assert (agents[n].wait(30) == 0) == code, (t / f"{n}.log").read_text()
                settled("a --once run that ends", ["Once good"], "Finished")
                settled("a --once run that fails", ["Once bad"], "Stopped")
                shot(pg, "still_after")
                pg.close()

                # long names: every session name waits on one of the jobs
                jid = [job(n) for n in JOBS]
                for i, name in enumerate(NAMES):
                    for k, j in enumerate(jid):
                        claude_session(f"{name} {chr(65 + k)}{chr(65 + k)}{chr(65 + k)}", status="busy", since=20, step=("Bash", {"command": f"job wait {j}"}))
                for k in (3, 4):
                    agent(f"Local calendar tidy run {chr(65 + k)}{chr(65 + k)}{chr(65 + k)}", [call("Bash", {"command": f"job wait {jid[k]}"})])
                waiting = [n for n in ids if n.endswith(("AAA", "BBB", "CCC", "DDD", "EEE"))]
                until("they wait", lambda s: all(ids[n] in s and (s[ids[n]].get("waiting_job") or s[ids[n]].get("waits_on")) for n in waiting), 90)
                for width in (320, 375, 390):
                    pg = opened(width)
                    pg.locator(".mpill", has_text="Sessions").click()
                    pg.wait_for_timeout(1500)
                    rows = [r for r in pg.evaluate(MEASURE)]
                    wait = [r for r in rows if r["name"] in waiting]
                    at = f"{width} px"
                    want(len(wait) == len(waiting) == 32, f"{at}: every waiting session has a row: {len(wait)}")
                    want(all(r["state"].startswith("Waiting on ") and re.search(r" · (<1|\d+) (min|h|d)$", r["state"]) for r in wait), f"{at}: each says what it waits on and the age: {[r['state'] for r in wait][:3]}")
                    want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth"), f"{at}: nothing scrolls sideways")
                    want(len({tuple(r["mark"]) for r in rows}) == 1 and rows[0]["mark"][1] <= width, f"{at}: the mark never moves and is inside the screen: {sorted({tuple(r['mark']) for r in rows})[:4]}")
                    over = [(r["name"], r["sg"], r["row"]) for r in rows if r["sg"] > 0.45 * r["row"] + 0.5]
                    want(not over, f"{at}: the state text gets at most 45% of the row: {over[:3]}")
                    small = [(r["name"], r["sb"], r["row"]) for r in rows if r["sb"] < 0.5 * r["row"] - 0.5]
                    want(not small, f"{at}: the name keeps at least half the row: {small[:3]}")
                    want(all(r["whole"] for r in wait), f"{at}: 'Waiting on' and the age are whole: {[r['name'] for r in wait if not r['whole']][:3]}")
                    broken = [(r["name"], r["lines"]) for r in rows for ln in r["lines"] if not set(ln.split()) <= set(r["name"].split())]
                    want(not broken, f"{at}: a name wraps at words only: {broken[:3]}")
                    short = [(r["name"], r["lines"]) for r in rows for ln in r["lines"] if len(ln.strip()) < 3 and ln.strip() not in r["name"].split()]
                    want(not short, f"{at}: no line of a name is a scrap: {short[:3]}")
                    pg.set_viewport_size({"width": width, "height": 844})
                    pg.locator("#sess-search-in").fill("calendar")
                    pg.wait_for_timeout(500)
                    shot(pg, f"long_{width}")
                    pg.locator("#sess-search-in").fill("")
                    pg.evaluate("localStorage.removeItem('map-sessions')")
                    pg.close()
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            Model.release.set()
            for q in procs:
                if q.poll() is None:
                    q.terminate()
            for q in procs:
                q.wait(10)
            for j in jobs:
                subprocess.run([a.job, "stop", j], env=env, capture_output=True, timeout=60)
            model.shutdown()
            if bad:
                for f in t.glob("Once*.log"):
                    print(f.name, f.read_text()[-500:])
    print(f"rows_smoke: {len(bad)} failed")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
