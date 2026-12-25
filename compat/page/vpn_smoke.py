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
        r = route.fetch(url=route.request.url.split("?")[0])
        st = r.json()
        st["jobs"].append({"id": "j1", "name": "demo", "state": "waiting", "on": "node1", "node": "node1", "node_place": 1, "project": "demo", "cmd": "true", "cwd": "/tmp", "queued_at": time.time()})
        route.fulfill(response=r, json=st)
    pg.route(re.compile(r"/api/status(\?|$)"), handle)


def nodes_answer(reachable):
    def handle(route):
        node = {"ok": True, "load": 30.0, "threads": 64, "mem_total": 256 << 30, "mem_free": 200 << 30, "disks": [], "shared": [], "cpu_model": "Example CPU",
                "users": ["you"], "gpus": [], "cpu_users": [], "mem_users": [], "last_seen": time.time()}
        if not reachable:
            node = {"ok": False, "err": "timed out", "last_seen": time.time() - 600}
        route.fulfill(status=200, content_type="application/json",
                      body=json.dumps({"t": time.time(), "nodes": {"node1": node, "node2": node}, "cluster_nodes": ["node1", "node2"], "cluster_label": "LAB CLUSTER"}))
    return handle


# what the Map's cluster block shows: the label on the link to the cluster, or the not-reachable line, and whether either is amber
MAP_JS = """(() => {
  const host = document.getElementById('cl-map'), svg = host && host.querySelector('svg'), off = host && host.querySelector('.cl-off');
  const i = document.createElement('i'); i.style.color = 'var(--queue)'; document.body.appendChild(i); const amber = getComputedStyle(i).color; i.remove();
  const label = svg && [...svg.querySelectorAll(':scope > text')].find((t) => t.getAttribute('y') === '17');
  const head = off && off.querySelector('b');
  return { label: label ? label.textContent : null, off: off ? off.textContent : null, viewBox: svg ? svg.getAttribute('viewBox') : null,
    right: label ? label.getBBox().x + label.getBBox().width : 0,
    amber: (!!label && getComputedStyle(label).fill === amber) || (!!head && getComputedStyle(head).color === amber),
    wide: document.documentElement.scrollWidth - innerWidth };
})()"""


