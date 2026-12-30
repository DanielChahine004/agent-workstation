#!/usr/bin/env python3
"""The page stays smooth on a phone (plan/specs/opt_phone_smoothness.md), checked on a made-up state of the size that was
measured (7 agents, 5 running jobs) at 390 px with touch:

- fonts: what a sheet draws with is loaded with the page, so no tap on a tile fetches a font.
- tap: a tap on a tile shows its sheet without restyling the whole page over and over, and without asking the browser for the
  animations of one redrawn part after another. Both are counts, so a loaded machine does not move them.
- swipe: the swipe back onto the Map, likewise.
- land: a tap on the Map tab does not ask the Map's cards for their animations one by one (each such call reads every animation
  of the page, and at that moment every card still counts as off screen: the tab froze for a quarter second), and reads and
  redraws nothing of the Map before its first frame: that frame is the picture as it was left. Counts. Within 2 s it shows what
  changed while it was away (a job ended, one added, a session now needs you), not the picture as it was left.
The times are checked too, with the CPU slowed 4 times, against limits far above the budgets of the spec (200 ms to paint,
100 ms a frame, on a quiet machine): they catch a return of the old seconds-long stalls and do not flake on a loaded machine.
- fetches: a load asks for map.js exactly once, and for no script or stylesheet twice (a preload under another address than the
  tag's downloads the file twice). A count too.
- unshown: no CSS animation sits on a Map part that is not displayed (display: none). Chromium still makes an animation for every
  SVG element under such a group, and each one is paid for at the Map's first style calculation. A count.
- trips: after a status change shows other figure parts, every displayed part with an animation rule has its animation.
- names: a status poll that changes no project's title writes nothing to it (each write restyles), and a changed title is
  still refitted. A count too.
- load: with the add-ons installed and their scripts run once the Map is visible, they do not restyle the whole page. A count too.

    phone_smoke.py --job JOB [--web DIR] [--apps DIR]
    --web: serve DIR's page files (in the server's frame) in place of the built ones
    --apps: install the add-ons from DIR for the load check (default: the repo's apps/)
"""
import argparse
import os
import re
import subprocess
import sys
import tempfile
import time
from collections import Counter
from pathlib import Path
from typing import Callable
from urllib.parse import urlsplit
import json

from playwright.sync_api import Page, Route, sync_playwright
from playwright.sync_api import TimeoutError as PlaywrightTimeout

VIEW = {"width": 390, "height": 844}
NAMES = ["Alpha manager", "Beta builder", "Gamma model", "Delta coordinator", "Epsilon optimiser", "Zeta reviewer", "Eta writer"]


def agent(i: int, now: float) -> dict:
    """One made-up session, working."""
    return {"id": f"00000000-0000-4000-8000-0000000000a{i}", "name": NAMES[i], "cwd": f"/made/up/p{i % 4}", "host": "pc", "entrypoint": "cli",
            "pid": 100 + i, "started": now - 3600, "status_t": now, "model": "claude-opus-4", "ctx": 50000 + 9000 * i, "ctx_limit": 200000, "state": "working",
            "activity": {"tool": "Bash", "arg": "a made-up command", "t": now - 3, "pending": False}, "jobs": [f"j{i}"] if i < 5 else [],
            "summary": "made-up work on a made-up project", "doing": "reading made-up files", "asked": "make something up", "closed": False,
            "project": f"p{i % 4}", "project_label": f"Project {i % 4}", "last_t": now - 5, "last_text": "A made-up line of `code` and words. " * 6,
            "recent": [{"tool": "Read", "arg": "a.txt", "t": now - 60 * k, "pending": False} for k in range(8)]}


