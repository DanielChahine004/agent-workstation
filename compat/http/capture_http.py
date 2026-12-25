#!/usr/bin/env python3
"""Capture golden HTTP answers from the Python workstation's `job.py serve`.

    COMPAT_PY_ROOT=<checkout of the Python workstation> capture_http.py --out DIR [--update-golden] [--compare GOLDEN] [--keep]

What it does, in order:
  1. clones the workstation repo ($COMPAT_PY_ROOT, read only; required, no default) into a scratch folder, so the page files (served
     from git HEAD) and job.py cannot change under the run; apps.json in the clone is replaced by the fixture's. `--src DIR` uses an
     existing checkout instead (a copy with one planted difference: compat/mutation_check.py); DIR is modified;
  2. builds a synthetic fixture (make_fixture_state.py) in the scratch folder;
  3. starts the server on an ephemeral port (never 8765) inside a private mount namespace: an empty Windows mount holding a stand-in
     claude.exe, the fixture bind-mounted over the home folder, no GPU libraries, a fake /proc/stat that always reads idle (so the
     machine's own load never reaches an answer), and a bare environment (HOME, JOBS_STATE = fixture state, PATH = /usr/bin:/bin,
     JOB_* = fixture files), so no real machine data can reach an answer;
  4. sends every request in REQUESTS, in order, and writes one JSON file per request into DIR, then `_source.json` (the Python
     build's commit, file count);
  5. checks that every route in the server source is in ROUTES (fails loudly if the source has a route this file does
     not know), and writes ROUTES.md into DIR (and next to this script only with --update-golden).

--out may be the golden folder (golden/ next to this script) only with --update-golden.
--compare GOLDEN compares the new files with GOLDEN after the capture: exit 3 and the differing files when they differ; exit 2
when GOLDEN was taken from another Python commit, unless --allow-other-commit is given. Any other failure (a crash, a server that
does not start) exits 1, so a difference is never confused with a crash.
--server-cmd (or $COMPAT_SERVER_CMD) replaces the command "python3 <clone>/job.py serve"; it is given
`--host 127.0.0.1 --port P` and reads JOBS_STATE from its environment, so the same script can capture another build.
(Its stand-in claude.exe path and fixture are the same; the clone is still made, for the page files and the route check.)

Output file per request: NNN_<name>.json with keys
  method, path, query, request {headers, body}, status, http_version, headers (all but Date and Server), body_json | body_text | body_sha256+body_len
Normalisation rules: normalise.py.
"""
import argparse
import base64
import gzip
import hashlib
import http.client
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

sys.dont_write_bytecode = True   # no __pycache__ in the repo
HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import make_fixture_state  # noqa: E402
import normalise  # noqa: E402

GOLDEN = HERE / "golden"
HOST = "127.0.0.1"
WINMNT = "/mnt" + "/c"   # the Windows-side mount point, hidden from the server
DASH = {"X-Requested-By": "jobs-dashboard", "Content-Type": "application/json"}
PAGE = {**DASH, "Sec-Fetch-Site": "same-origin"}   # a request the page sends (browser marks it same-origin)
JID_DONE, JID_FAILED, JID_HELD, JID_STOPPED, JID_DONE2, JID_WAITING = list(make_fixture_state.JOBS)
UNKNOWN_JID = "0101-999999-ffff"
VERSION = ":version"   # key in the header dict that do() returns: the HTTP version of the status line
P256DH = base64.urlsafe_b64encode(b"\x04" + bytes(range(64))).decode().rstrip("=")
AUTH = base64.urlsafe_b64encode(bytes(range(16))).decode().rstrip("=")
SUB = {"endpoint": "https://push.example.invalid/fixture-1", "keys": {"p256dh": P256DH, "auth": AUTH}}


# status poll parameters the page sends back: parameter -> (status key holding the version, test that the server took the "unchanged" branch)
DELTA = {
    "have": ("static", lambda b: b.get("static_same") is True),
    "ghave": ("github_ver", lambda b: "github_ver" in b and "github" not in b),
    "pdv": ("plan_docs_ver", lambda b: "plan_docs_ver" in b and "plan_docs" not in b),
    "phave": ("spec_projects_ver", lambda b: "spec_projects_ver" in b and "spec_projects" not in b),
    "ahave": ("agents_ver", lambda b: "agents_ver" in b and "agents" not in b),
    "shave": ("slow_ver", lambda b: "slow_ver" in b and "waiting" not in b and "away" not in b),
}


def req(route, name, method="GET", path="/", headers=None, body=None, gz=False, cond=False, token=False, host=None, raw=None, settle=False, delta=None,
        pre=None, v10=False):
    """One request. `body` (dict) is sent as JSON; `raw` as bytes. {token}, {secret} (the connector's loopback secret) and {away_return} in strings are filled at run time.
    gz: ask for gzip. cond: after the answer, repeat with If-None-Match = its ETag (records the 304). token: fetch a page token first.
    delta: names of the status version parameters (DELTA) to send back as the server last gave them (the page's poll).
    pre: a wait to finish before the request: "signin_url" (the sign-in link has reached the status).
    v10: send the request line as HTTP/1.0 (Python answers HTTP/1.1 all the same)."""
    return dict(route=route, name=name, method=method, path=path, headers=headers or {}, body=body, gz=gz, cond=cond,
                token=token, host=host, raw=raw, settle=settle, delta=delta, pre=pre, v10=v10)


