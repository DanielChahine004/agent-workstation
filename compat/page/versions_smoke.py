#!/usr/bin/env python3
"""Page smoke of the Versions view: `/#versions` at 390 px, no JavaScript error, the lineage drawn (forks below their base tag), the
update mode switch written to the config, the list keeps its scroll position across the page's own refresh.

    versions_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]

Starts a stub release server (GitHub's API shape) and `job serve --port 0` on a scratch HOME and state folder (never port 8765).
The binary is copied to `<versions>/o/main/v0.3.0/job`, where the server knows it as release v0.3.0 of o/main (a release build, so the
update mode can be set). Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ASSET = "job-{}-{}".format({"x86_64": "x86_64", "aarch64": "aarch64", "arm64": "aarch64"}[os.uname().machine], "darwin" if os.uname().sysname == "Darwin" else "linux")
MAIN = [("v0.4.0", "2026-02-02", "Phone alerts for finished jobs"), ("v0.3.0", "2026-01-10", "Apps tab: add your own small tools"), ("v0.2.0", "2026-01-02", "Offline copy on the phone"),
        ("v0.1.0", "2025-12-19", "First release: jobs, map, setup page")] + [(f"v0.0.{i}", f"2025-12-{i:02d}", f"Early build {i}") for i in range(9, 3, -1)]
FORK = [("v0.3.0-lab.1", "2026-01-20", "adds a lab-booking app")]


def release(repo, tag, date, note, base):
    u = f"{base}/dl/{repo}/{tag}/"
    return {"tag_name": tag, "published_at": date + "T10:00:00Z", "body": note, "prerelease": False, "draft": False,
            "assets": [{"name": ASSET, "browser_download_url": u + ASSET}, {"name": ASSET + ".sha256", "browser_download_url": u + ASSET + ".sha256"}]}


def stub_server():
    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            base = f"http://127.0.0.1:{self.server.server_port}"
            path = self.path.split("?")[0]
            if path == "/repos/o/main/releases":
                body = json.dumps([release("o/main", *r, base) for r in MAIN])
            elif path == "/repos/r/lab/releases":
                body = json.dumps([release("r/lab", *r, base) for r in FORK])
            else:
                self.send_error(404)
                return
            b = body.encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the 390 px screenshot of the page here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="versions_smoke_"))
    (tmp / "home").mkdir()
    vers = tmp / "versions"
    (vers / "o/main/v0.3.0").mkdir(parents=True)
    shutil.copy(a.job, vers / "o/main/v0.3.0/job")
    stub = stub_server()
    env = dict(os.environ, HOME=str(tmp / "home"), JOBS_STATE=str(tmp / "state"), JOB_CONFIG=str(tmp / "config.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"),
               PATH="/usr/bin:/bin", JOB_BACKEND="posix", JOB_RELEASES_API=f"http://127.0.0.1:{stub.server_port}", JOB_UPDATE_REPO="o/main", JOB_FORKS="r/lab",
               JOB_VERSIONS_DIR=str(vers))
    env.pop("JOB_FORKS")   # the page adds the fork itself below
    (tmp / "config.toml").write_text('update = "stay"\n')
    srv = subprocess.Popen([str(vers / "o/main/v0.3.0/job"), "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    errors, report = [], {}
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        base = f"http://127.0.0.1:{port}"
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 844}).new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
            pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
            pg.goto(base + "/#versions", wait_until="load")
            pg.wait_for_selector("#sec-versions .vr-row", timeout=10000)
            tags = lambda: pg.eval_on_selector_all("#sec-versions .vr-row", "els => els.map(e => ({tag: e.querySelector('.vr-tag').textContent.trim(), cls: e.className, right: (e.querySelector('.vr-btn,.vr-in')||{}).textContent, fork: !!e.closest('.vr-fork')}))")
            report["sub"] = pg.text_content("#vr-sub")
            report["rows"] = tags()
            report["shown"] = pg.eval_on_selector("#sec-versions", "e => !e.hidden")
            report["fits_width"] = pg.evaluate("document.documentElement.scrollWidth <= innerWidth + 1")
            report["mode_on"] = pg.eval_on_selector(".vr-mode.on", "e => e.dataset.vrMode")
            # a fork is added from the page and hangs below v0.3.0
            pg.fill("#vr-addin", "r/lab")
            pg.click("#vr-addform button")
            pg.wait_for_selector(".vr-fork", timeout=10000)
            report["rows_with_fork"] = [r["tag"].split(" \u00b7")[0] for r in tags()]
            report["config_forks"] = [l for l in (tmp / "config.toml").read_text().splitlines() if l.startswith("forks")]
            # the mode switch writes the config
            pg.click('[data-vr-mode="auto"]')
            pg.wait_for_function("document.querySelector('.vr-mode.on').dataset.vrMode === 'auto'", timeout=10000)
            report["config_update"] = [l for l in (tmp / "config.toml").read_text().splitlines() if l.startswith("update")]
            # the list scrolls inside the section and keeps its place across the page's own refresh (it reloads every 5 s)
            pg.evaluate("document.querySelector('.vr-list').scrollTop = 120")
            before = pg.eval_on_selector(".vr-list", "e => e.scrollTop")
            pg.wait_for_timeout(6500)
            report["scroll"] = [before, pg.eval_on_selector(".vr-list", "e => e.scrollTop")]
            report["list_scrolls"] = pg.eval_on_selector(".vr-list", "e => e.scrollHeight > e.clientHeight")
            report["page_fits_height"] = pg.evaluate("document.documentElement.scrollHeight <= innerHeight + 1")
            if a.shot:
                pg.evaluate("document.querySelector('.vr-list').scrollTop = 0")
                pg.screenshot(path=a.shot)
            # the Machine tab links to the page, and Done goes back to the Map
            pg.goto(base + "/#storage", wait_until="load")
            pg.click("#vr-link")
            report["link_opens"] = pg.wait_for_selector("#sec-versions .vr-row", timeout=5000) is not None and pg.url.endswith("#versions")
            pg.click("#vr-done")
            report["done_leaves"] = pg.eval_on_selector("#sec-versions", "e => e.hidden")
            br.close()
        rows = report["rows"]
        ok = (report["sub"].startswith("You use v0.3.0.") and "One tap switches; your jobs and settings stay." in report["sub"]
              and [r["tag"].split(" \u00b7")[0] for r in rows][:4] == ["v0.4.0", "v0.3.0", "v0.2.0", "v0.1.0"]
              and rows[0]["right"] == "Update" and "new" in rows[0]["cls"] and rows[1]["right"] == "in use" and "cur" in rows[1]["cls"] and rows[2]["right"] == "Use"
              and report["shown"] and report["fits_width"] and report["mode_on"] == "stay"
              and report["rows_with_fork"][:3] == ["v0.4.0", "v0.3.0", "r/lab v0.3.0-lab.1"] and report["config_forks"] == ['forks = ["r/lab"]']
              and report["config_update"] == ['update = "auto"'] and report["scroll"][0] > 0 and report["scroll"][0] == report["scroll"][1] and report["list_scrolls"]
              and report["page_fits_height"] and report["link_opens"] and report["done_leaves"])
        report["js_errors"] = errors
        print(json.dumps(report, indent=1))
        return 0 if ok and not errors else 1
    finally:
        srv.kill()
        srv.wait()
        stub.shutdown()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
