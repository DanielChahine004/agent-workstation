#!/usr/bin/env python3
"""Generate schemas/*.schema.json, kinds.json and the table in SCHEMA.md from the definitions below.

Derived from the code of job.py and connector.py (writer functions named in each `src`), never from values in the live state.
Run: python3 build_schemas.py   (writes next to this file)
"""
import json
from pathlib import Path

HERE = Path(__file__).resolve().parent
D = "https://json-schema.org/draft/2020-12/schema"

# ---- tiny constructors
def T(t, desc=None, **kw):
    o = {"type": t}
    if desc:
        o["description"] = desc
    o.update(kw)
    return o
S = lambda d=None, **kw: T("string", d, **kw)
I = lambda d=None, **kw: T("integer", d, **kw)
N = lambda d=None, **kw: T("number", d, **kw)
B = lambda d=None, **kw: T("boolean", d, **kw)
def NULL(s):
    """s or null."""
    o = dict(s)
    o["type"] = [s["type"], "null"] if isinstance(s["type"], str) else s["type"] + ["null"]
    return o
def A(items=None, d=None, **kw):
    o = {"type": "array"}
    if d:
        o["description"] = d
    if items is not None:
        o["items"] = items
    o.update(kw)
    return o
def O(props=None, req=(), d=None, extra=True, vals=None, **kw):
    """Object. `vals`: schema of every value of a map (no fixed keys). extra=False forbids unknown keys."""
    o = {"type": "object"}
    if d:
        o["description"] = d
    if props:
        o["properties"] = props
    if req:
        o["required"] = list(req)
    if vals is not None:
        o["additionalProperties"] = vals
    elif not extra:
        o["additionalProperties"] = False
    o.update(kw)
    return o
ANY = {}

SCHEMAS, KINDS = {}, []

def kind(name, pattern, fmt, writer, reader, schema, doc, dir_="", status="live", optional=None, mode=None):
    """pattern: path under STATE (glob). fmt: json | jsonl | text | lock | sqlite | binary | tsv."""
    KINDS.append({"kind": name, "pattern": pattern, "format": fmt, "status": status, "writer": writer, "reader": reader,
                  "schema": f"schemas/{name}.schema.json" if schema is not None else None, "about": doc, "mode": mode})
    if schema is not None:
        s = {"$schema": D, "$id": f"{name}.schema.json", "title": name, "description": doc}
        s.update(schema)
        SCHEMAS[name] = s

JOB_STATES = ["held", "starting", "waiting", "queued", "running", "paused", "done", "check-no", "badsetup", "failed", "stopped", "lost", "skipped", "cancelled"]

# =====================================================================  jobs
kind("job-record", "jobs/<id>.json", "json", "job.py _write (via update/cmd_run/launch/_exec); atomic replace of <id>.json.<pid>.tmp, under DB_LOCK",
     "job.py all_jobs/load, Sampler, dashboard, `job ls|wait|logs|stop...`",
     O({
         "id": S("<MMDD-HHMMSS-xxxx>, equals the file stem", pattern=r"^\d{4}-\d{6}-[0-9a-f]{4}$"),
         "name": S("short name; job_name(cmd) unless --name"), "name_set": B("true when --name was given (absent on old records)"),
         "project": S("project label (cwd folder under ~/Code)"), "by": S("--by text"),
         "session": NULL(S("CLAUDE_CODE_SESSION_ID at submit")), "why": S("--why text"),
         "eta": NULL(S("--eta text, e.g. 40m")), "cmd": S("the command line as one string"), "cwd": S("working directory"),
         "gpu": B(), "threads": I("$JOB_THREADS given to the job"), "mem_limit": NULL(S("--mem, e.g. 8G; MemoryMax of the unit")),
         "nice": I(), "after": A(S(), "ids this job waits for (absent on one old record)"),
         "state": S("one of the enum", enum=JOB_STATES), "submitted": N("unix time"), "log": S("path of logs/<id>.log"),
         "slice": S("systemd slice name"), "out": S("--out path"), "force_mem": B(), "check": B("--check"),
         "review": {"type": ["object", "string"], "description": "what the 2-hour gate checked (--review AGENT_ID); older records hold the file's path",
                    "properties": {"agent": S("reviewing agent or session id"), "began": N("unix time of its first entry"), "ended": N("unix time of its final report"), "script": S("the run's script"), "name": S("its path from the project folder"),
                                   "files": A(S(), "the project's files the command names"), "report": S("the final report, at most 20000 characters"),
                                   "truncated": B("the report was cut")}},
         "long_unreviewed": N("unix time the job was found over 2 h with no review"), "long_unreviewed_untold": S("why its session was not told"),
         "review_gate": B("registered by a binary that checks reviews"), "disk": I("--disk, bytes"), "needs_ok": B("held job needs the user's Start; absent for non-held"),
         "boot_id": S("machine boot id when started (absent for held)"),
         "again_of": S("id this held job was re-registered from (job again)"),
         "launched": N("unix time the unit was started"), "start_by": S("who started a held job"),
         "auto_started": B("started by the idle runner"), "started": NULL(N("unix time the command began")),
         "ended": NULL(N("unix time")), "exit": I("exit code; -9 = killed/refused"), "cpu_sec": N(), "mem_peak": I("bytes; the cgroup's memory.peak, page cache included"),
         "held_peak": I("bytes; the most anon + shmem the memory guard sampled"), "mem_reserve_why": S("what history sized the job at, and why"),
         "mem_need": I("bytes it may come to hold, for the memory guard: --mem, else the older estimate"),
         "mem_reserve": I("bytes admission counts a just-started job at"), "cgroup": NULL(S()), "unit_pid": NULL(I()),
         "queued_at": NULL(N("GPU queue entry time")), "gpu_wait": NULL(S("why the GPU job still waits")),
         "paused_sec": I("seconds spent paused"), "paused_at": N(), "paused_from": ANY, "auto_paused": O(d="memory-guard freeze: {t, reason, slice_bytes}"),
         "auto_resumed": O(d="{t, after}"), "note": NULL(S("end note")), "reason": NULL(S("one-line failure reason, <=160 chars")),
         "hint": NULL(S("advice shown with reason")), "blocked": NULL(S("why a held job cannot start")),
         "stopped_by": S("who stopped it"), "no_progress_noted": N("time the no-PROGRESS notice was added"),
         "oversub_noted": B(), "stalled": B("running job may be stuck; dropped when state != running"),
         "snooze_until": N(), "mem_wait": ANY,
         "after_wait": S("what a live --after job waits for; dropped when the wait ends"),
         "commit": NULL(S("full hash of HEAD of cwd's repository as the command starts (at registration before that); an --on job's pinned `code`; null without one")),
         "dirty": NULL(B("tracked files differed from HEAD, staged or not (untracked files do not count); null when git could not say; absent without a commit")),
         "commit_why": S("why `commit` or `dirty` is null, or why they were not read as the command started"),
         "commit_read": S("`commit` and `dirty` are those read at registration: the start read failed", enum=["registration"]),
         "commit_submitted": NULL(S("`commit` at registration, when it or `dirty` had changed by the start")),
         "dirty_submitted": NULL(B("`dirty` at registration, beside commit_submitted")),
     }, req=("id", "name", "project", "by", "why", "cmd", "cwd", "gpu", "threads", "nice", "state", "submitted", "log", "slice"),
       d="One job. Keys beyond these may be present (additionalProperties open); keys listed are those job.py writes."),
     "One record per job; the single source of the job table.", "jobs")