# ---- the routes: source literal(s) -> captured or skipped with the reason. Every route in cmd_serve must appear here.
# (key, [source strings it covers], skip reason or None, note)
ROUTES = [
    # GET
    ("GET /  /index.html", ["/", "/index.html"], None, ""),
    ("GET /api/push/key", ["/api/push/key"], None, "VAPID key normalised (new per start)"),
    ("GET /manifest.webmanifest", ["/manifest.webmanifest"], None, ""),
    ("GET /sw.js", ["/sw.js"], None, ""),
    ("GET /map.js", ["/map.js"], None, ""),
    ("GET /voice_audio.js", ["/voice_audio.js"], None, ""),
    ("GET /sysmap.js", ["/sysmap.js"], None, ""),
    ("GET /api/sysmap", ["/api/sysmap"], None, "scan thread result: empty block before the first scan ends, shape only"),
    ("GET /<icon>.png", ["ICONS"], None, "icon-192.png, icon-512.png, icon-maskable-512.png"),
    ("GET /api/apps", ["/api/apps"], None, ""),
    ("GET /api/app-preview/<slug>", ["/api/app-preview/"], None, "404 only: a preview image needs a headless-browser screenshot"),
    ("GET /api/repos", ["/api/repos"], None, "GitHub scan: needs gh and network; the empty answer is captured"),
    ("GET /api/workspaces", ["/api/workspaces"], None, ""),
    ("GET /api/claude-files", ["/api/claude-files"], None, ""),
    ("GET /api/disk-tree", ["/api/disk-tree"], None, "404 only: needs a Windows disk scan"),
    ("GET /api/bugs", ["/api/bugs"], None, "ledger stub in the fixture; 304 round trip"),
    ("GET /api/exp-build", ["/api/exp-build"], None, ""),
    ("GET /api/workflows", ["/api/workflows"], None, ""),
    ("GET /api/analytics", ["/api/analytics"], None, ""),
    ("GET /api/usage", ["/api/usage"], None, ""),
    ("GET /api/tokens", ["/api/tokens"], None, ""),
    ("GET /api/usage-breakdown", ["/api/usage-breakdown"], None, "304 round trip"),
    ("GET /api/pr-view", ["/api/pr-view"], None, "200 from the fixture's cached pictures (pr_views.json), 400, 404"),
    ("GET /api/approvals/<id>/receipt|decisions", [r"/api/approvals/[A-Za-z0-9._-]{1,200}/(receipt|decisions)"], None, ""),
    ("GET /approval/<name>.html", ["/approval/"], None, ""),
    ("GET /api/inbox", ["/api/inbox"], None, ""),
    ("GET /api/nudge-template", ["/api/nudge-template"], None, "token normalised"),
    ("GET /api/status", ["/api/status"], None, "full answer; every delta branch the page polls (have, ghave, pdv, phave, ahave, shave) with a live job; the sign-in states; live readings reduced to shape (normalise.SHAPE_PATHS)"),
    ("GET /fonts/<name>.woff2", [r"/fonts/[a-z0-9-]+\.woff2"], None, ""),
    ("GET /api/plan-doc/<p>/file", ["/api/plan-doc/", r"/api/plan-doc/[^/]+/file"], None, ""),
    ("GET /api/plan-doc/<p>/plan/<file>", [r"/api/plan-doc/([^/]+)/plan/([^/]+)"], None, ""),
    ("GET /api/project-page", ["/api/project-page"], None, ""),
    ("GET /api/chat", ["/api/chat"], None, ""),
    ("GET /api/job-news", ["/api/job-news"], None, ""),
    ("GET /api/shot/<id>/<hash>", ["/api/shot/", r"/api/shot/([0-9a-f-]{8,64})/([0-9a-f]{16})"], None, "404 only: a screenshot comes from a live Claude session"),
    ("GET /api/log/<id>", ["/api/log/"], None, ""),
    ("GET <anything else>", [], None, "404, and 403 for a foreign Host"),
    # POST
    ("POST /api/agent-event", ["/api/agent-event"], None, ""),
    ("POST /api/connector/deliver", ["/api/connector/deliver"], None, "refusals and validation errors with the fixture's loopback secret: success sends a message to a live session"),
    ("POST /api/connector/file", ["/api/connector/file"], None, "with the fixture's loopback secret: list, get (text, image), refused paths"),
    ("POST /api/connector/reply", ["/api/connector/reply"], None, "refusals and validation errors with the fixture's loopback secret: success needs a live session"),
    ("POST /api/connector/<action>", ["/api/connector/"], None, "approve, refuse, check, act, disconnect on the fixture's pending request, every refusal"),
    ("POST /api/inbox", ["/api/inbox"], None, ""),
    ("POST /api/open-session/<id>", [r"/api/open-session/([^/]+)"], None, "404 only: success opens a window on the PC"),
    ("POST /api/du/rescan", ["/api/du/rescan"], None, ""),
    ("POST /api/push/<action>", ["/api/push/"], None, "all actions; `test` sends to an unresolvable host (502) because the fixture key is not a real curve point"),
    ("POST /api/cli-auth/start|code", ["/api/cli-auth/start", "/api/cli-auth/code"], None, "start, code 200, the 502 sign-in failure, every refusal, and the status while signing in, with a stand-in claude.exe in the capture's private Windows mount"),
    ("POST /api/plan-doc/<p>/seen", [r"/api/plan-doc/([^/]+)/seen"], None, ""),
    ("POST /api/waiting/<id>/done", [r"/api/waiting/([0-9a-f]{12})/done"], None, ""),
    ("POST /api/away", ["/api/away"], None, ""),
    ("POST /api/pr-seen", ["/api/pr-seen"], None, "200 (a fixture pull request flagged for a new comment), 400, 404, 409"),
    ("POST /api/nudge", ["/api/nudge"], None, "refusals only: success messages live sessions"),
    ("POST /api/say", ["/api/say"], None, "refusals only: success messages a live session"),
    ("POST /api/upstream/check", ["/api/upstream/check"], None, ""),
    ("POST /api/upstream/tell", ["/api/upstream/tell"], None, "refusals only: success messages the PR manager session"),
    ("POST /api/approvals/<id>/<act>", [r"/api/approvals/([A-Za-z0-9._-]{1,200})/(decide|draft|note|seen|ask)"], None, "draft, note, seen: success and refusals; decide and ask: refusals only (their success messages a session)"),
    ("POST /api/upstream/<id>/seen", [r"/api/upstream/([0-9a-f]{12})/seen"], None, "200 on a fixture news item, 404"),
    ("POST /api/projects/<name>/run", ["/api/projects/([A-Za-z0-9._-]{1,80})/run"], None, "200 on the fixture project (a spec checklist with a metric item), 404"),
    ("POST /api/auto-held", ["/api/auto-held"], None, ""),
    ("POST /api/<stop|pause|resume|start|again|hold-ok|needs-ok>/<jobid>", ["JOB_ACTION_RE"], None, "on fixture jobs that are not running"),
    ("POST <anything else>", [], None, "404 'no such job'"),
    # the Go card (Python main 5223754)
    ("GET /api/session-go", ["/api/session-go"], None, "the fixture's records (ready, started, failed, expired) and the Claude CLI line"),
    ("POST /api/session/dismiss", ["/api/session/dismiss"], None, "200 on a ready record, 400, 404, 409"),
    ("POST /api/session/go", ["/api/session/go"], None, "refusals only: success starts a Claude session on the PC"),
    ("POST /api/session/new", ["/api/session/new"], None, "refusals only: success starts a Claude session on the PC"),
]
SKIPPED_PARTS = [
    ("POST /api/session/go", "success", "starts a real Claude session (a process under systemd-run, or a window on the PC)"),
    ("POST /api/session/new", "success", "starts a real Claude session (a process under systemd-run, or a window on the PC)"),   # (route key in ROUTES, part not captured, reason): listed in ROUTES.md; a route with a part here reads "captured in part"
    ("GET /api/sysmap", "a finished scan of the real setup", "the Setup tab's scan reads the user's real agent setup; the capture's empty fixture answers its own block"),
    ("GET /api/app-preview/<slug>", "success", "needs a screenshot of a web page made by a headless browser"),
    ("GET /api/repos", "a scan with repositories", "needs `gh` and the network; the answer without them is captured"),
    ("GET /api/shot/<id>/<hash>", "success", "the image comes from a live Claude Code session transcript"),
    ("GET /api/disk-tree", "?d=C: success", "needs the Windows disk scan (C:\\ over the Windows mount)"),
    ("GET /api/analytics", "history present", "needs state/analytics/history.jsonl, written by the tooling-check runs; the fixture has none"),
    ("GET /api/tokens", "token log present", "needs state/tokenlog, written by Claude sessions; the fixture has none"),
    ("GET /api/usage-breakdown", "a plan reading and session transcripts", "needs Claude session logs and a `claude /usage` reading; the fixture has none"),
    ("GET /api/workflows", "workflow runs", "needs workflow run records written by live Claude sessions"),
    ("POST /api/connector/deliver", "success", "needs a live idle Claude session to receive the message"),
    ("POST /api/connector/reply", "success", "needs a live Claude session whose transcript holds the delivered message"),
    ("POST /api/open-session/<id>", "success", "opens a window on the PC"),
    ("POST /api/push/<action>", "`test` success (200)", "the fixture's subscription key is not a real curve point and its endpoint does not resolve; only the 502 is captured"),
    ("POST /api/nudge", "success", "needs a live idle Claude session to receive the message"),
    ("POST /api/say", "success", "needs a live Claude session to receive the message"),
    ("POST /api/upstream/tell", "success", "needs the PR manager's live Claude session to receive the message"),
    ("POST /api/approvals/<id>/<act>", "`decide` and `ask` success", "`decide` writes a decision file and messages the PR manager session; `ask` messages that session"),
    ("POST /api/cli-auth/start|code", "504 (Claude did not confirm in time)", "the server waits 60 s for the sign-in process to exit before it answers 504; the capture does not wait that long"),
    ("POST /api/<stop|pause|resume|start|again|hold-ok|needs-ok>/<jobid>", "stop, pause, resume of a RUNNING job", "needs a running systemd unit; only non-running jobs are used"),
    ("POST /api/<stop|pause|resume|start|again|hold-ok|needs-ok>/<jobid>", "start of a job that can start", "starts a real process under systemd; the blocked-dependency refusal is captured"),
]

SYM = dict(alpha="alpha", beta="beta")


