#!/usr/bin/env python3
"""Build the SYNTHETIC fixture the HTTP capture runs the Python workstation on.

    make_fixture_state.py OUTDIR          (OUTDIR must not exist; the script makes it)

OUTDIR gets:
  home/            a fake $HOME (the capture bind-mounts it over the real home, so the server sees its usual paths): Code/alpha (correspondence.md, plan/), Code/beta (a worktree: refused), Code/inbox/
  state/           the JOBS_STATE folder: jobs/ (six records, one live), logs/, voice.json, github.json (two pull requests: one flagged for
                   a new comment, one waiting; each with a stamp and a cached picture in pr_views.json), upstream_watch.json (two unread
                   news items), connector/ (a pending request and a connection)
  aux/             files that JOB_* settings point at: ledger.py (bug ledger), approvals/, calendar.json (written at the build, two events),
                   exp_build.json, away-mode.md, apps.json, roster.md; claude_stub.sh (stands in for the Windows claude.exe:
                   `auth status` / `auth login`; the capture installs it where the server looks for claude.exe)
  env.json         the JOB_* settings the server needs ({"JOB_AWAY_FILE": "<abs path>", ...})
  manifest.json    job ids, project names, approval stem: what capture_http.py requests

Every value is made up and nothing is read from the real machine (the PNG shapes are generated here). Times are relative to the
moment of the build (the capture normalises them), except the github.json dates, which are fixed. Same OUTDIR layout every run;
only the times differ.
"""
import hashlib
import json
import os
import struct
import sys
import time
import zlib
from pathlib import Path

JOBS = {   # id -> (state, extra fields). Ids carry fixed made-up dates (month 01), so they never collide with a new job's id.
    "0101-100000-aaa1": ("done", {"exit": 0, "ended_off": -3600, "name": "fixture-done", "why": "made-up finished run", "cmd": "echo done"}),
    "0101-100100-aaa2": ("failed", {"exit": 1, "ended_off": -3000, "name": "fixture-failed", "why": "made-up failed run", "cmd": "false"}),
    "0101-100200-aaa3": ("held", {"name": "fixture-held", "why": "made-up held run", "cmd": "echo held", "after": ["0101-100100-aaa2"]}),
    "0101-100300-aaa4": ("stopped", {"ended_off": -2000, "name": "fixture-stopped", "why": "made-up stopped run", "cmd": "sleep 1"}),
    "0101-100400-aaa5": ("done", {"exit": 0, "ended_off": -1000, "name": "fixture-done-2", "why": "made-up second run", "cmd": "echo two"}),
    # a live job (waiting for a run that never ends): the status keeps it in the delta answer, which drops the finished jobs
    "0101-100500-aaa6": ("waiting", {"name": "fixture-waiting", "why": "made-up waiting run", "cmd": "echo waiting", "after": ["0101-100200-aaa3"]}),
}
SIGNIN_COOKIE = "fixture-signin-cookie"   # the cookie value of the pending connector request below
CONNECTOR_CODE = "ABCD"                    # its match code
CONNECTOR_REQ = "req-fixture-1"


AWAY_PY = '''"""Stand-in for the user's away-mode hook module: the three names job.py uses."""
import datetime
import re


class AwayFileError(Exception):
    pass


def away_return(path):
    try:
        text = open(path, encoding="utf-8").read()
    except FileNotFoundError:
        return None
    m = re.match(r"Return: (\\d{4}-\\d\\d-\\d\\d \\d\\d:\\d\\d)", text)
    if not m:
        raise AwayFileError("no Return: line in the away-mode file")
    return datetime.datetime.strptime(m.group(1), "%Y-%m-%d %H:%M")


def away_on(now, path):
    r = away_return(path)
    return r is not None and now < r
'''


STUB_SH = r'''#!/bin/sh
# Stand-in for the Windows claude.exe. `auth status` prints the sign-in state; `auth login` prints a made-up sign-in link, waits for
# one line on stdin (the code), and records the sign-in unless the code contains "fail" (then it prints an error and exits without signing in). Any other call fails.
dir=$(dirname "$0")
case "$1 $2" in
  "auth status")
    if [ -f "$dir/signed_in" ]; then echo '{"loggedIn": true}'; else echo '{"loggedIn": false}'; fi ;;
  "auth login")
    echo "Open https://claude.example.invalid/oauth/authorize?code=true&client_id=fixture to sign in"
    read code
    case "$code" in
      *fail*) echo "made-up sign-in error: the code was refused" ;;
      *) touch "$dir/signed_in" ;;
    esac ;;
  *) echo "claude stub: unsupported call" >&2; exit 2 ;;
esac
'''


