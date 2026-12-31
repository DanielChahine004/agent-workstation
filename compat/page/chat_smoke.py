#!/usr/bin/env python3
"""The chat view of a local-model session at 390 px: two real `job agent` sessions on a stub model and a real dashboard on a free
port. A SendMessage that fails and one that arrives, an incoming agent message shown by name, a message sent while the agent is
busy (queued, then delivered), a question answered, a failed send said in words, folds, menu and typed text kept across polls, the
"New since" line, End session through its confirm; no sideways scroll, no text under 12 px, no target under 40 px, no JavaScript error.
Also: the chat outlives a lost connection, an open question stays pinned above its options (also with the keyboard up), a draft is
never sent as an answer unannounced, the reading place and draft outlive a reload, nested lists, quotes, right-to-left text, wide
tables, a long session name, 24-hour times, Back closing one layer at a time and the card of an ended one.

    chat_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, re, signal, subprocess, sys, tempfile, threading, time, urllib.request, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from playwright.sync_api import sync_playwright, TimeoutError as PlaywrightTimeout

ME, PEER = "Local Qwen 1", "Rust workstation rebuild"
LONG_NAME = "A very long session name that describes the whole reply timeout investigation in the runner and in the server too"
ARABIC = "\u0627\u0644\u0627\u062e\u062a\u0628\u0627\u0631\u0627\u062a \u062a\u0646\u062c\u062d \u0627\u0644\u0622\u0646. \u063a\u064a\u0631\u062a \u0627\u0644\u0645\u0647\u0644\u0629 \u0625\u0644\u0649 300 \u062b\u0627\u0646\u064a\u0629."
LINK = "https://example.org/docs/timeouts_(reply)?a=1&b=2"
ASKED = "Please check the timeout in the runner file now"
LONG_PATH = "src/" + "a_very_long_folder_name/" * 4 + "runner_with_a_long_name_that_does_not_break.py"
REPLY = ("2+2 is 4.\nChecked by counting: 1, 2, 3, 4.\nNothing else changed on my side.\nThe rebuild is still running.\n"
         "Ask again if you need another sum.")
RICH = ("The peer replied **4**. The file is " + LONG_PATH + "\n\n```\nfor attempt in range(5): response = client.post(url, json=payload, timeout=REPLY_TIMEOUT_SECONDS)  # long\n```\n\n"
        "| step | result | where |\n|---|---|---|\n| read | 60 seconds was the limit before this change | " + LONG_PATH + " |\n\n"
        "1. first\n2. second\n   1. inner a\n   2. inner b\n3. third\n\n> a quoted line\n\n---\n\nSee " + LINK + ". In code: `https://not.example/a-link`\n")
ASK = ("Two files could hold the fix for the reply timeout. " + "The runner reads the model's reply and gives up after its own limit, which the dashboard knows nothing about. "
       "The server side asks the agent for new messages on a second timer, and the two limits were set by different people at different times. "
       "Changing only one of them would hide the fault on a fast machine and bring it back on a slow one, so the choice matters more than it looks. "
       "I have read both files and run the tests once; nothing is changed yet. Which one should I edit?")
OTHER = "Type another answer"
ASK2 = "One more thing: which colour should the new limit have in the log?"
OPTIONS = ["src/runner.py, where the agent reads the model's reply from the local server",
           "src/serve.py, where the dashboard asks the agent for new messages",
           "Neither yet: show me the timeout lines in both files first, then I will choose"]


def calls(*cs: tuple[str, dict]) -> dict:
    """A model answer that calls the given tools, each with a fresh call id."""
    return {"role": "assistant", "content": "", "tool_calls": [{"id": "call_" + uuid.uuid4().hex, "type": "function", "function": {"name": n, "arguments": json.dumps(a)}} for n, a in cs]}


def say(text: str) -> dict:
    """A model answer of plain text."""
    return {"role": "assistant", "content": text}


class Model(BaseHTTPRequestHandler):
    """An OpenAI-style chat endpoint. Each agent (by its task) has a list of answers; a `threading.Event` in it holds the call."""
    scripts = {}

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        todo = Model.scripts[req["messages"][1]["content"]]
        msg = todo.pop(0) if todo else say("Noted.")
        if isinstance(msg, threading.Event):
            msg.wait(120)
            msg = todo.pop(0)
        out = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *a):
        pass


# Everything drawn in the chat stays inside the screen, and no block inside it scrolls sideways.
SIDEWAYS = """() => { const bad = [...document.querySelectorAll('#lc *')].filter((e) => e.checkVisibility() && (e.getBoundingClientRect().right > innerWidth + 0.5
      || (['auto', 'scroll'].includes(getComputedStyle(e).overflowX) && e.scrollWidth > e.clientWidth + 1)));
  const log = document.getElementById('lc-log');
  return [document.documentElement.scrollWidth <= innerWidth, log.scrollWidth <= log.clientWidth, bad.slice(0, 3).map((e) => e.tagName + '.' + e.className)]; }"""
SMALL = """() => { const all = [...document.querySelectorAll('#lc *')].filter((e) => e.checkVisibility());
  const text = all.filter((e) => [...e.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim()) || e.tagName === 'TEXTAREA').filter((e) => parseFloat(getComputedStyle(e).fontSize) < 11.9);
  const taps = all.filter((e) => e.matches('button, summary, textarea') && e.getBoundingClientRect().height < 39.5);
  return [text.slice(0, 3).map((e) => e.tagName + '.' + e.className), taps.slice(0, 3).map((e) => e.tagName + '.' + e.className + ' ' + e.getBoundingClientRect().height)]; }"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save the screenshots in this folder")
    a = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    gate = threading.Event()
    later = threading.Event()
    mine = "Send the session named Rust workstation the message: what is 2+2? Then report its reply."
    theirs = "Wait for messages."
    other = "Answer in Arabic."
    stuck = threading.Event()   # the third agent's second call never answers: it is frozen, then killed
    Model.scripts = {
        other: [say(ARABIC), stuck, say("never")],
        theirs: [say("Ready.")],
        mine: [calls(("SendMessage", {"to": "Rust workstation", "text": "what is 2+2?"})),
               calls(("SendMessage", {"to": PEER, "text": "what is 2+2?"})),
               say(f'Message sent to "{PEER}" (the closest match found). Waiting for its reply before reporting back.'),
               say(RICH),
               say("Noted the longer reply."),
               # the user's "Read the runner first." starts a call that is held: the agent is working
               gate, say("Read it."),
               calls(("AskUserQuestion", {"question": ASK, "options": OPTIONS})),
               # read after the answer, with the message typed across the question's arrival; it brings a second, short question
               dict(calls(("AskUserQuestion", {"question": ASK2, "options": ["red", "blue"]})), content="I will edit src/runner.py."),
               say("Blue it is."),
               later,
               calls(*[("Bash", {"command": "true"})] * 2, ("Bash", {"command": "grep -rn TIMEOUT ."}), ("Bash", {"command": "false"}), *[("Read", {"file_path": "notes.txt"})] * 8),
               say("The runner gave up after 60 seconds. It now waits 300 seconds. One test failed on the first run because it expected the old limit; I updated it and all tests pass.\n\n"
                   + "I committed the change on its own branch. Nothing is pushed or merged.\n\n" * 8 + "Say which you want first.")],
    }
    model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    model.daemon_threads = True
    threading.Thread(target=model.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        work = t / "code" / "demo"
        work.mkdir(parents=True)
        (work / "notes.txt").write_text("one TIMEOUT .\n")
        (t / "home").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), no_proxy="127.0.0.1")
        local = t / "state" / "agents" / "local"
        procs = []

        def start(cmd, **kw):
            procs.append(subprocess.Popen(cmd, env=env, **kw))
            return procs[-1]

        def agent(name, task):
            log = (t / f"{name}.log").open("w")
            p = start([a.job, "agent", "--endpoint", f"http://127.0.0.1:{model.server_port}/v1", "--model", "/srv/models/Qwen3-27B-Q4.gguf", "--name", name,
                       "--cwd", str(work), task], stdout=log, stderr=log)
            reg = local / "sessions" / f"{p.pid}.json"
            until = time.time() + 20
            while not reg.exists():
                assert time.time() < until, f"{name} never started"
                time.sleep(0.1)
            return p, json.loads(reg.read_text())["sessionId"]

        def inbox(sid, sender, text):
            with (local / "inbox" / f"{sid}.jsonl").open("a") as f:
                f.write(json.dumps({"t": time.time(), "from": sender, "kind": "tell", "text": text}) + "\n")

        try:
            srv = start([a.job, "serve", "--port", "0"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")
            peer_proc, peer = agent(PEER, theirs)
            # a message is resolved against the dashboard's latest sample: wait until it lists the peer, so the first one can name it
            until = time.time() + 40
            while True:
                with urllib.request.urlopen(base + "/api/status", timeout=30) as r:
                    if any(x.get("name") == PEER for x in json.load(r).get("agents") or []):
                        break
                assert time.time() < until, "the dashboard never listed the peer"
                time.sleep(0.5)
            me_proc, me = agent(ME, mine)

            errors = []
            with sync_playwright() as p:
                br = p.chromium.launch()
                # a 12-hour locale: the chat's times are 24-hour whatever the device says
                ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, color_scheme="dark", locale="en-US", service_workers="block")
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                offline = []   # not empty while the connection is cut: the page logs each failed poll then
                pg.on("console", lambda m: m.type == "error" and "Failed to load resource" not in m.text and not (offline and "Failed to fetch" in m.text) and errors.append(m.text))

                def has(text: str, timeout: int = 45000) -> None:
                    """Waits until the chat shows `text`; on a timeout prints what it shows."""
                    try:
                        pg.wait_for_function("(t) => document.getElementById('lc').innerText.includes(t)", arg=text, timeout=timeout)
                    except Exception:
                        print("the chat shows:", pg.locator("#lc").inner_text()[-1500:])
                        raise

                def open_chat(sid: str = me, name: str = ME):
                    if pg.url.startswith("http"):
                        pg.evaluate("sessionStorage.removeItem('lc-open')")   # a fresh visit, not a reload of the open chat
                    pg.goto(base, wait_until="load")
                    pg.wait_for_function("(id) => ((window.__lastStatus || {}).agents || []).some((x) => x.id === id)", arg=sid, timeout=30000)
                    pg.evaluate("(id) => openSheet({ t: 'agent', id })", sid)
                    button = pg.locator(f'.sh [data-lc="{sid}"]').first
                    button.wait_for(timeout=20000)
                    if sid == me:
                        shot("button")
                    button.click()
                    pg.locator("#lc-name", has_text=name).wait_for(timeout=20000)

                def soon(js: str, arg: object = None, timeout: int = 10000) -> bool:
                    """Whether `js` comes true within `timeout`."""
                    try:
                        pg.wait_for_function(js, arg=arg, timeout=timeout)
                        return True
                    except PlaywrightTimeout:
                        return False

                def back_in_chat(layer: str, js_gone: str) -> None:
                    """Back with a layer open closes that layer only."""
                    pg.go_back()
                    want(soon(js_gone, timeout=5000) and pg.locator("#lc").is_visible(), f"Back closes the {layer} only")
                    if not pg.locator("#lc").is_visible():
                        open_chat()

                def shot(stem):
                    if a.shots:
                        pg.wait_for_timeout(400)
                        pg.screenshot(path=str(Path(a.shots) / f"chatpage_{stem}.png"))

                def layout(state):
                    got = pg.evaluate(SIDEWAYS)
                    want(got == [True, True, []], f"{state}: nothing scrolls sideways {got}")
                    got = pg.evaluate(SMALL)
                    want(got == [[], []], f"{state}: text at least 12 px, targets at least 40 px {got}")

                def poll():
                    pg.wait_for_timeout(4500)

                open_chat()
                has("Waiting for its reply")
                inbox(me, "session-" + peer[:8], "4")
                has("The peer replied")
                items = pg.locator("#lc-items")
                want(pg.locator("#lc .agent-m .ah b").inner_text() == PEER, "an incoming agent message shows the sender's name")
                text = pg.locator("#lc").inner_text()
                want(peer[:8] not in text and "session-" not in text and "SendMessage" not in text, "no raw id and no raw tool name anywhere")
                want("2 messages, 1 not sent" in items.inner_text(), "two sends in a row fold into one line")
                want("Qwen3-27B-Q4" in pg.locator("#lc-sub").inner_text() and "Finished" in pg.locator("#lc-sub").inner_text(), f"state and model: {pg.locator('#lc-sub').inner_text()}")
                layout("idle")
                want(pg.locator("#lc-text").get_attribute("placeholder") == "Message", "the box's placeholder is short enough not to be sliced")
                times = pg.locator("#lc-items").inner_text()
                day = pg.locator("#lc-date")
                dated = day.inner_text() if day.count() else ""
                want(re.search(r"\b\d\d:\d\d\b", times) is not None and not re.search(r"\b[AP]M\b", times), "times are 24-hour")
                want(re.fullmatch(r"(Mon|Tue|Wed|Thu|Fri|Sat|Sun) \d{1,2} (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)", dated) is not None, f"the date reads as Mon 28 Dec: {dated!r}")
                want(day.count() == 1 and day.is_visible(), "the date line stays in view")

                # the connection goes: the chat stays and says so, and carries on when it is back
                offline.append(1)
                ctx.set_offline(True)
                pg.wait_for_timeout(17000)
                want(pg.locator("#lc").is_visible(), "the chat stays open without a connection")
                want(pg.locator("#lc-net").count() == 1 and pg.locator("#lc-net").is_visible() and "econnecting" in pg.locator("#lc-net").inner_text(), "it says it is reconnecting")
                shot("offline")
                ctx.set_offline(False)
                want(soon("!document.getElementById('lc').hidden && (document.getElementById('lc-net') || {}).hidden === true", timeout=30000), "the line goes when the dashboard answers again")
                pg.wait_for_timeout(1000)
                offline.clear()
                if not pg.locator("#lc").is_visible():
                    open_chat()
                    has("Waiting for its reply")
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = 0")
                shot("idle")

                fold = pg.locator("#lc details.tool").first
                fold.locator(":scope > summary").click()
                want("did you mean" not in fold.locator(":scope > summary").inner_text() and "Delivered to " + PEER in fold.inner_text(), "the opened line lists each message's outcome in words")
                want("did you mean " + PEER in fold.inner_text(), "the opened line names the suggested session")
                pg.locator("#lc-text").fill("typed but not sent")
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = 40")
                poll()
                want(fold.evaluate("(e) => e.open"), "the folded line opens and stays open across polls")
                want(pg.locator("#lc-text").input_value() == "typed but not sent", "typed text survives the polls")
                want(pg.locator("#lc-log").evaluate("(e) => Math.abs(e.scrollTop - 40) < 2"), "the scroll position is kept")
                layout("opened line")
                shot("tool")
                pg.locator("#lc-more").click()
                poll()
                want(pg.locator("#lc-menu").is_visible(), "the open menu stays across polls")
                shot("menu")
                back_in_chat("menu", "document.getElementById('lc-menu').hidden")

                # a send the server refuses is said in words and the text stays
                pg.route("**/api/say", lambda r: r.fulfill(status=409, content_type="application/json", body='{"ok": false, "why": "made-up refusal"}'))
                pg.locator("#lc-send").click()
                pg.locator("#lc-err", has_text="Not sent: made-up refusal").wait_for(timeout=10000)
                want(pg.locator("#lc-text").input_value() == "typed but not sent", "after a refusal the text is still in the box")
                pg.unroute("**/api/say")

                # an incoming message of five lines is cut to four with "more"
                inbox(me, "session-" + peer[:8], REPLY)
                has("The rebuild is still running")
                block = pg.locator("#lc .agent-m").last
                pg.wait_for_timeout(1500)
                block.scroll_into_view_if_needed()
                want(block.locator(".more").is_visible(), "a long agent message shows more")
                want(block.locator(".ab").evaluate("(e) => e.scrollHeight > e.clientHeight"), "and is cut")
                layout("long agent message")
                shot("agentlong")
                block.locator(".ah").click()
                poll()
                want(block.evaluate("(e) => e.open") and not block.locator(".more").is_visible(), "a tap anywhere on the block opens it, and it stays open")

                # nested lists, a quote, a rule, a wide table as stacked rows, long code wrapped
                rich = pg.locator("#lc .said-m", has_text="The peer replied")
                want(rich.locator("ol > li > ol > li").count() == 2 and rich.locator(".md > ol > li").count() == 3, "a nested list numbers inside its item")
                want(rich.locator("blockquote").count() == 1 and rich.locator("hr").count() == 1, "a block quote and a rule are drawn")
                want(rich.locator("p[dir=auto]").count() >= 1 and rich.locator("li[dir=auto]").count() == 5, "each paragraph and list item has its own direction")
                want(rich.locator(".mdt.stack").count() == 1, "a table wider than the column is stacked")
                links = rich.locator("a").evaluate_all("(a) => a.map((e) => [e.getAttribute('href'), e.textContent])")
                want(links == [[LINK, LINK]], f"a bare web address is a link, one in code is not: {links}")
                want(rich.locator(".mdt td").first.evaluate("(e) => getComputedStyle(e, '::before').content") == '"step"', "each cell carries its column's name")
                row = rich.locator(".mdt td").evaluate_all("(c) => c.map((e) => { const v = e.querySelector(':scope > span'); if (!v) return null; const a = e.getBoundingClientRect(), b = v.getBoundingClientRect(); return [Math.round(b.top - a.top), Math.round(b.left - a.left)]; })")
                want(len(row) == 3 and all(x and x[0] <= 4 and x[1] >= 40 for x in row), f"a stacked cell has its label and value on one line {row}")
                rich.locator(".mdt").evaluate("(e) => e.scrollIntoView({ block: 'center' })")
                shot("table")
                for where in (0, 60, 200, 420, 100000):
                    pg.locator("#lc-log").evaluate("(e, y) => e.scrollTop = y", where)
                    pg.wait_for_timeout(150)
                    got = pg.evaluate("""() => { const d = document.getElementById('lc-date'); if (!d || !d.checkVisibility()) return null; const a = d.getBoundingClientRect(), l = document.getElementById('lc-log').getBoundingClientRect();
                        const over = [...document.querySelectorAll('#lc-log *')].filter((e) => getComputedStyle(e).position === 'sticky').length;
                        return [a.bottom <= l.top + 0.5, over]; }""")
                    want(got == [True, 0], f"at scroll {where} the date line covers no text {got}")
                    if where == 200:
                        shot("datestrip")

                # the reading place and the draft outlive a close and a reload
                pg.locator("#lc-text").fill("kept draft")
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = 60")
                pg.wait_for_timeout(500)
                pg.locator("#lc-close").click()
                pg.locator(f'.sh [data-lc="{me}"]').first.click()
                has("The rebuild is still running")
                pg.wait_for_timeout(500)
                top = pg.locator("#lc-log").evaluate("(e) => e.scrollTop")
                want(abs(top - 60) < 6, f"reopened at the same place ({top})")
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = 60")
                pg.wait_for_timeout(500)
                pg.reload(wait_until="load")
                want(soon("!document.getElementById('lc').hidden", timeout=5000), "a reload with the chat open opens it again")
                if not pg.locator("#lc").is_visible():
                    open_chat()
                has("The rebuild is still running")
                pg.wait_for_timeout(500)
                top = pg.locator("#lc-log").evaluate("(e) => e.scrollTop")
                want(pg.locator("#lc-text").input_value() == "kept draft", "the draft outlives a reload")
                want(abs(top - 60) < 6, f"the same place after a reload ({top})")
                pg.locator("#lc-text").fill("")
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = e.scrollHeight")

                # busy: a message starts a held model call; a second one is queued, then delivered
                pg.locator("#lc-text").fill("Read the runner first.")
                pg.locator("#lc-send").click()
                has("Delivered · ")
                pg.wait_for_function("document.querySelector('#lc .working') && document.querySelector('#lc .working').innerText.includes('last sign from the agent')", timeout=30000)
                want(pg.locator("#lc-sub").inner_text().startswith(("Working", "Thinking")), "the header says Working")
                shot("working")
                pg.locator("#lc-text").fill("And a second message while you work.")
                pg.locator("#lc-send").click()
                has("Queued · read after the current step")
                want(pg.locator("#lc-text").input_value() == "", "the box empties once sent")
                layout("queued")
                shot("queued")
                pg.locator("#lc-text").click()
                pg.keyboard.type("Also make the axes ")
                gate.set()
                pg.wait_for_function("!document.getElementById('lc').innerText.includes('Queued')", timeout=45000)
                mineb = pg.locator("#lc .me", has_text="And a second message").inner_text()
                want("Delivered · " in mineb, f"the queued message reads delivered: {mineb!r}")

                # a question arrives while a message is being typed: the box is not touched, and it stays an ordinary message
                has("Question for you")
                pg.keyboard.type("logarithmic please")
                whole = "Also make the axes logarithmic please"
                want(pg.locator("#lc-text").input_value() == whole, f"the box holds the whole message: {pg.locator('#lc-text').input_value()!r}")
                want(pg.locator("#lc-send").inner_text() == "Send" and pg.locator("#lc-text").get_attribute("placeholder") == "Message", "the box always sends a message")
                text = pg.locator("#lc").inner_text()
                want("Draft set aside" not in text and "this answers the question" not in text, "no line about a draft")
                want(pg.locator("#lc-opts .qopt").all_inner_texts() == OPTIONS + [OTHER], "a button for each option, then Type another answer")
                want(pg.locator("#lc-sub").inner_text().startswith("Needs you"), f"the header says Needs you: {pg.locator('#lc-sub').inner_text()}")
                pg.locator("#lc-opts .qopt:not([disabled])").first.wait_for(timeout=30000)   # the dashboard lists the question
                pg.locator("#lc-send").click()
                has("Queued · read after your answer")
                want(pg.locator("#lc .me", has_text=whole).count() == 1 and pg.locator("#lc .ask.done").count() == 0 and pg.locator("#lc-pin").is_visible(),
                     "it went as one ordinary message, and the question is still open")
                pg.locator("#lc-text").evaluate("(e) => e.blur()")
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = 0")
                pg.wait_for_timeout(300)
                pinned = """() => { const q = document.getElementById('lc-q'), o = document.getElementById('lc-opts');
                    if (!q || !q.checkVisibility()) return null; const a = q.getBoundingClientRect(), b = o.getBoundingClientRect();
                    return { text: q.innerText, gap: b.top - a.bottom, top: a.top }; }"""
                got = pg.evaluate(pinned)
                want(bool(got) and ASK in got["text"] and -1 <= got["gap"] <= 24 and got["top"] >= 0, f"scrolled up, the question stays directly above its options {got}")
                shot("pinned")
                cut = """() => ['lc-qs', 'lc-opts'].map((id) => { const e = document.getElementById(id); if (!e || !e.checkVisibility()) return null;
                    const hidden = [e.scrollTop > 1, e.scrollHeight - e.clientHeight - e.scrollTop > 1], signed = [e.classList.contains('moreabove'), e.classList.contains('morebelow')];
                    const fades = !signed.some(Boolean) || getComputedStyle(e).maskImage.includes('gradient');
                    return { ok: hidden[0] === signed[0] && hidden[1] === signed[1] && fades }; })"""
                got = pg.evaluate(cut)
                want(all(x is None or x["ok"] for x in got) and got[0] is not None, f"whatever is cut is signed by a fade {got}")
                layout("question")

                # keyboard up: the question, its options and the answer field take the chat's room
                place = pg.locator("#lc-log").evaluate("(e) => e.scrollTop")
                pg.set_viewport_size({"width": 390, "height": 480})
                pg.locator("#lc-text").focus()
                pg.wait_for_timeout(500)
                size = """() => { const p = document.getElementById('lc-pin'); return [p.scrollHeight, p.clientHeight, p.scrollHeight <= 2 * p.clientHeight && p.clientHeight >= 280]; }"""
                want(pg.locator("#lc-log").is_hidden(), "the old chat is hidden")
                got = pg.evaluate(size)
                want(got[2], f"the block takes the room, and one short scroll reaches all of it {got}")
                want(pg.evaluate("['lc-qs', 'lc-opts'].every((id) => { const e = document.getElementById(id); return !!e && e.scrollHeight <= e.clientHeight + 1; })"), "with one scroll, not scrolls inside scrolls")
                pg.locator("#lc-pin").evaluate("(e) => e.scrollTop = 0")
                pg.wait_for_timeout(200)
                layout("question, keyboard up")
                shot("small")
                pg.locator("#lc-pin").evaluate("(e) => e.scrollTop = e.scrollHeight")
                pg.wait_for_timeout(200)
                want(pg.evaluate("""() => { const p = document.getElementById('lc-pin').getBoundingClientRect(), b = [...document.querySelectorAll('#lc-opts .qopt')].pop().getBoundingClientRect();
                    return b.bottom <= p.bottom + 1 && b.top >= p.top; }"""), "scrolled to its end, the last option is whole")
                other_btn = pg.locator("#lc-opts .qopt", has_text=OTHER)
                if other_btn.count():
                    other_btn.click()
                want(soon("document.activeElement && document.activeElement.id === 'lc-ans'", timeout=3000), "Type another answer opens its own field and focuses it")
                if pg.locator("#lc-ans").count() and pg.locator("#lc-ans").is_visible():
                    pg.keyboard.type("half an answ")
                    pg.locator("#lc-ans").scroll_into_view_if_needed()
                    want(pg.locator("#lc-log").is_hidden() and pg.locator("#lc-ansgo").is_visible(), "the field and its Answer button are in the block")
                    layout("answer field, keyboard up")
                    pg.locator("#lc-ansx").click()
                want(pg.locator("#lc-text").input_value() == "", "closing it leaves the message box as it was")
                pg.locator("#lc-text").evaluate("(e) => e.blur()")
                pg.set_viewport_size({"width": 390, "height": 844})
                pg.wait_for_timeout(300)
                want(pg.locator("#lc-log").is_visible() and abs(pg.locator("#lc-log").evaluate("(e) => e.scrollTop") - place) < 40, "the keyboard gone, the chat is back where it was")

                # a reload with the question open: the chat is back, the box as it was
                pg.locator("#lc-text").fill("kept for later")
                pg.reload(wait_until="load")
                want(soon("!document.getElementById('lc').hidden && document.getElementById('lc').innerText.includes('Question for you')", timeout=15000)
                     and pg.locator("#lc-text").input_value() == "kept for later", "after a reload the chat is open with the question and the box's text")
                pg.go_back()
                want(soon("document.getElementById('lc').hidden", timeout=5000), "Back closes the reopened chat")
                open_chat()
                has("Question for you")
                # a half-typed answer is dropped for a tapped option
                pg.locator("#lc-opts .qopt:not([disabled])", has_text=OTHER).wait_for(timeout=30000)
                pg.locator("#lc-opts .qopt", has_text=OTHER).click()
                pg.locator("#lc-ans").fill("half an answ")
                pg.locator("#lc-opts .qopt").first.click()
                has("I will edit src/runner.py.")
                done = pg.locator("#lc .ask.done").first
                want(OPTIONS[0] in done.inner_text() and "half an answ" not in pg.locator("#lc").inner_text(), "the tapped option is the answer; the half-typed one is gone")
                want(pg.locator("#lc-text").input_value() == "kept for later", "and the message box is unchanged")
                want(done.locator("b").first.evaluate("(e) => { const p = document.createElement('i'); p.style.color = 'var(--queue)'; e.parentNode.appendChild(p); const q = getComputedStyle(p).color; p.remove(); return getComputedStyle(e).color !== q; }"), "the answered question has lost its amber")

                # the second question, answered in its own field; the message box keeps its draft
                has(ASK2)
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = e.scrollHeight")
                pg.locator("#lc-opts .qopt:not([disabled])", has_text=OTHER).wait_for(timeout=30000)
                shot("question")
                pg.locator("#lc-opts .qopt", has_text=OTHER).click()
                want(pg.locator("#lc-ans").input_value() == "", "the field starts empty for a new question")
                pg.locator("#lc-ans").fill("green, please")
                layout("answer field")
                shot("answerfield")
                pg.locator("#lc-ansgo").click()
                has("Blue it is.")
                want(pg.locator("#lc-pin").is_hidden(), "the pinned block leaves once answered")
                want(pg.locator("#lc .ask.done").count() == 2 and "green, please" in pg.locator("#lc .ask.done").last.inner_text(), "the typed answer is the answer")
                want(pg.locator("#lc-text").input_value() == "kept for later", "answering leaves the message box as it was")
                pg.locator("#lc-text").fill("")

                # end session: menu, confirm, keep
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = e.scrollHeight")
                pg.locator("#lc-more").click()
                pg.locator("#lc-end").click()
                want(pg.locator("#lc-confirm").evaluate("(e) => e.open"), "End session asks first")
                poll()
                want(pg.locator("#lc-confirm").evaluate("(e) => e.open"), "the confirm stays across polls")
                want("only the current reply" not in pg.locator("#lc-confirm").inner_text(), "the confirm does not speak of stopping one reply")
                layout("confirm")
                shot("end")
                back_in_chat("confirm", "!document.getElementById('lc-confirm').open")
                pg.locator("#lc-more").click()
                pg.locator("#lc-end").click()
                pg.locator("#lc-keep").click()
                want(me_proc.poll() is None and not pg.locator("#lc-confirm").evaluate("(e) => e.open"), "Keep it keeps it")
                pg.locator("#lc-more").click()

                # away and back: the "New since" line, opened there, with a button to the latest
                pg.locator("#lc-close").click()
                want(pg.locator("#lc").is_hidden(), "the X closes the chat")
                later.set()
                pg.wait_for_timeout(500)
                inbox(me, "session-" + peer[:8], ASKED)
                inbox(me, "session-" + "0" * 8, "who am I")
                time.sleep(8)
                open_chat()
                has("New since")
                has("12 steps, 1 failed")
                has("another session")
                pg.locator("#lc-jump").wait_for(timeout=10000)
                top = pg.evaluate("document.querySelector('#lc .new').getBoundingClientRect().top - document.getElementById('lc-log').getBoundingClientRect().top")
                want(0 <= top < 40, f"the chat opens at the New since line ({top} px below the top)")
                clear = pg.evaluate("document.getElementById('lc-log').getBoundingClientRect().bottom <= document.getElementById('lc-jump').getBoundingClientRect().top + 0.5")
                want(clear, "the Latest button covers no message text")
                layout("return")
                shot("return")
                pg.locator("#lc-jump").click()
                want(pg.locator("#lc-jump").is_hidden(), "Latest jumps to the end")
                steps = pg.locator("#lc details.tool", has_text="12 steps")
                steps.locator(":scope > summary").click()
                failed = steps.locator("details.step", has_text="failed")
                failed.locator("summary").click()
                poll()
                want(failed.evaluate("(e) => e.open") and "the command failed" in failed.inner_text(), "a step opens to its input and result and stays open")
                want("grep -rn TIMEOUT ." in steps.inner_text(), "a command keeps its final dot")
                layout("opened steps")
                shot("steps")

                pg.locator("#lc-more").click()
                pg.locator("#lc-end").click()
                pg.locator("#lc-doend").click()
                has("This session has ended.")
                done = pg.locator(f'.sh details[data-id="{me}"] > summary').first
                want(done.locator('[aria-label^="Finished"]').count() == 1, f"the card reads Finished at once: {done.inner_text()[:200]!r}")
                me_proc.wait(10)
                want(pg.locator("#lc-text").is_disabled() and pg.locator("#lc-more").is_hidden(), "an ended session takes no more messages")
                want(peer_proc.poll() is None, "the other session still runs")
                shot("ended")
                pg.go_back()
                want(pg.locator("#lc").is_hidden(), "Back closes the chat")

                # the card and the Map read Finished, and the card says who asked
                want(soon("(id) => ((window.__lastStatus || {}).agents || []).some((x) => x.id === id && x.closed)", arg=me, timeout=30000), "the dashboard lists it as closed")
                pg.wait_for_timeout(2000)
                card = pg.locator(f'.sh details[data-id="{me}"]').first
                dim = "(e) => { let o = 1; for (; e && e.nodeType === 1; e = e.parentNode) o *= parseFloat(getComputedStyle(e).opacity); return o; }"
                text = card.inner_text()
                want(card.locator('[aria-label^="Finished"]').count() == 1 and "Stopped" not in text, f"ended by the user, the card reads Finished as a Claude one does: {text[:200]!r}")
                want(card.evaluate(dim) > 0.9, "an ended card is not dimmed apart")
                live = pg.locator(f'details[data-id="{peer}"]').first
                text = live.inner_text() if live.count() else ""
                want(live.locator('[aria-label^="Finished"]').count() == 1, f"a just-finished live session's card has the tick, as a Claude one: {text[:200]!r}")
                word = pg.evaluate("window.localState ? window.localState({ entrypoint: 'local-agent', status: 'busy', silent: true }).label : null")
                want(word == "Not responding", f"a silent agent reads not responding on the card and tile too: {word}")
                asked = card.locator(".a3").inner_text()
                want(f"{PEER} wrote:" in asked and ASKED in asked and "session-" not in asked and "asked" not in asked, f"the card names who asked: {asked!r}")
                pg.locator("#sh-x").click()
                pg.locator('.tab[data-go="map"]').first.click()
                pg.wait_for_timeout(2500)
                tiles = pg.evaluate("document.getElementById('map-nodes').textContent")
                tile = """(name) => { const g = [...document.querySelectorAll('#map-nodes .mn')].find((n) => n.textContent.includes(name)); if (!g) return null;
                    let o = 1; for (let e = g; e && e.nodeType === 1; e = e.parentNode) o *= parseFloat(getComputedStyle(e).opacity); return [g.textContent, o]; }"""
                mine, theirs_tile = pg.evaluate(tile, ME), pg.evaluate(tile, "Rust workstation")
                want(bool(mine) and "Finished" in mine[0] and mine[1] > 0.9, f"the Map tile reads Finished, not dimmed apart: {mine}")
                want(bool(theirs_tile) and "Finished" in theirs_tile[0] and theirs_tile[1] > 0.9, f"a just-finished live tile reads Finished: {theirs_tile}")
                shot("map")

                # a long name, right-to-left text
                other_proc, third = agent(LONG_NAME, other)
                open_chat(third, "A very long session name")
                has(ARABIC[:8])
                got = pg.evaluate("""() => { const n = document.getElementById('lc-name'), l = parseFloat(getComputedStyle(n).lineHeight) || parseFloat(getComputedStyle(n).fontSize) * 1.25;
                    return [Math.round(n.clientHeight / l), n.scrollHeight > n.clientHeight + 1]; }""")
                want(got == [2, True], f"a long name takes two lines, then an ellipsis {got}")
                want(pg.locator("#lc .said-m p").first.evaluate("(e) => getComputedStyle(e).direction") == "rtl", "Arabic text runs right to left")
                layout("long name, Arabic")
                shot("longname")

                # frozen while it works: not responding, with nothing that moves; then killed: Stopped, and still there
                inbox(third, "session-" + peer[:8], "go on")
                pg.wait_for_function("(id) => ((window.__lastStatus || {}).agents || []).some((x) => x.id === id && x.status === 'busy')", arg=third, timeout=30000)
                os.kill(other_proc.pid, signal.SIGSTOP)
                pg.locator("#lc-close").click()
                pg.wait_for_function("(id) => ((window.__lastStatus || {}).agents || []).some((x) => x.id === id && x.silent)", arg=third, timeout=60000)
                pg.wait_for_timeout(2500)
                card = pg.locator(f'.sh details[data-id="{third}"]').first
                text = card.locator(":scope > summary").inner_text()
                want("Not responding" in text and card.locator(".sweep").count() == 0 and card.locator(".dot-b").count() == 0, f"a silent agent's card says so, with no progress bar: {text[:200]!r}")
                pg.locator("#sh-x").click()
                pg.locator('.tab[data-go="map"]').first.click()
                pg.wait_for_timeout(2500)
                got = pg.evaluate(tile, "A very long")
                figure = pg.evaluate("(id) => [...document.querySelectorAll('#map-figs .mfig, #map-nodes .mfig')].map((f) => f.getAttribute('class')).filter((c) => /f-(working|think)/.test(c))", third)
                want(bool(got) and "Not responding" in got[0], f"its tile says not responding: {got}")
                want(figure == [], f"and no figure works: {figure}")
                shot("silent")
                other_proc.kill()
                other_proc.wait(10)
                pg.wait_for_function("(id) => ((window.__lastStatus || {}).agents || []).some((x) => x.id === id && x.closed)", arg=third, timeout=30000)
                pg.wait_for_timeout(2500)
                got = pg.evaluate(tile, "A very long")
                want(bool(got) and "Stopped" in got[0] and got[1] > 0.9, f"a killed agent reads Stopped on the Map: {got}")
                shot("killed")
                pg.evaluate("(id) => openSheet({ t: 'agent', id })", third)
                want(soon("(id) => !!document.querySelector('.sh [data-lc=\"' + id + '\"]')", arg=third), "with its card and chat mark")
                pg.locator("#sh-x").click()
                # an ended one leaves the Map after its quarter of an hour, as a Claude one does
                want(pg.evaluate("window.wsColors.isOld({ entrypoint: 'local-agent', closed: true, status: 'idle', status_since: 3600 }) === true"), "an ended local session is folded away after 15 minutes")
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            gate.set()
            later.set()
            stuck.set()
            for q in procs:
                if q.poll() is None:
                    q.send_signal(signal.SIGCONT)
            for q in procs:
                q.terminate()
            for q in procs:
                q.wait(10)
            model.shutdown()
            if bad:
                for f in t.glob("*.log"):
                    print(f.name, f.read_text()[-2000:])
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
