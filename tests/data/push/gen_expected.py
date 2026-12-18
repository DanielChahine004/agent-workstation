#!/usr/bin/env python3
"""Make cases.json: status samples (the input of the push add-on's notifier) and what Python's Notifier (job.py, read only) pushes
for them. tests/push_events.rs feeds the same samples to the Rust notifier and compares title, body, tag, kind, url, open_url and job.

usage: python3 gen_expected.py [JOBS_PY_DIR]   (default ~/opt/jobs; needs no third-party package: nothing here encrypts)
"""
import copy, json, os, sys, threading, types
from pathlib import Path

root = Path(sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser("~/opt/jobs"))
sys.path.insert(0, str(root))
import job  # noqa: E402  (read only; importing it starts nothing)

OUT = Path(__file__).with_name("cases.json")
LOG = "@LOG@"  # replaced by the test with the path of job.log next to this file


class SyncThread:  # the notifier fans out in a thread; here the call is made at once so the output order is fixed
    def __init__(self, target=None, args=(), daemon=None):
        self.t, self.a = target, args

    def start(self):
        self.t(*self.a)


job.threading = types.SimpleNamespace(**{k: getattr(threading, k) for k in dir(threading) if not k.startswith("__")}, )
job.threading.Thread = SyncThread


class Push:
    def targets(self, kind, now=None):
        return [{"endpoint": "x"}]


def agent(i, status="idle", t=100, **kw):
    a = {"id": i, "name": i.upper(), "status": status, "status_t": t, "summary": None, "last_text": None, "asks": [], "needs_you": False,
         "needs_plain": None, "needs_msg": None, "open_url": f"https://claude.ai/code/{i}", "project_label": "Alpha", "compactions": []}
    a.update(kw)
    return a


def jobrec(i, state, **kw):
    j = {"id": i, "name": "fit_model.py", "state": state, "project": "alpha", "elapsed": 10, "ended": None, "log": LOG, "session": None,
         "blocked": None, "exit": None, "cmd": "python3 fit_model.py", "check": False, "fail_kind": None}
    j.update(kw)
    return j


def sample(t, agents=(), jobs=(), gh=None, **kw):
    st = {"t": t, "agents": list(agents), "jobs": list(jobs), "agent_collisions": [], "scheduled": [], "upstream": {"news": [], "ok": True, "errors": []},
          "machine": {"swap_free": 4 << 30, "swap_total": 8 << 30, "psi_full": 0.0, "jobs_mem": 1 << 30, "jobs_cap": 12 << 30}}
    st.update(kw)
    if gh is not None:
        st["github"] = gh
    return st


def pr(repo, n, **kw):
    i = {"repo": repo, "number": n, "rank": 0, "status": "Needs your reply", "reason": "waiting", "repo_label": "Widget", "title": f"Change {n}",
         "url": f"https://example.invalid/{repo}/pull/{n}", "ci": "passing", "by": "sam", "name": "widget", "branch": "main", "headline": "test_x failed"}
    i.update(kw)
    return i


def gh(needs=(), waiting=(), ci=(), recent=()):
    return {"needs": list(needs), "waiting": list(waiting), "ci": list(ci), "recent": list(recent), "login": "me", "error": None}


E_FAIL = dict(exit=3)
CASES = []


def case(name, *steps):
    CASES.append((name, steps))


# a step is (status, needs): needs = [(session id, hook message)]
case("agent_finished_after_30s", (sample(1000, [agent("a1", "busy", 100)]), []),
     (sample(1010, [agent("a1", "idle", 140, summary="Fixed the fit.")]), []))
case("agent_finished_under_30s_is_quiet", (sample(1000, [agent("a1", "busy", 100)]), []), (sample(1010, [agent("a1", "idle", 120, summary="x")]), []))
case("agent_finished_no_summary", (sample(1000, [agent("a1", "busy", 100)]), []), (sample(1010, [agent("a1", "idle", 200)]), []))
case("needs_you", (sample(1000, [agent("a2", "busy", 100)]), []),
     (sample(1005, [agent("a2", "busy", 100, needs_you=True, needs_msg="Claude needs your permission to use Bash")]), [("a2", "Claude needs your permission to use Bash")]))