def png(w=2, h=2, rgb=(200, 30, 30)):
    raw = b"".join(b"\x00" + bytes(rgb) * w for _ in range(h))
    def chunk(t, d):
        c = struct.pack(">I", len(d)) + t + d
        return c + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


def w(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def build(out):
    out = Path(out).resolve()
    if out.exists():
        sys.exit(f"make_fixture_state: {out} exists; give a new folder")
    now = time.time()
    home, state, aux = out / "home", out / "state", out / "aux"
    for d in (home / "Code" / "inbox", state / "jobs", state / "logs", state / "env", state / "connector", aux / "approvals"):
        d.mkdir(parents=True)

    # The chat shows a finished job only if it ended after "floor", which the server sets to local midnight on its first look. Fixture jobs
    # end up to an hour before the build, so a capture in the first hour after midnight (the capture runs in UTC) dropped the oldest two.
    # A floor written here (epoch second 1, before every fixture time) makes the chat the same at any time of day.
    w(state / "chat_facts.json", json.dumps({"floor": 1.0, "projects": {}}))

    # --- projects under $HOME/Code
    a = home / "Code" / "alpha"
    # a registered project (spec checklist): one metric item (read from a file, no command runs) and one manual item
    w(a / ".workstation" / "spec.toml",
      '[project]\nname = "alpha"\ntitle = "Alpha (made up)"\n\n'
      '[[item]]\nid = "widget-error"\ntitle = "Widget error below 5"\ncheck = "metric"\nfile = "plan/metric.json"\n'
      'key = ["error"]\nop = "<="\ntarget = 5\n\n'
      '[[item]]\nid = "design-ok"\ntitle = "Design approved"\ncheck = "manual"\nquestion = "Is the made-up design approved?"\n')
    w(a / "plan" / "metric.json", json.dumps({"error": 3}))
    w(a / "correspondence.md",
      "# Alpha project\n\n## Alpha session\n<!-- session: 00000000-0000-4000-8000-0000000000a1 -->\n"
      "Now: checking the made-up widget against the made-up reference; one run left.\n\n"
      "### Widget error falls with more samples\n\n![widget](plan/widget.png)\n\n"
      "widget.png: error against sample count, made-up numbers.\n\n"
      "### Waiting on you\n\n- Approve the made-up widget design.\n\n"
      "- [ ] Task one, made up.\n- [x] Task two, made up.\n  - done with a made-up note.\n")
    (a / "plan" / "widget.png").write_bytes(png())
    w(a / "plan" / "viewer.html", "<!doctype html><title>viewer</title><p>made-up viewer page</p>\n")
    w(a / "notes.txt", "made-up notes file\n")
    w(a / "data" / "table.csv", "x,y\n1,2\n3,4\n")
    b = home / "Code" / "beta"   # a worktree: `.git` is a file, so the doc routes refuse it
    w(b / ".git", "gitdir: /nonexistent/made-up\n")
    w(b / "correspondence.md", "# Beta\n")
    (home / ".claude").mkdir()

    # --- state: five job records, their logs, voice.json
    for jid, (st, x) in JOBS.items():
        rec = {"id": jid, "name": x.get("name", jid), "name_set": True, "project": "alpha", "by": "Alpha session",
               "session": "00000000-0000-4000-8000-0000000000a1", "why": x["why"], "eta": "", "cmd": x["cmd"],
               "cwd": str(Path.home() / "Code" / "alpha"),   # the path the server sees (home is bind-mounted)
               "gpu": False, "threads": 2, "mem_limit": None, "nice": 10, "after": x.get("after", []),
               "state": st, "submitted": now - 4000, "log": str(state / "logs" / f"{jid}.log"),
               "slice": "jobs-alpha.slice"}
        if st not in ("held", "waiting"):
            rec.update(started=now - 3900, mem_need=2147483648)
        if "ended_off" in x:
            rec["ended"] = now + x["ended_off"]
        if "exit" in x:
            rec["exit"] = x["exit"]
        if st == "stopped":
            rec["stopped_by"] = "the dashboard"
        w(state / "jobs" / f"{jid}.json", json.dumps(rec, indent=1))
        w(state / "logs" / f"{jid}.log", "".join(f"line {i} of made-up log {jid}\n" for i in range(1, 31)))
    w(state / "voice.json", json.dumps({"url": "https://fixture.example.ts.net:8445"}))
    # the Go card (stage 6b; Python main 5223754): two ready records, one started, one failed (kept), and two ended over 24 h ago (swept away)
    sg = lambda i, status, **x: {"id": f"a000000{i}", "title": f"Made-up session {i}", "place": "wsl", "dir": str(Path.home() / "Code" / "alpha"),
                                 "model": "claude-sonnet-5-5", "mode": "auto", "why": "made up", "by": "Alpha session", "prompt": f"Made-up prompt {i}.",
                                 "created": now - 600 - i, "status": status, "link": "", "note": "", "error": "", **x}
    w(state / "session_go.json", json.dumps([
        sg(1, "ready"), sg(2, "ready"),
        sg(3, "started", started_t=now - 300, link="https://example.invalid/made-up-session"),
        sg(4, "failed", done_t=now - 100, error="made-up start failure"),
        sg(5, "failed", done_t=now - 90000, error="made-up old failure"),
        sg(6, "dismissed", done_t=now - 95000)]))

    gh_item = lambda n, reason, status, rank: {"repo": "example/widget", "repo_label": "example/widget", "number": n, "title": f"Made-up change {n}",
                                              "url": f"https://example.invalid/example/widget/pull/{n}", "draft": False, "updated": 1767225600 + n,
                                              "status": status, "rank": rank, "reason": reason, "ci": "passing",
                                              "stamp": f"{1767225600 + n}.abc123{n}"}
    flagged = dict(gh_item(1, "comments", "1 new comment", 0), newest=1767225700)
    w(state / "github.json", json.dumps({"checked": 1767225800, "ok_at": 1767225800, "error": None, "login": "fixture-user",
                                         "needs": [flagged], "waiting": [gh_item(3, "waiting", "Waiting for review", 1)], "recent": [], "ci": [],
                                         "counts": {"needs": 1, "open": {}}}, indent=1))
    view = lambda n: {"asked": f"{1767225600 + n}.abc123{n}", "title": f"Made-up change {n}", "state": "open", "draft": False,
                      "stamp": f"{1767225600 + n}.abc123{n}", "t": 1767225800, "added": 3, "removed": 1, "files_total": 1,
                      "files": [{"path": "x.py", "add": 3, "rem": 1, "status": "modified", "hunks": 1, "ctx": ["made_up()"], "head": ["+made up"]}],
                      "revs": [{"oid": f"abc123{n}", "t": 1767225700, "ci": None, "subjects": ["made-up change"], "merge": False, "nfiles": 1, "add": 3, "rem": 1, "bad": None}], "pushes_cut": False, "commits_total": 1,
                      "marks": [], "no_ci": False, "head_t": 1767225700, "threads": 0, "open_threads": 0, "pending": None}
    w(state / "pr_views.json", json.dumps({"example/widget#1": view(1), "example/widget#3": view(3)}, indent=1))
    news = lambda i, text: {"id": i, "t": int(now) - 600, "source": "made-up tracker", "text": text, "url": "https://example.invalid/news/" + i}
    w(state / "upstream_watch.json", json.dumps({"last": {"t": int(now) - 300, "ok": True, "errors": [], "watched": 2}, "items": {},
                                                 "news": [news("0123456789ab", "made-up reply one"), news("abcdef012345", "made-up reply two")]}, indent=1))

    # --- aux files
    stub = aux / "claude_stub.sh"
    w(stub, STUB_SH)
    stub.chmod(0o755)
    ledger = {"entries": [{"id": "bug-1", "title": "made-up upstream bug", "status": "open"}], "t": 0}
    # `export` prints the ledger; `watchlist` prints one tab-separated line per watched item: none here (a JSON line would be a bad line)
    w(aux / "ledger.py", "import json, sys\nif sys.argv[-1] == 'watchlist':\n    sys.exit(0)\nprint(json.dumps(" + repr(ledger) + "))\n")
    w(aux / "apps.json", json.dumps({"note": "made-up tiles", "apps": [
        {"name": "Made-up app", "url": "https://example.invalid/app", "group": "Fixture", "note": "one made-up tile", "preview": "none"}]}))
    w(aux / "exp_build.json", json.dumps({"title": "made-up build", "changes": []}))
    w(aux / "away-mode.md", "Return: 2099-01-01 00:00\nmade-up away note\n")
    iso = lambda dt: time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(now + dt))   # times of the events: fixed offsets from the build
    w(aux / "calendar.json", json.dumps({"written": iso(0), "time_zone": "UTC", "events": [
        {"start": iso(3600), "end": iso(7200), "title": "Made-up meeting", "calendar": "Fixture", "all_day": False, "busy": True},
        {"start": iso(86400), "end": iso(90000), "title": "Made-up deadline", "calendar": "Workstation", "all_day": False, "busy": False}]}))
    w(aux / "roster.md", "| session | job |\n|---|---|\n| Alpha session | made-up |\n")
    packet = {"id": "pk-1", "title": "Made-up packet", "repo": "example/widget", "pr": 1, "status": "pending",
              "actions": [{"id": "a1", "kind": "comment", "text": "made-up comment text"}],
              "diff": {"added": 3, "removed": 1, "files": [{"path": "x.py", "added": 3, "removed": 1}]},
              "ci": {"tally": {"SUCCESS": 2}, "not_passing": []}, "local_checks": [{"name": "t", "result": "pass"}],
              "not_tested": []}
    w(aux / "approvals" / "pk-1.json", json.dumps(packet))
    w(aux / "approvals" / "pk-1.html", "<!doctype html><title>pk-1</title><p>made-up approval page</p>\n")

    # the voice connector's files: one request waiting for Approve, one connection (the dashboard reads both)
    cdir = state / "connector"
    w(cdir / "pending.json", json.dumps({"req_id": CONNECTOR_REQ, "client_name": "Fixture voice chat", "client_id": "fixture-client",
                                         "redirect_host": "claude.example.invalid", "t_created": now - 30, "t_expires": now + 3000,
                                         "match_code": CONNECTOR_CODE, "bind_hash": hashlib.sha256(SIGNIN_COOKIE.encode()).hexdigest()}))
    w(cdir / "tokens.json", json.dumps({"client_name": "Fixture voice chat", "approved_t": now - 600, "last_call_t": now - 60, "refresh_exp": now + 86400}))
    w(cdir / "lastfile.json", json.dumps({"path": "alpha/notes.txt", "size": 20, "t": 1767225900}))
    w(cdir / "public.json", json.dumps({"base": "https://fixture.example.ts.net"}))

    w(aux / "hooks" / "away.py", AWAY_PY)
    env = {"JOB_AWAY_FILE": str(aux / "away-mode.md"), "JOB_AWAY_LOG": str(aux / "away-log.md"),
           "JOB_CALENDAR_FILE": str(aux / "calendar.json"), "JOB_APPROVALS_DIR": str(aux / "approvals"),
           "JOB_BUGS_LEDGER": str(aux / "ledger.py"), "JOB_EXP_BUILD_FILE": str(aux / "exp_build.json"),
           "JOB_ROSTER": str(aux / "roster.md"), "JOB_APPS_JSON": str(aux / "apps.json"), "JOBS_WIN_CODE": str(out / "wincode"), "JOB_AWAY_MODULE": str(aux / "hooks" / "away.py"),
           "CORRESPONDENCE_HOOKS_DIR": str(aux / "hooks"), "JOB_BACKUPS": str(aux / "backups")}
    w(out / "env.json", json.dumps(env, indent=1, sort_keys=True))
    w(out / "manifest.json", json.dumps({"jobs": list(JOBS), "projects": ["alpha", "beta"], "approval": "pk-1",
                                         "pr_flagged": ["example/widget", 1], "pr_waiting": ["example/widget", 3], "news": ["0123456789ab", "abcdef012345"],
                                         "apps_json": str(aux / "apps.json"), "built": now}, indent=1))
    return out


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    print(build(sys.argv[1]))
