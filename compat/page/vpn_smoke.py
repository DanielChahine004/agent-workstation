#!/usr/bin/env python3
"""Page smoke of the VPN line in Machine -> Setup -> Other machines, at 375 and 390 px, in each of its forms, and on the Map beside the cluster (the label on the link to it, and before the not-reachable line).

    vpn_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]

Each form is a `job serve` on its own scratch folder with a stand-in for the Windows Python (never a real VPN) and a stand-in ssh.
A waiting `--on` job is added to the status answer the page gets (the server's own jobs are not touched).
Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, re, shutil, stat, subprocess, sys, tempfile, time
from pathlib import Path


def exe(path, body):
    path.write_text(body)
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


def server(job, tmp, name, vpn, answer, history=()):
    d = tmp / name
    (d / "state").mkdir(parents=True)
    (d / "home").mkdir()
    (d / "bin").mkdir()
    (d / "answer").write_text(answer)
    exe(d / "bin" / "ssh", "#!/bin/sh\nexit 0\n")
    exe(d / "python.exe", f"""#!/bin/sh
case "$3" in *version_info*) echo True; exit 0;; esac
read -r first < '{d}/answer'
case "$first" in FAIL*) echo "$first" >&2; exit 3;; esac
cat '{d}/answer'
""")
    (d / "machines.toml").write_text('[node1]\nssh = "node1"\nroot = "~/work"\n[node2]\nssh = "node2"\nroot = "~/work"\n')
    (d / "config.toml").write_text(f'win_python = "{d}/python.exe"\nmachines_file = "{d}/machines.toml"\n{vpn}')
    if history:
        (d / "state" / "vpn.json").write_text(json.dumps({"session": None, "history": [{"start": 0, "end": n, "length_s": n} for n in history]}))
    env = dict(os.environ, HOME=str(d / "home"), JOBS_STATE=str(d / "state"), JOB_CONFIG=str(d / "config.toml"), JOBRS_TEST_UNITS="1",
               JOBRS_TEST_OUTSIDE="vpn", JOB_BACKUPS=str(d / "backups"), PATH=f"{d}/bin:/usr/bin:/bin", TZ="UTC")
    srv = subprocess.Popen([job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
    assert port != 8765
    return srv, f"http://127.0.0.1:{port}"


def add_cluster_job(pg):
    """The status answer the page gets, with one waiting `--on` job added (the server's own jobs are not touched)."""
    def handle(route):
        r = route.fetch(url=route.request.url.split("?")[0], headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})
        st = r.json()
        st["jobs"].append({"id": "j1", "name": "demo", "state": "waiting", "on": "node1", "node": "node1", "node_place": 1, "project": "demo", "cmd": "true", "cwd": "/tmp", "queued_at": time.time()})
        route.fulfill(response=r, json=st)
    pg.route(re.compile(r"/api/status(\?|$)"), handle)


CHANGED = "changed by the check"


def change_setup(pg):
    """The setup answer the page gets; once the returned list is filled, the first machine's state differs, as when a late
    reachability check ends: Setup is then drawn again."""
    changed = []
    def handle(route):
        r = route.fetch()
        d = r.json()
        if changed:
            d["machines"][0].update(ok=False, state=CHANGED)
        route.fulfill(response=r, json=d)
    pg.route(re.compile(r"/api/setup(\?|$)"), handle)
    return changed


def close(pg, ctx):
    pg.unroute_all(behavior="ignoreErrors")   # a setup or status answer may still be on its way
    ctx.close()


def nodes_answer(reachable):
    def handle(route):
        node = {"ok": True, "load": 30.0, "threads": 64, "mem_total": 256 << 30, "mem_free": 200 << 30, "disks": [], "shared": [], "cpu_model": "Example CPU",
                "users": ["you"], "gpus": [], "cpu_users": [], "mem_users": [], "last_seen": time.time()}
        if not reachable:
            node = {"ok": False, "err": "timed out", "last_seen": time.time() - 600}
        route.fulfill(status=200, content_type="application/json",
                      body=json.dumps({"t": time.time(), "nodes": {"node1": node, "node2": node}, "cluster_nodes": ["node1", "node2"], "cluster_label": "LAB CLUSTER"}))
    return handle


