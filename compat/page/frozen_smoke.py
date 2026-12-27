#!/usr/bin/env python3
"""A card that deletes in a frozen folder, at 390 px against a real server on a scratch state: marked FROZEN with the folder and its size, one
tap only arms it, the second control appears only when armed and lies elsewhere (a double tap cannot reach it), Disarm takes the arm back, and
the second tap deletes only what the card lists.

    frozen_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile
from pathlib import Path
from playwright.sync_api import sync_playwright
import map_checks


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

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        work = t / "code" / "sample"
        frozen = work / "results_frozen"
        for n, kb in (("old_sweep/a.bin", 900), ("old_sweep/b.bin", 300), ("keep/c.bin", 120)):
            (frozen / n).parent.mkdir(parents=True, exist_ok=True)
            (frozen / n).write_bytes(b"x" * kb * 1024)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t), JOB_PROJECT_ROOTS=str(t / "code"))
        (t / "home").mkdir()
        (t / "config.toml").write_text("")
        o = subprocess.run([a.job, "command", "propose", "--title", "Delete the old sweep of the sample results", "--why", "Replaced by the new sweep", "--back", "rerun the sweep script",
                            "--by", "Sample session", "--dir", str(work), "--", "rm", "-r", "results_frozen/old_sweep"], env=env, capture_output=True, text=True)
        want(o.returncode == 0 and "FROZEN folder" in o.stdout and "Nothing has run" in o.stdout, f"the card is filed as frozen: {o.stdout.strip()[-160:]} {o.stderr.strip()}")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            errors = []
            with sync_playwright() as p:
                br = p.chromium.launch()
                pg = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2).new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))

                def shot(n):
                    if a.shots:
                        card.scroll_into_view_if_needed()
                        pg.screenshot(path=str(Path(a.shots) / f"{n}.png"))

                left = lambda: sorted(str(f.relative_to(frozen)) for f in frozen.rglob("*.bin"))
                pg.goto(base + "/", wait_until="load")
                row = pg.locator("#cc-list [data-cc-row]")
                row.wait_for(timeout=8000)
                want(row.locator(".cck.bad").inner_text() == "FROZEN", "the row is marked FROZEN in red")
                row.click()
                card = pg.locator("#cc-list .sgc")
                card.wait_for(timeout=8000)
                text = card.inner_text()
                want("FROZEN" in text and f"{frozen} \u00b7 1 MB in 3 files" in text, f"the folder, its size and count: {text!r}")
                second = card.locator("[data-cc-frozen]")
                want(second.count() == 0 and card.locator("[data-cc-run]").count() == 0 and pg.locator("#cc-all").count() == 0, "waiting: no delete control, no Run, no Run all")
                want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth"), f"nothing is wider than the screen {pg.evaluate(map_checks.WIDER_JS)}")
                shot("waiting")
                first = card.locator("[data-cc-arm]")
                was = first.bounding_box()
                first.click()
                second.wait_for(timeout=8000)
                box = second.bounding_box()
                want(second.inner_text() == "Delete from frozen folder" and pg.locator("#confirm").is_hidden(), "armed: the second control")
                want(box["y"] >= was["y"] + was["height"] or box["y"] + box["height"] <= was["y"] or box["x"] >= was["x"] + was["width"], f"it is not under the first tap: {was} {box}")
                pg.wait_for_timeout(4500)
                want(len(left()) == 3 and second.count() == 1, "one tap deletes nothing; armed survives two redraws")
                want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth"), f"nothing is wider than the screen {pg.evaluate(map_checks.WIDER_JS)}")
                shot("armed")
                card.locator("[data-cc-unwait]").click()
                card.locator("[data-cc-arm]").wait_for(timeout=8000)
                want(second.count() == 0 and len(left()) == 3, "Disarm takes the arm back")
                card.locator("[data-cc-arm]").click()
                second.wait_for(timeout=8000)
                second.click()
                pg.wait_for_function("document.querySelector('#cc-list').innerText.includes('Done')", timeout=15000)
                want(left() == ["keep/c.bin"], f"the listed files are gone and the rest of the frozen folder stays: {left()}")
                want(not errors, f"no JavaScript error {errors}")
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    print(json.dumps({"failed": bad}))
    sys.exit(1 if bad else 0)


main()
