#!/usr/bin/env python3
"""The box "Message all sessions" on the Map at 390 px, with made-up sessions: it names who the text goes to, Cancel and an empty box send
nothing, a refused send keeps the text, a send posts exactly the typed text with a page token, and the line after it says who was reached.

    message_all_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile, time
from pathlib import Path
from playwright.sync_api import sync_playwright

TEXT = "The PC restarts at 9:00.\nSave your work."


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

    to = [f"Made-up session {i}" for i in range(1, 7)]
    api = {"to": to, "not": [{"title": "Twin", "why": "two open sessions share this title"}], "last": None}
    posts, refuse = [], [True]

    def say_all(route):
        if route.request.method == "GET":
            return route.fulfill(json=api)
        posts.append(json.loads(route.request.post_data))
        if refuse[0]:
            return route.fulfill(status=429, json={"ok": False, "why": "A message to every session went out a moment ago."})
        api["last"] = {"id": "x", "t": time.time(), "by": "page", "text": TEXT, "to": to, "not": [], "state": "sending", "sent": [], "failed": []}
        return route.fulfill(json={"ok": True, "id": "x", "to": to, "not": []})

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "config.toml").write_text("")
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
                pg.route("**/api/say-all", say_all)
                pg.goto(base, wait_until="load")
                vis = lambda s: pg.locator(s).is_visible()
                pg.click("#ma-go")
                pg.wait_for_selector("#ma-edit", state="visible")
                want(pg.inner_text("#ma-lbl") == "Goes to all 6 open sessions, busy or idle; can't reach 1", "the box says how many it reaches and cannot reach")
                want(not vis("#ma-to"), "the names are folded")
                pg.click("#ma-lbl")
                want(all(n in pg.inner_text("#ma-to") for n in [*to, "Twin"]), "one tap shows every name")
                pg.click("#ma-send")
                pg.wait_for_function("!document.querySelector('#ma-send').disabled")
                want(posts == [], "an empty box sends nothing")
                pg.fill("#ma-text", TEXT)
                pg.click("#ma-cancel")
                want(not vis("#ma-edit") and posts == [], "Cancel closes the box and sends nothing")
                pg.click("#ma-go")
                pg.wait_for_selector("#ma-edit", state="visible")
                pg.wait_for_timeout(3500)   # a turn of the page's own refresh
                want(pg.input_value("#ma-text") == TEXT, "the text survives Cancel and the page's refresh")
                want(pg.evaluate("document.documentElement.scrollWidth") <= 390, "nothing scrolls sideways")
                if a.shots:
                    pg.screenshot(path=str(Path(a.shots) / "message_all_open.png"))
                pg.click("#ma-send")
                pg.wait_for_function("!document.querySelector('#ma-send').disabled")
                want(vis("#ma-edit") and pg.input_value("#ma-text") == TEXT, "a refused send keeps the box and its text")
                refuse[0] = False
                pg.click("#ma-send")
                pg.wait_for_selector("#ma-edit", state="hidden")
                want(posts[-1]["message"] == TEXT and bool(posts[-1].get("token")), "the typed text is posted as it is, with a page token")
                want("Sending your message to 6 sessions" in pg.inner_text("#ma-last"), "the line says it is sending")
                api["last"].update(state="done", sent=to[:5], failed=[{"title": to[5], "why": "no answer"}])
                pg.wait_for_function("document.querySelector('#ma-last').textContent.includes('reached')", timeout=15000)
                line = pg.inner_text("#ma-last")
                want("reached 5 of 6 sessions" in line and f"{to[5]} (no answer)" in line, f"the line says who was not reached: {line}")
                if a.shots:
                    pg.screenshot(path=str(Path(a.shots) / "message_all_done.png"))
                api["last"].update(sent=[], failed=[{"title": n, "why": "blocked"} for n in to])
                pg.reload(wait_until="load")   # a finished send is asked again only each minute
                pg.wait_for_function("document.querySelector('#ma-last').textContent.includes('reached 0')", timeout=15000)
                line = pg.inner_text("#ma-last")
                want(line.endswith("reached 0 of 6 sessions: blocked"), f"one shared reason is said once: {line}")
                api["last"].update(sent=to[:3], failed=[{"title": to[3], "why": "blocked"}, {"title": to[4], "why": "no answer"}, {"title": to[5], "why": "blocked"}])
                pg.reload(wait_until="load")   # a finished send is asked again only each minute
                pg.wait_for_function("document.querySelector('#ma-last').textContent.includes('reached 3')", timeout=15000)
                line = pg.inner_text("#ma-last")
                want(line.endswith(f"reached 3 of 6 sessions. Not reached: {to[3]}, {to[5]} (blocked); {to[4]} (no answer)"), f"the unreached are grouped by reason: {line}")
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
