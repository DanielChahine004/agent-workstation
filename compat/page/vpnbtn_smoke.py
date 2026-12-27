#!/usr/bin/env python3
"""Page smoke of the VPN Reconnect button (config `[vpn] reconnect_cmd`) at 390 px: on the Map's VPN line, on the Waiting item, the
link on the VPN news line and the address a push opens; the tap, the run's states, polls and redraws. The sign-in link only on the
machine that runs the dashboard (127.0.0.1); under another host name (PHONE_HOST, mapped to 127.0.0.1 by the browser) plain words.

    vpnbtn_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]

Each server has its own scratch folder, a stand-in for the Windows Python and a stand-in for the Windows helper (a script whose
answers this test sets). Never a real VPN, never a real Windows program.
"""
import argparse, base64, json, os, shutil, stat, subprocess, sys, tempfile, time
from pathlib import Path

WIDTH = 390
PHONE_HOST = "phone.example.ts.net"   # a host name the server accepts that is not this machine: how a phone opens the dashboard
AT_PC = "Sign in to the VPN at the PC"


def exe(path: Path, body: str) -> None:
    """Write an executable script."""
    path.write_text(body)
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


def line(state: str, step: str | None = None, run: int = 1, **more: object) -> str:
    """One line as the helper prints it, every field present."""
    v = {"state": state, "step": step, "since": time.time(), "handed_over_at": None, "ends_at": None, "error": None, "do": None, "run": run}
    v.update(more)
    return json.dumps(v)


def say(d: Path, what: str, text: str, rc: int = 0) -> None:
    """Set what the fake helper prints and exits with for `start` or `status`."""
    (d / (what + ".tmp")).write_text(text + "\n")
    (d / (what + ".rc")).write_text(str(rc))
    os.replace(d / (what + ".tmp"), d / what)


