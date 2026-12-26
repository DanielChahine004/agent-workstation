//! End to end: everything that waits on the user is in the one list `/api/status` `waiting`, and each new item is alerted once.
//! `job serve` on a port of its own with scratch state and made-up projects; the push side is the notifier with a store in the
//! scratch folder, so nothing is sent.

mod common;
use job::push::notify::Notifier;
use job::push::store::{self, Store};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

/// The ISO time `ago` seconds back.
fn iso(ago: f64) -> String {
    jiff::Timestamp::from_second((now() - ago) as i64).unwrap().to_string()
}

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

fn serve(dir: &Path) -> (Child, u16) {
    let env = [
        ("JOBS_STATE", dir.join("state")),
        ("JOB_CONFIG", dir.join("config.toml")),
        ("JOB_PROJECT_ROOTS", dir.join("code")),
        ("JOBS_OPT", dir.join("opt")),
        ("JOB_BACKUPS", dir.join("backups")),
    ];
    let mut server = common::job(dir).args(["serve", "--port", "0"]).envs(env).env("JOBRS_TEST_UNITS", "1").env_remove("JOBS_WIN_CODE").stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
    let mut first = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    assert_ne!(port, 8765, "never the live dashboard's port");
    (server, port)
}

impl Fx {
    /// A made-up project `alpha` with an empty plan; `setup` writes more before the server starts.
    fn new(name: &str, setup: impl FnOnce(&Path)) -> Fx {
        let dir = common::tmp(format!("waitlist/{name}"));
        std::fs::create_dir_all(dir.join("code/alpha/plan")).unwrap();
        std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
        std::fs::create_dir_all(dir.join("opt")).unwrap();
        std::fs::write(dir.join("code/alpha/correspondence.md"), "# Alpha\n").unwrap();
        setup(&dir);
        let (server, port) = serve(&dir);
        Fx { server, port, dir }
    }

    fn restart(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        (self.server, self.port) = serve(&self.dir);
    }

    fn request(&self, method: &str, path: &str, body: &str) -> (u16, Value) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        write!(s, "{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", self.port, body.len()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let code = text.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = text.split_once("\r\n\r\n").expect("headers").1;
        (code, serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.into())))
    }

    fn status(&self) -> Value {
        let (c, v) = self.request("GET", "/api/status", "");
        assert_eq!(c, 200, "{v}");
        v
    }

    fn until(&self, what: &str, f: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            let s = self.status();
            if f(&s) {
                return s;
            }
            assert!(t0.elapsed() < Duration::from_secs(40), "never saw: {what}: waiting = {}", s["waiting"]);
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn tree(&self, lines: &[Value]) {
        std::fs::write(self.dir.join("code/alpha/plan/tree.jsonl"), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    }
}

fn step(id: &str, wait: &str, written_ago: f64) -> Value {
    json!({"id": id, "parent": null, "state": "open", "short": "Made up?", "title": "Made up", "question": "Is the made-up box right?", "result": "Built", "written": iso(written_ago), "wait": wait, "options": ["Yes", "No"]})
}

fn of_kind<'a>(s: &'a Value, kind: &str) -> Vec<&'a Value> {
    s["waiting"].as_array().expect("waiting is a list").iter().filter(|w| w["kind"] == kind).collect()
}

