#!/usr/bin/env python3
"""Run the HTTP requests of the routes the Rust server builds against it and compare the answers with the Python golden files.

    COMPAT_PY_ROOT=<Python workstation checkout> rust_compare.py --server-cmd "<job binary> serve" [--golden DIR] [--out DIR] [--keep]

The same fixture, private namespace, requests and normalisation rules as capture_http.py (this script imports them). Which routes
are strict and which are dropped is read from compat/strict.toml. For each request the golden file of the same name is the
reference (the files of dropped routes live in DIR/dropped/).
  - a strict route: its files must match exactly (status, status line phrase, headers except Date, Server and Connection, body);
  - a dropped route (design section 6): the request is sent and must answer 404 (403 for a foreign Host: the Host check comes first);
  - `GET /api/status`: the keys the Rust server sends must match; a golden key it does not send is "dropped" (design section 6) or
    "not yet built" (stage 4 and later); a key it sends that the golden lacks is a difference;
  - any other route: "dropped" (design section 6) or "not yet built", counted and listed, never failed.
Exit 0: every strict file matches. Exit 3: a difference (printed). Exit 1: the capture itself failed (a crash is never a difference).
The golden must come from the Python commit the pinned checkout (COMPAT_PY_ROOT, or --src) is at.
"""
import argparse
import gzip
import http.client
import json
import os
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import capture_http as ch  # noqa: E402
import make_fixture_state  # noqa: E402
import normalise  # noqa: E402

