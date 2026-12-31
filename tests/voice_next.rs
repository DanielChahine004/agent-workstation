//! `GET /api/voice-question/next?wait=N&after=T` (`src/web/voice_question.rs`): waiting for the next held question. Expected values
//! come from the spec (`plan/specs/qnext.md`): 200 with the held entries of the status, 204 after `wait`, 400, 429 past 8 waiters.
//! Held questions are held by the tap switch (on when nothing is stored).

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::{Peer, Req};
use job::web::routes::handle;
use job::web::idle::Decision;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const SID: &str = "aaaabbbb-1111-2222-3333-444455556666";
const NEXT: &str = "/api/voice-question/next";
/// The spec's limit on waiters.
const LIMIT: usize = 8;

struct Fx {
    app: Arc<App>,
    clock: Arc<Mutex<f64>>,
    _dir: common::Tmp,
}

fn request(method: &str, target: &str, host: &str, body: Option<&Value>, extra: &[(&str, &str)]) -> Req {
    let bytes = body.map(|b| b.to_string().into_bytes());
    let mut headers = vec![("Host".to_string(), host.to_string())];
    headers.extend(extra.iter().map(|(a, b)| (a.to_string(), b.to_string())));
    headers.extend(bytes.as_ref().map(|b| ("Content-Length".to_string(), b.len().to_string())));
    let peer = Some(Peer { addr: "127.0.0.1".parse().unwrap(), server_port: 8765 });
    Req { method: method.into(), target: target.into(), headers, content_length: bytes.as_ref().map(Vec::len), body: bytes.unwrap_or_default(), peer }
}

fn run(app: &Arc<App>, req: &Req) -> (u16, Value) {
    let out = handle(app, req);
    (out.code, serde_json::from_slice(&out.body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.body).into_owned())))
}

fn questions() -> Value {
    json!([{"question": "Merge it now?", "header": "Merge", "multiSelect": false, "options": [{"label": "Now", "description": "today"}, {"label": "Wait"}]}])
}

