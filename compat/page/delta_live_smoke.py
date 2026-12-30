#!/usr/bin/env python3
"""The agent list sent as changes, page and server together: a private `job serve` over made-up Claude sessions that work,
change state, come, close, come back, leave and change places, with the real page polling it at 390 px.

After every change the list the page holds must equal the list of a whole answer (no `ahave`) of the same `agents_ver`, in the
same order; `status_since` may differ by 1 s, and of `projects` the names count (as for the version: the page reads them alone).
The page gets field changes (`afields=1`); a second client, several states behind each time, applies them the same way. A third
starts slim (`slim=1`), and after the world has changed rebuilds the whole list from the changes to that slim one.

    delta_live_smoke.py --job JOB [--steps N]
"""
import argparse, json, os, random, re, subprocess, sys, tempfile, time, urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, NewType

SessionId = NewType("SessionId", str)
ListVer = NewType("ListVer", str)      # the version of a whole list (`agents_ver`)
Agent = dict[str, Any]                 # one record of the list
SLIM = ("recent", "ctx_hist", "last_text")   # what a slim answer leaves out (src/web/status.rs `AGENT_SLIM`)
WORDS = ("alpha beta widget fit error reference table kernel sample grid solver check bound merge poll report figure axis light "
         "recipe kettle count rate edge model train loss step cache read write folder queue memory result plan").split()


def line(entry: dict[str, Any]) -> str:
    """One transcript line as Claude Code writes it: no spaces (the server looks for `"type":"assistant"` in the raw bytes)."""
    return json.dumps({"parentUuid": "p", **entry}, separators=(",", ":")) + "\n"


@dataclass
class Session:
    """One made-up session: its registry entry, its transcript and the process that stands for it."""
    sid: SessionId
    name: str
    proc: subprocess.Popen | None = None
    status: str = "busy"
    status_t: float = 0.0
    lines: int = 0