STRICT = tomllib.loads((HERE.parent / "strict.toml").read_text())["http"]
# route numbers (ROUTES.md): strict = built by the Rust server so far; dropped = features left out (design section 6, plan/scope.md)
BUILT_NUMS = set(STRICT["strict_routes"])
DROPPED = set(STRICT["dropped_routes"])
# requests listed under a built route that really exercise another route
OTHER_ROUTE = {
    "tailnet_host": "answers GET /api/nudge-template (route 27, stage 4); the Host rule it shows is tested in the unit tests",
}
# a 304 answer: tiny_http always writes `Content-Length: 0`, Python writes none (design section 11, question 4); the header is not compared there
# status keys under a built key that a later stage adds
NESTED_NOT_YET = set()
# keys the Rust server adds on purpose (a record it writes names the unit prefix of the tool that starts it; Python ignores the key)
# Values that differ from Python's on purpose (25 Dec 2026; no golden holds such a case): `agents[].project_label` comes from the
# session's correspondence.md heading, roster row, start folder and edited files (src/agents/scan.rs `placed`), where Python took the
# project most named by the last 30 minutes' calls, reads included; a job started in a git worktree has its main checkout's project,
# where Python took the first folder below the project root (`.worktrees`).
# `jobs[].project_label`: the page names a job's project by the same label as the session cards (Python sends none)
# `vpn`: the VPN's uptime, sent only with `[vpn]` in the config (Python has no such reading)
# and `Vary: Accept-Encoding` on every text answer over 1 KiB, which the Rust server compresses (19 Dec 2026: answers to a phone go compressed)
EXTRA_OK = {"jobs[].unit_prefix", "jobs[].project_label", "vpn", "nudge.parking", "headers.vary", "machine.disks.floor", "machine.disks.warn", "machine.disks.warned"}  # plan/scope.md rows 17 and 15
# the code a job ran (src/run/commit.rs): the Python build never recorded it
EXTRA_OK |= {"jobs[].commit", "jobs[].dirty", "jobs[].commit_why", "jobs[].commit_read", "jobs[].commit_submitted", "jobs[].dirty_submitted"}
# a --gpu job's GPU-busy share and idle mark (src/run/gpuidle.rs): the Python build keeps only `gpu_busy_sec`
EXTRA_OK |= {"jobs[].gpu_share", "jobs[].gpu_idle", "jobs[].gpu_idle_noted"}
# whether the job's state is an end state, so a reader keeps no list of its own
EXTRA_OK |= {"jobs[].has_ended"}
EXTRA_OK |= {"headers.etag"}  # plan/specs/pollcost.md: the status names its build, and a client that holds it gets a 304
# the runs a chain reaches that `jobs` no longer lists: the Python build sent none
EXTRA_OK |= {"refs"}
# named slots and the idle mark (src/run/slots.rs, src/run/quiet.rs): the Python build had neither
EXTRA_OK |= {"jobs[].slot_ask", "jobs[].slot_held", "jobs[].slot_wait", "jobs[].slot_queued_at", "jobs[].idle", "jobs[].idle_note"}
# why a waiting job stays on this PC (src/run/notmoved.rs): the Python build never recorded it
EXTRA_OK |= {"jobs[].not_moved"}
# the bytes a job read and wrote (src/run/diskio.rs): the Python build never recorded them
EXTRA_OK |= {"jobs[].written_bytes", "jobs[].read_bytes", "jobs[].io_source", "jobs[].io_misses", "jobs[].io_unmeasured"}
# the version of the job list, for `jobs_delta`: the Python build sent every job
EXTRA_OK |= {"jobs_ver"}
# the pull-request review page: the version of GET /api/reviews and /api/review/<name>
EXTRA_OK |= {"reviews_ver"}
# job run --check --expect-fail (plan/specs/expectfail.md): the Python build has no such flag
EXTRA_OK |= {"jobs[].expect_fail", "jobs[].expected_no"}
# the finished tap-answered questions (src/web/voice_question.rs): the Python build had no tap answer
EXTRA_OK |= {"questions.answered"}
# the one list of what waits on the user (src/web/waiting.rs): the Python build listed the correspondence items only
EXTRA_OK |= {"waiting[].kind", "waiting[].since", "wait_notices", "agents[].user_waits"}
# a local session that is gone without ending on purpose: the Python build had no local sessions
EXTRA_OK |= {"agents[].stopped", "agents[].turn_failed"}
# the slow parts the Rust server builds so far: `slow_keys` lists these and no others (the golden lists the later stages' too)
SLOW_BUILT = {"auto_held", "agent_collisions", "away", "nudge", "wait_pill", "waiting", "upstream", "cli_auth"}
# the time the nudge's wait ends and a parked session was parked: the page counts from them
EXTRA_OK |= {"nudge.wait_until", "nudge.parked[].t"}
# the People page (src/web/people.rs): the Python build had none
EXTRA_OK |= {"people_ver", "people_open"}
DROPPED_STATUS = {"approvals", "approvals_skipped", "calendar", "scheduled", "workflows", "connector", "voice"}
# status keys of later stages: none now (every kept stage is built). Any golden key the Rust server does not send is a difference.
NOT_YET_STATUS = set()
RUN_DELTAS = {"status_delta_have", "status_delta_shave", "status_delta_ahave", "status_delta_pdv", "status_delta_phave", "status_delta_ghave", "status_delta_all"}


def route_numbers():
    return {k: i + 1 for i, (k, _, _, _) in enumerate(ch.ROUTES)}


def wait_up(p, port, secs=60):
    t0 = time.time()
    while time.time() - t0 < secs:
        if p.poll() is not None:
            raise SystemExit(f"rust_compare: the server exited with {p.returncode}; see its log")
        try:
            st, _, _ = ch.do(port, "GET", "/manifest.webmanifest", {}, None, None, None)
            if st == 200:
                return
        except OSError:
            pass
        time.sleep(0.3)
    raise SystemExit(f"rust_compare: the server did not answer within {secs} s")


