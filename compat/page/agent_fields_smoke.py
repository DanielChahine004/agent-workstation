#!/usr/bin/env python3
"""The agent list sent as field changes (`?adelta=1&afields=1`): after every change the page holds exactly the list a whole answer
gives, in the same order; a changed session is its changed fields, a list field is copies of the held list's runs and added items;
a field a record lost is gone from the page too; a change the page cannot apply is logged and the whole list asked for, never drawn.
The VPN block, left out as a slow part, still counts its `up_s` from the answer's time, and while its reading is stalled the age of
the last one.

    agent_fields_smoke.py [--web DIR]

The server is this script (the page from stub_server.py, /api/status answered here), so it needs no `job` binary. --web takes
the page from another folder (to run the check on another version of web/index.html).
"""
import argparse, json, re, subprocess, sys, time
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlsplit

from delta_smoke import Agent, ListVer, Seconds, Server as PlainServer, agent as plain_agent

HERE = Path(__file__).resolve().parent
Splice = list[Any]                     # copies [start, count] of the held list and {"add": [items]}


def agent(i: int) -> Agent:
    """delta_smoke's made-up session with the list fields that grow as it works."""
    now = time.time()
    return {**plain_agent(i),
            "ctx_hist": [[now - 100 + k, 1000 * k] for k in range(30)],
            "recent": [{"tool": "Read", "arg": f"file{k}.py", "t": now - 100 + k, "pending": False, "phrase": "read a file"} for k in range(8)],
            "helpers": [{"kind": "subagent", "title": f"helper {k}", "type": "coder", "model": "m", "state": "running", "started": 1, "ended": None, "now": "work", "ctx": 100 + k} for k in range(3)],
            "rel": [{"name": "alpha", "label": "Alpha", "dir": "/made/up/alpha", "path": "/made/up/alpha", "note": None, "n": 3}]}


# the least /api/setup answer that draws Machine -> Setup, where the VPN line is
SETUP = {"items": [{"id": k, "found": True, "version": "1", "error": None} for k in ("claude", "tailscale", "python")], "account": {"signed_in": False},
         "machines": [], "machines_error": None, "install": None, "can_install": False, "phone": None}


def splice(old: list[Any], new: list[Any]) -> Splice:
    """`new` as copies of runs of `old` and added items."""
    keys = [json.dumps(x) for x in old]
    ops: Splice = []
    run: list[int] | None = None
    for x in new:
        key = json.dumps(x)
        if run and run[0] + run[1] < len(keys) and keys[run[0] + run[1]] == key:
            run[1] += 1
        elif key in keys:
            run = [keys.index(key), 1]
            ops.append(run)
        else:
            run = None
            if not (ops and isinstance(ops[-1], dict)):
                ops.append({"add": []})
            ops[-1]["add"].append(x)
    return ops


