#!/usr/bin/env python3
"""The pills above the Map stay on one row (the user, 18 and 25 Dec 2026): every pill at once with long texts, at 320 to 430 px,
with the Sessions pill off and on ("Back to map"), also after the polls' redraws; nothing scrolls sideways; a tap on Sessions
neither moves nor resizes the other pills; a shortened pill keeps its full words as its accessible name. The made-up pills are
put into the status and bug-ledger answers by this script.

    pillrow_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile, time
from pathlib import Path
from typing import Callable
from playwright.sync_api import Browser, Route, sync_playwright

PILLS = ["q", "wait", "bp", "away", "held", "sess"]
ROW = """() => { const r = document.getElementById('mappills'), box = r.getBoundingClientRect();
  return { h: box.height, right: box.right, doc: document.documentElement.scrollWidth, view: document.documentElement.clientWidth,
    pills: [...r.children].map((e) => { const b = e.getBoundingClientRect(), a = getComputedStyle(e, '::after');
      return { k: e.id === 'sesspill' ? 'sess' : e.dataset.sh, top: e.offsetTop, left: b.left, w: b.width, r: b.right, h: b.height,
        hit: b.height - parseFloat(getComputedStyle(e).borderTopWidth) * 2 - parseFloat(a.top) - parseFloat(a.bottom),
        hitw: b.width - parseFloat(getComputedStyle(e).borderLeftWidth) * 2 - parseFloat(a.left) - parseFloat(a.right),
        text: e.innerText, name: e.getAttribute('aria-label') || e.innerText, clip: [...e.querySelectorAll('*')].some((c) => c.getBoundingClientRect().left < b.left - 0.5 || c.getBoundingClientRect().right > b.right + 0.5) }; }) }; }"""
NAMES = {"q": "3 questions waiting for you", "wait": "14 waiting on you", "bp": "Bugs · 12 open · 3 need you · 2 new",
         "away": "Away until Sun 27 Dec 09:00", "held": "3 held jobs · 1 blocked"}


def status(route: Route) -> None:
    """Answer /api/status with the made-up content that makes every pill show."""
    r = route.fetch(headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})
    body = r.json()
    now = body["t"]
    body["questions"] = {"open": [{"id": "q1", "session": "s1", "agent": "Gamma manager", "open_url": None, "t": now,
                                   "questions": [{"question": f"Made-up question {i}?", "header": "", "options": []} for i in range(3)]}]}
    body["plan_docs"] = [{"name": "alpha", "label": "Alpha", "tree_steps": [], "wait_items": [
        {"id": f"w{i}", "kind": "review", "title": "Review a made-up draft", "url": "https://example.org/r", "reaches_others": False, "t": 1790000000 + i} for i in range(11)]}]
    # the server's one list, as it would hold these
    body["waiting"] = [{"kind": "question", "id": f"q1#{i}", "project": "", "text": f"Made-up question {i}?", "agent": "Gamma manager"} for i in range(3)] + [
        {"kind": "wait_item", "id": w["id"], "project": "alpha", "project_label": "Alpha", "text": w["title"], "act": w["kind"], "url": w["url"], "reaches_others": False, "t": w["t"]}
        for w in body["plan_docs"][0]["wait_items"]]
    body["upstream"] = {"news": [{"id": f"n{i}", "t": now, "text": "made-up update"} for i in range(2)]}
    body["away"] = {"on": True, "return": "2026-12-27 09:00", "passed": False, "bad": False, "log": []}
    # held jobs are part of the finished list, which the server leaves out when the page already has it (static_same)
    body["jobs"] = [] if body.get("static_same") else [{"id": f"h{i}", "state": "held", "name": "made-up run", "why": "a made-up run", "cmd": ["true"], "cwd": "/made/up", "created": now,
                     "dead_dep": "h9" if i == 0 else None} for i in range(3)]
    body["agents"] = [{"id": "00000000-0000-4000-8000-0000000000a1", "name": "Alpha session", "cwd": "/made/up/alpha", "host": "pc", "entrypoint": "cli",
                       "pid": 123, "started": now - 3600, "status_t": now, "model": "claude-opus-4", "ctx": 50000, "ctx_limit": 200000, "state": "working",
                       "activity": {}, "jobs": [], "summary": "made-up work", "closed": False, "project": "alpha", "last_t": now - 5}]
    route.fulfill(response=r, body=json.dumps(body))


def bugs(route: Route) -> None:
    """Answer /api/bugs with a made-up ledger of 12 open bugs, 3 waiting on the user."""
    entries = [{"id": f"B{i}", "title": "A made-up bug", "component": "made-up", "stage": "ready", "waiting_on": "user" if i < 3 else "us",
                "updated": "2026-12-20", "next_action": "say yes"} for i in range(12)]
    route.fulfill(status=200, content_type="application/json", body=json.dumps({"entries": entries}))


def run(br: Browser, base: str, width: int, shots: str | None, want: Callable[[bool, str], None]) -> None:
    """Check the pill row at one window width, before and after a tap on Sessions."""
    ctx = br.new_context(viewport={"width": width, "height": 800}, device_scale_factor=2, color_scheme="dark", service_workers="block")
    pg = ctx.new_page()
    errors = []
    pg.on("pageerror", lambda e: errors.append(str(e)))
    pg.route("**/api/status*", status)
    pg.route("**/api/bugs*", bugs)
    pg.goto(base, wait_until="load")
    pg.wait_for_function("document.querySelectorAll('#mappills > *').length === 6 && /Bugs/.test(document.getElementById('mappills').innerText)", timeout=15000)
    pg.evaluate("document.fonts.ready")

    def check(state: str) -> dict:
        """Measure the row after a redraw and check it; return the measurements."""
        pg.wait_for_timeout(2500)   # past a poll's redraw
        m = pg.evaluate(ROW)
        p = m["pills"]
        at = f"{width} px, Sessions {state}"
        texts = " | ".join(x["text"] for x in p)
        want([x["k"] for x in p] == PILLS, f"{at}: all six pills")
        tops = sorted({x["top"] for x in p})
        want(len(tops) == 1, f"{at}: one row (tops {tops}): {texts}")
        over = max(x["r"] for x in p) - m["right"]
        want(over <= 0.5 and m["doc"] <= m["view"], f"{at}: nothing sideways (past the row {over:.1f} px, page {m['doc']}/{m['view']})")
        want(all(x["hit"] >= 43.9 for x in p), f"{at}: hit areas 44 px tall: {[round(x['hit']) for x in p]}")
        want(all(x["hitw"] >= 43.9 and not x["clip"] for x in p), f"{at}: hit areas 44 px wide, no text past its pill: {[round(x['hitw']) for x in p]}")
        names = {x["k"]: x["name"] for x in p}
        full = dict(NAMES, sess="Back to map" if state == "on" else "Sessions")
        want(names == full, f"{at}: full words as names: {names}")
        if shots and width == 390:
            box = pg.locator("#mappills").bounding_box()
            file = "pillrow_390_sessions.png" if state == "off" else "pillrow_390_back.png"
            pg.screenshot(path=str(Path(shots) / file), clip={"x": 0, "y": 0, "width": width, "height": box["y"] + box["height"] + 90})
        return m

    off = check("off")
    pg.click("#sesspill")
    on = check("on")
    rest = lambda m: [(x["k"], x["text"], round(x["left"], 1), round(x["w"], 1)) for x in m["pills"] if x["k"] != "sess"]
    want(off["h"] == on["h"], f"{width} px: the tap keeps the row's height ({off['h']} -> {on['h']})")
    want(rest(off) == rest(on), f"{width} px: the tap leaves the other pills: {rest(off)} -> {rest(on)}")
    pg.click("#sesspill")
    again = check("off")
    want(rest(again) == rest(off), f"{width} px: a second tap, the same row")
    want(not errors, f"{width} px: no JavaScript error: {errors}")
    pg.unroute_all(behavior="wait")   # a poll still in the handler would read a response the close has dropped
    ctx.close()


def main() -> None:
    """Start a scratch dashboard server and check every width."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the two 390 px pictures in this folder")
    a = ap.parse_args()
    bad = []

    def want(ok: bool, what: str) -> None:
        """Print one check's outcome and keep the failures."""
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "code").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t))
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                for width in (320, 360, 375, 390, 430):
                    run(br, base, width, a.shots, want)
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    print("pillrow_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
