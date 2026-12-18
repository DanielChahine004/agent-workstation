#!/usr/bin/env python3
"""Reference values for the Rust gauges (stage 5, part F), made by the Python workstation's own functions.

    make_reference.py PY_ROOT OUT_DIR

PY_ROOT is a checkout of the Python workstation (job.py, tools/tokenlog.py); nothing is written there (no bytecode). OUT_DIR gets one
JSON file per group and the synthetic input files the Rust tests read (a token log of weekly SQLite files, transcripts). The Rust
tests take every expected value from these files, so no expected value comes from the Rust code under test.
Run: TZ=Pacific/Auckland /usr/bin/python3 make_reference.py ~/opt/jobs compat/plan/reference   (the time zone is part of the reference; run it with the production interpreter, /usr/bin/python3, whose zone database is the system's).
"""
import json
import os
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True
py_root, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
scratch = Path(tempfile.mkdtemp(prefix="plan_ref_"))
os.environ["JOBS_STATE"] = str(scratch / "state")
os.environ["HOME"] = str(scratch / "home")   # Code, opt: none exist, so main_project leaves every name as it is
(scratch / "home").mkdir()
sys.path.insert(0, str(py_root))
import job  # noqa: E402

shutil.rmtree(out, ignore_errors=True)
out.mkdir(parents=True)


def dump(name, obj):
    (out / name).write_text(json.dumps(obj, indent=1, sort_keys=True) + "\n")


NOW = 1_765_000_000.0   # 2025-12-06 06:26:40 UTC

# ---- parse_reset / parse_usage
reset_texts = ["resets Dec 2, 1:20am (America/Chicago)", "resets 8pm (America/Chicago)", "resets 12am (UTC)", "resets 12:30pm (UTC)",
               "resets Jan 3, 9am (Pacific/Auckland)", "resets Dec 30, 11:59pm (America/New_York)", "resets 13pm (UTC)", "resets 8pm",
               "resets 8pm (Not/AZone)", "resets Foo 3, 8pm (UTC)", "(resets 5:00 AM (Europe/London))", "no reset here", "Resets Jun 30, 1am (UTC)",
               # zone names that depend on the case and on the interpreter's zone database (the production python3 reads /usr/share/zoneinfo)
               "resets 8pm (utc)", "resets 8pm (america/chicago)", "resets 8pm (US/Pacific)", "resets 8pm (Asia/Calcutta)", "resets 8pm (Etc/UTC)"]
import re  # noqa: E402
# the home folder Python's own pattern for a Linux path names (`_RE_LNXP`): the Rust tests build their project finder with it
dump("home.json", {"home": re.match(r"\(\?:(/[^|]+)\|", job._RE_LNXP.pattern).group(1)})
dump("parse_reset.json", [[t, NOW, job.parse_reset(t, NOW)] for t in reset_texts])
usage_texts = [
    "Current session: 12% used (resets 8pm (America/Chicago))\nCurrent week (all models): 3.5% used (resets Dec 9, 1:20am (America/Chicago))\n",
    "  Current session : <1 % used, resets 12am (UTC)\nCurrent week (all models): 100% used\nWhat's contributing\nCurrent session: 50% used\n",
    "Current session: 101% used (resets 8pm (UTC))\nCurrent week (all models): 40% used (resets 9am (UTC))",
    "Current session: 7% used (resets soon)\n", "nothing\n", "", "current WEEK (ALL MODELS): 0.5% used (resets Dec 7, 9am (UTC))\nCurrent session: 5% used",
]
dump("parse_usage.json", [[t, NOW, job.parse_usage(t, NOW)] for t in usage_texts])

# ---- plan_pace
H = 3600.0
week_resets = NOW + 3 * 86400
start = week_resets - 7 * 86400


def hist_rows(rows):
    return [[t, 5.0, None, p, week_resets] for t, p in rows]


