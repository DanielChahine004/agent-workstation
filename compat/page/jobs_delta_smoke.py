#!/usr/bin/env python3
"""The job list sent as changes (`?jdelta=1`): after every change the page holds exactly the jobs a whole answer gives, in the
same order; a field a record lost is gone from the page too; a change the page cannot apply is logged and the whole list asked
for, never drawn. One job's sheet stays open throughout.

    jobs_delta_smoke.py [--web DIR]

The server is this script (the page from stub_server.py, /api/status answered here), so it needs no `job` binary. --web takes
the page from another folder (to run the check on another version of web/index.html).
"""
import argparse, hashlib, json, subprocess, sys, time
from pathlib import Path
from typing import Any, NewType
from urllib.parse import parse_qs, urlsplit

HERE = Path(__file__).resolve().parent
Job = dict[str, Any]                   # one record of the list
ListVer = NewType("ListVer", str)      # the version of a whole list (`jobs_ver`)
LIVE = ("held", "starting", "waiting", "queued", "running", "link-lost", "paused")


def job(i: int, state: str, **more: Any) -> Job:
    """One made-up job record."""
    now = time.time()
    j = {"id": f"0101-000000-{i:04x}", "name": f"madeup-{i}", "state": state, "why": f"made-up run {i}", "by": "Owner", "cmd": ["sleep", "900"], "cwd": "/made/up/alpha",
         "project": "alpha", "submitted": now - 600 + i, "started": now - 500 + i, "threads": 2, "elapsed": 100 + i, "eta": "1h", "note": f"note of job {i}",
         "cpu_now": 100, "mem_now": 1000000, "exit": None, "progress": {"done": 1, "total": 10, "frac": 0.1, "label": "first step", "at": now, "steps": []}}
    if state not in LIVE:
        j.update(ended=now - 60 + i, exit=0)
    return {**j, **more}


def digest(v: Any) -> str:
    """12 hex characters that differ when `v` does."""
    return hashlib.sha1(json.dumps(v).encode()).hexdigest()[:12]


def in_order(jobs: list[Job], static_same: bool) -> list[Job]:
    """The list as the page holds it: with `static_same` the live jobs and then the ended ones, else the server's order."""
    return [j for j in jobs if j["state"] in LIVE] + [j for j in jobs if j["state"] not in LIVE] if static_same else list(jobs)