def map_checks(br, job, tmp, errors):
    """The Map's cluster block: the VPN's time on the link to the cluster, `VPN down` before the not-reachable line."""
    now = int(time.time())
    up = json.dumps({"process_start": now - 22320 - 5})
    short = json.dumps({"process_start": now - 300})
    down = json.dumps({"process_start": None})
    VPN = '[vpn]\nprocess = "tunnel"\n'
    gone = r"cluster not reachable · last seen \d\d:\d\d"
    # name, [vpn] config, reader's answer, waiting job, nodes reachable, label, not-reachable line, amber
    cases = [
        ("up", VPN, up, False, True, r"VPN up 6 h 12 min", None, False),
        ("limit_no_room", VPN + 'limit = "12h"\n', up, False, True, r"VPN up 6 h 12 min", None, False),
        ("limit_fits", VPN + 'limit = "1h"\n', short, False, True, r"VPN up 5 min, about 5[345] min left", None, False),
        ("down", VPN, down, False, False, None, "VPN down · " + gone, False),
        ("down_job", VPN, down, True, False, None, "VPN down · " + gone, True),
        ("down_reachable_job", VPN, down, True, True, r"VPN down", None, True),
        ("unknown", VPN, "FAIL access is denied", True, True, r"VPN unknown", None, False),
        ("absent", "", up, True, True, r"VPN", None, False),
        ("absent_gone", "", up, True, False, None, gone, False),
    ]
    bad, boxes = [], {}
    for name, vpn, answer, onjob, reachable, label, off, amber in cases:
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

                def right(got):
                    text = got["off"] if off else got["label"]
                    return text is not None and re.fullmatch(off or label, text) and got["amber"] == amber and (got["off"] is None) == (off is None)
                t0 = time.time()
                while not right(got := pg.evaluate(MAP_JS)) and time.time() - t0 < 30:
                    pg.wait_for_timeout(200)
                if not right(got):
                    bad.append(f"map {name} {width}: {got}, want label {label!r} or line {off!r}, amber {amber}")
                else:
                    with pg.expect_response(re.compile(r"/api/status"), timeout=30000):
                        pass
                    pg.wait_for_timeout(300)
                    if not right(again := pg.evaluate(MAP_JS)):
                        bad.append(f"map {name} {width}: after a poll {again}")
                if got["wide"] > 1 or got["right"] > 390:
                    bad.append(f"map {name} {width}: too wide {got}")
                boxes[name, width] = got["viewBox"]
                ctx.close()
        finally:
            srv.kill()
            srv.wait()
    for width in (375, 390):   # the VPN words move nothing: the same drawing size as without [vpn]
        if boxes.get(("absent", width)) is None or boxes.get(("down_reachable_job", width)) != boxes.get(("absent", width)):
            bad.append(f"map {width}: the drawing changed size: {boxes}")
    return bad, [c[0] for c in cases]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save vpnup_390.png and vpnup_down_390.png (the cluster section) here")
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
                        ctx = br.new_context(viewport={"width": width, "height": 844}, timezone_id="UTC")
                        pg = ctx.new_page()
                        pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
                        if onjob:
                            add_cluster_job(pg)
                        pg.goto(base + "/#setup", wait_until="load")
                        pg.wait_for_selector('#sec-setup .su-row[data-su="node2"] .su-mark.ok', timeout=60000)
                        if want is None:
                            seen = pg.evaluate("[...document.querySelectorAll('#sec-setup *')].some(e => !e.children.length && /VPN/.test(e.textContent) && e.getClientRects().length)")
                            if seen:
                                bad.append(f"{name} {width}: a VPN line shows without [vpn]")
                            ctx.close()
                            continue
                        try:
                            pg.wait_for_function("re => { const e = document.getElementById('su-vpn'); return e && !e.hidden && new RegExp('^' + re + '$').test(e.textContent); }", arg=want, timeout=30000)
                        except Exception:
                            bad.append(f"{name} {width}: line is {pg.evaluate('(document.getElementById(`su-vpn`) || {}).textContent')!r}, want {want!r}")
                            ctx.close()
                            continue
                        is_warn = pg.evaluate("(() => { const e = document.getElementById('su-vpn'), p = document.createElement('i'); p.style.color = 'var(--queue)'; document.body.appendChild(p); const w = getComputedStyle(p).color; p.remove(); return getComputedStyle(e).color === w; })()")
                        if is_warn != warn:
                            bad.append(f"{name} {width}: warning colour is {is_warn}, want {warn}")
                        # the line survives the polls' redraws
                        pg.evaluate("window.__vpnEl = document.getElementById('su-vpn')")
                        with pg.expect_response(re.compile(r"/api/status"), timeout=30000):
                            pass
                        if not pg.evaluate("window.__vpnEl === document.getElementById('su-vpn') && !window.__vpnEl.hidden"):
                            bad.append(f"{name} {width}: the line was rebuilt or hidden by a poll")
                        if not pg.evaluate("document.documentElement.scrollWidth <= innerWidth + 1"):
                            bad.append(f"{name} {width}: sideways scroll")
                        if shot and a.shots and width == 390:
                            box = pg.evaluate("(() => { const v = document.getElementById('su-vpn'), n = document.querySelector('.su-row[data-su=\"node2\"]'), h = v.previousElementSibling; const top = h.getBoundingClientRect().top + scrollY - 8; return { x: 0, y: top, width: innerWidth, height: n.getBoundingClientRect().bottom + scrollY - top + 8 }; })()")
                            pg.screenshot(path=str(Path(a.shots) / shot), clip=box, full_page=True)
                        ctx.close()
                finally:
                    srv.kill()
                    srv.wait()
            map_bad, map_cases = map_checks(br, a.job, tmp, errors)
            bad += map_bad
            br.close()
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print(json.dumps({"cases": [c[0] for c in cases], "map_cases": map_cases, "failed": bad, "js_errors": errors}, indent=1))
    return 1 if bad or errors else 0


if __name__ == "__main__":
    sys.exit(main())