kind("job-env", "env/<id>.json", "json", "job.py write_env at submit (scrub_env for held jobs); deleted after the run starts",
     "job.py _exec (applies it to the command's environment)",
     O(vals=S(), d="Environment of the command: variable name -> string. Contents are the submitting shell's environment and may hold secrets; never copy values."),
     "Environment passed to a job's command.", mode="0600")
kind("job-log", "logs/<id>.log", "text", "the job's command (stdout+stderr, appended by the unit)", "job.py logs/PROGRESS parser, dashboard", None,
     "Raw output. Lines `PROGRESS i/N label` are parsed for the progress bar; `VALUE x` lines for project metrics.")
kind("job-progress", "progress/<id>.json", "json", "job.py Sampler._steps", "job.py Sampler (rate/ETA)",
     A(A(N(), minItems=2, maxItems=3), d="[[unix time, fraction 0..1, done count or null], ...]; a step is appended when progress changes while running"),
     "Progress step history of one job.")
kind("db-lock", "db.lock", "lock", "job.py _Lock (open 'w', flock LOCK_EX)", "same", None, "Empty; the flock serialises read-modify-write of job records.")
kind("gpu-lock", "gpu.lock", "lock", "job.py _exec (open 'w', flock; held for the GPU job's life)", "same", None, "Empty; one holder = the single GPU is taken.")
kind("pyhook", "pyhook/sitecustomize.py", "text", "job _exec (Rust runner: embedded copy, written when missing or different; Python's copy lives beside job.py)",
     "every Python started inside a job (its folder is first on PYTHONPATH)", None,
     "Gives each multiprocessing worker JOB_POOL_THREADS threads instead of the job's thread count. Only the Rust workstation writes it under STATE.")

# =====================================================================  agents / sessions
GONE_REC = O({"id": S(), "name": S(), "status": S(), "status_t": N("required: records without it are dropped on load"), "status_since": I(),
              "cwd": S(), "host": S(), "entrypoint": S(), "pid": NULL(I()), "started": I(), "model": NULL(S()), "ctx": NULL(I()), "ctx_limit": NULL(I()),
              "activity": NULL(O()), "jobs": A(), "summary": S(), "closed": B()}, req=("status_t",),
             d="Last known session record (the shape of Sampler.status()['agents'][i]); many more optional keys exist.")
kind("agents-gone", "agents_gone.json", "json", "job.py Agents._save_gone (tmp + replace)", "job.py Agents.load_gone",
     O(vals=GONE_REC, d="session id -> its last record, kept as idle for GONE_KEEP_S"), "Sessions whose process ended.")
