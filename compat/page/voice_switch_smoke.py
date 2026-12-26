#!/usr/bin/env python3
"""Page smoke of the switch "Answer by voice": with the voice add-on installed, the Map's connector card at 390 px shows it beside
"Voice may act", on at first with no file; a tap turns it off (the server's file says so), survives the card's polls, and a second
tap turns it on; no JavaScript error.

    voice_switch_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]

Starts `job serve --port 0` on the synthetic fixture state (never port 8765) with `apps/voice` installed into a scratch apps folder.
Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ON = '[data-conn="answer-by-voice"]'


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the 390 px screenshot with the switch off here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="voice_switch_smoke_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    state = fx / "state"
    (state / "connector").mkdir(parents=True, exist_ok=True)
    (state / "connector" / "act.json").write_text(json.dumps({"on": True, "by": "smoke", "t": time.time()}))
    # a waiting sign-in request shows the card in both Map views (a connected one only in the Sessions view, which needs live sessions)
    (state / "connector" / "pending.json").write_text(json.dumps({"req_id": "r1", "client_name": "Claude", "t_created": time.time(), "t_expires": time.time() + 600}))
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(state), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    env["JOB_APPS_DIR"] = str(tmp / "apps")
    env["JOB_BACKEND"] = "posix"   # the add-on's server runs without systemd
    subprocess.run([a.job, "app", "install", str(HERE.parent.parent / "apps" / "voice")], env=env, check=True, stdout=subprocess.DEVNULL)
    # its own process group, so the add-on's server ends with it
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, start_new_session=True)
    errors, rep = [], {}
    saved = lambda: json.loads((state / "connector" / "voiceq.json").read_text())["on"]
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 844}).new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
            pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
            pg.goto(f"http://127.0.0.1:{port}/", wait_until="load")
            pg.wait_for_selector(ON, state="visible", timeout=15000)
            rep["at_first"] = pg.get_attribute(ON, "aria-checked")
            rep["labels"] = pg.eval_on_selector_all("#conn .crow .cx", "els => els.map(e => e.firstChild.textContent)")
            pg.click(ON)
            pg.wait_for_function(f"""document.querySelector('{ON}').getAttribute('aria-checked') === 'false'""", timeout=10000)
            time.sleep(5)   # a poll of the add-on redraws the card
            rep["after_tap"] = [pg.get_attribute(ON, "aria-checked"), saved()]
            rep["fits_width"] = pg.evaluate("document.getElementById('conn').scrollWidth <= document.getElementById('conn').clientWidth")
            if a.shot:
                pg.locator("#conn").screenshot(path=a.shot)
            pg.click(ON)
            pg.wait_for_function(f"""document.querySelector('{ON}').getAttribute('aria-checked') === 'true'""", timeout=10000)
            time.sleep(1)
            rep["after_second_tap"] = saved()
            br.close()
        ok = (rep["at_first"] == "true" and rep["labels"] == ["Voice may act", "Answer by voice", "Answer by tap"] and rep["after_tap"] == ["false", False]
              and rep["fits_width"] and rep["after_second_tap"] is True)
        rep["js_errors"] = errors
        print(json.dumps(rep, indent=1))
        return 0 if ok and not errors else 1
    finally:
        os.killpg(srv.pid, signal.SIGKILL)
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