#[test]
fn a_waiting_step_is_in_the_list_until_it_is_answered_or_put_aside() {
    if common::skip_without_systemd("a_waiting_step_is_in_the_list_until_it_is_answered_or_put_aside") {
        return;
    }
    let fx = Fx::new("step", |_| {});
    fx.tree(&[step("a", "Deploy the made-up box?", 10.0)]);
    let s = fx.until("the step", |s| of_kind(s, "step").len() == 1);
    let w = of_kind(&s, "step")[0];
    assert_eq!((w["project"].clone(), w["id"].clone(), w["text"].clone(), w["options"].clone()), (json!("alpha"), json!("a"), json!("Deploy the made-up box?"), json!(["Yes", "No"])));
    // answered
    let mut done = step("a", "Deploy the made-up box?", 10.0);
    done["reply"] = json!({"text": "Yes", "at": iso(0.0)});
    fx.tree(&[done]);
    fx.until("the answered step gone", |s| of_kind(s, "step").is_empty());
    // put aside, by the page's own route
    fx.tree(&[step("b", "And this one?", 10.0)]);
    fx.until("the second step", |s| of_kind(s, "step").len() == 1);
    let (c, v) = fx.request("POST", "/api/aside", r#"{"project":"alpha","kind":"step","id":"b","when":"the made-up reply arrives"}"#);
    assert_eq!(c, 200, "{v}");
    fx.until("the step put aside gone", |s| of_kind(s, "step").is_empty());
}

#[test]
fn every_kind_of_waiting_thing_is_listed() {
    if common::skip_without_systemd("every_kind_of_waiting_thing_is_listed") {
        return;
    }
    let fx = Fx::new("kinds", |d| {
        std::fs::write(d.join("code/alpha/correspondence.md"), "# Alpha\n\n## Waiting on you\n\n- Read the made-up note.\n").unwrap();
        std::fs::write(d.join("code/alpha/plan/waiting.jsonl"), format!("{}\n", json!({"id": "w1", "kind": "review", "title": "Review the made-up draft", "reaches_others": false, "t": now()}))).unwrap();
        std::fs::write(d.join("state/command_cards.json"), json!([{"id": "c1", "title": "Remove the made-up folder", "why": "w", "back": "b", "by": "x", "session": null, "dir": d.join("code/alpha").display().to_string(),
            "text": "true", "to": "", "does": [], "effect": null, "risk": "", "when": "now", "created": now(), "status": "ready"}]).to_string()).unwrap();
        // a project with a tree but no correspondence.md is listed too
        std::fs::create_dir_all(d.join("code/gamma/plan")).unwrap();
        std::fs::write(d.join("code/gamma/plan/tree.jsonl"), format!("{}\n", step("g", "Gamma asks?", 10.0))).unwrap();
    });
    fx.tree(&[step("a", "Deploy?", 10.0), json!({"id": "p", "parent": "a", "state": "planned", "short": "Plan?", "title": "Plan", "written": iso(10.0), "plan": "Do the made-up thing", "decides": "Which box"})]);
    let s = fx.until("all kinds", |s| ["item", "step", "plan", "wait_item", "command"].iter().all(|k| !of_kind(s, k).is_empty()));
    let one = |k: &str, project: &str| of_kind(&s, k).into_iter().find(|w| w["project"] == project).unwrap_or_else(|| panic!("no {k} of {project}: {}", s["waiting"])).clone();
    assert_eq!(one("item", "alpha")["text"], "Read the made-up note.");
    assert_eq!(one("wait_item", "alpha")["text"], "Review the made-up draft");
    assert_eq!(one("command", "alpha")["text"], "Remove the made-up folder");
    assert_eq!(one("plan", "alpha")["text"], "Which box");
    assert_eq!(one("step", "gamma")["text"], "Gamma asks?");
    assert_eq!(s["waiting"].as_array().unwrap().len(), 6);
    // each new one has a chat line, also a correspondence item under no session's heading (the chat itself files none for it)
    let t0 = Instant::now();
    loop {
        let chat = fx.request("GET", "/api/chat?thread=alpha&since=0", "").1;
        if chat["messages"].as_array().unwrap().iter().any(|m| m["kind"] == "wait" && m["text"] == "Read the made-up note.") {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "no chat line for the item: {chat}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn pushes(n: &mut Notifier, st: &Value) -> Vec<Value> {
    n.step(st, now());
    std::mem::take(&mut n.out).into_iter().map(|m| m.payload).filter(|p| p["title"].as_str().is_some_and(|t| t.starts_with("Waiting on you"))).collect()
}

#[test]
fn each_new_item_is_alerted_once_also_past_a_restart() {
    if common::skip_without_systemd("each_new_item_is_alerted_once_also_past_a_restart") {
        return;
    }
    let mut fx = Fx::new("alert", |_| {});
    let push = fx.dir.join("push");
    store::init(&push, None, "https://dash.example").unwrap();
    let st = Arc::new(Store::open(&push).unwrap());
    let key = job::push::crypto::b64u(&[&[4u8][..], &[1u8; 64][..]].concat());
    st.upsert("https://push.example/one", &key, &job::push::crypto::b64u(&[2u8; 16]), "test", None, None).unwrap();
    let mut n = Notifier::new(Arc::clone(&st));
    fx.until("the first sample", |s| s["plan_docs"].as_array().is_some_and(|r| !r.is_empty()));
    let long = format!("Deploy the made-up box? {}", "x".repeat(150));
    // "old" was written an hour ago: listed, never alerted
    fx.tree(&[step("new", &long, 5.0), step("old", "An old made-up question?", 3600.0)]);
    let s = fx.until("the alert", |s| s["wait_notices"].as_array().is_some_and(|a| !a.is_empty()));
    assert_eq!(of_kind(&s, "step").len(), 2);
    let got = pushes(&mut n, &s);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["title"], "Waiting on you: Alpha");
    let body = got[0]["body"].as_str().unwrap();
    assert!(body.starts_with("Deploy the made-up box?") && body.chars().count() <= 120, "{body}");
    assert!(pushes(&mut n, &fx.status()).is_empty(), "a second poll");
    // a chat line for it
    let chat = fx.request("GET", "/api/chat?thread=alpha&since=0", "").1;
    assert_eq!(chat["messages"].as_array().unwrap().iter().filter(|m| m["kind"] == "wait").count(), 1, "{chat}");
    fx.restart();
    std::thread::sleep(Duration::from_secs(12)); // two passes of the server's loop
    let s = fx.until("both steps again", |s| of_kind(s, "step").len() == 2);
    assert!(s["wait_notices"].as_array().is_none_or(|a| a.len() == 1), "{}", s["wait_notices"]);
    assert!(pushes(&mut Notifier::new(Arc::clone(&st)), &s).is_empty(), "a restarted add-on");
    let chat = fx.request("GET", "/api/chat?thread=alpha&since=0", "").1;
    assert_eq!(chat["messages"].as_array().unwrap().iter().filter(|m| m["kind"] == "wait").count(), 1, "{chat}");
}
