#!/usr/bin/env python3
"""Page smoke of the voice-act card: a weighty act waits, the Map shows the card at 390 px, Approve runs it, no JavaScript error.

    voice_act_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]

Starts `job serve --port 0` on the synthetic fixture state (never port 8765), switches "Voice may act" on, registers one held job and
asks to let it start by itself (`/api/hold-ok/<job>`, a weighty act; a stop is weighty too since 26 Dec 2026) through
`POST /api/connector/run` with the connector secret the server wrote (as the voice connector does). The page must show one card under
the pills (the server runs with JOB_VOICE_ACTS_NEED_TAP=true: by default the act runs on the spoken yes, and the card is
for the acts that still wait); a poll redraw must not replace the card; Approve must set the job's `needs_ok` to false and the card must go. Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, time, urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
JOB = "0101-100000-ab12"


def call(base, method, path, secret=None, body=None):
    req = urllib.request.Request(base + path, method=method, data=None if body is None else json.dumps(body).encode(),
                                 headers={"X-Requested-By": "jobs-dashboard", "Content-Type": "application/json", **({"X-Connector-Secret": secret} if secret else {})})
    with urllib.request.urlopen(req, timeout=10) as r:
        return json.loads(r.read())


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the 390 px screenshot with the card here")
    ap.add_argument("--shot-line", help="save the 390 px screenshot of the Map line (after Approve) here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="voice_act_smoke_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    state = fx / "state"
    (state / "connector").mkdir(parents=True, exist_ok=True)
    (state / "connector" / "act.json").write_text(json.dumps({"on": True, "by": "smoke", "t": time.time()}))
    (state / "jobs" / f"{JOB}.json").write_text(json.dumps({"id": JOB, "state": "held", "submitted": time.time() - 1260, "name": "alpha dev fields, beta calibration", "cmd": "true", "project": "alpha_main", "needs_ok": True}))
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(state), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_VOICE_ACTS_NEED_TAP="true", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    errors, rep = [], {}
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        base = f"http://127.0.0.1:{port}"
        secret = json.loads((state / "connector" / "deliver.json").read_text())["secret"]
        ans = call(base, "POST", "/api/connector/run", secret, {"method": "POST", "path": f"/api/hold-ok/{JOB}", "body": {}})
        rep["run_answer"] = {k: ans[k] for k in ("state",)}
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 844}).new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
            pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
            pg.goto(base + "/", wait_until="load")
            pg.wait_for_selector(".vact", timeout=10000)
            rep["cards"] = pg.eval_on_selector_all(".vact", "els => els.length")
            rep["title"] = pg.inner_text(".vact-t")
            rep["line"] = pg.inner_text(".vact-w")
            rep["detail"] = pg.inner_text(".vact-d")
            rep["left_at_start"] = pg.inner_text(".vact-left")
            rep["under_pills"] = pg.evaluate("document.getElementById('mappills').getBoundingClientRect().bottom <= document.getElementById('vacts').getBoundingClientRect().top + 1")
            rep["fits_width"] = pg.evaluate("document.querySelector('.vact').getBoundingClientRect().right <= innerWidth")
            pg.evaluate("document.querySelector('.vact').__kept = 1")
            time.sleep(5)   # two polls of the list and several status redraws
            rep["kept_through_redraws"] = pg.evaluate("document.querySelector('.vact').__kept === 1")
            rep["left_after_5s"] = pg.inner_text(".vact-left")
            if a.shot:   # the fixture's Go cards sit above the pills: scroll the pills row to the top of the screen
                pg.evaluate("window.scrollTo(0, document.getElementById('mappills').getBoundingClientRect().top + scrollY - 12)")
                pg.screenshot(path=a.shot)
            pg.click(".vact-ok")
            pg.wait_for_selector(".vact", state="detached", timeout=10000)
            pg.wait_for_function("document.getElementById('vruns').textContent.includes('Voice: let a held job start by itself')", timeout=10000)
            rep["map_line"] = pg.inner_text("#vruns")
            rep["line_under_pills"] = pg.evaluate("document.getElementById('mappills').getBoundingClientRect().bottom <= document.getElementById('vruns').getBoundingClientRect().top + 1")
            pg.evaluate("document.getElementById('vruns').__kept = 1")
            time.sleep(4)   # poll redraws
            rep["line_kept_through_redraws"] = pg.evaluate("document.getElementById('vruns').__kept === 1 && document.getElementById('vruns').textContent.includes('Voice: let a held job start by itself')")
            if a.shot_line:
                pg.evaluate("window.scrollTo(0, document.getElementById('mappills').getBoundingClientRect().top + scrollY - 12)")
                pg.screenshot(path=a.shot_line)
            # a machine added by voice: the card says a password was given and never shows it
            secret_ask = call(base, "POST", "/api/connector/run", secret, {"method": "POST", "path": "/api/setup/machine", "body": {"host": "-x", "user": "u", "password": "pw-s3cret"}})
            rep["machine_answer"] = secret_ask["state"]
            pg.wait_for_selector(".vact", timeout=10000)
            rep["machine_card"] = pg.inner_text(".vact")
            rep["password_on_page"] = "pw-s3cret" in pg.content()
            pg.click('.vact [data-va="refuse"]')
            pg.wait_for_selector(".vact", state="detached", timeout=10000)
            br.close()
        rec = json.loads((state / "jobs" / f"{JOB}.json").read_text())
        rep["job"] = {"state": rec["state"], "needs_ok": rec.get("needs_ok")}
        mm = lambda t: int(t.split(":")[0]) * 60 + int(t.split(" ")[0].split(":")[1])
        ok = (rep["run_answer"]["state"] == "pending" and rep["cards"] == 1 and rep["title"].startswith("Voice asks: let a held job start by itself")
              and rep["line"].startswith("Let") and "alpha dev fields" in rep["line"] and "alpha_main" in rep["detail"] and rep["under_pills"] and rep["fits_width"]
              and rep["kept_through_redraws"] and mm(rep["left_after_5s"]) <= mm(rep["left_at_start"]) - 3
              and rep["map_line"].startswith("Voice: let a held job start by itself \u00b7 ") and rep["line_under_pills"] and rep["line_kept_through_redraws"]
              and rep["job"] == {"state": "held", "needs_ok": False}
              and rep["machine_answer"] == "pending" and "password: given" in rep["machine_card"] and not rep["password_on_page"])
        rep["js_errors"] = errors
        print(json.dumps(rep, indent=1))
        return 0 if ok and not errors else 1
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
