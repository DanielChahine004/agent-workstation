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

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vpn").join(name);
    let _ = std::fs::remove_dir_all(&dir);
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