class Server:
    def __init__(self, job, tmp, name, reconnect=True, process_start=None, extra="", jobs=True):
        self.d = d = tmp / name
        for x in ("state/jobs", "home", "bin"):
            (d / x).mkdir(parents=True)
        (d / "answer").write_text(json.dumps({"process_start": process_start}))
        exe(d / "bin" / "ssh", "#!/bin/sh\nexit 0\n")
        exe(d / "python.exe", f"""#!/bin/sh
case "$3" in *version_info*) echo True; exit 0;; esac
cat '{d}/answer'
""")
        exe(d / "helper.exe", f"""#!/bin/sh
d='{d}'
echo "$*" >> "$d/calls"
cat "$d/$2"
exit "$(cat "$d/$2.rc")"
""")
        say(d, "status", line("idle"))
        say(d, "start", line("running", "okta", 2))
        (d / "machines.toml").write_text('[node1]\nssh = "node1"\nroot = "~/work"\n')
        vpn = '[vpn]\nprocess = "tunnel"\nsignin_url = "https://vpn.example.org/signin"\n' + extra
        if reconnect:
            vpn += f'reconnect_cmd = "{d}/helper.exe"\nreconnect_token_file = "{d}/token"\n'
        (d / "config.toml").write_text(f'win_python = "{d}/python.exe"\nmachines_file = "{d}/machines.toml"\ncluster_nodes = ["node1"]\n{vpn}')
        if process_start is None:   # it was up an hour ago: the reading of "down" makes the news line
            t = time.time()
            (d / "state" / "vpn.json").write_text(json.dumps({"session": {"up": True, "since": t - 3600, "exact": True, "seen": t - 5}, "history": []}))
        if jobs:   # a cluster job that waits: the Waiting on you item
            (d / "state/jobs/0101-000001-bbbb.json").write_text(json.dumps({"id": "0101-000001-bbbb", "state": "queued", "submitted": time.time(), "name": "dose sweep", "cmd": "true", "project": "demo", "on": "node1"}))
        env = dict(os.environ, HOME=str(d / "home"), JOBS_STATE=str(d / "state"), JOB_CONFIG=str(d / "config.toml"), JOBRS_TEST_UNITS="1",
                   JOBRS_TEST_OUTSIDE="vpn", JOB_BACKUPS=str(d / "backups"), PATH=f"{d}/bin:/usr/bin:/bin", TZ="UTC")
        self.srv = subprocess.Popen([job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        port = int(self.srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        self.base = f"http://127.0.0.1:{port}"

    def calls(self, cmd: str) -> list[str]:
        """The argument lines of the helper runs of one command."""
        f = self.d / "calls"
        return [x for x in (f.read_text().splitlines() if f.exists() else []) if x.startswith(f"vpn {cmd}")]

    def stop(self) -> None:
        """End the server."""
        self.srv.kill()
        self.srv.wait()


def nodes(reachable):
    """A stand-in answer for the cluster machines, up or not answering."""
    def handle(route):
        node = {"ok": True, "load": 30.0, "threads": 64, "mem_total": 256 << 30, "mem_free": 200 << 30, "disks": [], "shared": [], "cpu_model": "Example CPU",
                "users": ["you"], "gpus": [], "cpu_users": [], "mem_users": [], "last_seen": time.time()}
        if not reachable:
            node = {"ok": False, "err": "timed out", "last_seen": time.time() - 600}
        route.fulfill(status=200, content_type="application/json", body=json.dumps({"t": time.time(), "nodes": {"node1": node}, "cluster_nodes": ["node1"], "cluster_label": "LAB CLUSTER"}))
    return handle


class Page:
    def __init__(self, br, srv, errors, reachable=False, at="/#map", host="127.0.0.1"):
        self.ctx = br.new_context(viewport={"width": WIDTH, "height": 844}, timezone_id="UTC", service_workers="block")
        self.pg = self.ctx.new_page()
        self.pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
        self.sent = []   # every request to the reconnect route
        self.pg.on("request", lambda r: self.sent.append(r.method) if "/api/vpn/reconnect" in r.url else None)
        self.pg.route("**/api/cluster/nodes*", nodes(reachable))
        self.pg.goto(srv.base.replace("127.0.0.1", host) + at, wait_until="load")

    def links(self, where="#cl-map"):
        """How many links to the configured sign-in page are shown there."""
        return self.pg.evaluate("(s) => [...document.querySelectorAll(s + ' a[href=\\'https://vpn.example.org/signin\\']')].filter((a) => a.getClientRects().length).length", where)

    def text(self, where="#cl-map"):
        """The words in the button's place (the sign-in link's apart), or None when there is no such place."""
        t = self.pg.evaluate("(s) => { const e = document.querySelector(s + ' [data-vpnre]'); return e ? e.innerText.replace(/\\s+/g, ' ').trim() : null; }", where)
        return None if t is None else t.replace("Sign in to the VPN", "").strip()

    def button(self, where="#cl-map"):
        """The Reconnect button there, if any."""
        return self.pg.query_selector(f"{where} [data-vpnre-go]")

    def until(self, test, what, bad, seconds=30):
        """Wait for `test`; note a failure in `bad`."""
        t0 = time.time()
        while time.time() - t0 < seconds:
            if test():
                return True
            self.pg.wait_for_timeout(200)
        bad.append(f"{what}: map says {self.text()!r}, button {bool(self.button())}")
        return False

    def fits(self, what, bad):
        """No sideways scroll."""
        if self.pg.evaluate("document.documentElement.scrollWidth - innerWidth") > 1:
            bad.append(f"{what}: scrolls sideways at {WIDTH} px")

    def next_status(self):
        """Wait for the next status poll and its redraw."""
        with self.pg.expect_response(lambda r: "/api/status" in r.url, timeout=30000):
            pass
        self.pg.wait_for_timeout(300)


def shot_down(br, p, path):
    """One picture: the Map's cluster block with its VPN line, over the Waiting on you item."""
    m = p.pg.locator("#cl-map").screenshot()
    p.pg.click('.mpill[data-sh="wait"]')
    p.pg.wait_for_selector("#wait-body [data-vpnre-go]", timeout=20000)
    w = p.pg.locator("#wait-body").screenshot()
    c = br.new_context(viewport={"width": WIDTH, "height": 100})
    g = c.new_page()
    img = lambda b: f'<img style="display:block;width:100%" src="data:image/png;base64,{base64.b64encode(b).decode()}">'
    cap = lambda t: f'<div style="font:700 13px sans-serif;padding:10px 12px 4px">{t}</div>'
    g.set_content(f'<body style="margin:0;background:#fff">{cap("Map")}{img(m)}{cap("Waiting on you")}{img(w)}</body>')
    g.screenshot(path=path, full_page=True)
    c.close()


def shot_phone(br, map_png, wait_png, path):
    """One 390 px picture of the phone case: the Map's cluster block over the Waiting on you item."""
    c = br.new_context(viewport={"width": WIDTH, "height": 100})
    g = c.new_page()
    img = lambda b: f'<img style="display:block;width:100%" src="data:image/png;base64,{base64.b64encode(b).decode()}">'
    cap = lambda t: f'<div style="font:700 13px sans-serif;padding:10px 12px 4px">{t}</div>'
    g.set_content(f'<body style="margin:0;background:#fff">{cap("Map, opened on a phone")}{img(map_png)}{cap("Waiting on you")}{img(wait_png)}</body>')
    g.screenshot(path=path, full_page=True)
    c.close()


def down_checks(br, job, tmp, errors, shots):
    """VPN down: both buttons, one POST, running and connected."""
    bad = []
    s = Server(job, tmp, "down")
    try:
        p = Page(br, s, errors)
        if not p.until(lambda: p.button(), "down: button on the Map's VPN line", bad):
            return bad
        if p.links() != 1:
            bad.append(f"down: {p.links()} sign-in links beside the button, not 1")
        if not p.pg.evaluate("!!document.querySelector('#cl-map .cl-off [data-vpnre]')"):
            bad.append("down: the button is not on the VPN line of the not-reachable block")
        p.fits("down", bad)
        if shots:
            shot_down(br, p, str(Path(shots) / "vpnbtn_down_390.png"))
        else:
            p.pg.click('.mpill[data-sh="wait"]')
        p.until(lambda: p.button("#wait-body"), "down: button on the Waiting item", bad)
        p.fits("waiting sheet", bad)
        if s.calls("start") or "POST" in p.sent:
            bad.append("down: a run started before any tap")
        p.pg.click("#sh-x")
        # the tap: one POST, the run's state in the button's place, polled, kept across the page's redraws
        say(s.d, "status", line("running", "okta", 2))
        p.button().click()
        want = "Approve the sign-in on your phone"
        p.until(lambda: p.text() == want, "tap: state", bad)
        if p.button() or p.button("#wait-body"):
            bad.append("running: a button is still there to tap")
        if p.pg.query_selector("#cl-map [data-vpnre]"):
            p.pg.click("#cl-map [data-vpnre]")   # a second tap on the button's place
        if p.links() != 1:
            bad.append(f"running, VPN down: {p.links()} sign-in links on the Map, not 1")
        for _ in range(2):
            p.next_status()
            if p.text() != want:
                bad.append(f"running: a redraw lost the state: {p.text()!r}")
        p.until(lambda: p.sent.count("GET") >= 2, "running: polled", bad)
        if p.sent.count("POST") != 1 or len(s.calls("start")) != 1:
            bad.append(f"running: {p.sent.count('POST')} POSTs, starts {s.calls('start')}")
        p.fits("running", bad)
        if shots:
            p.pg.locator("#cl-map").screenshot(path=str(Path(shots) / "vpnbtn_running_390.png"))
        say(s.d, "status", line("running", "tunnel", 2))
        p.until(lambda: p.text() == "Connecting", "running, another step", bad)
        say(s.d, "status", line("handed_over", None, 2, handed_over_at=time.time()))
        words = "VPN client started"
        p.until(lambda: p.text() == words, "handed over", bad)
        if "onnected" in p.pg.inner_text("#cl-map"):
            bad.append("handed over: the page says connected, which only the dashboard's own check may")
        polls = p.sent.count("GET")
        p.pg.wait_for_timeout(4000)   # longer than one poll: no further request may come
        if p.sent.count("GET") != polls:
            bad.append("handed over: still polling")
        p.next_status()
        if p.text() != words:
            bad.append(f"handed over: a redraw lost the state: {p.text()!r}")
        p.fits("handed over", bad)
        if shots:
            p.pg.locator("#cl-map").screenshot(path=str(Path(shots) / "vpnbtn_connected_390.png"))

        def own_check_up(route):
            """The dashboard's own reading now shows the VPN up."""
            r = route.fetch(url=route.request.url.split("?")[0])
            st = r.json()
            st["vpn"].update(state="up", since=time.time(), exact=True, up_s=5)
            st["vpn"]["reconnect"]["due"] = False
            route.fulfill(response=r, json=st)

        p.pg.route("**/api/status*", own_check_up)
        p.until(lambda: p.links() == 0 and p.text() is None and "VPN up" in p.pg.inner_text("#cl-map"), "own check up: the line says it and the handover words go", bad)
        p.ctx.close()
    finally:
        s.stop()
    return bad


def state_checks(br, job, tmp, errors):
    """What a tap can end in, each in words, with the button back to try again."""
    bad = []
    s = Server(job, tmp, "states")
    try:
        p = Page(br, s, errors)
        if not p.until(lambda: p.button(), "states: button", bad):
            return bad
        cases = [
            (line("sign_in_needed", "okta", 2, **{"do": "open the sign-in window"}), 0, "Sign in at the PC: open the sign-in window"),
            (line("failed", "tunnel", 3, error="the client would not start"), 0, "Failed: the client would not start"),
            (line("idle", None, 3, error="the token is too old"), 3, "The helper refused the start: the token is too old"),
            ("not json", 0, "Failed: vpn start"),
            (line("connected", None, 4), 0, "Failed: vpn start"),
        ]
        for answer, rc, want in cases:
            say(s.d, "start", answer, rc)
            if not p.until(lambda: p.button(), f"states: button before {want!r}", bad):
                break
            p.button().click()
            p.until(lambda: (p.text() or "").startswith(want) and p.button(), f"states: {want!r} with the button", bad)
            p.fits(want, bad)
        p.ctx.close()
        # a run started elsewhere is shown without a tap
        say(s.d, "status", line("running", "okta", 9))
        p = Page(br, s, errors)
        p.until(lambda: p.text() == "Approve the sign-in on your phone", "a run already going", bad, 100)
        if "POST" in p.sent:
            bad.append("a run already going: the page posted")
        p.ctx.close()
    finally:
        s.stop()
    return bad


def link_checks(br, job, tmp, errors):
    """The news line's link and the address a push opens both show the button; neither starts a run. Cluster reachable, near the limit."""
    bad = []
    s = Server(job, tmp, "near", process_start=time.time() - 34500, extra='limit = "10h"\n', jobs=False)
    try:
        def shown(p, what):
            p.until(lambda: p.pg.evaluate("(() => { const b = document.querySelector('#cl-map [data-vpnre-go]'); if (!b || !b.getClientRects().length) return false; const r = b.getBoundingClientRect(); return r.top >= 0 && r.bottom <= innerHeight; })()"), what, bad)
            p.fits(what, bad)
            if "POST" in p.sent or s.calls("start"):
                bad.append(f"{what}: opening it started a run")

        p = Page(br, s, errors, reachable=True, at="/#vpn")
        shown(p, "the push's address, near the limit")
        p.ctx.close()
        p = Page(br, s, errors, reachable=True, at="/#chat-VPN")
        if p.until(lambda: p.pg.query_selector("#sh a[data-vpngo]"), "news line: a Reconnect link", bad):
            p.pg.click("#sh a[data-vpngo]")
            shown(p, "the news line's link")
            if p.pg.evaluate("!document.getElementById('sh').hidden && document.getElementById('sh').getClientRects().length > 0 && !!window.sheetSel()"):
                bad.append("news line's link: the sheet still covers the button")
        p.ctx.close()
    finally:
        s.stop()
    s = Server(job, tmp, "gone")
    try:
        (s.d / "helper.exe").rename(s.d / "helper.gone")
        p = Page(br, s, errors)
        words = f"Reconnect helper not found: {s.d}/helper.exe"
        p.until(lambda: p.text() == words, "helper gone: the line in the button's place", bad)
        p.pg.click('.mpill[data-sh="wait"]')
        p.until(lambda: p.text("#wait-body") == words, "helper gone: the line on the Waiting item", bad)
        if p.pg.query_selector("[data-vpnre-go], [data-vpngo]") or p.sent:
            bad.append("helper gone: a button, a link or a request")
        p.fits("helper gone", bad)
        p.ctx.close()
    finally:
        s.stop()
    s = Server(job, tmp, "unset", reconnect=False)
    try:
        p = Page(br, s, errors, at="/#vpn")
        p.pg.wait_for_selector("#cl-map .cl-off", timeout=60000)
        p.next_status()
        p.pg.click('.mpill[data-sh="wait"]')
        p.pg.wait_for_selector("#wait-body .wrow", timeout=20000)
        if p.pg.query_selector("[data-vpnre-go], [data-vpngo], #wait-body [data-vpnre]") or p.sent:
            bad.append("without reconnect_cmd: a button, a Reconnect link or a request")
        p.ctx.close()
    finally:
        s.stop()
    return bad


def signin_checks(br, job, tmp, errors, shots):
    """No reconnect_cmd and no cluster job waiting: the sign-in link alone on the Map's VPN line while down, none while up."""
    bad = []
    for name, start, reachable, want in [("link_down", None, False, 1), ("link_down_reachable", None, True, 1), ("link_up", time.time() - 3600, False, 0), ("link_up_reachable", time.time() - 3600, True, 0)]:
        s = Server(job, tmp, name, reconnect=False, process_start=start, jobs=False)
        try:
            p = Page(br, s, errors, reachable=reachable)
            p.pg.wait_for_selector("#cl-map svg" if reachable else "#cl-map .cl-off", timeout=60000)
            p.next_status()
            p.until(lambda: p.links() == want, f"{name}: {want} sign-in link", bad)
            if p.button() or p.sent:
                bad.append(f"{name}: a button or a request")
            if want and not reachable:
                if not p.pg.evaluate("!!document.querySelector('#cl-map .cl-off a.signin')"):
                    bad.append(f"{name}: the link is not on the VPN line")
                if shots:
                    p.pg.locator("#cl-map").screenshot(path=str(Path(shots) / "vpnlink_390.png"))
            p.fits(name, bad)
            p.ctx.close()
        finally:
            s.stop()
    return bad


def host_checks(br, job, tmp, errors, shots):
    """The sign-in link on this machine only: the Map's VPN line, the Waiting item and the news line, by 127.0.0.1 and by another host."""
    bad = []
    # every <a> to the sign-in address, shown or not
    anywhere = "document.querySelectorAll('a[href*=\\'vpn.example.org\\']').length"
    # each shown AT_PC element: lines it takes, inside a link, its colour and size, and those of the line that holds it
    pc = """([s, words]) => [...document.querySelectorAll(s + ' *')].filter((e) => !e.children.length && e.textContent.trim() === words && e.getClientRects().length).map((e) => {
        const c = getComputedStyle(e), o = getComputedStyle(e.closest('.cl-off, .wt, p') || e);
        return { lines: e.getClientRects().length, link: !!e.closest('a'), look: [c.color, c.fontSize], line: [o.color, o.fontSize], right: e.getBoundingClientRect().right }; })"""
    for name, reconnect, reachable in [("host_button", True, False), ("host_alone", False, False), ("host_reachable", False, True)]:
        s = Server(job, tmp, name, reconnect=reconnect)
        try:
            for host in ("127.0.0.1", PHONE_HOST):
                here = host == "127.0.0.1"

                def look(p, where, what, open_line=True):
                    """One place: the link here, the plain words elsewhere."""
                    what = f"{name} by {host}, {what}"
                    found = lambda: p.pg.evaluate(pc, [where, AT_PC])
                    p.until(lambda: (p.links(where) == 1 and not found()) if here else (p.links(where) == 0 and len(found()) == 1), f"{what}: {'the link' if here else 'the words, once'}", bad)
                    if not here:
                        if p.pg.evaluate(anywhere):
                            bad.append(f"{what}: {p.pg.evaluate(anywhere)} links to the sign-in address on the page")
                        for f in found():
                            if f["lines"] != 1 or f["link"] or f["right"] > WIDTH:
                                bad.append(f"{what}: not one line of plain text: {f}")
                            if open_line and f["look"] != f["line"]:
                                bad.append(f"{what}: colour and size {f['look']}, the line's {f['line']}")
                    p.fits(what, bad)

                p = Page(br, s, errors, reachable=reachable, host=host)
                p.pg.wait_for_selector("#cl-map svg" if reachable else "#cl-map .cl-off", timeout=60000)
                # reachable: the VPN line is the drawing's own text, so there is no HTML line to compare the look with
                look(p, "#cl-map", "Map", open_line=not reachable)
                p.next_status()
                p.next_status()
                look(p, "#cl-map", "Map after two polls", open_line=not reachable)
                if reconnect and not p.button():
                    bad.append(f"{name} by {host}: no Reconnect button on the Map")
                m = p.pg.locator("#cl-map").screenshot() if shots and name == "host_button" and not here else None
                p.pg.click('.mpill[data-sh="wait"]')
                p.pg.wait_for_selector("#wait-body .wrow", timeout=20000)
                look(p, "#wait-body", "Waiting item")
                if m:
                    shot_phone(br, m, p.pg.locator("#wait-body").screenshot(), str(Path(shots) / "vpnpc_390.png"))
                p.ctx.close()
                p = Page(br, s, errors, reachable=reachable, at="/#chat-VPN", host=host)
                p.pg.wait_for_selector("#sh .chb p", timeout=60000)
                look(p, "#sh", "news line")
                p.ctx.close()
        finally:
            s.stop()
    return bad


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save vpnbtn_down_390.png, vpnbtn_running_390.png, vpnbtn_connected_390.png, vpnlink_390.png and vpnpc_390.png here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="vpnbtn_smoke_"))
    bad, errors = [], []
    try:
        with sync_playwright() as p:
            br = p.chromium.launch(args=[f"--host-resolver-rules=MAP {PHONE_HOST} 127.0.0.1"])
            for name, check in [("down", lambda: down_checks(br, a.job, tmp, errors, a.shots)), ("states", lambda: state_checks(br, a.job, tmp, errors)), ("links", lambda: link_checks(br, a.job, tmp, errors)), ("signin", lambda: signin_checks(br, a.job, tmp, errors, a.shots)), ("hosts", lambda: host_checks(br, a.job, tmp, errors, a.shots))]:
                try:
                    bad += check()
                except Exception as e:   # a missing element is a failure of that part, named; the others still run
                    bad.append(f"{name}: {type(e).__name__}: {str(e).splitlines()[0]}")
            br.close()
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print(json.dumps({"failed": bad, "js_errors": errors}, indent=1))
    return 1 if bad or errors else 0


if __name__ == "__main__":
    sys.exit(main())
