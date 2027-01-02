#!/usr/bin/env python3
"""Headless-Chromium smoke test of the dashboard page (design section 6).

    page_smoke.py --job PATH_TO_JOB_BINARY [--page-dir DIR] [--viewport mobile|desktop]

Builds the synthetic fixture state of compat/http/make_fixture_state.py in a scratch folder, starts `job serve --port 0` on it (never
port 8765), opens the page, taps every tab the page shows, opens the sheets on the Map, and fails on:
  - a JavaScript error (page error or console error that is not a failed load),
  - a request to a route the Rust build drops (design section 6: they answer 404 and the page must not ask),
  - no tab shown, or the Map not drawn.
A kept route that is not built yet answers 404; that is listed, not failed.
Runs under a Python with the playwright module (PAGE_TEST_PYTHON, default ~/opt/jobs/.pagetest-venv/bin/python).
"""
import argparse, json, os, re, shutil, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import fixture_env
import map_checks
DROPPED = [r"^/api/push/", r"^/voice_audio\.js", r"^/sysmap\.js", r"^/api/sysmap", r"^/api/claude-files", r"^/api/workflows", r"^/api/analytics", r"^/api/approvals/", r"^/approval/",
           r"^/api/inbox", r"^/api/connector"]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", help="the Rust binary: the page is tested against its server on the fixture state")
    ap.add_argument("--stub-page", help="a page folder: test it against stub_server.py (golden answers for every block) instead")
    ap.add_argument("--viewport", default="mobile", choices=["mobile", "desktop"])
    ap.add_argument("--state-extra", help="a folder whose `state/` and `home/` are copied over the scratch state and home before the server starts (compat/plan/smoke_state.py makes one: plan gauges)")
    ap.add_argument("--shots", help="a folder to keep the push panel screenshot in (with --job)")
    ap.add_argument("--real-push", action="store_true", help="subscribe through Chromium's real push service (Google's; needs the internet, takes 5 to 40 s) instead of a stand-in subscription")
    ap.add_argument("--web-dir", help="serve this page folder instead of the embedded one (JOB_WEB_DIR at build time is not used)")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="page_smoke_"))
    fx = tmp / "fx"
    fixture_env.build(fx)
    if a.state_extra:
        for sub, dest in (("state", fx / "state"), ("home", fx / "home")):
            shutil.copytree(Path(a.state_extra) / sub, dest, dirs_exist_ok=True)
    env = fixture_env.server_env(os.environ, fx, tmp / "backups", tmp / "none.toml")
    if a.job:   # apps branch: the sample add-on (tests/data/apps/sample) as a system app, its command a child process of the server
        import socket
        sample = tmp / "apps" / "sample"
        shutil.copytree(HERE.parent.parent / "tests" / "data" / "apps" / "sample", sample)
        # the push add-on (apps/push) as a second system app: its command is `job _push serve`, its state made by `job _push init`
        push = tmp / "apps" / "push"
        shutil.copytree(HERE.parent.parent / "apps" / "push", push, ignore=shutil.ignore_patterns("install.sh", "README.md"))
        subprocess.run([a.job, "_push", "init", "--state", str(fx / "state" / "apps-data" / "push"), "--sub", "https://dash.example.ts.net"], check=True, stdout=subprocess.DEVNULL)
        env.update(JOB_APPS_DIR=str(tmp / "apps"), JOB_BACKEND="posix")
        # the Voice call add-on (apps/voice) through `job app install`; the fixture state already holds voice.json and the connector's files
        subprocess.run([a.job, "app", "install", str(HERE.parent.parent / "apps" / "voice")], env=env, check=True, stdout=subprocess.DEVNULL)
        voice = tmp / "apps" / "voice"
        # a project app (a folder of a project repo) that probes the dashboard from its sandbox: fetch, a form and a popup against /api/* and a system app's API
        proj = tmp / "Code" / "probeproj" / "apps" / "probe"
        proj.mkdir(parents=True)
        (proj / "app.toml").write_text('name = "Probe"\ngroup = "Fixture"\npage = "index.html"\n')
        (proj / "index.html").write_text("""<!doctype html><title>probe</title><form id="f" method="post" action="/api/auto-held" enctype="text/plain"><input name="x" value="y"></form><script>
  var r = {};
  var done = function () { console.log("PROBE " + JSON.stringify(r)); };
  Promise.all([
    fetch("/api/status").then(function (x) { r.status = "answered " + x.status; }, function (e) { r.status = "refused " + e.name; }),
    fetch("/apps/sample/api/ping").then(function (x) { r.sample = "answered " + x.status; }, function (e) { r.sample = "refused " + e.name; }),
    fetch("/apps/sample/api/ping", { headers: { "X-App-Token": "00000000000000000000000000000000" } }).then(function (x) { r.sample_token = "answered " + x.status; }, function (e) { r.sample_token = "refused " + e.name; }),
  ]).then(function () {
    try { var w = window.open("/api/status"); try { r.popup = "read " + String(w.document.title); } catch (e) { r.popup = "refused " + e.name; } } catch (e) { r.popup = "no popup " + e.name; }
    document.getElementById("f").submit(); done();
  });
</script>""")
        env.update(JOB_PROJECT_ROOTS=str(tmp / "Code"))
        # an app that tries to get out of the viewer's frame: its page navigates its own frame to an SVG, whose script reaches for the dashboard
        evil = tmp / "apps" / "evil"
        evil.mkdir()
        (evil / "app.toml").write_text('name = "Escape test"\ngroup = "Fixture"\npage = "index.html"\n')
        (evil / "index.html").write_text("<!doctype html><title>e</title><script>location.href = 'x.svg'</script>")
        (evil / "x.svg").write_text("""<svg xmlns="http://www.w3.org/2000/svg"><script>
  var r = [];
  try { r.push("parent:" + parent.document.title); } catch (e) { r.push("parent blocked:" + e.name); }
  try { localStorage.getItem("x"); r.push("storage:open"); } catch (e) { r.push("storage blocked:" + e.name); }
  fetch("/api/apps").then(function (x) { r.push("api:" + x.status); }, function (e) { r.push("api blocked:" + e.name); }).then(function () { document.documentElement.setAttribute("data-r", r.join(" | ")); });
</script></svg>""")
    if bool(a.job) == bool(a.stub_page):
        sys.exit("give exactly one of --job and --stub-page")
    cmd = [a.job, "serve", "--port", "0"] if a.job else [sys.executable, str(HERE / "stub_server.py"), a.stub_page]
    srv, port = fixture_env.start_server(cmd, env, stderr=subprocess.DEVNULL)
    try:
        base = f"http://127.0.0.1:{port}"
        if a.job:   # stage 4: a session an agent proposed, for the Go card to show
            subprocess.run([a.job, "session", "propose", "--title", "Smoke test session", "--place", "wsl", "--dir", "/tmp", "--model", "claude-opus-5-5",
                            "--prompt", "A made-up prompt for the page smoke test.", "--why", "smoke test", "--by", "page_smoke"], env=env, check=True, stdout=subprocess.DEVNULL)
        size = {"mobile": (375, 812), "desktop": (1280, 800)}[a.viewport]
        errors, asked, notbuilt, gauges = [], [], {}, {}
        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": size[0], "height": size[1]})
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}" + ((" at " + " / ".join(str(e.stack).splitlines()[1:4])) if getattr(e, "stack", None) else "")))
            pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
            def on_resp(r):
                path = re.sub(r"^https?://[^/]+", "", r.url).split("?")[0]
                asked.append(path)
                if r.status == 200 and re.match(r"^/api/(tokens|usage)", path):
                    gauges[path] = gauges.get(path, 0) + 1
                if r.status == 404:
                    notbuilt[path] = notbuilt.get(path, 0) + 1
            pg.on("response", on_resp)
            pg.goto(base + "/", wait_until="load")
            pg.wait_for_timeout(2500)
            go_card = None
            if a.job:   # the Go card: the proposed session is drawn on the Map, fits the screen, Go and New are enabled; Dismiss removes it
                go_card = pg.evaluate("""() => { const c = [...document.querySelectorAll('#sg-list .sgc')].find((e) => e.querySelector('.sgt').textContent === 'Smoke test session'); if (!c) return null;
                  const go = c.querySelector('.sgo'), nw = document.getElementById('sg-new'), vis = (e) => !!e && e.getClientRects().length > 0;
                  return { title: c.querySelector('.sgt').textContent, chips: [...c.querySelectorAll('.sgch span')].map((e) => e.textContent), go: go ? { visible: vis(go), disabled: go.disabled } : null,
                           new_visible: vis(nw), new_disabled: nw.disabled, fits: document.documentElement.scrollWidth <= innerWidth + 1 }; }""")
                if go_card and not go_card["fits"]:
                    go_card["wider"] = pg.evaluate(map_checks.WIDER_JS)
                if go_card and go_card["go"]:
                    pg.locator("#sg-list .sgc", has_text="Smoke test session").locator(".sgd").click()
                    pg.wait_for_timeout(1500)
                    go_card["after_dismiss"] = pg.evaluate("[...document.querySelectorAll('#sg-list .sgc .sgt')].filter((e) => e.textContent === 'Smoke test session').length")
            tabs = pg.eval_on_selector_all(".tab[data-go]", "els => els.filter(e => !e.hidden && e.getClientRects().length).map(e => e.dataset.go)")
            pills = []
            for t in tabs:
                pg.click(f'.tab[data-go="{t}"]')
                pg.wait_for_timeout(1500)
                here = pg.eval_on_selector_all("[data-sh]", "els => [...new Set(els.filter(e => !e.hidden && e.getClientRects().length).map(e => e.dataset.sh))]")
                for sh in here:
                    pills.append(f"{t}:{sh}")
                    try:
                        pg.click(f'[data-sh="{sh}"]', timeout=3000)
                    except Exception as e:
                        errors.append(f"open sheet {sh}: {type(e).__name__}: {str(e).splitlines()[0][:200]}")
                        continue
                    pg.wait_for_timeout(700)
                    if sh == "bp":   # open every row, then the pull-request view of the first, then back
                        pg.evaluate("document.querySelectorAll('#bp-body details.bpi').forEach(d => { d.open = true; })")
                        pg.wait_for_timeout(400)
                        for sel in ["#bp-body [data-prv]", "#prv-list .pvl", "#prv-back"]:
                            # a locator looks the element up again at each click: the page redraws the sheet at every status poll, so a
                            # handle taken a moment ago can be detached when it is clicked
                            for i in range(min(3, pg.locator(sel).count())):
                                try:
                                    pg.locator(sel).nth(i).click(timeout=1500); pg.wait_for_timeout(400)
                                except Exception as e:
                                    errors.append(f"click {sel}: {type(e).__name__}: {str(e).splitlines()[0][:200]}")
                    pg.keyboard.press("Escape")
                    pg.wait_for_timeout(300)
            apps_report = None
            stub_tiles = None
            if a.stub_page:   # the stand-in answers /api/apps with its one recorded tile (golden 023_apps.json): the Apps tab draws it
                pg.click('.tab[data-go="apps"]')
                pg.wait_for_timeout(1500)
                stub_tiles = pg.eval_on_selector_all("#appgrid .appt .appn", "els => els.map(e => e.textContent)")
            voice_report = None
            header_report = None
            if a.job:   # a phone of 390 px with voice and push installed, notifications allowed: header order and fit, the push subscribe, both service workers, and the escape attempt
                # the full Chromium (not the headless shell, whose Notification.permission reads "denied" whatever the context grants)
                # in a normal profile (Chromium refuses the Push API in a private one, which playwright's plain contexts are)
                c2 = p.chromium.launch_persistent_context(str(tmp / "profile390"), channel="chromium", viewport={"width": 390, "height": 844}, permissions=["notifications"])
                if not a.real_push:
                    # the push service is Google's (the internet, 5 to 40 s): a stand-in subscription replaces only that one call; the permission, the
                    # worker at /apps/push/, its activation and the add-on's API calls are the real ones
                    vapid = json.loads((HERE.parent.parent / "tests" / "data" / "push" / "vapid.json").read_text())["public"]
                    init_push = """(() => { if (typeof PushManager === "undefined") return; const KEY = "pushapp-fake-sub", P = "%s";
                      const fake = (j) => ({ endpoint: j.endpoint, options: {}, toJSON: () => j, unsubscribe: () => { localStorage.removeItem(KEY); return Promise.resolve(true); } });
                      PushManager.prototype.subscribe = async function () { const j = { endpoint: "https://push.example.test/fake/" + Math.random().toString(36).slice(2), keys: { p256dh: P, auth: "AAAAAAAAAAAAAAAAAAAAAA" } }; localStorage.setItem(KEY, JSON.stringify(j)); return fake(j); };
                      PushManager.prototype.getSubscription = async function () { const j = localStorage.getItem(KEY); return j ? fake(JSON.parse(j)) : null; };
                    })()""" % vapid
                    c2.add_init_script(init_push)
                p2 = c2.pages[0] if c2.pages else c2.new_page()
                p2.on("pageerror", lambda e: errors.append(f"390 page error: {e}"))
                p2.on("console", lambda m: errors.append(f"390 console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text and "from origin 'null'" not in m.text else None)   # the escape test's own blocked fetch is expected
                p2.goto(base + "/", wait_until="load")
                p2.wait_for_selector("#callbtn:not([hidden])", timeout=20000)
                p2.wait_for_selector("#pushapp-bell", timeout=20000)
                # sampled from the moment both buttons are there: the tabs may be cut for at most 2.5 s (Python wraps the buttons within 1 s)
                cut_at = []
                t0 = time.time()
                while time.time() - t0 < 6:
                    if p2.evaluate("(() => { const n = document.querySelector('.hdr .tabs'); return n.scrollWidth > n.clientWidth + 1; })()"):
                        cut_at.append(round(time.time() - t0, 1))
                    p2.wait_for_timeout(250)
                header_report = p2.evaluate("(() => ({ order: [...document.querySelector('.hdr .topright').children].map((e) => e.id).filter((i) => i), cut_tab: (() => { const n = document.querySelector('.hdr .tabs'); return n.scrollWidth > n.clientWidth + 1; })() }))()")
                header_report["cut_seconds_after_buttons"] = cut_at
                if a.shots:
                    p2.screenshot(path=str(Path(a.shots) / "header_390.png"), clip={"x": 0, "y": 0, "width": 390, "height": 130})
                # the push subscribe finishes in a real browser: Enable -> permission -> worker at /apps/push/ -> subscription -> the add-on's API
                p2.click("#pushapp-bell")
                p2.wait_for_function("document.getElementById('pa-state').textContent !== 'Checking…'", timeout=8000)
                p2.wait_for_timeout(500)   # the sheet slides up for 0.22 s
                header_report["panel_sheet"] = p2.evaluate("(() => { const e = document.getElementById('pushapp-panel'), r = e.getBoundingClientRect(); return { bottom: Math.round(r.bottom), vh: innerHeight, backdrop: document.getElementById('pushapp-bk') ? getComputedStyle(document.getElementById('pushapp-bk')).display : 'missing', done: getComputedStyle(document.getElementById('pa-close')).display }; })()")
                if a.shots:
                    p2.screenshot(path=str(Path(a.shots) / "push_panel_390.png"))
                p2.click("#pa-btn")
                try:
                    p2.wait_for_function("document.getElementById('pa-state').textContent === 'On' || /Couldn/.test(document.getElementById('pa-note').textContent)", timeout=120000 if a.real_push else 30000)
                except Exception as e:
                    errors.append(f"push enable() did not finish: {type(e).__name__}")
                header_report["push_state"] = p2.evaluate("({state: document.getElementById('pa-state').textContent, note: document.getElementById('pa-note').textContent, detail: document.getElementById('pa-detpre').textContent})")
                p2.wait_for_function("navigator.serviceWorker.getRegistrations().then((rs) => rs.length === 2 && rs.every((r) => r.active && r.active.state === 'activated'))", timeout=15000)   # the offline copy installs on its own time
                header_report["workers"] = p2.evaluate("navigator.serviceWorker.getRegistrations().then((rs) => rs.map((r) => new URL(r.scope).pathname + ' ' + (r.active ? r.active.state : 'none')).sort())")
                p2.reload(wait_until="load")
                p2.wait_for_timeout(2500)
                header_report["workers_after_reload"] = p2.evaluate("navigator.serviceWorker.getRegistrations().then((rs) => rs.map((r) => new URL(r.scope).pathname).sort())")
                # the same Enable on a page that has no worker at `/` (the offline copy not registered, as at an address the page does not register it for):
                # `serviceWorker.ready` never resolves there, and the push subscribe must still finish
                c3 = p.chromium.launch_persistent_context(str(tmp / "profile390b"), channel="chromium", viewport={"width": 390, "height": 844}, permissions=["notifications"])
                if not a.real_push:
                    c3.add_init_script(init_push)
                c3.add_init_script("""(() => { const reg = ServiceWorkerContainer.prototype.register; ServiceWorkerContainer.prototype.register = function (u, o) {
                  return String(u).split("?")[0].endsWith("/sw.js") && !String(u).includes("/apps/") ? new Promise(() => {}) : reg.call(this, u, o); }; })()""")
                p3 = c3.pages[0] if c3.pages else c3.new_page()
                p3.goto(base + "/", wait_until="load")
                p3.wait_for_selector("#pushapp-bell", timeout=20000)
                p3.click("#pushapp-bell")
                p3.wait_for_function("document.getElementById('pa-state').textContent !== 'Checking…'", timeout=8000)
                p3.click("#pa-btn")
                try:
                    p3.wait_for_function("document.getElementById('pa-state').textContent === 'On' || /Couldn/.test(document.getElementById('pa-note').textContent)", timeout=120000 if a.real_push else 30000)
                except Exception as e:
                    errors.append(f"push enable() without a worker at / did not finish: {type(e).__name__}")
                header_report["enable_without_root_worker"] = p3.evaluate("document.getElementById('pa-state').textContent")
                c3.close()
                # the escape attempt: the page of the app `evil` in the viewer
                p2.click('.tab[data-go="apps"]')
                p2.wait_for_selector('#appgrid a.appt[data-av="evil"]', timeout=15000)
                p2.click('#appgrid a.appt[data-av="evil"]')
                p2.wait_for_timeout(3000)
                fr = [f for f in p2.frames if f.url.endswith("/apps/evil/x.svg")]
                header_report["escape"] = fr[0].evaluate("document.documentElement.getAttribute('data-r')") if fr else "the frame never reached x.svg"
                # the probe: a project page's fetch, form and popup against /api/* and a system app's API are all refused
                probe_log, form_posts = [], []
                p2.on("console", lambda m: probe_log.append(m.text) if m.text.startswith("PROBE ") else None)
                p2.on("response", lambda r: form_posts.append(r.status) if r.request.method == "POST" and r.url.endswith("/api/auto-held") else None)
                p2.click("#avback")
                p2.click('#appgrid a.appt[data-av="probe"]')
                p2.wait_for_timeout(4000)
                header_report["probe"] = {"log": probe_log, "form_post_statuses": form_posts}
                c2.close()
            if a.job:   # the Voice call add-on: the header's call button, the connector card on the Map, a call that stops at the microphone, and all of it gone with its folder
                voice_report = {}
                pg.click('.tab[data-go="map"]')
                pg.wait_for_selector("#callbtn:not([hidden])", timeout=20000)
                voice_report["button"] = pg.evaluate("(() => { const b = document.getElementById('callbtn'), r = b.getBoundingClientRect(); return { visible: r.width > 0 && r.height > 0, label: b.getAttribute('aria-label'), w: r.width, h: r.height, model_btn: !document.getElementById('localsw').hidden }; })()")
                pg.wait_for_selector("#conn .cx", timeout=20000)
                voice_report["card"] = pg.evaluate("(() => { const c = document.getElementById('conn'); return { shown: c.getClientRects().length > 0, text: c.innerText.slice(0, 200), buttons: [...c.querySelectorAll('button')].map((e) => e.textContent), pend: c.classList.contains('pend'), code_input: !!document.getElementById('connCode') }; })()")
                pg.screenshot(path=str(tmp / "voice_map.png"))
                pg.click("#callbtn")
                pg.wait_for_function("document.getElementById('cb-st').textContent === 'Call ended'", timeout=20000)
                voice_report["call"] = pg.evaluate("(() => { const b = document.getElementById('callbar'); return { shown: !b.hidden, msg: document.getElementById('cb-msg').textContent, close: document.getElementById('cb-hang').textContent, audio_loaded: !!window.VoiceAudio }; })()")
                pg.screenshot(path=str(tmp / "voice_call_ended.png"))
                pg.click("#cb-hang")
                voice_report["call_bar_closed"] = pg.evaluate("document.getElementById('callbar').hidden")
                shutil.rmtree(voice)   # the folder goes: within 20 s the page sees the list change and reloads without the button and the card
                pg.wait_for_function("!document.getElementById('callbtn') && !document.getElementById('conn') && !document.getElementById('callbar')", timeout=40000)
                voice_report["gone_with_folder"] = True
            if a.job:   # the Apps tab: tiles, the add-on's inject script, a folder app opened in the viewer (its server started by the view), Back, and the add-on gone with its folder
                apps_report = {}
                pg.click('.tab[data-go="apps"]')
                pg.wait_for_timeout(1500)
                apps_report["tiles"] = pg.eval_on_selector_all("#appgrid .appt", "els => els.map(e => ({ name: e.querySelector('.appn').textContent, av: e.dataset.av || null, ext: !!e.querySelector('.apx') }))")
                apps_report["groups"] = pg.eval_on_selector_all("#appgrid .appgl", "els => els.map(e => e.textContent)")
                apps_report["inject_ran"] = pg.evaluate("window.__sampleAddon === true && !!document.getElementById('sample-addon-mark')")
                # the push add-on's inject script put a bell in the header; its panel opens and reads its server through the proxy
                apps_report["push_bell"] = pg.evaluate("!!document.querySelector('.topright #pushapp-bell')")
                pg.click("#pushapp-bell")
                pg.wait_for_function("document.getElementById('pa-state').textContent !== 'Checking…'", timeout=8000)
                apps_report["push_panel"] = pg.evaluate("({open: !document.getElementById('pushapp-panel').hidden, state: document.getElementById('pa-state').textContent, btn: document.getElementById('pa-btn').textContent, want: Notification.permission === 'denied' ? 'Blocked' : 'Off'})")   # headless Chromium denies notifications
                apps_report["push_key_len"] = pg.evaluate("fetch('/apps/push/api/key').then((r) => r.json()).then((j) => j.key.length)")
                pg.screenshot(path=str(Path(a.shots) / f"push_panel_{a.viewport}.png" if a.shots else tmp / "push_panel.png"))
                pg.keyboard.press("Escape")
                pg.click('#appgrid a.appt[data-av="sample"]')
                fr = pg.frame_locator('#avframes iframe')
                try:
                    fr.locator("#out", has_text="server pid").wait_for(timeout=15000)
                    apps_report["viewer_page"] = fr.locator("#out").inner_text()
                except Exception as e:
                    errors.append(f"folder app in the viewer: {type(e).__name__}: {str(e).splitlines()[0][:200]}")
                apps_report["viewer_open"] = pg.evaluate("!document.getElementById('appview').classList.contains('shut')")
                apps_report["viewer_name"] = pg.inner_text("#avname")
                apps_report["viewer_sandbox"] = pg.get_attribute('#avframes iframe', "sandbox")
                pg.screenshot(path=str(tmp / "apps_viewer.png"))
                pg.click("#avback")
                pg.wait_for_timeout(500)
                apps_report["viewer_shut"] = pg.evaluate("document.getElementById('appview').classList.contains('shut')")
                shutil.rmtree(sample)   # the add-on's folder goes: within 20 s the page sees the list change and reloads
                pg.wait_for_function("window.__sampleAddon === undefined && !document.getElementById('sample-addon-mark')", timeout=40000)
                pg.wait_for_timeout(1500)
                pg.click('.tab[data-go="apps"]')
                pg.wait_for_timeout(1500)
                apps_report["tiles_after_removal"] = pg.eval_on_selector_all("#appgrid .appt .appn", "els => els.map(e => e.textContent)")
            pg.click('.tab[data-go="map"]')
            pg.wait_for_timeout(500)
            errors.extend(map_checks.paused_memory(ctx, base))     # the Map's "Everything else" box with paused jobs (Python 8a4e653)
            errors.extend(map_checks.cluster_columns(ctx, base))   # the Map's cluster columns (Python 72a736d)
            if a.job:
                errors.extend(map_checks.desktop_map(ctx, base))   # the Claude mark opens Chrome; the cluster is not stretched
            sw_registered = pg.evaluate("Promise.race([navigator.serviceWorker.ready.then((r) => new URL(r.scope).pathname === '/' ? 1 : 0), new Promise((ok) => setTimeout(() => ok(0), 10000))])")    # the offline copy (item 9: the page registers /sw.js at scope /)
            map_drawn = pg.eval_on_selector("#sec-map", "e => e.children.length > 0")
            br.close()
        dropped = sorted({p for p in asked if any(re.search(d, p) for d in DROPPED)})
        go_bad = bool(a.job) and not (go_card and go_card["go"] and go_card["go"]["visible"] and not go_card["go"]["disabled"] and go_card["new_visible"]
                                      and not go_card["new_disabled"] and go_card["fits"] and go_card["title"] == "Smoke test session" and go_card.get("after_dismiss") == 0)
        apps_bad = bool(a.stub_page) and stub_tiles != ["Made-up app", "People"]   # People is the page's own tile, last
        if a.job:
            ar = apps_report
            tl = [t for t in ar["tiles"] if t["name"] not in ("Escape test", "Probe")]   # the escape test's own tile is checked in header_390
            names = [t["name"] for t in tl]
            apps_bad = not (names == ["Made-up app", "Sample add-on", "People"] and ar["groups"] == ["Fixture", "Samples", "Workstation"] and tl[0]["ext"] and tl[1]["av"] == "sample"
                            and ar["inject_ran"] and ar.get("viewer_page", "").startswith("server pid") and ar["viewer_open"] and ar["viewer_name"] == "Sample add-on"
                            and "allow-same-origin" not in (ar["viewer_sandbox"] or "") and ar["viewer_shut"] and [n for n in ar["tiles_after_removal"] if n not in ("Escape test", "Probe")] == ["Made-up app", "People"]
                            and ar["push_bell"] and ar["push_panel"]["open"] and ar["push_panel"]["state"] == ar["push_panel"]["want"] and ar["push_panel"]["btn"] == "Enable" and ar["push_key_len"] == 87)
        header_bad = False
        if a.job:
            hr = header_report
            o = hr["order"]
            sheet = hr["panel_sheet"]
            header_bad = not (o.index("callbtn") < o.index("localsw") < o.index("pushapp-bell") < o.index("live") and not hr["cut_seconds_after_buttons"][3:]   # cut for at most about 1 s
                              and sheet["bottom"] == sheet["vh"] and sheet["backdrop"] == "block" and sheet["done"] != "none"
                              and hr["push_state"]["state"] == "On" and hr["enable_without_root_worker"] == "On" and hr["workers"] == ["/ activated", "/apps/push/ activated"] and hr["workers_after_reload"] == ["/", "/apps/push/"]
                              and len(hr["probe"]["log"]) == 1 and all(v.startswith("refused") for k, v in json.loads(hr["probe"]["log"][0][6:]).items()) and all(c >= 400 for c in hr["probe"]["form_post_statuses"])
                              and "PWNED" not in hr["escape"].upper() and "parent blocked" in hr["escape"] and "api blocked" in hr["escape"] and "storage blocked" in hr["escape"])
        voice_bad = False
        if a.job:
            vr = voice_report
            voice_bad = not (vr["button"]["visible"] and vr["button"]["w"] == 44 and vr["button"]["h"] == 44 and vr["button"]["label"] == "Start a voice call" and vr["button"]["model_btn"]
                             and vr["card"]["shown"] and vr["card"]["pend"] and "New Claude connection waiting" in vr["card"]["text"] and vr["card"]["buttons"] == ["Approve", "Refuse"] and vr["card"]["code_input"]
                             and vr["call"]["shown"] and vr["call"]["audio_loaded"] and "icrophone" in vr["call"]["msg"] and vr["call"]["close"] == "Close" and vr["call_bar_closed"] and vr["gone_with_folder"])
        report = {"voice": voice_report if a.job else None, "header_390": header_report, "apps": apps_report if a.job else {"tiles": stub_tiles}, "go_card": go_card, "tabs": tabs, "pills": pills, "map_drawn": map_drawn, "service_workers_registered": sw_registered, "js_errors": errors, "asked_dropped_routes": dropped,
                  "answered_200_gauge_routes": gauges, "answered_404_not_built": notbuilt}
        if os.environ.get("SMOKE_SHOTS"):   # keep the screenshots (phone view of the voice add-on and of the Apps viewer)
            for png in tmp.glob("*.png"):
                shutil.copy(png, Path(os.environ["SMOKE_SHOTS"]) / png.name)
        print(json.dumps(report, indent=1))
        bad = bool(errors or dropped or not tabs or not map_drawn or sw_registered != 1 or go_bad or apps_bad or voice_bad or header_bad)
        if bad:
            print("FAILED:", [n for n, v in [("js errors", errors), ("dropped routes", dropped), ("no tab", not tabs), ("map not drawn", not map_drawn), ("offline copy not registered", sw_registered != 1),
                                            ("go card", go_bad), ("apps tab", apps_bad), ("voice", voice_bad), ("header/push/escape", header_bad)] if v])
        return 1 if bad else 0
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
