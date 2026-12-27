#!/usr/bin/env python3
"""Answering where the question is listed, at 390 px: a two-question ask with "Other" in the "Open questions" sheet and on the
agent's card; the card's tap and what it says after a reload; typed text across redraws; a question whose hold ended, listed with
no options and one line saying where to answer; no sideways scroll; no JavaScript error. Made-up data.

    cardq_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile, threading, time
from pathlib import Path
from playwright.sync_api import sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from fixture_env import ONE, ask_question, session

TWO = [{"question": "Which version of the helper should be built?", "header": "Helper", "multiSelect": False, "options": [
           {"label": "Plain version (Recommended)", "description": "Small build, one short review round."},
           {"label": "Plain, shortcut first", "description": "Only a shortcut today; the helper is built later."},
           {"label": "Keep the hardened one", "description": "One to three more review rounds."}]},
       {"question": "May the three steps be marked open and built?", "header": "Tree steps", "multiSelect": False, "options": [
           {"label": "Yes, mark open and build (Recommended)", "description": "Sets the three steps to open."},
           {"label": "Only the first", "description": "The other two stay planned."},
           {"label": "Not yet", "description": "Nothing changes."}]}]
Q1, Q2 = TWO[0]["question"], TWO[1]["question"]
SID = {k: f"00000000-0000-4000-8000-0000000000{n}" for k, n in (("two", "d1"), ("one", "d2"), ("plain", "d3"), ("gone", "d4"), ("late", "d5"))}
NAMES = {"two": "Helper build", "one": "Figure work", "plain": "No typing", "gone": "Sent away", "late": "Too late"}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the screenshots in this folder")
    a = ap.parse_args()
    bad, errors, replies, procs = [], [], {}, []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)

        def serve(name, hold):
            """A server of its own on made-up sessions; the base address, and `ask(key, ...)` for the question hook."""
            root = t / name
            work, claude = root / "code" / "alpha", root / "home" / ".claude"
            work.mkdir(parents=True)
            claude.mkdir(parents=True)
            (root / "state" / "connector").mkdir(parents=True)
            (root / "state" / "connector" / "tapq.json").write_text(json.dumps({"on": True, "by": "smoke", "t": time.time()}))
            (root / "config.toml").write_text(f'state_dir = "{root}/state"\nproject_roots = ["{root}/code"]\n')
            env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
            env.update(JOBS_STATE=str(root / "state"), JOB_CONFIG=str(root / "config.toml"), HOME=str(root / "home"), no_proxy="127.0.0.1", JOB_TAP_HOLD=hold)

            def sess(key, questions):
                procs.append(subprocess.Popen(["sleep", "900"], env=env))
                session(claude, SID[key], procs[-1].pid, NAMES[key], work, "claude-desktop", "claude-opus-5-5", questions, since=60)
                return claude / "sessions" / f"{procs[-1].pid}.json"

            def ask(key, questions, other):
                def go():
                    if not other:
                        replies[key] = ask_question(base, SID[key], "toolu_" + SID[key], questions, timeout=600)
                        return
                    import urllib.request
                    body = json.dumps({"session_id": SID[key], "tool_use_id": "toolu_" + SID[key], "questions": questions, "other": True}).encode()
                    with urllib.request.urlopen(urllib.request.Request(base + "/api/voice-question/ask", data=body, headers={"Content-Type": "application/json"}), timeout=600) as r:
                        replies[key] = json.load(r)
                th = threading.Thread(target=go, daemon=True)
                th.start()
                return th

            def start():
                nonlocal base
                srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
                procs.append(srv)
                base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
                assert not base.endswith(":8765")
                return base

            base = None
            return sess, start, ask

        try:
            sess, start, ask = serve("held", "600s")
            registry = sess("two", TWO)
            sess("one", ONE)
            sess("plain", TWO)
            sess("gone", ONE)
            base = start()
            asks = {"two": ask("two", TWO, True), "one": ask("one", ONE, True), "plain": ask("plain", TWO, False), "gone": ask("gone", ONE, True)}

            with sync_playwright() as p:
                br = p.chromium.launch()
                ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, has_touch=True, is_mobile=True)
                pg = None

                def fresh(path):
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

                def narrow(what):
                    want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth && [...document.querySelectorAll('#sh-body *')].every((e) => !e.getClientRects().length || e.getBoundingClientRect().right <= innerWidth + 0.5)"), f"390 px, nothing scrolls sideways: {what}")

                def sheet_of(key):
                    return pg.locator("#qs .q").filter(has_text=NAMES[key])

                def check(what, fn):
                    """One state's checks; a missing control is a failure of its own, and the other states are still looked at."""
                    try:
                        fn()
                    except Exception as e:
                        shot(f"error-{what}")
                        want(False, f"{what}: {str(e).splitlines()[0]}")

                def two_in_sheet():
                    fresh("/#q-x")
                    pg.wait_for_function("document.querySelectorAll('#qs .q').length === 4", timeout=20000)
                    c = sheet_of("two")
                    want(c.locator("button.qopt").count() == 6 and c.locator("input[data-qi]").count() == 2 and c.locator(".qsend").count() == 1, f"two questions: 6 option buttons, a text box each, one Send: {c.locator('button.qopt').count()}, {c.locator('input[data-qi]').count()}, {c.locator('.qsend').count()}")
                    want(sheet_of("plain").locator("button.qopt").count() == 6 and sheet_of("plain").locator("input").count() == 0, "a hook that passes on no typed answer gets no text box")
                    c.locator(".qopt", has_text="Plain version").click()
                    want(c.locator(".qsend").is_disabled(), "Send waits for both answers")
                    c.locator("input[data-qi='1']").click()
                    pg.keyboard.type("only the first two", delay=20)
                    pg.wait_for_timeout(2500)
                    want(c.locator("input[data-qi='1']").input_value() == "only the first two" and c.locator('.qopt[aria-pressed="true"]').count() == 1, "the pick and the typed text survive the polls")
                    narrow("questions sheet")
                    shot("two-sheet")
                    c.locator(".qsend").click()
                    asks["two"].join(15)
                    got = (replies.get("two") or {}).get("answers")
                    want(got == {Q1: "Plain version (Recommended)", Q2: "only the first two"}, f"one Send answers both: {got}")

                def two_on_card():
                    fresh(f"/#agent-{SID['plain']}")
                    card = f"#agent-{SID['plain']}"
                    want(pg.locator(card + " summary button.qopt").count() == 6 and pg.locator(card + " summary .qsend").count() == 1, f"the card holds both questions and one Send: {pg.locator(card + ' summary button.qopt').count()}")
                    pg.locator(card + " .qopt", has_text="Keep the hardened one").click()
                    pg.wait_for_timeout(2500)
                    want(pg.locator(card + ' .qopt[aria-pressed="true"]').count() == 1, "a pick on the card survives the polls")
                    pg.locator(card + " .qopt", has_text="Not yet").click()
                    narrow("two-question card")
                    shot("two-card")
                    pg.locator(card + " summary .qsend").click()
                    asks["plain"].join(15)
                    got = (replies.get("plain") or {}).get("answers")
                    want(got == {Q1: "Keep the hardened one", Q2: "Not yet"}, f"the card's Send answers both: {got}")

                def one_on_card():
                    fresh(f"/#agent-{SID['one']}")
                    card = f"#agent-{SID['one']}"
                    said = text(card + " summary")
                    labels = pg.locator(card + " summary button.qopt b").all_inner_texts()
                    want(labels == ["Merge now recommended", "Wait for the full check", "Keep the branch open"], f"the card's options, the recommended one marked: {labels}")
                    want(ONE[0]["question"] in said and "Answer here within 24 hours" in said and "on the PC" not in said and "Held here until" not in said, f"the card says the question and how long it can be answered: {said!r}")
                    box = pg.locator(card + " summary input[data-qi]")
                    box.click()
                    pg.keyboard.type("half now ", delay=20)
                    # a change on the card while typing
                    reg = t / "held" / "home" / ".claude" / "sessions"
                    one = next(f for f in reg.glob("*.json") if SID["one"] in f.read_text())
                    one.write_text(one.read_text().replace(NAMES["one"], "Figure work two"))
                    pg.wait_for_timeout(5000)
                    pg.keyboard.type("half later", delay=20)
                    want(box.input_value() == "half now half later" and box.evaluate("(e) => e === document.activeElement"), f"typed text and the focus survive a redraw: {box.input_value()!r}")
                    want(pg.locator(card).get_attribute("open") is not None, "the card is still open")
                    box.fill("")
                    pg.locator(card + " summary .a1 .aname").click()   # leave the box: the card redraws again
                    pg.wait_for_timeout(2000)
                    narrow("one-question card")
                    shot("one-card")
                    pg.locator(card + " summary .qopt", has_text="Merge now").click()
                    asks["one"].join(15)
                    got = (replies.get("one") or {}).get("answers")
                    want(got == {ONE[0]["question"]: "Merge now (Recommended)"}, f"a tap on the card reaches the hook: {got}")
                    pg.wait_for_timeout(2500)
                    fresh(f"/#agent-{SID['one']}")
                    said = text(card + " summary")
                    want("Answered: Merge now; waiting for the agent" in said and pg.locator(card + " summary button.qopt").count() == 0, f"after a reload the server says it is answered: {said!r}")
                    narrow("answered card")
                    shot("one-card-answered")

                def released():
                    fresh("/#q-x")
                    sheet_of("gone").locator(".qrel").click()
                    asks["gone"].join(15)
                    pg.wait_for_timeout(2500)
                    fresh("/#q-x")
                    c = sheet_of("gone")
                    said = c.inner_text().replace("\n", " ")
                    want(c.locator("button, input, li").count() == 0 and "You sent it to the Claude app at" in said, f"after Show it there now: no options, one line: {said!r}")
                    fresh(f"/#agent-{SID['gone']}")
                    card = f"#agent-{SID['gone']}"
                    said = text(card + " summary")
                    want(pg.locator(card + " summary .qopt").count() == 0 and "Answer in the Claude app" in said and "on the PC" not in said, f"its card says to answer in the Claude app: {said!r}")
                    cut = pg.locator(card + " summary .aneed").evaluate("(e) => [e.scrollWidth, e.clientWidth]")
                    want(cut[0] <= cut[1], f"'Asked you a question' is whole beside where to answer (its width, the room): {cut}")
                    shot("unanswerable-card")

                check("two-sheet", two_in_sheet)
                check("two-card", two_on_card)
                check("one-card", one_on_card)
                check("released", released)

                # a request's hold ends, the hook posts again: the same card; then it stops posting and the ask lapses
                sess, start, ask = serve("lapse", "4s")
                sess("late", TWO)
                base = start()
                late = ask("late", TWO, True)

                def card_state(name):
                    """The sheet's one card for `late`, photographed; returns (its id, its whole text)."""
                    fresh("/#q-x")
                    c = sheet_of("late")
                    want(c.count() == 1 and c.locator("button.qopt").count() == 6 and "Answer here within 24 hours" in c.inner_text(), f"{name}: one card with its options")
                    c.locator(".qhold").scroll_into_view_if_needed()   # the photograph shows how long it can be answered
                    narrow(name)
                    shot(name)
                    return c.get_attribute("id"), c.locator(".q1").inner_text().split("\n")[0]

                seen = {}
                check("held", lambda: seen.update(held=card_state("holdlong-held")))
                late.join(30)
                first = replies.pop("late", {})
                want(first.get("state") == "held" and bool(first.get("ask")), f"the request's hold ends, the hook is told to post again: {first}")
                late = ask("late", TWO, True)
                check("renewed", lambda: seen.update(renewed=card_state("holdlong-renewed")))
                want(seen.get("held") == seen.get("renewed") and seen.get("held") is not None, f"the renewed request is the same card: {seen}")
                late.join(30)
                second = replies.pop("late", {})
                want(second == first, f"the second request's hold ends with the same ask: {second}")
                time.sleep(92)   # the server's 90 s grace: no further request

                def lapsed():
                    fresh("/#q-x")
                    c = sheet_of("late")
                    said = c.inner_text().replace("\n", " ")
                    want(c.locator("button, input, li").count() == 0 and Q1 in said and Q2 in said, f"a lapsed two-question ask lists no options: {said[:300]!r}")
                    line = c.locator(".qwhere")
                    want(line.count() == 1 and "The hold ended at" in line.inner_text() and "answer in the Claude app." in line.inner_text() and "PC" not in line.inner_text(), f"one line says where to answer and why: {line.all_inner_texts()}")
                    want(line.count() == 1 and line.evaluate("(e) => e.getBoundingClientRect().bottom < innerHeight"), "and it is on the first screen")
                    narrow("lapsed")
                    shot("two-lapsed")

                check("lapsed", lapsed)
                br.close()
            want(not errors, f"no JavaScript error: {errors}")
        finally:
            for pr in procs:
                pr.terminate()
            for pr in procs:
                pr.wait(10)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