def job(i: int, now: float) -> dict:
    """One made-up running job with a progress bar."""
    return {"id": f"j{i}", "state": "running", "name": f"made-up run {i}", "why": "A made-up run that shows what a long job looks like", "cmd": ["true"],
            "cwd": f"/made/up/p{i % 4}", "project": f"p{i % 4}", "project_label": f"Project {i % 4}", "by": NAMES[i], "session": f"00000000-0000-4000-8000-0000000000a{i}",
            "threads": 4, "gpu": i == 0, "submitted": now - 900, "started": now - 900, "elapsed": 900, "eta": "1h", "cpu_now": 3, "mem_now": 2 ** 30, "has_ended": False,
            "progress": {"done": 10.0 + i, "total": 40.0, "frac": (10 + i) / 40, "label": "", "at": now - 10, "left": 600.0}}


def status(route: Route) -> None:
    """Answer /api/status with the made-up sessions and jobs."""
    r = route.fetch(headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})   # a rewritten answer needs the whole one, not a 304
    body = r.json()
    now = body["t"]
    body["agents"] = [agent(i, now) for i in range(len(NAMES))]
    body["jobs"] = [job(i, now) for i in range(5)]
    route.fulfill(response=r, body=json.dumps(body))


def framed(base: str, web: Path) -> Callable[[Route], None]:
    """Serve web/'s page inside the frame the server puts round its own, stamped as `page_html` (src/web/assets.rs) stamps it: only
    the exact script tag gets `?v=BUILD`, the build the head names."""
    def serve(route: Route) -> None:
        live = route.fetch()
        head = live.text()
        head = head[:head.index("<body>") + 6]
        build = re.search(r'<meta name="build" content="([0-9a-f]+)">', head)
        assert build, "the served head names no build"
        body = (web / "index.html").read_text()
        assert '<script src="/map.js"></script>' in body
        route.fulfill(response=live, body=head + body.replace('<script src="/map.js"></script>', f'<script src="/map.js?v={build[1]}"></script>') + "</body></html>")
    return serve


# Before the page's scripts: count the getAnimations calls outside the Map, and time each tap to the frame painted after it.
COUNTERS = """
(() => {
  window.__asked = 0; window.__cards = 0; window.__map = 0;
  const real = Element.prototype.getAnimations;
  Element.prototype.getAnimations = function (o) {
    if (!this.closest('#sec-map')) window.__asked++; else { window.__map++; if (this.matches('.mn, .mws')) window.__cards++; }
    return real.call(this, o); };
  window.__paint = [];
  document.addEventListener('click', () => { const t = performance.now(); requestAnimationFrame(() => setTimeout(() => __paint.push(performance.now() - t), 0)); }, true);
  // Frames are counted only around a gesture: a requestAnimationFrame loop at rest makes the browser restyle every running
  // animation on the main thread, which would be measured too.
  window.__countFrames = () => {
    let last = 0; window.__gaps = []; window.__counting = true;
    const tick = (t) => { if (!window.__counting) return; if (last) window.__gaps.push(t - last); last = t; requestAnimationFrame(tick); };
    requestAnimationFrame(tick);
  };
})();
"""
WHOLE_MAX = 2       # style recalculations of over half the page, per tap or swipe (before the fix: a dozen or more a tap)
ASKED_MAX = 4       # getAnimations calls outside the Map per tap (before: over a dozen)
CARDS_MAX = 2       # per-card getAnimations calls for one tab change onto the Map (before the fix: one per card, twice)
PAINT_MAX_MS = 2000
GAP_MAX_MS = 700


# Before the page's scripts, on the load with add-ons: whether the Map is visible (the first frame painted after the first Map box
# loses class `ent`), and which add-on scripts have run.
LOAD_MARKS = """
window.__addons = [];
document.addEventListener('load', (e) => { const n = e.target.dataset && e.target.dataset.addon; if (n) __addons.push(n); }, true);
new MutationObserver((ms, o) => {
  for (const m of ms) if (m.target.classList.contains('mn') && /\\bent\\b/.test(m.oldValue || '') && !m.target.classList.contains('ent')) {
    o.disconnect(); requestAnimationFrame(() => setTimeout(() => window.__vis = true, 0)); return; }
}).observe(document, { subtree: true, attributes: true, attributeFilter: ['class'], attributeOldValue: true });
"""


