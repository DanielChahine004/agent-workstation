#!/usr/bin/env python3
"""An owner's own file as an Apps tile at 390 px: one visit stores it, a changed file replaces the stored copy, and with the PC
unreachable the dashboard opens and the tile opens the file from the store; a file with no stored copy says so. The stored page
runs no script and fetches nothing. A kept tile says so with the copy's date; a file with scripts says they are off; a file
gone from the PC opens from its copy and says so; an error tile opens to its whole text. With the PC stopped the Map points to
Apps; with the PC accepting and never answering, Apps shows the stored list at once and a tapped file says it is opening. The tile is the same node across the poll redraws; no sideways scroll; no JavaScript error.

    filetile_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE.png]
"""
import argparse, datetime, json, os, shutil, socket, subprocess, sys, tempfile, time
from pathlib import Path

# a 1x1 PNG, so the stored page is seen to draw an embedded picture
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhWpMIQAAAABJRU5ErkJggg=="
TILE = '#appgrid .appt:has(.appn:text-is("Field guide"))'


def tile(name: str) -> str:
    return f'#appgrid .appt:has(.appn:text-is("{name}"))'


def today() -> str:
    """The date as the page writes it (en-GB, day and short month)."""
    d = datetime.date.today()
    return f"{d.day} {'Sept' if d.month == 9 else d.strftime('%b')}"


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
               {"name": "Example site", "group": "Reading", "url": "https://example.org/"},
               {"name": "Plain", "group": "Reading", "file": str(tmp / "plain.html"), "offline": True},
               {"name": "Not kept", "group": "Reading", "file": str(tmp / "guide.html")},
               {"name": "Typo", "group": "Reading", "file": str(tmp / "guide.html"), "ofline": True},
               {"name": "Wrong kind", "group": "Reading", "file": str(tmp / "a-very-long-file-name-of-a-tool.exe"), "offline": True}]
    (tmp / "plain.html").write_text('<!doctype html><meta charset="utf-8"><p id="ed">plain page</p>')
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

            def says(name: str, text: str, ms: int = 15000) -> None:
                """The tile of this name comes to show this text."""
                try:
                    pg.wait_for_function("([n, s]) => [...document.querySelectorAll('#appgrid .appt')].some((e) => e.querySelector('.appn').textContent === n && e.textContent.includes(s))",
                                         arg=[name, text], timeout=ms)
                    want(True, f"{name}: says {text!r}")
                except Exception:
                    el = pg.query_selector(tile(name))
                    want(False, f"{name}: says {text!r} (it reads {el.inner_text() if el else None!r})")

            def text(name: str) -> str:
                return pg.inner_text(tile(name))

            pg.click('.tab[data-go="apps"]')
            says("Plain", f"on this phone, {today()}")
            says("Field guide", f"on this phone, {today()}")
            says("Field guide", "buttons in this file are switched off")
            want("switched off" not in text("Plain"), "a file with no script says nothing about buttons")
            want("on this phone" not in text("Not kept"), "a file that is not kept has no mark")
            err = tile("Wrong kind") + " .appd"
            clipped = "e => e.scrollHeight > e.clientHeight + 1"
            want(pg.eval_on_selector(err, clipped), "a long error is cut before the tap")
            pg.click(err)
            time.sleep(2.5)
            want(not pg.eval_on_selector(err, clipped) and "a-very-long-file-name-of-a-tool.exe" in pg.inner_text(err), "a tap shows the whole error, and it stays across redraws")
            want(text("Typo").split("\n")[-1].startswith("unknown field ofline"), f"the cause comes first: {text('Typo')!r}")
            want(pg.evaluate("document.documentElement.scrollWidth <= 390"), "no sideways scroll with an opened error")
            if a.shot:
                pg.screenshot(path=a.shot, full_page=True)
            (tmp / "plain.html").unlink()
            pg.reload()
            pg.click('.tab[data-go="apps"]')
            says("Plain", f"file missing on the PC; copy from {today()}")
            if pg.query_selector(tile("Plain") + "[href]"):
                pg.click(tile("Plain"))
                pg.wait_for_selector("#ed", timeout=15000)
                want(pg.inner_text("#ed") == "plain page", "a file gone from the PC opens from the phone's copy")
                pg.go_back()
                pg.wait_for_selector("#appgrid .appt", state="attached", timeout=15000)
            else:
                want(False, "a file gone from the PC opens from the phone's copy")
            # both: set_offline does not reach a service worker's own requests in every Chromium, and a stopped server does
            ctx.set_offline(True)
            srv.kill(); srv.wait()
            pg.close()
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(base + "/", timeout=30000)
            pg.wait_for_function("document.body.classList.contains('pcdown')", timeout=40000)
            try:
                pg.wait_for_function("document.querySelector('#notice').textContent.includes('Your saved files still open: Apps')", timeout=8000)
                pg.click('#notice [data-go="apps"]', timeout=3000)
                want(pg.is_visible("#appgrid"), "the line on the Map leads to Apps")
            except Exception as x:
                want(False, f"the Map says saved files still open: {pg.inner_text('#notice')!r} ({type(x).__name__})")
                pg.click('.tab[data-go="apps"]')
            pg.wait_for_selector(TILE + "[href]", timeout=15000)
            node = pg.query_selector(TILE)
            time.sleep(3)
            want(node.evaluate("(e) => e.isConnected"), "the tile survives the poll redraws")
            want("unreachable" not in node.inner_text() and "not saved" not in node.inner_text(), f"a stored tile says nothing against opening: {node.inner_text()!r}")
            want(pg.evaluate("document.documentElement.scrollWidth <= 390"), "no sideways scroll")
            pg.click(TILE)
            pg.wait_for_selector("#ed", timeout=15000)
            want(pg.inner_text("#ed") == "later edition", f"the tile opens the stored file: {pg.inner_text('#ed')!r}")
            want(pg.title() == "guide", f"the stored file runs no script: title {pg.title()!r}")
            want(pg.eval_on_selector("#pic", "e => e.naturalWidth") == 1, "its embedded picture is drawn")
            pg.go_back()
            pg.wait_for_selector("#appgrid .appt", state="attached", timeout=15000)
            pg.goto(base + "/app-file/not-kept", timeout=15000)
            want("This file is not kept on the phone" in pg.inner_text("body"), f"the address of a file that is not kept says so: {pg.inner_text('body')!r}")
            pg.goto(base + "/app-file/never-heard-of", timeout=15000)
            want("Not saved on this phone yet" in pg.inner_text("body"), f"an unknown address keeps the old text: {pg.inner_text('body')!r}")
            # a PC that takes the connection and never answers
            ctx.set_offline(False)
            hung = socket.socket()
            hung.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            hung.bind(("127.0.0.1", port)); hung.listen(128)
            pg.set_viewport_size({"width": 390, "height": 360})
            pg.goto(base + "/", timeout=30000)
            pg.click('.tab[data-go="apps"]')
            try:
                pg.wait_for_selector(TILE, timeout=2500)
                want(True, "with the PC hung, the stored list shows at once")
            except Exception:
                want(False, f"with the PC hung, the stored list shows at once: {pg.inner_text('#appgrid')!r}")
                pg.wait_for_selector(TILE, timeout=40000)
            node = pg.query_selector(TILE)
            pg.evaluate("window.scrollTo(0, 120)")
            before = node.bounding_box()["y"]
            time.sleep(7)
            want(node.evaluate("(e) => e.isConnected") and abs(node.bounding_box()["y"] - before) < 2, f"the later answer moves nothing: {before} -> {node.bounding_box()}")
            # Chromium may hold back a script call while a navigation is on its way, so the page itself notes what the tile read
            pg.evaluate("""() => { sessionStorage.removeItem('said'); new MutationObserver(() => {
                if (document.getElementById('appgrid').textContent.includes('opening…')) sessionStorage.setItem('said', 'opening');
              }).observe(document.getElementById('appgrid'), { childList: true, subtree: true }); }""")
            pg.click(TILE, no_wait_after=True)
            pg.wait_for_selector("#ed", timeout=30000)
            pg.go_back()   # the file's own page is sandboxed and has no storage to ask
            pg.wait_for_selector(TILE, timeout=30000)
            want(pg.evaluate("sessionStorage.getItem('said')") == "opening", "a tapped file tile says it is opening")
            want("opening…" not in text("Field guide"), "back on the list, the tile no longer says it is opening")
            hung.close()
            ctx.set_offline(True)
            pg.set_viewport_size({"width": 390, "height": 844})
            pg.goto(base + "/", timeout=30000)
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
