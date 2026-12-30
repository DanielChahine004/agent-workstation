#!/usr/bin/env python3
"""The slim first status answer (`?slim=1`): the page's first request asks for it, the Map is drawn from records without the
heavy fields, the next poll leaves at once and brings them as field changes, after which the page holds exactly the whole lists.
A session's or a job's sheet opened before that second answer shows no wrong text and fills in when it arrives. With a server
that ignores `slim=1` everything works as before.

    slim_smoke.py [--web DIR]

The server is this script (the page from stub_server.py, /api/status answered here), so it needs no `job` binary. --web takes
the page from another folder (to run the check on another version of web/index.html). The lists of heavy fields and the
`~s` mark mirror src/web/status.rs.
"""
import argparse, json, subprocess, sys, time
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlsplit

from agent_fields_smoke import Server as FieldServer, agent as field_agent
from delta_smoke import Agent, ListVer
from jobs_delta_smoke import Job, Server as JobServer, digest, in_order, job as plain_job

HERE = Path(__file__).resolve().parent
AGENT_SLIM = ("recent", "ctx_hist", "last_text")
JOB_SLIM = ("on_script", "review", "cmd", "sealed_hidden", "cgroup")
MARK = "~s"
SAID = "made-up last words"
SCRIPT = "made-up script line"
WRONG = ("undefined", "NaN", "null", "[object Object]")
# Kept in the page before its first script: when each status request left, and when the task that drew the first status ended.
INIT = """(() => { const f = window.fetch.bind(window); window.__asked = [];
  window.fetch = (u, o) => { if (String(u).startsWith("/api/status")) window.__asked.push([performance.now(), String(u)]); return f(u, o); };
  window.addEventListener("status", () => setTimeout(() => { window.__drawn = performance.now(); }, 0), { once: true }); })();"""


def agent(i: int) -> Agent:
    """A made-up session with every field a slim answer leaves out."""
    return {**field_agent(i), "last_text": f"{SAID} of session {i}"}


def job(i: int, state: str) -> Job:
    """A made-up job with every field a slim answer leaves out."""
    return plain_job(i, state, cmd=f"sleep 900 && echo made-up-{i}", on="alpha", on_script=f"{SCRIPT} {i}", review="made-up review",
                     sealed_hidden=["/made/up/sealed"], cgroup=f"/made/up/cgroup-{i}")


def without(records: list[dict[str, Any]], heavy: tuple[str, ...]) -> list[dict[str, Any]]:
    """The records without the fields `heavy`."""
    return [{k: v for k, v in r.items() if k not in heavy} for r in records]


