//! SIGTERM to a real `job serve` (`src/web/stop.rs`): a restart never silently drops a request someone is waiting on. Expected
//! values come from the spec (`softrestart`): a request in flight gets its full answer; a held question is answered 503
//! `{"state":"restarting","id":...}` with `Retry-After`, neither listed nor answerable at the next server until posted again,
//! and then listed once under its old id; a `next` waiter gets 204 at once; the process is gone within `stop_grace` even with
//! a request that never ends, which (not being safe to repeat) is closed without an answer.

mod common;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

/// The `stop_grace` these servers run with.
const GRACE: Duration = Duration::from_secs(3);
/// How much later than asked a loaded machine may be.
const SLACK: Duration = Duration::from_secs(2);
const SID: &str = "aaaabbbb-1111-2222-3333-444455556666";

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

fn scratch(name: &str) -> common::Tmp {
    let dir = common::tmp(format!("soft_stop/{name}"));
    std::fs::create_dir_all(dir.join("state/connector")).unwrap();
    std::fs::create_dir_all(dir.join("state/logs")).unwrap();
    std::fs::create_dir_all(dir.join("Code")).unwrap();
    dir
}

/// A server on the folder `dir`, on a port of its own.
fn serve(dir: &Path) -> Server {
    serve_holding(dir, "10m")
}

/// As [`serve`], holding each request of a question `tap_hold` long.
fn serve_holding(dir: &Path, tap_hold: &str) -> Server {
    let env = [("JOBS_STATE", dir.join("state")), ("JOB_CONFIG", dir.join("config.toml")), ("JOB_PROJECT_ROOTS", dir.join("Code")), ("JOB_BACKUPS", dir.join("backups"))];
    let mut child = common::job(dir).args(["serve", "--port", "0"]).envs(env).env("JOB_STOP_GRACE", "3s").env("JOB_TAP_HOLD", tap_hold).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    assert_ne!(port, 8765, "never the live dashboard's port");
    Server { child, port }
}

#[derive(Debug)]
struct Reply {
    code: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }
}

/// The whole reply on a connection the server closes. A bare closed socket fails here.
fn read_reply(mut s: TcpStream) -> Reply {
    let mut raw = vec![];
    s.read_to_end(&mut raw).expect("a reply, then the end");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no reply: the socket closed after {text:?}"));
    let length: usize = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).map_or(0, |v| v.trim().parse().unwrap());
    assert_eq!(body.len(), length, "the whole body: {text:?}");
    Reply { code: head.split(' ').nth(1).unwrap().parse().unwrap(), head: head.into(), body: body.into() }
}

impl Server {
    fn send(&self, raw: &str) -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        s
    }
    fn get_open(&self, target: &str) -> TcpStream {
        self.send(&format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", self.port))
    }
    fn get(&self, target: &str) -> Reply {
        read_reply(self.get_open(target))
    }
    fn post_head(&self, target: &str, length: usize, headers: &str) -> String {
        format!("POST {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n{headers}\r\n", self.port)
    }
    fn page(&self, target: &str, body: &Value) -> Reply {
        let b = body.to_string();
        read_reply(self.send(&(self.post_head(target, b.len(), "X-Requested-By: jobs-dashboard\r\n") + &b)))
    }
    /// The question hook's request, which the server holds.
    fn ask(&self) -> TcpStream {
        let b = json!({"session_id": SID, "tool_use_id": "toolu_1", "questions": questions()}).to_string();
        self.send(&(self.post_head("/api/voice-question/ask", b.len(), "") + &b))
    }
    fn held(&self) -> Vec<Value> {
        let r = self.get("/api/status");
        assert_eq!(r.code, 200, "{r:?}");
        r.json()["questions"]["open"].as_array().unwrap().iter().filter(|e| e.get("voice_until").is_some()).cloned().collect()
    }
    fn wait_held(&self) -> Value {
        let t = Instant::now();
        loop {
            if let Some(e) = self.held().pop() {
                return e;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "the question is never listed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn term(&self) -> Instant {
        // SAFETY: a signal to the child this test started
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) }, 0);
        Instant::now()
    }
    /// How long after `since` the process was gone; it ends itself, successfully.
    fn gone(&mut self, since: Instant) -> Duration {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                let took = since.elapsed();
                assert!(status.success(), "{status}");
                eprintln!("stop time: {:.2} s", took.as_secs_f64());
                return took;
            }
            assert!(since.elapsed() < GRACE + SLACK + SLACK, "the server did not stop");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn questions() -> Value {
    json!([{"question": "Merge it now?", "header": "Merge", "multiSelect": false, "options": [{"label": "Now", "description": "today"}, {"label": "Wait", "description": ""}]}])
}

/// Long enough for the server to have read what was sent.
fn settle() {
    std::thread::sleep(Duration::from_millis(400));
}

