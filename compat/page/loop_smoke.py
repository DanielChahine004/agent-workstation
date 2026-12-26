#!/usr/bin/env python3
"""Page smoke of the loop switch on the Activity tab's project cards, at 390 px and a desktop size: switch on (8 am preselected),
change the end time, see the counts and the parked question, open a decision, overrule it with a line that survives the redraws,
switch off; the parked question shows the tree pictures it names (a tap opens one, a redraw keeps it open and the scroll,
a name with no picture is said); a project with no objective has no switch; nothing scrolls sideways at 360 and 390 px, no text under 11 px, no
JavaScript error.

    loop_smoke.py --job PATH_TO_JOB_BINARY [--shots FOLDER]

Starts `job serve --port 0` on scratch projects and state (never port 8765). The decision records are written by hand.
Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, base64, json, os, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
SID = "11111111-2222-4333-8444-555555555555"
CARD = 'article[data-doc="{}"]'
SMALLEST = """(sel) => Math.min(...[...document.querySelectorAll(sel)].flatMap((r) => [r, ...r.querySelectorAll('*')])
  .filter((e) => e.offsetParent !== null && [...e.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim())).map((e) => parseFloat(getComputedStyle(e).fontSize)))"""


def rec(t, question, choice, holds=True, outcome="answered"):
    r = {"time": t, "project": "alpha", "session": SID, "kind": "question", "outcome": outcome, "question": question}
    if outcome == "parked":
        return dict(r, reason="Only you can set how careful shipping is.", challenger=[])
    return dict(r, choice=[choice], why="A new install shows the dashboard correctly offline.", serves="Measure: a fresh machine works with clicks only",
                constraints="none broken", evidence="21 font files, 360 KB: web/fonts/", objection="Every download gets bigger.",
                reply="360 KB is small next to the app.", would_change="The fonts make the download noticeably bigger.", undo="Revert one commit.",
                challenger=[{"holds": True, "fault": ""}] if holds else [{"holds": False, "fault": "No size was measured."}, {"holds": True, "fault": ""}])


# a 1 x 1 pixel
PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
PARKED = "Ship small fixes before the full check? (quick.png, full.png, gone.png)"


def wait_until(pg, cond, what, secs=30):
    """Wait for `cond()`, which may read the server's files; the page keeps running meanwhile. A fixed sleep failed on a loaded machine."""
    end = time.time() + secs
    while not cond():
        if time.time() > end:
            raise AssertionError(f"never happened within {secs} s: {what}")
        pg.wait_for_timeout(100)


# Counts the loop's POSTs the page has not finished with: it drops a tap while one is in flight (web/index.html `lpSet`). The count
# goes down in a timer set as the answer's text arrives, so it runs after the page's own code that was waiting for that text.
POSTS = """window.__posts = 0; const f = window.fetch;
window.fetch = (u, o) => { if (!(o && o.method === "POST" && String(u).includes("/api/loop/"))) return f(u, o);
  window.__posts++;
  return f(u, o).then((r) => { const text = r.text.bind(r); r.text = () => text().finally(() => setTimeout(() => window.__posts--, 0)); return r; }); };"""