kind("agents-replaced", "agents_replaced.json", "json", "job.py Agents._save_repl (merge under agents_replaced.lock, atomic)", "job.py Agents._read_repl",
     O(vals=S(), d="old session id -> id that replaced it (/clear), oldest first, at most REPL_MAX entries"), "Replaced session ids.")
kind("agents-replaced-lock", "agents_replaced.lock", "lock", "job.py Agents._save_repl (open 'a', flock)", "same", None, "Empty lock file.")
kind("job-owners", "job-owners.json", "json", "job.py Agents (by_path)", "job.py Agents.load_owners",
     O(vals=O(vals=A(S(), d="job ids"), d="session id -> job ids"), d="by-label (the 'by' text) -> {session id -> [job ids]}"), "Which session submitted which job, per --by label.")
kind("auto-held", "auto_held.json", "json", "job.py auto-held switch (job auto-held on|off)", "job.py idle runner",
     O({"on": B(), "by": S(), "t": N("unix time")}, req=("on",), d="Absent = off."), "Switch for starting held jobs by themselves.")
kind("timers", "timers.json", "json", "Rust job serve timers (web/timers.rs; seeded by hand from systemctl list-timers at the switch)", "Rust job serve timers",
     O(vals=O({"last": N("unix time the timer last ran, or was first seen"), "failed": N("unix time of the last failed run"), "error": S("why it failed")}, req=("last",),
              d="{last, [failed, error]}"), d="timer name -> when it last ran"), "When each in-server timer (nightly backup, later the upstream poll and the away nudge) last ran.")
kind("nudge", "nudge.json", "json", "job.py nudge (_nudge_atomic)", "job.py dashboard",
     O({"id": S(), "epoch": I(), "idle": A(S()), "targets": A(A(S())), "ids": O(vals=S(), d="title -> session id"), "auto": B(), "parked": A(),
        "houses": A(), "away_mode": B(), "state": S("sending|working|done|..."), "nudged": A(S()), "failed": A(O(vals=S())),
        "done_t": N(), "message": S(), "edited": S()}, req=("id", "state")), "The last Nudge request.")
kind("nudge-park", "nudge-park.json", "json", "job.py _park_write", "job.py _park_read",
     O({"watch": O(vals=O({"t": N()}, req=("t",), d="{t, title, auto, wait}")), "parked": O(vals=O({"t": N()}, req=("t",), d="{t, why, title, wait, last_t}")),
        "house": O(vals=N(), d="session id -> time of last housekeeping nudge"), "last_auto": NULL(N()), "last_manual": NULL(N())}),
     "Sessions parked after a nudge changed nothing.")
kind("nudge-send-lock", "nudge-send.lock", "lock", "job.py nudge_send (open 'w', flock)", "same", None, "Empty lock file.")
kind("delivery-runs", "delivery_runs.json", "json", "job.py (voice/headless delivery runs)", "job.py",
     A(S(), d="ids of the headless delivery runs the Claude app lists as sessions"), "Delivery run ids.")
kind("waiting-done", "waiting_done.json", "json", "job.py (Done tap)", "job.py waiting_done_key, DocTrack",
     O({"ids": A(S(), d="'waiting on you' item ids ticked Done, oldest first")}, req=("ids",)), "Done taps.")

# =====================================================================  documents / chat
kind("doc-track", "doc_track.json", "json", "job.py DocTrack (atomic)", "job.py DocTrack.__init__ (entries without dict secs and seen are dropped)",
     O(vals=O({"secs": O(vals=O({"h": S("heading text"), "t": N("last change"), "hn": S(), "tt": N(), "g": N("time the section vanished")}),
                         d="section key -> {h,t,hn,tt,g?}"),
               "seen": O(vals=A(S()), d="section key -> body lines last shown"), "wait": O(vals=NULL(N()), d="waiting-item id -> first seen time")},
              req=("secs", "seen")), d="project name -> record"), "Per-project change tracking of correspondence.md sections.")
kind("chat", "chat.jsonl", "jsonl", "job.py Chat (append; rewritten when over CHAT_KEEP: 7 days / 500)", "job.py Chat",
     O({"id": S(), "seq": I("a changed message is appended again with a higher seq"), "t": N(), "t0": N("first time, bursts merged"), "project": S(), "sid": S(),
        "who": S(), "kind": S(), "text": S(), "outcome": S(), "fail": B(), "n": I(), "key": S()},
       req=("id", "t", "project", "text"), d="One line = one message."), "Per-project change messages (/api/chat).")
kind("chat-facts", "chat_facts.json", "json", "job.py Chat.fpath", "job.py Chat",
     O({"floor": N(), "projects": O(vals=O({"heads": O(), "wait": A()}, d="what the last look at the project saw"))}, req=("projects",)),
     "Last-seen facts for Chat.step.")
kind("analytics-history", "analytics/history.jsonl", "jsonl", "tools/analytics.py (daily; not job.py)", "job.py ANALYTICS_FILE readers",
     O({"date": S("YYYY-MM-DD"), "measure": S(), "value": NULL(N("None when status is unverified")), "whole": NULL(N()), "status": S("ok|unverified"), "why": S(), "parts": O(), "partial": B(), "counted_from": S(),
        "unparsable_lines": I()}, req=("date", "measure")), "Daily measure history.")
