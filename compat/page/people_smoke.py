#!/usr/bin/env python3
"""The People page at 390 px and wide, on made-up people: the Apps tile with its count, the tree's order and place bands, the ring and
count of whom there is a point to raise with, the header line, a person's sheet, Raised taking an item out and lowering the
count (Undo bringing it back), a redraw keeping the sheet and its scroll, no sideways scroll, the empty state.

    people_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path
from playwright.sync_api import sync_playwright

PEOPLE = [   # name, options
    ("Ada Example", ["--place", "Made-up Institute", "--also", "Sample College", "--line", "Detector physics"]),
    ("Bram Sample", ["--place", "Sample College", "--line", "Co-author with Ada", "--through", "Ada Example"]),
    ("Cleo Dummy", ["--place", "Made-up Institute", "--line", "In her group", "--through", "Ada Example"]),
    ("Dov", ["--line", "Shared some code"]),
    ("Eli Placeholder", ["--place", "Sample College", "--line", "A collaborator whose very long line must not widen the page"]),
]


def main():
    """Seed, serve, look; exit 1 on any failed check."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots")
    args = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t, sync_playwright() as p:
        t = Path(t)
        for d in ("home", "state", "code/demo_project/plan"):
            (t / d).mkdir(parents=True)
        (t / "code/demo_project/correspondence.md").write_text("# Demo\n")
        (t / "code/demo_project/plan/survey.md").write_text("made-up survey text\n")
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DISK_WARN="0", JOB_DISK_FLOOR="0")

        def person(*a):
            r = subprocess.run([args.job, "person", *a], env=env, capture_output=True, text=True)
            if r.returncode:
                raise RuntimeError(f"job person {a}: exit {r.returncode}: {r.stderr.strip()}")

        srv = subprocess.Popen([args.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            br = p.chromium.launch()
            errors = []

            def open_page(w, h):
                ctx = br.new_context(viewport={"width": w, "height": h}, service_workers="block", color_scheme="dark")
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.goto(base + "/#apps", wait_until="load")
                pg.wait_for_selector("#appgrid a[data-people]", timeout=20000)
                return pg

            def sideways(pg, sel):
                return pg.evaluate("s => { const e = document.querySelector(s); return Math.max(e.scrollWidth - e.clientWidth, document.documentElement.scrollWidth - innerWidth); }", sel)

            def title(pg, text):
                try:
                    pg.wait_for_function("t => document.querySelector('#people-title').textContent === t", arg=text, timeout=15000)
                except Exception:
                    pass
                return pg.inner_text("#people-title")

            pg = open_page(390, 844)
            pg.click("#appgrid a[data-people]")
            want(title(pg, "No one yet") == "No one yet", "the empty store says No one yet")
            want("job person add" in pg.inner_text("#people-body"), "the empty state gives the command that adds a person")
            pg.click("#people-back")
            pg.wait_for_selector("#people", state="hidden")

            for name, opts in PEOPLE:
                person("add", name, *opts)
            person("you", "Yan User", "--line", "Made-up student")
            person("note", "Ada", "Prefers short mails.")
            person("add-item", "Ada", "--title", "Ask for the tables", "--text", "The made-up paper has figures only.", "--project", "demo_project", "--link", "plan/survey.md", "--link-label", "Survey", "--date", "2026-12-28")
            person("add-item", "Dov", "--title", "Tell about the fault", "--text", "A made-up fault.")
            pg.wait_for_function("document.querySelector('#appgrid a[data-people] .people-ct')?.textContent === '2'", timeout=15000)
            want(True, "the Apps tile shows the count 2")
            pg.click("#appgrid a[data-people]")
            got = title(pg, "2 points to raise: Ada and Dov")
            want(got == "2 points to raise: Ada and Dov", f"the header line names who: {got!r}")
            names = pg.eval_on_selector_all("#people-body .people-node b", "es => es.map(e => e.textContent)")
            # depth first, those at the parent's place first: Cleo before Bram
            want(names == ["Ada Example", "Cleo Dummy", "Bram Sample", "Dov", "Eli Placeholder"], f"tree order: {names}")
            bands = [b.lower() for b in pg.eval_on_selector_all("#people-body .people-band .people-cap", "es => es.map(e => e.textContent)")]
            want(bands == ["made-up institute", "sample college", "place not recorded", "sample college"], f"bands: {bands}")
            rings = pg.eval_on_selector_all("#people-body .people-node", "es => es.map(e => [!!e.querySelector('.people-av.open'), e.querySelector('.people-ct')?.textContent || ''])")
            want(rings == [[True, "1"], [False, ""], [False, ""], [True, "1"], [False, ""]], f"ring and count only on those with a point: {rings}")
            # the bands come first in the page, being drawn under the nodes: "first" is a matter of place, not of text order
            me = pg.evaluate("(() => { const l = [...document.querySelectorAll('#people-body .people-l')].find(e => !e.closest('.people-node')); return [l.innerText, l.getBoundingClientRect().top, Math.min(...[...document.querySelectorAll('#people-body .people-node')].map(e => e.getBoundingClientRect().top))]; })()")
            want(me[0] == "You\nMade-up student" and me[1] < me[2], f"the tree starts at You with its line: {me}")
            x = pg.eval_on_selector_all("#people-body .people-node .people-av", "es => es.map(e => Math.round(e.getBoundingClientRect().left))")
            want(x[1] > x[0] and x[1] == x[2] and x[3] == x[0], f"those connected through a person sit one step in: {x}")
            want(sideways(pg, "#people") <= 0, "the network has no sideways scroll at 390 px")
            if args.shots:
                pg.screenshot(path=f"{args.shots}/smoke_network_390.png")

            pg.set_viewport_size({"width": 390, "height": 520})
            pg.click("#people-body .people-node[data-person='ada-example']")
            pg.wait_for_selector("#people-sh", state="visible")
            text = pg.inner_text("#people-sh")
            for part in ["Ada Example", "Made-up Institute and Sample College · Detector physics", "Linked to you directly", "Dummy", "Sample",
                         "TO RAISE · 1", "Ask for the tables", "figures only", "Demo project", "28 Dec 2026", "Survey ›", "Raised", "Drop", "REMEMBER", "Prefers short mails."]:
                want(part in text, f"the sheet shows {part!r}")
            want(sideways(pg, "#people-sh") <= 0, "the sheet has no sideways scroll at 390 px")
            # a redraw (a new note by a session) keeps the sheet and its scroll
            pg.evaluate("document.querySelector('#people-sh').scrollTop = 40")
            person("note", "Ada", "A second made-up note.")
            pg.wait_for_function("document.querySelector('#people-sh').textContent.includes('A second made-up note.')", timeout=15000)
            top = pg.evaluate("document.querySelector('#people-sh').scrollTop")
            want(top == 40 and pg.is_visible("#people-sh"), f"the redraw keeps the sheet open at its scroll ({top})")
            # the file viewer opens over the sheet
            pg.click("#people-sh a.flink")
            pg.wait_for_function("document.querySelector('#fv-body').textContent.includes('made-up survey text')", timeout=15000)
            want(True, "the link opens the project's file")
            pg.go_back()
            pg.wait_for_function("!document.querySelector('#filedlg').open")
            want(pg.is_visible("#people-sh"), "Back from the file returns to the sheet")

            pg.click("#people-sh [data-people-set='raised']")
            pg.wait_for_function("document.querySelector('#people-sh').textContent.includes('Marked raised')", timeout=15000)
            text = pg.inner_text("#people-sh")
            want("TO RAISE · 0" in text and "figures only" not in text, "Raised takes the item out of To raise")
            want(title(pg, "1 point to raise: Dov") == "1 point to raise: Dov", "and lowers the count")
            stored = json.loads((t / "state/people.json").read_text())
            want(stored["people"][0]["items"][0]["state"] == "raised", "and it is stored as raised")
            pg.click("#people-sh [data-people-set='open']")
            pg.wait_for_function("document.querySelector('#people-sh').textContent.includes('TO RAISE · 1') || document.querySelector('#people-sh').innerText.includes('TO RAISE · 1')", timeout=15000)
            want(title(pg, "2 points to raise: Ada and Dov") == "2 points to raise: Ada and Dov", "Undo opens it again")
            pg.click("#people-sh [data-people-set='dropped']")
            pg.wait_for_function("document.querySelector('#people-sh').textContent.includes('Marked dropped')", timeout=15000)
            pg.click("#people-sh [data-people-x]")
            pg.wait_for_selector("#people-sh", state="hidden")
            want(pg.is_visible("#people"), "closing the sheet leaves the People page")
            pg.click("#people-back")
            pg.wait_for_selector("#people", state="hidden")
            pg.wait_for_function("document.querySelector('#appgrid a[data-people] .people-ct')?.textContent === '1'", timeout=15000)
            want(True, "back on Apps the tile shows 1")

            wide = open_page(1440, 900)
            wide.click("#appgrid a[data-people]")
            title(wide, "1 point to raise: Dov")
            want(wide.inner_text(".people-raise").count("For Dov") == 1, "wide: the points to raise stand beside the tree, each with whom it is for")
            boxes = wide.eval_on_selector_all("#people-body .people-band", "es => es.map(e => e.getBoundingClientRect().right)")
            col = wide.eval_on_selector(".people-raise", "e => e.getBoundingClientRect().left")
            want(max(boxes) < col, "wide: the bands end before the column")
            want(sideways(wide, "#people") <= 0, "wide: no sideways scroll")
            if args.shots:
                wide.screenshot(path=f"{args.shots}/smoke_network_1440.png")
            want(not errors, f"no JavaScript error: {errors}")
        finally:
            srv.terminate()
            srv.wait()
    if bad:
        print(f"{len(bad)} FAILED")
        sys.exit(1)


main()