def warm_storage(port, secs=300):
    """Wait until the background scans of the storage views have delivered their first answers (the Workspaces scan and its folder
    sizes, the `du` of the WSL disk, one answer per Windows drive), so the comparison does not race them. The Python capture waits
    the same way (capture_http.warm); a route that answers from a lazy scan is compared only after that scan."""
    t0 = time.time()
    why = ""
    while time.time() - t0 < secs:
        st, _, b = ch.do(port, "GET", "/api/workspaces", {"Accept-Encoding": "identity"}, None, None, None)
        ws = json.loads(b) if st == 200 else {}
        st, _, b = ch.do(port, "GET", "/api/status", {"Accept-Encoding": "identity"}, None, None, None)
        d = json.loads(b)["machine"].get("disks") or {} if st == 200 else {}
        scans = d.get("scans") or {}
        if ws.get("t") is None or ws.get("sized_t") is None:
            why = "the Workspaces scan has not ended"
        elif d.get("breakdown") is None:
            why = "the du scan of the WSL disk has not ended"
        elif not all(v["name"] in scans and ("error" in scans[v["name"]] or "t" in scans[v["name"]]) for v in d.get("volumes") or []):
            why = f"a Windows drive scan has not answered: {scans}"
        else:
            return
        time.sleep(1)
    raise SystemExit(f"rust_compare: the storage scans did not finish within {secs} s: {why}")


# The interpreter the Python workstation runs on (capture_http's default server command): its `http.server` decides the phrases of the
# status lines the Rust server must write. The phrase of a status differs between Python versions ("Request Entity Too Large" up to 3.12,
# "Content Too Large" from 3.13), so the table comes from this interpreter and never from the one that runs this script.
SERVER_PYTHON = "/usr/bin/python3"


def python_phrases():
    """{status: phrase} of `BaseHTTPRequestHandler.responses` under SERVER_PYTHON."""
    code = "import http.server, json; print(json.dumps({str(k): v[0] for k, v in http.server.BaseHTTPRequestHandler.responses.items()}))"
    r = subprocess.run([SERVER_PYTHON, "-I", "-c", code], capture_output=True, text=True)
    if r.returncode:
        raise SystemExit(f"rust_compare: cannot read the status phrases from {SERVER_PYTHON}: {r.stderr.strip()}")
    return {int(k): v for k, v in json.loads(r.stdout).items()}


def reason_of(port, probe, v10=False):
    """(status, reason phrase, HTTP version of the status line: 10 or 11) for a request sent again: capture_http's `do`, which the goldens
    come from, does not return the phrase."""
    method, path, headers, body, raw, host = probe
    h = dict(headers)
    h["Host"] = host or f"{ch.HOST}:{port}"
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    if method == "POST" and data is None:
        data = b""
    if data is not None and "Content-Type" not in h and raw is None:
        h["Content-Type"] = "application/json"
    c = http.client.HTTPConnection(ch.HOST, port, timeout=60)
    if v10:
        c._http_vsn, c._http_vsn_str = 10, "HTTP/1.0"
    c.request(method, path, body=data, headers=h)
    r = c.getresponse()
    r.read()
    c.close()
    return r.status, r.reason, r.version


FRAMING_BODY = b'{"on": false}\r\n'   # 15 bytes


def framing_answers(port, content_length):
    """Send `POST /api/auto-held` with this Content-Length value and a 15-byte body, then a pipelined `GET /manifest.webmanifest`
    (Connection: close); return the status codes of the answers on the connection."""
    head = (f"POST /api/auto-held HTTP/1.1\r\nHost: {ch.HOST}:{port}\r\nX-Requested-By: jobs-dashboard\r\n"
            f"Content-Type: application/json\r\nContent-Length: {content_length}\r\n\r\n").encode("latin-1")
    tail = f"GET /manifest.webmanifest HTTP/1.1\r\nHost: {ch.HOST}:{port}\r\nConnection: close\r\n\r\n".encode()
    s = socket.create_connection((ch.HOST, port), timeout=30)
    s.sendall(head + FRAMING_BODY + tail)
    raw = b""
    try:
        while chunk := s.recv(65536):
            raw += chunk
    except socket.timeout:
        pass   # the server kept the connection open: the answers so far are what it sent
    s.close()
    return [int(m) for m in re.findall(rb"HTTP/1\.1 (\d{3}) ", raw)]


