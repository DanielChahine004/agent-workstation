//! Answering a selector question by a tap on the dashboard (switch "Answer by tap"), against a real `job serve` over its socket, so a
//! hook that goes away is a real closed connection. No call and no phone connector exists here: only the tap switch may hold.
//! Expected values come from the spec (`plan/specs/tapanswer.md`). The 600 s limit, by a fake clock, is in `voice_question.rs`.

mod common;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const SID: &str = "aaaabbbb-1111-2222-3333-444455556666";

struct Fx {
    server: Child,
    port: u16,
    dir: common::Tmp,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn read_reply(s: &mut TcpStream) -> (u16, Value) {
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).expect("a whole reply");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no reply: {text:?}"));
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_string())))
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = common::tmp(format!("tap_answer/{name}"));
        std::fs::create_dir_all(dir.join("state/connector")).unwrap();
        std::fs::create_dir_all(dir.join("Code")).unwrap();
        let env = [("JOBS_STATE", dir.join("state")), ("JOB_CONFIG", dir.join("config.toml")), ("JOB_PROJECT_ROOTS", dir.join("Code")), ("JOB_BACKUPS", dir.join("backups"))];
        let mut server = common::job(&dir).args(["serve", "--port", "0"]).envs(env).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, dir }
    }

    fn open_socket(&self, method: &str, path: &str, headers: &str, body: Option<&Value>) -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let body = body.map(Value::to_string);
        let len = body.as_ref().map(|b| format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len())).unwrap_or_default();
        s.write_all(format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n{headers}{len}\r\n{}", self.port, body.unwrap_or_default()).as_bytes()).unwrap();
        s
    }

    fn page(&self, path: &str, body: &Value) -> (u16, Value) {
        read_reply(&mut self.open_socket("POST", path, "X-Requested-By: jobs-dashboard\r\nSec-Fetch-Site: same-origin\r\n", Some(body)))
    }

    fn get(&self, path: &str) -> Value {
        let (c, v) = read_reply(&mut self.open_socket("GET", path, "", None));
        assert_eq!(c, 200, "{path}: {v}");
        v
    }

    fn token(&self) -> Value {
        self.get("/api/nudge-template")["token"].clone()
    }

    fn switch_on(&self) {
        let (c, v) = self.page("/api/connector/answer-by-tap", &json!({"on": true, "token": self.token()}));
        assert_eq!((c, v["on"].clone()), (200, json!(true)), "{v}");
    }

    /// The hook's request, left waiting on its socket.
    fn ask(&self) -> TcpStream {
        self.open_socket("POST", "/api/voice-question/ask", "", Some(&json!({"session_id": SID, "tool_use_id": "toolu_1", "questions": questions()})))
    }

    /// The held question's entry, once listed.
    fn listed(&self) -> Value {
        let t0 = Instant::now();
        loop {
            let v = self.get("/api/status");
            if let Some(e) = v["questions"]["open"].as_array().unwrap().iter().find(|e| e.get("voice_until").is_some()) {
                return e.clone();
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "the question is never listed");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The finished entries, once there is one.
    fn answered(&self) -> Vec<Value> {
        let t0 = Instant::now();
        loop {
            let v = self.get("/api/status");
            if let Some(a) = v["questions"]["answered"].as_array().filter(|a| !a.is_empty()) {
                return a.clone();
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "no finished question is listed");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn map_lines(&self) -> Vec<Value> {
        self.get("/api/voice-acts")["recent"].as_array().unwrap().clone()
    }
}

fn questions() -> Value {
    json!([{"question": "Merge it now?", "header": "Merge", "multiSelect": false, "options": [{"label": "Merge now (Recommended)", "description": "today"}, {"label": "Wait"}]}])
}

fn good() -> Value {
    json!({"Merge it now?": "Merge now (Recommended)"})
}

fn answer_path(e: &Value) -> String {
    format!("/api/voice-question/{}/answer", e["id"].as_str().unwrap())
}

#[test]
fn with_the_switch_stored_off_nothing_is_held() {
    let f = Fx::new("off");
    assert_eq!(f.page("/api/connector/answer-by-tap", &json!({"on": false})).0, 200);
    assert_eq!(read_reply(&mut f.ask()), (200, json!({"state": "off"})));
}

#[test]
fn with_nothing_stored_a_question_is_held_for_a_tap() {
    let f = Fx::new("unstored");
    let mut hook = f.ask();
    let e = f.listed();
    assert_eq!(e["tap"], json!(true), "{e}");
    assert_eq!(f.page(&answer_path(&e), &json!({"answers": good()})).0, 200);
    assert_eq!(read_reply(&mut hook).1["state"], json!("answered"));
}

#[test]
fn only_the_page_turns_the_switch_on_and_it_is_kept() {
    let f = Fx::new("switch");
    assert_eq!(f.page("/api/connector/answer-by-tap", &json!({"on": true})).0, 403, "no page token");
    f.switch_on();
    let file: Value = serde_json::from_str(&std::fs::read_to_string(f.dir.join("state/connector/tapq.json")).unwrap()).unwrap();
    assert_eq!(file["on"], json!(true));
}

#[test]
fn with_the_switch_on_a_question_is_held_with_no_call_and_a_tap_answers_it() {
    let f = Fx::new("tap");
    f.switch_on();
    let mut hook = f.ask();
    let e = f.listed();
    assert_eq!((e["tap"].clone(), e["session"].clone()), (json!(true), json!(SID)), "{e}");
    let held_for = e["voice_until"].as_f64().unwrap() - e["t"].as_f64().unwrap();
    assert!((held_for - 690.0).abs() < 1e-3, "each request held 600 s by default, and 90 s for the next: {held_for}");
    assert_eq!(f.page(&answer_path(&e), &json!({"answers": good()})), (200, json!({"ok": true})));
    let (c, v) = read_reply(&mut hook);
    assert_eq!((c, v["state"].clone(), v["answers"].clone()), (200, json!("answered"), good()), "{v}");
    let said = v["additionalContext"].as_str().unwrap();
    assert!(said.contains("through the dashboard page") && !said.contains("tapped"), "{said}");
    let done = f.answered();
    assert_eq!((done[0]["id"].clone(), done[0]["done"]["state"].clone(), done[0]["done"]["answer"].clone()), (e["id"].clone(), json!("sent"), json!("Merge now (Recommended)")), "{done:?}");
    let lines = f.map_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!((lines[0]["by"].clone(), lines[0]["title"].clone()), (json!("page"), json!("answer to session aaaabbbb, Merge: Merge now (Recommended)")));
}

#[test]
fn an_answer_that_is_no_label_is_refused_and_the_question_stays_held() {
    let f = Fx::new("nolabel");
    f.switch_on();
    let mut hook = f.ask();
    let e = f.listed();
    let (c, v) = f.page(&answer_path(&e), &json!({"answers": {"Merge it now?": "Merge now"}}));
    assert_eq!(c, 422, "{v}");
    assert_eq!(f.page(&answer_path(&e), &json!({"answers": good()})).0, 200);
    assert_eq!(read_reply(&mut hook).1["state"], json!("answered"));
}

#[test]
fn show_it_there_now_returns_released_to_the_waiting_hook() {
    let f = Fx::new("release");
    f.switch_on();
    let mut hook = f.ask();
    let e = f.listed();
    let path = format!("/api/voice-question/{}/release", e["id"].as_str().unwrap());
    assert_eq!(f.page(&path, &json!({})), (200, json!({"ok": true})));
    assert_eq!(read_reply(&mut hook), (200, json!({"state": "released"})));
    assert!(f.get("/api/status")["questions"]["open"].as_array().unwrap().is_empty());
    assert_eq!(f.page(&answer_path(&e), &json!({"answers": good()})).0, 404, "released: no longer held");
}

#[test]
fn a_hook_that_went_away_means_the_answer_reached_nobody() {
    let f = Fx::new("gone");
    f.switch_on();
    let hook = f.ask();
    let e = f.listed();
    // The session was interrupted: the hook's connection closes. Dropping it is not enough here: a server that another test
    // is starting holds a copy of every socket of this process until it execs, and the connection stays open while any copy
    // does (CI, 4bef88c: 200 instead of 410). `shutdown` closes the connection whatever copies exist; one is held to show it.
    let _copy = hook.try_clone().unwrap();
    hook.shutdown(Shutdown::Both).unwrap();
    let (c, v) = f.page(&answer_path(&e), &json!({"answers": good()}));
    assert_eq!(c, 410, "{v}");
    assert!(v["why"].as_str().unwrap().contains("reached nobody"), "{v}");
    let done = f.answered();
    assert_eq!(done[0]["done"]["state"], json!("nobody"), "{done:?}");
    assert!(f.get("/api/status")["questions"]["open"].as_array().unwrap().is_empty(), "the hold has ended");
    assert!(f.map_lines().is_empty(), "no Map line for an answer nobody got");
}
