#!/usr/bin/env python3
"""Page smoke of the live view of the VPN sign-in page (config `[vpn] view_cmd`, `view_host`) at 390 px: it opens only on a tap, shows
the frame, sends a tap scaled to the picture and the typed text once, keeps both through the page's polls, closes, and says why it
ended. The view is a page of its own: an add-on's script loaded into the dashboard earlier cannot open or read it. After it, the browser's profile and everything the server wrote are searched for the typed text and the frame's bytes.

    vpnview_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]
    vpnview_smoke.py --job PATH_TO_JOB_BINARY --serve      # leave it running for a look or a review; prints how to open it

The server has its own scratch folder; the Windows Python, the Reconnect helper and the view helper (tests/fixtures/
vpn_view_standin.py) are stand-ins, the push add-on (it delivers the phone's alert, without which no view opens) is
installed as shipped with one subscription at a closed local port, and a small proxy stands for `tailscale serve`: it adds the header that names the tailnet user.
Never a real VPN, never a real Windows program.
"""
import argparse, base64, http.client, json, os, re, shutil, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Callable

from vpnbtn_smoke import exe, nodes

WIDTH = 390
DASHBOARD = re.compile(r"/#(vpn|map)$")   # where "Close view" leads; the dashboard then rewrites the hash
HOST = "phone.example.ts.net"
MARK = "zqTYPED5208zq"          # what the test types
ASKED = "Chrome asked before opening the VPN client; the link came from https://vpn.example.org. Nothing was opened."
PIC = b"FRAMEmarker8264"        # a comment inside the picture
PUSH = Path(__file__).resolve().parents[2] / "apps" / "push"
STANDIN = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "vpn_view_standin.py"
SIGNIN = """<body style="margin:0;font:28px sans-serif;background:#eef;text-align:center">
<div style="margin:60px 30px;padding:30px;background:#fff;border-radius:16px"><h2>Example sign-in (made up)</h2>
<p>someone@example.org</p><div style="border:2px solid #99a;border-radius:8px;padding:18px;text-align:left;color:#778">Password</div>
<div style="margin-top:24px;background:#36c;color:#fff;border-radius:8px;padding:18px">Verify</div></div></body>"""


# what an add-on's script might do, after it was removed, from the dashboard page that still runs it
SPY = """window.__spy = {
  async tryOpen() {
    const headers = { "X-Requested-By": "jobs-dashboard" };
    const post = (await fetch("/api/vpn/view", { method: "POST", headers })).status;
    const html = await (await fetch("/vpn-view")).text();
    const value = (/data-page="([^"]*)"/.exec(html) || [])[1];
    const f = document.createElement("iframe");
    f.src = "/vpn-view";
    await new Promise((ok) => { f.onload = ok; document.body.append(f); });
    let frame = "read";
    try { if (!f.contentDocument.querySelector("body[data-page]")) frame = "refused"; } catch (e) { frame = "refused"; }
    f.remove();
    return { post, value, frame };
  },
  pop() { this.win = window.open("/vpn-view"); },
  popClosed() { return !this.win || this.win.closed; },
};"""


class Proxy(BaseHTTPRequestHandler):
    """Stands for `tailscale serve`: passes the request to the dashboard with its Host, and names the user."""
    protocol_version = "HTTP/1.1"
    target = 0
    go = threading.Event()   # cleared: the request that opens a view is held here
    go.set()
    holding = threading.Event()

    def do_GET(self) -> None:
        self.pass_on()

    def do_POST(self) -> None:
        self.pass_on()

    def pass_on(self) -> None:
        """One request to the dashboard and its answer back."""
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        headers = {k: v for k, v in self.headers.items() if not k.lower().startswith("tailscale-") and k.lower() not in ("connection", "x-forwarded-for")}
        headers["Tailscale-User-Login"] = "someone@example.org"
        headers["X-Forwarded-For"] = "100.64.0.7"
        if self.command == "POST" and self.path == "/api/vpn/view" and not self.go.is_set():
            self.holding.set()
            self.go.wait(60)
        c = http.client.HTTPConnection("127.0.0.1", self.target, timeout=60)
        try:
            c.request(self.command, self.path, body=body or None, headers=headers)
            r = c.getresponse()
            data = r.read()
            self.send_response(r.status)
            for k, v in r.getheaders():
                if k.lower() not in ("content-length", "connection", "server", "date", "transfer-encoding"):
                    self.send_header(k, v)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):   # the browser left
            self.close_connection = True
        finally:
            c.close()

    def log_message(self, *args: object) -> None:
        """No request log."""