def install(job_bin: str, env: dict[str, str], apps: Path) -> list[str]:
    """Install each add-on of `apps` (a folder with an inject.js) into the scratch server's apps folder; their names."""
    names = sorted(p.parent.name for p in apps.glob("*/inject.js"))
    if not names:
        raise FileNotFoundError(f"no add-on (*/inject.js) under {apps}")
    for name in names:
        subprocess.run([job_bin, "app", "install", str(apps / name)], env=env, check=True, stdout=subprocess.DEVNULL)
    return names


def fetched_once(pg: Page, asked: list[str], where: str, want: Callable[[bool, str], None]) -> None:
    """One load's scripts and stylesheets are each fetched once, whatever their query, and map.js is preloaded under its tag's address."""
    scripts = [u for u in asked if urlsplit(u).path.endswith((".js", ".css"))]
    maps = [u for u in scripts if urlsplit(u).path == "/map.js"]
    want(len(maps) == 1, f"{where}: map.js is asked for {len(maps)} times (exactly 1): {maps}")
    twice = sorted(p for p, n in Counter(urlsplit(u).path for u in scripts).items() if n > 1)
    want(not twice, f"{where}: no script or stylesheet is asked for twice: {twice}")
    pre, tags = pg.evaluate("""() => [[...document.querySelectorAll('link[rel=preload][as=script]')].map((l) => l.href),
        [...document.scripts].map((s) => s.src).filter((s) => s && new URL(s).pathname === '/map.js')]""")
    want(pre == tags, f"{where}: map.js is preloaded under its script tag's address: preload {pre}, tag {tags}")


def load(br, base: str, web: Path | None, addons: list[str], want: Callable[[bool, str], None]) -> None:
    """The load budget: no style recalculation of over half the page while the add-on scripts run and in the 2 s after. The scripts
    are held back until the Map is visible, so they always meet a drawn Map, as on a phone on a slow line.

    A count, not the longest task's time: in 16 runs each at CPU 4 times slower (28 Dec 2026) the time was 0-158 ms without the
    fault and 135-356 ms with it, so the ranges overlap and no limit separates them.

    It catches a property set on body (6 of 6 runs; 3,399 of 4,023 elements). Not caught (0 of 6): a @keyframes added after the
    Map, which here restyles only the animated parts, under 600 elements, about as many as the sound page's largest, 504."""
    ctx = br.new_context(viewport=VIEW, device_scale_factor=3, has_touch=True, is_mobile=True, service_workers="block")
    ctx.add_init_script(LOAD_MARKS)
    pg = ctx.new_page()
    errors: list[str] = []
    held: list[Route] = []
    asked: list[str] = []
    pg.on("pageerror", lambda e: errors.append(str(e)))
    pg.on("request", lambda r: asked.append(r.url))
    pg.route("**/api/status*", status)
    pg.route("**/apps/*/inject.js*", lambda r: held.append(r))
    if web:
        serve_web(pg, base, web)
    ctx.new_cdp_session(pg).send("Emulation.setCPUThrottlingRate", {"rate": 4})
    pg.goto(base + "/", wait_until="commit")
    pg.wait_for_function("window.__vis", timeout=60000)
    deadline = time.monotonic() + 60
    while len(held) < len(addons):
        if time.monotonic() > deadline:
            raise TimeoutError(f"the page asked for {len(held)} add-on scripts, not {len(addons)} ({addons})")
        pg.wait_for_timeout(20)

    def act() -> None:
        for r in held:
            r.continue_()
        pg.wait_for_function("(n) => n.every((x) => window.__addons.includes(x))", arg=addons, timeout=60000)
        pg.wait_for_timeout(2000)
    whole = restyles(br, pg, act)
    for part in ("#callbtn", "#pushapp-bell"):   # a script that ran and drew nothing did none of the work that is counted
        assert pg.locator(part).count() == 1, f"load: the add-ons drew no {part}"
    total = pg.evaluate("document.querySelectorAll('*').length")
    fetched_once(pg, asked, "fetches with add-ons", want)
    want(not whole, f"load: {len(whole)} restyles of the whole page once the add-ons {', '.join(addons)} run on the drawn Map (at most 0)"
         + (f": {whole} of {total} elements; likely cause: an add-on restyled the drawn Map: a property set on body or html, or a stylesheet or @keyframes added after the Map" if whole else ""))
    want(not errors, f"load: no JavaScript error: {errors}")
    pg.unroute_all(behavior="ignoreErrors")
    ctx.close()


