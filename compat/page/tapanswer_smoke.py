#!/usr/bin/env python3
"""Page smoke of "Answer by tap", at 390 px: a held Claude question shows its options as buttons (a recommended one as a chip), a
pick in progress survives redraws, nothing scrolls sideways, a tap (and a Send) reaches the waiting request with the whole label,
the card then says so, "Show it there now" ends a hold; no JavaScript error. Test data only.

    tapanswer_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]   (FILE: before and after the tap, side by side in one picture)
"""
import argparse, base64, json, os, subprocess, sys, tempfile, threading, time, urllib.request
from pathlib import Path
from playwright.sync_api import sync_playwright

ONE = [{"question": "The tap-answer branch passes its tests. Merge it into main now?", "header": "Merge", "multiSelect": False, "options": [
    {"label": "Merge now (Recommended)", "description": "Main gets the change today; the full check runs after."},
    {"label": "Wait for the full check", "description": "Runs the whole suite first, about 40 minutes."},
    {"label": "Keep the branch open", "description": "No merge yet; two more changes are coming."}]}]
TWO = [{"question": "Which folders?", "header": "Folders", "multiSelect": True, "options": [{"label": "runs/old"}, {"label": "scratch"}]},
       {"question": "When?", "header": "Time", "multiSelect": False, "options": [{"label": "Now"}, {"label": "Tonight"}]}]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the before and after picture here")
    a = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "state" / "connector").mkdir(parents=True)
        (t / "state" / "connector" / "tapq.json").write_text(json.dumps({"on": True, "by": "smoke", "t": time.time()}))
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "none.toml"), HOME=str(t / "home"), no_proxy="127.0.0.1")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            replies = {}

            def hook(key, sid, questions):
                """The question hook: its request stays open until the dashboard answers it."""
                body = json.dumps({"session_id": sid, "tool_use_id": "toolu_" + key, "questions": questions}).encode()
                req = urllib.request.Request(base + "/api/voice-question/ask", data=body, headers={"Content-Type": "application/json"})

                def go():
                    with urllib.request.urlopen(req, timeout=120) as r:
                        replies[key] = json.load(r)
                th = threading.Thread(target=go, daemon=True)
                th.start()
                return th

            errors = []
            shots = []
            with sync_playwright() as p:
                br = p.chromium.launch()
                pg = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2).new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
                one = hook("one", "aaaaaaaa-0000-0000-0000-000000000001", ONE)
                pg.goto(base, wait_until="load")
                pg.locator('.mpill[data-sh="q"]').click(timeout=20000)
                pg.wait_for_function("document.querySelectorAll('#qs .q').length === 1", timeout=30000)

                def card(text):
                    return pg.locator("#qs .q").filter(has_text=text)

                def sideways():
                    return pg.evaluate("[...document.querySelectorAll('#qs .q, #qs .q *, #sh-body')].every((e) => e.getBoundingClientRect().right <= innerWidth + 0.5) && document.documentElement.scrollWidth <= innerWidth")

                m = card("Merge it into main")
                want(m.locator("button.qopt b").all_inner_texts() == ["Merge now recommended", "Wait for the full check", "Keep the branch open"], f"a button for each option, the recommended one chipped: {m.locator('button.qopt b').all_inner_texts()}")
                want(m.locator(".qrec").count() == 1 and m.locator(".qsend").count() == 0, "one chip; one single-choice question has no Send")
                until = pg.evaluate("fetch('/api/status').then((r) => r.json()).then((s) => new Date(s.questions.open[0].voice_until * 1000).toLocaleTimeString([], {hour: '2-digit', minute: '2-digit'}))")
                want(f"Held here until {until}" in m.inner_text() and "Show it there now" in m.inner_text(), f"the card names the hold's end {until}")

                hook("two", "bbbbbbbb-0000-0000-0000-000000000002", TWO)
                pg.wait_for_function("document.querySelectorAll('#qs .q').length === 2", timeout=30000)
                two = card("Which folders?")
                two.locator(".qopt", has_text="runs/old").click()
                want(two.locator(".qsend").is_disabled(), "Send waits for every answer")
                pg.wait_for_timeout(3500)   # several polls
                want(two.locator('.qopt[aria-pressed="true"]').count() == 1, "a pick in progress survives the polls")
                want(sideways(), "390 px: nothing scrolls sideways")
                if a.shot:
                    shots.append(m.screenshot())
                two.locator(".qrel").click()
                pg.wait_for_function("document.querySelectorAll('#qs .q').length === 1", timeout=30000)
                want(replies.get("two") == {"state": "off"}, f"Show it there now ends the hold: {replies.get('two')}")

                m.locator(".qopt", has_text="Merge now").click()
                pg.wait_for_function("document.getElementById('qs').innerText.includes('Answered: Merge now, sent to the session')", timeout=10000)
                one.join(10)
                got = replies.get("one") or {}
                want(got.get("answers") == {ONE[0]["question"]: "Merge now (Recommended)"}, f"the hook gets the whole label: {got}")
                want("through the dashboard page" in got.get("additionalContext", ""), "with where it came from")
                pg.wait_for_function("document.getElementById('qs').innerText.includes('Answered on this page at')", timeout=10000)
                want(card("Merge it into main").locator("button").count() == 0, "no buttons left")
                want(sideways(), "390 px after the tap: nothing scrolls sideways")
                if a.shot:
                    shots.append(card("Merge it into main").screenshot())
                    img = "".join(f"<h3>{n}</h3><img style='width:366px;display:block' src='data:image/png;base64,{base64.b64encode(s).decode()}'>" for n, s in zip(("BEFORE THE TAP", "AFTER THE TAP"), shots))
                    sheet = br.new_context(viewport={"width": 390, "height": 100}, device_scale_factor=2).new_page()
                    sheet.set_content(f"<body style='margin:12px;font-family:sans-serif;background:#f3f4f8;color:#555'>{img}</body>")
                    sheet.screenshot(path=a.shot, full_page=True)
                br.close()
            want(not errors, f"no JavaScript error: {errors}")
        finally:
            srv.terminate()
            srv.wait(10)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
