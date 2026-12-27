#!/usr/bin/env python3
""""Later" on the Waiting on you list at 390 px, on made-up projects: the link costs no row, its sheet keeps what is typed across
redraws, dates and events put an item aside, the closed "Put aside (N)" line opens and stays open, an item comes back by a tap or its
date, marked and first in its group, and nothing scrolls sideways at 320 to 430 px. Waits for what the page shows, never sleeps.

    aside_smoke.py --job JOB [--shots DIR]     (the four pictures: DIR/snooze_real_{1,2,3,4}_390.png)
"""
import argparse, datetime, json, os, subprocess, sys, tempfile
from pathlib import Path
from playwright.sync_api import Page, sync_playwright

EVENT = "the reply from Sam arrives"
PAST = f"{datetime.date.today().year - 1}-02-01"   # a date that has come, said as "1 Feb"

# the rows' heights as drawn, and the same with every Later taken out of the layout: the link must cost no row
HEIGHTS = """() => { const h = () => [...document.querySelectorAll('#wait-body .wr')].map((e) => Math.round(e.getBoundingClientRect().height));
  const withL = h(), off = document.createElement('style'); off.textContent = '.wl { display: none }'; document.head.append(off);
  const without = h(); off.remove(); return [withL, without]; }"""
# the points of each row's own tap (its middle, and the corners of its words) that land on Later instead
STOLEN = """() => [...document.querySelectorAll('#wait-body .wr')].flatMap((r) => { r.scrollIntoView({ block: 'center' });
  const w = r.querySelector('.ww').getBoundingClientRect(), b = r.getBoundingClientRect();
  return [[b.left + b.width / 2, b.top + b.height / 2], [w.left + 2, w.top + 2], [w.right - 2, w.top + 2], [w.left + w.width / 2, w.top + 2]]
    .filter(([x, y]) => document.elementFromPoint(x, y)?.closest('[data-later]')).map(([x, y]) => r.innerText.split('\\n')[0] + ' at ' + Math.round(x - b.left) + ',' + Math.round(y - b.top)); })"""
# sideways scroll, and text cut off in the list and the sheet (the link's 44 px hit area is not text)
FITS = """() => { const off = document.createElement('style'); off.textContent = '.wl::after { display: none }'; document.head.append(off);
  const b = document.getElementById('sh-body'), out = {
    side: Math.max(document.documentElement.scrollWidth - innerWidth, b.scrollWidth - b.clientWidth, ...[...document.querySelectorAll('.lsh')].map((s) => s.scrollWidth - s.clientWidth)),
    cut: [...document.querySelectorAll('.wl, .wp, .ww, .wb, .lsh button, .lsh .ld, .bk, .pa')].filter((e) => e.clientWidth && e.scrollWidth > e.clientWidth + 1).map((e) => e.className + ' ' + e.textContent) };
  off.remove(); return out; }"""