def serve_web(pg: Page, base: str, web: Path) -> None:
    """Serve web/'s page files in place of the built ones."""
    pg.route(base + "/", framed(base, web))
    pg.route("**/map.js*", lambda r: r.fulfill(status=200, content_type="text/javascript", body=(web / "map.js").read_text()))


def restyles(br, pg: Page, act: Callable[[], None]) -> list[int]:
    """The style recalculations covering over half the page's elements that `act` causes: the elements of each."""
    with tempfile.TemporaryDirectory() as t:
        path = Path(t) / "trace.json"
        br.start_tracing(page=pg, path=str(path), categories=["devtools.timeline"])
        act()
        br.stop_tracing()
        events = json.loads(path.read_text())["traceEvents"]
    half = pg.evaluate("document.querySelectorAll('*').length") / 2
    counts = [e["args"]["elementCount"] for e in events if e["name"] == "UpdateLayoutTree" and "elementCount" in e.get("args", {})]
    assert counts, "the trace holds no style recalculation: the count measures nothing"
    return [c for c in counts if c > half]


LONG = "A made-up project whose title is far too long to stay on one row of a phone"
NAME_WRITES = """() => new Promise((done) => { let n = 0; const o = new MutationObserver((rs) => { n += rs.length; });
  o.observe(document.querySelector('#plan-docs .plname'), { attributes: true }); setTimeout(() => { o.disconnect(); done(n); }, 4000); })"""
PART = """(t) => { const e = document.querySelector('#plan-docs .plname'), g = document.createElement('canvas').getContext('2d'), c = getComputedStyle(e);
  g.font = `${c.fontWeight} 16.8px ${c.fontFamily}`;   // 1.05rem, the unshrunk size
  let n = t.length; while (n > 1 && g.measureText(t.slice(0, n)).width > e.clientWidth * 1.15) n--; return t.slice(0, n); }"""
NARROW_FONT = """() => { const s = document.createElement('style'); s.textContent = '.plname { letter-spacing: -0.3em }'; document.head.appendChild(s);
  const f = new FontFace('late', 'url(/fonts/space-grotesk-500-latin-ext.woff2)'); document.fonts.add(f); return f.load().then(() => true); }"""


def becomes(pg: Page, js: str) -> bool:
    """Whether the page's condition holds within 10 s."""
    try:
        pg.wait_for_function(js, timeout=10000)
    except PlaywrightTimeout:
        return False
    return True


