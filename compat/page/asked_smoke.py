#!/usr/bin/env python3
"""Page smoke of the Asked sheet: what was asked of each session and what it answered, at 390 px and once wide.

    asked_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]

Starts `job serve --port 0` on the synthetic fixture state (never port 8765) with a Claude folder of its own, so that the only
transcripts read are the made-up ones written here; every expected count follows from them by hand. Checks the pill beside the
tabs (unread answers of the last day, no number at none), the list (Unread first, then by day; a message to every session as one
row; a session's launch brief left out), a row opening and marking itself read, More, the open row and the place held across a
redraw, the empty, building and unreadable states, no sideways scroll, and no JavaScript error. Runs under a Python with
playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, datetime, json, os, shutil, subprocess, sys, tempfile, time
from pathlib import Path
from typing import NewType

UnixS = NewType("UnixS", float)
Line = dict[str, object]   # one transcript line

HERE = Path(__file__).resolve().parent
# the dashboard's marks, as its delivery writes them
ALL = "Typed in the dashboard's box for every session (normally by the user; the dashboard cannot prove who typed it):"
VOICE = "Relayed from the user's voice chat; the connector cannot prove who spoke. Not the user's yes for anything that needs one. Answer in your own chat; a reply to the sender cannot arrive."
LONG = "\n".join(f"Line {i} of a long made-up answer." for i in range(1, 31))


def at(t: UnixS) -> str:
    """The transcript's form of a time."""
    return datetime.datetime.fromtimestamp(t, datetime.timezone.utc).isoformat().replace("+00:00", "Z")


def typed(uid: str, t: UnixS, text: str, **more: str) -> Line:
    """A message the user typed."""
    return {"type": "user", "uuid": uid, "timestamp": at(t), "isSidechain": False, "origin": {"kind": "human"}, "entrypoint": "claude-desktop",
            "cwd": "/made/up/proj", "message": {"role": "user", "content": text}, **more}


def peer(uid: str, t: UnixS, body: str) -> Line:
    """A message delivered from another process."""
    return {"type": "user", "uuid": uid, "timestamp": at(t), "isSidechain": False, "isMeta": True, "origin": {"kind": "peer", "body": body},
            "message": {"role": "user", "content": body}}


def said(t: UnixS, text: str) -> Line:
    """The assistant's reply that ends a turn."""
    return {"type": "assistant", "timestamp": at(t), "isSidechain": False,
            "message": {"id": f"m{t}", "role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": text}]}}


def add(home: Path, sid: str, title: str, lines: list[Line]) -> None:
    """Append lines to the session's transcript, titling it when new."""
    p = home / "projects" / "-made-up" / f"{sid}.jsonl"
    p.parent.mkdir(parents=True, exist_ok=True)
    head = [] if p.exists() else [{"type": "custom-title", "customTitle": title}]
    with p.open("a") as f:
        f.write("".join(json.dumps(x, separators=(",", ":")) + "\n" for x in head + lines))


