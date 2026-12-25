#!/usr/bin/env python3
"""The live state on a phone (the user, 25 Dec 2026: "the timing thing gets staggered in the top corner"): at 375 and 390 px
nothing hangs below the top bar when the data is old, paused or the server does not answer; the dot alone shows it, in its own
place; a tap on the dot shows the words inside the window, updated in place across polls, gone on a tap elsewhere; the words are
the dot's accessible name. At 1280 px the words stay inline.

    live_dot_smoke.py --job JOB [--shots DIR] [--page FILE]

--page serves FILE as the page in place of the one built into JOB (to run the check on another version of web/index.html).
"""
import argparse, json, os, subprocess, sys, tempfile, time
from pathlib import Path
from typing import Callable
from playwright.sync_api import Browser, Page, Route, sync_playwright

# what shows below the top bar: elements of the bar that take room on screen (not the 1 px text kept for screen readers)
BAR = """() => { const top = document.querySelector('header.top'), edge = top.getBoundingClientRect().bottom,
    live = document.getElementById('live'), text = document.getElementById('livetext');
  const shown = (e) => { const b = e.getBoundingClientRect(), s = getComputedStyle(e);
    return s.visibility !== 'hidden' && b.width > 1.5 && b.height > 1.5; };
  const box = (e) => { const b = e.getBoundingClientRect(); return [b.left, b.top, b.width, b.height].map((v) => Math.round(v * 10) / 10); };
  return { edge, kind: live.className, text: text.textContent, textShown: shown(text), textBox: box(text), liveBox: box(live),
    below: [...top.querySelectorAll('*')].filter((e) => shown(e) && e.getBoundingClientRect().bottom > edge + 0.5)
      .map((e) => (e.id || e.className) + ' to ' + Math.round(e.getBoundingClientRect().bottom) + ' of ' + Math.round(edge)),
    row: [...document.querySelectorAll('header.top .tab'), live].filter(shown).map(box),
    doc: document.documentElement.scrollWidth, view: document.documentElement.clientWidth }; }"""
# the dot's button and its popover
DOT = """() => { const b = document.getElementById('livebtn'), p = document.getElementById('livepop');
  if (!b || !p) return null;
  const r = b.getBoundingClientRect(), o = p.getBoundingClientRect(), pts = [[1, 1], [r.width - 1, 1], [1, r.height - 1], [r.width - 1, r.height - 1]];
  return { w: r.width, h: r.height, hit: pts.every(([x, y]) => document.elementFromPoint(r.left + x, r.top + y) === b),
    name: b.getAttribute('aria-label'), title: b.title, role: document.getElementById('live').getAttribute('role'),
    open: !p.hidden && o.width > 1, words: p.textContent, pop: [o.left, o.right, o.top, o.bottom] }; }"""
KIND = {"fresh": "", "stale": "stale", "paused": "stale", "down": "down"}


PAGE: str | None = None   # --page: the page file served in place of the binary's own


def show(br: Browser, base: str, width: int, state: str, errors: list[str]) -> Page:
    """Open the page with its live state held at `state`."""
    pg = br.new_context(viewport={"width": width, "height": 800}, device_scale_factor=2, color_scheme="dark",
                        service_workers="block").new_page()
    pg.on("pageerror", lambda e: errors.append(str(e)))
    if PAGE is not None:
        html = Path(PAGE).read_text()
        pg.route(base + "/", lambda route: route.fulfill(status=200, content_type="text/html; charset=utf-8", body=html))
    if state == "down":
        pg.route("**/api/status*", lambda route: route.abort())
    elif state == "stale":
        old = time.time() - 10   # over the local page's 8 s limit; the age then grows each second

        def status(route: Route) -> None:
            r = route.fetch()
            body = r.json()
            body["t"] = old
            body["history"] = []
            route.fulfill(response=r, body=json.dumps(body))

        pg.route("**/api/status*", status)
    pg.goto(base, wait_until="load")
    want_text = {"fresh": "/^Live/", "stale": "/ old$/", "paused": "/^Live/", "down": "/^Not answering$/"}[state]
    pg.wait_for_function(f"{want_text}.test(document.getElementById('livetext').textContent)", timeout=15000)
    if state == "paused":
        pg.evaluate("Object.defineProperty(document, 'hidden', {get: () => true}); document.dispatchEvent(new Event('visibilitychange'))")
        pg.wait_for_function("document.getElementById('livetext').textContent === 'Paused'", timeout=5000)
    pg.evaluate("document.fonts.ready")
    pg.wait_for_timeout(300)
    return pg


def bar_shot(pg: Page, path: Path, width: int) -> None:
    """Save the top bar with a little of what is under it."""
    edge = pg.evaluate("document.querySelector('header.top').getBoundingClientRect().bottom")
    pg.screenshot(path=str(path), clip={"x": 0, "y": 0, "width": width, "height": edge + 48})