pace_cases = [
    ("fresh week, 2 days in", {"pct": 20.0, "resets": week_resets}, NOW, []),
    ("rate from history, at risk", {"pct": 80.0, "resets": week_resets}, NOW, hist_rows([(NOW - 20 * H, 60.0), (NOW - 10 * H, 70.0)])),
    ("rate from history, not at risk", {"pct": 50.0, "resets": week_resets}, NOW, hist_rows([(NOW - 20 * H, 49.0)])),
    ("no history in the last 24 h", {"pct": 50.0, "resets": week_resets}, NOW, hist_rows([(NOW - 30 * H, 40.0)])),
    ("history too short (5 h)", {"pct": 50.0, "resets": week_resets}, NOW, hist_rows([(NOW - 5 * H, 45.0)])),
    ("limit reached", {"pct": 100.0, "resets": week_resets}, NOW, []),
    ("reading before the reset", {"pct": 10.0, "resets": NOW - 5}, NOW, []),
    ("no week", None, NOW, []),
    ("no read time", {"pct": 10.0, "resets": week_resets}, None, []),
    ("week began 3 h ago", {"pct": 5.0, "resets": NOW + 7 * 86400 - 3 * H}, NOW, []),
    ("week began 12 h ago, rate", {"pct": 30.0, "resets": NOW + 7 * 86400 - 12 * H}, NOW, []),
    ("lower than before (rounding)", {"pct": 48.0, "resets": week_resets}, NOW, hist_rows([(NOW - 20 * H, 49.0)])),
    ("history of another week", {"pct": 50.0, "resets": week_resets}, NOW, [[NOW - 20 * H, 5.0, None, 10.0, week_resets - 7 * 86400]]),
]
dump("plan_pace.json", [[n, w, t, h, job.plan_pace(h, w, t)] for n, w, t, h in pace_cases])

# ---- plan_windows
win_plans = [None, {}, {"five_hour": {"resets": NOW + 2 * H}, "week": {"resets": NOW + 86400}},
             {"five_hour": {"resets": NOW - 10 * H}, "week": {"resets": NOW - 20 * 86400}},
             {"five_hour": {"resets": NOW + 9 * H}, "week": {"resets": NOW + 9 * 86400}},
             {"five_hour": {"resets": None}, "week": {"resets": "x"}}]
dump("plan_windows.json", [[p, NOW, {k: list(v) for k, v in job.plan_windows(p, NOW).items()}] for p in win_plans])

# ---- prices
models = ["claude-opus-5-5", "claude-opus-5-5[1m]", "claude-sonnet-5-5-20260101", "claude-haiku-5-5", "claude-fable-5-2", "gpt-x", "", None]
rec = lambda m, fast: [NOW, "s", m, 1000, 2000, 3000, 4000, 5000, fast]
dump("weights.json", [[m, job.price_row(m)[1], list(job.price_row(m)[0]), job.usage_weight(rec(m, 0))[0], job.usage_weight(rec(m, 1))[0]] for m in models])

# ---- the token log and tokens_view
TL = job._tokenlog()


def make_log(d, rows, state_age=None, problems=None, state=True):
    d.mkdir(parents=True)
    by_week = {}
    for r in rows:
        by_week.setdefault(TL.week_name(r["t"]), []).append(r)
    for fn, rs in by_week.items():
        db = TL.open_db(str(d / fn))
        for i, r in enumerate(rs):
            full = dict(msg_id=f"{fn}-{i}", ts="", how="x", agent_type="", src="f", **r)
            db.execute(f"INSERT INTO calls ({', '.join(TL.COLS)}) VALUES ({', '.join('?' * len(TL.COLS))})", [full[c] for c in TL.COLS])
        db.commit()
        db.close()
    if state:
        sp = d / "state.json"
        sp.write_text("{}")
        os.utime(sp, (NOW - (state_age if state_age is not None else 600),) * 2)
    if problems:
        (d / "problems").write_text(problems)


def call(t, sid, model="claude-opus-5-5", proc="main", proj="alpha", task="coding", sub=0, trig="user", turn="t1", inp=100, out=50, cw=10, cr=1000, w=1e6, ctx=1000):
    return dict(t=t, sid=sid, model=model, proc=proc, task=task, proj=proj, sub=sub, turn=turn, trig=trig, inp=inp, out=out, cw=cw, cr=cr, w=w, ctx=ctx)


