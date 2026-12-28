#!/usr/bin/env python3
"""The job list sent as changes, page and server together: a private `job serve` over short real jobs (posix backend, a state
folder of its own) that start, print progress, are held and started, end and are removed, with the real page polling at 390 px.

After every change the jobs the page holds must equal those of a whole answer of the same `jobs_ver`, field by field, in the same
order. A second client, several states behind each time, applies the changes the same way. A record loses a field by an edit of
its file, as no command takes one away on demand.

    jobs_delta_live_smoke.py --job JOB [--rounds N]
"""
import argparse, json, os, re, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request
from pathlib import Path
from typing import Any, Callable, NewType

JobId = NewType("JobId", str)
ListVer = NewType("ListVer", str)      # the version of a whole list (`jobs_ver`)
Job = dict[str, Any]                   # one record of the list
Shows = Callable[[list[Job]], bool]    # whether a job list shows what a step did
LIVE = ("held", "starting", "waiting", "queued", "running", "link-lost", "paused")
MARK = "smoke_mark"                    # the field a record gains and loses: no job command writes it
PROGRESS = ["sh", "-c", 'i=0; while [ $i -lt 600 ]; do i=$((i+1)); echo "PROGRESS $i/600 step $i"; sleep 0.5; done']


class World:
    """A state folder of its own and the jobs in it."""

    def __init__(self, root: Path, job: str) -> None:
        """Empty folders under `root`; `job` is the binary."""
        self.state, self.work = root / "state", root / "home" / "work"
        for d in (self.state, self.work, root / "bin"):
            d.mkdir(parents=True)
        (root / "bin" / "job").symlink_to(Path(job).resolve())
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE", "XDG_CONFIG"))}
        self.env.update(HOME=str(root / "home"), JOBS_STATE=str(self.state), JOB_CONFIG=str(root / "config.toml"), JOB_BACKEND="posix",
                        PATH=f"{root / 'bin'}:{os.environ['PATH']}", JOB_DISK_WARN="0", JOB_DISK_FLOOR="0", no_proxy="127.0.0.1")
        self.job, self.made = job, []

    def cli(self, *args: str) -> str:
        """One `job` command; its output. A failure stops the check."""
        r = subprocess.run([self.job, *args], env=self.env, cwd=self.work, capture_output=True, text=True, timeout=60)
        assert r.returncode == 0, f"job {' '.join(args)}: {r.stdout}{r.stderr}"
        return r.stdout + r.stderr

    def run(self, cmd: list[str], hold: bool = False) -> JobId:
        """Submit `cmd`, held or started."""
        out = self.cli("run", "--by", "Owner", "--why", "made-up run", "--step", "none", "--eta", "10m", "--name", f"job-{len(self.made)}",
                       "--mem", "16M", "--threads", "1", *(["--hold"] if hold else []), "--", *cmd)
        m = re.search(r"\d{4}-\d{6}-[0-9a-f]{4}", out)
        assert m, out
        self.made.append(JobId(m.group(0)))
        return self.made[-1]

    def record(self, jid: JobId) -> Path:
        """The file of the job's record."""
        return self.state / "jobs" / f"{jid}.json"

    def mark(self, jid: JobId, on: bool) -> None:
        """The record of an ended job gains or loses `MARK`."""
        rec = json.loads(self.record(jid).read_text())
        if on:
            rec[MARK] = "here"
        else:
            del rec[MARK]
        tmp = self.record(jid).with_suffix(".tmp")
        tmp.write_text(json.dumps(rec))
        tmp.replace(self.record(jid))

    def close(self) -> None:
        """Stop every job still live."""
        for jid in self.made:
            if self.record(jid).exists() and json.loads(self.record(jid).read_text())["state"] in LIVE:
                subprocess.run([self.job, "stop", jid], env=self.env, cwd=self.work, capture_output=True, timeout=60)


def one(jobs: list[Job], jid: JobId) -> Job | None:
    """The record of `jid` in `jobs`."""
    return next((j for j in jobs if j["id"] == jid), None)