kind("analytics-handoff-scores", "analytics/handoff_scores.tsv", "tsv", "tools (not job.py/connector.py)", "tools", None,
     "Tab-separated, header `date project right part total`.", status="outside-scope")

# =====================================================================  usage / tokens / plan
kind("usage", "usage.json", "json", "job.py Usage (every SAVE_EVERY=60 s; buckets older than 40 days dropped)", "job.py Usage",
     O({"buckets": O(vals=O({"by": O(vals=O({"cpu": N("core-seconds"), "gpu": N("GPU busy-seconds"), "gpu_held": N("seconds a managed job held the GPU")}), d="owner -> sums"),
                             "est": I("1 = estimated from job records before live sampling")}, req=("by",)), d="key = unix hour start, as decimal string"),
        "live_since": N(), "backfilled": B()}, req=("buckets",)), "Machine use per hour per owner.")
kind("token-ledger", "token_ledger.json", "json", "job.py TokenLedger (at most every TOKEN_SAVE_S=300 s)", "job.py TokenLedger",
     O({"v": I(), "files": O(vals=A(I(), minItems=3, maxItems=3, d="[bytes read up to, file size, mtime_ns]"), d="path -> read position"),
        "msgs": O(vals=A(ANY, d="[t, session id, model, input, output, cache write 5m, cache write 1h, cache read, fast]"), d="message id -> record"),
        "sess": O(vals=O({"ct": S("custom title"), "an": S("agent name"), "t": N(), "cwd": S(), "p": O(vals=I())}), d="session id -> summary")}, req=("v",)),
     "Token-use ledger over transcripts (8 days).")
kind("tokenlog", "tokenlog/calls-<YYYYMMDD>-W<nn>.sqlite", "sqlite", "tools/tokenlog.py (standing log; not job.py)", "job.py _tokenlog() (read-only)", None,
     "One SQLite file per week. Table `calls`: msg_id TEXT PRIMARY KEY, t REAL, ts TEXT, sid TEXT, model TEXT, proc TEXT, task TEXT, how TEXT, proj TEXT, "
     "sub INTEGER, agent_type TEXT, turn TEXT, trig TEXT, inp INTEGER, out INTEGER, cw INTEGER, cr INTEGER, w REAL, ctx INTEGER, src TEXT; indexes calls_t(t), calls_src(src).")
kind("tokenlog-state", "tokenlog/state.json", "json", "tools/tokenlog.py (standing log; not job.py)", "tools/tokenlog.py", O({"files": O(), "agent_calls": O(), "titles": O(), "cwds": O(), "wf_names": O()}),
     "Read positions and titles of the standing token log.", status="outside-scope")
kind("refusals", "refusals.jsonl", "jsonl", "live job.py after Python main 5223754 (uncommitted work in ~/opt/jobs when 6b was done): one line per refused `job run`", "that code", None,
     "Refused runs {t, how, project, id, why}.", status="outside-scope")
kind("mem-log", "mem_log.jsonl", "jsonl", "src/run/memlog.rs (Rust only): one line per admission decision and per memory kill", "`job mem-log`", None,
     "Sizes, job ids and times {kind, t, id, ...}; 30 days, 5 MB.", status="outside-scope")
kind("mem-log-lock", "mem_log.lock", "lock", "src/run/memlog.rs (flock)", "same", None, "Empty lock file.", status="outside-scope")
kind("mem-series", "memseries/<id>.jsonl", "jsonl", "src/run/memlog.rs, from the memory guard's reading", "a replay of admission rules", None,
     "Held memory of one job over time: {gap_s}, then one [t, bytes] a line.", status="outside-scope")
kind("cluster-live", "cluster_live.json", "json", "tools/cluster_status.py (the cluster status page)", "that page", None, "Live samples for the cluster status page.", status="outside-scope")
kind("doc-views", "doc_views/*", "binary", "tools/cluster_status.py via job.note_doc_view (pictures and pages the page shows)", "that page", None, "Rendered views of project documents.", status="outside-scope")
kind("reviewer-seen", ".reviewer_seen", "text", "a review tool outside job.py/connector.py (one job id per line)", "that tool", None, "Job ids already shown to a reviewer.", status="outside-scope")
kind("plan-usage", "plan_usage.json", "json", "job.py plan-usage reader (/usage)", "job.py plan_windows/plan_pace",
     O({"t": N(), "five_hour": NULL(O({"pct": N(), "resets": N()})), "week": NULL(O({"pct": N(), "resets": N()})), "error": NULL(S()), "attempt": N(), "stop": ANY}, req=("t",)),
     "Latest plan reading.")
kind("plan-usage-history", "plan_usage_history.json", "json", "job.py (PLAN_HIST_S = 8 days)", "job.py plan_pace",
     A(A(NULL(N()), minItems=5, maxItems=5), d="[t, 5h pct, 5h reset, week pct, week reset]"), "Plan readings.")
