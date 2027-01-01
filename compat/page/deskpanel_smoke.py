#!/usr/bin/env python3
"""The side panel of a session beside the page (a window of 720 px or more), and the same sheet on a phone. Made-up status.

At 1440x900 and 720x700, for a finished session with a 60-character name (and one that also carries question and compaction badges):
the "Open in Claude" button lies inside the panel with its label whole; a wheel or a touch drag over the page scrolls the page while
the panel is open; over the panel (its body, its header, a panel too short to scroll) it never moves the page; a poll's redraw keeps
both positions; Esc and the X close it and the page stays where it was. At 390x844 and 320x700: the header fits, and neither a wheel
nor a drag moves the page behind the open sheet.

    deskpanel_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path
from urllib.parse import urlsplit
from playwright.sync_api import sync_playwright

LONG = "Windows Session Manager and workstation coordination of runs"   # 60 characters
# the button's margin hangs 6 px into the card's padding, so a header that fits reads 6 px wider than its box
BADGED, SHORT, MID = "Badged " + LONG[7:], "Quiet one", "Middling name of a session"
WIDE_LABEL = "a made up project label"
assert len(LONG) == len(BADGED) == 60
UUID = "00000000-0000-4000-8000-{:012d}"

FITS = """() => { const sh = document.getElementById('sh'), a1 = sh.querySelector('details.agent.sh-pick .a1'), b = a1.querySelector('.aopen'),
  pill = b.querySelector('.aoi'), l = b.querySelector('.aol'), s = sh.getBoundingClientRect(), p = pill.getBoundingClientRect(),
  n = a1.querySelector('.aname').getBoundingClientRect(), shown = getComputedStyle(l).display !== 'none';
  return { panel: [s.left, s.right], pill: [p.left, p.right], shown, cut: shown && (l.scrollWidth > l.clientWidth || pill.scrollWidth > pill.clientWidth + 1),
    crowded: (() => { const e = a1.querySelector('.aname'), j = a1.querySelector('.aproj').getBoundingClientRect().width; return e.scrollWidth > e.clientWidth && j > 1; })(),
  state: (() => { const g = a1.querySelector('.aago'); return g && g.scrollWidth > g.clientWidth; })(), text: l.textContent, over: a1.scrollWidth - a1.clientWidth, name: n.width }; }"""
POS = "() => [Math.round(scrollY), Math.round(document.getElementById('sh-body').scrollTop)]"


def made_up(body: dict) -> dict:
    """The server's answer with made-up sessions: enough of them, and enough text, that the page and one panel can scroll."""
    now = body["t"]

    def agent(i, name, **kw):
        proj = f"made_up_{i % 5}"
        return {"id": UUID.format(i), "name": name, "cwd": "/made/up/" + proj, "host": "pc", "entrypoint": "cli", "pid": i, "started": now - 3600,
                "status": "busy", "status_t": now, "status_since": 5, "projects": [{"name": proj, "label": proj}], "project_label": proj,
                "summary": "made-up work", "jobs": [], "models": {}, "asks": [], "recent": [], "edits": {}, "helpers": [], **kw}
    done = dict(status="idle", status_since=480, open_url="https://claude.ai/code/made-up", asked="please do the made-up thing")
    text = "\n\n".join(f"Made-up paragraph {i} of the last answer." for i in range(60))
    body["agents"] = [agent(1, LONG, last_text=text, **done), agent(2, BADGED, open_questions=12, compactions=[now - i for i in range(13)], **done),
                      agent(3, SHORT, **done), agent(40, MID, project_label=WIDE_LABEL, **done)] + [agent(i, f"Filler session {i}") for i in range(4, 40)]
    body["jobs"] = []
    for k in ("agents_ver", "static", "static_same", "slow_ver", "slow_keys"):
        body.pop(k, None)
    return body


