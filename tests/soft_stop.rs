//! SIGTERM to a real `job serve` (`src/web/stop.rs`): a restart never silently drops a request someone is waiting on. Expected
//! values come from the spec (`softrestart`): a request in flight gets its full answer; a held question is answered 503
//! `{"state":"restarting","id":...}` with `Retry-After`, listed as held by the next server and takes an answer there; a
//! `next` waiter gets 204 at once; the process is gone within `stop_grace` even with a request that never ends.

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
    let env = [("JOBS_STATE", dir.join("state")), ("JOB_CONFIG", dir.join("config.toml")), ("JOB_PROJECT_ROOTS", dir.join("Code")), ("JOB_BACKUPS", dir.join("backups"))];
    let mut child = common::job(dir).args(["serve", "--port", "0"]).envs(env).env("JOB_STOP_GRACE", "3s").env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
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

#[test]
fn a_held_question_is_handed_back_and_held_again() {
    let dir = scratch("held");
    let mut old = serve(&dir);
    let asker = old.ask();
    let listed = old.wait_held();
    let t = old.term();
    let r = read_reply(asker);
    assert_eq!(r.code, 503, "{r:?}");
    assert!(r.head.contains("\r\nRetry-After: "), "{r:?}");
    assert_eq!(r.json(), json!({"ok": false, "state": "restarting", "why": "restarting: ask again", "id": listed["id"]}));
    assert!(old.gone(t) < GRACE);

    let mut new = serve(&dir);
    let again = new.held().pop().expect("listed as held by the new server");
    for key in ["id", "session", "questions", "t", "voice_until", "tap"] {
        assert_eq!(again[key], listed[key], "{key}");
    }
    assert_eq!(again["questions"][0]["question"], json!("Merge it now?"));
    assert_eq!(again["questions"][0]["options"][1]["label"], json!("Wait"));
    let path = format!("/api/voice-question/{}/answer", listed["id"].as_str().unwrap());
    let r = new.page(&path, &json!({"answers": {"Merge it now?": "Wait"}}));
    assert_eq!((r.code, r.json()["state"].clone()), (202, json!("recorded")), "not said to be sent: {r:?}");
    let status = new.get("/api/status").json();
    assert_eq!(status["questions"]["answered"][0]["done"]["state"], json!("recorded"), "{status}");
    assert_eq!(status["questions"]["answered"][0]["done"]["answer"], json!("Wait"));
    // a second restart keeps the recorded answer, and the same tool use asking again gets it
    let t = new.term();
    new.gone(t);
    let third = serve(&dir);
    let r = read_reply(third.ask());
    assert_eq!(r.code, 200, "{r:?}");
    assert_eq!(r.json()["state"], json!("answered"));
    assert_eq!(r.json()["answers"], json!({"Merge it now?": "Wait"}));
}

#[test]
fn asking_again_before_any_answer_takes_back_the_same_question() {
    let dir = scratch("again");
    let mut old = serve(&dir);
    let asker = old.ask();
    let listed = old.wait_held();
    let t = old.term();
    assert_eq!(read_reply(asker).code, 503);
    old.gone(t);
    let new = serve(&dir);
    let asker = new.ask();
    settle();
    let held = new.held();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0]["id"], listed["id"]);
    let path = format!("/api/voice-question/{}/answer", listed["id"].as_str().unwrap());
    let r = new.page(&path, &json!({"answers": {"Merge it now?": "Now"}}));
    assert_eq!(r.code, 200, "a request waits again, so it is sent: {r:?}");
    assert_eq!(read_reply(asker).json()["answers"], json!({"Merge it now?": "Now"}));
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
fn a_request_that_never_ends_is_told_restarting_at_the_bound() {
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
    let r = read_reply(s);
    assert_eq!(r.code, 503, "{r:?}");
    assert_eq!(r.json()["state"], json!("restarting"));
    let took = f.gone(t);
    assert!(took >= GRACE - Duration::from_millis(100) && took < GRACE + SLACK, "{took:?}");
    drop(idle);
}