rows = []
for i in range(11):   # 11 sessions: the 8 largest are listed, 3 are "others"
    rows.append(call(NOW - 3 * H - i * 100, f"sess{i:02d}", proj=f"proj{i % 4}", proc="main" if i % 2 == 0 else "subagent", sub=i % 2,
                     model="claude-opus-5-5" if i % 3 else "claude-sonnet-5-5", w=(11 - i) * 1e6, ctx=250_000 if i % 4 == 0 else 1000, turn=f"t{i}"))
rows += [call(NOW - 5 * H, "sess00", trig="message from another session", turn="w1", w=2e6), call(NOW - 4 * H, "sess00", trig="message from another session", turn="w2", w=2e6),
         call(NOW - 4 * H, "sess01", trig="message from own background agent", turn="w3", w=1e6),
         call(NOW - 9 * 86400, "old", w=9e9),                     # before the week: not counted
         call(NOW - 6 * 86400, "sess03", proj="proj3", w=3e6)]   # in the week, in an earlier weekly file
make_log(out / "tokenlog_ok", rows, state_age=600)
make_log(out / "tokenlog_stale", rows, state_age=5 * 3600)
make_log(out / "tokenlog_problems", rows, problems="bad line 1\nbad line 2\n")
make_log(out / "tokenlog_nostate", rows, state=False)
(out / "tokenlog_nofiles").mkdir()
make_log(out / "tokenlog_empty_week", [call(NOW - 20 * 86400, "x")])
plan = {"t": NOW - 60, "five_hour": {"pct": 10.0, "resets": NOW + 2 * H}, "week": {"pct": 40.0, "resets": NOW + 3 * 86400}, "error": None}
hist = hist_rows([(NOW - 20 * H, 30.0), (NOW - 10 * H, 35.0)])
tv = {}
for name in ("tokenlog_ok", "tokenlog_stale", "tokenlog_problems", "tokenlog_nostate", "tokenlog_nofiles", "tokenlog_empty_week"):
    d = out / name
    try:
        tv[name] = {"plan": plan, "hist": hist, "view": job.tokens_view(str(d), plan, hist, NOW)}
    except Exception as e:   # the route answers 500 with this text
        tv[name] = {"plan": plan, "hist": hist, "error": f"{type(e).__name__}: {e}"}
tv["tokenlog_ok_noplan"] = {"plan": None, "hist": [], "view": job.tokens_view(str(out / "tokenlog_ok"), None, [], NOW)}
dump("tokens_view.json", tv)
dump("tokens_view_as_called.json", {k: v["view"] for k, v in tv.items() if "view" in v})

# ---- the ledger of transcripts and usage_breakdown
tdir = out / "transcripts"
(tdir / "projA").mkdir(parents=True)
(tdir / "projB" / "sidB" / "subagents").mkdir(parents=True)