kind("du", "du.json", "json", "job.py _du_scan (tmp + replace)", "job.py du_info",
     O({"t": N(), "took": I(), "entries": A(A(ANY, minItems=2, maxItems=2), d="[path, bytes]; only >= 256 MiB or '/'"), "unreadable": I()}, req=("t", "entries")), "WSL folder-size scan.")
kind("windu", "windu-<drive letter>.json", "json", "job.py (Windows folder scan via python.exe)", "job.py windu_load/windu_status",
     O({"tree": O({"n": S("name"), "s": I("bytes"), "c": A(O(), d="children, same shape"), "o": I("bytes not in children")}, req=("n", "s")),
        "files": I(), "unreadable": I(), "hardlinked": I(), "took": N(), "cpu": N(), "t": N()}, req=("tree", "t")), "Windows drive size scan.")

# =====================================================================  GitHub / upstream / approvals
PR_ROW = O({"repo": S(), "repo_label": S(), "number": I(), "title": S(), "url": S(), "draft": B(), "updated": I(), "status": S(), "rank": I(),
            "reason": S("review_requested|ci_failing|ci_running|comments|waiting|merged|closed"), "ci": NULL(S()), "files": I(), "added": I(), "removed": I(),
            "ci_pass": NULL(I()), "ci_fail": NULL(I()), "ci_total": NULL(I()), "threads_open": NULL(I()), "stamp": S(), "by": S()},
           req=("repo", "number", "reason"))
kind("github", "github.json", "json", "job.py GitHub poller (GH_POLL_S=180)", "job.py /api/github",
     O({"checked": I(), "ok_at": I(), "error": NULL(S()), "login": S(), "needs": A(PR_ROW), "waiting": A(PR_ROW), "recent": A(PR_ROW), "ci": A(O()),
        "counts": O({"needs": I(), "open": O(vals=I())})}), "Pull requests and CI.")
kind("pr-views", "pr_views.json", "json", "job.py PR views cache (views_path)", "job.py",
     O(vals=O({"title": S(), "state": S(), "draft": B(), "stamp": S(), "t": I(), "added": I(), "removed": I(), "files_total": I(), "files": A(O({"path": S(), "add": I(), "rem": I(), "status": S(), "hunks": I()})),
               "revs": A(), "pushes_cut": B(), "commits_total": I(), "marks": A(), "no_ci": B(), "head_t": I(), "threads": I(), "open_threads": I(), "pending": ANY, "asked": S()}),
       d="'owner/repo#N' -> picture of the pull request"), "Cached pull-request pictures.")
kind("pr-seen", "pr_seen.json", "json", "job.py (Seen tap)", "job.py", O(vals=N(), d="'owner/repo#N' -> time of the Seen tap"), "PR Seen taps.")
kind("upstream-watch", "upstream_watch.json", "json", "job.py upstream_update (flock on upstream_watch.json.lock, atomic, only when changed)", "job.py upstream_read",
     O({"last": O({"t": I(), "ok": B(), "errors": A(), "watched": I()}),
        "items": O(vals=O({"state": S(), "decision": NULL(S()), "ci": NULL(S()), "seen": A(S()), "changeddate": S(), "status": S(), "resolution": S(), "comments": A()}), d="watch key -> snapshot (GitHub or Bugzilla)"),
        "news": A(O({"id": S(), "t": I(), "kind": S(), "source": S(), "text": S(), "url": S(), "slugs": A(S()), "read": B()}, req=("id", "t", "text")), d="at most UPSTREAM_NEWS_MAX=200"),
        "bz": O({"t": I(), "errors": A()})}), "Upstream watcher state. Never committed.")
kind("upstream-watch-lock", "upstream_watch.json.lock", "lock", "job.py upstream_update (open 'w', flock)", "same", None, "Empty lock file.")
kind("upstream-wake", "upstream_wake.json", "json", "by hand / dashboard", "job.py upstream_wake_config",
     O({"on": B(), "session": S()}, d="Absent = off, to UPSTREAM_WAKE_SESSION."), "Switch: may a poll with news wake a session.")
kind("session-go", "session_go.json", "json", "job.py sg_propose / sg_go / sg_dismiss / sg_watch (_atomic_json under session_go.lock)", "job.py sg_records, GET /api/session-go",
     A(O({"id": S("8 hex digits", pattern="^[0-9a-f]{8}$"), "title": S(), "place": S("wsl|windows"), "dir": S(), "model": S(), "mode": S("auto|default|acceptEdits|plan"), "why": S(), "by": S(),
          "prompt": S(), "created": N(), "status": S("ready|starting|started|failed|dismissed|needs_desk"), "link": S(), "note": S(), "error": S(),
          "claimed_t": N(), "started_t": N(), "done_t": N(), "blank": B()},
         req=("id", "title", "place", "dir", "model", "mode", "prompt", "created", "status")),
       d="Records are dropped 24 h after they end; a record stuck in starting for 5 min is failed."), "The Go card: sessions an agent prepared, started by the user's tap.")