def steps(w: World, ended: list[JobId]) -> list[tuple[str, Callable[[], Shows]]]:
    """One round of changes; `ended`: finished jobs to work on, at least one. Each step acts and returns what a list must then show."""
    box: dict[str, Any] = {}

    def starts() -> Shows:
        box["a"] = w.run(PROGRESS)
        return lambda js: (one(js, box["a"]) or {}).get("state") == "running"

    def progresses() -> Shows:
        time.sleep(1.5)
        return lambda js: bool(((one(js, box["a"]) or {}).get("progress") or {}).get("done", 0) >= 2)

    def held() -> Shows:
        box["h"] = w.run(["sleep", "600"], hold=True)
        return lambda js: (one(js, box["h"]) or {}).get("state") == "held"

    def released() -> Shows:
        w.cli("start", box["h"])
        return lambda js: (one(js, box["h"]) or {}).get("state") == "running"

    def gains() -> Shows:
        box["m"] = ended[0]
        w.mark(box["m"], True)
        return lambda js: (one(js, box["m"]) or {}).get(MARK) == "here"

    def loses() -> Shows:
        w.mark(box["m"], False)
        return lambda js: one(js, box["m"]) is not None and MARK not in one(js, box["m"])

    def ends() -> Shows:
        for jid in (box["a"], box["h"]):
            w.cli("stop", jid)
            ended.append(jid)
        return lambda js: all((one(js, box[k]) or {}).get("state") not in (None, *LIVE) for k in ("a", "h"))

    def removed() -> Shows:
        gone = ended.pop(0)
        w.record(gone).unlink()
        return lambda js: one(js, gone) is None

    return [("a job starts", starts), ("it progresses", progresses), ("a job is held", held), ("the held job starts", released),
            ("a record gains a field", gains), ("a record loses it", loses), ("two jobs end", ends), ("an ended job is removed", removed)]


