#!/usr/bin/env python3
"""Answer buttons for local-model agents' questions, at 390 and 1280 px: a real `job agent` on a stub model asks, a tap and a typed
text each reach its inbox; a second local session with two questions (one multi-select) keeps its picks and draft across redraws; a
Claude session's question has no buttons; nothing scrolls sideways; no JavaScript error.

    qanswer_smoke.py --job JOB [--shots DIR]
"""
import argparse, json, os, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from playwright.sync_api import sync_playwright

TYPED = "Zip them first, then delete."
DRAFT = "a draft not yet sent"
ASKS = [("Delete the 14 failed runs in runs/old, or keep them?", ["Keep them", "Move to scratch/"]),
        ("Which name should the archive have?", ["old.zip", "failed.zip"])]


class Model(BaseHTTPRequestHandler):
    """An OpenAI-style chat endpoint: one question per call, then a final answer."""
    calls = 0

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        n, Model.calls = Model.calls, Model.calls + 1
        msg = {"role": "assistant", "content": "Done."}
        if n < len(ASKS):
            q, opts = ASKS[n]
            msg = {"role": "assistant", "content": "", "tool_calls": [{"id": f"call_{n}", "type": "function", "function": {
                "name": "AskUserQuestion", "arguments": json.dumps({"question": q, "options": opts})}}]}
        out = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 1, "completion_tokens": 1}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *a):
        pass