def requests_table():
    R = []
    A = R.append
    # --- static pages and assets
    A(req("GET /  /index.html", "root", path="/", cond=True))
    A(req("GET /  /index.html", "index_html", path="/index.html"))
    A(req("GET /  /index.html", "index_gzip", path="/", gz=True))
    A(req("GET /api/push/key", "push_key", path="/api/push/key"))
    A(req("GET /manifest.webmanifest", "manifest", path="/manifest.webmanifest"))
    A(req("GET /sw.js", "sw_js", path="/sw.js", cond=True))
    A(req("GET /map.js", "map_js", path="/map.js", cond=True))
    A(req("GET /voice_audio.js", "voice_audio_js", path="/voice_audio.js", cond=True))
    A(req("GET /sysmap.js", "sysmap_js", path="/sysmap.js", cond=True))
    for ic in ("icon-192.png", "icon-512.png", "icon-maskable-512.png"):
        A(req("GET /<icon>.png", ic.replace(".png", "").replace("-", "_"), path="/" + ic))
    A(req("GET /<icon>.png", "icon_unknown", path="/icon-1024.png"))
    A(req("GET /fonts/<name>.woff2", "font", path="/fonts/__FONT__.woff2", cond=True))
    A(req("GET /fonts/<name>.woff2", "font_missing", path="/fonts/nope.woff2"))
    # --- api readers
    A(req("GET /api/sysmap", "sysmap", path="/api/sysmap"))
    A(req("GET /api/apps", "apps", path="/api/apps"))
    A(req("GET /api/app-preview/<slug>", "app_preview_unknown", path="/api/app-preview/nope"))
    A(req("GET /api/repos", "repos", path="/api/repos"))
    A(req("GET /api/workspaces", "workspaces", path="/api/workspaces"))
    A(req("GET /api/claude-files", "claude_files", path="/api/claude-files"))
    A(req("GET /api/disk-tree", "disk_tree_missing", path="/api/disk-tree?d=C:"))
    A(req("GET /api/disk-tree", "disk_tree_bad", path="/api/disk-tree?d=nope"))
    A(req("GET /api/bugs", "bugs", path="/api/bugs", cond=True))
    A(req("GET /api/exp-build", "exp_build", path="/api/exp-build"))
    A(req("GET /api/workflows", "workflows", path="/api/workflows"))
    A(req("GET /api/analytics", "analytics", path="/api/analytics", gz=True))
    A(req("GET /api/usage", "usage", path="/api/usage"))
    A(req("GET /api/tokens", "tokens", path="/api/tokens"))
    A(req("GET /api/usage-breakdown", "usage_breakdown", path="/api/usage-breakdown", cond=True, gz=True))
    A(req("GET /api/pr-view", "pr_view_bad", path="/api/pr-view?repo=x&number=y"))
    A(req("GET /api/pr-view", "pr_view", path="/api/pr-view?repo=example/widget&number=1"))
    A(req("GET /api/pr-view", "pr_view_waiting", path="/api/pr-view?repo=example/widget&number=3"))
    A(req("GET /api/pr-view", "pr_view_unknown", path="/api/pr-view?repo=example/widget&number=2"))
    A(req("GET /api/approvals/<id>/receipt|decisions", "approval_receipt", path="/api/approvals/pk-1/receipt"))
    A(req("GET /api/approvals/<id>/receipt|decisions", "approval_decisions", path="/api/approvals/pk-1/decisions"))
    A(req("GET /api/approvals/<id>/receipt|decisions", "approval_receipt_missing", path="/api/approvals/nope/receipt"))
    A(req("GET /approval/<name>.html", "approval_page", path="/approval/pk-1.html"))
    A(req("GET /approval/<name>.html", "approval_page_missing", path="/approval/nope.html"))
    A(req("GET /api/inbox", "inbox_empty", path="/api/inbox"))
    A(req("GET /api/nudge-template", "nudge_template", path="/api/nudge-template"))
    A(req("GET /api/status", "status", path="/api/status"))
    A(req("GET /api/status", "status_gzip", path="/api/status", gz=True))
    A(req("GET /api/status", "status_since", path="/api/status?since=1&have=zzz&ghave=zzz&pdv=zzz&phave=zzz&ahave=zzz&shave=zzz"))
    # the page's own polls: each version key sent back as the server last gave it, one key at a time and all together
    for name, params in (("have", ["have"]), ("ghave", ["ghave"]), ("pdv", ["pdv"]), ("phave", ["phave"]), ("ahave", ["ahave"]),
                         ("shave", ["shave"]), ("all", list(DELTA))):
        A(req("GET /api/status", "status_delta_" + name, path="/api/status", delta=params))
    A(req("GET /api/status", "status_since_bad", path="/api/status?since=x"))
    A(req("GET /api/plan-doc/<p>/plan/<file>", "plan_photo", path="/api/plan-doc/alpha/plan/widget.png"))
    A(req("GET /api/plan-doc/<p>/plan/<file>", "plan_viewer", path="/api/plan-doc/alpha/plan/viewer.html"))
    A(req("GET /api/plan-doc/<p>/plan/<file>", "plan_photo_missing", path="/api/plan-doc/alpha/plan/nope.png"))
    A(req("GET /api/plan-doc/<p>/plan/<file>", "plan_worktree", path="/api/plan-doc/beta/plan/widget.png"))
    A(req("GET /api/plan-doc/<p>/file", "plan_file_notes", path="/api/plan-doc/alpha/file?path=notes.txt"))
    A(req("GET /api/plan-doc/<p>/file", "plan_file_download", path="/api/plan-doc/alpha/file?path=data/table.csv&dl=1"))
    A(req("GET /api/plan-doc/<p>/file", "plan_file_dotdot", path="/api/plan-doc/alpha/file?path=../beta/correspondence.md"))
    A(req("GET /api/plan-doc/<p>/file", "plan_file_unlisted", path="/api/plan-doc/alpha/file?path=correspondence.md"))
    A(req("GET /api/plan-doc/<p>/file", "plan_file_unknown_project", path="/api/plan-doc/nope/file?path=notes.txt"))
    A(req("GET /api/project-page", "project_page", path="/api/project-page?project=alpha"))
    A(req("GET /api/project-page", "project_page_missing", path="/api/project-page?project=nope"))
    A(req("GET /api/chat", "chat", path="/api/chat?thread=all&since=0", gz=True))
    A(req("GET /api/chat", "chat_bad", path="/api/chat?since=x"))
    A(req("GET /api/job-news", "job_news", path="/api/job-news?session=00000000-0000-4000-8000-0000000000a1&since=0"))
    A(req("GET /api/job-news", "job_news_bad", path="/api/job-news?since=x"))
    A(req("GET /api/shot/<id>/<hash>", "shot_unknown", path="/api/shot/00000000-0000-4000-8000-0000000000a1/0123456789abcdef"))
    A(req("GET /api/log/<id>", "log_done", path=f"/api/log/{JID_DONE}"))
    A(req("GET /api/log/<id>", "log_tail_n", path=f"/api/log/{JID_FAILED}?n=3"))
    A(req("GET /api/log/<id>", "log_n_bad", path=f"/api/log/{JID_FAILED}?n=x"))
    A(req("GET /api/log/<id>", "log_bad_id", path="/api/log/NOT_HEX"))
    A(req("GET /api/log/<id>", "log_missing", path=f"/api/log/{UNKNOWN_JID}"))
    A(req("GET <anything else>", "not_found", path="/nope"))
    A(req("GET <anything else>", "foreign_host", path="/api/status", host="evil.example"))
    A(req("GET <anything else>", "tailnet_host", path="/api/nudge-template", host="fixture.example.ts.net"))
    # --- api writers
    A(req("POST /api/agent-event", "agent_event_ok", "POST", "/api/agent-event", {"X-Requested-By": "claude-hook", "Content-Type": "application/json"},
          {"session_id": "00000000-0000-4000-8000-0000000000a1", "hook_event_name": "Notification", "message": "made up"}))
    A(req("POST /api/agent-event", "agent_event_no_header", "POST", "/api/agent-event", {"Content-Type": "application/json"}, {"x": 1}))
    A(req("POST /api/agent-event", "agent_event_bad_json", "POST", "/api/agent-event", {"X-Requested-By": "claude-hook"}, raw=b"not json"))
    A(req("POST /api/agent-event", "agent_event_foreign_host", "POST", "/api/agent-event", {"X-Requested-By": "claude-hook"}, {"x": 1}, host="evil.example"))
    A(req("POST <anything else>", "post_foreign_host", "POST", "/api/stop/" + JID_HELD, DASH, host="evil.example"))
    A(req("POST <anything else>", "post_no_csrf_header", "POST", "/api/stop/" + JID_HELD, {}))
    A(req("POST <anything else>", "post_foreign_origin", "POST", "/api/stop/" + JID_HELD, {**DASH, "Origin": "https://evil.example"}))
    A(req("POST <anything else>", "post_unknown_path", "POST", "/api/nope", DASH, {}))
    for nm, path, body in (("deliver", "/api/connector/deliver", {"session": "x", "message": "y"}), ("file", "/api/connector/file", {"path": "x"}),
                           ("reply", "/api/connector/reply", {"session": "x", "message": "y"})):
        key = "POST /api/connector/" + nm
        A(req(key, f"connector_{nm}_refused", "POST", path, DASH, body))
    SECRET = {**DASH, "X-Connector-Secret": "{secret}"}   # what the voice connector sends (it calls 127.0.0.1:PORT itself)
    A(req("POST /api/connector/deliver", "connector_deliver_bad_secret", "POST", "/api/connector/deliver", {**DASH, "X-Connector-Secret": "wrong"}, {"session_id": "x", "text": "y"}))
    A(req("POST /api/connector/deliver", "connector_deliver_bad_body", "POST", "/api/connector/deliver", SECRET, {"session_id": "x"}))
    A(req("POST /api/connector/deliver", "connector_deliver_bad_text", "POST", "/api/connector/deliver", SECRET, {"session_id": "x", "text": ""}))
    A(req("POST /api/connector/reply", "connector_reply_bad_body", "POST", "/api/connector/reply", SECRET, {"session_id": "x"}))
    A(req("POST /api/connector/reply", "connector_reply_unknown_session", "POST", "/api/connector/reply", SECRET, {"session_id": "x", "text": "y", "t": 1}))
    A(req("POST /api/connector/file", "connector_file_bad_op", "POST", "/api/connector/file", SECRET, {"op": "nope", "path": "x"}))
    A(req("POST /api/connector/file", "connector_file_list", "POST", "/api/connector/file", SECRET, {"op": "list", "path": "."}))
    A(req("POST /api/connector/file", "connector_file_list_project", "POST", "/api/connector/file", SECRET, {"op": "list", "path": "alpha"}))
    A(req("POST /api/connector/file", "connector_file_get_text", "POST", "/api/connector/file", SECRET, {"op": "get", "path": "alpha/notes.txt"}))
    A(req("POST /api/connector/file", "connector_file_get_image", "POST", "/api/connector/file", SECRET, {"op": "get", "path": "alpha/plan/widget.png"}))
    A(req("POST /api/connector/file", "connector_file_get_missing", "POST", "/api/connector/file", SECRET, {"op": "get", "path": "alpha/nope.txt"}))
    A(req("POST /api/connector/file", "connector_file_get_outside", "POST", "/api/connector/file", SECRET, {"op": "get", "path": "../.bashrc"}))
    A(req("POST /api/connector/<action>", "connector_action_unknown", "POST", "/api/connector/nope", DASH, {}))
    A(req("POST /api/connector/<action>", "connector_action_approve", "POST", "/api/connector/approve", DASH, {}))
    # the connection waiting for Approve (fixture: pending.json): check, approve, refuse, then the "Voice may act" switch and Disconnect
    CK = {**DASH, "Cookie": "jobs_signin=" + make_fixture_state.SIGNIN_COOKIE}
    REQ, CODE = make_fixture_state.CONNECTOR_REQ, make_fixture_state.CONNECTOR_CODE
    A(req("POST /api/connector/<action>", "connector_check_no_cookie", "POST", "/api/connector/check", DASH, {"req_id": REQ, "code": CODE}))
    A(req("POST /api/connector/<action>", "connector_check_bad_body", "POST", "/api/connector/check", DASH, {"code": CODE}))
    A(req("POST /api/connector/<action>", "connector_check_stale", "POST", "/api/connector/check", CK, {"req_id": "other", "code": CODE}))
    A(req("POST /api/connector/<action>", "connector_check_wrong_code", "POST", "/api/connector/check", CK, {"req_id": REQ, "code": "ZZZZ"}))
    A(req("POST /api/connector/<action>", "connector_check_ok", "POST", "/api/connector/check", CK, {"req_id": REQ, "code": CODE}))
    A(req("POST /api/connector/<action>", "connector_approve_wrong_code", "POST", "/api/connector/approve", DASH, {"req_id": REQ, "code": "ZZZZ"}))
    A(req("POST /api/connector/<action>", "connector_approve_ok", "POST", "/api/connector/approve", DASH, {"req_id": REQ, "code": CODE}))
    A(req("POST /api/connector/<action>", "connector_refuse_ok", "POST", "/api/connector/refuse", DASH, {"req_id": REQ}))
    A(req("POST /api/connector/<action>", "connector_refuse_again", "POST", "/api/connector/refuse", DASH, {"req_id": REQ}))
    A(req("POST /api/connector/<action>", "connector_act_bad", "POST", "/api/connector/act", DASH, {"on": "yes"}))
    A(req("POST /api/connector/<action>", "connector_act_on_no_token", "POST", "/api/connector/act", DASH, {"on": True}))
    A(req("POST /api/connector/<action>", "connector_act_on", "POST", "/api/connector/act", PAGE, {"on": True, "token": "{token}"}, token=True))
    A(req("POST /api/connector/<action>", "connector_act_off", "POST", "/api/connector/act", DASH, {"on": False}))
    A(req("POST /api/connector/<action>", "connector_act_on_tailnet", "POST", "/api/connector/act", PAGE, {"on": True, "token": "{token}"}, token=True,
          host="fixture.example.ts.net"))
    A(req("POST /api/connector/<action>", "connector_disconnect", "POST", "/api/connector/disconnect", DASH))
    A(req("POST /api/connector/<action>", "connector_disconnect_again", "POST", "/api/connector/disconnect", DASH))
    A(req("POST /api/inbox", "inbox_no_token", "POST", "/api/inbox", {"Sec-Fetch-Site": "same-origin", **{k: v for k, v in DASH.items() if k != "Content-Type"}},
          raw=b"made-up upload"))
    A(req("POST /api/inbox", "inbox_upload", "POST", "/api/inbox",
          {"Sec-Fetch-Site": "same-origin", "X-Requested-By": "jobs-dashboard", "X-Page-Token": "{token}", "X-File-Name": "made%20up.txt"},
          raw=b"made-up upload", token=True))
    A(req("POST /api/inbox", "inbox_empty_body", "POST", "/api/inbox", {"Sec-Fetch-Site": "same-origin", "X-Requested-By": "jobs-dashboard", "X-Page-Token": "{token}"},
          raw=b"", token=True))
    A(req("GET /api/inbox", "inbox_after_upload", path="/api/inbox"))
    A(req("POST /api/open-session/<id>", "open_session_unknown", "POST", "/api/open-session/nope", DASH, {}))
    A(req("POST /api/open-session/<id>", "open_session_tailnet_host", "POST", "/api/open-session/nope", DASH, {}, host="fixture.example.ts.net"))
    A(req("POST /api/du/rescan", "du_rescan_bad_drive", "POST", "/api/du/rescan?d=Q:", DASH, {}))
    A(req("POST /api/du/rescan", "du_rescan_all", "POST", "/api/du/rescan", DASH, {}))
    push = "/api/push/"
    A(req("POST /api/push/<action>", "push_unknown_action", "POST", push + "nope", DASH, {}))
    A(req("POST /api/push/<action>", "push_bad_json", "POST", push + "status", DASH, raw=b"[1]"))
    A(req("POST /api/push/<action>", "push_subscribe_bad", "POST", push + "subscribe", DASH, {"subscription": {"endpoint": "http://x"}}))
    A(req("POST /api/push/<action>", "push_subscribe_bad_kinds", "POST", push + "subscribe", DASH, {"subscription": SUB, "kinds": ["nope"]}))
    A(req("POST /api/push/<action>", "push_subscribe", "POST", push + "subscribe", DASH, {"subscription": SUB, "label": "Fixture phone"}))
    A(req("POST /api/push/<action>", "push_status", "POST", push + "status", DASH, {"endpoint": SUB["endpoint"]}))
    A(req("POST /api/push/<action>", "push_prefs", "POST", push + "prefs", DASH, {"endpoint": SUB["endpoint"], "kinds": ["job"]}))
    A(req("POST /api/push/<action>", "push_prefs_no_kinds", "POST", push + "prefs", DASH, {"endpoint": SUB["endpoint"]}))
    A(req("POST /api/push/<action>", "push_snooze", "POST", push + "snooze", DASH, {"endpoint": SUB["endpoint"], "minutes": 5}))
    A(req("POST /api/push/<action>", "push_snooze_bad", "POST", push + "snooze", DASH, {"endpoint": SUB["endpoint"], "minutes": -1}))
    A(req("POST /api/push/<action>", "push_unknown_endpoint", "POST", push + "status", DASH, {"endpoint": "https://push.example.invalid/other"}))
    A(req("POST /api/push/<action>", "push_test", "POST", push + "test", DASH, {"endpoint": SUB["endpoint"]}))
    A(req("POST /api/push/<action>", "push_unsubscribe", "POST", push + "unsubscribe", DASH, {"endpoint": SUB["endpoint"]}))
    A(req("POST /api/cli-auth/start|code", "cli_auth_code_bad_length", "POST", "/api/cli-auth/code", DASH, raw=b"x" * 3000))
    A(req("POST /api/cli-auth/start|code", "cli_auth_code_none", "POST", "/api/cli-auth/code", DASH, {"code": "made-up"}))
    A(req("POST /api/cli-auth/start|code", "cli_auth_code_bad_json", "POST", "/api/cli-auth/code", DASH, raw=b"not json"))
    A(req("POST /api/cli-auth/start|code", "cli_auth_code_no_sign_in", "POST", "/api/cli-auth/code", DASH, {"code": "made-up-code-1234"}))
    CA = "POST /api/cli-auth/start|code"
    A(req(CA, "cli_auth_start", "POST", "/api/cli-auth/start", DASH, {}))
    A(req(CA, "cli_auth_start_again", "POST", "/api/cli-auth/start", DASH, {}))
    A(req("GET /api/status", "status_signing_in", path="/api/status", pre="signin_url"))
    A(req(CA, "cli_auth_code_bad_shape", "POST", "/api/cli-auth/code", DASH, {"code": "short"}))
    A(req(CA, "cli_auth_code_failed", "POST", "/api/cli-auth/code", DASH, {"code": "made-up-fail-code-1234"}))
    A(req("GET /api/status", "status_sign_in_failed", path="/api/status"))
    A(req(CA, "cli_auth_start_after_failure", "POST", "/api/cli-auth/start", DASH, {}))
    A(req("GET /api/status", "status_signing_in_again", path="/api/status", pre="signin_url"))
    A(req(CA, "cli_auth_code_ok", "POST", "/api/cli-auth/code", DASH, {"code": "made-up-code-1234"}))
    A(req("POST /api/plan-doc/<p>/seen", "plan_seen_ok", "POST", "/api/plan-doc/alpha/seen", DASH, {"keys": {}}))
    A(req("POST /api/plan-doc/<p>/seen", "plan_seen_bad", "POST", "/api/plan-doc/alpha/seen", DASH, {"keys": [1]}))
    A(req("POST /api/plan-doc/<p>/seen", "plan_seen_unknown_project", "POST", "/api/plan-doc/nope/seen", DASH, {"keys": {}}))
    A(req("POST /api/waiting/<id>/done", "waiting_done", "POST", "/api/waiting/0123456789ab/done", DASH, {}))
    A(req("POST /api/away", "away_bad", "POST", "/api/away", DASH, {"on": "yes"}))
    A(req("POST /api/away", "away_past", "POST", "/api/away", DASH, {"on": True, "return": "2001-01-01 00:00"}))
    A(req("POST /api/away", "away_on", "POST", "/api/away", DASH, {"on": True, "return": "{away_return}", "note": "made up"}))
    A(req("POST /api/away", "away_off", "POST", "/api/away", DASH, {"on": False}))
    A(req("POST /api/pr-seen", "pr_seen_bad", "POST", "/api/pr-seen", DASH, {"repo": "x", "number": "1"}))
    A(req("POST /api/pr-seen", "pr_seen_unknown", "POST", "/api/pr-seen", DASH, {"repo": "example/widget", "number": 2}))
    A(req("POST /api/pr-seen", "pr_seen_not_comment", "POST", "/api/pr-seen", DASH, {"repo": "example/widget", "number": 3}))
    A(req("POST /api/pr-seen", "pr_seen_ok", "POST", "/api/pr-seen", DASH, {"repo": "example/widget", "number": 1}))
    A(req("POST /api/pr-seen", "pr_seen_again", "POST", "/api/pr-seen", DASH, {"repo": "example/widget", "number": 1}))
    A(req("POST /api/nudge", "nudge_default", "POST", "/api/nudge", DASH))
    A(req("POST /api/nudge", "nudge_message", "POST", "/api/nudge", DASH, {"message": "made up"}))
    A(req("POST /api/nudge", "nudge_message_bad", "POST", "/api/nudge", DASH, {"message": 5}))
    A(req("POST /api/say", "say_no_token", "POST", "/api/say", PAGE, {"session": "x", "message": "y"}))
    A(req("POST /api/say", "say_unknown_session", "POST", "/api/say", PAGE, {"session": "x", "message": "y", "token": "{token}"}, token=True))
    A(req("POST /api/upstream/check", "upstream_check", "POST", "/api/upstream/check", DASH, {}))
    A(req("POST /api/upstream/tell", "upstream_tell_no_token", "POST", "/api/upstream/tell", PAGE, {}))
    A(req("POST /api/upstream/tell", "upstream_tell", "POST", "/api/upstream/tell", PAGE, {"token": "{token}"}, token=True))
    for act in ("decide", "draft", "note", "seen", "ask"):
        A(req("POST /api/approvals/<id>/<act>", f"approval_{act}_no_token", "POST", f"/api/approvals/pk-1/{act}", PAGE, {}))
        A(req("POST /api/approvals/<id>/<act>", f"approval_{act}", "POST", f"/api/approvals/pk-1/{act}", PAGE, {"token": "{token}"}, token=True))
    AP = "POST /api/approvals/<id>/<act>"
    TK = {"token": "{token}"}
    A(req(AP, "approval_draft_ok", "POST", "/api/approvals/pk-1/draft", PAGE, {**TK, "row": "a1", "text": "made-up draft text"}, token=True))
    A(req(AP, "approval_draft_same", "POST", "/api/approvals/pk-1/draft", PAGE, {**TK, "row": "a1", "text": "made-up draft text"}, token=True))
    A(req(AP, "approval_draft_stale", "POST", "/api/approvals/pk-1/draft", PAGE, {**TK, "row": "a1", "text": "another made-up text", "base_n": 1}, token=True))
    A(req(AP, "approval_draft_empty", "POST", "/api/approvals/pk-1/draft", PAGE, {**TK, "row": "a1", "text": " "}, token=True))
    A(req(AP, "approval_note_ok", "POST", "/api/approvals/pk-1/note", PAGE, {**TK, "row": "a1", "text": "made-up note"}, token=True))
    A(req(AP, "approval_note_empty", "POST", "/api/approvals/pk-1/note", PAGE, {**TK, "row": "a1", "text": ""}, token=True))
    A(req(AP, "approval_seen_ok", "POST", "/api/approvals/pk-1/seen", PAGE, {**TK, "row": "a1", "n": 2, "notes": 1}, token=True))
    A(req(AP, "approval_seen_bad", "POST", "/api/approvals/pk-1/seen", PAGE, {**TK, "row": "a1"}, token=True))
    A(req(AP, "approval_seen_unknown", "POST", "/api/approvals/nope/seen", PAGE, {**TK, "row": "a1", "n": 1, "notes": 0}, token=True))
    A(req("GET /api/approvals/<id>/receipt|decisions", "approval_receipt_after", path="/api/approvals/pk-1/receipt"))
    A(req("POST /api/upstream/<id>/seen", "upstream_seen_unknown", "POST", "/api/upstream/ba9876543210/seen", DASH, {}))
    A(req("POST /api/upstream/<id>/seen", "upstream_seen_ok", "POST", "/api/upstream/0123456789ab/seen", DASH, {}))
    A(req("POST /api/upstream/<id>/seen", "upstream_seen_again", "POST", "/api/upstream/0123456789ab/seen", DASH, {}))
    A(req("POST /api/projects/<name>/run", "project_run_unknown", "POST", "/api/projects/nope/run", DASH, {}))
    A(req("POST /api/projects/<name>/run", "project_run_no_checklist", "POST", "/api/projects/beta/run", DASH, {}))
    A(req("POST /api/projects/<name>/run", "project_run_registered", "POST", "/api/projects/alpha/run", DASH, {}))
    A(req("POST /api/auto-held", "auto_held_bad", "POST", "/api/auto-held", DASH, {"on": "x"}))
    A(req("POST /api/auto-held", "auto_held_on", "POST", "/api/auto-held", DASH, {"on": True}))
    A(req("POST /api/auto-held", "auto_held_off", "POST", "/api/auto-held", DASH, {"on": False}))
    A(req("POST /api/auto-held", "auto_held_rush", "POST", "/api/auto-held", DASH, {"rush": True}))
    A(req("POST /api/auto-held", "auto_held_rush_off", "POST", "/api/auto-held", DASH, {"rush": False}))
    J = "POST /api/<stop|pause|resume|start|again|hold-ok|needs-ok>/<jobid>"
    A(req(J, "job_stop_unknown", "POST", f"/api/stop/{UNKNOWN_JID}", DASH))
    A(req(J, "job_stop_finished", "POST", f"/api/stop/{JID_DONE}", DASH))
    A(req(J, "job_pause_finished", "POST", f"/api/pause/{JID_DONE}", DASH))
    A(req(J, "job_resume_finished", "POST", f"/api/resume/{JID_DONE}", DASH))
    A(req(J, "job_start_blocked", "POST", f"/api/start/{JID_HELD}", DASH))
    A(req(J, "job_start_finished", "POST", f"/api/start/{JID_DONE}", DASH))
    A(req(J, "job_hold_ok", "POST", f"/api/hold-ok/{JID_HELD}", DASH))
    A(req(J, "job_needs_ok", "POST", f"/api/needs-ok/{JID_HELD}", DASH))
    A(req(J, "job_hold_ok_finished", "POST", f"/api/hold-ok/{JID_DONE}", DASH))
    A(req(J, "job_again_done", "POST", f"/api/again/{JID_DONE}", DASH))
    A(req(J, "job_again_unknown", "POST", f"/api/again/{UNKNOWN_JID}", DASH))
    A(req(J, "job_stop_held", "POST", f"/api/stop/{JID_HELD}", DASH))
    A(req(J, "job_stop_held_again", "POST", f"/api/stop/{JID_HELD}", DASH))
    A(req("GET /api/status", "status_after_actions", path="/api/status", settle=True))
    A(req("GET /api/log/<id>", "log_after_actions", path=f"/api/log/{JID_DONE2}?n=2"))
    # --- stage 3 fix round: how the server reads the request line and the query (recorded after the 226 files above, so their numbers stay)
    # a method with no `do_<METHOD>`: 501 before the Host check, whatever the Host
    A(req("GET <anything else>", "method_put_foreign_host", "PUT", "/api/status", {}, host="evil.example"))
    A(req("GET <anything else>", "method_delete_root", "DELETE", "/", {}))
    A(req("GET <anything else>", "method_head_root", "HEAD", "/", {}))
    # the target is read as urlsplit reads it: `//` first becomes `/`, an absolute-form target gives its path and query
    A(req("GET <anything else>", "path_double_slash", path="//manifest.webmanifest"))
    A(req("GET <anything else>", "path_absolute_form", path="http://example.invalid/manifest.webmanifest"))
    A(req("GET <anything else>", "path_absolute_form_query", path="http://example.invalid/api/job-news?since=x"))
    # an HTTP/1.0 request line: the answer says HTTP/1.1
    A(req("GET <anything else>", "http10_request", path="/manifest.webmanifest", v10=True))
    A(req("GET <anything else>", "not_found_http10", path="/nope", v10=True))
    # a body over the limit: 413 with Python's phrase
    A(req("POST /api/auto-held", "auto_held_too_large", "POST", "/api/auto-held", DASH, raw=b"x" * 5000))
    # `since` read as Python's float(): underscores between digits, white space around, inf and nan
    A(req("GET /api/status", "status_since_underscore", path="/api/status?since=1_000"))
    A(req("GET /api/status", "status_since_inf", path="/api/status?since=inf"))
    A(req("GET /api/status", "status_since_nan", path="/api/status?since=nan"))
    A(req("GET /api/status", "status_since_spaces", path="/api/status?since=%201e3%20"))
    A(req("GET /api/job-news", "job_news_underscore", path="/api/job-news?since=1_0"))
    A(req("GET /api/job-news", "job_news_inf", path="/api/job-news?session=00000000-0000-4000-8000-0000000000a1&since=inf"))
    A(req("GET /api/job-news", "job_news_nan", path="/api/job-news?session=00000000-0000-4000-8000-0000000000a1&since=nan"))
    A(req("GET /api/job-news", "job_news_bad_underscore", path="/api/job-news?since=1__0"))
    # --- stage 6b: the Go card (Python main 5223754). Records: the fixture's session_go.json (make_fixture_state.SESSION_GO)
    A(req("GET /api/session-go", "session_go_list", path="/api/session-go"))
    SG = "POST /api/session/go"
    SN = "POST /api/session/new"
    SD = "POST /api/session/dismiss"
    A(req(SG, "session_go_no_origin", "POST", "/api/session/go", DASH, {"id": "a0000002", "shown": "x"}))
    A(req(SG, "session_go_no_token", "POST", "/api/session/go", PAGE, {"id": "a0000002", "shown": "x"}))
    A(req(SG, "session_go_bad_types", "POST", "/api/session/go", {**PAGE, "X-Page-Token": "{token}"}, {"id": 5, "shown": "x"}, token=True))
    A(req(SG, "session_go_unknown", "POST", "/api/session/go", {**PAGE, "X-Page-Token": "{token}"}, {"id": "ffffffff", "shown": "x"}, token=True))
    A(req(SG, "session_go_not_ready", "POST", "/api/session/go", {**PAGE, "X-Page-Token": "{token}"}, {"id": "a0000003", "shown": "x"}, token=True))
    A(req(SG, "session_go_changed", "POST", "/api/session/go", {**PAGE, "X-Page-Token": "{token}"}, {"id": "a0000002", "shown": "0" * 64}, token=True))
    A(req(SN, "session_new_no_origin", "POST", "/api/session/new", DASH, {"place": "wsl", "dir": "/", "model": "claude-opus-5-5"}))
    A(req(SN, "session_new_no_token", "POST", "/api/session/new", PAGE, {"place": "wsl", "dir": "/", "model": "claude-opus-5-5"}))
    A(req(SN, "session_new_bad_types", "POST", "/api/session/new", {**PAGE, "X-Page-Token": "{token}"}, {"place": "wsl", "dir": 5, "model": "x"}, token=True))
    A(req(SN, "session_new_bad_place", "POST", "/api/session/new", {**PAGE, "X-Page-Token": "{token}"}, {"place": "mars", "dir": "/", "model": "claude-opus-5-5"}, token=True))
    A(req(SN, "session_new_relative_dir", "POST", "/api/session/new", {**PAGE, "X-Page-Token": "{token}"}, {"place": "wsl", "dir": "rel", "model": "claude-opus-5-5"}, token=True))
    A(req(SN, "session_new_missing_dir", "POST", "/api/session/new", {**PAGE, "X-Page-Token": "{token}"}, {"place": "wsl", "dir": "/no/such/made-up/dir", "model": "claude-opus-5-5"}, token=True))
    A(req(SN, "session_new_bad_model", "POST", "/api/session/new", {**PAGE, "X-Page-Token": "{token}"}, {"place": "wsl", "dir": "/", "model": "gpt"}, token=True))
    A(req(SD, "session_dismiss_bad_type", "POST", "/api/session/dismiss", DASH, {"id": 5}))
    A(req(SD, "session_dismiss_unknown", "POST", "/api/session/dismiss", DASH, {"id": "ffffffff"}))
    A(req(SD, "session_dismiss_started", "POST", "/api/session/dismiss", DASH, {"id": "a0000003"}))
    A(req(SD, "session_dismiss_ok", "POST", "/api/session/dismiss", DASH, {"id": "a0000001"}))
    A(req(SD, "session_dismiss_again", "POST", "/api/session/dismiss", DASH, {"id": "a0000001"}))
    A(req("GET /api/session-go", "session_go_list_after", path="/api/session-go"))
    return R