def names(br, base: str, web: Path | None, want: Callable[[bool, str], None]) -> None:
    """A project card's title is written only when it, or its width, changes."""
    label = [LONG]
    answered: list[int] = []

    def with_project(route: Route) -> None:
        r = route.fetch(headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})   # a whole answer each poll, so each one redraws
        body = r.json()
        body["plan_docs"] = [{"name": "p0", "label": label[0]}]
        answered.append(1)
        route.fulfill(response=r, body=json.dumps(body))
    ctx = br.new_context(viewport=VIEW, device_scale_factor=3, has_touch=True, is_mobile=True, service_workers="block")
    pg = ctx.new_page()
    pg.route("**/api/status*", with_project)
    if web:
        serve_web(pg, base, web)
    pg.goto(base + "/", wait_until="load")
    pg.evaluate("document.querySelector('.tab[data-go=activity]').click()")
    pg.wait_for_function("(t) => { const e = document.querySelector('#plan-docs .plname'); return e && e.title === t && e.style.fontSize; }", arg=LONG, timeout=60000)
    pg.evaluate("window.sheetFonts(); document.fonts.ready.then(() => true)")   # the page's late fonts (5 s after load): a font's arrival is a refit, not a poll
    pg.wait_for_timeout(2000)
    before = len(answered)
    writes = pg.evaluate(NAME_WRITES)
    polls = len(answered) - before
    assert polls >= 2, f"names: {polls} status polls in 4 s: the count measures nothing"
    want(not writes, f"names: {writes} writes to an unchanged project title over {polls} polls (at most 0)")
    label[0] = "Short"
    pg.wait_for_function("() => { const e = document.querySelector('#plan-docs .plname'); return e.title === 'Short' && !e.style.fontSize; }", timeout=30000)
    want(True, "names: a changed title is refitted")
    # a title shrunk yet fitting, then smaller text or a narrower font: the row's width and the title's scroll width both stay as they were
    label[0] = pg.evaluate(PART, LONG)
    pg.wait_for_function("(t) => { const e = document.querySelector('#plan-docs .plname'); return e.title === t && e.style.fontSize && e.scrollWidth <= e.clientWidth; }",
                         arg=label[0], timeout=30000)
    unshrunk = "() => !document.querySelector('#plan-docs .plname').style.fontSize"
    pg.evaluate("document.documentElement.style.fontSize = '12px'")
    want(becomes(pg, unshrunk), "names: a smaller text size refits the title")
    pg.evaluate("document.documentElement.style.fontSize = ''")
    assert becomes(pg, f"() => !({unshrunk})()"), "names: the title is not shrunk again at the first text size: the font check would measure nothing"
    pg.evaluate(NARROW_FONT)
    want(becomes(pg, unshrunk), "names: a font that arrives after the fit refits the title")
    pg.unroute_all(behavior="ignoreErrors")
    ctx.close()


def taps(br, pg: Page, want: Callable[[bool, str], None]) -> None:
    """The tap budgets, on an agent's and a job's tile."""
    for sel in ("g.mn.sh-agent", "g.mn.sh-job"):
        pg.evaluate("() => { window.__asked = 0; window.__paint = []; }")

        def act() -> None:
            tap(pg, sel)
            pg.wait_for_timeout(1500)
        whole = len(restyles(br, pg, act))
        asked, paint = pg.evaluate("[window.__asked, window.__paint[0]]")
        want(whole <= WHOLE_MAX, f"tap {sel}: {whole} restyles of the whole page (at most {WHOLE_MAX})")
        want(asked <= ASKED_MAX, f"tap {sel}: {asked} getAnimations calls outside the Map (at most {ASKED_MAX})")
        want(paint is not None and paint <= PAINT_MAX_MS, f"tap {sel}: painted {paint and round(paint)} ms after the click (at most {PAINT_MAX_MS})")
        close(pg)


def unshown(pg: Page, want: Callable[[bool, str], None]) -> None:
    """No CSS animation on a part of the Map that is not displayed (a figure in a card has its job-side body hidden, and each
    figure has every card scene but one hidden)."""
    figs, total, hidden = pg.evaluate("""() => {
        const anims = document.getElementById('sec-map').getAnimations({ subtree: true }).filter((a) => a.animationName);
        const none = (e) => { for (let n = e; n && n.id !== 'sec-map'; n = n.parentElement) if (getComputedStyle(n).display === 'none') return true; return false; };
        return [document.querySelectorAll('#sec-map .mws.incard').length, anims.length, anims.filter((a) => none(a.effect.target)).length]; }""")
    assert figs and total, f"unshown: the made-up Map has {figs} figures in cards and {total} CSS animations, so the check says nothing"
    want(not hidden, f"unshown: {hidden} of the Map's {total} CSS animations are on parts not displayed (at most 0)")