def main() -> None:
    """Start a scratch dashboard on made-up projects and walk the four pictured states."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the four pictures in this folder")
    a = ap.parse_args()
    bad: list[str] = []

    def want(ok: bool, what: str) -> None:
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    ask = lambda i, q, **k: dict({"id": i, "parent": "r", "state": "open", "title": "A made-up step", "short": "Answer it?", "question": q, "result": "built", "wait": q}, **k)
    plan = lambda i, q: {"id": i, "parent": "r", "state": "planned", "title": "A made-up plan", "short": q, "question": q, "plan": "Rerun it.", "decides": "Which method is kept."}
    root = {"id": "r", "parent": None, "state": "kept", "title": "Start", "short": "Start?", "result": "ok"}
    trees = {
        "detector": [root, ask("data", "Is there open measured data to test the range fit on?"), ask("neutron", "Should the reference use the second data set for light ions?"), plan("grid", "Try a finer grid?")],
        "optics": [root, ask("draft", "The first draft is trimmed; what should change before it goes out?"), ask("related", "Related work")],
    }
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        for name, steps in trees.items():
            d = t / "code" / name
            (d / "plan").mkdir(parents=True)
            (d / "correspondence.md").write_text(f"# {name}\n\n## Work\nNow: made-up work.\n")
            (d / "plan" / "tree.jsonl").write_text("".join(json.dumps(s) + "\n" for s in steps))
        items = t / "code/optics/plan/waiting.jsonl"
        items.write_text(json.dumps({"id": "bill", "kind": "fetch", "title": "Fetch the lab's calibration table", "reaches_others": False, "t": 1.0}) + "\n")
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t))
        record = lambda p, i: next(s for s in map(json.loads, (t / f"code/{p}/plan/tree.jsonl").read_text().splitlines()) if s["id"] == i)
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            errors: list[str] = []
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                pg = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, color_scheme="dark", service_workers="block").new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                walk(pg, base, t, a.shots, want, record)
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    print("aside_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


def walk(pg: Page, base: str, t: Path, shots: str | None, want, record) -> None:
    """The four states, in order."""
    def shot(n: int) -> None:
        if shots:
            pg.screenshot(path=str(Path(shots) / f"snooze_real_{n}_390.png"))

    def fits(what: str) -> None:
        for width in (320, 430, 390):
            pg.set_viewport_size({"width": width, "height": 844})
            f = pg.evaluate(FITS)
            want(f["side"] <= 0 and not f["cut"], f"{what}, {width} px: nothing sideways or cut: {f}")

    def redraw(tag: str) -> None:
        """Make the list redraw for real: a new outside item arrives, and the page shows it."""
        path = t / "code/detector/plan/waiting.jsonl"
        with path.open("a") as f:
            f.write(json.dumps({"id": tag, "kind": "review", "title": f"Read the {tag} note", "reaches_others": False, "t": 2.0}) + "\n")
        pg.wait_for_selector(f'#wait-body [data-item="{tag}"]', timeout=30000)

    later = lambda i: f'#wait-body .wl[data-id="{i}"]'
    count = lambda n: pg.wait_for_function("(s) => document.querySelector('#wait-body .wsum')?.textContent === s", arg=f"{n} items", timeout=30000)
    pill = '.mpill[data-sh="wait"]'

    pg.goto(base, wait_until="load")
    pg.wait_for_selector(pill, timeout=30000)
    pg.click(pill)
    count(6)
    want(pg.locator("#wait-body .wl").count() == 6, "every tree step and outside item has Later")
    with_l, without = pg.evaluate(HEIGHTS)
    want(with_l == without, f"Later costs no row: {with_l} {without}")
    pg.evaluate("document.fonts.ready")
    for width in (320, 390, 430):
        pg.set_viewport_size({"width": width, "height": 844})
        taken = pg.evaluate(STOLEN)
        want(not taken, f"{width} px: a tap on a row or its words does not open Later: {taken}")
    pg.set_viewport_size({"width": 390, "height": 844})
    pg.evaluate("document.getElementById('sh-body').scrollTop = 0")
    fits("the list")
    shot(1)

    # the sheet: over the list, not the step's tree; Back and Cancel close it alone
    pg.click(later("neutron"))
    pg.wait_for_selector(".lsh")
    want(pg.locator(".lsh .ww").inner_text() == "Should the reference use the second data set for light ions?" and not pg.locator("#tree").is_visible(), "Later opens the sheet and nothing else")
    want(pg.locator('.lsh [data-lt="go"]').is_disabled(), "nothing to put aside yet")
    pg.go_back()
    pg.wait_for_selector(".lsh", state="detached")
    want(pg.locator("#wait-body").is_visible(), "Back closes the sheet alone")
    pg.click(later("neutron"))
    pg.keyboard.press("Escape")
    pg.wait_for_selector(".lsh", state="detached")
    want(pg.locator("#wait-body").is_visible(), "Escape closes the sheet alone")
    pg.click(later("neutron"))
    pg.fill('.lsh input[type="text"]', EVENT)
    redraw("second")
    want(pg.input_value('.lsh input[type="text"]') == EVENT, "the typed event survives a redraw")
    want("you tell us" in pg.locator(".lsh .ws").inner_text(), "the sheet says who watches")
    day = datetime.date.today() + datetime.timedelta(1)
    want(pg.locator(".lsh [data-until]").first.get_attribute("data-until") == day.isoformat(), "Tomorrow is tomorrow")
    want(pg.locator(".lsh [data-until]").nth(1).get_attribute("data-until") == (day + datetime.timedelta((7 - day.weekday()) % 7)).isoformat(), "Next week is the coming Monday")
    month = (datetime.date.today().replace(day=1) + datetime.timedelta(32)).replace(day=1)
    want(pg.locator(".lsh [data-until]").nth(2).get_attribute("data-until") == month.isoformat(), "Next month is the 1st")
    fits("the sheet")
    shot(2)
    pg.click('.lsh [data-lt="go"]')
    pg.wait_for_selector(".lsh", state="detached")
    count(6)
    want(record("detector", "neutron")["aside"]["when"] == EVENT, "the event is on the step")

    # a date from the date field, and a one-tap date
    pg.click(later("draft"))
    pg.fill('.lsh input[type="date"]', (datetime.date.today() + datetime.timedelta(40)).isoformat())
    pg.click('.lsh [data-lt="go"]')
    count(5)
    pg.click(later("bill"))
    pg.click(".lsh [data-until] >> nth=0")
    count(4)
    line = pg.locator("#wait-body .pa")
    want(line.inner_text().startswith("Put aside (3)") and pg.locator("#wait-body [data-aside]").count() == 0, f"a closed line: {line.inner_text()!r}")
    line.click()
    redraw("third")
    rows = pg.locator("#wait-body [data-aside]")
    want(rows.count() == 3, "the opened line stays open across a redraw")
    said = {r.get_attribute("data-aside"): r.inner_text().replace("\n", " ") for r in rows.all()}
    want(f"until {EVENT} · you tell us" in said["neutron"] and "It has happened" in said["neutron"] and "Bring back" in said["neutron"], said["neutron"])
    want("It has happened" not in said["draft"] and "Bring back" in said["draft"] and "It has happened" not in said["bill"], f"date items have Bring back only: {said}")
    count(5)
    pg.evaluate("() => { const b = document.getElementById('sh-body'); b.scrollTop = b.scrollHeight; }")
    was = pg.evaluate("document.getElementById('sh-body').scrollTop")
    redraw("fourth")
    want(was > 0 and pg.evaluate("document.getElementById('sh-body').scrollTop") >= was - 1, f"the scroll place is kept ({was})")
    fits("the put-aside lines")
    # the picture is of the list without the items that only forced redraws
    (t / "code/detector/plan/waiting.jsonl").unlink()
    count(3)
    pg.evaluate("() => { const b = document.getElementById('sh-body'); b.scrollTop = b.scrollHeight; }")
    shot(3)

    # the tree's map: what is aside is not amber
    pg.click('#wait-body [data-wtree="detector"][data-step="data"]')
    pg.wait_for_selector("#tr-ans", timeout=30000)
    halos = pg.locator("#tree .trhalo").count()
    want(halos == 2, f"the detector tree shows 2 steps that need you, not the 3rd put aside: {halos}")
    pg.click("#tr-back")
    pg.wait_for_selector("#wait-body .pa", state="visible")

    # back: by the date (no write: the file is edited as if time had passed), and by a tap
    tree = t / "code/optics/plan/tree.jsonl"
    steps = [json.loads(x) for x in tree.read_text().splitlines()]
    for s in steps:
        if s["id"] == "draft":
            s["aside"]["until"] = PAST
    tree.write_text("".join(json.dumps(s) + "\n" for s in steps))
    count(4)
    first = pg.locator("#wait-body .wg").first.locator(".wr").first
    want("back: 1 Feb" in first.inner_text() and first.get_attribute("data-step") == "draft", f"first in its group, marked: {first.inner_text()!r}")
    want(pg.locator("#wait-body .pa").inner_text().startswith("Put aside (2)"), "two stay aside")
    pg.locator("#wait-body .pa").click()
    pg.wait_for_selector("#wait-body [data-aside]", state="detached")
    pg.evaluate("document.getElementById('sh-body').scrollTop = 0")
    fits("an item back")
    shot(4)
    pg.locator("#wait-body .pa").click()
    pg.click('#wait-body [data-aside="neutron"] [data-aback="you said it happened"]')
    count(5)
    want(record("detector", "neutron")["aside"]["back"] == "you said it happened", "It has happened is written")
    want(pg.locator('#wait-body .wr:has(.wl[data-id="neutron"]) .bk').inner_text() == "back: you said it happened", "and marked on the row")
    pg.click('#wait-body [data-aside="bill"] [data-aback="brought back"]')
    count(6)
    want(pg.locator("#wait-body .pa").count() == 0, "nothing left aside")

    # everything aside: no amber count, and still a way in
    for i in ["data", "neutron", "grid", "draft", "related", "bill"]:
        pg.click(later(i))
        pg.click(".lsh [data-until] >> nth=2")
        pg.wait_for_selector(later(i), state="detached", timeout=30000)
    pg.wait_for_function("document.querySelector('.mpill[data-sh=\"wait\"]')?.textContent === '6 put aside'", timeout=30000)
    want("warn" not in pg.get_attribute(pill, "class") and "Nothing is waiting on you" in pg.inner_text("#wait-body"), "all aside: a plain pill and an empty list")


if __name__ == "__main__":
    main()