kind("session-go-lock", "session_go.lock", "lock", "job.py _sg_lock (open 'w', flock)", "same", None, "Empty lock file.")
kind("ci-triage", "ci_triage.json", "json", "ci_triage.py CiTriage._update (flock on ci_triage.json.lock, atomic)", "ci_triage.py CiTriage.records",
     O({"jobs": O(vals=O({"cls": S(), "line": S(), "name": S(), "url": S(), "status": S("unsent|sent|sending|skip"), "tries": I()}, req=("cls", "status", "tries")),
                 d="'owner/repo#N@sha:jobid' -> one failed CI job and whether the PR manager was told")}, req=("jobs",)),
     "Failed CI jobs of upstream pull requests, classed, and whether each was sent.")
kind("ci-triage-lock", "ci_triage.json.lock", "lock", "ci_triage.py CiTriage._update (open 'w', flock)", "same", None, "Empty lock file.")
kind("approval-record", "approvals/<id>.json", "json", "job.py approval decisions (dashboard record; same bytes as the <id>.decisions.json beside the packet)", "job.py approvals receipt/decisions",
     O({"id": S(), "t": N(), "by": S(), "packet_sha256": S(), "sends": I(),
        "rows": A(O({"id": S(), "verdict": S(), "text": NULL(S()), "n": NULL(I()), "edited": B(), "text_sha256": NULL(S()), "packet_sha256": S(), "draft_sha256": S(),
                     "at_state": S(), "at_note": S(), "row_sha": S(), "kind": S(), "where": S(), "head": NULL(S()), "t": N(), "send": I()}, req=("id", "verdict")))},
       req=("id", "rows")), "The user's decisions on a packet's rows.", mode="0600")
kind("approval-work", "approvals/<id>.work.json", "json", "job.py approval_work_update (flock on approvals/.<id>.work.lock, atomic, mode 600)", "job.py approval_work_read",
     O({"rows": O(vals=O({"versions": A(O({"n": I(), "by": S(), "t": N(), "text": S()})), "notes": A(O()), "seen_n": I(), "seen_notes": I(), "told_n": I(),
                          "told_notes_you": I(), "mgr_n": I(), "mgr_notes": I(), "packet_text": S()}), d="row id -> workspace")}, req=("rows",)),
     "Draft versions and notes per row.", mode="0600")
kind("approval-work-lock", "approvals/.<id>.work.lock", "lock", "job.py approval_work_update (open 'w', flock)", "same", None, "Empty lock file.")

# =====================================================================  projects / push / misc
kind("project-results", "projects/<name>.json", "json", "job.py Projects._save (atomic; name sanitised to [A-Za-z0-9._-])", "job.py Projects",
     O({"results": O(vals=O({"h": S(), "status": S("met|failing|no_data|error|..."), "value": NULL(S()), "note": S(), "t": N()}), d="item id -> last result"),
        "base": O({"head": NULL(S()), "files": O(vals=N()), "job_t": N()})}, req=("results", "base")), "Project metric results.")
kind("webpush-subs", "webpush/subs.json", "json", "job.py PushStore (atomic)", "job.py PushStore",
     A(O({"endpoint": S(), "keys": O({"p256dh": S(), "auth": S()}), "created": I(), "label": S(), "kinds": A(S()), "snooze_until": N(), "kinds_v": I()}, req=("endpoint", "keys")), d="push subscriptions"),
     "Phone push subscriptions (private).", mode="0600")
kind("webpush-vapid", "webpush/vapid.json", "json", "job.py (first start)", "job.py", O({"private": S(), "public": S(), "created": I()}, req=("private", "public")),
     "Web Push VAPID key pair (secret).", mode="0600")
kind("webpush-icons", "webpush/*.png", "binary", "by hand / install", "job.py serves them", None, "Icon files: badge.png, icon-192.png, icon-512.png, icon-maskable-512.png.")
kind("app-preview", "app-previews/<slug>.jpg", "binary", "tools (apps preview scaler)", "job.py /api/app-preview/<slug>", None, "JPEG preview per app in apps.json.")
kind("voice", "voice.json", "json", "by hand at go-live", "job.py voice status", O({"url": S("https URL of the voice server")}, req=("url",)), "Voice server address.")
kind("watchdog", "watchdog.json", "json", "job.py watchdog_run", "job.py watchdog_run", O(vals=N(), d="problem key -> time first seen; empty when none"), "Problems already pushed.")
kind("watchdog-log", "watchdog.log", "text", "job.py watchdog_run (append)", "humans",
     None, "Lines: `YYYY-MM-DD HH:MM PROBLEM <key>: <message> (pushed to N devices)` or `... OK again <key>`.")

# =====================================================================  connector (state/connector/)
CD = "connector/"
kind("connector-clients", CD + "clients.json", "json", "connector.py Store.write (atomic, 0600, under connector/.lock)", "connector.py",
     O(vals=O({"client_name": S(), "redirect_uris": A(S()), "t_created": N(), "last_used": NULL(N())}, req=("client_name", "redirect_uris")), d="client id -> record"),
     "OAuth clients registered by dynamic registration.", mode="0600")