# Displayed figure parts that a stylesheet rule names a keyframe animation for, yet that have none running or paused on them.
STILL = """() => {
    const sec = document.getElementById('sec-map'), named = [];
    const walk = (rs) => { for (const r of rs) {
        if (r.media && !matchMedia(r.media.mediaText).matches) continue;
        if (r.selectorText) { if (r.style.animationName && r.style.animationName !== 'none' && r.selectorText.includes('.mws')) named.push(r.selectorText); }
        else if (r.cssRules) walk(r.cssRules); } };
    for (const s of document.styleSheets) walk(s.cssRules);
    const shown = (e) => { for (let n = e; n && n !== sec; n = n.parentElement) if (getComputedStyle(n).display === 'none') return false; return true; };
    const parts = [...new Set(named.flatMap((s) => [...sec.querySelectorAll(s)]))].filter(shown);
    return [parts.length, parts.filter((e) => !e.getAnimations().some((a) => a.animationName)).map((e) => e.getAttribute('class'))]; }"""


def trips(br, base: str, web: Path | None, want: Callable[[bool, str], None]) -> None:
    """A figure's part that comes to be displayed by a status change (out to a job, back, another card scene) is animated, and the
    animations of the parts that stopped being displayed are gone."""
    step = [0]

    def answer(route: Route) -> None:
        r = route.fetch(headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})
        body = r.json()
        now = body["t"]
        ags, jobs = [agent(i, now) for i in range(len(NAMES))], [job(i, now) for i in range(5)]
        if step[0] == 1:   # one out to a job, one needs the user, one idle
            ags[0].update(status="busy", waiting_job="j1", waits_on=["j1"])
            ags[1]["needs_you"] = True
            ags[2].update(status="idle", status_since=10000, activity=None)
        body["agents"], body["jobs"] = ags, jobs
        route.fulfill(response=r, body=json.dumps(body))
    ctx = br.new_context(viewport=VIEW, device_scale_factor=3, has_touch=True, is_mobile=True, service_workers="block")
    pg = ctx.new_page()
    pg.route("**/api/status*", answer)
    if web:
        serve_web(pg, base, web)
    pg.goto(base + "/", wait_until="load")
    pg.wait_for_function("document.querySelectorAll('#sec-map .mws.incard.st-work').length >= 7", timeout=60000)
    for n, ready in ((1, "document.querySelector('#sec-map .mws.incard.st-needs')"), (0, "document.querySelectorAll('#sec-map .mws.incard.st-work').length >= 7")):
        step[0] = n
        pg.wait_for_function("() => !!(" + ready + ")", timeout=30000)
        pg.wait_for_timeout(1000)
        total, still = pg.evaluate(STILL)
        assert total, "trips: no stylesheet rule names an animation for a displayed figure part, so the check says nothing"
        want(not still, f"trips step {n}: {len(still)} of {total} displayed figure parts with an animation rule have none (at most 0): {still[:5]}")
        unshown(pg, want)
    pg.unroute_all(behavior="ignoreErrors")
    ctx.close()


def swipe(cdp, pg: Page, dx: int) -> None:
    """One finger across the Map's middle, `dx` pixels."""
    x = 300 if dx < 0 else 90
    cdp.send("Input.dispatchTouchEvent", {"type": "touchStart", "touchPoints": [{"x": x, "y": 520}]})
    for i in range(1, 14):
        cdp.send("Input.dispatchTouchEvent", {"type": "touchMove", "touchPoints": [{"x": x + dx * i / 13, "y": 521}]})
        time.sleep(0.016)
    cdp.send("Input.dispatchTouchEvent", {"type": "touchEnd", "touchPoints": []})
    pg.wait_for_timeout(1200)