def iso(t):
    import datetime
    return datetime.datetime.fromtimestamp(t, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def asst(mid, t, sid, model, usage, cwd=None, tools=(), extra=None):
    d = {"type": "assistant", "sessionId": sid, "timestamp": iso(t), "message": {"id": mid, "model": model, "usage": usage,
         "content": [{"type": "tool_use", "name": n, "input": i} for n, i in tools]}}
    if cwd:
        d["cwd"] = cwd
    if extra:
        d.update(extra)
    return json.dumps(d)


U = lambda i, o, c=0, r=0, **k: dict({"input_tokens": i, "output_tokens": o, "cache_creation_input_tokens": c, "cache_read_input_tokens": r}, **k)
lines_a = [
    json.dumps({"type": "custom-title", "customTitle": "My A session", "sessionId": "sidA"}),
    json.dumps({"type": "agent-name", "agentName": "agent-a", "sessionId": "sidA"}),
    asst("m1", NOW - 2 * H, "sidA", "claude-opus-5-5", U(100, 200, 300, 4000), cwd="/home/user/Code/alpha",
         tools=[("Edit", {"file_path": "/home/user/Code/alpha/src/x.rs"}), ("Bash", {"command": "cd ~/Code/alpha && cargo test; ls ~/opt/geant4"}),
                ("Read", {"file_path": "/home/user/Code/alpha/correspondence.md"})]),
    asst("m1", NOW - 2 * H, "sidA", "claude-opus-5-5", U(100, 250, 300, 4000)),   # the same message, another block: counts can only grow
    asst("m2", NOW - 1 * H, "sidA", "claude-sonnet-5-5", U(10, 20, 0, 500, cache_creation={"ephemeral_5m_input_tokens": 7, "ephemeral_1h_input_tokens": 9}, speed="fast"),
         tools=[("Write", {"file_path": "C:\\Users\\user\\Code\\beta\\a.txt"})]),
    asst("m3", NOW - 30 * 60, "sidA", "<synthetic>", U(1, 1)),                   # no API call
    asst("m4", NOW - 20 * 60, "sidA", "claude-opus-5-5", U(5, 5)) .replace('"timestamp"', '"noise": 1, "timestamp"'),
    "not json at all",
    asst("m5", NOW - 40 * 86400, "sidOld", "claude-opus-5-5", U(1, 1)),          # older than the 8 days kept
    '{"type": "user", "x": 1}',
]
(tdir / "projA" / "sidA.jsonl").write_text("\n".join(lines_a) + "\n")
lines_b = [asst("m1", NOW - 3 * H, "sidB", "claude-haiku-5-5", U(1, 1)),         # message id m1 is already sidA's: not counted again
           asst("m6", NOW - 3 * H, "sidB", "claude-opus-5-5", U(1000, 2000, 0, 50000), cwd="/home/user/Code/gamma", tools=[("Bash", {"command": "ls $HOME/Code/gamma/plan"})])]
(tdir / "projB" / "sidB.jsonl").write_text("\n".join(lines_b) + "\n")
(tdir / "projB" / "sidB" / "subagents" / "agent-1.jsonl").write_text(asst("m7", NOW - 3 * H, "sidB", "claude-opus-5-5", U(10, 20), tools=[("Bash", {"command": "cat /home/user/Code/gamma/x"})]) + "\n")
bg = tdir / "bg.jsonl"
bg.write_text(json.dumps({"type": "assistant", "sessionId": job.BG_SID, "timestamp": iso(NOW - 10 * 60),
                          "message": {"id": "bg-1", "model": "claude-haiku-5-5", "usage": U(50, 60, 70, 80)}}) + "\n")
for p in list(tdir.rglob("*.jsonl")):
    os.utime(p, (NOW - 100, NOW - 100))
(tdir / "projB" / "sidB").touch()
os.utime(tdir / "projB" / "sidB", (NOW - 100, NOW - 100))
led = job.TokenLedger(path=scratch / "ledger.json", roots=[tdir], bg_path=bg, clock=lambda: NOW)
led.refresh()
dump("ledger.json", {"msgs": led.msgs, "sess": led.sess, "files": {os.path.relpath(k, tdir): v[:2] for k, v in led.files.items()}})
led.save(NOW)
saved = json.loads((scratch / "ledger.json").read_text())
dump("ledger_saved_keys.json", {"v": saved["v"], "keys": sorted(saved)})

names = {"sidA": "Session A name", "sidB": "abcd1234", "sidX": "Titled X"}
homes = {"sidA": ["alpha"], "sidB": ["gamma", "beta"]}
bd = job.usage_breakdown(led.msgs, led.sess, plan, names, homes, now=NOW)
dump("breakdown.json", {"names": names, "homes": homes, "plan": plan, "now": NOW, "result": bd})
bd2 = job.usage_breakdown(led.msgs, led.sess, None, None, None, now=NOW)
dump("breakdown_noplan.json", {"names": None, "homes": None, "plan": None, "now": NOW, "result": bd2})
# a larger set: 9 projects x 6 sessions (the top-6, the other projects, the rest of the sessions)
msgs, sess = {}, {}
for p in range(9):
    for s in range(6):
        sid = f"s{p}_{s}"
        sess[sid] = {"ct": f"title {p} {s}" if s % 2 else None, "cwd": f"/home/user/Code/proj{p}", "p": {f"proj{p}": 1}}
        msgs[f"id{sid}"] = [NOW - 3 * H - s * 60, sid, "claude-opus-5-5" if s else "mystery-model", 1000 * (9 - p), 500 * (6 - s), 0, 0, 10000, 0]
bd3 = job.usage_breakdown(msgs, sess, plan, {}, {}, now=NOW)
dump("breakdown_big.json", {"msgs": msgs, "sess": sess, "plan": plan, "now": NOW, "result": bd3})
# project names
probe = ["alpha_main", "opt/jobs", "jobs", "zeta_g4", "some-new_project", "paper-explainer-videos", "x", "gpu-cpu_tool", "delta_audit", "Desktop/foo", "", "opt/gamma-exp", "beta_gpu", "ab_CD_e3", "pet_PDF_mri"]
dump("project_labels.json", [[n, job.project_label(n)] for n in probe])
dump("project_label_table.json", job.PROJECT_LABELS)   # Python's hand-written table: configuration in Rust (`[project_labels]`), so the test skips the names it holds
texts = ["cat /home/user/Code/alpha/src/main.rs", "cd ~/Code/beta && ls ~/opt/jobs/x", "C:\\Users\\user\\Code\\gamma\\a.txt /mnt/c/Users/user/Desktop/dd/x",
         "/home/user/Code/alpha/correspondence.md", "vim /home/user/Code/alpha/plan/x.md ~/Code/zed/src", "echo $HOME/Code/delta/f and ${HOME}/Code/eps/g",
         "no path here", "/home/user/Code/a.b./x", "tmp /home/user/Code/alpha/tmp/x ~/Code/keep/y", "/home/user/Code/star*/x /home/user/Code/real/x", "~/Code/alpha/.claude/settings ~/Code/own/a"]
dump("work_projects.json", [[t, job.work_projects(t)] for t in texts])

# ---- homes: correspondence.md headings owned by sessions
doc_cases = ["# A\n<!-- session: s1 -->\ntext\n## B\n<!-- session: s2-x -->\n", "<!-- session: first -->\n# H\n<!-- session:  s3  -->\n```\n# C\n<!-- session: fenced -->\n```\n",
             "## Z\n<!--session:ok_id-->\n", "# Y\n\n<!-- session: not-directly-below -->\n", "\ufeff# BOM\r\n<!-- session: bom1 -->\r\n"]
dump("doc_session_ids.json", [[t, sorted(job.doc_session_ids(t))] for t in doc_cases])

# ---- Usage.report (spend by project): buckets, time zone from TZ
u = job.Usage(path=scratch / "usage.json", clock=lambda: NOW, jobs=lambda: [])
base = (int(NOW) // 3600) * 3600
for k, (h, owner, cpu, gpu, held) in enumerate([(0, "alpha", 3600.0, 1800.0, 900.0), (0, "(outside)", 7200.0, 0.0, 0.0), (-1, "alpha", 100.0, 0.0, 0.0), (-5, "beta", 360.0, 36.0, 3600.0),
                                                 (-30, "alpha", 5.0, 5.0, 5.0), (-24 * 3, "gamma", 1.0, 0.0, 0.0), (-24 * 40, "old", 9.0, 9.0, 9.0), (-3, "zero", 0.0, 0.0, 0.0)]):
    b, c = u._cell(base + h * 3600, owner)
    c["cpu"], c["gpu"], c["gpu_held"] = cpu, gpu, held
u.d["live_since"] = NOW - 5 * 86400
dump("usage_buckets.json", u.d)
dump("usage_report.json", u.report())
dump("usage_report_7.json", u.report(days=7))
# the sampler's add(): two samples 2 s apart, a 30 s gap (not counted past MAX_DT)
clk = {"t": NOW}
u2 = job.Usage(path=scratch / "usage2.json", clock=lambda: clk["t"], jobs=lambda: [])
st = {"jobs": [{"gpu": True, "state": "running", "project": "alpha"}, {"gpu": True, "state": "queued", "project": "beta"}, {"gpu": False, "state": "running", "project": "gamma"},
               {"gpu": True, "state": "running", "project": None}]}
by = {"cpu_by": {"alpha": 2.5, "(outside)": 1.0}, "gpu_by": {"(outside)": 40.0}}
for step in (0, 2, 30, 0.5):
    clk["t"] += step
    u2.add(st, by)
dump("usage_add.json", {"d": {k: v for k, v in u2.d.items() if k in ("buckets",)}, "report": u2.report(days=3), "now": clk["t"]})
shutil.rmtree(scratch)
print("reference written to", out)