class Server(FieldServer):
    """A scripted `/api/status` that knows `slim=1` (or, with `old`, ignores it). `hold`: the second answer waits for `release`."""

    def __init__(self, old: bool = False, hold: bool = False) -> None:
        """Four sessions and five jobs, nothing asked yet."""
        super().__init__()
        self.set([agent(i) for i in range(4)])
        self.old, self.hold = old, hold
        self.jobs = JobServer()
        self.jobs.set([job(0, "running"), job(1, "done"), job(2, "running"), job(3, "queued"), job(4, "failed")])
        self.waiting: list[tuple[Any, str]] = []

    def answer(self, route: Any) -> None:
        """Answer one poll, a Playwright route, as the server is specified to."""
        q = {k: v[0] for k, v in parse_qs(urlsplit(route.request.url).query).items()}
        if self.base is None:
            self.base = route.fetch(url=route.request.url.split("?")[0]).json()
        body = json.loads(json.dumps(self.base))
        for k in ("static_same", "slow_ver", "slow_keys", "history_since", "vpn", "agents", "jobs"):
            body.pop(k, None)
        body["t"] = t = time.time()
        body["history"] = [{**body["history"][-1], "t": t}]
        body["static"] = digest([j for j in self.jobs.jobs if j["state"] == "done" or j["state"] == "failed"])
        if q.get("have") == body["static"]:
            body["static_same"] = True
        body["agents_ver"], body["jobs_ver"] = self.ver, self.jobs.ver
        slim = not self.old and q.get("slim") == "1" and "ahave" not in q and "jhave" not in q
        kind = "full"
        if slim:
            kind = "slim"
            body["agents"], body["jobs"] = without(self.whole(t), AGENT_SLIM), without(self.jobs.jobs, JOB_SLIM)
            body["agents_ver"] += MARK
            body["jobs_ver"] += MARK
            self.known[ListVer(body["agents_ver"])] = without(self.agents, AGENT_SLIM)
            self.jobs.known[body["jobs_ver"]] = without(self.jobs.jobs, JOB_SLIM)
        else:
            held = q.get("ahave")
            if held == self.ver:
                kind = "none"
            elif held in self.known and q.get("adelta") == "1" and q.get("afields") == "1":
                kind, body["agents_delta"] = "delta", self.delta(held, t, True)
            else:
                body["agents"] = self.whole(t)
            if q.get("jdelta") == "1" and q.get("jhave") in self.jobs.known:
                body["jobs_delta"] = self.jobs.delta(q["jhave"])
            else:
                body["jobs"] = self.jobs.jobs
        self.seen.append((q, kind))
        out = json.dumps(body)
        if self.hold and len(self.seen) == 2:
            self.waiting.append((route, out))
        else:
            route.fulfill(status=200, content_type="application/json", body=out)

    def release(self) -> None:
        """Send the held second answer."""
        route, out = self.waiting.pop()
        self.hold = False
        route.fulfill(status=200, content_type="application/json", body=out)