class Server:
    """The scripted `/api/status`: the jobs now, every list it has had by version, and what each poll asked and got."""

    def __init__(self) -> None:
        """Two running jobs, one queued, two ended."""
        self.base, self.known, self.seen, self.spoil = None, {}, [], None
        self.set([job(0, "running"), job(1, "done"), job(2, "running"), job(3, "queued"), job(4, "failed")])

    def set(self, jobs: list[Job]) -> None:
        """The list from now on."""
        self.jobs = jobs
        self.ver = ListVer(digest(jobs))
        self.known[self.ver] = jobs

    def delta(self, ver: ListVer) -> dict[str, Any]:
        """The `jobs_delta` from the list `ver` to the one now."""
        old = {j["id"]: j for j in self.known[ver]}
        changed, whole = [], []
        for j in self.jobs:
            o = old.get(j["id"])
            if o is None or set(o) - set(j):
                whole.append(j)
                continue
            patch = {k: v for k, v in j.items() if k not in o or json.dumps(o[k]) != json.dumps(v)}
            if patch:
                changed.append({"id": j["id"], **patch})
        d = {"base": ver, "changed": changed, "whole": whole}
        if [j["id"] for j in self.jobs] != list(old):
            d["order"] = [j["id"] for j in self.jobs]
        return d

    def answer(self, route: Any) -> None:
        """Answer one poll, a Playwright route, as the server is specified to."""
        q = {k: v[0] for k, v in parse_qs(urlsplit(route.request.url).query).items()}
        if self.base is None:
            self.base = route.fetch().json()
        body = json.loads(json.dumps(self.base))
        for k in ("static_same", "slow_ver", "slow_keys", "history_since", "agents_ver"):
            body.pop(k, None)
        body["t"] = t = time.time()
        body["history"] = [{**body["history"][-1], "t": t}]
        body["static"] = digest([j for j in self.jobs if j["state"] not in LIVE])
        body["jobs_ver"] = self.ver
        same = q.get("have") == body["static"]
        if same:
            body["static_same"] = True
        held, kind = q.get("jhave"), "full"
        if q.get("jdelta") == "1" and held in self.known:
            kind = "delta"
            body.pop("jobs")
            body["jobs_delta"] = self.delta(held)
            if self.spoil:
                self.spoil(body["jobs_delta"])
                self.spoil = None
                kind = "spoilt"
        else:
            body["jobs"] = [j for j in self.jobs if j["state"] in LIVE] if same and q.get("jdelta") != "1" else self.jobs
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
            pg.goto(base + "/#map", wait_until="load")

            def sheet() -> tuple[bool, str]:
                """Whether the sheet is open, and its text."""
                return tuple(pg.evaluate("[document.getElementById('sh').classList.contains('on'), document.getElementById('sh-body').textContent]"))

            def settled(step: str, kinds: list[str]) -> None:
                """The page draws the server's version and then holds the whole answer's jobs; `kinds`: what the polls in between got."""
                first = len(s.seen)
                try:
                    pg.wait_for_function("(v) => (window.__lastStatus || {}).jobs_ver === v", arg=s.ver, timeout=15000)
                except Exception as e:
                    want(False, f"{step}: the page never drew version {s.ver}: {str(e).splitlines()[0]}")
                    return
                held = pg.evaluate("({jobs: window.__lastStatus.jobs, same: !!window.__lastStatus.static_same, left: 'jobs_delta' in window.__lastStatus})")
                expect = in_order(s.jobs, held["same"])
                want(held["jobs"] == expect and not held["left"], f"{step}: the page holds the whole answer's {len(expect)} jobs, field by field and in order")
                for k in kinds:
                    want(any(kind == k for _, kind in s.seen[max(0, first - 2):]), f"{step}: a poll was answered '{k}': {[kind for _, kind in s.seen[first:]]}")
                want(sheet()[0], f"{step}: the job's sheet is still open")

            def change(i: int, drop: tuple[str, ...] = (), **fields: Any) -> None:
                """Job number `i` (by its id) gets `fields` and loses the fields `drop`."""
                jid = f"0101-000000-{i:04x}"
                s.set([{k: v for k, v in {**j, **fields}.items() if k not in drop} if j["id"] == jid else j for j in s.jobs])

            pg.wait_for_function("!!(window.__lastStatus && window.openSheet)", timeout=30000)
            pg.evaluate("(id) => window.openSheet({t: 'job', id})", s.jobs[0]["id"])
            pg.wait_for_selector("#sh.on", state="attached", timeout=30000)
            settled("a client that holds nothing", [])
            want(s.seen[0][1] == "full" and "jhave" not in s.seen[0][0], f"the first poll names no list and gets all: {s.seen[0]}")
            pg.wait_for_timeout(2500)
            last = s.seen[-1]
            want(last[1] == "delta" and last[0].get("jdelta") == "1" and last[0].get("jhave") == s.ver, f"nothing changed: the poll asks for changes: {last}")
            change(0, elapsed=4321)
            settled("one field of a running job", ["delta"])
            change(0, name="renamed-run", cpu_now=None, mem_now=2000000, progress={**s.jobs[0]["progress"], "done": 7, "frac": 0.7, "label": "seventh step"})
            settled("several fields, one now null", ["delta"])
            want("renamed-run" in sheet()[1], "the open sheet shows the job's new name")
            change(2, drop=("note", "eta"))
            settled("a job that lost two fields", ["delta"])
            change(2, state="done", exit=0, ended=time.time())
            settled("a job ended", ["delta"])
            s.set(s.jobs + [job(7, "running")])
            settled("a new job", ["delta"])
            s.set([j for j in s.jobs if j["name"] != "madeup-1"])
            settled("one gone", ["delta"])
            s.set(list(reversed(s.jobs)))
            settled("a new order", ["delta"])
            s.known.clear()   # a restarted server keeps no earlier list
            change(0, elapsed=5000)
            settled("the server does not know the held version", ["full"])
            for n, (what, spoil) in enumerate((("a change from another list", lambda d: d.update(base="000000000000")),
                                               ("an id the page does not hold", lambda d: d.update(order=d.get("order", [j["id"] for j in s.jobs]) + ["never-sent"])))):
                before, lines = len(s.seen), len(logged)
                s.spoil = spoil
                change(0, elapsed=6000 + n)
                settled(what, ["spoilt", "full"])
                at = next((i for i in range(before, len(s.seen)) if s.seen[i][1] == "spoilt"), None)
                after = s.seen[at + 1] if at is not None and at + 1 < len(s.seen) else None
                want(after is not None and "jhave" not in after[0] and after[1] == "full", f"{what}: the next poll asks for the whole list: {after}")
                want(any("status pull failed" in x for x in logged[lines:]), f"{what}: it is logged")
            br.close()
    finally:
        srv.kill()
        srv.wait()
    want(not errors, f"no JavaScript error: {errors}")
    print("jobs_delta_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