kind("connector-pending", CD + "pending.json", "json", "connector.py authorize / job.py dash_*", "connector.py wait, dash_check",
     O({"req_id": S(), "client_id": S(), "bind_hash": S(), "client_name": S(), "redirect_host": S(), "match_code": S("4 letters"), "t_created": N(), "t_expires": N(),
        "redirect_uri": S(), "state": NULL(S()), "code_challenge": S(), "resource": S()}, req=("req_id", "client_id", "t_expires")),
     "The one sign-in waiting for approval; absent when none.", mode="0600")
kind("connector-decision", CD + "decision.json", "json", "connector.py dash_decide", "connector.py wait",
     O({"req_id": S(), "decision": S(enum=["approve"]), "t": N(), "client_id": S()}, req=("req_id", "decision")), "The dashboard's Approve for a pending request (Refuse deletes pending instead).", mode="0600")
kind("connector-codes", CD + "codes.json", "json", "connector.py wait / token", "connector.py token",
     O(vals=O({"client_id": S(), "redirect_uri": S(), "code_challenge": S(), "resource": S(), "exp": N(), "approved_t": NULL(N()), "used": B()}, req=("client_id", "exp")), d="sha256(code) hex -> record"),
     "Authorization codes (hashed).", mode="0600")
kind("connector-tokens", CD + "tokens.json", "json", "connector.py issue (atomic)", "connector.py auth check",
     O({"client_id": S(), "access_sha256": S(), "access_exp": N(), "refresh_sha256": S(), "refresh_exp": N(), "approved_t": NULL(N()), "resource": S(), "code_sha256": S(),
        "client_name": NULL(S()), "dead_refresh": A(S(), d="at most 50"), "last_call_t": NULL(N()), "prev_refresh_sha256": S(), "rotated_t": N()},
       req=("client_id", "access_sha256", "access_exp", "refresh_sha256", "refresh_exp")), "The current token pair (hashes only); at most one.", mode="0600")
kind("connector-act", CD + "act.json", "json", "job.py (Voice may act switch)", "connector.py", O({"on": B(), "by": S(), "t": N()}, req=("on",)), "Switch: may voice send messages. Absent = on.")
kind("connector-deliver", CD + "deliver.json", "json", "job.py at start (secret)", "connector.py deliver_via_dashboard/reply_via_dashboard/file_via_dashboard", O({"secret": S()}, req=("secret",)), "Shared secret for connector -> dashboard calls.", mode="0600")
kind("connector-public", CD + "public.json", "json", "connector.py at start", "job.py dash_status", O({"base": S("public base URL")}, req=("base",)), "Public base of the connector.")
kind("connector-deliveries", CD + "deliveries.json", "json", "connector.py (DELIVERIES_KEEP: 24 h, 50)", "connector.py reply tool",
     O({"items": A(O({"id": S(), "sid": S(), "name": S(), "t": N(), "text": S()}, req=("id", "sid", "t")))}, req=("items",)), "Messages delivered through message_session.")
kind("connector-lastfile", CD + "lastfile.json", "json", "connector.py (file fetch)", "job.py Map card", O({"path": S("<=300 chars"), "size": I(), "t": N()}, req=("path", "size", "t")), "Last file a voice chat fetched. Absent until one is fetched.")
kind("connector-log", CD + "log.jsonl", "jsonl", "connector.py Connector.log (append, 0600; rotated to log.jsonl.1 above LOG_MAX=5 MiB)", "job.py Map card",
     O({"t": N(), "endpoint": S(), "method": NULL(S()), "tool": NULL(S()), "status": I(), "outcome": S(), "ms": N(), "bytes_out": I(), "client": NULL(S("first 8 chars of client id")),
        "session": NULL(S()), "path": S(), "size": I()}, req=("t", "endpoint", "status")), "One line per connector request. Rotated copy log.jsonl.1 has the same shape.")
kind("connector-lock", CD + ".lock", "lock", "connector.py Store.lock (flock; shared with the dashboard)", "same", None, "Empty lock file (mode 0600).")

# =====================================================================  voice delivery guard (job.py voice_guard_dir/voice_guard_check <-> voice_guard.py)
VG = "voice_guard/<delivery>/"   # one folder per voice delivery (mode 0700, from tempfile.mkdtemp), removed after the run
kind("voice-guard-expected", VG + "expected.json", "json", "job.py voice_guard_dir (O_EXCL, mode 0600, before the run starts)", "voice_guard.py decide (PreToolUse hook)",
     O({"to": S("the one approved recipient title"), "message": S("the one approved text, compared byte for byte")}, req=("to", "message"), extra=False),
     "The one SendMessage call a voice delivery run may make. Exactly these two keys.", mode="0600")
kind("voice-guard-allowed", VG + "allowed", "text", "voice_guard.py decide (O_EXCL create, mode 0600, on the first allowed SendMessage)", "job.py voice_guard_check (existence only)", None,
     "Empty marker: the approved send was allowed. Absent = no approved send. Content is never read.", mode="0600")