def framing_probes(port):
    """(name, [differences]) per Content-Length value. The oracle is Python's own `int()`, which the Python server uses: a value
    int() reads as 15 frames the 15-byte body (both answers come back); a value int() refuses is answered 400 and the connection
    closes, so the body is never read as the next request (one answer only)."""
    out = []
    # the last value is two Content-Length lines (0 and 15): Python reads the first and keeps the connection; the Rust server answers 400 and
    # closes (plan/scope.md row 7), which is what `int()` refusing the whole text happens to give here too
    for cl in ["15", "+15", "1_5", " 15", "abc", "1.5", "0x10", "--1", "1__5", "_15", "15_", "1 5", "15kb", "0\r\nContent-Length: 15"]:
        try:
            ok = int(cl) == 15
        except ValueError:
            ok = False
        codes = framing_answers(port, cl)
        if ok:
            bad = [f"answers {codes}, int({cl!r}) = 15 so the body is framed and both requests are answered"] if len(codes) != 2 or codes[1] != 200 else []
        else:
            bad = [f"answers {codes}, int({cl!r}) is refused so the answer is one 400 and the connection closes"] if codes != [400] else []
        out.append((f"Content-Length {cl!r}", bad))
    return out


def diff(new, old, path, out, nested_ok):
    """Differences between the new and the golden JSON as lines; keys a later stage adds are skipped when listed in nested_ok."""
    if type(new) != type(old):
        out.append(f"{path or '/'}: {json.dumps(new)[:80]} is a {type(new).__name__}, the golden has {json.dumps(old)[:80]} ({type(old).__name__})")
    elif isinstance(new, dict):
        for k in sorted(set(new) | set(old)):
            p = f"{path}.{k}" if path else k
            if k not in old:
                if re.sub(r"\[\d+\]", "[]", p) not in EXTRA_OK:
                    out.append(f"{p}: sent by the Rust server, not in the golden")
            elif k not in new:
                if p not in nested_ok:
                    out.append(f"{p}: in the golden, not sent")
            else:
                diff(new[k], old[k], p, out, nested_ok)
    elif isinstance(new, list):
        if len(new) != len(old):
            out.append(f"{path}: {len(new)} items, the golden has {len(old)}")
        for i, (a, b) in enumerate(zip(new, old)):
            diff(a, b, f"{path}[{i}]", out, nested_ok)
    elif new != old:
        out.append(f"{path}: {json.dumps(new)[:80]} != golden {json.dumps(old)[:80]}")


def compare_one(rec, gold, is_status):
    """(differences, status keys not sent by the Rust server: [(key, 'dropped'|'not yet built')])."""
    out, missing = [], []
    if rec.get("status") == 304 and gold.get("status") == 304:
        # tiny_http always writes `Content-Length: 0` on a 304; Python writes none (design section 11, question 4)
        rec["headers"].pop("content-length", None)
        gold["headers"].pop("content-length", None)
    if is_status and "body_json" in rec and "body_json" in gold:
        nb, gb = rec["body_json"], gold["body_json"]
        # a golden that answers a held slow version carries none of the slow parts; `questions` was not one of Python's
        if "slow_keys" in gb and not SLOW_BUILT & set(gb) and "questions" not in nb:
            gb = {k: v for k, v in gb.items() if k != "questions"}
        for k in sorted(set(gb) - set(nb)):
            if k in DROPPED_STATUS:
                missing.append((k, "dropped"))
            elif k in NOT_YET_STATUS:
                missing.append((k, "not yet built"))
            else:
                out.append(f"{k}: in the golden, not sent (not a dropped key, not a key of a later stage)")
        gb = {k: v for k, v in gb.items() if k in nb}
        if "slow_keys" in gb:
            gb["slow_keys"] = sorted([k for k in gb["slow_keys"] if k in SLOW_BUILT] + ["questions"])
        if isinstance(gb.get("history"), list) and isinstance(nb.get("history"), list):
            # the fake CPU counter makes a sample read 0 % or 100 % busy by chance: the shapes sent must be among the golden's
            for i, h in enumerate(nb["history"]):
                if h not in gb["history"]:
                    out.append(f"history[{i}]: shape {json.dumps(h)[:100]} is none of the golden's {len(gb['history'])} shapes")
            gb["history"] = nb["history"] = []
        r2, g2 = {x: y for x, y in rec.items() if x != "body_json"}, {x: y for x, y in gold.items() if x != "body_json"}
        diff(r2, g2, "", out, set())
        diff(nb, gb, "", out, NESTED_NOT_YET)
    else:
        diff(rec, gold, "", out, set())
    return out, missing