def session(home, sid, pid, name, cwd, entrypoint, model, questions):
    """The files of a session whose AskUserQuestion is pending: a registry entry and a transcript."""
    now = time.time()
    stamp = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(now))
    start = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
    (home / "sessions").mkdir(parents=True, exist_ok=True)
    slug = "".join(c if c.isalnum() else "-" for c in str(cwd))
    (home / "projects" / slug).mkdir(parents=True, exist_ok=True)
    base = {"parentUuid": None, "isSidechain": False, "sessionId": sid, "timestamp": stamp, "cwd": str(cwd), "entrypoint": entrypoint}
    lines = [dict(base, type="user", uuid=sid + "u", message={"role": "user", "content": "go"}),
             dict(base, type="assistant", uuid=sid + "a", requestId="r" + sid, message={"id": "m" + sid, "role": "assistant", "model": model,
                  "content": [{"type": "tool_use", "id": "toolu_" + sid, "name": "AskUserQuestion", "input": {"questions": questions}}],
                  "usage": {"input_tokens": 1, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}})]
    (home / "projects" / slug / f"{sid}.jsonl").write_text("".join(json.dumps(x, separators=(",", ":")) + "\n" for x in lines))
    (home / "sessions" / f"{pid}.json").write_text(json.dumps({"sessionId": sid, "pid": pid, "procStart": start, "cwd": str(cwd), "status": "waiting",
        "statusUpdatedAt": now * 1000, "startedAt": now * 1000, "entrypoint": entrypoint, "kind": "interactive", "name": name}))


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

    model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=model.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        work = t / "code" / "tidy"
        work.mkdir(parents=True)
        (t / "home").mkdir()
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), no_proxy="127.0.0.1")
        local = t / "state" / "agents" / "local"
        procs = []

        def start(cmd, **kw):
            procs.append(subprocess.Popen(cmd, env=env, **kw))
            return procs[-1]

        try:
            log = (t / "agent.log").open("w")
            start([a.job, "agent", "--endpoint", f"http://127.0.0.1:{model.server_port}/v1", "--model", "stub", "--name", "Data tidy-up",
                   "--cwd", str(work), "tidy the old runs"], stdout=log, stderr=log)
            two = [{"question": "Which folders?", "header": "Folders", "multiSelect": True, "options": [{"label": "runs/old"}, {"label": "scratch", "description": "temporary files"}]},
                   {"question": "When?", "header": "Time", "multiSelect": False, "options": [{"label": "Now"}, {"label": "Tonight"}]}]
            sid2 = "bbbbbbbb-0000-0000-0000-000000000002"
            session(local, sid2, start(["sleep", "600"]).pid, "Sweep (two questions)", work, "local-agent", "local/stub", two)
            (local / "inbox").mkdir(parents=True, exist_ok=True)
            (local / "inbox" / f"{sid2}.jsonl").write_text("")
            session(t / "home" / ".claude", "cccccccc-0000-0000-0000-000000000003", start(["sleep", "600"]).pid, "Figure work", work, "claude-desktop", "claude-opus-5-5",
                    [{"question": "Which panel order for figure 3?", "header": "Figure", "multiSelect": False, "options": [{"label": "Error first", "description": "as in the draft"}, {"label": "Geometry first"}]}])
            srv = start([a.job, "serve", "--port", "0"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765")

            def answers(sid):
                p = local / "inbox" / f"{sid}.jsonl"
                return [x for x in map(json.loads, p.read_text().splitlines()) if x["kind"] == "answer"]

            def agent_sid():
                return next(p.stem for p in (local / "inbox").iterdir() if p.stem != sid2)

            errors = []
            with sync_playwright() as p:
                br = p.chromium.launch()

                def open_page(w):
                    pg = br.new_context(viewport={"width": w, "height": 844}, device_scale_factor=2, color_scheme="dark").new_page()
                    pg.on("pageerror", lambda e: errors.append(str(e)))
                    pg.goto(base, wait_until="load")
                    pg.locator('.mpill[data-sh="q"]').click(timeout=20000)
                    pg.wait_for_function("document.querySelectorAll('#qs .q').length === 3", timeout=30000)
                    return pg

                def card(pg, name):
                    return pg.locator("#qs .q").filter(has_text=name)

                def layout(pg, w):
                    want(pg.evaluate("[...document.querySelectorAll('#qs .q, #qs .q *, #sh-body')].every((e) => e.getBoundingClientRect().right <= innerWidth + 0.5) && document.documentElement.scrollWidth <= innerWidth"), f"{w} px: nothing scrolls sideways")
                    low = pg.evaluate("[...document.querySelectorAll('#qs button.qopt, #qs button.qsend, #qs input')].map((e) => [e.tagName, e.className, e.innerText || '', e.getBoundingClientRect().height]).filter((r) => r[3] < 43.5)")
                    want(not low, f"{w} px: every control is at least 44 px tall: {low}")

                wide = open_page(1280)
                one, sweep, claude = card(wide, "Data tidy-up"), card(wide, "Sweep"), card(wide, "Figure work")
                want(one.locator("button.qopt").all_inner_texts() == ["Keep them", "Move to scratch/"], f"a button for each option: {one.locator('button.qopt').all_inner_texts()}")
                want("This agent runs on a local model, so it has no app: answer here." in one.inner_text(), "the card says why it is answered here")
                want(claude.locator("button, input").count() == 0 and claude.locator("ul.qo li").count() == 2, "a Claude question has no buttons, only its list")
                send = sweep.locator(".qsend")
                want(send.count() == 1 and send.is_disabled(), "two questions have one Send, off until each has an answer")
                sweep.locator(".qopt", has_text="runs/old").click()
                sweep.locator(".qopt", has_text="scratch").click()
                want(sweep.locator('.qopt[aria-pressed="true"]').count() == 2 and send.is_disabled(), "a multi-select toggles; the second question still lacks one")
                box = sweep.locator("input").nth(1)
                box.click()
                box.press_sequentially(DRAFT)
                want(send.is_enabled(), "Send is on once each question has an answer")
                handle = box.element_handle()
                wide.wait_for_timeout(3500)   # several polls
                want(box.input_value() == DRAFT and sweep.locator('.qopt[aria-pressed="true"]').count() == 2, "picks and the typed draft survive the redraws")
                want(handle.evaluate("(e) => e.isConnected && document.activeElement === e"), "the box being typed in is not replaced")
                # the card redraws (its session is renamed): the draft and the picks come back, the keyboard stays
                reg = next(f for f in (local / "sessions").iterdir() if json.loads(f.read_text())["sessionId"] == sid2)
                reg.write_text(reg.read_text().replace("Sweep (two questions)", "Sweep renamed"))
                wide.wait_for_function("document.getElementById('qs').innerText.includes('Sweep renamed')", timeout=30000)
                want(box.input_value() == DRAFT and sweep.locator('.qopt[aria-pressed="true"]').count() == 2, "picks and draft survive a redraw of the card itself")
                want(box.evaluate("(e) => document.activeElement === e"), "and the box keeps the focus")
                layout(wide, 1280)

                phone = open_page(390)
                layout(phone, 390)
                if a.shots:
                    for pg, w in ((phone, 390), (wide, 1280)):
                        pg.set_viewport_size({"width": w, "height": 2200})   # the sheet scrolls; the picture shows every card
                        pg.wait_for_timeout(600)
                        pg.locator("#qs").screenshot(path=str(Path(a.shots) / f"qanswer_built_{w}.png"))
                        pg.set_viewport_size({"width": w, "height": 844})

                # a refusal: the reason is shown and the card keeps what was picked
                phone.route("**/api/voice-question/*/answer", lambda r: r.fulfill(status=422, content_type="application/json", body='{"ok": false, "why": "made-up refusal"}'))
                card(phone, "Data tidy-up").locator(".qopt", has_text="Keep them").click()
                phone.wait_for_function("document.getElementById('toast').innerText === 'Not sent: made-up refusal'", timeout=5000)
                want(card(phone, "Data tidy-up").locator("button.qopt").first.is_enabled(), "after a refusal the buttons work again")
                phone.unroute("**/api/voice-question/*/answer")

                card(phone, "Data tidy-up").locator(".qopt", has_text="Move to scratch/").click()
                phone.wait_for_function("document.getElementById('qs').innerText.includes('Sent: Move to scratch/')", timeout=5000)
                got = answers(agent_sid())
                want([(x["question"], x["text"], x["from"]) for x in got] == [("call_0", "Move to scratch/", "dashboard")], f"a tap sends: {got}")

                phone.wait_for_function(f"document.getElementById('qs').innerText.includes({json.dumps(ASKS[1][0])})", timeout=30000)
                c = card(phone, "Data tidy-up")
                c.locator("input").fill(TYPED)
                c.locator(".qsend").click()
                phone.wait_for_function("document.querySelectorAll('#qs .q').length === 2", timeout=30000)
                got = answers(agent_sid())
                want([(x["question"], x["text"]) for x in got[1:]] == [("call_1", TYPED)], f"typed text sends: {got[1:]}")
                want(f"The user answered: {TYPED}" in next((local / "projects").rglob(f"{agent_sid()}.jsonl")).read_text(), "and the agent reads it as the user's answer")

                card(wide, "Sweep").locator("input").nth(1).press("Enter")
                wide.wait_for_function("document.getElementById('qs').innerText.includes('Sent: ')", timeout=5000)
                got = answers(sid2)
                want([x["text"] for x in got] == [f"runs/old, scratch\n{DRAFT}"], f"several answers go together: {got}")
                want(not errors, f"no JavaScript error: {errors}")
                br.close()
        finally:
            for q in procs:
                q.terminate()
            for q in procs:
                q.wait(10)
            model.shutdown()
            if bad and (t / "agent.log").exists():
                print((t / "agent.log").read_text()[-2000:])
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