class World:
    """A made-up Claude home with one project, and the sessions in it."""

    def __init__(self, root: Path, seed: int = 1) -> None:
        """Empty folders under `root`; `seed` fixes the made-up text."""
        self.root, self.home, self.rnd = root, root / "home", random.Random(seed)
        self.work = self.home / "Code" / "alpha"
        self.claude = self.home / ".claude"
        self.tx = self.claude / "projects" / re.sub(r"[^A-Za-z0-9]", "-", str(self.work))
        for d in (self.work, self.claude / "sessions", self.tx, root / "state"):
            d.mkdir(parents=True)
        self.sessions: list[Session] = []

    def env(self, job: str) -> dict[str, str]:
        """The settings of a server that reads this world and nothing of this machine's."""
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE", "XDG_CONFIG"))}
        env.update(HOME=str(self.home), JOBS_STATE=str(self.root / "state"), JOB_CONFIG=str(self.root / "config.toml"), JOB_BACKEND="posix",
                   JOB_CLAUDE_HOMES=str(self.claude), JOB_PROJECT_ROOTS=str(self.home / "Code"), JOBS_OPT=str(self.root / "opt"),
                   JOB_ROSTER=str(self.root / "roster.md"), JOB_DISK_WARN="0", JOB_DISK_FLOOR="0", no_proxy="127.0.0.1")
        return env

    def say(self, n: int) -> str:
        """`n` made-up words."""
        return " ".join(self.rnd.choice(WORDS) for _ in range(n)).capitalize() + "."

    def register(self, s: Session) -> None:
        """Write the registry entry of a running session; a rewrite makes the server read its transcript at once."""
        assert s.proc is not None
        d = {"sessionId": s.sid, "cwd": str(self.work), "status": s.status, "startedAt": int((s.status_t - 60) * 1000), "statusUpdatedAt": int(s.status_t * 1000),
             "entrypoint": "cli", "kind": "interactive", "name": s.name, "pid": s.proc.pid}
        (self.claude / "sessions" / f"{s.proc.pid}.json").write_text(json.dumps(d))

    def turns(self, s: Session, n: int, ago: float = 0.0) -> None:
        """Append `n` requests to the transcript, 37 s apart and the last one `ago` seconds back: each a text, a tool call and its result."""
        out = []
        for back in range(n - 1, -1, -1):
            s.lines += 1
            k, at = s.lines, time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(time.time() - ago - 37 * back))
            tool, inp = self.rnd.choice([("Read", {"file_path": f"{self.work}/{self.rnd.choice(WORDS)}_{k}.py"}),
                                         ("Edit", {"file_path": f"{self.work}/{self.rnd.choice(WORDS)}.py", "old_string": "a", "new_string": "b"}),
                                         ("Bash", {"command": f"pytest -q tests/test_{self.rnd.choice(WORDS)}.py", "description": self.say(8)})])
            out.append({"type": "assistant", "uuid": f"{s.sid}-a{k}", "timestamp": at, "requestId": f"{s.sid}-r{k}", "cwd": str(self.work),
                        "message": {"model": "claude-opus-5-5", "id": f"{s.sid}-m{k}", "role": "assistant",
                                    "content": [{"type": "text", "text": self.say(self.rnd.randint(60, 140))}, {"type": "tool_use", "id": f"{s.sid}-t{k}", "name": tool, "input": inp}],
                                    "usage": {"input_tokens": 100, "cache_read_input_tokens": 1000 * k + self.rnd.randint(0, 999), "cache_creation_input_tokens": 200}}})
            out.append({"type": "user", "uuid": f"{s.sid}-u{k}", "timestamp": at, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": f"{s.sid}-t{k}", "content": "ok"}]}})
        with (self.tx / f"{s.sid}.jsonl").open("a") as f:
            f.write("".join(line(x) for x in out))

    def add(self, turns: int = 3, helpers: int = 0, ago: float = 0.0) -> Session:
        """A new session with `turns` requests behind it and `helpers` subagents."""
        i = len(self.sessions)
        s = Session(SessionId(f"00000000-0000-4000-8000-{i:012d}"), f"Session {i}")
        self.sessions.append(s)
        ask = {"type": "user", "uuid": f"{s.sid}-u0", "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()), "message": {"role": "user", "content": self.say(30)}}
        (self.tx / f"{s.sid}.jsonl").write_text(line(ask))
        self.turns(s, turns, ago)
        for h in range(helpers):
            sub = self.tx / s.sid / "subagents"
            sub.mkdir(parents=True, exist_ok=True)
            helper = {"type": "assistant", "isSidechain": True, "agentId": f"h{i}x{h}", "timestamp": ask["timestamp"], "requestId": f"h{i}-{h}",
                    "message": {"model": "claude-sonnet-5-6", "id": f"hm{i}-{h}", "role": "assistant", "usage": {"input_tokens": 100, "cache_read_input_tokens": 9000},
                                "content": [{"type": "tool_use", "id": f"ht{i}-{h}", "name": "Bash", "input": {"command": "ls", "description": self.say(8)}}]}}
            (sub / f"agent-h{i}x{h}.jsonl").write_text(line(helper))
            (sub / f"agent-h{i}x{h}.meta.json").write_text(json.dumps({"agentType": "coder", "description": self.say(5)}))
        self.start(s)
        return s

    def start(self, s: Session, status: str = "busy") -> None:
        """Run the session (again): a new process, its registry entry."""
        s.proc = subprocess.Popen(["sleep", "900"])
        s.status, s.status_t = status, time.time() - 1
        self.register(s)

    def set_status(self, s: Session, status: str, ago: float = 1.0) -> None:
        """A running session changes state, `ago` seconds ago."""
        s.status, s.status_t = status, time.time() - ago
        self.register(s)

    def end(self, s: Session) -> None:
        """The process ends: the server lists the session as closed, for a day from when it went idle."""
        assert s.proc is not None
        (self.claude / "sessions" / f"{s.proc.pid}.json").unlink()
        s.proc.kill()
        s.proc.wait()
        s.proc = None

    def work_on(self, s: Session) -> None:
        """One more request by a running session."""
        self.turns(s, 1)
        self.register(s)

    def close(self) -> None:
        """End every process."""
        for s in self.sessions:
            if s.proc is not None:
                s.proc.kill()
                s.proc.wait()


def get(base: str, query: str = "") -> dict[str, Any]:
    """One status answer; `X-Not-A-Viewer` so that only the page counts as watching."""
    req = urllib.request.Request(base + "/api/status" + query, headers={"X-Not-A-Viewer": "1"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


def apply_delta(held: list[Agent], delta: dict[str, Any], t: float) -> list[Agent]:
    """What web/index.html `agentsAfter` makes of the held list and an `agents_delta` of fields (`afields=1`)."""
    kept, changed, whole = ({a["id"]: a for a in part} for part in (held, delta["changed"], delta["whole"]))
    cuts, order = delta.get("splice", {}), delta.get("order", [a["id"] for a in held])
    assert set(changed) | set(whole) | set(cuts) <= set(order), "changes name a session that is not in the list"

    def of(i: SessionId) -> Agent:
        """The record of session `i` after the changes."""
        if i in whole:
            return whole[i]
        a = {**kept[i], **changed.get(i, {})}
        for k, ops in cuts.get(i, {}).items():
            a[k] = [x for op in ops for x in (op["add"] if isinstance(op, dict) else kept[i][k][op[0]:op[0] + op[1]])]
        return {**a, "status_since": max(0, round(t - a["status_t"]))}

    return [of(i) for i in order]


def differences(got: list[Agent], got_t: float, full: dict[str, Any]) -> list[str]:
    """Why `got`, held at time `got_t`, is not the whole answer `full`'s list."""
    want = full["agents"]
    if [a["id"] for a in got] != [a["id"] for a in want]:
        return [f"ids or order: {[a['id'][-3:] for a in got]} != {[a['id'][-3:] for a in want]}"]
    out = []
    for g, w in zip(got, want):
        read = lambda a, k: sorted(p["name"] for p in a[k]) if k == "projects" else a[k]
        keys = sorted(k for k in set(g) | set(w) if k != "status_since" and (k not in g or k not in w or read(g, k) != read(w, k)))
        if keys:
            out.append(f"{w['name']}: {keys}")
        since = w["status_since"] - (full["t"] - got_t)   # the whole answer's figure, at the time of the held one
        if abs(g["status_since"] - max(0, since)) > 1.0:
            out.append(f"{w['name']}: status_since {g['status_since']}, whole answer {since:.1f}")
    return out


class Lagging:
    """A second client that asks only now and then, so it is several states behind."""

    def __init__(self, base: str) -> None:
        """Holds the whole list of now."""
        first = get(base)
        self.base, self.ver, self.held, self.deltas, self.spliced = base, ListVer(first["agents_ver"]), first["agents"], 0, 0

    def poll(self) -> list[str]:
        """Ask for the changes, apply them, compare with a whole answer of the same version."""
        for _ in range(20):
            st = get(self.base, f"?adelta=1&afields=1&ahave={self.ver}")
            if "agents_delta" in st:
                if st["agents_delta"]["base"] != self.ver:
                    return [f"changes from {st['agents_delta']['base']}, held {self.ver}"]
                self.held = apply_delta(self.held, st["agents_delta"], st["t"])
                self.deltas += 1
                self.spliced += bool(st["agents_delta"].get("splice"))
            elif "agents" in st:
                return [f"the whole list, not changes, from a kept version {self.ver}"]
            else:
                self.held = [{**a, "status_since": max(0, round(st["t"] - a["status_t"]))} for a in self.held]
            self.ver = ListVer(st["agents_ver"])
            full = get(self.base)
            if full["agents_ver"] == self.ver:
                return differences(self.held, st["t"], full)
        return ["the list never stood still long enough to compare"]


class SlimStart:
    """A client whose first answer is slim: records without the heavy fields, under a version marked `~s`."""

    def __init__(self, base: str) -> None:
        """Takes the slim answer of now."""
        st = get(base, "?slim=1")
        self.base, self.ver, self.held = base, ListVer(st["agents_ver"]), st["agents"]
        heavy = sorted({k for a in self.held for k in SLIM if k in a})
        self.bad = [] if self.ver.endswith("~s") and not heavy else [f"the answer to slim=1 is not slim: version {self.ver}, fields {heavy}"]

    def follow(self) -> list[str]:
        """Ask for the changes from the slim list, apply them, compare with a whole answer of the same version."""
        for _ in range(20):
            st = get(self.base, f"?adelta=1&afields=1&ahave={self.ver}")
            if "agents_delta" not in st or st["agents_delta"]["base"] != self.ver:
                return self.bad + [f"no changes from the slim list {self.ver}"]
            full = get(self.base)
            if full["agents_ver"] == st["agents_ver"]:
                return self.bad + differences(apply_delta(self.held, st["agents_delta"], st["t"]), st["t"], full)
        return self.bad + ["the list never stood still long enough to compare"]


def main() -> None:
    """Change the world step by step, compare after each step, exit 1 on any failed check."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--steps", type=int, default=34)
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    bad: list[str] = []

    def want(ok: bool, what: str) -> None:
        """Print one check and count a failure."""
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        w = World(Path(t))
        srv = None
        try:
            for _ in range(6):
                w.add()
            srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=w.env(a.job), stdout=subprocess.PIPE, stderr=(Path(t) / "serve.log").open("w"), text=True)
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765"), base
            end = time.time() + 30
            while not all(x.get("last_text") and x.get("ctx_hist") for x in get(base)["agents"]):
                assert time.time() < end, "the server never read the made-up transcripts"
                time.sleep(0.5)
            ss = w.sessions
            added: list[Session] = []

            def age_and_end(s: Session) -> None:
                """A session leaves the list: idle for over a day when its process ends."""
                w.set_status(s, "idle", ago=90000)
                time.sleep(3)
                w.end(s)

            ops = [("works", lambda: w.work_on(ss[0])), ("another works", lambda: w.work_on(ss[3])), ("nothing", lambda: None),
                   ("goes idle", lambda: w.set_status(ss[1], "idle")), ("a new one", lambda: added.append(w.add(helpers=1))),
                   ("one closes and moves to the end", lambda: w.end(ss[2])), ("it comes back", lambda: w.start(ss[2])),
                   ("one leaves", lambda: age_and_end(ss[4])), ("it returns", lambda: w.start(ss[4])),
                   ("waits", lambda: w.set_status(ss[5], "waiting")), ("two work", lambda: (w.work_on(ss[0]), w.work_on(ss[5])))]
            with sync_playwright() as p:
                br = p.chromium.launch()
                pg = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block").new_page()
                errors, logged, polls, splices = [], [], {"whole": 0, "changes": 0, "none": 0, "304": 0}, []

                def seen(r: Any) -> None:
                    """Count what each of the page's status polls was answered."""
                    if "/api/status" not in r.url:
                        return
                    if r.status == 304:
                        polls["304"] += 1
                        return
                    st = r.json()
                    polls["whole" if "agents" in st else "changes" if "agents_delta" in st else "none"] += 1
                    if "splice" in st.get("agents_delta", {}):
                        splices.append(True)

                pg.on("response", seen)
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.on("console", lambda m: m.type == "error" and logged.append(m.text))
                pg.goto(base + "/#map", wait_until="load")
                pg.wait_for_function("!!(window.__lastStatus && window.__lastStatus.agents)", timeout=30000)
                lag = Lagging(base)
                compared, mismatches, versions, lag_bad = 0, 0, set(), []
                slim_bad, slim_runs = [], 0
                for step in range(a.steps):
                    name, op = ops[step % len(ops)]
                    before = get(base)["agents_ver"]
                    slim = SlimStart(base) if step % 4 == 1 else None
                    op()
                    end = time.time() + 30
                    while name != "nothing" and get(base)["agents_ver"] == before:
                        assert time.time() < end, f"step {step} '{name}': the server's list never changed"
                        time.sleep(0.3)
                    while True:
                        full = get(base)
                        held = pg.evaluate("({ver: window.__lastStatus.agents_ver, t: window.__lastStatus.t, agents: window.__lastStatus.agents})")
                        if held["ver"] == full["agents_ver"]:
                            break
                        assert time.time() < end, f"step {step} '{name}': the page never drew version {full['agents_ver']}, holds {held['ver']}"
                        pg.wait_for_timeout(300)
                    diff = differences(held["agents"], held["t"], full)
                    compared += 1
                    versions.add(held["ver"])
                    if diff:
                        mismatches += 1
                        want(False, f"step {step} '{name}': {diff[:3]}")
                    if slim is not None:
                        slim_bad += slim.follow()
                        slim_runs += 1
                    if step % 4 == 3:
                        lag_bad += lag.poll()
                total = sum(polls.values())
                print(f"delta_live: {a.steps} steps, {total} page polls {polls}, {compared} comparisons, {len(versions)} list versions, {mismatches} mismatches; "
                      f"lagging client: {lag.deltas} deltas, {len(lag_bad)} mismatches")
                want(mismatches == 0, "the page held the whole answer's list after every step")
                want(not lag_bad and lag.deltas >= 3, f"a client several states behind gets changes that give the whole list: {lag_bad[:3]}")
                want(not slim_bad and slim_runs >= 3, f"a client that starts slim rebuilds the whole list ({slim_runs} times): {slim_bad[:3]}")
                want(len(splices) >= 3 and lag.spliced >= 1, f"a session that works sends its lists as runs and new items: page {len(splices)}, lagging client {lag.spliced}")
                want(total >= 30 and polls["changes"] >= a.steps // 2 and polls["whole"] == 1, f"30 polls or more, changes sent, the whole list only once: {polls}")
                want(not errors and not [x for x in logged if "status pull failed" in x], f"no error on the page: {errors} {logged[:3]}")
                br.close()
        finally:
            if srv is not None:
                srv.kill()
                srv.wait()
            w.close()
    print("delta_live_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
