#!/usr/bin/env python3
"""Your storage on the Map and in its sheet, at 390 px, on made-up figures (stub_server.py, no `job` binary).

    storage_smoke.py [--web DIR] [--shots DIR]

Checked: every bar's parts are as wide as their bytes against the disk, within 1 px; a tap opens the breakdown; nothing scrolls
sideways; a redraw after new figures keeps the sheet open and where it was scrolled; a disk never scanned says "not measured yet" and
draws no figure of yours; an old reading says "out of date"; no JavaScript error.
"""
import argparse, sys, threading, time
from http.server import ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import stub_server

G = 2 ** 30
NOW = time.time()


def node(name: str) -> dict:
    """One made-up machine that answers."""
    return {"ok": True, "threads": 32, "load": 9.0, "cpu_model": "made-up CPU", "mem_total": 128 * G, "mem_free": 90 * G, "cpu_users": [], "mem_users": [], "users": [],
            "gpus": [{"i": 0, "name": "made-up GPU", "total": 12288, "used": 1200, "util": 5, "who": []}]}


NAMES = ["alpha", "beta", "gamma", "delta"]
NODES = {"t": NOW, "cluster_nodes": NAMES, "cluster_label": "CLUSTER", "nodes": {n: node(n) for n in NAMES}}
PARTS = [("Linux disk file", 621), ("\u00b7 your Linux home", 497), ("\u00b7 rest of Linux", 38), ("\u00b7 empty, still held", 86), ("Windows user files", 123)]
PC = {"name": "C:", "total": 952 * G, "free": 30 * G, "yours": 744 * G, "at": NOW - 3 * 3600, "why": None, "parts": [{"label": a, "bytes": b * G} for a, b in PARTS],
      "folders": [{"label": "~/tools/jobs", "bytes": 855 * 2 ** 20, "why": None}, {"label": "~/tools/jobs-backups", "bytes": None, "why": None}], "others": [{"name": "D:", "total": 446 * G, "free": 313 * G}], "unreadable": [], "partial": 0}
DISK = {"label": "/share", "members": NAMES, "total": 5018 * G, "free": 410 * G, "read": NOW - 3600, "tried": NOW - 3600, "scanned_by": "alpha", "root": "~/work",
        "yours": {"bytes": 310 * G, "at": NOW - 3600, "unreadable": 0}, "note": None,
        "folders": [{"label": a, "bytes": int(b * G)} for a, b in [("environments", 17.4), ("code copies", 0.4), ("results, run folders", 41), ("rest of your files", 251.2)]]}
