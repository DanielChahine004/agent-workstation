#!/usr/bin/env python3
"""An owner's own file as an Apps tile at 390 px: one visit stores it, a changed file replaces the stored copy, and with the PC
unreachable the dashboard opens and the tile opens the file from the store; a file with no stored copy says so. The stored page
runs no script and fetches nothing. The tile is the same node across the poll redraws; no sideways scroll; no JavaScript error.

    filetile_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE.png]
"""
import argparse, json, os, shutil, socket, subprocess, sys, tempfile, time
from pathlib import Path

# a 1x1 PNG, so the stored page is seen to draw an embedded picture
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhWpMIQAAAABJRU5ErkJggg=="
TILE = '#appgrid .appt:has(.appn:text-is("Field guide"))'


def guide(edition: str) -> str:
    return (f'<!doctype html><meta charset="utf-8"><title>guide</title><style>body{{margin:0}}</style><p id="ed">{edition} edition</p>'
            f'<img id="pic" src="data:image/png;base64,{PNG}"><script>document.title="ran"</script>')


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the Apps tab at 390 px here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="filetile_smoke_"))
    bad, errors = [], []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    (tmp / "guide.html").write_text(guide("first"))
    entries = [{"name": "Field guide", "group": "Reading", "file": str(tmp / "guide.html"), "offline": True},
               {"name": "Example site", "group": "Reading", "url": "https://example.org/"}]
    (tmp / "apps.json").write_text(json.dumps({"apps": entries}))
    (tmp / "config.toml").write_text(f'apps_json = "{tmp}/apps.json"\n')
    for d in ("home", "state", "apps", "code"):
        (tmp / d).mkdir()
    so = socket.socket(); so.bind(("127.0.0.1", 0)); port = so.getsockname()[1]; so.close()
    env = dict(os.environ, HOME=str(tmp / "home"), JOBS_STATE=str(tmp / "state"), JOB_CONFIG=str(tmp / "config.toml"), JOBRS_TEST_UNITS="1",
               JOB_BACKUPS=str(tmp / "backups"), JOB_APPS_DIR=str(tmp / "apps"), JOB_PROJECT_ROOTS=str(tmp / "code"), JOB_BACKEND="posix")
    srv = subprocess.Popen([a.job, "serve", "--port", str(port)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    base = f"http://127.0.0.1:{port}"
    # the stored copy's text, or null
    stored = "caches.open('files-v1').then((c) => c.match('/app-file/field-guide')).then((r) => r ? r.text() : null)"
    try:
        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 844})
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))

            def kept(edition: str) -> bool:
                for _ in range(80):
                    if f"{edition} edition" in (pg.evaluate(stored) or ""):
                        return True
                    time.sleep(0.25)
                return False

            for _ in range(100):
                try:
                    pg.goto(base + "/", timeout=3000)
                    break
                except Exception:
                    time.sleep(0.2)
            else:
                raise SystemExit("filetile_smoke: the server never answered")
            want(kept("first"), "one visit of the dashboard stores the file")
            (tmp / "guide.html").write_text(guide("later"))
            pg.reload()
            want(kept("later"), "a changed file replaces the stored copy at the next page load")
            # both: set_offline does not reach a service worker's own requests in every Chromium, and a stopped server does
            ctx.set_offline(True)
            srv.kill(); srv.wait()
            pg.close()
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(base + "/", timeout=30000)
            pg.click('.tab[data-go="apps"]')
            pg.wait_for_function("document.body.classList.contains('pcdown')", timeout=40000)
            pg.wait_for_selector(TILE + "[href]", timeout=15000)
            node = pg.query_selector(TILE)
            time.sleep(3)
            want(node.evaluate("(e) => e.isConnected"), "the tile survives the poll redraws")
            want("unreachable" not in node.inner_text() and "not saved" not in node.inner_text(), f"a stored tile says nothing against opening: {node.inner_text()!r}")
            want(pg.evaluate("document.documentElement.scrollWidth <= 390"), "no sideways scroll")
            if a.shot:
                pg.screenshot(path=a.shot)
            pg.click(TILE)
            pg.wait_for_selector("#ed", timeout=15000)
            want(pg.inner_text("#ed") == "later edition", f"the tile opens the stored file: {pg.inner_text('#ed')!r}")
            want(pg.title() == "guide", f"the stored file runs no script: title {pg.title()!r}")
            want(pg.eval_on_selector("#pic", "e => e.naturalWidth") == 1, "its embedded picture is drawn")
            pg.go_back()
            pg.wait_for_selector("#appgrid .appt", state="attached", timeout=15000)
            pg.evaluate("caches.open('files-v1').then((c) => c.delete('/app-file/field-guide'))")
            pg.click('.tab[data-go="apps"]')
            said = "not saved on this phone yet: open it once while connected"
            pg.wait_for_function("(s) => [...document.querySelectorAll('#appgrid .appt.off')].some((e) => e.textContent.includes(s))", arg=said, timeout=40000)
            want(pg.query_selector(TILE + "[href]") is None, "a file with no stored copy says so and is not a link")
            pg.goto(base + "/app-file/field-guide", timeout=15000)
            want(said in pg.inner_text("body").lower(), f"its address says so too: {pg.inner_text('body')!r}")
            br.close()
    finally:
        srv.kill(); srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)
    want(not errors, f"no JavaScript error: {errors}")
    print("filetile_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