def get(base: str, query: str = "") -> dict[str, Any]:
    """One status answer; `X-Not-A-Viewer` so that only the page counts as watching."""
    req = urllib.request.Request(base + "/api/status" + query, headers={"X-Not-A-Viewer": "1"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


class Whole:
    """The whole answers seen, by version. A build stands for a second or more, so asking every 0.2 s meets each one."""

    def __init__(self, base: str) -> None:
        """None seen yet."""
        self.base, self.by_ver = base, {}

    def watch(self, stop: threading.Event) -> None:
        """Keep asking until `stop`, so the versions the page is sent are also seen whole."""
        while not stop.is_set():
            self.ask()
            stop.wait(0.2)

    def ask(self) -> dict[str, Any]:
        """The answer now, kept."""
        st = get(self.base)
        self.by_ver[st["jobs_ver"]] = st["jobs"]
        return st


def apply_delta(held: list[Job], delta: dict[str, Any]) -> list[Job]:
    """What web/index.html `jobsAfter` makes of the held list and a `jobs_delta`."""
    kept = {j["id"]: j for j in held}
    changed, whole = ({j["id"]: j for j in delta[k]} for k in ("changed", "whole"))
    order = delta.get("order", [j["id"] for j in held])
    assert set(changed) | set(whole) <= set(order), "changes name a job that is not in the list"
    return [whole[i] if i in whole else {**kept[i], **changed.get(i, {})} for i in order]


def differences(got: list[Job], want: list[Job]) -> list[str]:
    """Why the list `got` is not `want`."""
    if [j["id"] for j in got] != [j["id"] for j in want]:
        return [f"ids or order: {[j['id'][-4:] for j in got]} != {[j['id'][-4:] for j in want]}"]
    return [f"{w['id']}: {sorted(k for k in set(g) | set(w) if k not in g or k not in w or g[k] != w[k])}" for g, w in zip(got, want) if g != w]


def replay(answers: list[dict[str, Any]], whole: Whole) -> tuple[int, int, list[str]]:
    """Apply the page's status answers in turn as the page does; compare the list after each `jobs_delta` with the whole answer of
    the same version. Returns how many were compared, how many versions were never seen whole, and the differences."""
    held, ver, compared, unseen, bad = [], None, 0, 0, []
    for i, st in enumerate(answers):
        d = st.get("jobs_delta")
        if d is None:
            held = st["jobs"]
        else:
            if d["base"] != ver:
                bad.append(f"answer {i}: changes from {d['base']}, held {ver}")
                break
            held = apply_delta(held, d)
        ver = st["jobs_ver"]
        if d is None:
            continue
        if ver not in whole.by_ver:
            unseen += 1
            continue
        compared += 1
        diff = differences(held, whole.by_ver[ver])
        if diff:
            bad.append(f"answer {i}: {diff[:3]}")
    return compared, unseen, bad


class Lagging:
    """A second client that asks only now and then, so it is several states behind."""

    def __init__(self, whole: Whole) -> None:
        """Holds the whole list of now."""
        first = whole.ask()
        self.whole, self.ver, self.held, self.deltas = whole, ListVer(first["jobs_ver"]), first["jobs"], 0

    def poll(self) -> list[str]:
        """Ask for the changes, apply them, compare with the whole list of the same version."""
        for _ in range(40):
            st = get(self.whole.base, f"?jdelta=1&jhave={self.ver}")
            if "jobs_delta" not in st:
                return [f"the whole list, not changes, from a kept version {self.ver}"]
            if st["jobs_delta"]["base"] != self.ver:
                return [f"changes from {st['jobs_delta']['base']}, held {self.ver}"]
            self.held, self.ver = apply_delta(self.held, st["jobs_delta"]), ListVer(st["jobs_ver"])
            self.deltas += 1
            self.whole.ask()
            if self.ver in self.whole.by_ver:
                return differences(self.held, self.whole.by_ver[self.ver])
            time.sleep(0.2)
        return ["no version was seen both as changes and whole"]


def main() -> None:
    """Change the jobs step by step, compare after each step, exit 1 on any failed check."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--rounds", type=int, default=5)
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    bad: list[str] = []

    def want(ok: bool, what: str) -> None:
        """Print one check and count a failure."""
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        w = World(Path(t), a.job)
        srv = None
        try:
            ended = [w.run(["true"]) for _ in range(3)]
            srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=w.env, stdout=subprocess.PIPE, stderr=(Path(t) / "serve.log").open("w"), text=True)
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765"), base
            whole = Whole(base)
            end = time.time() + 30
            while True:
                try:
                    jobs = whole.ask()["jobs"]
                    if all((one(jobs, j) or {}).get("state") == "done" for j in ended):
                        break
                except urllib.error.HTTPError as e:
                    assert e.code == 503, e   # no sample yet
                assert time.time() < end, "the made-up jobs never finished"
                time.sleep(0.2)
            with sync_playwright() as p:
                br = p.chromium.launch()
                pg = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block").new_page()
                errors, logged, polls, answers = [], [], {"whole": 0, "changes": 0, "304": 0}, []

                def seen(r: Any) -> None:
                    """Count what each of the page's status polls was answered."""
                    if "/api/status" not in r.url:
                        return
                    if r.status == 304:
                        polls["304"] += 1
                        return
                    answers.append(r.json())
                    polls["changes" if "jobs_delta" in answers[-1] else "whole"] += 1

                pg.on("response", seen)
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.on("console", lambda m: m.type == "error" and logged.append(m.text))
                pg.goto(base + "/#map", wait_until="load")
                pg.wait_for_function("!!(window.__lastStatus && window.__lastStatus.jobs)", timeout=30000)
                lag = Lagging(whole)
                stop = threading.Event()
                watcher = threading.Thread(target=whole.watch, args=(stop,), daemon=True)
                watcher.start()
                n, compared, mismatches, lag_bad = 0, 0, 0, []
                for _ in range(a.rounds):
                    for name, op in steps(w, ended):
                        shows = op()
                        end = time.time() + 30
                        while True:
                            whole.ask()
                            held = pg.evaluate("({ver: window.__lastStatus.jobs_ver, jobs: window.__lastStatus.jobs, same: !!window.__lastStatus.static_same})")
                            if held["ver"] in whole.by_ver and shows(held["jobs"]):
                                break
                            assert time.time() < end, f"step {n} '{name}': the page never showed it"
                            pg.wait_for_timeout(200)
                        expect = whole.by_ver[held["ver"]]
                        if held["same"]:   # the page holds the live jobs, then the ended ones
                            expect = [j for j in expect if j["state"] in LIVE] + [j for j in expect if j["state"] not in LIVE]
                        diff = differences(held["jobs"], expect)
                        compared += 1
                        if diff:
                            mismatches += 1
                            want(False, f"step {n} '{name}': {diff[:3]}")
                        if n % 4 == 3:
                            lag_bad += lag.poll()
                        n += 1
                stop.set()
                watcher.join(timeout=30)
                each, unseen, each_bad = replay(answers, whole)
                print(f"jobs_delta_live: {each} of the page's job changes replayed and compared with the whole answer of the same jobs_ver, "
                      f"{len(each_bad)} mismatches, {unseen} versions never seen whole")
                want(not each_bad and each >= 30, f"every change sent to the page gives the whole list, over 30 polls or more: {each_bad[:3]}")
                total = sum(polls.values())
                print(f"jobs_delta_live: {n} steps, {total} page polls {polls}, {compared} comparisons, {mismatches} mismatches; "
                      f"lagging client: {lag.deltas} deltas, {len(lag_bad)} mismatches")
                want(mismatches == 0, "the page held the whole answer's jobs after every step")
                want(not lag_bad and lag.deltas >= 3, f"a client several states behind gets changes that give the whole list: {lag_bad[:3]}")
                want(total >= 30 and polls["changes"] >= 30 and polls["whole"] == 1, f"30 polls or more sent as changes, the whole list only once: {polls}")
                want(not errors and not [x for x in logged if "status pull failed" in x], f"no error on the page: {errors} {logged[:3]}")
                br.close()
        finally:
            if srv is not None:
                srv.kill()
                srv.wait()
            w.close()
    print("jobs_delta_live_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