fn fx(name: &str) -> Fx {
    let dir = common::tmp(format!("voice_next/{name}"));
    std::fs::create_dir_all(dir.join("state/connector")).unwrap();
    std::fs::create_dir_all(dir.join("Code")).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/Code\"]\nopt_root = \"{0}/opt\"\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let mut app = App::new(Ctx::with_config(cfg, dir.to_path_buf()));
    let clock = Arc::new(Mutex::new(1000.0));
    let c = Arc::clone(&clock);
    app.voice_q.clock = Arc::new(move || *c.lock().unwrap());
    let app = Arc::new(app);
    app.docs.load().unwrap();
    let mut v = Map::new();
    v.insert("agents".into(), json!([{"id": SID, "name": "Alpha", "open_url": null, "asks": []}]));
    v.insert("jobs".into(), json!([]));
    v.insert("machine".into(), json!({}));
    v.insert("history".into(), json!([]));
    app.set_latest(Ok(Arc::new(Sample { v, t: 1000.0, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
    Fx { app, clock, _dir: dir }
}

impl Fx {
    fn get(&self, target: &str) -> (u16, Value) {
        run(&self.app, &request("GET", target, "127.0.0.1:8765", None, &[]))
    }
    fn page(&self, target: &str, body: &Value) -> (u16, Value) {
        run(&self.app, &request("POST", target, "127.0.0.1:8765", Some(body), &[("X-Requested-By", "jobs-dashboard"), ("Sec-Fetch-Site", "same-origin")]))
    }
    fn status_held(&self) -> Vec<Value> {
        let (c, v) = self.get("/api/status");
        assert_eq!(c, 200, "{v}");
        v["questions"]["open"].as_array().unwrap().iter().filter(|e| e.get("voice_until").is_some()).cloned().collect()
    }
    /// An ask at clock time `t`, held on its own thread; returns its listed entry.
    fn hold(&self, tool_use_id: &str, t: f64) -> Value {
        *self.clock.lock().unwrap() = t;
        let app = Arc::clone(&self.app);
        let body = json!({"session_id": SID, "tool_use_id": tool_use_id, "questions": questions()});
        let req = request("POST", "/api/voice-question/ask", "127.0.0.1:8765", Some(&body), &[("Content-Type", "application/json")]);
        let ask = std::thread::spawn(move || run(&app, &req));
        let before = Instant::now();
        loop {
            if let Some(e) = self.status_held().into_iter().find(|e| e["t"] == json!(t)) {
                return e;
            }
            assert!(!ask.is_finished(), "the ask was not held: {:?}", ask.join());
            assert!(before.elapsed() < Duration::from_secs(10), "the question is never listed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn wait_for(&self, query: &str) -> JoinHandle<(u16, Value)> {
        let app = Arc::clone(&self.app);
        let req = request("GET", &format!("{NEXT}?{query}"), "127.0.0.1:8765", None, &[]);
        std::thread::spawn(move || run(&app, &req))
    }
    /// Waits for the event "`n` requests are waiting"; a request that returns first fails the test.
    fn registered(&self, waiters: &mut Vec<JoinHandle<(u16, Value)>>, n: usize) {
        let before = Instant::now();
        while self.app.voice_q.waiting() < n {
            if let Some(i) = waiters.iter().position(JoinHandle::is_finished) {
                panic!("a waiter returned early: {:?}", waiters.remove(i).join().unwrap());
            }
            assert!(before.elapsed() < Duration::from_secs(10), "{} of {n} waiting", self.app.voice_q.waiting());
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn release(&self, e: &Value) {
        let path = format!("/api/voice-question/{}/release", e["id"].as_str().unwrap());
        assert_eq!(self.page(&path, &json!({})), (200, json!({"ok": true})));
    }
}

fn ids(v: &Value) -> Vec<String> {
    v["open"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn a_held_question_is_returned_at_once_as_status_lists_it() {
    let f = fx("at_once");
    f.hold("t1", 1001.0);
    let (c, v) = f.get(&format!("{NEXT}?wait=30"));
    assert_eq!(c, 200, "{v}");
    assert_eq!(v, json!({"open": f.status_held()}));
    assert_eq!(v["open"][0]["agent"], json!("Alpha"), "{v}");
}

#[test]
fn a_later_ask_wakes_the_waiter() {
    let f = fx("wakes");
    let a = f.hold("t1", 1001.0);
    let mut w = vec![f.wait_for("wait=50&after=1001")];
    f.registered(&mut w, 1);
    let b = f.hold("t2", 1002.0);
    let (c, v) = w.pop().unwrap().join().unwrap();
    assert_eq!(c, 200, "{v}");
    assert_eq!(ids(&v), [a["id"].as_str().unwrap(), b["id"].as_str().unwrap()], "{v}");
    assert_eq!(f.app.voice_q.waiting(), 0);
}

#[test]
fn nothing_held_gives_204_and_no_body() {
    let f = fx("timeout");
    for query in ["", "?wait=1"] {
        assert_eq!(f.get(&format!("{NEXT}{query}")), (204, json!("")), "{query}");
    }
}

#[test]
fn after_leaves_out_an_older_question() {
    let f = fx("after");
    f.hold("t1", 1001.0);
    assert_eq!(f.get(&format!("{NEXT}?after=1001")), (204, json!("")), "not later than");
    assert_eq!(f.get(&format!("{NEXT}?after=1000.5")).0, 200);
}

#[test]
fn a_question_answered_or_released_is_not_returned() {
    let f = fx("released");
    let a = f.hold("t1", 1001.0);
    f.release(&a);
    assert_eq!(f.get(NEXT), (204, json!("")), "released");
    let b = f.hold("t2", 1002.0);
    let path = format!("/api/voice-question/{}/answer", b["id"].as_str().unwrap());
    assert_eq!(f.page(&path, &json!({"answers": {"Merge it now?": "Now"}})).0, 200);
    assert_eq!(f.get(NEXT), (204, json!("")), "answered");
    // released while a request waits: the next wake does not carry it
    let c = f.hold("t3", 1003.0);
    let mut w = vec![f.wait_for("wait=50&after=1003")];
    f.registered(&mut w, 1);
    f.release(&c);
    let d = f.hold("t4", 1004.0);
    let (code, v) = w.pop().unwrap().join().unwrap();
    assert_eq!(code, 200, "{v}");
    assert_eq!(ids(&v), [d["id"].as_str().unwrap()], "{v}");
}

/// A renewed request is the same ask: asked when it was, so whoever waits for a new question is not woken for it.
#[test]
fn a_renewed_request_is_no_new_question() {
    let f = fx("renewed");
    let a = f.hold("t1", 1001.0);
    *f.clock.lock().unwrap() = 1602.0; // past the request's 600 s
    let t0 = Instant::now();
    while f.status_held()[0]["voice_until"] != json!(1692.0) {
        assert!(t0.elapsed() < Duration::from_secs(10), "the first request never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    let app = Arc::clone(&f.app);
    let body = json!({"session_id": SID, "tool_use_id": "t1", "questions": questions()});
    let req = request("POST", "/api/voice-question/ask", "127.0.0.1:8765", Some(&body), &[("Content-Type", "application/json")]);
    let _renewal = std::thread::spawn(move || run(&app, &req));
    while f.status_held()[0]["voice_until"] != json!(2292.0) {
        assert!(t0.elapsed() < Duration::from_secs(10), "the second request never held: {:?}", f.status_held());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ids(&f.get(NEXT).1), [a["id"].as_str().unwrap()]);
    assert_eq!(f.get(&format!("{NEXT}?after=1001")), (204, json!("")), "not a new question");
}

#[test]
fn a_bad_parameter_is_400_naming_it() {
    let f = fx("bad");
    for (query, name) in [("wait=51", "wait"), ("wait=x", "wait"), ("wait=-1", "wait"), ("wait=1.5", "wait"), ("after=x", "after"), ("after=nan", "after")] {
        let (c, v) = f.get(&format!("{NEXT}?{query}"));
        assert_eq!(c, 400, "{query}: {v}");
        assert!(v["why"].as_str().is_some_and(|w| w.starts_with(name)), "{query}: {v}");
    }
}

#[test]
fn a_waiter_past_the_limit_is_429_and_others_are_still_served() {
    let f = fx("limit");
    let mut w: Vec<_> = (0..LIMIT).map(|_| f.wait_for("wait=50")).collect();
    f.registered(&mut w, LIMIT);
    let (c, v) = f.get(&format!("{NEXT}?wait=1"));
    assert_eq!(c, 429, "{v}");
    assert_eq!(f.get(NEXT), (204, json!("")), "a request that does not wait takes no place");
    assert_eq!(f.get("/api/status").0, 200);
    // the ask itself is served while 8 wait, and wakes all of them
    f.hold("t1", 1001.0);
    for h in w {
        assert_eq!(h.join().unwrap().0, 200);
    }
    assert_eq!(f.app.voice_q.waiting(), 0);
}

#[test]
fn the_host_rule_is_that_of_the_status() {
    let f = fx("host");
    for host in ["127.0.0.1:8765", "pc.tail1234.ts.net", "evil.example"] {
        let code = |t: &str| run(&f.app, &request("GET", t, host, None, &[])).0;
        let want = if code("/api/status") == 200 { 204 } else { 403 };
        assert_eq!(code(NEXT), want, "{host}");
    }
}

#[test]
fn the_route_is_listed_as_a_view_with_its_query() {
    let list = job::web::route_list::to_json();
    let r = list["routes"].as_array().unwrap().iter().find(|r| r["path"] == NEXT).expect("listed");
    assert_eq!((r["method"].clone(), r["kind"].clone(), r["query"].clone()), (json!("GET"), json!("view"), json!(["wait", "after"])), "{r}");
}

// ---------------------------------------------------------------- over the socket of a real `job serve`

struct Server {
    child: Child,
    port: u16,
    _dir: common::Tmp,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn new(name: &str) -> Server {
        let dir = common::tmp(format!("voice_next/{name}"));
        std::fs::create_dir_all(dir.join("state/connector")).unwrap();
        std::fs::create_dir_all(dir.join("Code")).unwrap();
        let env = [("JOBS_STATE", dir.join("state")), ("JOB_CONFIG", dir.join("config.toml")), ("JOB_PROJECT_ROOTS", dir.join("Code")), ("JOB_BACKUPS", dir.join("backups"))];
        let mut child = common::job(&dir).args(["serve", "--port", "0"]).envs(env).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Server { child, port, _dir: dir }
    }
    fn open(&self, target: &str) -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        s.write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", self.port).as_bytes()).unwrap();
        s
    }
    fn code(&self, target: &str) -> u16 {
        let mut s = self.open(target);
        let mut raw = [0u8; 12];
        s.read_exact(&mut raw).expect("a status line");
        String::from_utf8_lossy(&raw[9..]).parse().unwrap()
    }
}

/// Has a reply (or an end) arrived on this waiting socket?
fn replied(s: &TcpStream) -> bool {
    s.set_nonblocking(true).unwrap();
    let r = s.peek(&mut [0]);
    s.set_nonblocking(false).unwrap();
    !matches!(r, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

#[test]
fn a_client_that_goes_away_frees_its_place() {
    let f = Server::new("gone");
    let wait = format!("{NEXT}?wait=50");
    let mut held: Vec<TcpStream> = (0..LIMIT).map(|_| f.open(&wait)).collect();
    // full once a probe is refused; a probe that got in before a waiter takes its place, and that waiter is sent again
    let before = Instant::now();
    loop {
        let code = f.code(&format!("{NEXT}?wait=1"));
        if code == 429 {
            break;
        }
        assert_eq!(code, 204);
        for s in &mut held {
            if replied(s) {
                *s = f.open(&wait);
            }
        }
        assert!(before.elapsed() < Duration::from_secs(20), "the places never fill");
    }
    drop(held);
    // their 50 s have not passed: only their going away can free a place
    let before = Instant::now();
    while f.code(&format!("{NEXT}?wait=1")) != 204 {
        assert!(before.elapsed() < Duration::from_secs(20), "the places of the gone clients are never freed");
    }
}