def tail_lines(skipped, differ):
    """The closing lines, `skipped` [(request, route number, why)] and `differ` [(request, lines)]: each count with its names,
    and the differing requests last, so a caller that shows only the tail (a gate) still names them."""
    names = [f"{nm} (route {n})" if why == "not yet built" else f"{nm} (route {n}: {why})" for nm, n, why in skipped]
    out = [f"requests not yet built: {len(names)}" + (": " + ", ".join(names) if names else "")]
    if differ:
        out.append(f"DIFFERENT in {len(differ)}: " + ", ".join(nm for nm, _ in differ))
    return out


# the in-server timers (web/server.rs `timer_table`, web/upstream/handlers.rs); test_rust_compare.py holds this list to the source
TIMERS = ("health", "update", "backup", "away-nudge", "upstream")


def quiet_timers(state, now):
    """Stamp every timer as run a day ahead, so none fires while requests are compared: the Python server of the goldens ran none,
    and a run that crossed :00, :15, :30 or :45 had the upstream poll rewrite the fixture (`upstream.watched: 0 != golden 2`)."""
    (state / "timers.json").write_text(json.dumps({name: {"last": now + 86400} for name in TIMERS}))


def conditional(ask, tag, tries=3):
    """`ask(tag)` -> (status, headers, body) of a conditional request. A 200 under another tag means the version moved between
    the two requests (the usage breakdown is made again every minute, so a slow run meets that): ask again with the new tag, the
    way the page does. A 200 under the tag that was sent, or a tag that moves every time, is left to differ."""
    for _ in range(tries):
        st, h, b = ask(tag)
        if st != 200 or h.get("etag") in (None, tag):
            break
        tag = h["etag"]
    return st, h, b


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--server-cmd", default=os.environ.get("COMPAT_SERVER_CMD"), required=not os.environ.get("COMPAT_SERVER_CMD"))
    ap.add_argument("--golden", default=str(ch.GOLDEN))
    ap.add_argument("--out", help="keep the new files here (made; must be empty or absent)")
    ap.add_argument("--src", help="the Python checkout at the golden's commit (default: a clone of COMPAT_PY_ROOT at that commit)")
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args()
    golden = Path(a.golden)
    gold_commit = json.loads((golden / "_source.json").read_text())["python_workstation_commit"]
    tmp = Path(tempfile.mkdtemp(prefix="rust_compare_"))
    srv = None
    results = {"match": [], "differ": [], "skipped": [], "dropped": [], "phrase_ok": [], "phrase_skipped": [], "framing_ok": []}
    status_missing = {}
    try:
        if a.src:
            src = Path(a.src).resolve()
            for f in ("index.html", "map.js", "sw.js"):   # a source built before the last page change: every page answer would differ
                if (src / "web" / f).read_bytes() != (Path(__file__).resolve().parents[2] / "web" / f).read_bytes():
                    sys.exit(f"rust_compare: {src}/web/{f} is not this checkout's web/{f}: run compat/http/rerecord_index.sh and pass its src")
        else:
            src = tmp / "src"
            subprocess.run(["git", "clone", "-q", "--no-hardlinks", str(ch.py_root()), str(src)], check=True)
            subprocess.run(["git", "-C", str(src), "checkout", "-q", gold_commit], check=True)
        head = subprocess.run(["git", "-C", str(src), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        if head != gold_commit:
            raise SystemExit(f"rust_compare: the checkout is at {head}, the golden at {gold_commit}")
        fx = make_fixture_state.build(tmp / "fx")
        quiet_timers(fx / "state", time.time())
        # The Rust server takes the bug ledger as a command line (config `bugs_ledger_cmd`), where Python takes a script path and runs
        # it with its own interpreter: the same stub, run with python3. It is told where the stand-in claude is (Python has the path in
        # its source); a folder next to it is its working folder.
        cexe = ch.claude_exe_path(src)
        env_file = fx / "env.json"
        env = json.loads(env_file.read_text())
        env["JOB_BUGS_LEDGER"] = f"{SERVER_PYTHON} {env['JOB_BUGS_LEDGER']}"
        env["JOBS_CLAUDE_EXE"] = cexe
        env["JOB_CLAUDE_WIN_CWD"] = os.path.join(os.path.dirname(cexe), "qm")
        env["JOB_NUDGE_WIN_CWD"] = os.path.join(os.path.dirname(cexe), "qm")
        # with the Windows claude named, the Claude homes must be named too (the breakdown says so otherwise): inside the capture's private
        # mount the real home is the fixture home
        env["JOB_CLAUDE_HOMES"] = os.path.join(os.path.expanduser("~"), ".claude")
        # Python wakes the session of its built-in default id; Rust has no default id (a machine's session), so the capture names a made-up one
        env["JOB_UPSTREAM_WAKE_SESSION"] = "00000000-0000-4000-8000-000000000015"
        env_file.write_text(json.dumps(env))
        shutil.copy(fx / "aux" / "apps.json", src / "apps.json")
        port = ch.free_port()
        srv = ch.start_server(a.server_cmd, port, fx, tmp, src)
        wait_up(srv, port)
        t0 = time.time()   # the first sign-in check (the stand-in claude) has answered: `logged_in` is no longer null (the golden says false)
        while True:
            st, _, b = ch.do(port, "GET", "/api/status", {"Accept-Encoding": "identity"}, None, None, None)
            if st == 200 and (json.loads(b).get("cli_auth") or {}).get("logged_in") is not None:
                break
            if time.time() - t0 > 60:
                raise SystemExit("rust_compare: the sign-in check never answered")
            time.sleep(0.3)
        while True:   # the usage breakdown has read the (empty) Claude session folders, as capture_http's warm-up waits for
            st, _, b = ch.do(port, "GET", "/api/usage-breakdown", {"Accept-Encoding": "identity"}, None, None, None)
            if st == 200 and json.loads(b).get("ready") is True:
                break
            if time.time() - t0 > 60:
                raise SystemExit("rust_compare: the usage breakdown never became ready")
            time.sleep(0.3)
        while True:   # the first embed check of the link tiles has answered: `embed` is no longer null (the golden says false)
            st, _, b = ch.do(port, "GET", "/api/apps", {"Accept-Encoding": "identity"}, None, None, None)
            if st == 200 and all(t.get("embed_why") != "not checked yet" for t in json.loads(b)):
                break
            if time.time() - t0 > 60:
                raise SystemExit("rust_compare: the first embed check never answered")
            time.sleep(0.3)
        warm_storage(port)
        manifest = json.loads((fx / "manifest.json").read_text())
        ctx = normalise.Ctx(fx, src, tmp, port, manifest["jobs"], manifest["built"])
        out_dir = Path(a.out) if a.out else tmp / "out"
        out_dir.mkdir(parents=True, exist_ok=True)
        nums = route_numbers()
        gfiles = {re.sub(r"^\d{3}_", "", f.name)[:-5]: f for f in list(golden.glob("*.json")) + list((golden / "dropped").glob("*.json")) if f.name != "_source.json"}
        probes = {}   # status -> the first strict request that got it, sent again for the status-line phrase
        away_return = time.strftime("%Y-%m-%d %H:%M", time.localtime(time.time() + 2 * 86400))
        for r in ch.requests_table():
            r = dict(r)
            name, key = r["name"], r["route"]
            if name not in gfiles:
                raise SystemExit(f"rust_compare: no golden file for the request {name}")
            n = nums[key]
            if n in DROPPED:   # a dropped route answers the fallthrough: 404, or 403 for a Host the page never uses
                vals = {"away_return": away_return, "token": "x", "secret": "x"}
                hdrs, body = ch.fill(r["headers"], vals), ch.fill(r["body"], vals)
                status, hd, b = ch.do(port, r["method"], r["path"], {**hdrs, "Accept-Encoding": "identity"}, body, r["raw"], r["host"])
                local = r["host"] is None or r["host"].split(":")[0] in ("127.0.0.1", "localhost") or r["host"].split(":")[0].endswith(".ts.net")
                results["dropped"].append((name, n, status, 404 if local else 403))
                continue
            if n not in BUILT_NUMS or name in OTHER_ROUTE or (r["delta"] and name not in RUN_DELTAS):
                why = OTHER_ROUTE.get(name) or ("dropped" if n in DROPPED else "not yet built")
                results["skipped"].append((name, n, why))
                continue
            r["path"] = r["path"].replace("__FONT__", sorted(p.name for p in (src / "web" / "fonts").glob("*.woff2"))[0][:-6])
            if r["settle"]:
                ch.settle_status(port)
            if r["pre"]:   # a wait the request needs (the sign-in link has reached the status)
                try:
                    ch.PRE[r["pre"]](port)
                except (KeyError, SystemExit) as e:   # the status lacks what the wait reads: a difference, not a failed capture
                    results["differ"].append((name, [f"the wait for {r['pre']} failed: {e!r}"]))
                    continue
            vals = {"away_return": away_return}
            if r["token"]:
                vals["token"] = ch.get_token(port)   # a live page token of this server, as the capture fetched one
            if "{secret}" in json.dumps(r["headers"]):   # the connector's loopback secret: this server wrote its own at its start
                vals["secret"] = json.loads((fx / "state" / "connector" / "deliver.json").read_text())["secret"]
            hdrs, body = ch.fill(r["headers"], vals), ch.fill(r["body"], vals)
            if r["delta"]:
                try:
                    r, status, hd, b = ch.delta_request(port, r)
                except SystemExit as e:   # the server never took the "unchanged" branch: a difference, not a failed capture
                    results["differ"].append((name, [str(e)]))
                    continue
            else:
                status, hd, b = ch.do(port, r["method"], r["path"], {**hdrs, "Accept-Encoding": "gzip" if r["gz"] else "identity"}, body, r["raw"], r["host"], r["v10"])
            if not r["delta"]:
                probes.setdefault(status, (r["method"], r["path"], {**hdrs, "Accept-Encoding": "gzip" if r["gz"] else "identity"}, body, r["raw"], r["host"]))
            pairs = [(name, r, status, hd, b, hdrs)]
            if r["cond"] and "etag" in hd and status == 200:
                ask = lambda tag: ch.do(port, r["method"], r["path"], {**hdrs, "If-None-Match": tag, "Accept-Encoding": "gzip" if r["gz"] else "identity"},
                                        body, r["raw"], r["host"], r["v10"])
                s2, h2, b2 = conditional(ask, hd["etag"])
                r2 = dict(r, name=name + "_conditional", headers={**hdrs, "If-None-Match": "<etag of the answer above>"})
                pairs.append((name + "_conditional", r2, s2, h2, b2, hdrs))
            for nm, rq, st, h, bb, _ in pairs:
                rec = ch.record(ctx, rq, st, h, bb, key)
                rec["request"]["headers"]["Accept-Encoding"] = "gzip" if r["gz"] else "identity"
                (out_dir / gfiles[nm].name).write_text(json.dumps(rec, indent=1, sort_keys=True) + "\n")
                gold = json.loads(gfiles[nm].read_text())
                lines, missing = compare_one(json.loads(json.dumps(rec)), gold, key == "GET /api/status")
                for k, why in missing:
                    status_missing.setdefault(k, why)
                (results["differ"] if lines else results["match"]).append((nm, lines))
        phrases = python_phrases()
        for st, probe in sorted(probes.items()):
            # the status line: the version is always HTTP/1.1 (whatever the request says), the phrase is Python's own
            # (send_error's message for a method with no handler)
            want = f"Unsupported method ({probe[0]!r})" if st == 501 else phrases[st]
            for v10 in ((False, True) if probe[0] == "GET" else (False,)):   # a GET is also sent as HTTP/1.0
                got, reason, version = reason_of(port, probe, v10)
                if got != st:   # the request changed state or time since: its status line cannot be compared
                    results["phrase_skipped"].append((st, probe[1], got))
                    continue
                bad = [f"{st} {reason!r} != Python's {want!r}"] if reason != want else []
                bad += [f"HTTP/{version / 10:.1f} status line for a {'HTTP/1.0' if v10 else 'HTTP/1.1'} request, Python sends HTTP/1.1"] if version != 11 else []
                (results["differ"] if bad else results["phrase_ok"]).append((f"status line of {probe[0]} {probe[1]}", bad) if bad else (st, []))
        for nm, bad in framing_probes(port):
            (results["differ"] if bad else results["framing_ok"]).append((nm, bad))
        if ctx.unlisted:
            raise SystemExit(f"rust_compare: numbers in the epoch window under keys not in normalise.EPOCH_KEYS: {sorted(set(ctx.unlisted))}")
    except subprocess.CalledProcessError as e:
        raise SystemExit(f"rust_compare: {e}")
    finally:
        if srv:
            ch.stop_server(srv)
            log = tmp / "server.log"
            if log.exists() and log.read_text().strip():
                print("--- server log (stderr and stdout) ---\n" + log.read_text()[-3000:])
        if a.keep:
            print("scratch kept:", tmp, file=sys.stderr)
        else:
            shutil.rmtree(tmp, ignore_errors=True)
    for nm, lines in results["differ"]:
        print(f"DIFFERENT {nm}")
        for line in lines[:25]:
            print("    " + line)
        if len(lines) > 25:
            print(f"    ... {len(lines) - 25} more")
    for nm, n, got, want in results["dropped"]:
        if got != want:
            results["differ"].append((nm + f" (dropped route {n})", [f"answered {got}, a dropped route answers {want}"]))
    nd = len(results["dropped"])
    print(f"strict files: {len(results['match'])} match, {len(results['differ'])} differ")
    print(f"dropped routes: {nd} requests sent, {sum(1 for _, _, g, w in results['dropped'] if g == w)} answered as a fallthrough should (404, or 403 for a foreign Host)")
    print(f"status-line phrases: {len(results['phrase_ok'])} status lines equal Python's (version HTTP/1.1, phrase from http.server), {len(results['phrase_skipped'])} not comparable")
    print(f"Content-Length framing: {len(results['framing_ok'])} values handled as Python's int() says (read and answered, or 400 and closed)")
    print(f"status keys the golden has and the Rust server does not send: {len(status_missing)}")
    for why in ("dropped", "not yet built"):
        print(f"  {why}: " + ", ".join(sorted(k for k, w in status_missing.items() if w == why)))
    print("\n".join(tail_lines(results["skipped"], results["differ"])))
    sys.exit(3 if results["differ"] else 0)


if __name__ == "__main__":
    main()
