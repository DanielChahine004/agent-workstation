#!/usr/bin/env python3
"""The agent list sent as changes (`?adelta=1`): after every change the page holds exactly the list a whole answer gives, in the
same order; an agent that left is gone, also from the Agents section; a change the page cannot apply is logged and the whole list
asked for, never drawn.

    delta_smoke.py [--web DIR]

The server is this script (the page from stub_server.py, /api/status answered here), so it needs no `job` binary. --web takes
the page from another folder (to run the check on another version of web/index.html).
"""
import argparse, hashlib, json, subprocess, sys, time
from pathlib import Path
from typing import Any, NewType
from urllib.parse import parse_qs, urlsplit

HERE = Path(__file__).resolve().parent
Agent = dict[str, Any]                 # one record of the list
ListVer = NewType("ListVer", str)      # the version of a whole list (`agents_ver`)
Seconds = NewType("Seconds", float)    # since 1970


def agent(i: int) -> Agent:
    """One made-up busy session."""
    now = time.time()
    return {"id": f"00000000-0000-4000-8000-{i:012d}", "name": f"Session {i}", "cwd": "/made/up/alpha", "host": "pc", "entrypoint": "cli",
            "pid": 100 + i, "started": int(now) - 3600 + i, "status": "busy", "status_t": int(now) - 30, "model": "claude-opus-4", "ctx": 50000,
            "ctx_limit": 200000, "activity": {}, "jobs": [], "summary": "made-up work", "doing": "made-up work", "closed": False, "project": "alpha", "last_t": now - 5}


class Server:
    """The scripted `/api/status`: the list now, every list it has had by version, and what each poll asked and got."""

    def __init__(self) -> None:
        """Four sessions, nothing asked yet."""
        self.base, self.known, self.seen, self.spoil = None, {}, [], None
        self.set([agent(i) for i in range(4)])

    def set(self, agents: list[Agent]) -> None:
        """The list from now on."""
        self.agents = agents
        self.ver = ListVer(hashlib.sha1(json.dumps(agents, sort_keys=True).encode()).hexdigest()[:12])
        self.known[self.ver] = agents

    def whole(self, t: Seconds) -> list[Agent]:
        """The list as a whole answer at time `t` gives it: what the page must hold."""
        return [{**a, "status_since": max(0, round(t - a["status_t"]))} for a in self.agents]

    def delta(self, ver: ListVer, t: Seconds) -> dict[str, Any]:
        """The `agents_delta` from the list `ver` to the one now."""
        old = {a["id"]: a for a in self.known[ver]}
        d = {"base": ver, "changed": [a for a in self.whole(t) if old.get(a["id"]) != self.without_since(a)]}
        if [a["id"] for a in self.agents] != list(old):
            d["order"] = [a["id"] for a in self.agents]
        return d

    @staticmethod
    def without_since(a: Agent) -> Agent:
        """The record without the seconds that grow by themselves."""
        return {k: v for k, v in a.items() if k != "status_since"}

    def answer(self, route: Any) -> None:
        """Answer one poll, a Playwright route, as the server is specified to."""
        q = {k: v[0] for k, v in parse_qs(urlsplit(route.request.url).query).items()}
        if self.base is None:
            self.base = route.fetch().json()
        body = json.loads(json.dumps(self.base))
        for k in ("static", "static_same", "slow_ver", "slow_keys", "history_since"):
            body.pop(k, None)
        body["t"] = t = time.time()
        body["agents_ver"] = self.ver
        body.pop("agents", None)
        held, kind = q.get("ahave"), "full"
        if held == self.ver:
            kind = "none"
        elif q.get("adelta") == "1" and held in self.known:
            kind = "delta"
            body["agents_delta"] = self.delta(held, t)
            if self.spoil:
                self.spoil(body["agents_delta"])
                self.spoil = None
                kind = "spoilt"
        if kind == "full":
            body["agents"] = self.whole(t)
        self.seen.append((q, kind))
        route.fulfill(status=200, content_type="application/json", body=json.dumps(body))


