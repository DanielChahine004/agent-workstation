#!/usr/bin/env python3
"""Correspondence card titles stay on one row (the user, 25 Dec 2026): at 375, 390 and 1280 px each title is one line; a long one is
shrunk to fit, down to 75% of its size, and only a title still too long after that is cut with "…".

    title_row_smoke.py --job JOB
"""
import argparse, os, subprocess, sys, tempfile
from pathlib import Path
from playwright.sync_api import sync_playwright

NAMES = {
    "ncept": "NCEPT neutron thermalisation",
    "dose": "PET to dose dictionary build speed up",
    "huge": "A made up project whose title is far too long to fit on one row of any phone screen at all",
    "short": "Short",
}
JS = """() => [...document.querySelectorAll('.plname')].map(e => {
  const cs = getComputedStyle(e), lh = parseFloat(cs.lineHeight) || parseFloat(cs.fontSize) * 1.4;
  return {t: e.textContent, h: e.getBoundingClientRect().height, lh, fs: parseFloat(cs.fontSize),
          cut: e.scrollWidth > e.clientWidth + 1, tip: e.title};
})"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    a = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        for title in NAMES.values():
            p = t / "code" / title   # the card's label is its folder's name
            p.mkdir(parents=True)
            (p / "correspondence.md").write_text(f"# {title}: correspondence\n\n## {title}\nNow: made-up work.\n")
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t))
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            errors = []
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                for width in (375, 390, 1280):
                    pg = br.new_context(viewport={"width": width, "height": 800}).new_page()
                    pg.on("pageerror", lambda e: errors.append(str(e)))
                    pg.goto(base + "/#activity", wait_until="load")
                    pg.wait_for_function("document.querySelectorAll('.plname').length >= 4", timeout=15000)
                    pg.wait_for_timeout(500)   # the fit runs on layout
                    rows = {r["t"]: r for r in pg.evaluate(JS)}
                    base_fs = rows[NAMES["short"]]["fs"]
                    for key, title in NAMES.items():
                        r = rows.get(title)
                        if r is None:
                            want(False, f"{width} px: card {title!r} shown: {sorted(rows)}")
                            continue
                        want(r["h"] < 1.5 * r["lh"], f"{width} px: {key} on one row (height {r['h']:.0f}, line {r['lh']:.0f})")
                        want(r["fs"] >= 0.75 * base_fs - 0.1, f"{width} px: {key} font {r['fs']:.1f} >= 75% of {base_fs:.1f}")
                        want(r["tip"] == title, f"{width} px: {key} full title on hover")
                        if key in ("ncept", "short"):
                            want(not r["cut"], f"{width} px: {key} fits whole, no ellipsis (font {r['fs']:.1f})")
                    if width == 375:
                        want(rows[NAMES["huge"]]["cut"], "375 px: the far-too-long title is cut with an ellipsis")
                        want(rows[NAMES["short"]]["fs"] == base_fs, "375 px: a short title keeps its size")
                br.close()
            want(not errors, f"no page errors: {errors}")
        finally:
            srv.terminate()
            srv.wait()
    print("title_row_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
