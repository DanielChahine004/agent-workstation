//! End to end: the `vpn` block of `/api/status` (config `[vpn]`), read through a stand-in for the Windows Python. No real VPN,
//! no real Windows: the stand-in answers the version probe and prints what the test put beside it.

mod common;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn scratch(name: &str) -> common::Tmp {
    let dir = common::tmp(format!("vpn/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    dir
}

/// `answer` is what the stand-in prints for a probe; `fail` makes it exit 3 with that text on stderr.
fn fake_python(dir: &Path, answer: &str, fail: Option<&str>) -> PathBuf {
    let py = dir.join("python.exe");
    std::fs::write(dir.join("answer"), answer).unwrap();
    let body = match fail {
        Some(why) => format!("echo '{why}' >&2; exit 3"),
        None => format!("cat '{}'", dir.join("answer").display()),
    };
    job::core::exe::write_exe(&py, format!("#!/bin/sh\ncase \"$3\" in *version_info*) echo True; exit 0;; esac\n{body}\n"), 0o755).unwrap();
    py
}

fn start(dir: &Path, config: &str) -> Server {
    std::fs::write(dir.join("config.toml"), config).unwrap();
    let mut child = common::job(dir)
        .args(["serve", "--port", "0"])
        .env("JOBS_STATE", dir.join("state"))
        .env("JOB_CONFIG", dir.join("config.toml"))
        .env("JOBRS_TEST_UNITS", "1")
        .env("JOBRS_TEST_OUTSIDE", "vpn")
        .env("JOB_BACKUPS", dir.join("backups"))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start job serve");
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    assert_ne!(port, 8765);
    Server { child, port }
}

fn status(s: &Server) -> Value {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(c, "GET /api/status HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n\r\n", s.port).unwrap();
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    serde_json::from_str(text.split_once("\r\n\r\n").expect("headers").1).expect("status JSON")
}

/// The `vpn` block once the first reading is in (the reading is off the request path, so it may come after the first answer).
fn read_vpn(s: &Server) -> Value {
    let t0 = Instant::now();
    loop {
        let v = status(s)["vpn"].clone();
        if !v.is_null() && v["reason"] != json!("not read yet") {
            return v;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no vpn reading: {v}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn config(py: &Path, vpn: &str) -> String {
    format!("win_python = \"{}\"\n{vpn}", py.display())
}

#[test]
fn up_since_the_process_started_with_the_limit_and_history() {
    let dir = scratch("up");
    let start_t = (now() - 22320.0).floor(); // 6 h 12 min ago
    let py = fake_python(&dir, &format!("{{\"process_start\": {start_t}}}"), None);
    // two finished sessions from an earlier run of the server: 11 h 58 min last, 12 h longest
    std::fs::write(dir.join("state/vpn.json"), r#"{"session": null, "history": [{"start": 1000, "end": 44200, "length_s": 43200}, {"start": 50000, "end": 93080, "length_s": 43080}]}"#).unwrap();
    let s = start(&dir, &config(&py, "[vpn]\nprocess = \"tunnel\"\nlimit = \"12h\"\n"));
    let v = read_vpn(&s);
    assert_eq!(v["state"], "up", "{v}");
    assert_eq!(v["since"].as_f64(), Some(start_t));
    let up = v["up_s"].as_f64().unwrap();
    assert!((22320.0..22500.0).contains(&up), "{v}");
    assert_eq!((v["limit_s"].as_f64(), v["longest_s"].as_f64(), v["last_s"].as_f64()), (Some(43200.0), Some(43200.0), Some(43080.0)), "{v}");
}

#[test]
fn a_session_seen_up_before_and_gone_now_goes_into_the_history() {
    let dir = scratch("down");
    let py = fake_python(&dir, "{\"process_start\": null}", None);
    // the server saw it up 5 s ago, since one hour ago
    let t = now();
    std::fs::write(dir.join("state/vpn.json"), json!({"session": {"up": true, "since": t - 3600.0, "exact": true, "seen": t - 5.0}, "history": []}).to_string()).unwrap();
    let s = start(&dir, &config(&py, "[vpn]\nprocess = \"tunnel\"\n"));
    let v = read_vpn(&s);
    assert_eq!(v["state"], "down", "{v}");
    assert!((v["since"].as_f64().unwrap() - t).abs() < 90.0, "{v}");
    assert_eq!(v["up_s"], Value::Null);
    assert_eq!(v["limit_s"], Value::Null);
    let len = v["last_s"].as_f64().unwrap();
    assert!((3600.0..3700.0).contains(&len), "{v}");
    let saved: Value = serde_json::from_slice(&std::fs::read(dir.join("state/vpn.json")).unwrap()).unwrap();
    assert_eq!(saved["history"].as_array().unwrap().len(), 1, "{saved}");
    assert_eq!(saved["history"][0]["start"].as_f64(), Some(t - 3600.0));
}

#[test]
fn a_reader_that_fails_is_unknown_with_its_reason_and_never_up() {
    let dir = scratch("unknown");
    let py = fake_python(&dir, "", Some("access is denied"));
    let s = start(&dir, &config(&py, "[vpn]\nprocess = \"tunnel\"\n"));
    let v = read_vpn(&s);
    assert_eq!(v["state"], "unknown", "{v}");
    assert!(v["reason"].as_str().unwrap().contains("access is denied"), "{v}");
    assert_eq!((v["since"].clone(), v["up_s"].clone()), (Value::Null, Value::Null));
}

#[test]
fn no_vpn_table_reads_nothing_and_sends_nothing() {
    let dir = scratch("absent");
    let py = dir.join("python.exe");
    job::core::exe::write_exe(&py, format!("#!/bin/sh\necho x >> '{}'\n", dir.join("ran").display()), 0o755).unwrap();
    let s = start(&dir, &config(&py, ""));
    assert!(status(&s).as_object().unwrap().get("vpn").is_none());
    assert!(!dir.join("state/vpn.json").exists());
}

// ---------------- the warnings: one before the cut, one at a drop, one Waiting item while cluster jobs wait ----------------

/// `vpn.json` as a server left it `ago` seconds ago: up since `up_s` seconds ago, or nothing.
fn saved_up(dir: &Path, up_s: f64) -> f64 {
    let t = now();
    std::fs::write(dir.join("state/vpn.json"), json!({"session": {"up": true, "since": t - up_s, "exact": true, "seen": t - 5.0}, "history": []}).to_string()).unwrap();
    t - up_s
}

/// The `vpn` block once this server's own reading is in.
fn read_new(s: &Server, dir: &Path, after: f64) -> Value {
    let t0 = Instant::now();
    loop {
        let saved = std::fs::read(dir.join("state/vpn.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        if saved.is_some_and(|v| v["session"]["seen"].as_f64().is_some_and(|t| t >= after)) {
            let v = status(s)["vpn"].clone();
            if v["state"] != "unknown" {
                return v;
            }
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no new vpn reading");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn get(s: &Server, path: &str) -> Value {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(c, "GET {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n\r\n", s.port).unwrap();
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    serde_json::from_str(text.split_once("\r\n\r\n").expect("headers").1).expect("JSON")
}

/// The VPN's messages in the chat, once there are `n` of them.
fn chat_vpn(s: &Server, n: usize) -> Vec<Value> {
    let t0 = Instant::now();
    loop {
        status(s);
        let c = get(s, "/api/chat?thread=all&since=0");
        let m: Vec<Value> = c["messages"].as_array().unwrap().iter().filter(|m| m["kind"] == "vpn").cloned().collect();
        if m.len() >= n {
            return m;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no vpn message in the chat: {c}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

const LIMITED: &str = "[vpn]\nprocess = \"tunnel\"\nlimit = \"10h\"\n";
const WITH_LINK: &str = "[vpn]\nprocess = \"tunnel\"\nlimit = \"10h\"\nsignin_url = \"https://vpn.example.org/signin\"\n";

#[test]
fn the_warning_before_the_cut_is_given_once_also_past_a_restart() {
    let dir = scratch("warn");
    // 9 h 30 min up of a 10 h limit: 30 min, the default `vpn_warn_before`, are left
    let since = saved_up(&dir, 34200.0);
    let py = fake_python(&dir, &format!(r#"{{"process_start": {since}}}"#), None);
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    let v = read_new(&s, &dir, t);
    let notices = v["notices"].as_array().expect("a notice").clone();
    assert_eq!(notices.len(), 1, "{v}");
    assert_eq!(notices[0]["kind"], "warn");
    assert_eq!(notices[0]["text"], "The cluster VPN is cut in about 30 min (up 9 h 30 of 10 h).");
    assert_eq!(v["signin_url"], "https://vpn.example.org/signin");
    let chat = chat_vpn(&s, 1);
    assert_eq!((chat[0]["text"].clone(), chat[0]["url"].clone()), (notices[0]["text"].clone(), json!("https://vpn.example.org/signin")));
    drop(s);
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    let v = read_new(&s, &dir, t);
    assert_eq!(v["notices"].as_array().map(Vec::len), Some(1), "the same connection is warned of once: {v}");
    assert_eq!(chat_vpn(&s, 1).len(), 1);
}

#[test]
fn a_connection_with_more_than_the_warning_time_left_gives_no_warning() {
    let dir = scratch("early");
    let since = saved_up(&dir, 34200.0);
    let py = fake_python(&dir, &format!(r#"{{"process_start": {since}}}"#), None);
    let t = now();
    let s = start(&dir, &format!("vpn_warn_before = \"20m\"\n{}", config(&py, LIMITED)));
    let v = read_new(&s, &dir, t);
    assert!(v.get("notices").is_none(), "{v}");
}

#[test]
fn a_drop_is_said_once_with_its_time_and_length() {
    let dir = scratch("drop");
    saved_up(&dir, 9.0 * 3600.0 + 56.0 * 60.0);
    let py = fake_python(&dir, r#"{"process_start": null}"#, None);
    let t = now();
    let s = start(&dir, &config(&py, LIMITED));
    let v = read_new(&s, &dir, t);
    let notices = v["notices"].as_array().expect("a notice").clone();
    assert_eq!(notices.len(), 1, "{v}");
    let hm = job::core::when::format_in(notices[0]["t"].as_f64().unwrap(), &job::core::when::local_zone(), "%H:%M").unwrap();
    assert_eq!(notices[0]["text"], format!("The cluster VPN dropped at {hm} after 9 h 56."));
    assert_eq!(chat_vpn(&s, 1)[0]["text"], notices[0]["text"]);
}

#[test]
fn a_start_with_the_vpn_down_says_nothing() {
    for (name, saved) in [("cold", None), ("cold_down", Some(json!({"session": {"up": false, "since": 1000.0, "exact": false, "seen": 1000.0}, "history": []})))] {
        let dir = scratch(name);
        if let Some(v) = saved {
            std::fs::write(dir.join("state/vpn.json"), v.to_string()).unwrap();
        }
        let py = fake_python(&dir, r#"{"process_start": null}"#, None);
        let t = now();
        let s = start(&dir, &config(&py, LIMITED));
        let v = read_new(&s, &dir, t);
        assert_eq!(v["state"], "down", "{v}");
        assert!(v.get("notices").is_none(), "{name}: {v}");
    }
}

fn cluster_job(dir: &Path, id: &str, extra: Value) {
    let mut rec = json!({"id": id, "state": "queued", "submitted": now(), "name": "fixture", "cmd": "true", "project": "p"});
    rec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
    std::fs::write(dir.join(format!("state/jobs/{id}.json")), rec.to_string()).unwrap();
}

fn vpn_items(st: &Value) -> Vec<Value> {
    st["waiting"].as_array().expect("waiting").iter().filter(|w| w["kind"] == "vpn").cloned().collect()
}

#[test]
fn a_down_vpn_is_a_waiting_item_only_while_a_cluster_job_waits() {
    let dir = scratch("item");
    let py = fake_python(&dir, r#"{"process_start": null}"#, None);
    cluster_job(&dir, "0101-000000-aaaa", json!({}));
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    read_new(&s, &dir, t);
    assert_eq!(vpn_items(&status(&s)), Vec::<Value>::new(), "a job of this PC is not held up");
    cluster_job(&dir, "0101-000001-bbbb", json!({"on": "node1"}));
    cluster_job(&dir, "0101-000002-cccc", json!({"on": "node1", "state": "running", "started": now()}));
    let t0 = Instant::now();
    let item = loop {
        let items = vpn_items(&status(&s));
        if items.first().is_some_and(|w| w["text"].as_str().unwrap().contains("2 cluster jobs")) {
            break items;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no item: {items:?}");
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(item.len(), 1);
    assert_eq!(item[0]["text"], "The cluster VPN is down: 2 cluster jobs wait. Reconnect it on the PC.");
    assert_eq!((item[0]["fixed"].clone(), item[0]["url"].clone()), (json!(true), json!("https://vpn.example.org/signin")));
    drop(s);
    let py = fake_python(&dir, &format!(r#"{{"process_start": {}}}"#, now()), None);
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    read_new(&s, &dir, t);
    assert_eq!(vpn_items(&status(&s)), Vec::<Value>::new(), "gone when the VPN is up");
}

#[test]
fn an_unreadable_vpn_gives_no_line_and_no_item() {
    let dir = scratch("unreadable_item");
    saved_up(&dir, 34200.0);
    cluster_job(&dir, "0101-000001-bbbb", json!({"on": "node1"}));
    let py = fake_python(&dir, "", Some("no rights"));
    let s = start(&dir, &config(&py, LIMITED));
    let t0 = Instant::now();
    let st = loop {
        let st = status(&s);
        if st["vpn"]["reason"].as_str().is_some_and(|r| r.contains("no rights")) {
            break st;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no reading: {}", st["vpn"]);
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(st["vpn"]["state"], "unknown");
    assert!(st["vpn"].get("notices").is_none(), "{st}");
    assert_eq!(vpn_items(&st), Vec::<Value>::new());
}

#[test]
fn a_signin_address_that_is_not_http_is_refused_with_its_key() {
    let dir = scratch("signin");
    std::fs::write(dir.join("config.toml"), "[vpn]\nprocess = \"a\"\nsignin_url = \"ftp://vpn.example.org\"\n").unwrap();
    let out = common::job(&dir).args(["ls"]).env("JOBS_STATE", dir.join("state")).env("JOB_CONFIG", dir.join("config.toml")).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("signin_url") && err.contains("http"), "{err}");
}