def main() -> None:
    """Run the steps in one page and exit 1 on any failed check."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--web", default=str(HERE.parents[1] / "web"))
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    bad, errors, logged = [], [], []

    def want(ok: bool, what: str) -> None:
        """Print one check and count a failure."""
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    srv = subprocess.Popen([sys.executable, str(HERE / "stub_server.py"), a.web], stdout=subprocess.PIPE, text=True)
    try:
        base = srv.stdout.readline().split()[-1]
        assert base.startswith("http://127.0.0.1:") and not base.endswith(":8765"), base
        with sync_playwright() as p:
            br = p.chromium.launch()
            pg = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block").new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.on("console", lambda m: m.type == "error" and logged.append(m.text))
            s = Server()
            pg.route("**/api/status*", s.answer)
            pg.goto(base + "/#map", wait_until="load")

            def settled(step: str, kinds: list[str]) -> None:
                """The page draws the server's version, then holds the whole answer's list; `kinds`: what the polls in between got."""
                first = len(s.seen)
                try:
                    pg.wait_for_function("(v) => (window.__lastStatus || {}).agents_ver === v", arg=s.ver, timeout=15000)
                except Exception as e:
                    want(False, f"{step}: the page never drew version {s.ver}: {str(e).splitlines()[0]}")
                    return
                held = pg.evaluate("({t: window.__lastStatus.t, agents: window.__lastStatus.agents, left: 'agents_delta' in window.__lastStatus})")
                expect = s.whole(held["t"])
                got = held["agents"] or []
                # round(t - status_t) may differ by one between Python and the page at an exact half second
                near = len(got) == len(expect) and all(abs(g.get("status_since", -9) - e["status_since"]) <= 1 for g, e in zip(got, expect))
                same = [s.without_since(g) for g in got] == [s.without_since(e) for e in expect]
                want(same and near and not held["left"], f"{step}: the page holds the whole answer's {len(expect)} agents in order")
                for k in kinds:
                    want(any(kind == k for _, kind in s.seen[max(0, first - 2):]), f"{step}: a poll was answered '{k}': {[kind for _, kind in s.seen[first:]]}")
                text = pg.evaluate("document.getElementById('sec-agents').textContent")
                want(all(x["name"] in text for x in s.agents), f"{step}: every listed session is in the Agents section")

            def gone(name: str) -> None:
                """The departed session is nowhere in the Agents section."""
                want(name not in pg.evaluate("document.getElementById('sec-agents').textContent"), f"'{name}' is gone from the Agents section")

            pg.wait_for_function("!!(window.__lastStatus && window.openSheet)", timeout=30000)
            # the Agents section is drawn only inside a sheet: keep one session's sheet open through every change
            pg.evaluate("(id) => window.openSheet({t: 'agent', id})", s.agents[1]["id"])
            pg.wait_for_selector("#sh.on", state="attached", timeout=30000)
            settled("a client that holds nothing", [])
            want(s.seen[0][1] == "full" and "ahave" not in s.seen[0][0], f"the first poll names no list and gets all: {s.seen[0]}")
            pg.wait_for_timeout(2500)
            want(s.seen[-1][1] == "none" and s.seen[-1][0].get("adelta") == "1", f"nothing changed: the poll asks for changes, none sent: {s.seen[-1]}")
            a0, a1, a2, a3 = s.agents
            s.set([a0, {**a1, "doing": "another piece of work", "ctx": 90000}, a2, a3])
            settled("one changed", ["delta"])
            shown = pg.evaluate("[document.getElementById('sh').classList.contains('on'), document.getElementById('sh-body').textContent]")
            want(shown[0] and "another piece of work" in shown[1], "the open sheet shows the changed session's new work")
            s.set([a0, s.agents[1], a3])
            settled("one gone", ["delta"])
            gone("Session 2")
            s.set(s.agents + [agent(7)])
            settled("one new", ["delta"])
            s.set(list(reversed(s.agents)))
            settled("a new order", ["delta"])
            s.known.clear()   # a restarted server keeps no earlier list
            s.set([{**x, "ctx": 1000 + i} for i, x in enumerate(s.agents)])
            settled("the server does not know the held version", ["full"])
            for what, spoil in (("a change from another list", lambda d: d.update(base="000000000000")),
                                ("an id the page does not hold", lambda d: d.update(order=d.get("order", [x["id"] for x in s.agents]) + ["never-sent"]))):
                before, lines = len(s.seen), len(logged)
                s.spoil = spoil
                s.set([{**s.agents[0], "doing": what}] + s.agents[1:])
                settled(what, ["spoilt", "full"])
                at = next((i for i in range(before, len(s.seen)) if s.seen[i][1] == "spoilt"), None)
                after = s.seen[at + 1] if at is not None and at + 1 < len(s.seen) else None
                want(after is not None and "ahave" not in after[0] and after[1] == "full", f"{what}: the next poll asks for the whole list: {after}")
                want(any("status pull failed" in x for x in logged[lines:]), f"{what}: it is logged")
            br.close()
    finally:
        srv.kill()
        srv.wait()
    want(not errors, f"no JavaScript error: {errors}")
    print("delta_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