def main() -> None:
    """Run the steps and exit 1 on any failed check."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--web", default=str(HERE.parents[1] / "web"))
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    bad, errors = [], []

    def want(ok: bool, what: str) -> None:
        """Print one check and count a failure."""
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    srv = subprocess.Popen([sys.executable, str(HERE / "stub_server.py"), a.web], stdout=subprocess.PIPE, text=True)
    try:
        base = srv.stdout.readline().split()[-1]
        assert base.startswith("http://127.0.0.1:") and not base.endswith(":8765"), base
        with sync_playwright() as p:
            br = p.chromium.launch()

            def load(s: Server) -> Any:
                """A fresh page on the server `s`, its Map drawn."""
                pg = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block").new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.add_init_script(INIT)
                pg.route("**/api/status*", s.answer)
                pg.goto(base + "/#map", wait_until="load")
                pg.wait_for_function("!!(window.__lastStatus && window.openSheet && window.__drawn && document.querySelector('g.mn'))", timeout=30000)
                return pg

            def lacking(pg: Any) -> list[str]:
                """The heavy fields the page's kept records hold."""
                return pg.evaluate("""([a, j]) => [...new Set([...window.__lastStatus.agents.flatMap((r) => a.filter((k) => k in r)),
                    ...window.__lastStatus.jobs.flatMap((r) => j.filter((k) => k in r))])]""", [list(AGENT_SLIM), list(JOB_SLIM)])

            def whole(pg: Any, s: Server, step: str) -> None:
                """The page holds exactly the whole lists."""
                held = pg.evaluate("({t: window.__lastStatus.t, agents: window.__lastStatus.agents, jobs: window.__lastStatus.jobs, same: !!window.__lastStatus.static_same})")
                strip = lambda l: [{k: v for k, v in x.items() if k != "status_since"} for x in l]
                want(strip(held["agents"]) == strip(s.whole(held["t"])), f"{step}: the page's agents are the whole list, field by field")
                want(held["jobs"] == in_order(s.jobs.jobs, held["same"]), f"{step}: the page's jobs are the whole list, field by field")

            def card(pg: Any, ident: str) -> str:
                """The text of the card `ident` in the open sheet."""
                return pg.evaluate("(i) => { const e = document.getElementById(i); return e && document.getElementById('sh').classList.contains('on') ? e.textContent : ''; }", ident)

            for kind in ("agent", "job"):
                s = Server(hold=True)
                pg = load(s)
                first = s.seen[0]
                want(first[0].get("slim") == "1" and first[1] == "slim", f"{kind}: the first request asks for a slim answer: {first}")
                pg.wait_for_timeout(600)
                want(not lacking(pg), f"{kind}: the Map is drawn from the slim answer (heavy fields held: {lacking(pg)})")
                asked, drawn = pg.evaluate("[window.__asked, window.__drawn]")
                gap = asked[1][0] - drawn if len(asked) > 1 else None
                want(gap is not None and gap < 150, f"{kind}: the second poll leaves at once after the first draw: {None if gap is None else round(gap)} ms (under 0: before a draw held for a scroll)")
                want(len(s.seen) == 2 and s.seen[1][0].get("ahave", "").endswith(MARK) and s.seen[1][0].get("jhave", "").endswith(MARK),
                     f"{kind}: it names the slim lists: {[q for q, _ in s.seen[1:]]}")
                if kind == "agent":
                    sid = s.agents[1]["id"]
                    pg.evaluate("(id) => window.openSheet({t: 'agent', id})", sid)
                    ident, name, filled = f"agent-{sid}", s.agents[1]["name"], (SAID, "Recent steps", "Context over the last")
                else:
                    jid = s.jobs.jobs[0]["id"]
                    pg.evaluate("(id) => window.openSheet({t: 'job', id})", jid)
                    ident, name, filled = f"job-{jid}", "made-up run 0", ("made-up-0", f"{SCRIPT} 0")
                pg.wait_for_selector("#sh.on", state="attached", timeout=30000)
                pg.wait_for_timeout(500)
                early = card(pg, ident)
                wrong = [w for w in WRONG if w in early]
                want(name in early and not wrong and not any(x in early for x in filled), f"{kind}: the sheet opened before the second answer shows the card, no wrong text {wrong}")
                if not s.waiting:
                    want(False, f"{kind}: no second answer was held back")
                    continue
                s.release()
                try:
                    pg.wait_for_function("([i, t]) => t.every((x) => (document.getElementById(i) || {textContent: ''}).textContent.includes(x))", arg=[ident, list(filled)], timeout=5000)
                    want(True, f"{kind}: the open sheet fills in when the second answer arrives: {filled}")
                except Exception as e:
                    want(False, f"{kind}: the open sheet never filled in: {str(e).splitlines()[0]}")
                whole(pg, s, f"{kind}: after the second answer")
                pg.wait_for_timeout(2500)
                want(all("slim" not in q for q, _ in s.seen[1:]) and len(s.seen) >= 3, f"{kind}: later polls ask for no slim answer")
                whole(pg, s, f"{kind}: two polls later")
                pg.context.close()

            s = Server()
            forget = s.answer

            def forgetting(route: Any) -> None:
                """A server restarted between the first and the second request: it keeps no slim list."""
                if len(s.seen) == 1:
                    s.known.clear()
                    s.jobs.known.clear()
                forget(route)

            s.answer = forgetting
            pg = load(s)
            pg.wait_for_timeout(1500)
            want(s.seen[1][1] == "full", f"a server that no longer knows the slim list sends it whole: {s.seen[1][1]}")
            whole(pg, s, "unknown slim list")
            pg.context.close()

            s = Server(old=True)
            pg = load(s)
            whole(pg, s, "an older server: the first answer")
            pg.wait_for_timeout(2500)
            asked = pg.evaluate("window.__asked")
            gap = asked[1][0] - asked[0][0] if len(asked) > 1 else 0
            want(gap > 600, f"an older server: no extra poll at once, the next one {round(gap)} ms after the first")
            sid = s.agents[1]["id"]
            pg.evaluate("(id) => window.openSheet({t: 'agent', id})", sid)
            pg.wait_for_selector("#sh.on", state="attached", timeout=30000)
            pg.wait_for_timeout(500)
            want(SAID in card(pg, f"agent-{sid}"), "an older server: the session's sheet is whole")
            whole(pg, s, "an older server: later")
            br.close()
    finally:
        srv.kill()
        srv.wait()
    want(not errors, f"no JavaScript error: {errors}")
    print("slim_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