def main() -> int:
    """Start a scratch dashboard and walk the panel at two wide and two phone sizes."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save a screenshot of each size in this folder")
    a = ap.parse_args()
    bad: list[str] = []

    def want(ok: bool, what: str) -> None:
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t), JOB_DISK_WARN="0", JOB_DISK_FLOOR="0")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")

            def status(route):
                u = urlsplit(route.request.url)
                r = route.fetch(url=f"{u.scheme}://{u.netloc}{u.path}", headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})   # no query: the full answer every poll
                route.fulfill(response=r, body=json.dumps(made_up(r.json())))

            with sync_playwright() as p:
                br = p.chromium.launch()
                for w, h in ((1440, 900), (720, 700), (390, 844), (320, 700)):
                    walk(br, base, status, w, h, want, a.shots)
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    return 1 if bad else 0


def walk(br, base, status, w, h, want, shots) -> None:
    """One window size: open each session's panel from the Map, then measure and scroll."""
    wide, errors = w >= 720, []
    ctx = br.new_context(viewport={"width": w, "height": h}, has_touch=True, service_workers="block", color_scheme="dark")
    pg = ctx.new_page()
    cdp = ctx.new_cdp_session(pg)
    pg.on("pageerror", lambda e: errors.append(str(e)))
    pg.route("**/api/status*", status)
    pg.goto(base, wait_until="load")
    pg.wait_for_selector(f'#sec-map .mn[aria-label*="{SHORT}"]', timeout=20000)
    pg.wait_for_timeout(1500)

    def open_panel(name):
        node = pg.locator(f'#sec-map .mn[aria-label*="{name}"]').first
        node.evaluate("(e) => e.scrollIntoView({block: 'center'})")
        node.click()
        pg.wait_for_selector("#sh.on details.agent.sh-pick", timeout=8000)
        pg.wait_for_timeout(700)   # the slide

    def pos():
        return pg.evaluate(POS)

    def wheel(x, y, dy):
        pg.mouse.move(x, y)
        pg.mouse.wheel(0, dy)
        pg.wait_for_timeout(500)

    def drag(x, y, dy):   # a finger moving up by dy: scrolls down
        def touch(kind, at):   # real touch events: Input.synthesizeScrollGesture moves nothing in headless Chromium
            cdp.send("Input.dispatchTouchEvent", {"type": kind, "touchPoints": [] if kind == "touchEnd" else [{"x": x, "y": at}]})
        touch("touchStart", y)
        for i in range(1, 11):
            touch("touchMove", y - dy * i / 10)
        pg.wait_for_timeout(200)
        touch("touchMove", y - dy)   # the finger rests before it lifts: no fling running on under the next step
        touch("touchEnd", 0)
        pg.wait_for_timeout(500)

    def close(how):
        pg.keyboard.press("Escape") if how == "Esc" else pg.click("#sh-x")
        pg.wait_for_selector("#sh", state="hidden", timeout=8000)

    for name in (LONG, BADGED, MID):
        open_panel(name)
        f = pg.evaluate(FITS)
        want(f["panel"][0] <= f["pill"][0] and f["pill"][1] <= min(f["panel"][1], w) and f["over"] <= 6, f"{w}: {name[:6]}: the button is inside the panel, the header not wider than it: {f}")
        want(not f["cut"] and f["text"] == "Open in Claude" and f["name"] >= 30, f"{w}: {name[:6]}: the label is whole and the name still shows: {f}")
        want(not f["crowded"], f"{w}: {name[:6]}: the name is not cut while the project label still takes room: {f}")
        if name == LONG:
            want(not f["state"] or w < 390, f"{w}: {name[:6]}: with room for them the state words are whole: {f}")
        if shots and name == LONG:
            pg.screenshot(path=str(Path(shots) / f"deskpanel_{w}.png"))
        close("X")

    open_panel(LONG)
    pg.evaluate("() => scrollTo(0, 300)")
    room = pg.evaluate("() => [document.documentElement.scrollHeight - innerHeight, document.getElementById('sh-body').scrollHeight - document.getElementById('sh-body').clientHeight]")
    want(room[0] > 900 and room[1] > 600, f"{w}: the page and the panel have room to scroll: {room}")
    start = pos()
    if wide:
        px, sx = (w - 420) // 2, w - 200
        wheel(px, h // 2, 250)
        got = pos()
        want(got[0] > start[0] and got[1] == start[1], f"{w}: a wheel over the page scrolls the page with the panel open: {start} -> {got}")
        before = got
        drag(px, h * 3 // 4, 200)
        got = pos()
        want(got[0] > before[0] and got[1] == before[1], f"{w}: a touch drag over the page scrolls it: {before} -> {got}")
        before = got
        wheel(sx, h // 2, 300)
        got = pos()
        want(got[0] == before[0] and got[1] > before[1], f"{w}: a wheel over the panel scrolls the panel only: {before} -> {got}")
        before = got
        drag(sx, h * 3 // 4, 200)
        got = pos()
        want(got[0] == before[0] and got[1] > before[1], f"{w}: a touch drag over the panel scrolls the panel only: {before} -> {got}")
        before = got
        wheel(sx, 20, 300)
        drag(sx, 30, -200)
        want(pos() == before, f"{w}: wheel and drag on the panel's header move nothing: {before} -> {pos()}")
        wheel(sx, h // 2, 20000)
        before = pos()
        wheel(sx, h // 2, 400)
        drag(sx, h * 3 // 4, 300)
        want(pos() == before, f"{w}: at the panel's end, more of the same does not move the page: {before} -> {pos()}")
    else:
        wheel(w // 2, 40, 300)   # above the sheet: the dimmed page
        drag(w // 2, 90, 60)
        want(pos() == start, f"{w}: the page behind the open sheet does not scroll: {start} -> {pos()}")
        wheel(w // 2, h // 2, 300)
        got = pos()
        want(got[0] == start[0] and got[1] > start[1], f"{w}: the sheet itself scrolls: {start} -> {got}")
    before = pos()
    pg.wait_for_timeout(5000)   # two polls and their redraws
    want(pos() == before, f"{w}: the redraw keeps the page's and the panel's positions: {before} -> {pos()}")
    close("Esc")
    want(pos()[0] == before[0], f"{w}: closing leaves the page where it was: {before[0]} -> {pos()[0]}")

    open_panel(SHORT)   # nothing in it to scroll
    y = pos()[0]
    if wide:
        wheel(w - 200, h // 2, 300 if y < 600 else -300)
        drag(w - 200, h // 2, 150 if y < 600 else -150)
        want(pos()[0] == y, f"{w}: a panel too short to scroll does not move the page: {y} -> {pos()[0]}")
    close("X")
    want(not errors, f"{w}: no JavaScript error: {errors}")
    ctx.close()


if __name__ == "__main__":
    sys.exit(main())
