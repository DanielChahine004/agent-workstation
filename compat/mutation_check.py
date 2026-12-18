#!/usr/bin/env python3
"""Mutation check of the frozen reference: does each planted difference make the comparison fail?

    COMPAT_PY_ROOT=<checkout of the Python workstation> mutation_check.py [--target python|rust] [--only NAME ...] [--table FILE] [--http-golden DIR] [--cli-golden FILE]

Flow, per run:
  1. copy the checkout (git clone) into a scratch folder and plant ONE difference in the copy's job.py (MUTATIONS below; the
     text to replace must occur exactly once, else the check stops);
  2. run the captures against the copy WITHOUT their own comparison: capture_http.py --src COPY --out DIR, and capture_cli.py with
     COMPAT_JOB_CMD pointing at the copy (the captures of the same names and rules the real golden used);
  3. compare here, file by file: http/golden against DIR, cli/golden/transcript.json against the new transcript (steps). A capture that
     ends with an error (any exit code but 0, or no output) is a CRASH: reported as a crash, never as caught. A difference is
     "caught" only when the capture finished and its output differs from the golden.
Before any mutation, one run on an unchanged copy must match the golden on both captures (the control); if not (stale golden, other
commit, a capture that is not deterministic, or a crash), the check stops.
Prints the table (mutation, capture, caught / MISSED / CRASH); exit 0 only when every mutation is caught by every capture listed for it.
--target rust (stage 2b, 3): the same flow on the Rust tool; the `cli` capture runs capture_cli.py, the `http` capture runs http/rust_compare.py. Step 1 copies this repo's src/, assets/, web/, build.rs, Cargo.toml and Cargo.lock into a scratch
folder and plants ONE difference from RUST_MUTATIONS (file, old text, new text; the old text must occur exactly once), builds the copy
with `cargo build --release` (one shared target folder, so only the first build compiles the dependencies), and step 2 runs
capture_cli.py with COMPAT_JOB_CMD set to the built binary under JOBRS_TEST_UNITS=1 (test units: `jobrs-test-` prefix, outside
jobs.slice, 256M each). COMPAT_PY_ROOT must be the Python checkout the golden was taken from (it only supplies the commit stamp).
The Rust list has one mutation per fault class of the Python list that the CLI shows: epoch units, time zone, int vs float, key rename,
null shown as a time, status code, column order and width, message text, wrong new-job ID, list order.
Long (a capture takes about a minute): run through `job run --check`.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True   # no __pycache__ in the repo

HERE = Path(__file__).resolve().parent
HTTP_GOLDEN = HERE / "http" / "golden"
CLI_GOLDEN = HERE / "cli" / "golden" / "transcript.json"

# name, [(old text, new text), ...] in job.py, captures that must catch it, what the planted difference is
MUTATIONS = [
    ("epoch in ms",
     [('            "t": now,\n            "machine": {"ncpu": NPROC,', '            "t": now * 1000,\n            "machine": {"ncpu": NPROC,')],
     ("http",), "/api/status time `t` in milliseconds"),
    ("time-zone slip in an epoch",
     [('            "t": now,\n            "machine": {"ncpu": NPROC,', '            "t": now + 36000,\n            "machine": {"ncpu": NPROC,')],
     ("http",), "/api/status time `t` ten hours ahead"),
    ("null start shown as a time",
     [('            j["elapsed"] = None if j["state"] == "held" else \\\n',
       '            j["started"] = j.get("started") or now\n            j["elapsed"] = None if j["state"] == "held" else \\\n'),
      ("    r = {k: j.get(k) for k in LS_FIELDS}\n",
       '    r = {k: (j.get(k) or j.get("submitted") if k == "started" else j.get(k)) for k in LS_FIELDS}\n')],
     ("http", "cli"), "a held job (never started) shows its submit time as `started`"),
    ("wrong new-job ID",
     [("        _write(rec)\n    return True, new\n", "        _write(rec)\n    return True, jid\n")],
     ("http", "cli"), "`again` answers with the old job's ID, not the new one"),
    ("dropped status field",
     [('            "headline": make_headline(agents, shown, now),\n', "")],
     ("http",), "/api/status without `headline`"),
    ("dropped security header",
     [('"Cross-Origin-Resource-Policy": "same-origin", "Referrer-Policy": "no-referrer"}', '"Cross-Origin-Resource-Policy": "same-origin"}')],
     ("http",), "a plan-doc file answer without `Referrer-Policy`"),
    ("value as string",
     [("v = dict(v, web_ver=web_ver(), server_started=SERVER_STARTED)", "v = dict(v, web_ver=web_ver(), server_started=str(SERVER_STARTED))")],
     ("http",), "/api/status `server_started` as a string"),
    ("ms in a seconds field",
     [('                round((j.get("ended") or now) - (j.get("started") or j.get("submitted") or now) - paused)\n',
       '                round(((j.get("ended") or now) - (j.get("started") or j.get("submitted") or now) - paused) * 1000)\n')],
     ("http",), "/api/status job `elapsed` in milliseconds"),
    ("reordered day list",
     [("for i in range(days - 1, -1, -1)]\n        week = {}", "for i in range(days)]\n        week = {}")],
     ("http",), "/api/usage days listed newest first"),
    ("HTTP/1.0 status line",
     [('    protocol_version = "HTTP/1.1"\n    timeout = 60', '    protocol_version = "HTTP/1.0"\n    timeout = 60')],
     ("http",), "every answer on an HTTP/1.0 status line"),
    ("unquoted ETag",
     [("        hdr[\"ETag\"] = f'\"{tag}\"'\n", "        hdr[\"ETag\"] = f'{tag}'\n")],
     ("http",), "the page assets' ETag without quotes"),
    ("renamed key inside projects",
     [('                self.send(200, json.dumps(v), "application/json", gz=True)\n            elif re.fullmatch(r"/fonts/',
       '                self.send(200, json.dumps(dict(v, projects=[{("unmanaged" if k == "unmanaged_cpu" else k): x for k, x in p.items()} '
       'for p in v.get("projects") or []])), "application/json", gz=True)\n            elif re.fullmatch(r"/fonts/')],
     ("http",), "/api/status `projects[].unmanaged_cpu` renamed `unmanaged`"),
    ("misaligned ls column",
     [("{j['project'][:18]:<18} {(j.get('by_now')", "{j['project'][:18]:<19} {(j.get('by_now')")],
     ("cli",), "`job ls` project column one character wider in the rows"),
    ("swapped TIME and CORES",
     [("{fmt_dur(j.get('elapsed')):>7} {fmt_cores(j.get('cpu_now')):>5}", "{fmt_cores(j.get('cpu_now')):>7} {fmt_dur(j.get('elapsed')):>5}")],
     ("cli",), "`job ls` shows CORES under TIME and TIME under CORES"),
    ("left-aligned TIME",
     [("{fmt_dur(j.get('elapsed')):>7} {fmt_cores", "{fmt_dur(j.get('elapsed')):<7} {fmt_cores")],
     ("cli",), "`job ls` TIME cells left-aligned"),
    ("swapped list order",
     [('[-30:]   # every held job, no cut-off', '[::-1][-30:]   # every held job, no cut-off')],
     ("http", "cli"), "finished jobs listed newest first in /api/status and `job ls`"),
]


RUST_ROOT = HERE.parent

# name, [(file under the repo, old text, new text), ...], captures, what the planted difference is
RUST_MUTATIONS = [
    ("epoch in ms",
     [("src/cli/out.rs", '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n',
       '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n'
       '    if let Some(e) = m.get("ended").and_then(Value::as_f64) {\n        m.insert("ended".into(), Value::from(e * 1000.0));\n    }\n')],
     ("cli",), "`ls --json` shows `ended` in milliseconds"),
    ("time-zone slip in an epoch",
     [("src/cli/out.rs", '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n',
       '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n'
       '    if let Some(e) = m.get("ended").and_then(Value::as_f64) {\n        m.insert("ended".into(), Value::from(e + 36000.0));\n    }\n')],
     ("cli",), "`ls --json` shows `ended` ten hours ahead"),
    ("int shown as float",
     [("src/cli/out.rs", '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n',
       '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n'
       '    if let Some(x) = m.get("exit").and_then(Value::as_i64) {\n        m.insert("exit".into(), Value::from(x as f64));\n    }\n')],
     ("cli",), "`ls --json` shows `exit` as 0.0, not 0"),
    ("renamed key",
     [("src/cli/out.rs", '"log", "start_by", "reboot"', '"log", "started_by", "reboot"')],
     ("cli",), "`ls --json` row key `start_by` renamed `started_by`"),
    ("null start shown as a time",
     [("src/cli/out.rs", '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n',
       '    m.insert("fail_kind".into(), fk.map(Value::from).unwrap_or(Value::Null));\n'
       '    if j.state() == "held" {\n        m.insert("started".into(), j.get("submitted").cloned().unwrap_or(Value::Null));\n    }\n')],
     ("cli",), "a held job (never started) shows its submit time as `started`"),
    ("wrong new-job ID",
     [("src/cli/commands.rs", 'println!("{msg}  held; start it with: job start {msg}");', 'println!("{id}  held; start it with: job start {msg}");')],
     ("cli",), "`again` answers with the old job's ID, not the new one"),
    ("wrong exit status",
     [("src/cli/commands.rs", "Some(c) if 0 < c && c < 256 => c as i32,", "Some(c) if 0 < c && c < 256 => 1 + 0 * c as i32,")],
     ("cli",), "`wait` and `run --wait` exit 1 for every failed job, not with the job's code"),
    ("misaligned ls column",
     [("src/cli/out.rs", 'pad(&clip(j.str("project").unwrap_or(""), 18), 18),', 'pad(&clip(j.str("project").unwrap_or(""), 18), 19),')],
     ("cli",), "`job ls` project column one character wider in the rows"),
    ("swapped TIME and CORES",
     [("src/cli/out.rs", 'rpad(&fmt_dur(j.f64("elapsed")), 7),\n            rpad(&cores, 5),', 'rpad(&cores, 7),\n            rpad(&fmt_dur(j.f64("elapsed")), 5),')],
     ("cli",), "`job ls` shows CORES under TIME and TIME under CORES"),
    ("changed message text",
     [("src/run/control.rs", "paused (CPU released, memory kept;", "paused (CPU freed, memory kept;")],
     ("cli",), "`pause` answers with other words"),
    ("swapped list order",
     [("src/cli/status.rs", "shown.extend(ended[ended.len().saturating_sub(30)..].iter().cloned());",
       "shown.extend(ended[ended.len().saturating_sub(30)..].iter().rev().cloned());")],
     ("cli",), "finished jobs listed newest first in `job ls`"),
    # --- HTTP (stage 3): planted in the server code, caught by http/rust_compare.py (exit 3)
    ("http: epoch in ms",
     [("src/cli/status.rs", '"t": s.t,', '"t": s.t * 1000.0,')],
     ("http",), "/api/status time `t` in milliseconds"),
    ("http: time-zone slip in an epoch",
     [("src/cli/status.rs", '"t": s.t,', '"t": s.t + 36000.0,')],
     ("http",), "/api/status time `t` ten hours ahead"),
    ("http: dropped status field",
     [("src/web/sample.rs", 'v.insert("headline".into(), headline(&st.jobs, &ags, now));', "")],
     ("http",), "/api/status without `headline`"),
    ("http: value as string",
     [("src/web/routes.rs", 'v.insert("server_started".into(), json!(app.started));', 'v.insert("server_started".into(), json!(app.started.to_string()));')],
     ("http",), "/api/status `server_started` as a string"),
    ("http: ms in a seconds field",
     [("src/cli/status.rs", 'j.set("elapsed", (end - start - paused).round_ties_even() as i64);',
       'j.set("elapsed", ((end - start - paused) * 1000.0).round_ties_even() as i64);')],
     ("http",), "/api/status job `elapsed` in milliseconds"),
    ("http: renamed key",
     [("src/cli/status.rs", 'j.set("fail_kind", fk.map(Value::from).unwrap_or(Value::Null));', 'j.set("failkind", fk.map(Value::from).unwrap_or(Value::Null));')],
     ("http",), "/api/status job key `fail_kind` renamed `failkind`"),
    ("http: swapped list order",
     [("src/cli/status.rs", "shown.extend(ended[ended.len().saturating_sub(30)..].iter().cloned());",
       "shown.extend(ended[ended.len().saturating_sub(30)..].iter().rev().cloned());")],
     ("http",), "/api/status finished jobs listed newest first"),
    ("http: unchanged branch not taken",
     [("src/web/routes.rs", 'v.insert("static_same".into(), json!(true));', 'v.insert("static_same".into(), json!(false));')],
     ("http",), "`?have=` with the page's version answers `static_same: false`"),
    ("http: status code",
     [("src/web/routes.rs", "Out::text(if ok { 200 } else { 409 }, &msg)", "Out::text(200, &msg)")],
     ("http",), "a refused job button answers 200, not 409"),
    ("http: wrong new-job ID",
     [("src/web/routes.rs", "let mut lines = vec![msg];", "let mut lines = vec![id.to_string()];")],
     ("http",), "`again` answers with the old job's ID, not the new one"),
    ("http: dropped security header",
     [("src/web/http.rs", 'extra.push(("X-Content-Type-Options".into(), "nosniff".into()));', "")],
     ("http",), "every answer without `X-Content-Type-Options`"),
    ("http: a dropped route answers",
     [("src/web/routes.rs", '        "/map.js" => asset_reply(req, &a.map_js.body, &a.map_js.etag, "text/javascript; charset=utf-8", "no-cache", true, &[]),\n',
       '        "/map.js" => asset_reply(req, &a.map_js.body, &a.map_js.etag, "text/javascript; charset=utf-8", "no-cache", true, &[]),\n        "/sw.js" => Out::text(200, "// offline copy"),\n')],
     ("http",), "GET /sw.js (the push worker, dropped) answers 200, not the fallthrough 404"),
    ("http: project row count",
     [("src/cli/status.rs", "p.queued += matches!(j.state(), \"queued\" | \"starting\" | \"waiting\") as u64;", "p.queued += matches!(j.state(), \"queued\" | \"starting\") as u64;")],
     ("http",), "/api/status `projects` counts a waiting job as not queued (the block was fully masked before stage 3)"),
    # --- stage 5, part E (upstream watch): planted in the upstream routes and blocks, caught by http/rust_compare.py
    ("http: pr-seen refusal code",
     [("src/web/upstream/github.rs", 'return (409, "the pull request is not flagged for a new comment".into())', 'return (404, "the pull request is not flagged for a new comment".into())')],
     ("http",), "POST /api/pr-seen on a pull request not flagged for a comment answers 404, not 409"),
    ("http: unknown news item accepted",
     [("src/web/upstream/handlers.rs", 'Ok(false) => Out::text(404, "no such news item"),', 'Ok(false) => jsend(200, &json!({"ok": true})),')],
     ("http",), "POST /api/upstream/<id>/seen on an unknown item answers 200, not 404"),
    ("http: bugs cache header",
     [("src/web/upstream/handlers.rs", 'let hs = [("ETag", q.as_str()), ("Cache-Control", "no-cache")];', 'let hs = [("ETag", q.as_str()), ("Cache-Control", "no-store")];')],
     ("http",), "GET /api/bugs answers `Cache-Control: no-store`"),
    ("http: picture loses its current stamp",
     [("src/web/upstream/github.rs", '("current".into(), get(&item, "stamp").clone())', '("current_".into(), get(&item, "stamp").clone())')],
     ("http",), "GET /api/pr-view without `current`"),
    ("http: github block always sent",
     [("src/web/upstream/handlers.rs", 'if req.param("ghave").as_deref() != Some(ver.as_str()) {', 'if true {')],
     ("http",), "/api/status sends the github block although the page's `ghave` is current"),
    ("http: unquoted ETag",
     [("src/web/http.rs", r'("ETag".into(), format!("\"{tag}\""))', '("ETag".into(), format!("{tag}"))')],
     ("http",), "the page assets' ETag without quotes"),
    # --- nudges, away mode and chat replies (stage 4, part C): planted in the nudge and away code, caught by http/rust_compare.py
    ("http: nudge refusal text",
     [("src/web/nudge.rs", '"No session is idle."', '"No session idle."')],
     ("http",), "POST /api/nudge with no idle session says `No session idle.`"),
    ("http: nudge refusal status",
     [("src/web/nudge.rs", "        return (409, a);", "        return (200, a);")],
     ("http",), "POST /api/nudge with no idle session answers 200, not 409"),
    ("http: away refusal text",
     [("src/core/away.rs", 'return (400, "return time must be in the future".into());', 'return (400, "return time is in the past".into());')],
     ("http",), "POST /api/away with a past return time says another sentence"),
    ("http: template without its cache header",
     [("src/web/nudge.rs", '"token": tok})).header("Cache-Control", "no-cache")', '"token": tok}))')],
     ("http",), "GET /api/nudge-template answers `Cache-Control: no-store`, not `no-cache`"),
    ("http: chat reply gate status",
     [("src/web/nudge.rs", 'jerr(403, "Only the dashboard page can send a reply.', 'jerr(401, "Only the dashboard page can send a reply.')],
     ("http",), "POST /api/say with no token answers 401, not 403"),
    ("http: away block says off",
     [("src/core/away.rs", '    d["on"] = json!(on);', '    d["on"] = json!(!on);')],
     ("http",), "the status `away` block says away mode is off while the file holds a future return time"),
    ("http: nudge block int as float",
     [("src/web/nudge.rs", '"wait_s": 0, "idle_now": []', '"wait_s": 0.0, "idle_now": []')],
     ("http",), "the status `nudge` block shows `wait_s` as 0.0, not 0"),
    # --- the Claude plan gauges (stage 5, part F): caught by the strict goldens of routes 20, 21, 22, 28 and 47
    ("http: spend days newest first",
     [("src/web/plan/spend.rs", "let names: Vec<String> = (0..days).rev().map(", "let names: Vec<String> = (0..days).map(")],
     ("http",), "/api/usage days listed newest first"),
    ("http: sign-in refusal status",
     [("src/web/plan/auth.rs", 'return (409, "No sign-in in progress: start again".into())', 'return (400, "No sign-in in progress: start again".into())')],
     ("http",), "a code sent with no sign-in in progress answers 400, not 409"),
    ("http: tokens log text",
     [("src/web/plan/tokens.rs", 'format!("log directory {} does not exist", logdir.display())', 'format!("log folder {} does not exist", logdir.display())')],
     ("http",), "/api/tokens names a missing log with other words"),
    ("http: usage breakdown tag unquoted",
     [("src/web/routes.rs", 'let etag = format!("\\"{tag}\\"");', 'let etag = format!("{tag}");')],
     ("http",), "/api/usage-breakdown ETag without quotes (and a 304 never matches)"),
    ("http: sign-in key renamed",
     [("src/web/plan/auth.rs", '"signing_in": on.is_some()', '"signing": on.is_some()')],
     ("http",), "/api/status `cli_auth.signing_in` renamed `signing`"),
    ("http: sign-in state as text",
     [("src/web/plan/auth.rs", '"logged_in": i.logged_in,', '"logged_in": i.logged_in.map(|b| b.to_string()),')],
     ("http",), "/api/status `cli_auth.logged_in` as the text \"false\", not a boolean"),
    # --- storage routes (stage 5, part G): /api/workspaces, /api/disk-tree, /api/du/rescan, machine.disks
    ("http: workspace folder size",
     [("src/web/workspaces.rs", "size: sz.get(&f.name).copied(),", "size: sz.get(&f.name).map(|s| s + 1),")],
     ("http",), "/api/workspaces every folder one byte bigger than `du` says"),
    ("http: workspace kind",
     [("src/web/workspaces.rs", 'None => "folder",', 'None => "dir",')],
     ("http",), "/api/workspaces a plain folder has the kind `dir`, not `folder`"),
    ("http: disk tree text",
     [("src/web/routes.rs", 'Ok(None) => Out::text(404, "not measured yet"),', 'Ok(None) => Out::text(404, "not measured"),')],
     ("http",), "/api/disk-tree for a drive never measured answers other words"),
    ("http: rescan answer",
     [("src/web/routes.rs", "request_windu((!d.is_empty()).then(|| vec![d])) {\n        Ok(()) => Out::json(200, &json!({\"ok\": true})),", "request_windu((!d.is_empty()).then(|| vec![d])) {\n        Ok(()) => Out::json(200, &json!({\"ok\": 1})),")],
     ("http",), "/api/du/rescan answers `ok` as 1, not true"),
    ("http: rescan of an unknown drive",
     [("src/web/routes.rs", 'return Out::text(404, "no such drive");', 'return Out::text(200, "no such drive");')],
     ("http",), "/api/du/rescan?d=Q: answers 200 for a drive that is not mounted"),
    ("http: disks key",
     [("src/web/machine.rs", 'json!({"name": v.name, "total": v.total, "free": v.free})', 'json!({"name": v.name, "total": v.total, "avail": v.free})')],
     ("http",), "/api/status machine.disks volumes list `avail`, not `free`"),
    # --- the request reading and the status line (stage 3 fix round, items 2, 4, 5, 6)
    ("http: other method answers 404",
     [("src/web/routes.rs", '        other => Out::error_page(501, &format!("Unsupported method ({})", py_repr(other))),', '        _ => Out::text(404, "not found"),')],
     ("http",), "PUT, DELETE and HEAD answer 404 (as the first Rust build did), not Python's 501"),
    ("http: other method after the Host check",
     [("src/web/routes.rs", '        other => Out::error_page(501, &format!("Unsupported method ({})", py_repr(other))),',
       '        other if !host_ok(req.header("Host").unwrap_or("")) => {\n            let _ = other;\n            Out::text(403, "forbidden host")\n        }\n'
       '        other => Out::error_page(501, &format!("Unsupported method ({})", py_repr(other))),')],
     ("http",), "a PUT with a foreign Host answers 403, not 501: the Host check came first"),
    ("http: absolute-form target not split",
     [("src/web/http.rs", 'split_target(&self.target).expect("the router checked the request target").0',
       "self.target.split_once('?').map_or(self.target.clone(), |(p, _)| p.to_string())")],
     ("http",), "`GET http://host/manifest.webmanifest` answers 404: the path is the whole target up to `?`"),
    ("http: double slash kept",
     [("src/web/pyurl.rs", '    if target.starts_with("//") {', '    if false {')],
     ("http",), "`GET //manifest.webmanifest` answers 404: the leading `//` is not turned into `/`"),
    ("http: malformed Content-Length read as none",
     [("src/web/server.rs", '            None => return Ok(Head::Refused(400, format!("Bad Content-Length ({})", py_repr(v)))),', '            None => None,')],
     ("http",), "a Content-Length that int() refuses is taken for no length: no 400, no close, the body is parsed as the next request"),
    ("http: two different Content-Length lines",
     [("src/web/server.rs", "    if lengths.iter().skip(1).any(|v| py_int(v) != py_int(lengths[0]) || v.is_empty() != lengths[0].is_empty()) {", "    if false {")],
     ("http",), "a second, different Content-Length is ignored: the body is framed by the first and the bytes after it are read as another request"),
    ("http: Content-Length digits only",
     [("src/web/server.rs", "        Some(v) => match py_int(v) {", "        Some(v) => match py_int(v).filter(|_| v.bytes().all(|c| c.is_ascii_digit())) {")],
     ("http",), "`Content-Length: +15` and `1_5`, which int() reads, are refused with a 400"),
    ("http: HTTP/1.0 status line",
     [("src/web/server.rs", 'format!("HTTP/1.1 {} {}\\r\\nServer: job', 'format!("HTTP/1.0 {} {}\\r\\nServer: job')],
     ("http",), "every status line says HTTP/1.0"),
    ("http: 413 phrase of another Python",
     [("src/web/pyurl.rs", '413 => "Request Entity Too Large",', '413 => "Payload Too Large",')],
     ("http",), "the 413 status line says `Payload Too Large` (tiny_http's text), not Python 3.12's `Request Entity Too Large`"),
    ("http: 501 page text",
     [("src/web/pyurl.rs", '501 => "Server does not support this operation",', '501 => "Not supported",')],
     ("http",), "the 501 error page explains with other words"),
    ("http: since read by Rust's parser",
     [("src/web/routes.rs", 'req.param("since").and_then(|s| py_float(&s)).unwrap_or(0.0)', 'req.param("since").and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0)')],
     ("http",), "`?since=1_000` on /api/status is no number (Rust's parser), so the history is not filtered"),
    ("http: infinite since shown as null",
     [("src/web/routes.rs", '    if since == f64::INFINITY {', '    if false {')],
     ("http",), "`?since=inf` shows `history_since` as null, not Python's `Infinity`"),
    # --- stage 4, part B (agents, hook endpoint, screenshots, opening a link)
    ("http: the hook says a stray session is known",
     [("src/web/agents_api.rs", 'Out::json(200, &json!({"ok": true, "known_session": known}))', 'Out::json(200, &json!({"ok": true, "known_session": !known}))')],
     ("http",), "POST /api/agent-event answers `known_session: true` for a session nobody has"),
    ("http: the hook endpoint takes a foreign host",
     [("src/web/agents_api.rs", '    if !local_host(req) {\n        return Out::text(403, "forbidden host");\n    }\n    if !event_headers_ok(req) {', '    if !event_headers_ok(req) {')],
     ("http",), "POST /api/agent-event from a foreign Host is read, not refused with 403"),
    ("http: opening a link from the tailnet name",
     [("src/web/agents_api.rs", '    if !local_host(req) {\n        return Out::text(403, "this PC only");\n    }', "")],
     ("http",), "POST /api/open-session/<id> from the Tailscale name is answered, not refused with `this PC only`"),
    ("http: dropped agents block",
     [("src/web/sample.rs", 'v.insert("agents".into(), Value::Array(ags));', "")],
     ("http",), "/api/status without `agents`"),
    ("http: questions as a list",
     [("src/web/routes.rs", 'v.insert("questions".into(), json!({"open": open_questions(&agents)}));', 'v.insert("questions".into(), json!(open_questions(&agents)));')],
     ("http",), "/api/status `questions` is a list, not `{open: [...]}`"),
    ("http: agents list sent again",
     [("src/web/routes.rs", 'if req.param("ahave").as_deref() == Some(av.as_str()) {', "if false {")],
     ("http",), "`?ahave=` with the page's version still sends the whole agent list"),
    ("http: screenshot refusal in other words",
     [("src/web/agents_api.rs", 'None => Out::text(404, "not found"),\n    }\n}\n\n/// Python\'s `urllib.parse.unquote`', 'None => Out::text(404, "no such picture"),\n    }\n}\n\n/// Python\'s `urllib.parse.unquote`')],
     ("http",), "GET /api/shot/<session>/<image> for an unknown image says `no such picture`, not `not found`"),
    # --- project docs (stage 5 part D): planted in the docs code, caught by the strict plan, chat, page, seen, done and run routes and the status keys
    ("docs: Waiting item id hash",
     [("src/web/docs/text.rs", r'sha1_n(&format!("{name}\0{}\0{t}"', r'sha1_n(&format!("{name}\0{}\0{t}\0"')],
     ("http",), "the Waiting items carry another id, so a Done tap would not find the item the page shows"),
    ("docs: section hash joined with spaces",
     [("src/web/docs/text.rs", 'sec.h = sha1_n(&doc_body(l, &sec).join("\\n"), 16);', 'sec.h = sha1_n(&doc_body(l, &sec).join(" "), 16);')],
     ("http",), "`plan_docs` section hashes differ, so the page's Seen tap would never match"),
    ("docs: dot-dot path allowed",
     [("src/web/docs/files.rs", 'if asked.contains(&"..") {', 'if asked.contains(&"...") {')],
     ("http",), "`/api/plan-doc/<p>/file?path=../beta/correspondence.md` is no longer refused for its `..`"),
    ("docs: photo cache time",
     [("src/web/docs/files.rs", '("Cache-Control".into(), "private, max-age=60".into())', '("Cache-Control".into(), "private, max-age=61".into())')],
     ("http",), "a plan photo is cached for 61 s, not 60"),
    ("docs: chat bad query status",
     [("src/web/docs/routes.rs", 'None => return Out::text(400, "bad query"),', 'None => return Out::text(404, "bad query"),')],
     ("http",), "`/api/chat?since=x` answers 404, not 400"),
    ("docs: project page flag inverted",
     [("src/web/docs/page.rs", '"has_page": pg.has_page,', '"has_page": !pg.has_page,')],
     ("http",), "the project page says it has no page file when it has one (and the reverse)"),
    ("docs: seen answer key renamed",
     [("src/web/docs/routes.rs", '"marked": docs.track()', '"marks": docs.track()')],
     ("http",), "`POST /api/plan-doc/<p>/seen` answers `marks`, not `marked`"),
    ("docs: spec value shown with a decimal",
     [("src/web/docs/specs.rs", 'Some(fmt_g(v, 4))', 'Some(format!("{v:.1}"))')],
     ("http",), "a metric item shows its value as `3.0`, not `3`"),
    ("docs: queued count off by one",
     [("src/web/docs/routes.rs", '"queued": n})', '"queued": n + 1})')],
     ("http",), "`POST /api/projects/<p>/run` reports one more queued check than it queued"),
    # --- stage 5 merge: the Tell button takes the nudge template's page token
    ("http: tell takes a request with no token",
     [("src/web/upstream/handlers.rs", "let tok_t = if same_origin { app.tokens.take(tok, when::now()) } else { None };", "let tok_t = Some(0.0);")],
     ("http",), "POST /api/upstream/tell with no page token is answered (409 no news) instead of refused with 403"),
    ("http: tell refusal in other words",
     [("src/web/upstream/handlers.rs", "Only the dashboard page can send this. Tap the button again.", "Only the dashboard page can send this.")],
     ("http",), "the refusal of POST /api/upstream/tell reads without `Tap the button again.`"),
]


def run(cmd, env, log):
    p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=1800)
    log.append((cmd, p.returncode, p.stderr[-1500:]))
    return p.returncode


def plant(base, dest, edits):
    subprocess.run(["git", "clone", "-q", "--no-hardlinks", str(base), str(dest)], check=True)
    f = dest / "job.py"
    text = f.read_text()
    for old, new in edits:
        n = text.count(old)
        if n != 1:
            raise SystemExit(f"mutation_check: the text to replace occurs {n} times (need 1) in job.py: {old[:70]!r}")
        text = text.replace(old, new)
    f.write_text(text)
    # the HTTP golden's index files were recorded from the edited page (compat/http/ROUTES.md): the copy serves it too, from a commit
    shutil.copy(RUST_ROOT / "web" / "index.html", dest / "web" / "index.html")
    subprocess.run(["git", "-C", str(dest), "-c", "user.name=mutation_check", "-c", "user.email=m@m", "commit", "-q", "-am", "edited page"], check=True)


def plant_rust(dest, edits):
    dest.mkdir(parents=True)
    for name in ("Cargo.toml", "Cargo.lock", "build.rs"):   # build.rs embeds the page files (stage 3)
        shutil.copy(RUST_ROOT / name, dest / name)
    for d in ("src", "assets", "web"):
        shutil.copytree(RUST_ROOT / d, dest / d)
    for rel, old, new in edits:
        f = dest / rel
        text = f.read_text()
        n = text.count(old)
        if n != 1:
            raise SystemExit(f"mutation_check: the text to replace occurs {n} times (need 1) in {rel}: {old[:70]!r}")
        f.write_text(text.replace(old, new))


def one_rust(work, tag, edits, env, a, captures=("cli",)):
    """({capture: differing files or steps, or None for a crash or a failed build}, log) for one copy of the Rust source with `edits` planted."""
    copy, log = work / f"rs_{tag}", []
    plant_rust(copy, edits)
    benv = dict(env, CARGO_TARGET_DIR=str(work / "target"))
    if run(["cargo", "build", "--release", "--manifest-path", str(copy / "Cargo.toml")], benv, log) != 0:
        return {c: None for c in captures}, log
    exe = work / "target" / "release" / "job"
    res = {}
    if "cli" in captures:
        out = work / f"cli_{tag}.json"
        e = dict(env, COMPAT_JOB_CMD=f"env JOBRS_TEST_UNITS=1 {exe}")
        rc = run([sys.executable, str(HERE / "cli" / "capture_cli.py"), str(out)], e, log)
        res["cli"] = cli_differs(out, Path(a.cli_golden)) if rc == 0 and out.exists() else None
    if "http" in captures:
        # rust_compare.py: 0 = every strict file matches, 3 = a difference, anything else = the capture failed (a crash, never "caught")
        rc = run([sys.executable, str(HERE / "http" / "rust_compare.py"), "--server-cmd", f"{exe} serve", "--golden", a.http_golden], env, log)
        res["http"] = [] if rc == 0 else ["rust_compare"] if rc == 3 else None
    return res, log


def http_differs(out, ref):
    """Names of the golden files that differ between the capture folder `out` and `ref` (empty: identical). Stops when the two
    were taken from different commits (a stale golden)."""
    c_out, c_ref = (json.loads((d / "_source.json").read_text())["python_workstation_commit"] for d in (out, ref))
    if c_out != c_ref:
        raise SystemExit(f"mutation_check: the HTTP golden was taken from commit {c_ref}, the Python build is at {c_out}; rebuild the golden")
    refs = {f.name: f for f in list(ref.glob("*.json")) + list((ref / "dropped").glob("*.json"))}   # the dropped routes' files are in ref/dropped/
    names = sorted({f.name for f in out.glob("*.json")} | set(refs))
    return [n for n in names if not (out / n).exists() or n not in refs or (out / n).read_bytes() != refs[n].read_bytes()]


def cli_differs(out, ref):
    """Names of the transcript steps that differ between the new transcript `out` and `ref`."""
    a, b = (json.loads(f.read_text()) for f in (out, ref))
    if a["python_workstation_commit"] != b["python_workstation_commit"]:
        raise SystemExit(f"mutation_check: the CLI golden was taken from commit {b['python_workstation_commit']}, the Python build is at "
                         f"{a['python_workstation_commit']}; rebuild the golden")
    if [s["name"] for s in a["steps"]] != [s["name"] for s in b["steps"]]:
        return ["the list of steps"]
    return [s["name"] for s, r in zip(a["steps"], b["steps"]) if s != r]


def one(root, work, tag, edits, targets, env, a):
    """({capture: list of differing files, or None for a crash}, log) for one copy of the checkout with `edits` planted."""
    copy = work / f"src_{tag}"
    plant(root, copy, edits)
    res, log = {}, []
    if "http" in targets:
        out = work / f"http_{tag}"
        rc = run([sys.executable, str(HERE / "http" / "capture_http.py"), "--src", str(copy), "--out", str(out)], env, log)
        res["http"] = http_differs(out, Path(a.http_golden)) if rc == 0 and (out / "_source.json").exists() else None
    if "cli" in targets:
        e = dict(env, COMPAT_JOB_CMD=f"{sys.executable} {copy / 'job.py'}")
        out = work / f"cli_{tag}.json"
        rc = run([sys.executable, str(HERE / "cli" / "capture_cli.py"), str(out)], e, log)
        res["cli"] = cli_differs(out, Path(a.cli_golden)) if rc == 0 and out.exists() else None
    return res, log


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--only", nargs="*", help="run only the mutations with these names")
    ap.add_argument("--table", help="also write the table to this file")
    ap.add_argument("--http-golden", default=str(HTTP_GOLDEN), help="HTTP golden folder to compare with (default: http/golden)")
    ap.add_argument("--cli-golden", default=str(CLI_GOLDEN), help="CLI golden transcript to compare with (default: cli/golden/transcript.json)")
    ap.add_argument("--captures", nargs="+", choices=("http", "cli"), default=None, help="run only these captures (default: both; the rust target has only cli)")
    ap.add_argument("--target", choices=("python", "rust"), default="python", help="which tool the mutations are planted in (default: python)")
    a = ap.parse_args()
    rust = a.target == "rust"
    if a.captures is None:
        a.captures = ["cli", "http"] if rust else ["http", "cli"]
    root = os.environ.get("COMPAT_PY_ROOT")
    if not root:
        raise SystemExit("mutation_check: COMPAT_PY_ROOT is not set: give the folder of the Python workstation checkout")
    root = Path(root).expanduser().resolve()
    env = {k: v for k, v in os.environ.items() if k != "COMPAT_JOB_CMD"}
    env["COMPAT_PY_ROOT"] = str(root)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    table_of = RUST_MUTATIONS if rust else MUTATIONS
    muts = [m for m in table_of if not a.only or m[0] in a.only]
    if a.only and len(muts) != len(a.only):
        raise SystemExit(f"mutation_check: unknown mutation in {a.only}; known: {[m[0] for m in table_of]}")
    work = Path(tempfile.mkdtemp(prefix="compat_mut_"))
    rows, bad = [], False
    try:
        res, log = one_rust(work, "control", [], env, a, tuple(a.captures)) if rust else one(root, work, "control", [], tuple(a.captures), env, a)
        if res != {c: [] for c in a.captures}:
            for cmd, rc, err in log:
                print(f"$ {' '.join(cmd)}\n exit {rc}\n{err}", file=sys.stderr)
            raise SystemExit(f"mutation_check: the control (no change planted) did not match the golden (differing files, None = crash): "
                             f"{res}; stale golden, a capture that is not deterministic, or a crash")
        print("control: no difference planted, both captures match the golden")
        for name, edits, targets, what in muts:
            targets = tuple(c for c in targets if c in a.captures)
            if not targets:
                continue
            tag = name.replace(" ", "_")
            res, log = one_rust(work, tag, edits, env, a, targets) if rust else one(root, work, tag, edits, targets, env, a)
            for cap in targets:
                diff = res[cap]
                if diff is None:
                    for cmd, rc, err in log:
                        if rust or cap in cmd[1]:
                            print(f"$ {' '.join(cmd)}\n exit {rc}\n{err}", file=sys.stderr)
                rows.append((name, cap, "CRASH" if diff is None else "yes" if diff else "NO", what, diff))
                bad = bad or not diff
    finally:
        shutil.rmtree(work, ignore_errors=True)
    lines = ["| mutation | capture | caught | what differs | planted difference |", "|---|---|---|---|---|"]
    lines += [f"| {n} | {c} | {r} | {len(d) if d else 0} files/steps{': ' + ', '.join(d[:3]) if d else ''} | {w} |" for n, c, r, w, d in rows]
    table = "\n".join(lines) + "\n"
    print(table)
    if a.table:
        Path(a.table).write_text(table)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