def write_transcripts(home: Path, now: UnixS) -> None:
    """Unread: alpha, beta, gamma (two days old), delta's second, epsilon: 5, of which 4 answered within the last day."""
    day = 86400
    add(home, "s-alpha", "Alpha session", [typed("a1", now - 3600, "Is the **alpha** build green?"), said(now - 3500, LONG)])
    add(home, "s-beta", "Beta session", [typed("b1", now - 1800, "Which beta file failed?"), said(now - 1790, "Only `beta.txt`.")])
    add(home, "s-gamma", "Gamma session", [typed("g1", now - 2 * day, "A question of two days ago"), said(now - 2 * day + 5, "Its answer.")])
    add(home, "s-delta", "Delta session", [typed("d1", now - 7200, "First delta question"), said(now - 7190, "one"),
                                           typed("d2", now - 7000, "Second delta question"), said(now - 6990, "two")])
    add(home, "s-eps", "Epsilon session", [peer("e1", now - 900, f"{ALL}\nStatus, everyone?"), said(now - 890, "All fine here.")])
    add(home, "s-zeta", "Zeta session", [peer("z1", now - 899, f"{ALL}\nStatus, everyone?")])
    add(home, "s-eta", "Eta session", [peer("h1", now - 600, f"{VOICE}\nA question by voice")])
    add(home, "s-theta", "Theta session", [typed("t1", now - 2, "Asked just now")])
    add(home, "s-helper", "Helper session", [{"type": "bridge-session", "bridgeSessionId": "cse_made_up"},
                                             typed("p1", now - 300, "Read and carry out this made-up brief", entrypoint="cli", promptSource="typed"), said(now - 290, "Done.")])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="a folder for screenshots")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="asked_smoke_"))
    fx, claude = tmp / "fx", tmp / "claude"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    state = fx / "state"
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(state), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"))
    env.update(json.loads((fx / "env.json").read_text()))
    env["JOB_CLAUDE_HOMES"] = str(claude)
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    errors, failures = [], []

    def want(ok, what):
        if not ok:
            failures.append(what)

    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        base = f"http://127.0.0.1:{port}"
        with sync_playwright() as p:
            br = p.chromium.launch()

            def page(width, height):
                pg = br.new_context(viewport={"width": width, "height": height}).new_page()
                pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
                pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)
                return pg

            def text(pg, sel):
                return pg.evaluate("(s) => [...document.querySelectorAll(s)].map((e) => e.textContent)", sel)

            def still(pg, what):
                over = pg.evaluate("[document.documentElement.scrollWidth - innerWidth, document.getElementById('sh-body').scrollWidth - document.getElementById('sh-body').clientWidth]")
                want(over[0] <= 0 and over[1] <= 0, f"{what}: something scrolls sideways by {over}")

            def shot(pg, name):
                if a.shots:
                    Path(a.shots).mkdir(parents=True, exist_ok=True)
                    pg.screenshot(path=f"{a.shots}/{name}.png")

            pg = page(390, 844)
            pg.goto(base + "/", wait_until="load")
            pg.wait_for_selector("#askedpill", state="visible", timeout=15000)
            want(pg.inner_text("#askedpill").strip() == "Asked" and pg.is_hidden("#askedpill-dot"), "with nothing asked the pill has no dot and no number")
            pg.click("#askedpill")
            pg.wait_for_function("document.getElementById('asked-body').textContent.includes('Nothing asked in the last 7 days.')", timeout=30000)
            pg.click("#sh-x")

            now = UnixS(time.time())
            write_transcripts(claude, now)
            pg.wait_for_function("document.getElementById('askedpill-n').textContent === '4'", timeout=40000)
            want(pg.is_visible("#askedpill-dot"), "the pill has its dot")
            shot(pg, "entry")
            pg.click("#askedpill")
            pg.wait_for_selector(".ak-r", timeout=10000)
            heads = text(pg, ".ak-h2")
            want(heads[0] == "Unread · 5", f"Unread first: {heads}")
            unread = text(pg, ".ak-g:first-of-type .ak-q")
            want(unread == ["Status, everyone?", "Which beta file failed?", "Is the alpha build green?", "Second delta question", "A question of two days ago"], f"the unread rows, newest first: {unread}")
            whole = pg.inner_text("#asked-body")
            want("to all · 1 of 2 answered" in whole, "a message to every session is one row")
            want(text(pg, ".ak-q").count("Status, everyone?") == 1, "one row for the message to all")
            want("made-up brief" not in whole, "the brief a session was launched with is left out")
            want("working…" in whole and "· voice" in whole and "no answer" in whole, "working, voice and no answer are said")
            want(pg.inner_text("#sh-title").replace("\n", " ").endswith("5 unread · 1 working"), f"the counts beside the title: {pg.inner_text('#sh-title')!r}")
            still(pg, "the list")
            shot(pg, "list")

            alpha = '.ak-r[data-ak="s-alpha:a1"]'
            pg.click(alpha + " .ak-h")
            pg.wait_for_selector(alpha + " .ak-a")
            want(pg.is_visible(alpha + " [data-ak-more]"), "a long answer offers More")
            clamp = pg.evaluate("(s) => { const e = document.querySelector(s + ' .ak-a'); return e.clientHeight / parseFloat(getComputedStyle(e).lineHeight); }", alpha)
            want(11.5 < clamp < 12.5, f"the answer is cut at 12 lines, shows {clamp:.1f}")
            deadline = time.time() + 5
            while not (state / "asked_seen.json").exists() and time.time() < deadline:
                time.sleep(0.1)
            want("s-alpha:a1" in json.loads((state / "asked_seen.json").read_text()), "opening marks the row read")
            pg.wait_for_function("document.getElementById('askedpill-n').textContent === '3'", timeout=15000)
            want(text(pg, ".ak-h2")[0] == "Unread · 4" and len(text(pg, ".ak-g:first-of-type .ak-q")) == 5, "the read row stays where it was until the sheet closes")
            shot(pg, "open")
            still(pg, "an open row")

            pg.click(alpha + " [data-ak-more]")
            want(pg.evaluate("(s) => document.querySelector(s + ' .ak-a').clientHeight", alpha) > 400, "More shows the whole answer")
            pg.evaluate("document.getElementById('sh-body').scrollTop = 300")
            before = pg.evaluate("(s) => document.querySelector(s).getBoundingClientRect().top", alpha)
            add(claude, "s-iota", "Iota session", [typed("i1", UnixS(time.time()), "A new question while reading"), said(UnixS(time.time()), "Noted.")])
            pg.wait_for_function("document.getElementById('asked-body').textContent.includes('A new question while reading')", timeout=40000)
            after = pg.evaluate("(s) => document.querySelector(s).getBoundingClientRect().top", alpha)
            want(abs(after - before) <= 2, f"the redraw moved the row being read from {before} to {after}")
            want(pg.is_visible(alpha + " .ak-a") and pg.evaluate("(s) => document.querySelector(s).classList.contains('more')", alpha), "the open row and More outlast the redraw")

            beta = '.ak-r[data-ak="s-beta:b1"]'
            pg.click(beta + " .ak-h")
            pg.wait_for_selector(beta + " .ak-a")
            want(pg.is_hidden(beta + " [data-ak-more]") and not pg.query_selector(alpha + " .ak-a"), "a short answer offers no More, and one row is open at a time")
            want(pg.inner_text(beta + " .ak-a") == "Only beta.txt.", "markdown marks are not shown")

            pg.click("#sh-x")
            pg.wait_for_timeout(500)
            pg.click("#askedpill")
            pg.wait_for_selector(".ak-r")
            want("Is the alpha build green?" not in text(pg, ".ak-g:first-of-type .ak-q"), "a read row has left Unread when the sheet opens again")

            (claude / "projects" / "-made-up" / "broken.jsonl").mkdir()
            pg.wait_for_function("document.getElementById('asked-body').textContent.includes('1 transcript could not be read')", timeout=40000)

            building = page(390, 844)
            building.route("**/api/asked?*", lambda r: r.fulfill(status=200, content_type="application/json", body='{"ready": false}'))
            building.goto(base + "/", wait_until="load")
            building.click("#askedpill", timeout=15000)
            building.wait_for_function("document.getElementById('asked-body').textContent.includes('building the list…')", timeout=10000)

            wide = page(1280, 900)
            wide.goto(base + "/", wait_until="load")
            wide.click("#askedpill", timeout=15000)
            wide.wait_for_selector(".ak-r", timeout=10000)
            wide.wait_for_timeout(500)
            box = wide.evaluate("(({x, width}) => [x, width])(document.getElementById('sh').getBoundingClientRect())")
            want(box == [860, 420], f"a wide window shows the side panel: {box}")
            still(wide, "wide")
            shot(wide, "wide")

            # read everything: no dot, no number
            ids = wide.evaluate("fetch('/api/asked?limit=500').then((r) => r.json()).then((d) => d.rows.filter((r) => r.unread).map((r) => r.id))")
            wide.evaluate("(ids) => fetch('/api/asked/seen', { method: 'POST', headers: { 'X-Requested-By': 'jobs-dashboard', 'Content-Type': 'application/json' }, body: JSON.stringify({ ids }) })", ids)
            pg.wait_for_function("document.getElementById('askedpill-n').textContent === '' && document.getElementById('askedpill-dot').hidden", timeout=15000)
            br.close()
    finally:
        srv.terminate()
        srv.wait(timeout=10)
        shutil.rmtree(tmp, ignore_errors=True)
    for x in failures + errors:
        print("FAIL:", x)
    print("asked smoke:", "FAILED" if failures or errors else "ok")
    sys.exit(1 if failures or errors else 0)


if __name__ == "__main__":
    main()