class Server(PlainServer):
    """delta_smoke's scripted `/api/status`, answering as a server that knows `afields=1` and holds the VPN with the slow parts."""

    def __init__(self) -> None:
        """Four sessions, the VPN up since ten minutes ago, nothing asked yet."""
        self.since = int(time.time()) - 600
        self.stalled: Seconds | None = None      # when the VPN was last read, once its reading thread stalled
        super().__init__()
        self.set([agent(i) for i in range(4)])

    def set(self, agents: list[Agent]) -> None:
        """The list from now on; `mark`: how many polls were answered before it."""
        super().set(agents)
        self.mark = len(self.seen)

    def delta(self, ver: ListVer, t: Seconds, fields: bool) -> dict[str, Any]:
        """The `agents_delta` from the list `ver` to the one now; `fields` when the client sent `afields=1`."""
        old = {a["id"]: a for a in self.known[ver]}
        order = [a["id"] for a in self.agents]
        d: dict[str, Any] = {"base": ver, "changed": []}
        if order != list(old):
            d["order"] = order
        if not fields:
            d["changed"] = [a for a, raw in zip(self.whole(t), self.agents) if old.get(raw["id"]) != raw]
            return d
        d["whole"], cuts = [], {}
        for a, raw in zip(self.whole(t), self.agents):
            o = old.get(a["id"])
            if o is None or set(o) - set(raw):
                d["whole"].append(a)
                continue
            patch = {}
            for k, v in raw.items():
                if k in o and json.dumps(o[k]) == json.dumps(v):
                    continue
                if isinstance(v, list) and isinstance(o.get(k), list):
                    cuts.setdefault(a["id"], {})[k] = splice(o[k], v)
                else:
                    patch[k] = v
            if patch:
                d["changed"].append({"id": a["id"], **patch})
        if cuts:
            d["splice"] = cuts
        return d

    def vpn(self, t: Seconds) -> dict[str, Any]:
        """The VPN block at time `t`."""
        if self.stalled is not None:   # no number in the words: the client works the age out from `read_t`
            return {"state": "unknown", "since": None, "exact": None, "up_s": None, "limit_s": 36000, "longest_s": None, "last_s": None,
                    "reason": "no reading", "read_t": self.stalled}
        return {"state": "up", "since": self.since, "exact": True, "up_s": max(0, round(t - self.since)), "limit_s": 36000, "longest_s": None, "last_s": None}

    def answer(self, route: Any) -> None:
        """Answer one poll, a Playwright route, as the server is specified to."""
        q = {k: v[0] for k, v in parse_qs(urlsplit(route.request.url).query).items()}
        if self.base is None:
            self.base = route.fetch().json()
        body = json.loads(json.dumps(self.base))
        for k in ("static", "static_same", "slow_ver", "slow_keys", "history_since", "vpn"):
            body.pop(k, None)
        body["t"] = t = time.time()
        body["agents_ver"] = self.ver
        body.pop("agents", None)
        asked = q.get("vpnslow") == "1"   # only a client that asks holds the VPN block with the slow parts
        ver = "0123456789ab" if self.stalled is None else "ba9876543210"
        body["slow_ver"], body["slow_keys"] = (ver + "v", ["vpn"]) if asked else (ver, [])
        if not asked or q.get("shave") != body["slow_ver"]:
            body["vpn"] = self.vpn(t)
        held, kind = q.get("ahave"), "full"
        if held == self.ver:
            kind = "none"
        elif q.get("adelta") == "1" and held in self.known:
            fields = q.get("afields") == "1"
            kind = "fields" if fields else "records"
            body["agents_delta"] = self.delta(held, t, fields)
            if self.spoil:
                self.spoil(body["agents_delta"])
                self.spoil = None
                kind = "spoilt"
        if kind == "full":
            body["agents"] = self.whole(t)
        self.held_vpn = "vpn" not in body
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
        print(("ok   " if ok else "BAD  ") + what, flush=True)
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
            pg.route("**/api/setup", lambda r: r.fulfill(status=200, content_type="application/json", body=json.dumps(SETUP)))
            pg.goto(base + "/#map", wait_until="load")

            def settled(step: str, kinds: list[str]) -> None:
                """The page draws the server's version, then holds the whole answer's list; `kinds`: what the polls since the list
                was changed got."""
                first = s.mark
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
                strip = lambda l: [{k: v for k, v in x.items() if k != "status_since"} for x in l]
                differ = [(g.get("id", "")[-2:], sorted(k for k in set(g) | set(e) if g.get(k) != e.get(k))) for g, e in zip(strip(got), strip(expect)) if g != e]
                want(strip(got) == strip(expect) and near and not held["left"], f"{step}: the page holds the whole answer's {len(expect)} agents, field by field and in order {differ[:3]}")
                for k in kinds:
                    want(any(kind == k for _, kind in s.seen[first:]), f"{step}: a poll was answered '{k}': {[kind for _, kind in s.seen[first:]]}")

            def change(i: int, drop: tuple[str, ...] = (), **fields: Any) -> None:
                """Session number `i` (by its id) gets `fields` and loses the fields `drop`."""
                sid = agent(i)["id"]
                s.set([{k: v for k, v in {**x, **fields}.items() if k not in drop} if x["id"] == sid else x for x in s.agents])

            def of(i: int) -> Agent:
                """The server's record of session number `i`."""
                return next(x for x in s.agents if x["id"] == agent(i)["id"])

            pg.wait_for_function("!!(window.__lastStatus && window.openSheet)", timeout=30000)
            pg.evaluate("(id) => window.openSheet({t: 'agent', id})", s.agents[1]["id"])
            pg.wait_for_selector("#sh.on", state="attached", timeout=30000)
            settled("a client that holds nothing", [])
            want(s.seen[0][1] == "full" and "ahave" not in s.seen[0][0], f"the first poll names no list and gets all: {s.seen[0]}")
            pg.wait_for_timeout(2500)
            want(s.seen[-1][0].get("adelta") == "1" and s.seen[-1][0].get("afields") == "1", f"the poll asks for field changes: {s.seen[-1]}")
            change(1, doing="another piece of work", ctx=90000, status_t=int(time.time()) - 5)
            settled("several fields", ["fields"])
            shown = pg.evaluate("[document.getElementById('sh').classList.contains('on'), document.getElementById('sh-body').textContent]")
            want(shown[0] and "another piece of work" in shown[1], "the open sheet shows the changed session's new work")
            change(1, ctx_hist=of(1)["ctx_hist"] + [[time.time(), 31000]])
            settled("a list appended to", ["fields"])
            change(1, recent=of(1)["recent"][2:] + [{"tool": "Edit", "arg": "new.py", "t": time.time(), "pending": True, "phrase": "edit a file"}])
            settled("a sliding window", ["fields"])
            h = of(1)["helpers"]
            change(1, helpers=[h[0], {**h[1], "ctx": 999, "now": "other"}, h[2]])
            settled("an item changed in the middle of a list", ["fields"])
            change(2, helpers=[], recent=[], rel=of(2)["rel"] * 2)
            settled("lists emptied and repeated", ["fields"])
            change(2, helpers=None)
            settled("a list now null", ["fields"])
            change(2, drop=("summary", "doing"))
            settled("a session that lost two fields", ["fields"])
            s.set(s.agents[:2] + s.agents[3:])
            settled("one gone", ["fields"])
            s.set(s.agents + [agent(7)])
            settled("one new", ["fields"])
            s.set(list(reversed(s.agents)))
            settled("a new order", ["fields"])
            s.known.clear()   # a restarted server keeps no earlier list
            change(0, ctx=1000)
            settled("the server does not know the held version", ["full"])
            for n, (what, spoil) in enumerate((("a change from another list", lambda d: d.update(base="000000000000")),
                                               ("a change to a session not in the list", lambda d: d.update(splice={"never-sent": {}})),
                                               ("a copy past the held list's end", lambda d: d.update(splice={agent(0)["id"]: {"ctx_hist": [[10, 500]]}})))):
                before, lines = len(s.seen), len(logged)
                s.spoil = spoil
                change(0, ctx=2000 + n)
                settled(what, ["spoilt", "full"])
                at = next((i for i in range(before, len(s.seen)) if s.seen[i][1] == "spoilt"), None)
                after = s.seen[at + 1] if at is not None and at + 1 < len(s.seen) else None
                want(after is not None and "ahave" not in after[0] and after[1] == "full", f"{what}: the next poll asks for the whole list: {after}")
                want(any("status pull failed" in x for x in logged[lines:]), f"{what}: it is logged")
            pg.wait_for_timeout(2500)
            v = pg.evaluate("({t: window.__lastStatus.t, vpn: window.__lastStatus.vpn})")
            want(s.seen[-1][0].get("vpnslow") == "1" and s.held_vpn and abs(v["vpn"]["up_s"] - (v["t"] - s.since)) <= 1,
                 f"the VPN block left out as held counts up_s from the answer's time: {v['vpn']['up_s']} after {v['t'] - s.since:.0f} s")
            pg.evaluate("location.hash = 'setup'")
            pg.wait_for_selector("#su-vpn", state="attached", timeout=30000)
            s.stalled = Seconds(time.time() - 200)
            ages: list[int] = []
            for n in range(3):
                pg.wait_for_timeout(2500)
                t, text = pg.evaluate("[window.__lastStatus.t, document.getElementById('su-vpn').textContent]")
                got = re.fullmatch(r"VPN state unknown: no reading for (\d+) s", text)
                want(got is not None and abs(int(got[1]) - (t - s.stalled)) <= 0.6 and s.held_vpn,
                     f"a stalled VPN reading, poll set {n + 1} (the block held: {s.held_vpn}): the line says the age at the answer's time: {text!r}, age {t - s.stalled:.1f} s")
                ages.append(int(got[1]) if got else -1)
            want(ages[0] < ages[1] < ages[2], f"the stalled reading's age grows from poll to poll: {ages}")
            br.close()
    finally:
        srv.kill()
        srv.wait()
    want(not errors, f"no JavaScript error: {errors}")
    print("agent_fields_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