case("job_failed", (sample(1000, [], [jobrec("0101-100000-aaa1", "running")]), []),
     (sample(1010, [], [jobrec("0101-100000-aaa1", "failed", ended=1009, exit=3, fail_kind="broke")]), []))
case("job_failed_with_session_link", (sample(1000, [agent("s9", "idle", 50)], [jobrec("0101-100000-aaa2", "running", session="s9")]), []),
     (sample(1010, [agent("s9", "idle", 50)], [jobrec("0101-100000-aaa2", "failed", session="s9", ended=1009, exit=1, fail_kind="broke")]), []))
case("job_done_long", (sample(1000, [], [jobrec("0101-100000-aaa3", "running")]), []),
     (sample(1010, [], [jobrec("0101-100000-aaa3", "done", ended=1009, elapsed=3725, exit=0)]), []))
case("job_done_short_is_quiet", (sample(1000, [], [jobrec("0101-100000-aaa4", "running")]), []),
     (sample(1010, [], [jobrec("0101-100000-aaa4", "done", ended=1009, elapsed=100, exit=0)]), []))
case("job_check_failed_is_quiet", (sample(1000, [], [jobrec("0101-100000-aaa5", "running", check=True)]), []),
     (sample(1010, [], [jobrec("0101-100000-aaa5", "failed", check=True, ended=1009, exit=1, fail_kind="check")]), []))
case("job_blocked_held", (sample(1000, [], [jobrec("0101-100000-aaa6", "running")]), []),
     (sample(1010, [], [jobrec("0101-100000-aaa6", "held", blocked="a step before it failed", ended=1009)]), []))
case("pc_idle_after_10_min", (sample(1000, [agent("a1", "busy", 900)]), []), (sample(1001, [agent("a1", "idle", 900, summary="s")]), []),
     (sample(1300, [agent("a1", "idle", 900)]), []), (sample(1700, [agent("a1", "idle", 900)]), []))
case("collision", (sample(1000, [agent("a1")]), []),
     (sample(1010, [agent("a1")], agent_collisions=[{"project": "alpha", "agents": ["Ann", "Bob"], "files": ["src/score_dose.py", "README.md"], "label": "Alpha"}]), []),
     (sample(1020, [agent("a1")], agent_collisions=[{"project": "alpha", "agents": ["Ann", "Bob", "Cy"], "files": [], "label": None}]), []))
ASK = {"id": "q1", "t": 1000.0, "questions": [{"question": "Which grid?"}, {"question": "Which seed?"}]}
case("question_open_over_60s", (sample(1000, [agent("a3", "busy", 900, asks=[ASK])]), []), (sample(1030, [agent("a3", "busy", 900, asks=[ASK])]), []),
     (sample(1070, [agent("a3", "busy", 900, asks=[ASK])]), []), (sample(1080, [agent("a3", "busy", 900, asks=[ASK])]), []))
NEWS = {"id": "n1", "source": "Geant4 tracker", "text": "a reply on issue 7", "url": "https://example.invalid/n1"}
case("upstream_news_and_failed_check", (sample(1000, upstream={"news": [], "ok": True, "errors": []}), []),
     (sample(1010, upstream={"news": [NEWS], "ok": True, "errors": []}), []),
     (sample(1020, upstream={"news": [NEWS], "ok": False, "errors": ["gh timed out"]}), []),
     (sample(1030, upstream={"news": [NEWS], "ok": False, "errors": ["gh timed out"]}), []))
LOWM = {"swap_free": 1 << 29, "swap_total": 8 << 30, "psi_full": 30.0, "jobs_mem": 11 << 30, "jobs_cap": 12 << 30}
OKM = {"swap_free": 6 << 30, "swap_total": 8 << 30, "psi_full": 1.0, "jobs_mem": 1 << 30, "jobs_cap": 12 << 30}
case("memory_episode", (sample(1000, machine=OKM), []), (sample(1010, machine=LOWM), []), (sample(1020, machine=LOWM), []),
     (sample(1030, machine=OKM), []), (sample(1040, machine=LOWM), []))
