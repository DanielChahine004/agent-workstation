#!/usr/bin/env python3
"""Getting a blocked job going from the phone, at 390 px on the standing test copy (compat/testcopy.py): a waiting job's sheet
shows the whole chain it waits on; a row or an "after" chip opens that job, held, failed or gone from the lists; a blocked held
job has buttons that work; every Start, Queue, Run again and blocked-job button says in words what came of it, also when the job
fails at once; the held jobs never say two things about the switch. The jobs that start are tiny real ones inside the copy.

    chain_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR] [--dir FOLDER]
"""
import argparse
import json
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

COPY = Path(__file__).resolve().parent.parent / "testcopy.py"
FAILED, BLOCKED, WAITING = "0101-100100-aaa2", "0101-100200-aaa3", "0101-100500-aaa6"
FLAKY, AFTER_FLAKY, BROKEN, AFTER_BROKEN, TWO = "0102-100000-bbb1", "0102-100100-bbb2", "0102-100200-bbb3", "0102-100300-bbb4", "0102-100400-bbb5"
BIG, BOOM, FREE, INDIRECT, DEEP_FAIL = "0103-100000-ccc1", "0103-100100-ccc2", "0103-100200-ccc3", "0103-100300-ccc4", "0103-100400-ccc5"
ROOT = "0103-100500-ccc6"
LINKS = [f"0104-1000{i:02d}-ddd{i}" for i in range(9)]   # LINKS[i] waits for LINKS[i + 1]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the screenshots in this folder")
    ap.add_argument("--dir", help="the folder to make for the copy (default: a temporary one)")
    a = ap.parse_args()
    bad, errors = [], []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    tmp = tempfile.TemporaryDirectory()
    fx = Path(a.dir) if a.dir else Path(tmp.name) / "copy"
    srv = subprocess.Popen([sys.executable, str(COPY), "0", str(fx), "--job", a.job], stdout=subprocess.PIPE, text=True)
    try:
        line = srv.stdout.readline()
        assert "http://127.0.0.1:" in line, line
        base = "http://127.0.0.1:" + line.split("http://127.0.0.1:")[1].split()[0]
        assert not base.endswith(":8765")
        state = fx / "state"

        def record(jid):
            return json.loads((state / "jobs" / f"{jid}.json").read_text())

        def add(like, jid, name, **over):
            rec = dict(record(like), id=jid, name=name, why=name.replace("-", " "), log=str(state / "logs" / f"{jid}.log"), **over)
            (state / "jobs" / f"{jid}.json").write_text(json.dumps(rec))
            env = state / "env" / f"{like}.json"
            if rec["state"] == "held":
                (state / "env" / f"{jid}.json").write_text(env.read_text())

        add(AFTER_FLAKY, BIG, "made-up-too-big", after=[], mem_limit="100000G")
        add(AFTER_FLAKY, BOOM, "made-up-boom", after=[], cmd="echo made-up fault: bad grid; exit 4")
        add(AFTER_FLAKY, FREE, "made-up-free", after=[])
        add(AFTER_FLAKY, INDIRECT, "made-up-behind-blocked", after=[AFTER_BROKEN])
        add(BROKEN, ROOT, "made-up-root")
        add(BROKEN, DEEP_FAIL, "made-up-failed-behind-failed", after=[ROOT])
        # the broken run fails once, then succeeds: the way out after a rerun that failed at once
        broken = record(BROKEN)
        broken["cmd"] = f"test -e {fx}/fixed || {{ touch {fx}/fixed; echo made-up fault: no input file; exit 3; }}"
        (state / "jobs" / f"{BROKEN}.json").write_text(json.dumps(broken))
        for i, jid in enumerate(LINKS):
            add(AFTER_FLAKY, jid, f"made-up-link-{i}", after=LINKS[i + 1:i + 2])

        def status():
            with urllib.request.urlopen(base + "/api/status") as r:
                return json.load(r)

        def job(jid):
            return next((j for j in status()["jobs"] if j["id"] == jid), None)

        deadline = time.monotonic() + 30
        while not (job(LINKS[0]) and job(BOOM) and job(TWO)):
            assert time.monotonic() < deadline, "the made-up jobs never showed"
            time.sleep(0.3)

        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, has_touch=True, is_mobile=True)
            pg = None

            def fresh(path="/"):
                nonlocal pg
                if pg:
                    pg.close()
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.goto(base + path, wait_until="load")
                pg.wait_for_selector(".mpill", timeout=20000)
                pg.wait_for_timeout(1500)

            def shot(name):
                if a.shots:
                    pg.screenshot(path=str(Path(a.shots) / f"{name}.png"))

            def text(sel):
                return " | ".join(pg.locator(sel).all_inner_texts()).replace("\n", " ")

            def rows(sel):
                return [" ".join(x.replace("\u203a", "").split()) for x in pg.locator(sel + " .dchain > *").all_inner_texts()]

            def narrow(what):
                want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth && [...document.querySelectorAll('#sh *')].every((e) => !e.getClientRects().length || e.getBoundingClientRect().right <= innerWidth + 0.5)"), f"390 px, nothing scrolls sideways: {what}")

            def tap(sel):
                try:
                    pg.locator(sel).first.click(timeout=4000)
                except Exception as e:
                    want(False, f"there is something to tap: {sel} ({str(e).splitlines()[0]})")
                    return False
                pg.wait_for_timeout(1200)
                return True

            def until(sel, words, what, seconds=30):
                end = time.monotonic() + seconds
                said = ""
                while time.monotonic() < end:
                    said = text(sel)
                    if words in said:
                        break
                    pg.wait_for_timeout(500)
                want(words in said, f"{what}: {said[:240]!r}")

            def title(sel="#job1 .aname"):
                return text(sel).lower()

            # the chain of three on the waiting job
            fresh(f"/#job-{WAITING}")
            shot("chain_built_1_waiting")
            got = rows(f"#job-{WAITING}")
            want(got == ["This job waiting", "waits for", "fixture held held, needs your OK", "waits for", "fixture failed failed, exit 1"], f"the chain of three: {got}")
            narrow("chain")
            pg.wait_for_timeout(2500)
            want(rows(f"#job-{WAITING}") == got, "the rows survive the redraws")
            # a row opens the held job, with buttons that work and none that cannot
            if tap(f'#job-{WAITING} .dcrow[data-jobgo="{BLOCKED}"]'):
                ctl = text("#job1 .ctl button")
                want(ctl == "Run the failed job again, then this | Run without it | Cancel…", f"the blocked job's buttons: {ctl!r}")
                want("job repoint" not in text("#job1"), "no typed command")
                said = text("#job1 .hdead")
                want(said == "waits for a run that failed: made-up failed run", f"the blocked line: {said!r}")
                chip = text("#job1 button.hdep")
                want(chip == "after fixture failed", f"the chip names the job as titles do: {chip!r}")
                want(rows("#job1")[-1] == "fixture failed failed, exit 1", f"its own chain: {rows('#job1')}")
                narrow("blocked held job")
                shot("chain_built_2_blocked")
                # a row on to the failed one: exit, log tail, Run again
                if tap(f'#job1 .dcrow[data-jobgo="{FAILED}"]'):
                    said = text("#job1")
                    want("exit 1" in said and "made-up log" in said and pg.locator('#job1 [data-act="again"]').count() == 1, f"the failed job's sheet: {said[:200]!r}")
                    narrow("failed job")
                    shot("chain_built_3_failed")

            # two awaited jobs: one row each, and a run that ended days ago still has its row and sheet
            fresh(f"/#job-{TWO}")
            got = rows(f"#job-{TWO}")
            want(got == ["This job waiting", "waits for", "made up after flaky held, needs your OK", "waits for", "made up flaky failed, exit 1",
                         "made up after broken held, needs your OK", "waits for", "made up broken failed, exit 3"], f"two awaited jobs: {got}")
            want(pg.locator(f"#job-{TWO} .dcrow").evaluate_all("(es) => es.map((e) => e.style.marginLeft)") == ["0px", "0px", "14px", "0px", "14px"], "what each waits for is set in under it")
            narrow("two awaited")
            shot("chain_built_4_two")
            want(job(FLAKY) is None, "the old failed run is not among the listed jobs")
            if tap(f'#job-{TWO} .dcrow[data-jobgo="{FLAKY}"]'):
                want("made-up flaky" in text("#job1 .awhy") or "made up flaky" in title(), f"its sheet opens: {text('#job1')[:120]!r}")

            # the cap
            fresh(f"/#job-{LINKS[0]}")
            more = text("#job1 .dcmore")
            want(pg.locator("#job1 .dcrow").count() == 7 and more == "2 more", f"six levels down, then the rest counted: {pg.locator('#job1 .dcrow').count()} rows, {more!r}")

            # the "after" chip opens that job
            fresh()
            tap('.mpill[data-sh="held"]')
            if tap(f'#held [data-hid="{BLOCKED}"] button.hdep'):
                want("fixture failed" in title(), f"the chip opens the job it names: {title()!r}")

            # a job held behind a blocked held job is sent to that one
            fresh(f"/#job-{INDIRECT}")
            ctl = text("#job1 .ctl button")
            want(ctl == "Open “made up after broken” | Cancel…", f"behind a blocked job: {ctl!r}")

            # the switch is off: no words that say a queued job starts by itself
            fresh()
            tap('.mpill[data-sh="held"]')
            free = f'#held [data-hid="{FREE}"]'
            said = text(free + " .hfix")
            want("only once the switch above is on" in said and "it starts by itself" not in said, f"Queue with the switch off: {said!r}")
            want("held jobs only start when you press Start" in text("#auto-line"), f"the switch's line: {text('#auto-line')!r}")
            if tap(free + ' [data-act="hold-ok"]'):
                until("#sh-said", "nothing starts by itself while the switch is off", "Queue says what came of it")
                until(free + " .hchips", "queued; the switch is off", "its chip too")
                shot("chain_built_5_queued")

            # refused: said, with the cause
            if tap(f'#held [data-hid="{BIG}"] [data-act="start"]') and tap("#cf-yes"):
                until("#sh-said", "Refused:", "a refused Start says the cause")
                want("memory" in text("#sh-said").lower() or "--mem" in text("#sh-said") or "GB" in text("#sh-said"), f"and which: {text('#sh-said')!r}")
                narrow("refused")
                shot("chain_built_6_refused")

            # fails at once: said with the exit and the first line, though the job has left the held list
            if tap(f'#held [data-hid="{BOOM}"] [data-act="start"]') and tap("#cf-yes"):
                until("#sh-said", "Failed, exit 4: made-up fault: bad grid", "a job that fails at once is said")
                want(pg.locator(f'#held [data-hid="{BOOM}"]').count() == 0, "it has left the held list")
                pg.wait_for_timeout(2500)
                want("Failed, exit 4" in text("#sh-said"), "the words survive the redraws")
                narrow("failed at once")
                shot("chain_built_7_failed_at_once")
                if tap(f'#sh-said [data-said="{BOOM}"] [data-jobgo]'):
                    want("exit 4" in text("#job1"), f"Open goes to the failed job: {text('#job1')[:120]!r}")

            # Run again on a failed job
            fresh(f"/#job-{FAILED}")
            if tap('#job1 [data-act="again"]'):
                until("#sh-said", "A new held copy was made; it has not started", "Run again says what came of it")
                shot("chain_built_8_again")
                if tap("#sh-said [data-jobgo]"):
                    # the copy comes with a later status poll: the sheet fills then
                    pg.locator('#job1 [data-act="start"]').first.wait_for(state="attached", timeout=15000)
                    want(pg.locator('#job1 [data-act="start"]').count() == 1, f"the copy's sheet has Start: {text('#job1')[:160]!r}")

            # run the failed job again, then this: it works
            fresh(f"/#job-{AFTER_FLAKY}")
            if tap('#job1 [data-act="rerun"]'):
                body = text("#cf-body")
                want("made up flaky" in body and "made up after flaky" in body, f"the confirmation names both: {body!r}")
                shot("chain_built_9_confirm")
                tap("#cf-yes")
                until("#sh-said", "Started, and it has finished", "both ran")
                end = time.monotonic() + 20
                while job(AFTER_FLAKY)["state"] != "done" and time.monotonic() < end:
                    time.sleep(0.5)
                rec = record(AFTER_FLAKY)
                new = [record(d) for d in rec["after"]]
                want(rec["state"] == "done" and [r["again_of"] for r in new] == [FLAKY] and new[0]["state"] == "done", f"the records: {rec['state']}, waited for {rec['after']}")
                shot("chain_built_10_ran")

            # the rerun fails at once
            fresh(f"/#job-{AFTER_BROKEN}")
            if tap('#job1 [data-act="rerun"]') and tap("#cf-yes"):
                until("#sh-said", "exit 3: made-up fault: no input file", "a rerun that fails at once is said")
                until("#sh-said", "Not run: the job before it failed", "and that this job did not run")
                narrow("rerun failed")
                shot("chain_built_11_rerun_failed")
                # not stranded: the skipped job's sheet has the act again, and this time the rerun succeeds
                if tap(f'#sh-said [data-said="{AFTER_BROKEN}"] [data-jobgo]') and tap('#job1 [data-act="rerun"]'):
                    shot("chain_built_12_skipped")
                    tap("#cf-yes")
                    end = time.monotonic() + 30
                    copy = None
                    while time.monotonic() < end and not (copy and copy["state"] == "done"):
                        copy = next((j for j in status()["jobs"] if j.get("again_of") == AFTER_BROKEN), None)
                        time.sleep(0.5)
                    want(copy is not None and copy["state"] == "done", f"the skipped job ran as a new copy: {copy and copy['state']}")

            # run without it
            fresh(f"/#job-{BLOCKED}")
            if tap('#job1 [data-act="without"]'):
                body = text("#cf-body")
                want("fixture failed" in body and "fixture held" in body and "will start now" in body, f"the confirmation names both: {body!r}")
                tap("#cf-no")
                want(record(BLOCKED)["state"] == "held" and record(BLOCKED)["after"] == [FAILED], "Cancel changes nothing")
                tap('#job1 [data-act="without"]')
                tap("#cf-yes")
                until("#sh-said", "Started, and it has finished", "it ran without the failed run")
                want(record(BLOCKED)["after"] == [], f"waits for nothing: {record(BLOCKED)['after']}")
                tap("#sh-x")
                want(text("#sh-said") == "", "closing the sheet clears the words")

            br.close()

        def post(path):
            req = urllib.request.Request(base + path, method="POST", headers={"X-Requested-By": "jobs-dashboard"})
            try:
                with urllib.request.urlopen(req) as r:
                    return r.status, r.read().decode()
            except urllib.error.HTTPError as e:
                return e.code, e.read().decode()

        # refusals of the two routes: a rerun whose own input failed is refused before any copy is made
        add(FREE, "0105-100000-eee1", "made-up-after-deep", after=[DEEP_FAIL])
        jobs_before = len(list((state / "jobs").glob("*.json")))
        code, body = post("/api/rerun-dep/0105-100000-eee1")
        want(code == 409 and "run that one again first" in body and len(list((state / "jobs").glob("*.json"))) == jobs_before, f"rerun behind a failed run: {code} {body!r}")
        for path in (f"/api/rerun-dep/{FREE}", f"/api/without-dep/{FREE}"):
            code, body = post(path)
            want(code == 409 and "waits for no run" in body, f"{path}: {code} {body!r}")
        want(not errors, f"no JavaScript error: {errors}")
    finally:
        srv.send_signal(signal.SIGTERM)
        srv.wait(60)
        tmp.cleanup()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