#[test]
fn a_request_in_flight_gets_its_full_answer() {
    let dir = scratch("in_flight");
    let mut f = serve(&dir);
    let body = json!({"on": true}).to_string();
    let mut s = f.send(&(f.post_head("/api/auto-held", body.len(), "X-Requested-By: jobs-dashboard\r\n") + &body[..3]));
    settle();
    let t = f.term();
    settle();
    assert!(TcpStream::connect(("127.0.0.1", f.port)).is_err(), "no new connection is accepted");
    s.write_all(&body.as_bytes()[3..]).unwrap();
    let r = read_reply(s);
    assert_eq!(r.code, 200, "{r:?}");
    assert_eq!(r.json()["on"], json!(true), "{r:?}");
    assert!(f.gone(t) < GRACE, "it does not wait out the bound once nothing is in flight");
}

/// Asks, waits until listed, stops the server and reads the asker's 503; returns the listed entry.
fn hold_and_stop(dir: &Path) -> Value {
    let mut old = serve(dir);
    let asker = old.ask();
    let listed = old.wait_held();
    let t = old.term();
    let r = read_reply(asker);
    assert_eq!(r.code, 503, "{r:?}");
    assert!(r.head.contains("\r\nRetry-After: "), "{r:?}");
    assert_eq!(r.json(), json!({"ok": false, "state": "restarting", "why": "restarting: ask again", "id": listed["id"]}));
    assert!(old.gone(t) < GRACE);
    listed
}

#[test]
fn a_question_cut_off_by_a_restart_is_hidden_until_it_is_posted_again() {
    let dir = scratch("held");
    let listed = hold_and_stop(&dir);
    let new = serve(&dir);
    let open = new.get("/api/status").json()["questions"].clone();
    assert_eq!(open, json!({"open": []}), "no card for a question no request waits for");
    let path = format!("/api/voice-question/{}/answer", listed["id"].as_str().unwrap());
    let r = new.page(&path, &json!({"answers": {"Merge it now?": "Wait"}}));
    assert!(r.code == 404 || r.code == 410, "a tap is not accepted: {r:?}");
    let asker = new.ask();
    new.wait_held();
    let held = new.held();
    assert_eq!(held.len(), 1, "one card: {held:?}");
    for key in ["id", "session", "questions", "t", "voice_until", "tap"] {
        assert_eq!(held[0][key], listed[key], "{key}");
    }
    let r = new.page(&path, &json!({"answers": {"Merge it now?": "Wait"}}));
    assert_eq!(r.code, 200, "{r:?}");
    assert_eq!(read_reply(asker).json()["answers"], json!({"Merge it now?": "Wait"}));
}

/// No request waits at the moment of the stop: the ask and an answer tapped just then are both there for the hook's next request.
#[test]
fn an_answer_tapped_between_two_requests_survives_a_restart() {
    let dir = scratch("gap");
    let mut old = serve_holding(&dir, "1s");
    let asker = old.ask();
    let listed = old.wait_held();
    assert_eq!(read_reply(asker).json(), json!({"state": "held", "ask": listed["id"]}));
    let body = json!({"answers": {"Merge it now?": "Wait"}}).to_string();
    let path = format!("/api/voice-question/{}/answer", listed["id"].as_str().unwrap());
    let tap = old.send(&(old.post_head(&path, body.len(), "X-Requested-By: jobs-dashboard\r\n") + &body));
    settle();
    let t = old.term();
    let r = read_reply(tap);
    assert_eq!((r.code, r.json()), (200, json!({"ok": true, "kept": true})), "{r:?}");
    assert!(old.gone(t) < GRACE);
    let new = serve(&dir);
    assert_eq!(new.get("/api/status").json()["questions"], json!({"open": []}), "no card until the hook is back");
    let v = read_reply(new.ask()).json();
    assert_eq!((v["state"].clone(), v["answers"].clone()), (json!("answered"), json!({"Merge it now?": "Wait"})), "{v}");
}

#[test]
fn a_file_of_held_questions_that_cannot_be_read_does_not_stop_the_start() {
    let dir = scratch("bad_file");
    std::fs::write(dir.join("state/held_asks.json"), "not json").unwrap();
    let f = serve(&dir);
    assert_eq!(f.get("/api/status").code, 200);
}

#[test]
fn a_next_waiter_gets_204_at_once() {
    let dir = scratch("next");
    let mut f = serve(&dir);
    let s = f.get_open("/api/voice-question/next?wait=50");
    settle();
    let t = f.term();
    let r = read_reply(s);
    assert_eq!(r.code, 204, "{r:?}");
    assert!(t.elapsed() < SLACK, "{:?}", t.elapsed());
    assert!(f.gone(t) < GRACE);
}

#[test]
fn a_request_that_never_ends_is_closed_at_the_bound() {
    let dir = scratch("never");
    // a log that is a pipe nobody writes: opening it never returns
    let pipe = std::ffi::CString::new(dir.join("state/logs/0101-100000-aaa1.log").to_str().unwrap()).unwrap();
    // SAFETY: a NUL-terminated path
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    let mut f = serve(&dir);
    let s = f.get_open("/api/log/0101-100000-aaa1");
    let idle = f.send("");
    settle();
    let t = f.term();
    let mut s = s;
    let mut got = vec![];
    s.read_to_end(&mut got).expect("the server closes the connection");
    assert_eq!(String::from_utf8_lossy(&got), "", "no 503: a request that may have acted is not said to be refused");
    let took = f.gone(t);
    assert!(took >= GRACE - Duration::from_millis(100) && took < GRACE + SLACK, "{took:?}");
    drop(idle);
}
