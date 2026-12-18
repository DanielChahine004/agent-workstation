#!/usr/bin/env python3
"""Calls the phone connector's tool functions (connector.py, read only) against a running Rust `job serve`, and prints one JSON list.

    live_tools.py PY_ROOT PORT STATE_DIR TRANSCRIPT

PY_ROOT: the Python workstation checkout that holds connector.py. PORT: the Rust server (scratch state, never 8765). STATE_DIR: its state
folder (the connector's files are in STATE_DIR/connector). TRANSCRIPT: the session transcript the reply tool reads, appended to here.
The three tools that read the Python sampler (jobs, agents, questions) are given the Rust status instead: they never call the dashboard's
routes, so the switch does not touch them. The picture tool needs a headless browser and is not called.
"""
import json
import sys
import time
import urllib.request
from pathlib import Path

py_root, port, state, transcript = sys.argv[1], sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4])
sys.path.insert(0, py_root)
sys.dont_write_bytecode = True
import connector as C  # noqa: E402

live = f"http://127.0.0.1:{port}"
d = state / "connector"
op = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http(method, path, body=None, headers=None):
    rq = urllib.request.Request(live + path, data=None if body is None else json.dumps(body).encode(), method=method,
                                headers={"X-Requested-By": "jobs-dashboard", "Content-Type": "application/json", **(headers or {})})
    try:
        with op.open(rq, timeout=30) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"null")


out = []


def rec(tool, params, text, is_error, outcome=None, **more):
    out.append(dict(tool=tool, params=params, is_error=bool(is_error), outcome=outcome, text=text[:400], **more))


# 1. "Voice may act" on, through the page's own route (the token comes from the nudge template)
tok = http("GET", "/api/nudge-template")[1]["token"]
code, v = http("POST", "/api/connector/act", {"on": True, "token": tok}, {"Sec-Fetch-Site": "same-origin"})
rec("act_on", {}, json.dumps(v), code != 200, str(code))

status_now = lambda: C.fetch_status(live)


def call_tool(name):
    st = status_now()
    if name == "agents_status":
        return {"agents": st.get("agents") or [], "agent_collisions": st.get("agent_collisions")}
    if name == "questions_status":
        return {"open": []}
    return st


c = C.Connector("https://example.invalid/mcp", d, call_tool, picture=lambda view: [{"type": "text", "text": "not taken"}], status_get=status_now,
                deliver=C.deliver_via_dashboard(d, live), reply=C.reply_via_dashboard(d, live), files=C.file_via_dashboard(d, live),
                chat_get=lambda: C.fetch_chat(live), route_get=lambda p, q: C.fetch_route(p, q, live))

PARAMS = {"file": {"path": "alpha/readme.txt"}, "files": {"folder": "alpha"}, "project_page": {"project": "alpha"},
          "pull_request": {"repo": "o/r", "number": 1}, "job_log": {"id": "0101-100000-aaa1"}}
for ent in C.REGISTRY:
    name = ent["name"]
    if name in ("picture", "reply") or not ent["voice"]:
        continue
    lg = {}
    content, err = c.serve(name, PARAMS.get(name, {}), lg)
    rec(name, PARAMS.get(name, {}), content[0]["text"], err, lg.get("outcome"))
for name in ("setup", "apps", "uploads", "workflows"):
    pass

# list_features: every entry, with the views that are not served
lf = c.list_features()
rec("list_features", {}, json.dumps(lf)[:400], False, None, n=len(json.dumps(lf)))

# 2. the acting tool: a read-back and a code, then the code
lg = {}
text, err = c.message_session({"session": "Alpha session", "text": "hello from the phone"}, "client-1", lg)
rec("message_session (read-back)", {"session": "Alpha session"}, text, err, lg.get("outcome"))
codeword = text.rsplit("confirm:", 1)[-1].strip()
lg = {}
text, err = c.message_session({"confirm": codeword}, "client-1", lg)
rec("message_session (confirm)", {"confirm": "<code>"}, text, err, lg.get("outcome"))

# 3. the reply: the session answers in its transcript; the tool finds the answer through the dashboard
items = (json.loads((d / C.DELIVERIES_FILE).read_text()) or {}).get("items") or []
if items:
    now = time.time()
    iso = lambda t: time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(t)) + ".000Z"
    with open(transcript, "a") as f:
        f.write(json.dumps({"type": "user", "timestamp": iso(now), "message": {"content": items[-1]["text"]}}) + "\n")
        f.write(json.dumps({"type": "assistant", "timestamp": iso(now + 1), "message": {"stop_reason": "end_turn",
                                                                                        "content": [{"type": "text", "text": "Got it, thanks."}]}}) + "\n")
    lg = {}
    text, err = c.session_reply({"id": items[-1]["id"], "wait_s": 5}, lg)
    rec("reply", {"id": items[-1]["id"]}, text, err, lg.get("outcome"))
else:
    rec("reply", {}, "no delivery was recorded", True, "no_delivery")

print(json.dumps(out))