def run(br, a, tmp, width, height):
    d = tmp / str(width)
    state, code = d / "state", d / "Code"
    (state / "jobs").mkdir(parents=True)
    (state / "loop_decisions").mkdir()
    for name, objective in (("alpha", True), ("bare", False)):
        (code / name).mkdir(parents=True)
        (code / name / "correspondence.md").write_text(f"# {name}\n\n## Work\nNow: made-up work.\n")
        if objective:
            (code / name / "CLAUDE.md").write_text("## Objective\nObjective: a.\nConstraints: b.\nMeasures: c.\n")
    (code / "alpha" / "plan").mkdir()
    for f in ("quick.png", "full.png"):
        (code / "alpha" / "plan" / f).write_bytes(PNG)
    figs = [{"path": "plan/quick.png", "caption": "The quick gate."}, {"path": "plan/full.png", "caption": "The full check."}]
    (code / "alpha" / "plan" / "tree.jsonl").write_text(json.dumps({"id": "root", "parent": None, "state": "open", "short": "Ship?", "title": "Shipping",
                                                                    "result": "open", "figs": figs}) + "\n")
    (d / "config.toml").write_text(f'state_dir = "{state}"\nproject_roots = ["{code}"]\nopt_root = "{d}/opt"\naway_file = "{d}/away.md"\n'
                                   f'away_log = "{d}/away-log.md"\nroster = "{d}/roster.md"\n')
    env = dict(os.environ, HOME=str(d), JOBS_STATE=str(state), JOB_CONFIG=str(d / "config.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(d / "backups"), JOB_BACKEND="posix")
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, start_new_session=True)
    errors, rep = [], {}
    loops = lambda: json.loads((state / "loops.json").read_text())["projects"]["alpha"]
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        ctx = br.new_context(viewport={"width": width, "height": height}, color_scheme="dark")
        ctx.add_init_script(POSTS)
        pg = ctx.new_page()
        pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
        pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
        pg.goto(f"http://127.0.0.1:{port}/#activity", wait_until="load")
        card = CARD.format("alpha")
        sw = card + ' [data-lp="sw"]'
        until = card + ' [data-lp="until"]'
        head, light = card + " .plhead", card + " .pllp"
        pg.wait_for_selector(head, state="visible", timeout=15000)
        rep["folded_at_first"] = [pg.locator(sw).is_visible(), pg.locator(light).is_visible()]
        pg.click(head)
        pg.click(CARD.format("bare") + " .plhead")
        pg.wait_for_selector(sw, state="visible", timeout=15000)
        rep["at_first"] = [pg.get_attribute(sw, "aria-checked"), pg.locator(CARD.format("bare") + ' [data-lp="sw"]').count()]

        pg.click(sw)
        pg.wait_for_selector(card + ' [data-lp="time"][data-k="8am"][aria-pressed="true"]', timeout=10000)
        first = loops()
        lt = time.localtime(first["until"])
        rep["on_until_8am"] = [first["on"], lt.tm_hour, lt.tm_min, 0 < first["until"] - time.time() <= 24 * 3600]
        pg.wait_for_function("window.__posts === 0", timeout=15000)
        pg.click(card + ' [data-lp="time"][data-k="4h"]')
        pg.wait_for_function(f"""!document.querySelector('{card} [data-lp="time"]')""", timeout=10000)
        in_4h = lambda: abs(loops()["until"] - time.time() - 4 * 3600) < 60
        shown = lambda: pg.inner_text(until) == "until {}:{:02d}".format(*time.localtime(loops()["until"])[3:5])
        wait_until(pg, in_4h, "the server took the 4 h end time")
        wait_until(pg, shown, "the card shows the new end time")
        rep["until_4h"], rep["until_text"] = in_4h(), shown()

        now = time.time()
        recs = [rec(now, "Show loop passes as a number or a bar?", "A bar with both numbers"), rec(now, "Read job logs in the old format?", "Yes, read old and new"),
                rec(now, "Load fonts from a web service?", "No, ship them in the app", holds=False), rec(now, "Retry a failed download during install?", "3 times, then show the error"),
                rec(now, PARKED, "", outcome="parked")]
        (state / "loop_decisions" / "alpha.jsonl").write_text("".join(json.dumps(r) + "\n" for r in recs))
        s = json.loads((state / "loops.json").read_text())
        s["projects"]["alpha"]["used"] = 6
        (state / "loops.json").write_text(json.dumps(s))
        pg.wait_for_function(f"""(document.querySelector('{card} .lp') || {{}}).textContent.includes('4 decided')""", timeout=15000)
        text = pg.inner_text(card + " .lp")
        rep["counts"] = ["pass 6 of 40" in text, "1 needs you" in text, "Ship small fixes before the full check?" in text]
        rep["bar"] = pg.eval_on_selector(card + " .lpbar i", "e => e.style.width")
        rep["smallest_px"] = [pg.evaluate(SMALLEST, card)]
        if a.shots:
            pg.screenshot(path=f"{a.shots}/loop_card_{width}.png")

        rep["light_when_open"] = pg.locator(light).is_visible()
        pg.click(head)   # collapsed: the row goes, a light and what needs you stay
        pg.wait_for_selector(light, state="visible", timeout=5000)
        rep["folded"] = [pg.locator(card + " .lp").is_visible(), pg.get_attribute(light, "aria-label").startswith("Looping until "), pg.inner_text(card + " .plwait"),
                         pg.evaluate("document.documentElement.scrollWidth - document.documentElement.clientWidth")]
        if a.shots:
            pg.screenshot(path=f"{a.shots}/loop_folded_{width}.png")
        pg.click(head)
        pg.wait_for_selector(sw, state="visible", timeout=5000)
        pg.click(card + ' [data-lp="need"]')
        pg.wait_for_selector('#lpv .lpd.open [data-lpv="ask"]', timeout=10000)
        rep["need_opens_parked"] = "Ship small fixes" in pg.inner_text("#lpv .lpd.open")
        pics = "#lpv .lpd.open .lpfigs"
        pg.wait_for_function(f"""[...document.querySelectorAll('{pics} img')].filter((i) => i.complete && i.naturalWidth).length === 2""", timeout=15000)
        rep["pictures"] = [pg.eval_on_selector_all(pics + " img", "a => a.map((i) => i.alt)"), pg.inner_text(pics + " .lperr"),
                           pg.eval_on_selector(pics + " img", "i => i.getBoundingClientRect().width >= i.closest('.lpd').clientWidth - 30")]
        pg.set_viewport_size({"width": width, "height": 400})
        pg.locator(pics + " img").nth(1).click()
        pg.wait_for_selector("#shotdlg[open]", timeout=5000)
        at = pg.evaluate("document.getElementById('lpv').scrollTop")
        recs.append(rec(time.time(), "A record while the picture is open?", "Yes"))
        (state / "loop_decisions" / "alpha.jsonl").write_text("".join(json.dumps(r) + "\n" for r in recs))
        pg.wait_for_selector('#lpv .lpd:has-text("A record while the picture is open?")', state="attached", timeout=15000)
        rep["picture_kept"] = [at > 0, pg.evaluate("document.getElementById('lpv').scrollTop") == at, pg.locator("#shotdlg[open]").count(),
                               pg.eval_on_selector("#sd-cap", "e => e.textContent")]
        pg.click("#sd-x")
        pg.set_viewport_size({"width": width, "height": height})
        row = '#lpv .lpd:has-text("Load fonts")'
        pg.click(row + ' [data-lpv="row"]')
        detail = pg.inner_text(row)
        rep["detail"] = all(k in detail for k in ("Why", "Serves", "Evidence", "Against", "Reply", "Changes if", "Undo", "The challenger objected first: No size was measured."))
        rep["open_rows"] = pg.locator("#lpv .lpd.open").count()
        pg.click(row + ' [data-lpv="ask"]')
        pg.fill(row + " input", "use the web service")
        # a new record redraws the list: the open row, the typed text and the focus must stay
        recs.append(rec(time.time(), "One more question?", "Yes"))
        (state / "loop_decisions" / "alpha.jsonl").write_text("".join(json.dumps(r) + "\n" for r in recs))
        pg.wait_for_selector('#lpv .lpd:has-text("One more question?")', timeout=15000)
        rep["after_redraw"] = [pg.input_value(row + " input"), pg.evaluate("document.activeElement.tagName"), pg.locator("#lpv .lpd.open").count()]
        if a.shots:
            pg.screenshot(path=f"{a.shots}/loop_list_{width}.png")
        pg.click(row + ' [data-lpv="send"]')
        pg.wait_for_selector(row + " em", timeout=10000)
        rep["overruled"] = [pg.inner_text(row + " em"), [o["text"] for o in json.loads((state / "loop_overrules.json").read_text())["alpha"].values()]]
        rep["smallest_px"].append(pg.evaluate(SMALLEST, "#lpv"))
        sideways = "(() => { const v = document.getElementById('lpv'); return [document.documentElement.scrollWidth - document.documentElement.clientWidth, v.hidden ? 0 : v.scrollWidth - v.clientWidth]; })()"
        widths = [width] + ([360] if width < 500 else [])
        rep["sideways"] = []
        for w in widths:
            pg.set_viewport_size({"width": w, "height": height})
            rep["sideways"] += pg.evaluate(sideways)
        pg.click('#lpv [data-lpv="back"]')
        pg.wait_for_selector("#lpv", state="hidden", timeout=5000)
        for w in widths:
            pg.set_viewport_size({"width": w, "height": height})
            rep["sideways"] += pg.evaluate(sideways)
        pg.set_viewport_size({"width": width, "height": height})

        pg.click(sw)
        pg.wait_for_function(f"""document.querySelector('{sw}').getAttribute('aria-checked') === 'false'""", timeout=10000)
        wait_until(pg, lambda: not loops()["on"], "the server took the switch off")
        rep["off"] = [loops()["on"], pg.get_attribute(sw, "aria-checked")]
        pg.click(head)
        pg.wait_for_selector(sw, state="hidden", timeout=5000)
        rep["off_light"] = pg.locator(light).is_visible()
        ctx.close()
        ok = (rep["folded_at_first"] == [False, False] and not rep["light_when_open"] and rep["folded"] == [False, True, "1 needs you", 0] and not rep["off_light"]
              and rep["at_first"] == ["false", 0] and rep["on_until_8am"] == [True, 8, 0, True] and rep["until_4h"] and rep["until_text"]
              and rep["counts"] == [True, True, True] and rep["bar"] == "15%" and min(rep["smallest_px"]) >= 11 and rep["need_opens_parked"] and rep["detail"]
              and rep["open_rows"] == 1 and rep["after_redraw"] == ["use the web service", "INPUT", 1]
              and rep["overruled"] == ["Overruled: use the web service", ["use the web service"]] and not any(rep["sideways"]) and rep["off"] == [False, "false"]
              and rep["pictures"] == [["The quick gate.", "The full check."], "Picture not found: gone.png", True]
              and rep["picture_kept"] == [True, True, 1, "The full check."])
        rep["js_errors"] = errors
        print(width, json.dumps(rep))
        return ok and not errors
    finally:
        os.killpg(srv.pid, signal.SIGKILL)
        srv.wait()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the screenshots in this folder")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="loop_smoke_"))
    try:
        with sync_playwright() as p:
            br = p.chromium.launch()
            oks = [run(br, a, tmp, w, h) for w, h in ((390, 844), (1280, 900))]
            br.close()
        return 0 if all(oks) else 1
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
