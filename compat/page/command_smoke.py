#!/usr/bin/env python3
"""The command card on the Map at 390 px, against a real server on a scratch state: a deletion of throwaway files is drawn with its sizes
and files, Cancel runs nothing, a file that changes stops it, and the tap deletes what is listed and nothing beside it.

    command_smoke.py --job JOB [--shots DIR]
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
        repo = t / "code" / "sample"
        for i, kb in enumerate((900, 300, 120, 60, 30, 10, 5)):
            f = repo / "work" / f"case_{i}" / "build" / "dump.bin"
            f.parent.mkdir(parents=True)
            f.write_bytes(b"x" * kb * 1024)
        (repo / "work" / "result.txt").write_text("kept")
        (repo / ".gitignore").write_text("build/\n")
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_PROJECT_ROOTS=str(t / "code"))
        (t / "home").mkdir()
        (t / "config.toml").write_text("")
        cmd = ["git", "clean", "-fdX", "work"]
        o = subprocess.run([a.job, "command", "propose", "--title", "Delete old build files of the sample checks", "--why", "Frees space", "--back", "rerun each check's build script",
                            "--by", "Sample session", "--dir", str(repo), "--", *cmd], env=env, capture_output=True, text=True)
        want(o.returncode == 0 and "Nothing has run" in o.stdout, f"the card is filed and nothing ran: {o.stdout.strip()[-90:]} {o.stderr.strip()}")
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            errors = []
            with sync_playwright() as p:
                br = p.chromium.launch()
                pg = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2).new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                shot = lambda n: a.shots and pg.screenshot(path=str(Path(a.shots) / f"{n}.png"))
                pg.goto(base + "/", wait_until="load")
                card = pg.locator("#cc-list .sgc")
                card.wait_for(timeout=8000)
                text = card.inner_text()
                want("git clean -fdX work" in text and "asked by Sample session" in text, "the card shows the exact command and who asked")
                want("3 others" in text and "See all: 7 files" in text and "To get them back:" in text, "sizes by folder, the count and the way back")
                want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth"), f"nothing is wider than the screen {pg.evaluate(map_checks.WIDER_JS)}")
                shot("card")
                card.locator("[data-cc-files]").click()
                card.locator(".ccf").wait_for(timeout=4000)
                want("work/case_0/build/dump.bin" in card.locator(".ccf").inner_text(), "the full list names the files")
                pg.wait_for_timeout(4500)
                want(card.locator(".ccf").count() == 1, "the open list survives two redraws")
                card.locator("[data-cc-run]").click()
                want("Delete 7 files?" in pg.locator("#confirm").inner_text() and "can't be undone" in pg.locator("#confirm").inner_text(), "Run asks once more")
                shot("confirm")
                pg.click("#cf-no")
                pg.wait_for_timeout(500)
                want(len(list(repo.rglob("dump.bin"))) == 7, "Cancel deletes nothing")
                (repo / "work" / "case_0" / "build" / "late.bin").write_bytes(b"new")
                card.locator("[data-cc-run]").click()
                pg.click("#cf-yes")
                pg.wait_for_function("document.querySelector('#cc-list').innerText.includes('See all: 8 files')", timeout=8000)
                want(len(list(repo.rglob("*.bin"))) == 8, "a new file stops the deletion and the card shows the new list")
                card.locator("[data-cc-run]").click()
                pg.click("#cf-yes")
                pg.wait_for_function("document.querySelector('#cc-list').innerText.includes('Done')", timeout=15000)
                want("8 files and 14 folders deleted" in card.inner_text(), "the card shows the result: " + " / ".join(card.inner_text().splitlines()[-4:]))
                shot("done")
                want(not list(repo.rglob("*.bin")) and (repo / "work" / "result.txt").exists() and (repo / ".gitignore").exists(), "the listed files are gone and their neighbours stay")
                card.locator("[data-cc-dismiss]").click()
                pg.wait_for_function("document.querySelector('#cc-list').hidden", timeout=5000)
                want(not errors, f"no JavaScript error {errors}")
                br.close()
        finally:
            srv.terminate()
            srv.wait(10)
    print(json.dumps({"failed": bad}))
    sys.exit(1 if bad else 0)


main()
