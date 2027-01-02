//! The slow parts of the status poll of a real server over made-up state: sent once, then left out while nothing changes, and
//! sent again when a value in them changes. Expected values come from the spec of the feature (the client names the version it
//! holds in `shave`); names and texts are made up.

mod common;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

const SLOW: [&str; 11] = ["replaced", "auto_held", "agent_collisions", "away", "nudge", "wait_pill", "waiting", "upstream", "cli_auth", "questions", "analytics_history"];
const QUIET_POLLS: usize = 12;
const GAP: Duration = Duration::from_secs(2);

struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        common::kill_processes_in(&self.dir);
    }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn away(dir: &Path, note: &str) {
    put(&dir.join("away-mode.md"), &format!("Return: 2099-01-01 00:00\n{note}\n"));
}

fn parked(dir: &Path, ids: &[&str]) {
    let t = now();
    let parked: serde_json::Map<String, Value> = ids.iter().map(|i| (i.to_string(), json!({"t": t - 120, "why": "replied with no change", "title": format!("Session {i}")}))).collect();
    put(&dir.join("state/nudge-park.json"), &json!({"parked": parked, "last_manual": t - 10}).to_string());
}

fn waiting(dir: &Path, titles: &[&str]) {
    let lines: String = titles.iter().enumerate().map(|(i, x)| json!({"id": format!("w{i}"), "kind": "answer", "title": x, "reaches_others": false, "t": 1000000}).to_string() + "\n").collect();
    put(&dir.join("Code/alpha/plan/waiting.jsonl"), &lines);
}

fn upstream(dir: &Path, title: &str) {
    put(&dir.join("state/upstream_watch.json"), &json!({"last": {"t": 1000000, "ok": true, "errors": [], "watched": 1}, "items": {}, "news": [{"id": "0123456789ab", "title": title}]}).to_string());
}

fn auto_held(dir: &Path, on: bool) {
    put(&dir.join("state/auto_held.json"), &json!({"on": on, "by": "test", "t": 1000000}).to_string());
}

/// A server on made-up state that fills every slow key, on a free port.
fn server(name: &str) -> (common::Tmp, Server) {
    let tmp = common::tmp(format!("status_slow/{name}"));
    let dir = tmp.to_path_buf();
    for d in ["state", "home", "Code/alpha"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let d = dir.display();
    put(&dir.join("config.toml"), &format!("state_dir = \"{d}/state\"\naway_file = \"{d}/away-mode.md\"\naway_log = \"{d}/away-log.md\"\nroster = \"{d}/roster.md\"\nproject_roots = [\"{d}/Code\"]\n"));
    put(&dir.join("roster.md"), "| Session | Role |\n|---|---|\n| Alpha | made up |\n");
    away(&dir, "first note");
    let t = now();
    put(&dir.join("state/nudge.json"), &json!({"id": "ab", "epoch": t - 10, "idle": ["Alpha"], "state": "sent", "nudged": ["Alpha"], "done_t": t - 8}).to_string());
    parked(&dir, &["s1"]);
    waiting(&dir, &["Is the made-up question answered?"]);
    upstream(&dir, "A made-up reply");
    auto_held(&dir, true);
    // sessions cleared earlier: old id -> new id
    let replaced: serde_json::Map<String, Value> = (0..8).map(|i| (format!("0000000{i}-0000-4000-8000-000000000001"), json!(format!("0000000{i}-0000-4000-8000-000000000002")))).collect();
    put(&dir.join("state/agents_replaced.json"), &Value::Object(replaced).to_string());
    let env = [("JOBS_STATE", dir.join("state")), ("HOME", dir.join("home")), ("JOB_BACKUPS", dir.join("backups")), ("JOB_PROJECT_ROOTS", dir.join("Code"))];
    let mut held = common::job(&dir);
    held.args(["run", "--hold", "--step", "none", "--eta", "1m", "--why", "a made-up held job", "--by", "tester", "--", "true"]);
    let out = held.envs(env.clone()).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").current_dir(dir.join("Code/alpha")).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let mut child = common::job(&dir).args(["serve", "--port", "0"]).envs(env).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).unwrap();
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    assert_ne!(port, 8765, "never the live dashboard's port");
    (tmp, Server { child, port, dir })
}

/// The body of `GET target`; `gzip` asks for it compressed (then only its length on the wire means something).
fn get(s: &Server, target: &str, gzip: bool) -> Vec<u8> {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    let enc = if gzip { "Accept-Encoding: gzip\r\n" } else { "" };
    write!(c, "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{enc}Connection: close\r\n\r\n", s.port).unwrap();
    let mut raw = vec![];
    c.read_to_end(&mut raw).unwrap();
    let at = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a header end");
    let head = String::from_utf8_lossy(&raw[..at]).to_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    let zipped = head.contains("content-encoding: gzip");
    let body = raw[at + 4..].to_vec();
    assert!(gzip || !zipped, "compressed though not asked: {head}");
    // the server compresses a text answer only when it is over 1 KiB, and a quiet poll on a small machine is under that
    if gzip && !zipped {
        assert!(body.len() <= 1024, "{} bytes came plain though gzip was asked: {head}", body.len());
    }
    body
}

fn status(s: &Server, target: &str) -> Value {
    serde_json::from_slice(&get(s, target, false)).unwrap()
}

/// The query the page sends once it holds `full`.
fn held_query(full: &Value) -> String {
    let t = full["history"].as_array().unwrap().last().map_or(0.0, |h| h["t"].as_f64().unwrap());
    let mut q = format!("/api/status?since={t}&adelta=1");
    for (param, ver) in [("have", "static"), ("ghave", "github_ver"), ("phave", "spec_projects_ver"), ("pdv", "plan_docs_ver"), ("ahave", "agents_ver"), ("shave", "slow_ver")] {
        if let Some(v) = full[ver].as_str() {
            q += &format!("&{param}={v}");
        }
    }
    q
}

fn sent(v: &Value) -> Vec<&'static str> {
    SLOW.iter().copied().filter(|k| v.get(*k).is_some()).collect()
}