def phone(br: Browser, base: str, width: int, shots: str | None, want: Callable[[bool, str], None]) -> None:
    """Every state at one phone width."""
    rows = {}
    for state in KIND:
        errors: list[str] = []
        pg = show(br, base, width, state, errors)
        at = f"{width} px, {state}"
        m = pg.evaluate(BAR)
        rows[state] = m["row"]
        want(m["kind"] == ("live " + KIND[state]).strip() or (state == "fresh" and m["kind"] == "live fresh"), f"{at}: dot class ({m['kind']!r})")
        want(not m["below"], f"{at}: nothing below the top bar: {m['below']}")
        want(m["doc"] <= m["view"], f"{at}: no sideways scroll ({m['doc']}/{m['view']})")
        want(not m["textShown"], f"{at}: no words in sight ({m['text']!r} at {m['textBox']})")
        d = pg.evaluate(DOT)
        if d is None:
            want(False, f"{at}: the dot can be tapped")
            if shots and width == 390 and state == "stale":
                bar_shot(pg, Path(shots) / "agechip_390.png", width)
        else:
            want(not d["open"], f"{at}: popover shut before a tap")
            want(d["w"] >= 43.9 and d["h"] >= 43.9 and d["hit"], f"{at}: hit area {d['w']:.0f} x {d['h']:.0f} px, on top at its corners: {d['hit']}")
            text = pg.evaluate(BAR)["text"]
            d = pg.evaluate(DOT)
            want(d["name"] == text and d["title"] == text and d["role"] == "status", f"{at}: name and title {d['name']!r} / {d['title']!r} = {text!r}")
            if shots and width == 390 and state == "stale":
                bar_shot(pg, Path(shots) / "agechip_390.png", width)
            l = m["liveBox"]
            pg.mouse.click(l[0] + l[2] / 2, l[1] + l[3] / 2)   # on the dot as drawn
            d = pg.evaluate(DOT)
            text = pg.evaluate(BAR)["text"]
            left, right, top, bottom = d["pop"]
            want(d["open"] and d["words"] == text, f"{at}: a tap shows the words ({d['words']!r}, {text!r})")
            want(left >= 0 and right <= width and top >= 0 and bottom <= 800, f"{at}: popover inside the window {[round(v) for v in d['pop']]}")
            want(pg.evaluate(BAR)["row"] == rows[state], f"{at}: the tap moves nothing in the row")
            if shots and width == 390 and state == "stale":
                bar_shot(pg, Path(shots) / "agechip_390_tap.png", width)
            if state == "stale":
                pg.evaluate("""window.flips = 0; new MutationObserver((l) => { window.flips += l.length; })
                    .observe(document.getElementById('livepop'), {attributes: true, attributeFilter: ['hidden', 'style', 'class']})""")
                pg.wait_for_timeout(2500)   # past a redraw: the age has grown
                d2 = pg.evaluate(DOT)
                flips = pg.evaluate("window.flips")
                want(d2["open"] and d2["words"] != text and d2["words"].endswith(" old") and d2["name"] == d2["words"] and flips == 0,
                     f"{at}: open popover updated in place ({text!r} -> {d2['words']!r}, {flips} shut or restyle)")
            pg.mouse.click(width / 2, 400)
            want(not pg.evaluate(DOT)["open"], f"{at}: a tap elsewhere shuts it")
            pg.focus("#livebtn")
            want(pg.evaluate(DOT)["open"], f"{at}: focus shows it")
            pg.keyboard.press("Escape")
            want(not pg.evaluate(DOT)["open"], f"{at}: Escape shuts it")
        want(not errors, f"{at}: no JavaScript error: {errors}")
        pg.unroute_all(behavior="ignoreErrors")
        pg.context.close()
    # "down" never had data, so its tabs have no count badges: there only the pill (last in the row) is compared
    want(rows["stale"] == rows["fresh"] == rows["paused"] and rows["down"][-1] == rows["fresh"][-1],
         f"{width} px: the row is in the same place in every state: {rows}")


def wide(br: Browser, base: str, want: Callable[[bool, str], None]) -> None:
    """At 1280 px the words stay inline in the pill and the dot has no button."""
    for state in KIND:
        errors: list[str] = []
        pg = show(br, base, 1280, state, errors)
        m = pg.evaluate(BAR)
        t, l = m["textBox"], m["liveBox"]
        inside = t[0] >= l[0] and t[0] + t[2] <= l[0] + l[2] and t[1] >= l[1] and t[1] + t[3] <= l[1] + l[3]
        want(m["textShown"] and inside and not m["below"], f"1280 px, {state}: {m['text']!r} inline in the pill")
        d = pg.evaluate(DOT)
        want(d is None or (d["w"] == 0 and not d["open"]), f"1280 px, {state}: no button or popover")
        want(not errors, f"1280 px, {state}: no JavaScript error: {errors}")
        pg.unroute_all(behavior="ignoreErrors")
        pg.context.close()


def main() -> None:
    """Start a scratch dashboard server and check every width."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the two 390 px pictures in this folder")
    ap.add_argument("--page", help="serve this file as the page")
    a = ap.parse_args()
    global PAGE
    PAGE = a.page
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
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"))
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                for width in (375, 390):
                    phone(br, base, width, a.shots, want)
                wide(br, base, want)
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    print("live_dot_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