# ---- server control
def free_port():
    s = socket.socket()
    s.bind((HOST, 0))
    p = s.getsockname()[1]
    s.close()
    if p == 8765:
        raise SystemExit("capture_http: got port 8765, refusing")
    return p


def py_root():
    v = os.environ.get("COMPAT_PY_ROOT")
    if not v:
        raise SystemExit("capture_http: COMPAT_PY_ROOT is not set: give the folder of the Python workstation checkout")
    return Path(v).expanduser().resolve()


def clone_source(dest):
    """A private clone of the workstation repo at its HEAD; the live folder is only read. The page files are served
    from git HEAD, so the clone serves exactly the committed pages."""
    root = py_root()
    if not (root / ".git").exists():
        raise SystemExit(f"capture_http: {root} (COMPAT_PY_ROOT) is not a git repo")
    subprocess.run(["git", "clone", "-q", "--no-hardlinks", str(root), str(dest)], check=True)
    head = subprocess.run(["git", "-C", str(dest), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
    return head


FAKE_STAT_PY = """\
import os, sys, time
# keeps /proc/stat reading "all idle": the idle counter grows, the busy counters stay 0 (the server derives CPU busy from the change)
fd = os.open(sys.argv[1], os.O_WRONLY)
idle = 0
while True:
    idle += 50
    os.pwrite(fd, ("cpu  %015d %015d %015d %015d 0 0 0 0 0 0\\n" % (0, 0, 0, idle)).encode(), 0)
    time.sleep(0.2)
"""


def claude_exe_path(src):
    """Where the server looks for the Windows claude.exe: the CLAUDE_EXE constant in its source (a path under the Windows mount)."""
    m = re.search(r'^CLAUDE_EXE = "([^"]+)"', (Path(src) / "job.py").read_text(), re.M)
    if not m or not m.group(1).startswith(WINMNT + "/"):
        raise SystemExit("capture_http: cannot find CLAUDE_EXE under the Windows mount in the server source")
    return m.group(1)


def start_server(server_cmd, port, fx, tmp, src):
    env = json.loads((fx / "env.json").read_text())
    full = {"HOME": str(fx / "home"), "JOBS_STATE": str(fx / "state"), "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "TZ": "UTC",
            "JOB_PORT": str(port), "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "safe.directory", "GIT_CONFIG_VALUE_0": "*",
            "PYTHONDONTWRITEBYTECODE": "1", **env}
    # A private mount namespace (own PID space too): the Windows side is an empty tmpfs holding the stand-in claude.exe, the fixture
    # home is bind-mounted over the real home, the GPU libraries are hidden, and /proc/stat is a fake that always reads idle, so the
    # server's hard-coded paths find only fixture data, the machine's own load and GPU never reach an answer, and /proc shows only
    # the server's processes. (The server command must not live under the real home.)
    real_home = os.path.expanduser("~")
    full["HOME"] = real_home
    exe = shlex.split(server_cmd)[0]
    if os.path.realpath(exe).startswith(real_home + os.sep):
        raise SystemExit(f"capture_http: the server command {exe} is under the home folder, which the capture hides; copy it elsewhere")
    stat, helper = tmp / "fake_stat", tmp / "fake_stat.py"
    stat.write_text("cpu  %015d %015d %015d %015d 0 0 0 0 0 0\n" % (0, 0, 0, 0))
    helper.write_text(FAKE_STAT_PY)
    cexe = claude_exe_path(src)
    q = shlex.quote
    inner = (f"mount -t tmpfs none {q(WINMNT)} && mkdir -p {q(os.path.dirname(cexe))} && cp {q(str(fx / 'aux' / 'claude_stub.sh'))} {q(cexe)} "
             f"&& chmod +x {q(cexe)} && mount --bind {q(str(fx / 'home'))} {q(real_home)} "
             f"&& {{ [ ! -d /usr/lib/wsl ] || mount -t tmpfs none /usr/lib/wsl; }} && mount --bind {q(str(stat))} /proc/stat "
             f"&& {{ /usr/bin/python3 -I {q(str(helper))} {q(str(stat))} & }} && exec env -i "
             + " ".join(shlex.quote(f"{k}={v}") for k, v in full.items()) + " " + server_cmd + f" --host {HOST} --port {port}")
    log = open(tmp / "server.log", "wb")
    p = subprocess.Popen(["unshare", "-Urm", "--pid", "--fork", "--mount-proc", "sh", "-c", inner], stdout=log, stderr=log, start_new_session=True)
    return p


def wait_up(p, port, secs=90):
    t0 = time.time()
    while time.time() - t0 < secs:
        if p.poll() is not None:
            raise SystemExit(f"capture_http: server exited with {p.returncode}; see its log")
        try:
            c = http.client.HTTPConnection(HOST, port, timeout=3)
            c.request("GET", "/api/nudge-template")
            if c.getresponse().status == 200:
                return
        except OSError:
            pass
        time.sleep(0.5)
    raise SystemExit("capture_http: server did not answer within %d s" % secs)


def project_ready(j):
    """The fixture project's checklist has been read and its metric item checked."""
    ps = j.get("spec_projects") or []
    return bool(ps) and all(it.get("status") not in (None, "pending") for p in ps for it in p.get("items") or [])


def warm(port, secs=120):
    """Wait until the server's background scans have delivered their first answer, so the capture does not race them."""
    # Each answer is waited for until nothing in it is still "not measured yet": a null that turns into a number a moment later would
    # make two captures differ. The folder-size scan (sized_t) ends before the CLAUDE.md scan starts, so their order is fixed.
    checks = [("/api/workspaces", lambda j: j.get("t") is not None and j.get("sized_t") is not None
               and any(r["id"] == "wsl-code" and r["items"] for r in j["roots"])),
              ("/api/status", lambda j: "github" in j and project_ready(j) and j["cli_auth"]["logged_in"] is False
               and j["agents_perf"]["refresh_ms"] is not None),
              ("/api/sysmap", lambda j: bool(j.get("details"))),
              ("/api/claude-files", lambda j: bool(j.get("sides"))),
              ("/api/usage-breakdown", lambda j: j.get("ready") is True),
              ("/api/apps", lambda j: all(t.get("embed_why") != "not checked yet" for t in j))]   # the first embed check has answered
    t0 = time.time()
    for path, ok in checks:
        while True:
            st, _, b = do(port, "GET", path, {"Accept-Encoding": "identity"}, None, None, None)
            if st == 200 and ok(json.loads(b)):
                break
            if time.time() - t0 > secs:
                raise SystemExit(f"capture_http: {path} not ready after {secs} s: {b[:200]!r}")
            time.sleep(0.5)


def stop_server(p):
    if p.poll() is None:
        os.killpg(p.pid, signal.SIGTERM)
        try:
            p.wait(10)
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)


# ---- one request
def do(port, method, path, headers, body, raw, host, v10=False):
    c = http.client.HTTPConnection(HOST, port, timeout=60)
    if v10:   # http.client sends HTTP/1.1 request lines only; this one says HTTP/1.0
        c._http_vsn, c._http_vsn_str = 10, "HTTP/1.0"
    h = dict(headers)
    h["Host"] = host or f"{HOST}:{port}"
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    if method == "POST" and data is None:
        data = b""
    if data is not None and "Content-Type" not in h and raw is None:
        h["Content-Type"] = "application/json"
    c.request(method, path, body=data, headers=h)
    r = c.getresponse()
    b = r.read()
    hd = {}
    for k, v in r.getheaders():
        hd[k.lower()] = hd[k.lower()] + ", " + v if k.lower() in hd else v
    hd[VERSION] = {10: "HTTP/1.0", 11: "HTTP/1.1"}.get(r.version, f"HTTP/?{r.version}")
    c.close()
    return r.status, hd, b


def settle_status(port, secs=30):
    """Wait until the sampler has seen the job actions made so far: the cancelled job is no longer held, and the job
    `again` made (a second held job) is listed. The sampler runs every few seconds, so a status read right after the
    actions would race it."""
    t0 = time.time()
    while time.time() - t0 < secs:
        st, _, b = do(port, "GET", "/api/status", {"Accept-Encoding": "identity"}, None, None, None)
        jobs = {j["id"]: j for j in json.loads(b)["jobs"]}
        new = [j for i, j in jobs.items() if i not in make_fixture_state.JOBS]
        if JID_HELD in jobs and jobs[JID_HELD]["state"] != "held" and new and (json.loads(b).get("auto_held") or {}).get("reason"):
            time.sleep(6)   # two sampler periods: the auto-held block has caught up with the job list
            return
        time.sleep(0.5)
    raise SystemExit("capture_http: the status never showed the job actions")


def wait_signin_url(port, secs=30):
    """Wait until the stand-in sign-in process has printed its link and the status shows it."""
    t0 = time.time()
    while time.time() - t0 < secs:
        c = status_json(port)["cli_auth"]
        if c["signing_in"] and c["url"]:
            return
        time.sleep(0.2)
    raise SystemExit("capture_http: the status never showed the sign-in link")


PRE = {"signin_url": wait_signin_url}


def get_token(port):
    st, _, b = do(port, "GET", "/api/nudge-template", {}, None, None, None)
    return json.loads(b)["token"]


def status_json(port):
    st, _, b = do(port, "GET", "/api/status", {"Accept-Encoding": "identity"}, None, None, None)
    if st != 200:
        raise SystemExit(f"capture_http: GET /api/status answered {st}")
    return json.loads(b)


def delta_request(port, r, tries=20):
    """The page's poll: read the status, send each named version back, and keep the answer only when the server took the
    "unchanged" branch for every named parameter (a version can move between the read and the poll; try again)."""
    for _ in range(tries):
        j = status_json(port)
        params = {k: j[DELTA[k][0]] for k in r["delta"] if j.get(DELTA[k][0])}
        if len(params) != len(r["delta"]):
            time.sleep(0.5)
            continue
        q = "&".join(f"{k}={v}" for k, v in params.items())
        st, hd, b = do(port, "GET", f"/api/status?{q}", {"Accept-Encoding": "identity"}, None, None, None)
        body = json.loads(b)
        if st == 200 and all(DELTA[k][1](body) for k in r["delta"]):
            shown = "&".join(f"{k}=<{DELTA[k][0]}>" for k in r["delta"])
            return dict(r, path="/api/status?" + q, rec_path="/api/status?" + shown), st, hd, b
        time.sleep(0.5)
    raise SystemExit(f"capture_http: {r['name']}: the server never took the unchanged branch for {r['delta']}")


def fill(x, vals):
    if isinstance(x, str):
        for k, v in vals.items():
            x = x.replace("{" + k + "}", v)
        return x
    if isinstance(x, dict):
        return {k: fill(v, vals) for k, v in x.items()}
    if isinstance(x, list):
        return [fill(v, vals) for v in x]
    return x


def record(ctx, r, status, hd, b, route_key, extra_req_headers=None):
    ctx.now = time.time()
    path, _, q = (r.get("rec_path") or r["path"]).partition("?")
    out = {"method": r["method"], "path": ctx.text(path), "query": {k: v for k, v in sorted(urllib.parse.parse_qs(q).items())},
           "request": {"headers": {k: ctx.text(v) for k, v in sorted({**r["headers"], **({"Host": r["host"]} if r["host"] else {}),
                                                                       **(extra_req_headers or {})}.items())},
                       "body": r["body"] if r["raw"] is None else {"raw_len": len(r["raw"])}},
           "status": status, "http_version": hd[VERSION],
           "headers": {k: ctx.header(k, v, len(b)) for k, v in hd.items() if k != VERSION and k not in normalise.DROP_HEADERS}}
    enc = hd.get("content-encoding")
    if enc == "gzip":
        b = gzip.decompress(b)
    ct = hd.get("content-type", "")
    route_for_shape = "/api/" + path.split("/api/", 1)[1].split("/")[0] if path.startswith("/api/") else None
    shape_key = path if (path in normalise.SHAPE_PATHS or path in normalise.ROUTE_KEYS) else None
    if ct.startswith("application/json") or ct.startswith("application/manifest+json"):
        try:
            out["body_json"] = ctx.json(json.loads(b), shape_key)
        except ValueError:
            raise SystemExit(f"capture_http: {r['name']}: content-type says JSON but the body is not")
    elif ct.startswith("text/") or ct.startswith("application/javascript") or ct.startswith("image/svg"):
        t = ctx.text(b.decode("utf-8"))
        if len(t) > 20000:
            out["body_sha256"], out["body_len"] = hashlib.sha256(t.encode()).hexdigest(), len(t.encode())
        else:
            out["body_text"] = t
    else:
        out["body_sha256"], out["body_len"] = hashlib.sha256(b).hexdigest(), len(b)
    return out


def source_routes(src):
    """Every route string in cmd_serve's handler class, found by pattern in the server source."""
    text = (Path(src) / "job.py").read_text()
    a = text.index("    class H(ServeMixin, BaseHTTPRequestHandler):")
    b = text.index("ThreadingHTTPServer((a.host, a.port), H)")
    body = text[a:b]
    found = set()
    found.update(re.findall(r'path == "(/[^"]*)"', body))
    for m in re.findall(r'path in \(([^)]*)\)', body):
        found.update(re.findall(r'"(/[^"]*)"', m))
    found.update(re.findall(r'startswith\("(/[^"]*)"\)', body))
    found.update(re.findall(r'fullmatch\(r"(/[^"]*)"', body))
    if "in ICONS" in body:
        found.add("ICONS")
    if "JOB_ACTION_RE.fullmatch" in body:
        found.add("JOB_ACTION_RE")
    return found


def check_routes(src):
    covered = {s for _, srcs, _, _ in ROUTES for s in srcs}
    missing = sorted(source_routes(src) - covered)
    if missing:
        raise SystemExit("capture_http: routes in the server source that ROUTES does not list:\n  " + "\n  ".join(missing))
    unused = sorted(covered - source_routes(src))
    if unused:
        raise SystemExit("capture_http: ROUTES lists strings the server source no longer has:\n  " + "\n  ".join(unused))


def write_routes_md(path, counts, captured_by_route, skipped_parts):
    part = sorted({k for k, _, _ in skipped_parts})
    unknown = [k for k in part if k not in {r[0] for r in ROUTES}]
    if unknown:
        raise SystemExit(f"capture_http: SKIPPED_PARTS names routes not in ROUTES: {unknown}")
    full = len(ROUTES) - len(part)
    lines = ["# Routes of `job.py serve` (Python workstation)", "",
             "Generated by `capture_http.py` from the route list in its source (`ROUTES`), which the script checks against the server source "
             "(`cmd_serve`, handler class `H`: `do_GET`, `post`) on every run: a route in the source that `ROUTES` lacks stops the run.", "",
             f"Totals: **{len(ROUTES)} routes found**; **{full} captured in full**; **{len(part)} captured in part** (the part not captured is in "
             f"\"Route parts skipped\"); **0 skipped whole**. {counts} golden files in `golden/` (those of the dropped features' routes in `golden/dropped/`).", "",
             "| # | route | source pattern(s) | status | golden files | note |", "|---|---|---|---|---|---|"]
    for i, (k, srcs, skip, note) in enumerate(ROUTES, 1):
        n = captured_by_route.get(k, 0)
        st = "captured in part" if k in part else "captured"
        lines.append(f"| {i} | `{k}` | {', '.join('`' + s + '`' for s in srcs) or 'the fallthrough'} | {st} | {n} | {note} |")
    lines += ["", "## Route parts skipped", "", "| route | part not captured | reason |", "|---|---|---|"]
    lines += [f"| `{k}` | {a} | {b} |" for k, a, b in skipped_parts]
    lines += ["", "## What a golden file holds", "",
              "`method, path, query, request{headers, body}, status, http_version, headers` (every response header except Date, Server and Connection), "
              "then one of `body_json`, `body_text`, or `body_sha256` + `body_len` (binary, or text over 20000 characters). Volatile values are "
              "replaced by the rules in `normalise.py`; a placeholder keeps the value's type (`<pid:int>`), a date keeps its format and its "
              "offset from the capture day. A `_conditional` file repeats the request with the first answer's ETag as If-None-Match "
              "(the server must answer 304).", "",
              "## Host-dependent parts of `/api/status`", "",
              "The blocks `machine` (with `disks` and `gpu`), `unmanaged`, the list `history`, `agents_perf.calls` and the live numbers of `projects` "
              "(`cpu_now`, `mem`, `unmanaged_cpu`) are live readings: their values are reduced to their type (`<num:int>`, `<num:float>`, `<str>`; rule R8), their key names and nesting stay, "
              "and a list of objects keeps one element per distinct shape. The capture runs the server with a fake idle /proc/stat and no GPU. "
              "A server under test must send the same key names and value types. The `plan_usage` block is left out of the recorded status: a "
              "background reading adds it only in some runs (normalise.DROP_KEYS).", "",
              "## Goldens re-recorded in stage 3", "",
              "Each is the answer of the same Python commit (36e2476); only what is recorded changed. (1) `001_root`, `003_index_html`, `004_index_gzip`, `009_map_js`: "
              "the Python server serving the edited page (`plan/page_edit/removed.md`; the page of the six dropped features removed), "
              "recorded on a scratch commit that is 36e2476 plus `web/index.html` and `web/map.js` (stage 3 fix round 2: re-recorded again after the service-worker removal and the removal of machine paths from the page). The Rust server embeds the edited page, so the unedited "
              "page's body hash could no longer match. (2) The status files (`050` to `060`, `153`, `156`, `158`, `225`): the `projects` block is "
              "no longer masked as a whole (only its live numbers), and `plan_usage` is left out; both close findings of `plan/scope.md`. "
              "No other golden file changed.", ""]
    Path(path).write_text("\n".join(lines))


def scan_leaks(out):
    """Fail loudly if a golden file holds a path under the home folder or the Windows mount, a Windows user folder, or the user's account name."""
    home = os.path.expanduser("~")
    bad = [home, WINMNT, "/Users/", "\\Users\\", os.path.basename(home) + "@"]
    for f in sorted(Path(out).glob("*.json")):
        t = f.read_text()
        for b in bad:
            if b in t:
                raise SystemExit(f"capture_http: {f.name} contains {b!r}; add a normalisation rule")


def compare(out, ref, allow_other_commit):
    """0 when every file in `out` equals the file of the same name in `ref` (and no file is missing or extra); 3 on a difference;
    2 when `ref` was taken from another Python commit and allow_other_commit is not set."""
    out, ref = Path(out), Path(ref)
    c_out = json.loads((out / "_source.json").read_text())["python_workstation_commit"]
    try:
        c_ref = json.loads((ref / "_source.json").read_text())["python_workstation_commit"]
    except OSError:
        raise SystemExit(f"capture_http: {ref} has no _source.json: not a golden set")
    if c_out != c_ref and not allow_other_commit:
        print(f"capture_http: the golden set {ref} was taken from commit {c_ref}, this capture from {c_out}; pass --allow-other-commit to compare anyway", file=sys.stderr)
        return 2
    # the files of the dropped features' routes are kept in ref/dropped/ (design section 6) and belong to the same set
    refs = {f.name: f for f in list(ref.glob("*.json")) + list((ref / "dropped").glob("*.json"))}
    names = sorted({f.name for f in out.glob("*.json")} | set(refs))
    diff = [n for n in names if not (out / n).exists() or n not in refs or (out / n).read_bytes() != refs[n].read_bytes()]
    for n in diff:
        why = "missing in the new capture" if not (out / n).exists() else "not in the golden set" if n not in refs else "differs"
        print(f"capture_http: {n}: {why}", file=sys.stderr)
    print(f"compared {len(names)} files against {ref}: {len(diff)} differ")
    return 3 if diff else 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", required=True, help="folder for the golden files (made; must be empty or absent)")
    ap.add_argument("--server-cmd", default=os.environ.get("COMPAT_SERVER_CMD"), help="server command (default: python3 <clone>/job.py serve)")
    ap.add_argument("--update-golden", action="store_true", help="allow --out to be the golden folder, and write ROUTES.md next to this script")
    ap.add_argument("--compare", help="after the capture, compare with this golden folder (exit 3 on a difference, 2 for another commit)")
    ap.add_argument("--allow-other-commit", action="store_true", help="compare with --compare even when it was taken from another Python commit")
    ap.add_argument("--src", help="use this checkout of the Python workstation instead of a fresh clone (it is modified: apps.json)")
    ap.add_argument("--keep", action="store_true", help="keep the scratch folder")
    a = ap.parse_args()
    # the capture mounts its fixture over the home folder, so a source there is gone once the server starts
    if a.src and (Path(a.src).resolve() == Path(os.path.expanduser("~")).resolve() or Path(os.path.expanduser("~")).resolve() in Path(a.src).resolve().parents):
        raise SystemExit(f"capture_http: --src {Path(a.src).resolve()} is under the home folder, which the capture hides; copy it elsewhere")
    out = Path(a.out).resolve()
    if out == GOLDEN.resolve() and not a.update_golden:
        raise SystemExit(f"capture_http: {out} is the golden folder; pass --update-golden to overwrite it")
    if out.exists() and any(out.iterdir()):
        raise SystemExit(f"capture_http: {out} is not empty")
    out.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="compat_http_"))
    srv, rc = None, 0
    try:
        if a.src:
            src = Path(a.src).resolve()
            if src == py_root():
                raise SystemExit("capture_http: --src is the COMPAT_PY_ROOT checkout itself; it must be a copy")
            head = subprocess.run(["git", "-C", str(src), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        else:
            src = tmp / "src"
            head = clone_source(src)
        fx = make_fixture_state.build(tmp / "fx")
        shutil.copy(fx / "aux" / "apps.json", src / "apps.json")
        check_routes(src)
        fonts = sorted(p.name for p in (src / "web" / "fonts").glob("*.woff2"))
        if not fonts:
            raise SystemExit("capture_http: no fonts in the clone's web/fonts")
        server_cmd = a.server_cmd or f"/usr/bin/python3 {shlex.quote(str(src / 'job.py'))} serve"
        port = free_port()
        srv = start_server(server_cmd, port, fx, tmp, src)
        wait_up(srv, port)
        warm(port)
        manifest = json.loads((fx / "manifest.json").read_text())
        ctx = normalise.Ctx(fx, src, tmp, port, manifest["jobs"], manifest["built"])
        n = 0
        by_route = {}
        away_return = time.strftime("%Y-%m-%d %H:%M", time.localtime(time.time() + 2 * 86400))
        for r in requests_table():
            r = dict(r)
            r["path"] = r["path"].replace("__FONT__", fonts[0][:-6])
            vals = {"away_return": away_return}
            if r["token"]:
                vals["token"] = get_token(port)
            if r["settle"]:
                settle_status(port)
            if r["pre"]:
                PRE[r["pre"]](port)
            if "{secret}" in json.dumps(r["headers"]):
                vals["secret"] = json.loads((fx / "state" / "connector" / "deliver.json").read_text())["secret"]
            hdrs = fill(r["headers"], vals)
            body = fill(r["body"], vals)
            if r["delta"]:
                r, status, hd, b = delta_request(port, r)
            else:
                status, hd, b = do(port, r["method"], r["path"], {**hdrs, **({"Accept-Encoding": "gzip"} if r["gz"] else {"Accept-Encoding": "identity"})},
                                   body, r["raw"], r["host"], r["v10"])
            n += 1
            rec = record(ctx, r, status, hd, b, r["route"])
            rec["request"]["headers"] = {k: ("<token>" if v == vals.get("token") else "<secret>" if v == vals.get("secret") else v)
                                         for k, v in rec["request"]["headers"].items()}
            rec["request"]["headers"]["Accept-Encoding"] = "gzip" if r["gz"] else "identity"
            (out / f"{n:03d}_{r['name']}.json").write_text(json.dumps(rec, indent=1, sort_keys=True) + "\n")
            by_route[r["route"]] = by_route.get(r["route"], 0) + 1
            if r["cond"] and "etag" in hd and status == 200:
                s2, h2, b2 = do(port, r["method"], r["path"], {**hdrs, "If-None-Match": hd["etag"], "Accept-Encoding": "gzip" if r["gz"] else "identity"},
                                body, r["raw"], r["host"], r["v10"])
                n += 1
                r2 = dict(r, name=r["name"] + "_conditional", headers={**hdrs, "If-None-Match": "<etag of the answer above>"})
                rec2 = record(ctx, r2, s2, h2, b2, r["route"])
                rec2["request"]["headers"]["Accept-Encoding"] = "gzip" if r["gz"] else "identity"
                (out / f"{n:03d}_{r2['name']}.json").write_text(json.dumps(rec2, indent=1, sort_keys=True) + "\n")
                by_route[r["route"]] += 1
        if ctx.unlisted:
            where = sorted({f"{rt or '(body)'}:{tr}" for rt, tr in ctx.unlisted})
            raise SystemExit("capture_http: numbers within 30 days of the clock under keys not in normalise.EPOCH_KEYS (list each key that "
                             "holds epoch time, or find why the number is there):\n  " + "\n  ".join(where))
        (out / "_source.json").write_text(json.dumps({"python_workstation_commit": head, "files": n}, indent=1) + "\n")
        unknown = [k for k, _, _, _ in ROUTES if k not in by_route]
        if unknown:
            raise SystemExit(f"capture_http: routes with no request: {unknown}")
        scan_leaks(out)
        if out != GOLDEN.resolve():
            write_routes_md(out / "ROUTES.md", n, by_route, SKIPPED_PARTS)
        if a.update_golden:
            write_routes_md(HERE / "ROUTES.md", n, by_route, SKIPPED_PARTS)
        print(f"captured {n} files in {out}; {len(ROUTES)} routes; commit {head}")
        if a.compare:
            rc = compare(out, a.compare, a.allow_other_commit)
    finally:
        if srv:
            stop_server(srv)
        if a.keep:
            print("scratch kept:", tmp, file=sys.stderr)
        else:
            shutil.rmtree(tmp, ignore_errors=True)
    sys.exit(rc)


if __name__ == "__main__":
    main()