/// The paths at which two values differ, with both values.
fn diff(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let order = |m: &serde_json::Map<String, Value>| m.keys().cloned().collect::<Vec<_>>();
            if order(x) != order(y) {
                out.push(format!("{path}: key order or keys {:?} -> {:?}", order(x), order(y)));
            }
            for (k, v) in x {
                diff(&format!("{path}.{k}"), v, y.get(k).unwrap_or(&Value::Null), out);
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => x.iter().zip(y).enumerate().for_each(|(i, (a, b))| diff(&format!("{path}[{i}]"), a, b, out)),
        _ if a != b => out.push(format!("{path}: {a} -> {b}")),
        _ => {}
    }
}

/// Poll (as the page does, with the held versions of `full`) until an answer carries the slow keys; return it.
fn resent(s: &Server, full: &Value, what: &str) -> Value {
    for _ in 0..40 {
        let v = status(s, &held_query(full));
        if !sent(&v).is_empty() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("the slow parts were never sent again after {what}");
}

/// A quiet poll was 1007 bytes on a macOS runner, so it came plain although gzip was asked; here a small answer of this size.
#[test]
fn an_answer_too_small_to_compress_is_read_when_gzip_is_asked() {
    let (_t, s) = server("small");
    let body = get(&s, "/api/chat", true);
    assert!(body.len() <= 1024, "not a small answer: {} bytes", body.len());
    serde_json::from_slice::<Value>(&body).expect("plain JSON");
}

/// A slow key, a path inside the answer that the change moves, and the change to the made-up state.
type Change<'a> = (&'a str, &'a str, &'a dyn Fn(&Path));

#[test]
fn quiet_polls_leave_the_slow_parts_out_and_a_real_change_sends_them() {
    let (_t, s) = server("quiet");
    std::thread::sleep(Duration::from_secs(3)); // the first scans and samples
    let first = status(&s, "/api/status");
    for (key, part) in [("replaced", "/replaced"), ("nudge", "/nudge/parked/0"), ("waiting", "/waiting/0"), ("upstream", "/upstream/news/0"), ("auto_held", "/auto_held/next"), ("away", "/away/return")] {
        assert!(first.pointer(part).is_some(), "the made-up state does not fill {key}: {}", first[key]);
    }
    let mut full = first.clone();
    let (mut with_slow, mut sizes, mut moved, mut keys_sent) = (0, vec![], vec![], std::collections::BTreeSet::new());
    for _ in 0..QUIET_POLLS {
        std::thread::sleep(GAP);
        let query = held_query(&full);
        sizes.push(get(&s, &query, true).len());
        let answer = status(&s, &query);
        let now = status(&s, "/api/status");
        for k in SLOW {
            diff(k, &full[k], &now[k], &mut moved);
        }
        with_slow += usize::from(!sent(&answer).is_empty());
        keys_sent.extend(sent(&answer));
        full = now;
    }
    sizes.sort_unstable();
    moved.truncate(12);
    println!("BYTES median gzip of a quiet answer: {}", (sizes[QUIET_POLLS / 2 - 1] + sizes[QUIET_POLLS / 2]) / 2);
    println!("SENT {with_slow}/{QUIET_POLLS} quiet answers carried slow keys: {keys_sent:?}");
    println!("MOVED {}", moved.join("\nMOVED "));
    assert_eq!(with_slow, 0, "slow keys sent on quiet polls; moved: {moved:#?}");

    // each real change the files can make sends the slow parts again, with the new value; then they are left out again
    let changes: [Change; 5] = [
        ("away", "/away/note", &|d| away(d, "second note")),
        ("nudge", "/nudge/parked/1", &|d| parked(d, &["s1", "s2"])),
        ("waiting", "/waiting/1", &|d| waiting(d, &["Is the made-up question answered?", "And a second one?"])),
        ("upstream", "/upstream/news/0/title", &|d| upstream(d, "Another made-up reply")),
        ("auto_held", "/auto_held/on", &|d| auto_held(d, false)),
    ];
    for (key, part, change) in changes {
        change(&s.dir);
        // the first answer that carries the slow parts can still be the one the change before this one caused (seen on a
        // macOS runner, 3 Jan 2027): look until this change's own value has come
        let mut v = resent(&s, &full, key);
        for _ in 0..20 {
            if v.pointer(part) != full.pointer(part) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
            v = resent(&s, &full, key);
        }
        assert_eq!(sent(&v).len(), v["slow_keys"].as_array().unwrap().len(), "all the slow parts together: {key}");
        assert_ne!(v.pointer(part), full.pointer(part), "{key}");
        std::thread::sleep(GAP);
        full = status(&s, "/api/status");
        assert_eq!(sent(&status(&s, &held_query(&full))), Vec::<&str>::new(), "left out again after {key}");
    }
}