kind("voice-guard-denied", VG + "denied.jsonl", "jsonl", "voice_guard.py main (append, mode 0600, one line per denied call)", "job.py voice_guard_check (a bad line reads as {})",
     O({"tool": NULL(S("tool_name of the denied call; null if the call was not a JSON object")), "why": S("denial reason"),
        "kind": S("shape = SendMessage with wrong fields (nothing sent, run may retry); altered = any other denial (titles with no allowed send marked failed)", enum=["shape", "altered"])},
       req=("tool", "why", "kind"), extra=False), "One line per denied tool call. Absent = no denial.", mode="0600")

# =====================================================================  legacy / scratch
kind("legacy-bookings", "bookings.json | bookings-applied.json | bookings.lock", "json", "none in current code", "none", None,
     "Old memory-booking files; present in the live state, never read or written by job.py/connector.py. A rebuild must tolerate and ignore them.", status="legacy")
kind("legacy-goals", "goals.json | goals.json.before-tasks | plans.json.before-correspondence | questions.json.*", "json", "none in current code", "none", None,
     "Old goals/plans/questions stores and their backups. Ignore.", status="legacy")
kind("scratch", "*.bak-* | *.tmp | webpush/old/* | upwatch_commit_msg.txt | connector.env ", "text",
     "backups by hand; *.tmp = atomic-write temps", "none", None,
     "Not state: backups, atomic-write temporaries and per-run scratch. A rebuild must not require them and must tolerate their presence (the validator skips them).", status="scratch")


HEAD = """# State-file schema of the Python workstation (frozen reference)

What `job.py` and `connector.py` read or write under `STATE` (`$JOBS_STATE`, default `<install>/state`). Derived from the code (writer and reader named per kind). The live state was used only to confirm that file names exist and to check field types with `check_state.py`; no values were copied.

Files: `schemas/<kind>.schema.json` (JSON Schema 2020-12), `kinds.json` (index: pattern, format, writer, reader, status), `check_state.py` (validator, stdlib only), `build_schemas.py` (generates all of these, including this file).

## Conventions
1. **Atomic writes.** A record is written to a temp file (`<name>.<pid>[.<thread>].tmp`, or `.<name>.tmp`), then `os.replace`d. A rebuild writes the same way, so a reader never sees half a file.
2. **Locks are `flock` on empty files**: `db.lock` (job records), `gpu.lock` (the GPU), `*.lock` beside a file (its read-modify-write). A rebuild uses `flock` on the same files so Python and Rust can run side by side.
3. **Tolerant readers.** Each reader treats a missing or unparsable file as empty (job records: counted in `BAD_RECORDS`). Unknown keys are kept: schemas leave `additionalProperties` open except for maps, which have a value schema.
4. **Timestamps** are unix seconds (float). Integer seconds: `github.json`, `upstream_watch.json`. Nanoseconds: file mtimes in `token_ledger.json`.
5. **Job ids** are `MMDD-HHMMSS-xxxx` (local time, 4 hex digits). `jobs/<id>.json`, `logs/<id>.log`, `env/<id>.json`, `progress/<id>.json` share the id.
6. **Job states**: live `held starting waiting queued running paused`; ended `done failed stopped lost skipped cancelled`.
7. **Modes.** Secret-bearing files are mode 0600 (`env/*`, `connector/*`, `webpush/vapid.json`, `approvals/*`); `connector/` is 0700.
8. **Status column.** `live`: read or written by the two files. `legacy`: present in the live state, no code touches it; tolerate and ignore. `outside-scope`: written by `tools/` scripts; listed so the validator matches them. `scratch`: backups, temporaries, per-run folders.

## Not under `STATE`, so not here
Each project's `correspondence.md` and `plan/`; `apps.json`; approval packets and their `.request.json`/`.decisions.json`/`.posted.json` side files (`state/approvals/<id>.json` is the dashboard's own copy of `<id>.decisions.json`); Claude Code transcripts; `away-mode.md`; `calendar.json`.

## Kinds
"""

def table():
    esc = lambda x: str(x).replace("|", "\\|")
    out = ["| kind | path under STATE | format | status | writer | reader | schema |", "|---|---|---|---|---|---|---|"]
    for k in KINDS:
        sch = "`" + k["schema"] + "`" if k["schema"] else "none"
        out.append(f"| {k['kind']} | `{esc(k['pattern'])}` | {k['format']} | {k['status']} | {esc(k['writer'])} | {esc(k['reader'])} | {sch} |")
    out += ["", "## What each kind holds", ""]
    out += [f"- **{k['kind']}**: {k['about']}" for k in KINDS]
    return "\n".join(out) + "\n"


def main():
    (HERE / "schemas").mkdir(exist_ok=True)
    for n, s in SCHEMAS.items():
        (HERE / "schemas" / f"{n}.schema.json").write_text(json.dumps(s, indent=1, sort_keys=False) + "\n")
    (HERE / "SCHEMA.md").write_text(HEAD + table())
    (HERE / "kinds.json").write_text(json.dumps(KINDS, indent=1) + "\n")
    print(f"{len(KINDS)} kinds, {len(SCHEMAS)} schemas")


if __name__ == "__main__":
    main()
