#!/usr/bin/env python3
"""What a person met in the first try-it-as-a-person round (27 Dec 2026), at 390 px on the standing test copy (compat/testcopy.py):
a held question is answered on the card, not "on the PC"; a tap shows at once as "waiting for the agent"; the sessions heading counts
its cards; a hold's end is never a passed time told as a future one; a waiting job names what it waits for, its state, and opens
it; a job not started says Queued; a held job says what Start and Queue do, what only the PC can do, and names the failed run.

    person_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR] [--dir FOLDER]
"""
import argparse
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

COPY = Path(__file__).resolve().parent.parent / "testcopy.py"
FIG = "00000000-0000-4000-8000-0000000000b2"
FAILED, BLOCKED, WAITING = "0101-100100-aaa2", "0101-100200-aaa3", "0101-100500-aaa6"
HELD, ON_HELD, ON_FAILED = "0101-100600-aaa7", "0101-100700-aaa8", "0101-100800-aaa9"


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
        jobs = fx / "state" / "jobs"
        waiting, held = (json.loads((jobs / f"{i}.json").read_text()) for i in (WAITING, BLOCKED))
        more = [dict(held, id=HELD, name="fixture-free", why="made-up free run", after=[]),
                dict(waiting, id=ON_HELD, name="fixture-onheld", why="made-up run on a held one", after=[HELD]),
                dict(waiting, id=ON_FAILED, name="fixture-onfailed", why="made-up run on a failed one", after=[FAILED])]
        for rec in more:
            (jobs / f"{rec['id']}.json").write_text(json.dumps(rec))

        def status():
            with urllib.request.urlopen(base + "/api/status") as r:
                return json.load(r)

        deadline = time.monotonic() + 30
        while not ({HELD, ON_HELD, ON_FAILED} <= {j["id"] for j in status()["jobs"]} and status()["questions"]["open"]):
            assert time.monotonic() < deadline, "the made-up jobs or the question never showed"
            time.sleep(0.3)

        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, has_touch=True, is_mobile=True)
            pg = None

            def fresh(path="/", past_hold=False, later=0):
                nonlocal pg
                if pg:
                    pg.close()
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                if past_hold or later:   # the hold's end passed (a page that has not heard from the PC since), or is `later` seconds off
                    def passed(route):
                        v = route.fetch().json()
                        for q in v["questions"]["open"]:
                            q["voice_until"] = time.time() - 120 if past_hold else q["voice_until"] + later
                        route.fulfill(json=v)
                    pg.route("**/api/status*", passed)
                pg.goto(base + path, wait_until="load")
                pg.wait_for_selector(".mpill", timeout=20000)
                pg.wait_for_timeout(1200)

            def shot(name):
                if a.shots:
                    pg.screenshot(path=str(Path(a.shots) / f"{name}.png"))

            def text(sel):
                return " | ".join(pg.locator(sel).all_inner_texts()).replace("\n", " ")

            def sheet(hash_):
                pg.evaluate("(h) => { location.hash = h }", hash_)
                pg.wait_for_timeout(1200)

            def narrow(what):
                want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth && [...document.querySelectorAll('#sh-body *:not(.sweep i)')].every((e) => !e.getClientRects().length || e.getBoundingClientRect().right <= innerWidth + 0.5)"), f"390 px, nothing scrolls sideways: {what}")

            def tap(sel):
                if pg.locator(sel).count() and pg.locator(sel).first.is_visible():
                    pg.locator(sel).first.click()
                    pg.wait_for_timeout(1500)
                    return True
                want(False, f"there is something to tap: {sel}")
                return False

            card = f"#agent-{FIG}"
            # 3: the heading counts its cards
            fresh()
            head = text("#sg .sg-h")
            want(pg.locator("#sg .sgc").count() == 3 and head.lower() == "sessions ready to start · 2 · 1 failed", f"heading and its 3 cards agree: {head!r}")
            if a.shots:
                pg.locator("#sg .sg-h").scroll_into_view_if_needed()
                shot("3-sessions")

            # 1: the card holds the question itself
            sheet(f"#agent-{FIG}")
            shot("1-card")
            said = text(card + " summary")
            want("Answer on the PC" not in said and "Held here until" in said, f"the card: {said!r}")
            want(pg.locator(card + " summary button.qopt").count() == 3, f"its options are on the card: {pg.locator(card + ' summary button.qopt').count()}")
            narrow("agent card")
            # 5: the copy's question is held ten minutes, as live; a hold that ends another day names the day; one that ended says so
            entry = status()["questions"]["open"][0]
            want(abs(entry["voice_until"] - entry["t"] - 600) < 1, f"held ten minutes: {entry['voice_until'] - entry['t']} s")
            for later in (0, 30 * 86400):
                fresh("/#q-x", later=later)
                q = text("#qs .q")
                day, today = pg.evaluate("(t) => [new Date(t * 1000).toLocaleDateString([], {day: 'numeric', month: 'short'}), new Date(t * 1000).toDateString() === new Date().toDateString()]", entry["voice_until"] + later)
                want("Held here until" in q and (f" on {day}" in q) != today, f"the hold names its day only when it is not today ({day}): {q!r}")
                shot(f"5-question-held-{later}")
            fresh("/#q-x", past_hold=True)
            q = text("#qs .q")
            want("The hold ended at" in q and "Held here until" not in q and pg.locator("#qs .qopt").count() == 0, f"a passed hold is told as passed, with no buttons: {q!r}")
            shot("5-question-passed")

            # 7 and 6: the waiting job
            for jid, name, state, shown in [(WAITING, "fixture held", "which is held: blocked", f'#held [data-hid="{BLOCKED}"]'),
                                           (ON_HELD, "fixture free", "which is held: needs your OK", f'#held [data-hid="{HELD}"]'),
                                           (ON_FAILED, "fixture failed", "which failed", f'#recent [data-jrow="{FAILED}"]')]:
                fresh(f"/#job-{jid}")
                job = f"#job-{jid}"
                said = text(job)
                want(f"“{name}”, {state}" in said and "to finish" not in said, f"waits on {name}: {said[:200]!r}")
                want("QUEUED" in text(job + " .stats").upper() and "STARTED" not in text(job + " .stats").upper(), f"not started: {text(job + ' .stats')!r}")
                narrow(f"job {jid}")
                shot(f"6-waiting-{jid[-4:]}")
                pg.wait_for_timeout(2500)   # redraws
                want(pg.locator(job).is_visible(), "the open sheet survives the redraws")
                if tap(job + f' .hint a[data-jump]'):
                    target = pg.locator(shown)
                    pg.wait_for_timeout(1000)
                    want(target.count() == 1 and target.is_visible() and target.evaluate("(e) => { const r = e.getBoundingClientRect(); return r.top >= 0 && r.top < innerHeight; }"), f"the name opens {shown}, on screen")
                    shot(f"6-tapped-{jid[-4:]}")

            # 8: the held jobs
            fresh()
            tap('.mpill[data-sh="held"]')
            blocked, free = text(f'#held [data-hid="{BLOCKED}"]'), text(f'#held [data-hid="{HELD}"]')
            want("On the PC" in blocked and "No button on the phone does this" in blocked, f"the command is for the PC: {blocked!r}")
            want("neither Start nor Queue can run it" in blocked, f"what Start and Queue do on a blocked job: {blocked!r}")
            want("Start: runs it now." in free and "Queue: it starts by itself after an idle hour." in free, f"what Start and Queue do: {free!r}")
            narrow("held jobs")
            shot("8-held")
            if tap(f'#held [data-hid="{BLOCKED}"] [data-act="start"]'):
                body = text("#cf-body")
                want("made-up failed run" in body and "refuse" in body, f"Start's confirmation names the failed run: {body!r}")
                shot("8-confirm")

            # 2: a tap shows at once, and stays until the session has taken it
            fresh(f"/#agent-{FIG}")
            tap(card + " .qbadge")
            pg.locator("#qs .qopt").first.click()
            pg.wait_for_timeout(2000)
            shot("2-question-tapped")
            fresh(f"/#agent-{FIG}")
            said = text(card + " summary")
            shot("2-card-tapped")
            want("Answered: Merge now; waiting for the agent" in said, f"the card after the tap: {said!r}")
            whole = text(card)
            want("Asking you" not in whole and "Asked you a question" in whole, f"no line of the card says it is still asking: {whole!r}")
            want("question" not in said and "Asked you" not in said and pg.locator(card + ' [aria-label="Needs you"]').count() == 0, f"and it no longer needs you: {said!r}")
            want(status()["headline"]["needs_you"] == 0, f"nor does the headline: {status()['headline']}")
            narrow("answered card")
            pg.wait_for_timeout(9000)   # the stand-in takes the answer
            said = text(card + " summary")
            want("waiting for the agent" not in said and pg.locator(card + " .qbadge").count() == 0 and pg.locator(card + ' [aria-label="Needs you"]').count() == 0, f"once the session has moved: {said!r}")
            whole = text(card)
            want("Asking you" not in whole and "Asked you a question" in whole, f"nor once the session has taken it: {whole!r}")
            want(pg.locator(card).is_visible(), "the open sheet survives the redraws")
            br.close()
        want(not errors, f"no JavaScript error: {errors}")
    finally:
        srv.send_signal(signal.SIGTERM)
        srv.wait(60)
        tmp.cleanup()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