DOC = {"pc": PC, "machines_listed": True, "cluster": {"machines": {n: {"disk": "filer:/x", "tried": NOW, "error": None} for n in NAMES}, "disks": {"filer:/x": DISK}, "error": None}}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--web", default=str(HERE.parents[1] / "web"))
    ap.add_argument("--shots")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    stub_server.SIDE["/api/cluster/nodes"] = NODES
    stub_server.SIDE["/api/storage"] = DOC
    srv = ThreadingHTTPServer(("127.0.0.1", 0), stub_server.handler(Path(a.web), stub_server.goldens()))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{srv.server_address[1]}/"
    fails: list[str] = []

    def want(ok: bool, what: str) -> None:
        print(("ok    " if ok else "FAIL  ") + what, flush=True)
        if not ok:
            fails.append(what)

    def widths(pg, root: str) -> list[list[float]]:
        """Of each bar under `root`: its width, yours, others."""
        return pg.eval_on_selector_all(root, """(bars) => bars.map((b) => {
            const w = (s) => { const e = b.querySelector(s); return e ? e.getBoundingClientRect().width : 0; };
            const svg = b.tagName.toLowerCase() !== "span";
            return [svg ? w(".st-trk") : b.getBoundingClientRect().width, w(".st-you"), w(".st-oth")]; })""")

    def true_to(got: list[float], total: int, free: int, yours: int, what: str) -> None:
        whole, you, oth = got
        exp = (whole * yours / total, whole * (total - free - yours) / total)
        want(whole > 100 and abs(you - exp[0]) <= 1 and abs(oth - exp[1]) <= 1, f"{what}: yours {you:.1f} px of {exp[0]:.1f}, others {oth:.1f} of {exp[1]:.1f}, whole {whole:.0f}")

    def sideways(pg, what: str) -> None:
        over = pg.evaluate("() => [document.documentElement.scrollWidth - innerWidth, ...[document.getElementById('sh-body')].map((e) => e ? e.scrollWidth - e.clientWidth : 0)]")
        want(max(over) <= 0, f"no sideways scroll {what} ({over})")

    with sync_playwright() as p:
        br = p.chromium.launch()
        pg = br.new_context(viewport={"width": 390, "height": 760}, device_scale_factor=2, color_scheme="dark", service_workers="block").new_page()
        errors: list[str] = []
        pg.on("pageerror", lambda e: errors.append(str(e)))
        pg.goto(url)
        pg.wait_for_selector("#st-pc .st-card")
        pg.wait_for_selector("#cl-map .st-row")
        pg.wait_for_timeout(1500)
        true_to(widths(pg, "#st-pc .st-bar")[0], PC["total"], PC["free"], PC["yours"], "this PC's card")
        true_to(widths(pg, "#cl-map .st-row")[0], DISK["total"], DISK["free"], DISK["yours"]["bytes"], "the cluster's one bar")
        want(pg.locator("#cl-map .st-row").count() == 1, "one bar for the four machines that share a disk")
        text = pg.inner_text("#st-pc")
        want(all(s in text for s in ("yours 744 GB", "other 178", "free 30", "952 GB")) and "ago" not in text, f"the card's words, with no age while the figures are fresh: {text!r}")
        cl = pg.text_content("#cl-map")
        want("free 0.4 TB" in cl and "ago" not in cl, f"the shared bar counts a TB disk in TB, with no age while fresh: {cl[:200]!r}")
        sideways(pg, "on the Map")
        if a.shots:
            pg.screenshot(path=f"{a.shots}/mapstore_map_fake.png", full_page=True)
        pg.click("#cl-map .st-row")
        pg.wait_for_selector("#store-body .st-row2")
        pg.wait_for_timeout(600)
        body = pg.inner_text("#store-body")
        want(all(s in body for s in ("/share: homes, same disk on all four", "environments", "rest of your files", "251 GB", "410 MB")), f"the cluster sheet's words: {body!r}")
        true_to(widths(pg, "#store-body .st-bar")[0], DISK["total"], DISK["free"], DISK["yours"]["bytes"], "the cluster sheet's bar")
        sideways(pg, "in the cluster sheet")
        if a.shots:
            pg.screenshot(path=f"{a.shots}/mapstore_sheet_cluster_fake.png")
        pg.click("#sh-x")
        pg.wait_for_timeout(600)
        pg.click("#st-pc .st-card")
        pg.wait_for_selector("#store-body .st-row2")
        pg.wait_for_timeout(600)
        true_to(widths(pg, "#store-body .st-bar")[0], PC["total"], PC["free"], PC["yours"], "the PC sheet's bar")
        rows = pg.eval_on_selector_all("#store-body .st-row2", "(rs) => rs.map((r) => [r.querySelector('.st-pb').getBoundingClientRect().width, (r.querySelector('i') || {getBoundingClientRect: () => ({width: 0})}).getBoundingClientRect().width])")
        want(all(abs(rows[i][1] - rows[i][0] * b / 744) <= 1 for i, (_, b) in enumerate(PARTS)), f"the PC sheet's rows are as long as their bytes against yours: {rows[:5]}")
        sideways(pg, "in the PC sheet")
        if a.shots:
            pg.screenshot(path=f"{a.shots}/mapstore_sheet_fake.png")
        # new figures: the sheet stays, and stays where it was
        pg.set_viewport_size({"width": 390, "height": 500})
        pg.wait_for_timeout(300)
        before = pg.evaluate("() => { const b = document.getElementById('sh-body'); b.scrollTop = 150; return b.scrollTop; }")
        stub_server.SIDE["/api/storage"] = {**DOC, "pc": {**PC, "at": NOW - 3 * 86400}}
        stub_server.SIDE_VERS["storage_ver"] = "v2"
        pg.wait_for_function("() => document.getElementById('store-body').textContent.includes('out of date')", timeout=5000)
        after = pg.evaluate("() => document.getElementById('sh-body').scrollTop")
        want(before > 0 and after == before, f"a redraw keeps the sheet open at its place ({before} -> {after})")
        pg.click("#sh-x")
        pg.wait_for_timeout(600)
        # never scanned: no figure of yours
        never = {**DISK, "yours": None, "folders": [], "tried": None}
        stub_server.SIDE["/api/storage"] = {**DOC, "pc": {**PC, "yours": None, "at": None, "why": "not measured yet", "parts": []}, "cluster": {**DOC["cluster"], "disks": {"filer:/x": never}}}
        stub_server.SIDE_VERS["storage_ver"] = "v3"
        pg.wait_for_function("() => document.querySelector('#st-pc').textContent.includes('not measured yet')", timeout=5000)
        want("yours: not measured yet" in pg.text_content("#cl-map") and pg.locator("#cl-map .st-yt").count() == 0 and widths(pg, "#cl-map .st-row")[0][1] == 0, "a disk never scanned says so and draws no figure of yours")
        stub_server.SIDE["/api/storage"] = {**DOC, "pc": {**PC, "at": NOW}, "cluster": {"machines": {"alpha": {"disk": None, "tried": NOW, "error": "not reachable: ssh: connect to host alpha.example port 22: No route to host (made up)"}}, "disks": {}, "error": None}}
        stub_server.SIDE_VERS["storage_ver"] = "v4"
        pg.wait_for_function("() => document.querySelector('#cl-map').textContent.includes('cluster not reachable')", timeout=5000)
        want(pg.locator("#cl-map .st-unread").count() == 1, "no reading at all is a dashed bar that says why")
        want(pg.text_content("#cl-map").count("CLUSTER") == 1, "the cluster is named once over that bar")
        want(all(s in pg.text_content("#cl-map") for s in ("No route", "(made up)")), "the cause is on the Map, on its lines")
        sideways(pg, "with a long cause on the Map")
        if a.shots:
            pg.screenshot(path=f"{a.shots}/mapstore_unreachable_fake.png", full_page=True)
        # one machine never read beside a disk that was: both are shown, the unread one with its cause
        stub_server.SIDE["/api/storage"] = {**DOC, "pc": {**PC, "unreadable": [{"name": "F:", "why": "statvfs failed: made up"}], "partial": 4,
                                            "folders": [{"label": "~/tools/jobs", "bytes": None, "why": "permission denied (made up)"}]},
                                            "cluster": {**DOC["cluster"], "machines": {**DOC["cluster"]["machines"], "omega": {"disk": None, "tried": NOW, "error": "df failed (exit 1): stale file handle (made up)"}}}}
        stub_server.SIDE_VERS["storage_ver"] = "v5"
        pg.wait_for_function("() => document.querySelector('#cl-map').textContent.includes('stale file handle')", timeout=5000)
        want(pg.locator("#cl-map .st-row .st-you").count() == 1 and pg.locator("#cl-map .st-unread").count() == 1, "the read disk's bar and the unread machine's dashed bar")
        card = pg.inner_text("#st-pc")
        want(all(s in card for s in ("F:", "statvfs failed: made up", "partial, 4 folders not readable")), f"an unreadable drive and a partial scan are on the card: {card!r}")
        sideways(pg, "with an unreadable drive")
        if a.shots:
            pg.screenshot(path=f"{a.shots}/mapstore_unreadable_fake.png", full_page=True)
        pg.click("#st-pc .st-card")
        pg.wait_for_selector("#store-body .st-row2")
        body = pg.inner_text("#store-body")
        want("statvfs failed: made up" in body and "permission denied (made up)" in body and "< 256 MB" not in body, f"the sheet gives each cause, and no size for an unreadable folder: {body!r}")
        pg.click("#sh-x")
        pg.wait_for_timeout(600)
        pg.click("#cl-map .st-gone")
        pg.wait_for_function("() => document.getElementById('store-body').textContent.includes('stale file handle')", timeout=5000)
        pg.click("#sh-x")
        want(not errors, f"no JavaScript error {errors}")
        br.close()
    srv.shutdown()
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