# what the Map's cluster block shows: the VPN words (label on the link, or before the not-reachable line), the tapped detail,
# whether the words are in the warning colour, and whether a 90 px button fits left of the link without moving anything
MAP_JS = """(() => {
  const host = document.getElementById('cl-map'), svg = host && host.querySelector('svg:not(.st-only)'), off = host && host.querySelector('.cl-off');
  const i = document.createElement('i'); i.style.color = 'var(--queue)'; document.body.appendChild(i); const amber = getComputedStyle(i).color; i.remove();
  const word = host && host.querySelector('.cl-vpnt'), det = host && host.querySelector('.cl-vpnd');
  const shown = word ? word.querySelector('text') || word : svg && svg.querySelector(':scope > text[y="17.0"]');   // without [vpn]: the bare word
  let line = null;
  if (off) { const c = off.cloneNode(true); c.querySelectorAll('.cl-vpnd').forEach((e) => e.remove()); line = c.textContent; }
  let room = null;
  if (svg) {
    const m = svg.getScreenCTM(), link = svg.querySelector('.cl-vpn').getBoundingClientRect();
    const b = { left: link.left - 98, right: link.left - 8, top: m.f, bottom: m.f + 30 * m.d };
    room = b.left >= svg.getBoundingClientRect().left && ![...svg.querySelectorAll('text, rect, path, circle, line')].some((e) => {
      const r = e.getBoundingClientRect(); return r.width && r.right > b.left && r.left < b.right && r.bottom > b.top && r.top < b.bottom; });
  }
  return { label: svg && shown ? shown.textContent : null, off: line, detail: det ? [...(det.querySelectorAll('text').length ? det.querySelectorAll('text') : det.children)].map((e) => e.textContent) : null,
    viewBox: svg ? svg.getAttribute('viewBox') : null, right: shown && svg ? shown.getBoundingClientRect().right : 0, room,
    amber: !!shown && (svg ? getComputedStyle(shown).fill : getComputedStyle(shown).color) === amber,
    wide: document.documentElement.scrollWidth - innerWidth };
})()"""


def clock(t):
    """The page's words for a time (UTC here): `HH:MM`, with the weekday when not today."""
    g, now = time.gmtime(t), time.gmtime()
    hm = time.strftime("%H:%M", g)
    return hm if g[:3] == now[:3] else time.strftime("%a ", g) + hm