def swipes(br, cdp, pg: Page, want: Callable[[bool, str], None]) -> None:
    """The swipe budget, landing back on the Map."""
    swipe(cdp, pg, -230)
    want(pg.evaluate("document.getElementById('sec-map').hidden"), "swipe: a swipe left leaves the Map")
    pg.evaluate("window.__countFrames()")
    whole = len(restyles(br, pg, lambda: swipe(cdp, pg, 230)))
    want(not pg.evaluate("document.getElementById('sec-map').hidden"), "swipe: the swipe right lands on the Map")
    gap = pg.evaluate("(window.__counting = false, Math.max(...window.__gaps))")
    want(whole <= WHOLE_MAX, f"swipe onto the Map: {whole} restyles of the whole page (at most {WHOLE_MAX})")
    want(gap <= GAP_MAX_MS, f"swipe onto the Map: longest frame {round(gap)} ms (at most {GAP_MAX_MS})")


def land(pg: Page, want: Callable[[bool, str], None]) -> None:
    """A tap on the Map tab from Activity: the Map's cards are not asked for their animations one at a time."""
    tab = lambda t: pg.locator(f".tab[data-go={t}]").tap()
    tab("activity")
    pg.wait_for_function("document.getElementById('sec-map').hidden")
    pg.wait_for_timeout(1200)
    pg.evaluate("""() => { window.__cards = 0; window.__first = null; const sec = document.getElementById('sec-map');
      const o = new MutationObserver(() => { o.disconnect(); window.__map = 0; requestAnimationFrame(() => { window.__first = window.__map; }); });
      o.observe(sec, { attributes: true, attributeFilter: ['hidden'] }); }""")   # made after the page's observer: runs after it, and after its frame's redraw
    tab("map")
    pg.wait_for_timeout(1500)
    first = pg.evaluate("window.__first")
    want(first == 0, f"tap onto the Map: {first} getAnimations calls on the Map before its first frame (at most 0)")
    n, asked, paused = pg.evaluate("""[document.querySelectorAll('#sec-map .mn, #sec-map .mws').length, window.__cards,
        document.getAnimations().filter((a) => a.playState === 'running' && a.effect.target.closest('#sec-map')).length]""")
    assert n > 2 * CARDS_MAX and paused, f"land: {n} Map cards and {paused} running animations: the count measures nothing"
    want(asked <= CARDS_MAX, f"tap onto the Map: {asked} per-card getAnimations calls over {n} cards (at most {CARDS_MAX})")


def changed(route: Route) -> None:
    """The made-up state a little later: runs 0 and 3 have ended, a new run has started, the second session needs you. Always a
    whole answer (the query that asks for changes only is dropped), so the page holds exactly this."""
    r = route.fetch(url=route.request.url.split("?")[0], headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})
    body = r.json()
    now = body["t"]
    agents = [agent(i, now) for i in range(len(NAMES))]
    agents[0]["jobs"], agents[1]["needs_you"], agents[3]["jobs"] = [], True, []
    body["agents"] = agents
    body["jobs"] = [job(i, now) for i in (1, 2, 4)] + [dict(job(2, now), id="j7", name="added while away")]
    route.fulfill(response=r, body=json.dumps(body))


SHOWN = """() => ({ jobs: [...document.querySelectorAll('#sec-map g.mn.sh-job:not(.exit) > title')].map((t) => t.textContent.split(' – ')[0]).sort(),
  needs: [...document.querySelectorAll('#sec-map g.mn.sh-agent.needs:not(.exit) > title')].map((t) => t.textContent.split(' – ')[0]),
  gone: document.getAnimations().filter((a) => a.playState === 'running' && a.effect.target.closest('#sec-map .exit')).length })"""


