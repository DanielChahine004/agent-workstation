#!/usr/bin/env python3
"""A local-model session looks and works like a Claude one, at 390 px: real `job agent` sessions on a stub model beside made-up
Claude sessions on a private dashboard. A mark on both kinds' tiles; a tap on the chip mark (tile, card, list row) opens the
chat; one set of state words; an ended local session leaves the Map after 15 minutes (its end time made up) and stays in the
one Sessions list; a killed one reads Stopped; no wide Chat button, model path or prompt-cache words.

    localparity_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, re, signal, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from playwright.sync_api import sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from fixture_env import ONE, ask_question, session  # noqa: E402

HELD = "HOLD"


def call(name: str, args: dict) -> dict:
    return {"role": "assistant", "content": "Working on it.", "tool_calls": [{"id": "call_" + uuid.uuid4().hex, "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}]}


def say(text: str) -> dict:
    return {"role": "assistant", "content": text}


class Model(BaseHTTPRequestHandler):
    scripts: dict = {}   # first user message -> the replies to give, in order
    release = threading.Event()   # lets the held `--once` agent finish

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        msg = Model.scripts[req["messages"][1]["content"]].pop(0)
        if msg == HELD:
            Model.release.wait(600)
            msg = say("Done.")
        if msg == "HOLD BROKEN":
            Model.release.wait(600)
            msg = "BROKEN"
        if msg == "BROKEN":
            return self.send_error(500)
        out = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 41000, "completion_tokens": 900}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *a):
        pass


def claude(home: Path, work: Path, sid: str, pid: int, name: str, status: str, since: int, ask=None, step=None):
    """A Claude session with a claude.ai link; `step`: a tool call still running."""
    tr = session(home, sid, pid, name, work, "claude-desktop", "claude-opus-5-5", ask, status, since)
    reg = home / "sessions" / f"{pid}.json"
    d = json.loads(reg.read_text())
    d["bridgeSessionId"] = "made-up-" + sid[-4:]
    reg.write_text(json.dumps(d))
    if step:
        line = {"parentUuid": None, "isSidechain": False, "sessionId": sid, "cwd": str(work), "entrypoint": "claude-desktop", "type": "assistant", "uuid": sid + "s",
                "requestId": "s" + sid, "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()),
                "message": {"id": "s" + sid, "role": "assistant", "model": "claude-opus-5-5", "content": [{"type": "tool_use", "id": "toolu_s" + sid, "name": step[0], "input": step[1]}],
                            "usage": {"input_tokens": 1, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}}
        with tr.open("a") as f:
            f.write(json.dumps(line, separators=(",", ":")) + "\n")


# the tile of the session `name`: its state line, its mark ("chip", "spark" or none) and how opaque it is drawn
# by the whole title: "L fail" is also the start of "L failed end"
TILE = """(name) => { const g = [...document.querySelectorAll('#map-nodes .mn')].find((n) => n.querySelector('.mdesk')
        && [...n.querySelectorAll('text.t1')].map((t) => t.textContent).join('').replace(/\\s/g, '') === name.replace(/\\s/g, ''));
    if (!g) return null; let o = 1; for (let e = g; e && e.nodeType === 1; e = e.parentNode) o *= parseFloat(getComputedStyle(e).opacity);
    const m = g.querySelector('.mopen'); return { words: [...g.querySelectorAll('text.t2')].map((t) => t.textContent).join(''),
    mark: !m ? null : m.classList.contains('mchat') ? 'chip' : 'spark', opacity: o }; }"""
# the size of the element, found and measured in one step of the page: a poll redraws the cards, and an element found first and
# measured after (locator.bounding_box) can be gone by then, which reads as no box at all. null: no such element; 0 x 0: hidden
BOX = """(sel) => { const e = document.querySelector(sel); if (!e) return null; const r = e.getBoundingClientRect(); return { width: r.width, height: r.height }; }"""
ROWS = """() => [...document.querySelectorAll('#sess-map .sc')].map((r) => [r.querySelector('.sn').textContent, { word: r.querySelector('.sg').textContent,
    last: (r.querySelector('.ss') || {}).textContent || null, mark: r.querySelector('.lcgo') ? 'chip' : r.querySelector('a.aopen') ? 'spark' : null }])"""


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots")
    a = ap.parse_args()
    bad: list[str] = []

    def want(ok, what):
        print(("ok   " if ok else "FAIL ") + what)
        if not ok:
            bad.append(what)

    model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    model.daemon_threads = True
    threading.Thread(target=model.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        work, state, home = t / "code" / "demo", t / "state", t / "home" / ".claude"
        for d in (work, state / "connector", home):
            d.mkdir(parents=True)
        (state / "connector" / "tapq.json").write_text(json.dumps({"on": True, "by": "smoke", "t": time.time()}))
        (t / "config.toml").write_text(f'state_dir = "{state}"\nproject_roots = ["{t}/code"]\n')
        bindir = t / "bin"
        bindir.mkdir()
        (bindir / "job").symlink_to(Path(a.job).resolve())
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(state), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), no_proxy="127.0.0.1", JOB_TAP_HOLD="600s",
                   PATH=f"{bindir}:{env['PATH']}", JOB_BACKEND="posix", JOB_DISK_WARN="0", JOB_DISK_FLOOR="0")
        local = state / "agents" / "local"
        procs, jobs, ids, by_name = [], [], {}, {}

        def start(cmd, **kw):
            procs.append(subprocess.Popen(cmd, env=env, **kw))
            return procs[-1]

        def agent(name, script, *flags):
            task = f"Task of {name}."
            Model.scripts[task] = list(script)
            log = (t / f"{name}.log").open("w")
            p = start([a.job, "agent", *flags, "--endpoint", f"http://127.0.0.1:{model.server_port}/v1", "--model", "/srv/models/Qwen3-27B-Q4.gguf", "--name", name,
                       "--cwd", str(work), task], stdout=log, stderr=log)
            reg = local / "sessions" / f"{p.pid}.json"
            until = time.time() + 30
            while not reg.exists():
                assert time.time() < until, f"{name} never started"
                time.sleep(0.1)
            ids[name] = json.loads(reg.read_text())["sessionId"]
            return p

        def claude_session(name, **kw):
            p = start(["sleep", "900"])
            ids[name] = f"00000000-0000-4000-8000-{len(ids):012d}"
            claude(home, work, ids[name], p.pid, name, **kw)
            return p

        closing = threading.Event()

        def held_question(*args):
            try:
                ask_question(*args, timeout=600)
            except urllib.error.HTTPError as e:
                if not (e.code == 503 and closing.is_set()):   # the server's "restarting" answer to a held question as it stops
                    raise

        try:
            srv = start([a.job, "serve", "--port", "0"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            r = subprocess.run([a.job, "run", "--by", "Owner", "--why", "made-up run", "--step", "none", "--eta", "10m", "--name", "full tests", "--mem", "100M", "--threads", "1", "--", "sleep", "900"],
                               env=env, cwd=work, capture_output=True, text=True, timeout=60)
            m = re.search(r"\d{4}-\d{6}-[0-9a-f]{4}", r.stdout + r.stderr)
            assert r.returncode == 0 and m, r.stdout + r.stderr
            jobs.append(m.group(0))
            read = ("Bash", {"command": "pytest -q", "description": "Run the tests"})
            claude_session("C work", status="busy", since=20, step=read)
            past = claude_session("C past", status="idle", since=3700, step=read)
            claude_session("C idle", status="idle", since=3700)
            claude_session("C wait", status="busy", since=20, step=("Bash", {"command": f"job wait {jobs[0]}"}))
            claude_session("C ask", status="waiting", since=60, ask=ONE)
            c_end = claude_session("C end", status="idle", since=30, step=read)
            threading.Thread(target=held_question, args=(base, ids["C ask"], "toolu_" + ids["C ask"], ONE), daemon=True).start()
            agent("L work", [call("Bash", {"command": "sleep 900"})])
            agent("L wait", [call("Bash", {"command": f"job wait {jobs[0]}"})])
            agent("L ask", [call("AskUserQuestion", {"question": ONE[0]["question"], "options": [o["label"] for o in ONE[0]["options"]]})])
            agent("L end", [say("Done.")])
            crash = agent("L crash", [say("Done.")])
            old = agent("L old", [HELD], "--once")
            idle = agent("L idle", [say("Done.")])
            mid = agent("L mid", [call("Bash", {"command": "sleep 901"})])
            gone = agent("L gone", [call("Bash", {"command": "sleep 902"})])
            agent("L fail", ["BROKEN"])   # an open session whose model call failed: it waits for the next message
            agent("L failed end", ["BROKEN"])   # the same, then ended by the user

            def listed():
                with urllib.request.urlopen(base + "/api/status", timeout=20) as r:
                    return {x["id"]: x for x in json.load(r)["agents"]}

            def until(what, ok, timeout=60):
                end = time.time() + timeout
                while not ok(listed()):
                    assert time.time() < end, f"never: {what}"
                    time.sleep(0.5)

            until("all sessions listed", lambda s: all(v in s for v in ids.values()))
            until("the idle agents", lambda s: all(s[ids[n]]["status"] == "idle" for n in ("L end", "L crash", "L idle", "L fail", "L failed end")))
            until("the two commands running", lambda s: all((s[ids[n]].get("activity") or {}).get("pending") for n in ("L mid", "L gone")))
            # ended by the user; crashed; a Claude one ended
            for n in ("L end", "L failed end"):
                req = urllib.request.Request(f"{base}/api/local-chat/{ids[n]}/end", data=b"", method="POST", headers={"X-Requested-By": "jobs-dashboard"})
                urllib.request.urlopen(req, timeout=30).read()
            crash.kill()
            crash.wait(10)
            for p in (c_end, past, mid):
                p.kill()
                p.wait(10)
            # ended an hour ago: the dashboard is stopped while the `--once` agent finishes, and its last sign of life is made old
            srv.send_signal(signal.SIGSTOP)
            Model.release.set()
            assert old.wait(30) == 0
            gone.kill()
            gone.wait(10)
            for n in ("L old", "L gone"):
                (local / "alive" / ids[n]).write_text(str(time.time() - 3600))
            # runs that are over before the dashboard looks, one that succeeds and one whose model call fails
            for name, reply, ok in (("L fast", say("Counted 3 words."), True), ("L broke", "BROKEN", False)):
                task = f"Task of {name}."
                Model.scripts[task] = [reply]
                log = t / f"{name}.log"
                p = start([a.job, "agent", "--once", "--endpoint", f"http://127.0.0.1:{model.server_port}/v1", "--model", "/srv/models/Qwen3-27B-Q4.gguf", "--name", name,
                           "--cwd", str(work), task], stdout=log.open("w"), stderr=subprocess.STDOUT)
                assert (p.wait(30) == 0) == ok, log.read_text()
                ids[name] = re.search(r"session (\S+) \(", log.read_text()).group(1)
            # idle for an hour, its process still running
            reg = local / "sessions" / f"{idle.pid}.json"
            entry = json.loads(reg.read_text())
            entry["statusUpdatedAt"] = (time.time() - 3700) * 1000
            reg.write_text(json.dumps(entry))
            srv.send_signal(signal.SIGCONT)
            until("the ended ones closed", lambda s: all(s[ids[n]].get("closed") for n in ("L end", "L failed end", "L crash", "L old", "L mid", "L gone", "C end", "C past")))
            assert listed()[ids["L old"]]["status_since"] > 3000, "the made-up end time was not taken"
            time.sleep(8)   # two looks of the dashboard at the sessions

            errors: list[str] = []
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                ctx = br.new_context(viewport={"width": 390, "height": 2000}, device_scale_factor=2, color_scheme="dark", service_workers="block", has_touch=True, is_mobile=True)
                pg = None

                def fresh():
                    nonlocal pg
                    if pg:
                        pg.evaluate("sessionStorage.clear(); localStorage.removeItem('map-sessions')")
                        pg.close()
                    pg = ctx.new_page()
                    pg.on("pageerror", lambda e: errors.append(str(e)))
                    pg.goto(base, wait_until="load")
                    pg.wait_for_function("(window.__lastStatus || {}).agents", timeout=30000)
                    pg.wait_for_timeout(2500)

                def shot(stem):
                    if a.shots:
                        Path(a.shots).mkdir(parents=True, exist_ok=True)
                        pg.screenshot(path=str(Path(a.shots) / f"{stem}.png"))

                def chat_opens(where, locator, name):
                    """A tap on `locator` opens the chat of `name`."""
                    if not locator.count():
                        return want(False, f"{where}: there is a chip mark to tap")
                    locator.first.click()
                    pg.wait_for_timeout(800)
                    want(pg.locator("#lc").is_visible() and name in pg.locator("#lc-name").inner_text(), f"{where}: a tap on the chip mark opens the chat")

                fresh()
                shot("map")
                tiles = {n: pg.evaluate(TILE, n) for n in ids}
                print(tiles)
                got = {n: v and v["mark"] for n, v in tiles.items()}
                want(all(got[n] == "chip" for n in ("L work", "L wait", "L ask", "L end", "L crash")), f"each local tile has the chip mark {got}")
                want(all(got[n] == "spark" for n in ("C work", "C wait", "C ask")), f"each Claude tile has its mark {got}")
                words = {n: v and v["words"] for n, v in tiles.items()}
                for state, word in (("work", "Working"), ("wait", "Waiting"), ("ask", "Needs you"), ("end", "Finished")):
                    want(words[f"L {state}"] == words[f"C {state}"] == word, f"both kinds read {word!r}: {words[f'C {state}']!r}, {words[f'L {state}']!r}")
                want(words["L fail"] == "Idle", f"an open session whose last turn failed reads Idle, never Finished: {words['L fail']!r}")
                want(words["L failed end"] == "Stopped", f"and ended afterwards, Stopped: {words['L failed end']!r}")
                want(words["L crash"] == "Stopped", f"a killed agent's tile reads Stopped: {words['L crash']!r}")
                want(tiles["L old"] is None, f"ended over 15 min ago, it has left the Map: {tiles['L old']}")
                want(bool(tiles["L end"]) and tiles["L end"]["opacity"] == (tiles["C end"] or {}).get("opacity"), f"an ended local tile is dimmed as a Claude one, no more: {tiles['L end']} {tiles['C end']}")
                chat_opens("tile", pg.locator("#map-nodes .mn").filter(has_text="L work").locator(".mchat"), "L work")
                want(pg.evaluate("window.sheetSel ? !window.sheetSel() : true"), "and no card sheet with it")

                fresh()
                pill = pg.locator(".mpill", has_text="Sessions")
                pill.click()
                pg.wait_for_timeout(1500)
                shot("sessions")
                rows = dict(pg.evaluate(ROWS))
                print(rows)
                want(pg.locator("#sess-map .sl-more").count() == 0, "one Sessions list, no fold")
                want("L old" in rows, "an agent ended an hour ago is still in Sessions")
                want(all(rows.get(n, {}).get("mark") == "chip" for n in ("L work", "L end", "L old", "L crash")), "each local row has the chip mark")
                for state in ("work", "ask", "end", "wait"):
                    l, c = (rows.get(f"{k} {state}", {}).get("word", "").split(" · ")[0] for k in "LC")
                    want(bool(l) and l == c, f"list: the same words for {state}: {c!r}, {l!r}")
                said = re.compile(r"(Working|Thinking|Waiting( on .+?)?|Needs you|Finished|Stopped|Idle|Answered|Compacting|Not responding) · (<1 min|\d+ (min|h|d))")
                want(all(said.fullmatch(r["word"]) for r in rows.values()), f"list: every row reads a state word and an age: {sorted({r['word'] for r in rows.values()})}")
                for n in ("L wait", "C wait"):
                    want(rows.get(n, {}).get("word", "").startswith("Waiting on full tests · "), f"list: {n} names the job it waits on: {rows.get(n)}")
                for n in ("L idle", "C idle"):
                    want(rows.get(n, {}).get("word") == "Idle · 1 h", f"list: {n}, idle an hour, reads 'Idle · 1 h': {rows.get(n)}")
                for n, word, last in (("L old", "Finished", "Done."), ("L fast", "Finished", "Counted 3 words."), ("L broke", "Stopped", "Failed: "), ("L fail", "Idle", "Failed: "), ("L failed end", "Stopped", "Failed: ")):
                    r = rows.get(n, {})
                    want(r.get("word", "").startswith(word) and (r.get("last") or "").startswith(last), f"list: {n} reads {word!r} with its reply: {r or 'not listed'}")
                order = pg.evaluate("""() => { const base = JSON.parse(JSON.stringify(window.__lastStatus)), seen = [];
                    const t0 = base.t, ags = base.agents;
                    ags.forEach((a, i) => { a.status_t = t0 - 100 - 0.45 * (i % 3); });   // changed at almost the same moment
                    for (let k = 0; k < 20; k++) {
                      const st = JSON.parse(JSON.stringify(base)); st.t = t0 + 0.35 * k;
                      for (const a of st.agents) { if (k % 2 && a.status === "busy") a.status_t = t0 - 1 - k;   // a timestamp that merely refreshes
                        a.status_since = Math.max(0, Math.round(st.t - a.status_t)); }
                      window.dispatchEvent(new CustomEvent("status", { detail: st }));
                      seen.push([...document.querySelectorAll('#sess-map .sc .sn')].map((e) => e.textContent).join("|"));
                    }
                    return seen; }""")
                want(len(set(order)) == 1, f"list: 20 polls with unchanged states keep one order ({len(set(order))} orders)")
                want(rows.get("L crash", {}).get("word", "").startswith("Stopped"), f"list: a killed agent reads Stopped: {rows.get('L crash')}")
                for n, word in (("L old", "Finished · 1 h"), ("L gone", "Stopped · 1 h"), ("C past", "Finished · 1 h")):
                    want(rows.get(n, {}).get("word") == word, f"list: {n}, ended an hour ago, reads {word!r}: {rows.get(n)}")
                sizes = pg.evaluate("""() => [...document.querySelectorAll('#sess-map .sc')].map((r) => { const m = r.querySelector('.aopen').getBoundingClientRect();
                    return [m.width, m.height, r.getBoundingClientRect().height - Math.max(32, r.querySelector('.sb').getBoundingClientRect().height, r.querySelector('.sg').getBoundingClientRect().height), [r.querySelector('.sn').textContent, ...[r, r.querySelector('.sb'), r.querySelector('.sg'), r.querySelector('.aopen')].map((e) => Math.round(e.getBoundingClientRect().height))]]; })""")
                want(all(w >= 44 and h >= 44 for w, h, *_ in sizes), f"list: every mark, of both kinds, is a 44 px target {sizes[:3]}")
                want(all(s[2] <= 20 for s in sizes), f"list: the mark does not make a row taller {[s[2] for s in sizes]} {[s[3] for s in sizes if s[2] > 20]}")
                want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth"), "list: nothing scrolls sideways")
                pg.locator("#sess-search-in").fill("stopped")
                pg.wait_for_timeout(500)
                found = sorted(n for n, _ in pg.evaluate(ROWS))
                want(found == ["L broke", "L crash", "L failed end", "L gone", "L mid"], f"a search for a state word finds those rows: {found}")
                pg.locator("#sess-search-in").fill("waiting")
                pg.wait_for_timeout(500)
                found = sorted(n for n, _ in pg.evaluate(ROWS))
                want(found == ["C wait", "L wait"], f"and 'waiting' finds the waiting ones: {found}")
                pg.locator("#sess-search-in").fill("idle")
                pg.wait_for_timeout(500)
                found = sorted(n for n, _ in pg.evaluate(ROWS))
                want(found == ["C idle", "L fail", "L idle"], f"and 'idle' finds the idle ones: {found}")
                pg.locator("#sess-search-in").fill("")
                chat_opens("list row", pg.locator("#sess-map .sc").filter(has_text="L old").locator(".lcgo"), "L old")

                fresh()
                for n, word in (("L work", "Working"), ("L wait", "Waiting"), ("L ask", "Needs you"), ("L end", "Finished"), ("L crash", "Stopped"), ("L gone", "Stopped"), ("L fail", "Idle")):
                    pg.evaluate("(id) => window.openChat(id)", ids[n])
                    pg.wait_for_function("document.getElementById('lc-sub').textContent.includes('Qwen')", timeout=20000)
                    sub = pg.locator("#lc-sub").inner_text()
                    want(sub.split(" · ")[0] == word, f"the chat's header of {n} says {word!r}, as its tile: {sub!r}")
                    line = [x for x in pg.locator("#lc-tail .working").all_inner_texts() if re.search(r"· \d+ s ·", x)]
                    want(all(x.strip().split(" · ")[0] == word for x in line), f"and its status line uses the same word: {line}")
                    if n in ("L work", "L wait"):
                        want(len(line) == 1, f"{n}: there is a status line to read: {line}")
                    pg.locator("#lc-close").click()
                    pg.wait_for_timeout(500)

                for n, reply in (("L old", "Done."), ("L fast", "Counted 3 words.")):
                    fresh()
                    pg.evaluate("(id) => openSheet({ t: 'agent', id })", ids[n])
                    pg.wait_for_timeout(1200)
                    card = pg.locator(f'.sh details[data-id="{ids[n]}"]')
                    text = card.first.inner_text() if card.count() else ""
                    want(reply in text and "Qwen3-27B-Q4" in text, f"{n}: the card of a --once run has its reply and model: {text[:250]!r}")

                for n, word in (("L end", "Finished"), ("C end", "Finished"), ("L idle", "Idle"), ("C idle", "Idle"), ("L fail", "Idle"), ("L crash", "Stopped")):
                    fresh()
                    pg.evaluate("(id) => openSheet({ t: 'agent', id })", ids[n])
                    pg.wait_for_timeout(1200)
                    card = pg.locator(f'.sh details[data-id="{ids[n]}"]').first
                    head = card.locator(":scope > summary .a1").inner_text()
                    want(re.search(word + r" · (just now|\d+ (s|min|h|d) ago)", head.replace("\n", " ")) is not None, f"{n}: the card's headline says {word!r} with its age: {head!r}")
                    if n == "L fail":
                        want(card.locator(':scope > summary .ind[aria-label^="Finished"]').count() == 0, "no green tick over a failure")
                        shot("card_L_fail")

                pg.evaluate("sessionStorage.clear(); localStorage.removeItem('map-sessions')")
                wide = br.new_context(viewport={"width": 844, "height": 390}, color_scheme="dark", service_workers="block", has_touch=True, is_mobile=True).new_page()
                wide.goto(base, wait_until="load")
                wide.wait_for_function("(window.__lastStatus || {}).agents", timeout=30000)
                wide.wait_for_timeout(2500)
                for n, word in (("L crash", "Stopped"), ("L end", "Finished"), ("C end", "Finished")):
                    tile = wide.evaluate(TILE, n)
                    want(bool(tile) and tile["words"].startswith(word) and "…" not in tile["words"], f"landscape: the tile of {n} keeps its state word whole: {tile and tile['words']!r}")

                for n in ("L mid", "C end"):
                    fresh()
                    pg.evaluate("(id) => openSheet({ t: 'agent', id })", ids[n])
                    pg.wait_for_timeout(1200)
                    card = pg.locator(f'.sh details[data-id="{ids[n]}"]').first
                    steps = card.locator(".alist").first.inner_text() if card.locator(".alist").count() else ""
                    want(bool(steps) and "…" not in steps and "now" not in steps.split(), f"{n}: an ended session's steps show their age, nothing running: {steps!r}")
                    if n == "L mid":
                        head = card.locator(":scope > summary .a2").inner_text().strip()
                        want(head == "Stopped", f"killed mid-command, the headline is Stopped alone: {head!r}")
                        want("Working on it." in card.inner_text(), "Last said stays below")
                    shot("card_" + n.replace(" ", "_"))

                for n in ("L work", "L wait", "L ask", "L end", "L crash"):
                    fresh()
                    pg.evaluate("(id) => openSheet({ t: 'agent', id })", ids[n])
                    pg.wait_for_timeout(1200)
                    card = pg.locator(f'.sh details[data-id="{ids[n]}"]').first
                    text = card.inner_text()
                    want(card.locator(f':scope > summary .lcgo[data-lc="{ids[n]}"]').count() == 1 and card.locator(".corrgo[data-lc]").count() == 0, f"{n}: the chat mark is in the card's head, no wide Chat button")
                    want("Qwen3-27B-Q4" in text and "/srv/" not in text and "cache " not in text and "Answer in the Claude app" not in text, f"{n}: model by name, no path, cache words or Claude app: {text[:300]!r}")
                    head = card.locator(":scope > summary").inner_text()
                    if n == "L ask":
                        want("Asked you a question" in head, f"the question's headline as a Claude card has it: {head!r}")
                    if n == "L crash":
                        want("Stopped" in head, f"a killed agent's card reads Stopped: {head!r}")
                    if n == "L work":
                        want("working:" not in head, f"the line is what it does, with no state word before it: {head!r}")
                        box = pg.evaluate(BOX, f'.sh details[data-id="{ids[n]}"] > summary .lcgo')
                        want(bool(box) and box["width"] >= 40 and box["height"] >= 40, f"the mark is a 40 px target {box}")
                        pg.wait_for_timeout(4000)
                        want(card.locator(":scope > summary .lcgo").count() == 1, "the mark stays across polls")
                        chat_opens("card", card.locator(":scope > summary .lcgo"), n)
                    want(pg.evaluate("document.documentElement.scrollWidth <= innerWidth"), f"{n}: nothing scrolls sideways")
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            closing.set()
            Model.release.set()
            for q in procs:
                if q.poll() is None:
                    q.send_signal(signal.SIGCONT)
                    q.terminate()
            for q in procs:
                q.wait(10)
            for j in jobs:
                subprocess.run([a.job, "stop", j], env=env, capture_output=True, timeout=60)
            model.shutdown()
            if bad:
                for f in t.glob("*.log"):
                    print(f.name, f.read_text()[-1000:])
    print(f"localparity_smoke: {len(bad)} failed")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