def map_checks(br, job, tmp, errors, shots):
    """The Map's cluster block: the VPN's time left on the link to the cluster, a tap for its end and start, amber when it
    ends within 30 min, has passed its limit, or is down while a cluster job waits."""
    VPN = '[vpn]\nprocess = "tunnel"\n'
    gone = r"cluster not reachable · last seen \d\d:\d\d"
    cases = []

    def case(name, limit=None, ago=22325, down=False, fail=False, novpn=False, onjob=False, reachable=True, label=None, off=None, amber=False, detail=None):
        # `ago`: how long the fake tunnel process has run; `detail(start)`: the tapped lines, worked out here from start and limit
        cases.append((name, limit, ago, down, fail, novpn, onjob, reachable, label, off, amber, detail))

    began = lambda t: f"began {re.escape(clock(t))}"
    ends = lambda n: (lambda t: [f"ends {re.escape(clock(t + n))}", began(t)])
    seen = lambda t: [r"seen since (\w{3} )?\d\d:\d\d"]
    case("up", label=r"VPN up 6 h 12 min", detail=lambda t: [began(t)])
    # 15 h 15 min less 6 h 12 min 5 s is 9 h 2 min 55 s
    case("left", limit="15h15m", label=r"VPN 9 h 0[12] min left", detail=ends(54900))
    case("left_32", limit="12h", ago=43200 - 1920 - 30, label=r"VPN (32|31) min left", detail=ends(43200))
    case("last_30", limit="12h", ago=43200 - 1755, label=r"VPN 2[6-9] min left", amber=True, detail=ends(43200))
    case("ended", limit="6h", label=r"VPN past its 6 h limit", amber=True, detail=lambda t: [f"limit ended {re.escape(clock(t + 21600))}", began(t)])
    case("down", down=True, reachable=False, off="VPN off · " + gone, detail=seen)
    case("down_job", down=True, onjob=True, reachable=False, off="VPN off · " + gone, amber=True, detail=seen)
    case("down_reachable", down=True, label=r"VPN off", detail=seen)
    case("down_reachable_job", down=True, onjob=True, label=r"VPN off", amber=True, detail=seen)
    case("up_gone", limit="15h15m", reachable=False, off=r"VPN 9 h 0[12] min left · " + gone, detail=ends(54900))
    case("unknown", fail=True, onjob=True, label=r"VPN unknown")
    case("absent", novpn=True, onjob=True, label=r"VPN")
    case("absent_nojob", novpn=True, label=r"VPN")
    case("absent_gone", novpn=True, onjob=True, reachable=False, off=gone)
    bad, boxes = [], {}
    for name, limit, ago, down, fail, novpn, onjob, reachable, label, off, amber, detail in cases:
        start = int(time.time()) - ago
        answer = "FAIL access is denied" if fail else json.dumps({"process_start": None if down else start})
        vpn = "" if novpn else VPN + (f'limit = "{limit}"\n' if limit else "")
        srv, base = server(job, tmp, "map_" + name, 'cluster_nodes = ["node1", "node2"]\n' + vpn, answer)
        try:
            for width in (375, 390):
                ctx = br.new_context(viewport={"width": width, "height": 844}, timezone_id="UTC", service_workers="block")
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
                if onjob:
                    add_cluster_job(pg)
                pg.route("**/api/cluster/nodes*", nodes_answer(reachable))
                pg.goto(base + "/#map", wait_until="load")
                pg.wait_for_selector("#cl-map svg, #cl-map .cl-off", timeout=60000)

                def fits(got, opened):
                    text = got["off"] if off else got["label"]
                    if text is None or not re.fullmatch(off or label, text) or got["amber"] != amber or (got["off"] is None) != (off is None):
                        return False
                    if not opened:
                        return got["detail"] is None
                    want = detail(start)
                    return got["detail"] is not None and len(got["detail"]) == len(want) and all(re.fullmatch(w, g) for w, g in zip(want, got["detail"]))

                def settle(opened, what):
                    t0 = time.time()
                    while not fits(got := pg.evaluate(MAP_JS), opened) and time.time() - t0 < 15:
                        pg.wait_for_timeout(200)
                    if not fits(got, opened):
                        bad.append(f"map {name} {width} {what}: {got}, want {off or label!r}, amber {amber}, detail {detail and opened and detail(start)}")
                    if got["wide"] > 1 or got["right"] > width:
                        bad.append(f"map {name} {width} {what}: too wide {got}")
                    return got

                def poll():   # the status and the node sample arrive again, and the block is drawn from them
                    for url in (r"/api/status", r"/api/cluster/nodes"):
                        with pg.expect_response(re.compile(url), timeout=30000):
                            pass
                    pg.wait_for_timeout(300)

                got = settle(False, "shown")
                boxes[name, width] = got["viewBox"]
                if got["room"] is False:
                    bad.append(f"map {name} {width}: no room for a 90 px button left of the link")
                if detail and pg.query_selector("#cl-map .cl-vpnt"):
                    pg.click("#cl-map .cl-vpnt", timeout=10000)
                    opened = settle(True, "tapped")
                    if opened["viewBox"] != got["viewBox"]:
                        bad.append(f"map {name} {width}: the tap changed the drawing size")
                    poll()
                    settle(True, "after a poll")
                    if shots and width == 390 and name == "left":
                        pg.locator("#cl-map").screenshot(path=str(Path(shots) / "vpnup_tapped_390.png"))
                    pg.click("#cl-map .cl-vpnt", timeout=10000)
                    settle(False, "tapped again")
                    pg.focus("#cl-map .cl-vpnt")
                    pg.keyboard.press("Enter")
                    settle(True, "opened by key")
                elif detail:
                    bad.append(f"map {name} {width}: nothing to tap")
                else:
                    poll()
                    settle(False, "after a poll")
                ctx.close()
        finally:
            srv.kill()
            srv.wait()
    for width in (375, 390):   # the VPN words move nothing: the same drawing size as without [vpn]
        for name, without in (("left", "absent_nojob"), ("down_reachable_job", "absent")):   # alike but for [vpn]
            if boxes.get((without, width)) is None or boxes.get((name, width)) != boxes.get((without, width)):
                bad.append(f"map {width} {name}: the drawing changed size: {boxes}")
    return bad, [c[0] for c in cases]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save vpnup_390.png, vpnup_down_390.png (Setup) and vpnup_tapped_390.png (the Map's cluster section, tapped) here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="vpn_smoke_"))
    start = int(time.time()) - 22320 - 5  # 6 h 12 min ago; the cases below allow up to 3 min more, since a loaded machine takes that long to reach them
    up = json.dumps({"process_start": start})
    down = json.dumps({"process_start": None})
    t = r"\d\d:\d\d"
    day = r"(?:[A-Z][a-z]{2} )?"
    VPN = '[vpn]\nprocess = "tunnel"\n'
    # name, config, reader's answer, history, waiting --on job, expected line (None: no line), warning colour, screenshot
    cases = [
        ("up", VPN, up, (), False, rf"VPN up 6 h 1[2-5] min \(since {day}{t}\)", False, "vpnup_390.png"),
        ("limit", VPN + 'limit = "12h"\n', up, (43080,), False, rf"VPN up 6 h 1[2-5] min \(since {day}{t}\), about 5 h 4[4-8] min left", False, None),
        ("over", VPN + 'limit = "6h"\n', up, (), False, rf"VPN up 6 h 1[2-5] min \(since {day}{t}\), past its 6 h limit", False, None),
        ("history", VPN, up, (43080,), False, rf"VPN up 6 h 1[2-5] min \(since {day}{t}\), last session ended after 11 h 58 min", False, None),
        ("down", VPN, down, (), False, rf"VPN down \(seen since {day}{t}\)", False, None),
        ("down_job", VPN, down, (), True, rf"VPN down \(seen since {day}{t}\)", True, "vpnup_down_390.png"),
        ("unknown", VPN, "FAIL access is denied", (), False, r"VPN state unknown: .*access is denied.*", False, None),
        ("absent", "", up, (), False, None, False, None),
    ]
    bad, errors = [], []
    try:
        with sync_playwright() as p:
            br = p.chromium.launch()
            for name, vpn, answer, hist, onjob, want, warn, shot in cases:
                srv, base = server(a.job, tmp, name, vpn, answer, hist)
                try:
                    for width in (375, 390):
                        ctx = br.new_context(viewport={"width": width, "height": 844}, timezone_id="UTC", service_workers="block")
                        pg = ctx.new_page()
                        pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
                        if onjob:
                            add_cluster_job(pg)
                        changed = change_setup(pg)
                        pg.goto(base + "/#setup", wait_until="load")
                        pg.wait_for_selector('#sec-setup .su-row[data-su="node2"] .su-mark.ok', timeout=60000)
                        if want is None:
                            seen = pg.evaluate("[...document.querySelectorAll('#sec-setup *')].some(e => !e.children.length && /VPN/.test(e.textContent) && e.getClientRects().length)")
                            if seen:
                                bad.append(f"{name} {width}: a VPN line shows without [vpn]")
                            close(pg, ctx)
                            continue
                        try:
                            pg.wait_for_function("re => { const e = document.getElementById('su-vpn'); return e && !e.hidden && new RegExp('^' + re + '$').test(e.textContent); }", arg=want, timeout=30000)
                        except Exception:
                            bad.append(f"{name} {width}: line is {pg.evaluate('(document.getElementById(`su-vpn`) || {}).textContent')!r}, want {want!r}")
                            close(pg, ctx)
                            continue
                        is_warn = pg.evaluate("(() => { const e = document.getElementById('su-vpn'), p = document.createElement('i'); p.style.color = 'var(--queue)'; document.body.appendChild(p); const w = getComputedStyle(p).color; p.remove(); return getComputedStyle(e).color === w; })()")
                        if is_warn != warn:
                            bad.append(f"{name} {width}: warning colour is {is_warn}, want {warn}")
                        # the line survives the polls' redraws
                        pg.evaluate("window.__vpnEl = document.getElementById('su-vpn')")
                        kept = "window.__vpnEl === document.getElementById('su-vpn') && !window.__vpnEl.hidden"
                        with pg.expect_response(re.compile(r"/api/status"), timeout=30000):
                            pass
                        pg.wait_for_timeout(300)   # the page draws the answer after it arrives
                        if not pg.evaluate(kept):
                            bad.append(f"{name} {width}: the line was rebuilt or hidden by a poll")
                        # and a redraw of the whole Setup panel
                        changed.append(True)
                        pg.wait_for_function("s => { const e = document.querySelector('#sec-setup .su-row[data-su=\"node1\"] .su-state'); return e && e.textContent === s; }", arg=CHANGED, timeout=30000)
                        if not pg.evaluate(kept):
                            bad.append(f"{name} {width}: the line was rebuilt or hidden by a redraw of Setup")
                        if not pg.evaluate("document.documentElement.scrollWidth <= innerWidth + 1"):
                            bad.append(f"{name} {width}: sideways scroll")
                        if shot and a.shots and width == 390:
                            box = pg.evaluate("(() => { const v = document.getElementById('su-vpn'), n = document.querySelector('.su-row[data-su=\"node2\"]'), h = v.previousElementSibling; const top = h.getBoundingClientRect().top + scrollY - 8; return { x: 0, y: top, width: innerWidth, height: n.getBoundingClientRect().bottom + scrollY - top + 8 }; })()")
                            pg.screenshot(path=str(Path(a.shots) / shot), clip=box, full_page=True)
                        close(pg, ctx)
                finally:
                    srv.kill()
                    srv.wait()
            map_bad, map_cases = map_checks(br, a.job, tmp, errors, a.shots)
            bad += map_bad
            br.close()
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print(json.dumps({"cases": [c[0] for c in cases], "map_cases": map_cases, "failed": bad, "js_errors": errors}, indent=1))
    return 1 if bad or errors else 0


if __name__ == "__main__":
    sys.exit(main())
