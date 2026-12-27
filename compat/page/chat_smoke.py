#!/usr/bin/env python3
"""The chat view of a local-model session at 390 px: two real `job agent` sessions on a stub model and a real dashboard on a free
port. A SendMessage that fails and one that arrives, an incoming agent message shown by name, a message sent while the agent is
busy (queued, then delivered), a question answered, a failed send said in words, folds, menu and typed text kept across polls, the
"New since" line, End session through its confirm; no sideways scroll, no text under 12 px, no target under 40 px, no JavaScript error.

    chat_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile, threading, time, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from playwright.sync_api import sync_playwright

ME, PEER = "Local Qwen 1", "Rust workstation rebuild"
LONG_PATH = "src/" + "a_very_long_folder_name/" * 4 + "runner_with_a_long_name_that_does_not_break.py"
REPLY = ("2+2 is 4.\nChecked by counting: 1, 2, 3, 4.\nNothing else changed on my side.\nThe rebuild is still running.\n"
         "Ask again if you need another sum.")
RICH = ("The peer replied **4**. The file is " + LONG_PATH + "\n\n```\nfor attempt in range(5): response = client.post(url, json=payload, timeout=REPLY_TIMEOUT_SECONDS)  # long\n```\n\n"
        "| step | result | where |\n|---|---|---|\n| read | 60 seconds was the limit before this change | " + LONG_PATH + " |\n")
ASK = "Two files could hold the fix for the reply timeout. Which one should I edit?"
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


# Everything drawn in the chat stays inside the screen; a code block or a table scrolls inside itself.
SIDEWAYS = """() => { const bad = [...document.querySelectorAll('#lc *')].filter((e) => e.checkVisibility() && !e.closest('pre, .mdt') && e.getBoundingClientRect().right > innerWidth + 0.5);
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
    Model.scripts = {
        theirs: [say("Ready.")],
        mine: [calls(("SendMessage", {"to": "Rust workstation", "text": "what is 2+2?"})),
               calls(("SendMessage", {"to": PEER, "text": "what is 2+2?"})),
               say(f'Message sent to "{PEER}" (the closest match found). Waiting for its reply before reporting back.'),
               say(RICH),
               say("Noted the longer reply."),
               # the user's "Read the runner first." starts a call that is held: the agent is working
               gate, say("Read it."),
               calls(("AskUserQuestion", {"question": ASK, "options": OPTIONS})),
               say("I will edit src/runner.py."),
               later,
               calls(*[("Bash", {"command": "true"})] * 3, ("Bash", {"command": "false"}), *[("Read", {"file_path": "notes.txt"})] * 8),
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
        (work / "notes.txt").write_text("one\n")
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
            time.sleep(6)   # the dashboard's next sample lists the peer, so the first message can name it
            me_proc, me = agent(ME, mine)

            errors = []
            with sync_playwright() as p:
                br = p.chromium.launch()
                ctx = br.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, color_scheme="dark")
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.on("console", lambda m: m.type == "error" and "Failed to load resource" not in m.text and errors.append(m.text))

                def has(text: str, timeout: int = 45000) -> None:
                    """Waits until the chat shows `text`; on a timeout prints what it shows."""
                    try:
                        pg.wait_for_function("(t) => document.getElementById('lc').innerText.includes(t)", arg=text, timeout=timeout)
                    except Exception:
                        print("the chat shows:", pg.locator("#lc").inner_text()[-1500:])
                        raise

                def open_chat():
                    pg.goto(base, wait_until="load")
                    pg.wait_for_function("(id) => ((window.__lastStatus || {}).agents || []).some((x) => x.id === id)", arg=me, timeout=30000)
                    pg.evaluate("(id) => openSheet({ t: 'agent', id })", me)
                    button = pg.locator(f'.sh [data-lc="{me}"]').first
                    button.wait_for(timeout=20000)
                    shot("button")
                    button.click()
                    pg.locator("#lc-name", has_text=ME).wait_for(timeout=20000)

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
                want("Qwen3-27B-Q4" in pg.locator("#lc-sub").inner_text() and "idle" in pg.locator("#lc-sub").inner_text(), f"state and model: {pg.locator('#lc-sub').inner_text()}")
                layout("idle")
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
                pg.locator("#lc-more").click()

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

                # busy: a message starts a held model call; a second one is queued, then delivered
                pg.locator("#lc-text").fill("Read the runner first.")
                pg.locator("#lc-send").click()
                has("Delivered · ")
                pg.wait_for_function("document.querySelector('#lc .working') && document.querySelector('#lc .working').innerText.includes('last sign from the agent')", timeout=30000)
                want(pg.locator("#lc-sub").inner_text().startswith("working"), "the header says working")
                shot("working")
                pg.locator("#lc-text").fill("And a second message while you work.")
                pg.locator("#lc-send").click()
                has("Queued · read after the current step")
                want(pg.locator("#lc-text").input_value() == "", "the box empties once sent")
                layout("queued")
                shot("queued")
                gate.set()
                pg.wait_for_function("!document.getElementById('lc').innerText.includes('Queued')", timeout=45000)
                mineb = pg.locator("#lc .me", has_text="And a second message").inner_text()
                want("Delivered · " in mineb, f"the queued message reads delivered: {mineb!r}")

                # a question: options as buttons above the box, the box takes another answer
                has("Question for you")
                want(pg.locator("#lc-opts .qopt").all_inner_texts() == OPTIONS, "a button for each option")
                want(pg.locator("#lc-text").get_attribute("placeholder") == "Or type another answer", "the box takes another answer")
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = e.scrollHeight")
                pg.locator("#lc-opts .qopt:not([disabled])").first.wait_for(timeout=30000)   # the dashboard lists the question
                layout("question")
                shot("question")
                pg.locator("#lc-opts .qopt").first.click()
                has("I will edit src/runner.py.")
                want(pg.locator("#lc-opts").is_hidden(), "the options leave once answered")

                # end session: menu, confirm, keep
                pg.locator("#lc-log").evaluate("(e) => e.scrollTop = e.scrollHeight")
                pg.locator("#lc-more").click()
                pg.locator("#lc-end").click()
                want(pg.locator("#lc-confirm").evaluate("(e) => e.open"), "End session asks first")
                poll()
                want(pg.locator("#lc-confirm").evaluate("(e) => e.open"), "the confirm stays across polls")
                layout("confirm")
                shot("end")
                pg.locator("#lc-keep").click()
                want(me_proc.poll() is None and not pg.locator("#lc-confirm").evaluate("(e) => e.open"), "Keep it keeps it")

                # away and back: the "New since" line, opened there, with a button to the latest
                pg.locator("#lc-close").click()
                want(pg.locator("#lc").is_hidden(), "the X closes the chat")
                later.set()
                pg.wait_for_timeout(500)
                inbox(me, "session-" + peer[:8], "go on")
                inbox(me, "session-" + "0" * 8, "who am I")
                time.sleep(8)
                open_chat()
                has("New since")
                has("12 steps, 1 failed")
                has("another session")
                pg.locator("#lc-jump").wait_for(timeout=10000)
                top = pg.evaluate("document.querySelector('#lc .new').getBoundingClientRect().top - document.getElementById('lc-log').getBoundingClientRect().top")
                want(0 <= top < 40, f"the chat opens at the New since line ({top} px below the top)")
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
                layout("opened steps")
                shot("steps")

                pg.locator("#lc-more").click()
                pg.locator("#lc-end").click()
                pg.locator("#lc-doend").click()
                has("This session has ended.")
                me_proc.wait(10)
                want(pg.locator("#lc-text").is_disabled() and pg.locator("#lc-more").is_hidden(), "an ended session takes no more messages")
                want(peer_proc.poll() is None, "the other session still runs")
                shot("ended")
                pg.go_back()
                want(pg.locator("#lc").is_hidden(), "Back closes the chat")
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            gate.set()
            later.set()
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