case("memory_guard", (sample(1000, [], [jobrec("0101-100000-bbb1", "running")]), []),
     (sample(1010, [], [jobrec("0101-100000-bbb1", "paused", auto_paused={"t": 1005.0, "reason": "memory is short: 1.2 GB free"})]), []),
     (sample(1020, [], [jobrec("0101-100000-bbb1", "running", auto_resumed={"t": 1015.0, "after": 9})]), []))
case("scheduled_task_failed", (sample(1000, scheduled=[{"name": "nightly", "runs": [{"id": "r1", "state": "done"}]}]), []),
     (sample(1010, scheduled=[{"name": "nightly", "runs": [{"id": "r2", "state": "failed", "reason": "exit 2"}]}]), []))
case("compactions", (sample(1000, [agent("a4", compactions=list(range(9)))]), []), (sample(1010, [agent("a4", compactions=list(range(10)))]), []),
     (sample(1020, [agent("a4", compactions=list(range(12)))]), []))
P1 = pr("ex/widget", 1)
P1b = pr("ex/widget", 1, rank=0, status="Needs your reply", reason="changes_requested")
P4 = pr("ex/widget", 4, rank=1, status="Waiting for review", reason="waiting")
case("pull_requests", (sample(1000, gh=gh(waiting=[pr("ex/widget", 1, rank=1, status="Waiting for review", reason="waiting"), P4])), []),
     (sample(1010, gh=gh(needs=[P1], waiting=[P4])), []),
     (sample(1020, gh=gh(needs=[pr("ex/widget", 2, reason="review_requested", rank=2), P1b], waiting=[P4])), []),
     (sample(1030, gh=gh(needs=[P1b], waiting=[P4], ci=[pr("ex/widget", 0, reason="ci_failing")])), []),
     (sample(1040, gh=gh(needs=[P1b], recent=[pr("ex/widget", 4, reason="merged")])), []))


T0 = 1_800_000_000  # the samples use small numbers; this puts them at a realistic wall time (rate limits and one-hour pair rules read it)


def shift(v):
    """Add T0 to every time field of a sample."""
    if isinstance(v, dict):
        return {k: (x + T0 if k in ("t", "status_t", "ended") and isinstance(x, (int, float)) and not isinstance(x, bool) else shift(x)) for k, x in v.items()}
    if isinstance(v, list):
        return [shift(x) for x in v]
    return v


def run():
    out = []
    for name, steps in CASES:
        n = job.Notifier(Push())
        got = []
        sent = []
        n._fan = lambda subs, payload, urgency, sent=sent: sent.append(payload)
        base = T0
        rec = []
        for idx, (st, needs) in enumerate(steps):
            st = shift(copy.deepcopy(st))
            for a in st["agents"]:
                for sid, msg in needs:
                    if a["id"] == sid:
                        a["needs_plain"] = job.plain_needs(msg)
            real_log = str(Path(__file__).with_name("job.log"))
            pst = json.loads(json.dumps(st).replace(LOG, real_log))
            sent.clear()
            # Python reads time.time() for its rate limits: all steps of a case are inside one second here, as the Rust test's `now`
            n.step(pst, [(s, m) for s, m in needs])
            n.step_memory(pst["machine"])
            n.step_memguard(pst["jobs"])
            n.step_questions(pst["agents"], pst["t"])
            n.step_sched(pst.get("scheduled"))
            n.step_compactions(pst["agents"])
            n.step_upstream(pst.get("upstream"))
            if "github" in pst:
                n.step_github(pst["github"])
            for p in sent:
                if isinstance(p.get("job"), dict):  # Python puts the whole record in a memory-guard push; the page reads an id (fixed in the add-on)
                    p["job"] = p["job"]["id"]
            rec.append({"status": st, "needs": needs, "now": base + idx, "expect": [dict(p) for p in sent]})
        out.append({"name": name, "steps": rec})
    OUT.write_text(json.dumps(out, indent=1, sort_keys=True) + "\n")
    print(f"{OUT}: {len(out)} cases, {sum(len(s['expect']) for c in out for s in c['steps'])} pushes")


if __name__ == "__main__":
    run()
