//! The age of another tool's history file (`analytics_history`), on a real server over made-up state: the status carries the time of
//! the last write only once it is older than `analytics_history_stale_after` (default 26 h). Expected values are the file times
//! the test itself sets.

mod common;

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, SystemTime};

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

/// A file under `dir` whose last write was `age` ago; returns that time in whole seconds since 1970.
fn written(path: &Path, age: Duration) -> u64 {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "{}\n").unwrap();
    let t = SystemTime::now() - age;
    std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()
}

fn hours(h: u64) -> Duration {
    Duration::from_secs(h * 3600)
}

/// A server whose state folder is `dir/state`; `extra` is added to its config, its stderr goes to `dir/err.log`.
fn serve(dir: &Path, extra: &str) -> Server {
    for d in ["state", "home", "Code"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let d = dir.display();
    std::fs::write(dir.join("config.toml"), format!("state_dir = \"{d}/state\"\nproject_roots = [\"{d}/Code\"]\n{extra}")).unwrap();
    let err = std::fs::File::create(dir.join("err.log")).unwrap();
    let env = [("JOBS_STATE", dir.join("state")), ("HOME", dir.join("home")), ("JOB_BACKUPS", dir.join("backups")), ("JOB_PROJECT_ROOTS", dir.join("Code"))];
    let mut child = common::job(dir).args(["serve", "--port", "0"]).envs(env).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").stdout(Stdio::piped()).stderr(err).spawn().unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).unwrap();
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}: {}", std::fs::read_to_string(dir.join("err.log")).unwrap()));
    assert_ne!(port, 8765, "never the live dashboard's port");
    Server { child, port, dir: dir.to_path_buf() }
}

fn status(s: &Server, target: &str) -> Value {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    write!(c, "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", s.port).unwrap();
    let mut raw = vec![];
    c.read_to_end(&mut raw).unwrap();
    let at = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a header end");
    assert!(raw.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&raw[..at]));
    serde_json::from_slice(&raw[at + 4..]).unwrap()
}

/// The fallback lines about this reading in the server's log.
fn said(s: &Server) -> Vec<String> {
    let log = std::fs::read_to_string(s.dir.join("err.log")).unwrap();
    log.lines().filter(|l| l.contains("fallback") && l.contains("analytics history")).map(str::to_string).collect()
}

#[test]
fn a_fresh_file_at_the_default_place_shows_nothing() {
    let tmp = common::tmp("analytics/fresh");
    written(&tmp.join("state/analytics/history.jsonl"), hours(25));
    let s = serve(&tmp, "");
    let v = status(&s, "/api/status");
    assert!(v.get("analytics_history").is_none(), "{}", v["analytics_history"]);
    assert_eq!(said(&s), Vec::<String>::new());
}

#[test]
fn a_file_older_than_26_hours_is_sent_with_the_time_it_was_written() {
    let tmp = common::tmp("analytics/old");
    let at = written(&tmp.join("state/analytics/history.jsonl"), hours(62));
    let s = serve(&tmp, "");
    let v = status(&s, "/api/status");
    assert_eq!(v["analytics_history"]["written"].as_u64(), Some(at), "{}", v["analytics_history"]);
    assert_eq!(said(&s), Vec::<String>::new());
}

#[test]
fn no_setting_and_no_file_at_the_default_place_shows_nothing_and_says_nothing() {
    let tmp = common::tmp("analytics/none");
    let s = serve(&tmp, "");
    let v = status(&s, "/api/status");
    assert!(v.get("analytics_history").is_none(), "{}", v["analytics_history"]);
    assert_eq!(said(&s), Vec::<String>::new());
}

#[test]
fn a_configured_file_and_age_are_read_from_the_config() {
    let tmp = common::tmp("analytics/set");
    let file = tmp.join("elsewhere/runs.jsonl");
    let at = written(&file, hours(2));
    let s = serve(&tmp, &format!("analytics_history = '{}'\nanalytics_history_stale_after = \"1h\"\n", file.display()));
    let v = status(&s, "/api/status");
    assert_eq!(v["analytics_history"]["written"].as_u64(), Some(at), "{}", v["analytics_history"]);
}

#[test]
fn a_configured_file_that_is_missing_is_said_once_and_shows_nothing() {
    let tmp = common::tmp("analytics/missing");
    let s = serve(&tmp, &format!("analytics_history = '{}'\n", tmp.join("gone.jsonl").display()));
    for _ in 0..3 {
        let v = status(&s, "/api/status");
        assert!(v.get("analytics_history").is_none(), "{}", v["analytics_history"]);
        std::thread::sleep(Duration::from_millis(1500));
    }
    assert_eq!(said(&s).len(), 1, "{:?}", said(&s));
}

#[test]
fn the_slow_version_stays_while_the_file_is_unchanged() {
    let tmp = common::tmp("analytics/slow");
    written(&tmp.join("state/analytics/history.jsonl"), hours(62));
    let s = serve(&tmp, "");
    std::thread::sleep(Duration::from_secs(3)); // the first scans and samples
    let first = status(&s, "/api/status");
    assert!(first.get("analytics_history").is_some(), "no line to hold");
    std::thread::sleep(Duration::from_secs(3));
    let second = status(&s, &format!("/api/status?shave={}", first["slow_ver"].as_str().unwrap()));
    assert_eq!(second["slow_ver"], first["slow_ver"]);
    assert!(second.get("analytics_history").is_none(), "sent again though held: {}", second["analytics_history"]);
}