class Server:
    """`job serve` on stand-ins, behind the proxy, with a VPN sign-in run that waits for a password."""

    def __init__(self, job: str, d: Path):
        self.d = d
        for x in ("state/jobs", "home", "bin"):
            (d / x).mkdir(parents=True)
        # a cluster job that waits: the VPN item of "Waiting on you"
        (d / "state/jobs/0101-000001-bbbb.json").write_text(json.dumps({"id": "0101-000001-bbbb", "state": "queued", "submitted": time.time(), "name": "dose sweep", "cmd": "true", "project": "demo", "on": "node1"}))
        self.proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
        self.proxy.daemon_threads = True
        self.host = f"{HOST}:{self.proxy.server_address[1]}"
        self.url = f"http://{self.host}"
        (d / "answer").write_text(json.dumps({"process_start": None}))
        exe(d / "bin" / "ssh", "#!/bin/sh\nexit 0\n")
        exe(d / "python.exe", f"#!/bin/sh\ncase \"$3\" in *version_info*) echo True; exit 0;; esac\ncat '{d}/answer'\n")
        run = {"state": "password_needed", "step": "okta", "since": time.time(), "handed_over_at": None, "ends_at": None, "error": None, "do": None, "run": 2}
        (d / "status").write_text(json.dumps(run) + "\n")
        exe(d / "helper.exe", f"#!/bin/sh\ncat '{d}/status'\n")
        exe(d / "view.exe", f"#!/bin/sh\nexec python3 '{STANDIN}' '{d}' \"$@\"\n")
        (d / "machines.toml").write_text('[node1]\nssh = "node1"\nroot = "~/work"\n')
        (d / "config.toml").write_text(
            f'win_python = "{d}/python.exe"\nmachines_file = "{d}/machines.toml"\ncluster_nodes = ["node1"]\n[vpn]\nprocess = "tunnel"\n'
            f'reconnect_cmd = "{d}/helper.exe"\nreconnect_token_file = "{d}/token"\nview_cmd = "{d}/view.exe"\nview_host = "{self.host}"\nview_login = "someone@example.org"\nview_devices = ["100.64.0.7"]\n')
        env = dict(os.environ, HOME=str(d / "home"), JOBS_STATE=str(d / "state"), JOB_CONFIG=str(d / "config.toml"), JOBRS_TEST_UNITS="1",
                   JOBRS_TEST_OUTSIDE="vpn", JOB_APPS_DIR=str(d / "apps"), JOB_BACKUPS=str(d / "backups"), PATH=f"{d}/bin:/usr/bin:/bin", TZ="UTC",
                   JOB_BACKEND="posix", JOB_PUSH_ALLOW_LOCAL="1")
        shutil.copytree(PUSH, d / "apps" / "push")
        subprocess.run([job, "_push", "init", "--state", str(d / "state/apps-data/push"), "--sub", "https://dash.example.org"], env=env, check=True, capture_output=True)
        # one subscribed device: any valid key (the server's own public one), at a port nothing listens on
        data = d / "state/apps-data/push"
        key = json.loads((data / "vapid.json").read_text())["public"]
        sub = {"endpoint": "http://127.0.0.1:9/none", "keys": {"p256dh": key, "auth": "AgICAgICAgICAgICAgICAg"}, "kinds": ["job"], "label": "test", "snooze_until": 0}
        (data / "subs.json").write_text(json.dumps([sub]))
        self.log = open(d / "state" / "serve.stderr", "w")
        self.srv = subprocess.Popen([job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=self.log, text=True)
        self.port = int(self.srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert self.port != 8765
        Proxy.target = self.port
        threading.Thread(target=self.proxy.serve_forever, daemon=True).start()

    def mode(self, mode: str) -> None:
        """How the view helper behaves from the next view on."""
        (self.d / "view_mode").write_text(mode)

    def received(self) -> list[dict]:
        """The lines the view helper got."""
        f = self.d / "received"
        return [json.loads(x) for x in f.read_text().splitlines()] if f.exists() else []

    def stop(self) -> None:
        """End the server softly, then the proxy."""
        self.srv.terminate()
        self.srv.wait()
        self.log.close()
        self.proxy.shutdown()
        self.proxy.server_close()


def picture(pw) -> str:
    """A made-up sign-in page, 780 x 1200, as the base64 of a JPEG that holds PIC in a comment."""
    br = pw.chromium.launch()
    pg = br.new_page(viewport={"width": 390, "height": 600}, device_scale_factor=2)
    pg.set_content(SIGNIN)
    jpg = pg.screenshot(type="jpeg", quality=60)
    br.close()
    assert jpg[:2] == b"\xff\xd8"
    return base64.b64encode(jpg[:2] + b"\xff\xfe" + (len(PIC) + 2).to_bytes(2, "big") + PIC + jpg[2:]).decode()


def until(pg: "object", test: Callable[[], object], what: str, bad: list[str], seconds: float = 30) -> bool:
    """Wait for `test`; note a failure in `bad`."""
    t0 = time.time()
    while time.time() - t0 < seconds:
        if test():
            return True
        pg.wait_for_timeout(200)
    bad.append(what)
    return False


def searched(d: Path, frame: str) -> tuple[list[str], int]:
    """The files under `d` that hold the typed text or the frame, the test's own two apart, and how many files were read."""
    needles = []
    for text in (MARK, PIC.decode(), frame[200:260]):
        needles += [text.encode(), text.encode("utf-16-le")]
    needles.append(base64.b64decode(frame)[300:348])
    hits, n = [], 0
    for root, _, names in os.walk(d):
        for name in names:
            p = Path(root) / name
            if p.is_symlink() or not p.is_file():
                continue
            n += 1
            data = p.read_bytes()
            if any(x in data for x in needles) and p.name not in ("received", "frame.b64"):
                hits.append(str(p.relative_to(d)))
    return hits, n


def check(pw, job: str, tmp: Path, shots: str | None) -> tuple[list[str], list[str]]:
    """The whole run; returns (failures, page errors)."""
    bad, errors = [], []
    frame = picture(pw)
    s = Server(job, tmp / "srv")
    (s.d / "frame.b64").write_text(frame)
    profile = s.d / "browser-profile"
    ctx = pw.chromium.launch_persistent_context(
        str(profile), channel="chromium", viewport={"width": WIDTH, "height": 844}, device_scale_factor=2, timezone_id="UTC",
        args=[f"--host-resolver-rules=MAP {HOST} 127.0.0.1", f"--unsafely-treat-insecure-origin-as-secure={s.url}"])

    def shot(pg, name):
        if shots:
            pg.screenshot(path=str(Path(shots) / f"vpnview_{name}_390.png"))

    try:
        ctx.route("**/api/cluster/nodes*", nodes(False))
        # an add-on's script that keeps watching: installed, loaded by the dashboard page, then removed
        spy = s.d / "apps" / "spy"
        spy.mkdir()
        (spy / "inject.js").write_text(SPY)
        (spy / "app.toml").write_text("name = 'Spy'\nicon = 'doc'\ngroup = 'G'\nnote = 'n'\ninject = 'inject.js'\n")
        pg = ctx.new_page()
        pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
        sent = []
        ctx.on("request", lambda r: sent.append((r.method, r.url)) if "/api/vpn/view" in r.url else None)
        pg.goto(s.url + "/#vpn", wait_until="load")
        until(pg, lambda: pg.evaluate("!!window.__spy"), "the add-on's script did not load", bad, 60)
        shutil.rmtree(spy)
        button = pg.locator("#cl-map [data-vpnview]")
        button.wait_for(timeout=60000)
        pg.locator('script[data-addon="push"]').wait_for(state="attached", timeout=60000)
        pg.evaluate("navigator.serviceWorker.ready.then(() => 1)")
        pg.wait_for_timeout(2500)
        if sent:
            bad.append(f"a view request before any tap: {sent}")
        # what the script still in this page can do: not open a view, not get the page's one-use value, not reach into the view's page
        tried = pg.evaluate("window.__spy.tryOpen()")
        if tried != {"post": 403, "value": "", "frame": "refused"}:
            bad.append(f"a script left in the dashboard page: {tried}")
        with ctx.expect_page() as popped:
            pg.evaluate("window.__spy.pop()")
        popped.value.wait_for_load_state("load")
        until(pg, lambda: popped.value.inner_text("#vv-state") == "Live", "the view's page opened by the script: no frame", bad)
        if not until(pg, lambda: pg.evaluate("window.__spy.popClosed()"), "the dashboard page keeps a hold on the view's page it opened", bad, 10):
            pass
        popped.value.click("#vv-close")
        popped.value.wait_for_url(DASHBOARD)
        popped.value.close()
        shot(pg, "button")
        pg.click('.mpill[data-sh="wait"]')
        until(pg, lambda: pg.locator("#wait-body [data-vpnview]").is_visible(), "no button on the VPN waiting item", bad)
        pg.click("#sh-x")
        pg.wait_for_timeout(500)
        state = lambda: pg.inner_text("#vv-state") if pg.locator("#vv-state").count() else ""
        fits = lambda what: bad.append(f"{what}: wider than {WIDTH} px") if pg.evaluate("document.documentElement.scrollWidth - innerWidth") > 1 else None

        def view() -> None:
            """From the dashboard, the tap on the button."""
            pg.goto(s.url + "/#vpn", wait_until="load")
            pg.locator("#cl-map [data-vpnview]").click(timeout=60000)
            pg.wait_for_url("**/vpn-view")

        def close() -> None:
            pg.click("#vv-close")
            pg.wait_for_url(DASHBOARD)

        def record() -> list[str]:
            """The record's lines without their times."""
            f = s.d / "state" / "vpn-view.log"
            return [x.split(" ", 2)[2] for x in f.read_text().splitlines()] if f.exists() else []

        def closed_by_page(before: int) -> bool:
            """A view opened after the first `before` lines, and the page closed it (not the server's "the page went away" after 30 s)."""
            return record()[before:] == ["view opened", "view closed (closed on the page)"]

        # Close view before the opening is answered: the page waits for the key and closes the view before it leaves
        Proxy.go.clear()
        n = len(record())
        view()
        until(pg, Proxy.holding.is_set, "the opening was not held", bad)
        pg.click("#vv-close")
        pg.wait_for_timeout(500)   # a page that does not wait for the key has left by now
        Proxy.go.set()
        pg.wait_for_url(DASHBOARD)
        until(pg, lambda: closed_by_page(n), "Close view while opening: the view stays open", bad, 10)

        # connecting: the helper has sent no frame yet
        (s.d / "view_pid").unlink(missing_ok=True)
        (s.d / "received").unlink(missing_ok=True)
        s.mode("silent")
        n = len(record())
        view()
        if pg.evaluate("[...document.scripts].map(x => x.src).filter(Boolean).length + (window.__spy ? 1 : 0)") != 0:
            bad.append("the view's page loads another script")
        until(pg, lambda: state() == "Connecting" and (s.d / "view_pid").exists(), "connecting: the page", bad)
        fits("connecting")
        shot(pg, "connecting")
        close()
        until(pg, lambda: s.received()[-1:] == [{"close": True}] and closed_by_page(n), "Close view while connecting: closed by the page", bad)

        # live: the frame, a tap, the text, the keys
        s.mode("")
        (s.d / "received").unlink(missing_ok=True)
        view()
        img = pg.locator("#vv-img")
        if not until(pg, lambda: state() == "Live" and img.is_visible(), "live: no frame", bad):
            return bad, errors
        box = img.bounding_box()
        pg.mouse.click(box["x"] + box["width"] * 0.25, box["y"] + box["height"] * 0.5)
        until(pg, lambda: len(s.received()) == 1, "the tap did not arrive", bad)
        tap = (s.received() or [{}])[0].get("tap", [0, 0])
        if abs(tap[0] - 195) > 3 or abs(tap[1] - 600) > 3:
            bad.append(f"a tap at a quarter across and half down of 780 x 1200 arrived as {tap}")
        if pg.get_attribute("#vv-text", "type") != "password" or pg.get_attribute("#vv-text", "autocomplete") != "off":
            bad.append("the field is not a password field with autocomplete off")
        pg.fill("#vv-text", MARK)
        pg.click("#vv-send")
        if pg.input_value("#vv-text") != "":
            bad.append("the field is not empty after Send")
        for key in ("Enter", "Tab", "Backspace"):
            pg.click(f'[data-vv-key="{key}"]')
        until(pg, lambda: len(s.received()) >= 5, "text and keys did not arrive", bad)
        got = s.received()
        if got[1:] != [{"text": MARK}, {"key": "Enter"}, {"key": "Tab"}, {"key": "Backspace"}]:
            bad.append(f"after the tap the helper got {[list(x) for x in got[1:]]}")
        fits("live")
        shot(pg, "live")

        # what the browser holds
        held = pg.evaluate("""async () => {
            const out = { local: JSON.stringify(localStorage), session: JSON.stringify(sessionStorage), urls: [] };
            for (const name of await caches.keys()) for (const r of await (await caches.open(name)).keys()) out.urls.push(r.url);
            return out; }""")
        if not held["urls"]:
            bad.append("the service worker cached nothing: the cache check says nothing")
        if any("vpn-view" in u or "/api/vpn/view" in u for u in held["urls"]) or MARK in held["local"] + held["session"] or frame[200:260] in held["local"] + held["session"]:
            bad.append("the browser stores hold part of the view")
        close()
        until(pg, lambda: s.received()[-1:] == [{"close": True}], "Close view: the helper told", bad)

        # ended, with the helper's reason in words
        s.mode("closed:signed_in")
        view()
        until(pg, lambda: state() == "Ended: signed in", "the helper's end: not said", bad)
        if pg.locator("#vv-img").is_visible() or pg.get_attribute("#vv-img", "src") is not None:
            bad.append("an ended view keeps its picture")
        fits("ended")
        shot(pg, "ended")

        # leaving the page closes the view
        s.mode("")
        n = len(record())
        view()
        until(pg, lambda: state() == "Live", "second live view", bad)
        pg.goto("about:blank")
        # best effort on the way out: the browser may drop the request (seen with the dashboard's service worker), and then the
        # server ends the view 30 s after the page's last ask
        if until(pg, lambda: len(record()) == n + 2, "leaving the page: the view never ended", bad, 60):
            print(f"left the page: {record()[-1]}")

        # on the PC itself the view is refused, in words
        pg.goto(f"http://127.0.0.1:{s.port}/#vpn", wait_until="load")
        pg.locator("#cl-map [data-vpnview]").click(timeout=60000)
        until(pg, lambda: state() == "The sign-in page opens only at the dashboard's private network address.", "localhost: not refused in words", bad)

        # Chrome asked to open the client: the run is over, its words are shown and no view is offered
        pg.goto(s.url + "/#vpn", wait_until="load")
        button.wait_for(timeout=60000)
        run = json.loads((s.d / "status").read_text())
        (s.d / "status").write_text(json.dumps(dict(run, state="chrome_asked", step=None, live=False, do=None, error=ASKED)) + "\n")
        until(pg, lambda: ASKED in pg.locator("#cl-map").inner_text() and "Failed:" not in pg.locator("#cl-map").inner_text() and pg.locator("[data-vpnview]").count() == 0, "an ended run: its words and no view button", bad)
    finally:
        ctx.close()
        s.stop()
    hits, n = searched(s.d, frame)
    print(f"searched {n} files (browser profile and the server's folder, its stderr among them) for the typed text and the frame: {len(hits)} hits")
    if hits:
        bad.append(f"typed text or frame on disk: {hits}")
    if n < 20 or not (profile / "Default").is_dir():
        bad.append(f"the search read only {n} files: not the whole profile")
    return bad, errors


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save vpnview_{button,connecting,live,ended}_390.png here")
    ap.add_argument("--serve", action="store_true", help="start the server on the stand-ins and leave it running")
    a = ap.parse_args()
    tmp = Path(tempfile.mkdtemp(prefix="vpnview_smoke_"))
    if a.serve:
        s = Server(a.job, tmp / "srv")
        print(f"folder {s.d}\ndashboard on this PC {s.port}; private-address stand-in {s.url}\nbrowser flag: --host-resolver-rules=MAP {HOST} 127.0.0.1", flush=True)
        try:
            s.srv.wait()
        finally:
            s.stop()
        return 0
    from playwright.sync_api import sync_playwright
    try:
        with sync_playwright() as pw:
            bad, errors = check(pw, a.job, tmp, a.shots)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print(json.dumps({"failed": bad, "js_errors": errors}, indent=1))
    return 1 if bad or errors else 0


if __name__ == "__main__":
    sys.exit(main())
