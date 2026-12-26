#!/usr/bin/env python3
"""Page smoke of the voice connector card, with the voice add-on installed, on the Map at 390 px: no switch for "Voice may act",
"Answer by voice" or "Answer by tap"; with nothing stored no line names them and the sign-in card says what an approved
connection can do; each one stored off is named in one hint line with nothing to tap, which survives the card's polls; with
"Voice may act" stored off the sign-in card says the connection cannot act; no sideways scroll, no JavaScript error.

    voice_switch_smoke.py --job PATH_TO_JOB_BINARY [--shot FILE]

Starts `job serve --port 0` on the synthetic fixture state (never port 8765) with `apps/voice` installed into a scratch apps folder.
Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, base64, json, os, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
GONE = '#conn [data-conn="act"], #conn [data-conn="answer-by-voice"], #conn [data-conn="answer-by-tap"], #conn [role="switch"]'
HINT = "Off by a stored setting: "
CAN = "can then message sessions, start sessions and stop jobs"
CANNOT = "cannot message sessions, start sessions or stop jobs"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot", help="save the 390 px picture (all on, then stored off) here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="voice_switch_smoke_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    state = fx / "state"
    (state / "connector").mkdir(parents=True, exist_ok=True)
    # a waiting sign-in request shows the card in both Map views (a connected one only in the Sessions view, which needs live sessions)
    (state / "connector" / "pending.json").write_text(json.dumps({"req_id": "r1", "client_name": "Claude", "t_created": time.time(), "t_expires": time.time() + 600}))
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(state), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    env["JOB_APPS_DIR"] = str(tmp / "apps")
    env["JOB_BACKEND"] = "posix"   # the add-on's server runs without systemd
    subprocess.run([a.job, "app", "install", str(HERE.parent.parent / "apps" / "voice")], env=env, check=True, stdout=subprocess.DEVNULL)
    # its own process group, so the add-on's server ends with it
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, start_new_session=True)
    errors, rep, shots = [], {}, []

    def store(name, on):
        (state / "connector" / name).write_text(json.dumps({"on": on, "by": "smoke", "t": time.time()}))

    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2).new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
            pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
            pg.goto(f"http://127.0.0.1:{port}/", wait_until="load")
            pg.wait_for_selector("#connCode", state="visible", timeout=15000)

            def look(key):
                text = pg.inner_text("#conn")
                rep[key] = {"switches": pg.locator(GONE).count(), "can": CAN in text, "cannot": CANNOT in text,
                            "hint": [t for t in pg.locator("#conn .hint").all_inner_texts() if t.startswith(HINT)],
                            "fits_width": pg.evaluate("document.getElementById('conn').scrollWidth <= document.getElementById('conn').clientWidth && document.documentElement.scrollWidth <= innerWidth")}
                if a.shot:
                    shots.append(pg.locator("#conn").screenshot())

            def wait_hint(text):
                pg.wait_for_function("t => document.getElementById('conn').innerText.includes(t)", arg=HINT + text, timeout=15000)

            look("all_on")
            store("voiceq.json", False)
            wait_hint("Answer by voice")
            look("voice_off")
            store("act.json", False)
            store("tapq.json", False)
            wait_hint("Voice may act, Answer by voice, Answer by tap")
            time.sleep(5)   # a poll of the add-on redraws the card
            look("all_off")
            if a.shot:
                img = "".join(f"<h3>{n}</h3><img style='width:366px;display:block' src='data:image/png;base64,{base64.b64encode(s).decode()}'>" for n, s in zip(("NOTHING STORED (ALL ON)", "ANSWER BY VOICE STORED OFF", "ALL THREE STORED OFF"), shots))
                sheet = br.new_context(viewport={"width": 390, "height": 100}, device_scale_factor=2).new_page()
                sheet.set_content(f"<body style='margin:12px;font-family:sans-serif;background:#f3f4f8;color:#555'>{img}</body>")
                sheet.screenshot(path=a.shot, full_page=True)
            br.close()
        want = {"all_on": (True, []), "voice_off": (True, [HINT + "Answer by voice"]), "all_off": (False, [HINT + "Voice may act, Answer by voice, Answer by tap"])}
        ok = all(rep[k]["switches"] == 0 and rep[k]["can"] == can and rep[k]["cannot"] == (not can) and rep[k]["hint"] == hint and rep[k]["fits_width"] for k, (can, hint) in want.items())
        rep["js_errors"] = errors
        print(json.dumps(rep, indent=1))
        return 0 if ok and not errors else 1
    finally:
        os.killpg(srv.pid, signal.SIGKILL)
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