def land_current(pg: Page, want: Callable[[bool, str], None]) -> None:
    """The data changes while Activity is shown: the Map tapped back onto shows the new data."""
    tab = lambda t: pg.locator(f".tab[data-go={t}]").tap()
    tab("activity")
    pg.wait_for_function("document.getElementById('sec-map').hidden")
    pg.route("**/api/status*", changed)
    pg.wait_for_function("window.__lastStatus.jobs.some((j) => j.id === 'j7')", timeout=60000)
    tab("map")
    pg.wait_for_timeout(2000)
    got = pg.evaluate(SHOWN)
    new = ["added while away", "made up run 1", "made up run 2", "made up run 4"]
    want(got["jobs"] == new, f"tap onto the Map: within 2 s it shows the runs as they are now: {got['jobs']} (expected {new})")
    want(got["needs"] == ["Beta builder"], f"tap onto the Map: the session that now needs you is marked: {got['needs']}")
    want(not got["gone"], f"tap onto the Map: {got['gone']} animations running on cards that left (at most 0)")


def fonts(pg: Page, seen: list[str], want: Callable[[bool, str], None]) -> None:
    """A tap on an agent's and a job's tile asks for no font the page had not."""
    for sel in ("g.mn.sh-agent", "g.mn.sh-job"):
        before = len(seen)
        tap(pg, sel)
        pg.wait_for_timeout(1500)
        new = [u for u in seen[before:] if u.startswith("/fonts/")]
        want(not new, f"fonts: a tap on {sel} fetches none: {new}")
        close(pg)


def tap(pg: Page, sel: str, n: int = 0) -> None:
    """A finger's tap on the n-th of a Map part; raises when no sheet opens."""
    el = pg.locator(sel).nth(n)
    el.scroll_into_view_if_needed()
    box = el.bounding_box()
    pg.touchscreen.tap(box["x"] + min(box["width"] / 2, 60), box["y"] + min(box["height"] / 2, 20))
    pg.wait_for_selector("#sh.on", timeout=30000)


def close(pg: Page) -> None:
    """The sheet's X, and the slide out."""
    pg.evaluate("document.getElementById('sh-x').click()")
    pg.wait_for_selector("#sh", state="hidden", timeout=30000)


def main() -> None:
    """Start a scratch dashboard server and run the checks."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--web", type=Path)
    ap.add_argument("--apps", type=Path, default=Path(__file__).resolve().parents[2] / "apps")
    a = ap.parse_args()
    bad = []

    def want(ok: bool, what: str) -> None:
        """Print one check's outcome and keep the failures."""
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "code").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DISK_WARN="0", JOB_DISK_FLOOR="0")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                ctx = br.new_context(viewport=VIEW, device_scale_factor=3, has_touch=True, is_mobile=True, service_workers="block")
                ctx.add_init_script(COUNTERS)
                pg = ctx.new_page()
                cdp = ctx.new_cdp_session(pg)
                errors, seen = [], []
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.on("request", lambda r: seen.append(r.url[len(base):]))
                pg.route("**/api/status*", status)
                if a.web:
                    serve_web(pg, base, a.web)
                pg.goto(base + "/", wait_until="load")
                pg.wait_for_function("document.querySelectorAll('g.mn.sh-agent').length >= 7 && document.querySelectorAll('g.mn.sh-job').length >= 1", timeout=60000)
                pg.wait_for_timeout(3000)
                print(f"made-up state: {pg.evaluate('document.querySelectorAll(\"*\").length')} elements")
                fetched_once(pg, seen, "fetches", want)
                fonts(pg, seen, want)
                unshown(pg, want)
                cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
                taps(br, pg, want)
                swipes(br, cdp, pg, want)
                land(pg, want)
                land_current(pg, want)
                want(not errors, f"no JavaScript error: {errors}")
                pg.unroute_all(behavior="ignoreErrors")
                ctx.close()
                names(br, base, a.web, want)
                trips(br, base, a.web, want)
                load(br, base, a.web, install(a.job, env, a.apps.resolve()), want)   # installed only now: the checks above run without add-ons
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    print("phone_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
