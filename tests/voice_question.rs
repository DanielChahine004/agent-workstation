//! Answering a selector question by voice (`src/web/voice_question.rs`): `POST /api/voice-question/ask` (the PreToolUse hook),
//! `POST /api/voice-question/<id>/answer`, the switch `POST /api/connector/answer-by-voice`, the entry in the status'
//! `questions.open`, the Map line, and the step answer route now open to voice. Expected values come from the spec
//! (`plan/specs/voice_question_routes.md`).

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::{Peer, Req};
use job::web::idle::Decision;
use job::web::route_list::{weight, ROUTES};
use job::web::routes::{handle, wants_body};
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SECRET: &str = "s3cret-value";
const PORT: u16 = 8765;
const SID: &str = "aaaabbbb-1111-2222-3333-444455556666";

struct Fx {
    app: Arc<App>,
    dir: common::Tmp,
}

/// A voice server of the test's own that answers every GET with `body`.
fn voice_server(body: &'static str) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/call", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut s, &mut buf).unwrap();
            std::io::Write::write_fmt(&mut s, format_args!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())).unwrap();
        }
    });
    url
}

/// `wait` is how long an ask is held (the server's is 120 s). A call is live.
fn fx(name: &str, wait: Duration) -> Fx {
    fx_url(name, wait, Some(voice_server(r#"{"live": true, "questions_heard": true}"#)))
}

/// `url` is the config key `voice_call_url`.
fn fx_url(name: &str, wait: Duration, url: Option<String>) -> Fx {
    fx_clock(name, wait, url, None)
}

/// As [`fx_url`], with the hold measured by `clock`.
fn fx_clock(name: &str, wait: Duration, url: Option<String>, clock: Option<Arc<std::sync::Mutex<f64>>>) -> Fx {
    let dir = common::tmp(format!("voice_question/{name}"));
    std::fs::create_dir_all(dir.join("state/connector")).unwrap();
    std::fs::create_dir_all(dir.join("Code/demo/plan")).unwrap();
    std::fs::write(dir.join("Code/demo/correspondence.md"), "# Demo\n").unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/Code\"]\nopt_root = \"{0}/opt\"\nvoice_acts_need_tap = true\n", dir.display());
    let toml = match url {
        Some(u) => format!("{toml}voice_call_url = \"{u}\"\n"),
        None => toml,
    };
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let mut app = App::new(Ctx::with_config(cfg, dir.to_path_buf()));
    app.voice_q.wait = wait;
    if let Some(c) = clock {
        app.voice_q.clock = Arc::new(move || *c.lock().unwrap());
    }
    let app = Arc::new(app);
    app.docs.load().unwrap();
    std::fs::write(dir.join("state/connector/deliver.json"), json!({"secret": SECRET}).to_string()).unwrap();
    std::fs::write(dir.join("state/connector/act.json"), json!({"on": true}).to_string()).unwrap();
    // these tests are about the hold for voice: "Answer by tap" (on when nothing is stored) is stored off; a tap test stores it on
    std::fs::write(dir.join("state/connector/tapq.json"), json!({"on": false}).to_string()).unwrap();
    let f = Fx { app, dir };
    f.agents(&[json!({"id": SID, "name": "Alpha", "open_url": null, "asks": []})]);
    f
}

fn questions() -> Value {
    json!([
        {"question": "Which scope?", "header": "Scope", "multiSelect": false, "options": [{"label": "Keep", "description": "as is"}, {"label": "Cut"}]},
        {"question": "Which parts?", "header": "Parts", "multiSelect": true, "options": [{"label": "A"}, {"label": "B, and C"}, {"label": "D"}]}
    ])
}

fn peer() -> Option<Peer> {
    Some(Peer { addr: "127.0.0.1".parse().unwrap(), server_port: PORT })
}

fn request(method: &str, path: &str, body: Option<&Value>, mut h: Vec<(&str, &str)>, peer: Option<Peer>) -> Req {
    let bytes = body.map(|b| b.to_string().into_bytes());
    let len = bytes.as_ref().map(|b| ("Content-Length".to_string(), b.len().to_string()));
    let headers = h.drain(..).map(|(a, b)| (a.to_string(), b.to_string())).chain(len).collect();
    Req { method: method.into(), target: path.into(), headers, content_length: bytes.as_ref().map(Vec::len), body: bytes.unwrap_or_default(), peer }
}

impl Fx {
    fn send(&self, req: Req) -> (u16, Value) {
        let out = handle(&self.app, &req);
        (out.code, serde_json::from_slice(&out.body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.body).into_owned())))
    }
    fn agents(&self, agents: &[Value]) {
        let mut v = Map::new();
        v.insert("agents".into(), json!(agents));
        v.insert("jobs".into(), json!([]));
        v.insert("machine".into(), json!({}));
        v.insert("history".into(), json!([]));
        self.app.set_latest(Ok(Arc::new(Sample { v, t: now(), rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
    }
    /// The request the hook sends: this PC, plain JSON, no token, no special header.
    fn ask_req(body: &Value, extra: &[(&str, &str)]) -> Req {
        let mut h = vec![("Host", "127.0.0.1:8765"), ("Content-Type", "application/json")];
        for (a, b) in extra {
            h.retain(|(k, _)| k != a);
            h.push((a, b));
        }
        request("POST", "/api/voice-question/ask", Some(body), h, peer())
    }
    /// An ask held on its own thread.
    fn hold(&self, tool_use_id: &str) -> std::thread::JoinHandle<(u16, Value)> {
        self.hold_with(tool_use_id, questions())
    }
    fn hold_with(&self, tool_use_id: &str, questions: Value) -> std::thread::JoinHandle<(u16, Value)> {
        let app = Arc::clone(&self.app);
        let req = Fx::ask_req(&json!({"session_id": SID, "tool_use_id": tool_use_id, "questions": questions}), &[]);
        std::thread::spawn(move || {
            let out = handle(&app, &req);
            (out.code, serde_json::from_slice(&out.body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.body).into_owned())))
        })
    }
    fn open(&self) -> Vec<Value> {
        let (c, v) = self.send(request("GET", "/api/status", None, vec![("Host", "127.0.0.1:8765")], None));
        assert_eq!(c, 200, "{v}");
        v["questions"]["open"].as_array().unwrap().clone()
    }
    /// The entry with `voice_until`, once the held ask is listed.
    fn listed(&self) -> Value {
        let t0 = Instant::now();
        loop {
            if let Some(e) = self.open().into_iter().find(|e| e.get("voice_until").is_some()) {
                return e;
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "the question is never listed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn token(&self) -> String {
        self.send(request("GET", "/api/nudge-template", None, vec![("Host", "127.0.0.1:8765")], None)).1["token"].as_str().unwrap().to_string()
    }
    fn page(&self, path: &str, body: &Value) -> (u16, Value) {
        self.send(request("POST", path, Some(body), vec![("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("Sec-Fetch-Site", "same-origin")], peer()))
    }
    fn switch(&self, on: bool) {
        let body = if on { json!({"on": true, "token": self.token()}) } else { json!({"on": false}) };
        let (c, v) = self.page("/api/connector/answer-by-voice", &body);
        assert_eq!((c, v["on"].clone()), (200, json!(on)), "{v}");
    }
    /// What the voice connector sends to run a route.
    fn voice(&self, path: &str, body: Value) -> Value {
        let h = vec![("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("X-Connector-Secret", SECRET)];
        let (c, v) = self.send(request("POST", "/api/connector/run", Some(&json!({"method": "POST", "path": path, "body": body})), h, peer()));
        assert_eq!((c, v["state"].as_str()), (200, Some("done")), "{v}");
        v
    }
    fn recent(&self) -> Vec<Value> {
        self.send(request("GET", "/api/voice-acts", None, vec![("Host", "127.0.0.1:8765")], None)).1["recent"].as_array().unwrap().clone()
    }
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

fn good() -> Value {
    json!({"Which scope?": "Keep", "Which parts?": "B, and C, D"})
}

#[test]
fn with_the_switch_off_the_headerless_post_of_the_hook_is_answered_off_at_once() {
    let f = fx("off", Duration::from_secs(60));
    let req = Fx::ask_req(&json!({"session_id": SID, "tool_use_id": "t1", "questions": questions()}), &[]);
    assert!(wants_body(&req), "the server must read the body");
    f.switch(false);
    let t0 = Instant::now();
    assert_eq!(f.send(req), (200, json!({"state": "off"})));
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(f.open().is_empty());
}

#[test]
fn ask_is_for_this_pc_only_and_refuses_a_bad_body() {
    let f = fx("local", Duration::from_secs(60));
    let body = json!({"session_id": SID, "tool_use_id": "t1", "questions": questions()});
    for extra in [("Host", "pc.tailnet.ts.net"), ("Origin", "https://evil.example"), ("Origin", "null"), ("X-Forwarded-For", "10.0.0.1"), ("Tailscale-User-Login", "x@y")] {
        let req = Fx::ask_req(&body, &[extra]);
        assert!(!wants_body(&req), "{extra:?}");
        assert_eq!(f.send(req).0, 403, "{extra:?}");
    }
    let mut far = Fx::ask_req(&body, &[]);
    far.peer = Some(Peer { addr: "192.168.1.9".parse().unwrap(), server_port: PORT });
    assert_eq!(f.send(far).0, 403, "a peer that is not this PC");
    f.switch(true);
    for bad in [json!({}), json!({"session_id": SID, "tool_use_id": "t", "questions": []}), json!({"session_id": SID, "tool_use_id": "t", "questions": [{"question": "q"}]})] {
        assert_eq!(f.send(Fx::ask_req(&bad, &[])).0, 400, "{bad}");
    }
}

#[test]
fn a_held_ask_is_listed_with_its_session_and_returns_the_voice_answer() {
    let f = fx("answered", Duration::from_secs(60));
    f.switch(true);
    let before = now();
    let t = f.hold("toolu_1");
    let e = f.listed();
    let id = e["id"].as_str().unwrap().to_string();
    assert!(id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()), "{e}");
    let until = e["voice_until"].as_f64().unwrap();
    assert!(until >= before + 60.0 && until <= now() + 60.0, "{e}");
    assert_eq!((e["session"].clone(), e["agent"].clone()), (json!(SID), json!("Alpha")), "the session's id and name");
    assert_eq!(e["questions"][0]["question"], json!("Which scope?"));
    assert_eq!(e["questions"][1]["multi"], json!(true));
    assert_eq!(e["questions"][1]["options"][1]["label"], json!("B, and C"));
    let v = f.voice(&format!("/api/voice-question/{id}/answer"), json!({"answers": good()}));
    assert_eq!((v["status"].clone(), v["result"].clone()), (json!(200), json!({"ok": true})), "{v}");
    assert_eq!(t.join().unwrap(), (200, json!({"state": "answered", "answers": good(), "source": "voice", "typed": []})));
    assert!(f.open().is_empty(), "answered: gone from the list");
    let r = f.recent();
    assert_eq!(r.len(), 1, "one Map line per voice answer: {r:?}");
    assert_eq!(r[0]["title"], json!("answer to Alpha, Scope: Keep; Parts: B, and C, D"));
}

#[test]
fn the_held_entry_replaces_the_scanned_one_of_the_same_tool_use() {
    let f = fx("merge", Duration::from_secs(60));
    f.agents(&[json!({"id": SID, "name": "Alpha", "open_url": null, "asks": [{"id": "toolu_1", "t": 5.0, "questions": []}]})]);
    f.switch(true);
    let t = f.hold("toolu_1");
    let id = f.listed()["id"].as_str().unwrap().to_string();
    assert_eq!(f.open().len(), 1);
    assert_eq!(f.page(&format!("/api/voice-question/{id}/answer"), &json!({"answers": good()})).0, 200);
    t.join().unwrap();
    assert!(f.recent().is_empty(), "an answer that is not by voice writes no voice line");
}

#[test]
fn an_unanswered_ask_times_out_and_then_cannot_be_answered() {
    let f = fx("timeout", Duration::from_millis(400));
    f.switch(true);
    let t = f.hold("toolu_1");
    let id = f.listed()["id"].as_str().unwrap().to_string();
    assert_eq!(t.join().unwrap(), (200, json!({"state": "timeout"})));
    assert!(f.open().is_empty());
    assert_eq!(f.page(&format!("/api/voice-question/{id}/answer"), &json!({"answers": good()})).0, 404);
    assert_eq!(f.page("/api/voice-question/0123456789abcdef/answer", &json!({"answers": good()})).0, 404);
}

#[test]
fn a_wrong_answer_is_422_naming_the_question_or_label_and_the_ask_stays_held() {
    let f = fx("bad", Duration::from_secs(60));
    f.switch(true);
    let t = f.hold("toolu_1");
    let id = f.listed()["id"].as_str().unwrap().to_string();
    let path = format!("/api/voice-question/{id}/answer");
    for (answers, names) in [
        (json!({"Which scope?": "Keep"}), "Which parts?"),
        (json!({"Which scope?": "Keep", "Which parts?": "A", "Who?": "A"}), "Who?"),
        (json!({"Which scope?": "Drop", "Which parts?": "A"}), "Drop"),
        (json!({"Which scope?": "Keep, Cut", "Which parts?": "A"}), "Keep, Cut"),
        (json!({"Which scope?": "Keep", "Which parts?": "A, E"}), "A, E"),
        (json!({"Which scope?": "Keep", "Which parts?": "A, A"}), "A, A"),
        (json!({"Which scope?": "Keep", "Which parts?": ["A"]}), "Which parts?"),
    ] {
        let (c, v) = f.page(&path, &json!({"answers": answers}));
        assert_eq!(c, 422, "{answers}: {v}");
        assert!(v["why"].as_str().unwrap().contains(names), "{answers}: {v}");
    }
    assert_eq!(f.page(&path, &json!({})).0, 422);
    assert_eq!(f.page(&path, &json!({"answers": {"Which scope?": "Cut", "Which parts?": "A, D"}})), (200, json!({"ok": true})));
    assert_eq!(t.join().unwrap().1["state"], json!("answered"));
}

#[test]
fn only_the_page_turns_the_switch_on_and_voice_never_writes_it() {
    let f = fx("switch", Duration::from_secs(60));
    assert_eq!(f.page("/api/connector/answer-by-voice", &json!({"on": true})).0, 403, "no page token");
    let h = vec![("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("X-Connector-Secret", SECRET)];
    let (_, v) = f.send(request("POST", "/api/connector/run", Some(&json!({"method": "POST", "path": "/api/connector/answer-by-voice", "body": {"on": true}})), h, peer()));
    assert_eq!(v["state"], json!("refused"), "{v}");
    assert!(!f.dir.join("state/connector/voiceq.json").exists());
    let weight = |p: &str| weight(ROUTES.iter().find(|r| r.path == p).unwrap(), true);
    assert_eq!(weight("/api/connector/answer-by-voice"), "never");
    assert_eq!(weight("/api/voice-question/ask"), "never");
    assert_eq!(weight("/api/voice-question/<id>/answer"), "light");
    f.switch(true);
    f.switch(false);
}

#[test]
fn voice_may_answer_a_waiting_step_but_not_approve_one() {
    let f = fx("step", Duration::from_secs(60));
    let tree = f.dir.join("Code/demo/plan/tree.jsonl");
    let lines = [
        json!({"id": "r", "parent": null, "state": "kept", "short": "root", "title": "Root", "result": "works"}),
        json!({"id": "c", "parent": "r", "state": "open", "short": "child", "title": "A child", "result": "running", "wait": "Which?", "options": ["left", "right"]}),
    ];
    std::fs::write(&tree, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    let v = f.voice("/api/tree/demo/step/c/answer", json!({"text": "left"}));
    assert_eq!(v["status"], json!(200), "{v}");
    let written: Value = serde_json::from_str(std::fs::read_to_string(&tree).unwrap().lines().nth(1).unwrap()).unwrap();
    assert_eq!(written["reply"]["text"], json!("left"));
    assert_eq!(weight(ROUTES.iter().find(|r| r.path == "/api/tree/<project>/step/<id>/approve").unwrap(), true), "never");
}

/// A root and one waiting step `c`: a harmless one, with `change` laid over it (the words are from the hook's list).
fn waiting_step(f: &Fx, change: &Value) -> PathBuf {
    let tree = f.dir.join("Code/demo/plan/tree.jsonl");
    let root = json!({"id": "r", "parent": null, "state": "kept", "short": "root", "title": "Root", "result": "works"});
    let mut step = json!({"id": "c", "parent": "r", "state": "open", "short": "child", "title": "A child", "result": "running", "wait": "Which?", "options": ["left", "right"]});
    for (k, v) in change.as_object().unwrap() {
        step[k.as_str()] = v.clone();
    }
    std::fs::write(&tree, format!("{root}\n{step}\n")).unwrap();
    tree
}

/// Each place a step can name an action that is hard to undo, and the answer sent to it.
fn tap_only_steps() -> Vec<(Value, &'static str)> {
    vec![
        (json!({"title": "Merge the branch"}), "left"),
        (json!({"short": "Delete the old runs?"}), "left"),
        (json!({"question": "Do we force-push the branch?"}), "left"),
        (json!({"wait": "Post the report upstream?"}), "left"),
        (json!({"options": ["merge it", "right"]}), "right"),
        (json!({}), "yes, wipe the disk"),
    ]
}

#[test]
fn voice_may_not_answer_a_step_that_names_something_hard_to_undo() {
    let f = fx("step_tap_only", Duration::from_secs(60));
    for (change, text) in tap_only_steps() {
        let tree = waiting_step(&f, &change);
        let before = std::fs::read_to_string(&tree).unwrap();
        let v = f.voice("/api/tree/demo/step/c/answer", json!({"text": text}));
        assert_eq!(v["status"], json!(409), "{change} {text}: {v}");
        assert!(v["result"].as_str().unwrap().contains("needs a tap in the app"), "{v}");
        assert_eq!(std::fs::read_to_string(&tree).unwrap(), before, "{change} {text}: nothing is written");
    }
}

#[test]
fn the_pages_own_tap_answers_every_such_step() {
    let f = fx("step_tapped", Duration::from_secs(60));
    for (change, text) in tap_only_steps() {
        let tree = waiting_step(&f, &change);
        assert_eq!(f.page("/api/tree/demo/step/c/answer", &json!({"text": text})), (200, json!({"ok": true})), "{change} {text}");
        let written: Value = serde_json::from_str(std::fs::read_to_string(&tree).unwrap().lines().nth(1).unwrap()).unwrap();
        assert_eq!(written["reply"]["text"], json!(text));
    }
}

#[test]
fn voice_cannot_approve_a_step_and_the_tap_can() {
    let f = fx("step_approve", Duration::from_secs(60));
    let tree = waiting_step(&f, &json!({"state": "planned", "title": "Merge the branch", "plan": "p", "decides": "d"}));
    let h = vec![("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("X-Connector-Secret", SECRET)];
    let (_, v) = f.send(request("POST", "/api/connector/run", Some(&json!({"method": "POST", "path": "/api/tree/demo/step/c/approve", "body": {}})), h, peer()));
    assert_eq!(v["state"], json!("refused"), "{v}");
    assert!(!std::fs::read_to_string(&tree).unwrap().contains("\"ok\""));
    assert_eq!(f.page("/api/tree/demo/step/c/approve", &json!({"token": f.app.tokens.issue_now()})), (200, json!({"ok": true})));
}

#[test]
fn voice_may_not_answer_a_selector_question_that_names_something_hard_to_undo() {
    for (n, (field, word)) in [("question", "Merge it now?"), ("header", "Delete"), ("label", "force-push"), ("description", "posts the report upstream")].into_iter().enumerate() {
        let f = fx(&format!("question_tap_only_{n}"), Duration::from_secs(60));
        f.switch(true);
        let mut q = json!({"question": "Which scope?", "header": "Scope", "options": [{"label": "Keep", "description": "as is"}, {"label": "Cut"}]});
        match field {
            "label" => q["options"][1]["label"] = json!(word),
            "description" => q["options"][1]["description"] = json!(word),
            k => q[k] = json!(word),
        }
        let text = q["question"].as_str().unwrap().to_string();
        let t = f.hold_with("toolu_1", json!([q]));
        let id = f.listed()["id"].as_str().unwrap().to_string();
        let path = format!("/api/voice-question/{id}/answer");
        let answers = json!({ text: "Keep" });
        let v = f.voice(&path, json!({"answers": answers}));
        assert_eq!(v["status"], json!(409), "{field}: {v}");
        assert!(v["result"]["why"].as_str().unwrap().contains("needs a tap in the app"), "{v}");
        assert!(f.recent().is_empty(), "no voice line for a refused answer");
        assert_eq!(f.page(&path, &json!({"answers": answers})), (200, json!({"ok": true})), "the tap still answers");
        assert_eq!(t.join().unwrap().1["state"], json!("answered"));
    }
}

#[test]
fn a_scanned_question_no_hook_holds_says_its_voice_window_passed() {
    // the 25 Dec slip: voice answered an open question by the tool use id the status listed, and got a bare 404
    let f = fx("lapsed", Duration::from_secs(60));
    f.agents(&[json!({"id": SID, "name": "Alpha", "open_url": null, "asks": [{"id": "toolu_1", "t": 5.0, "questions": questions()}]})]);
    let (code, body) = f.page("/api/voice-question/toolu_1/answer", &json!({"answers": good()}));
    assert_eq!(code, 409, "{body}");
    assert!(body.to_string().contains("voice window has passed"), "{body}");
}

/// The switch file as it was left on `set` seconds ago.
fn switch_left(f: &Fx, set: f64) {
    let r = json!({"on": true, "by": "a page on this PC", "t": now() - set});
    std::fs::write(f.dir.join("state/connector/voiceq.json"), r.to_string()).unwrap();
}

fn switch_file(f: &Fx) -> Value {
    serde_json::from_str(&std::fs::read_to_string(f.dir.join("state/connector/voiceq.json")).unwrap()).unwrap()
}

fn ask_once(f: &Fx) -> (u16, Value) {
    f.send(Fx::ask_req(&json!({"session_id": SID, "tool_use_id": "toolu_1", "questions": questions()}), &[]))
}

#[test]
fn a_switch_set_two_hours_ago_with_no_answer_since_is_still_on() {
    let f = fx_url("twohours", Duration::from_millis(100), None);
    switch_left(&f, 7200.0);
    let before = switch_file(&f);
    ask_once(&f);
    assert_eq!(switch_file(&f), before, "only the user writes the switch");
    assert_eq!(before["on"], true);
}

#[test]
fn a_missing_switch_file_reads_on() {
    let f = fx("missing", Duration::from_millis(100));
    assert_eq!(ask_once(&f), (200, json!({"state": "timeout"})));
    assert!(!f.dir.join("state/connector/voiceq.json").exists(), "reading writes nothing");
}

#[test]
fn a_stored_off_stays_off() {
    let f = fx("storedoff", Duration::from_secs(20));
    std::fs::write(f.dir.join("state/connector/voiceq.json"), json!({"on": false, "by": "x", "t": now() - 7200.0}).to_string()).unwrap();
    assert_eq!(ask_once(&f), (200, json!({"state": "off"})));
    assert_eq!(switch_file(&f)["on"], false);
}

#[test]
fn with_the_switch_on_and_no_live_call_no_question_is_held() {
    let gone = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/call", l.local_addr().unwrap())
    };
    for (name, url) in [("nokey", None), ("dead", Some(voice_server(r#"{"live": false}"#))), ("gone", Some(gone))] {
        let f = fx_url(&format!("nocall_{name}"), Duration::from_secs(20), url);
        f.switch(true);
        let t = Instant::now();
        assert_eq!(ask_once(&f), (200, json!({"state": "off"})), "{name}");
        assert!(t.elapsed() < Duration::from_secs(10), "{name}: {:?}", t.elapsed());
    }
}

#[test]
fn a_switch_file_that_cannot_be_parsed_is_an_error_naming_it() {
    let f = fx("damaged", Duration::from_secs(20));
    for text in ["{broken", "{}", r#"{"on": "yes"}"#] {
        std::fs::write(f.dir.join("state/connector/voiceq.json"), text).unwrap();
        let (code, v) = ask_once(&f);
        assert_eq!(code, 500, "{text}: {v}");
        assert!(v.to_string().contains("voiceq.json"), "{text}: {v}");
    }
}

/// The connector's record as its server keeps it, last used `ago` seconds ago (None: signed in, no request yet).
fn connector_used(f: &Fx, ago: Option<f64>) {
    let r = json!({"client_name": "Claude", "last_call_t": ago.map(|a| now() - a)});
    std::fs::write(f.dir.join("state/connector/tokens.json"), r.to_string()).unwrap();
}

/// No call, and a call that is live but hears no question (paused).
fn no_hearing_call() -> [(&'static str, Option<String>); 3] {
    [("nokey", None), ("nocall", Some(voice_server(r#"{"live": false, "questions_heard": false}"#))), ("paused", Some(voice_server(r#"{"live": true, "questions_heard": false}"#)))]
}

#[test]
fn a_connector_used_ten_seconds_ago_holds_the_question_with_no_call() {
    for (name, url) in no_hearing_call() {
        let f = fx_url(&format!("chat_recent_{name}"), Duration::from_millis(100), url);
        connector_used(&f, Some(10.0));
        assert_eq!(ask_once(&f), (200, json!({"state": "timeout"})), "{name}");
    }
}

#[test]
fn a_connector_silent_for_over_five_minutes_or_never_used_holds_nothing() {
    for (name, url) in no_hearing_call() {
        for (age, ago) in [("old", Some(301.0)), ("never", None)] {
            let f = fx_url(&format!("chat_silent_{name}_{age}"), Duration::from_secs(20), url.clone());
            connector_used(&f, ago);
            assert_eq!(ask_once(&f), (200, json!({"state": "off"})), "{name} {age}");
        }
    }
}

#[test]
fn a_recent_connector_holds_nothing_with_the_switch_off() {
    let f = fx_url("chat_switchoff", Duration::from_secs(20), None);
    connector_used(&f, Some(10.0));
    f.switch(false);
    assert_eq!(ask_once(&f), (200, json!({"state": "off"})));
}

#[test]
fn a_connector_record_that_cannot_be_read_is_an_error_naming_it() {
    let f = fx_url("chat_damaged", Duration::from_secs(20), None);
    for text in ["{broken", r#"{"last_call_t": "x"}"#] {
        std::fs::write(f.dir.join("state/connector/tokens.json"), text).unwrap();
        let (code, v) = ask_once(&f);
        assert_eq!(code, 500, "{text}: {v}");
        assert!(v.to_string().contains("tokens.json"), "{text}: {v}");
    }
}

/// The hold of one request by a clock of the test's own: 600 s by default, no sleeping it out; then the hook is told to post again.
#[test]
fn a_tap_hold_lasts_600_seconds_by_the_clock() {
    for (name, at, expect) in [("inside", 599.0, "answered"), ("over", 601.0, "held")] {
        let clock = Arc::new(std::sync::Mutex::new(1_000_000.0));
        let f = fx_clock(&format!("tapclock_{name}"), Duration::from_secs(60), None, Some(Arc::clone(&clock)));
        std::fs::write(f.dir.join("state/connector/tapq.json"), json!({"on": true}).to_string()).unwrap();
        let t = f.hold("toolu_1");
        let e = f.listed();
        // answerable at least until the request's hold ends and the 90 s grace after it
        assert_eq!(e["voice_until"], json!(1_000_690.0), "{e}");
        *clock.lock().unwrap() = 1_000_000.0 + at;
        if expect == "answered" {
            let path = format!("/api/voice-question/{}/answer", e["id"].as_str().unwrap());
            assert_eq!(f.page(&path, &json!({"answers": good()})).0, 200);
        }
        let v = t.join().unwrap().1;
        assert_eq!(v["state"], json!(expect), "{name}");
        if expect == "held" {
            assert_eq!(v, json!({"state": "held", "ask": e["id"]}));
        }
    }
}

/// Holds `toolu_1` for a tap and lets its first request run out: returns the listed entry. The clock then reads 1_000_601.
fn held_once(f: &Fx, clock: &Arc<std::sync::Mutex<f64>>) -> Value {
    let t = f.hold("toolu_1");
    let e = f.listed();
    *clock.lock().unwrap() = 1_000_601.0;
    assert_eq!(t.join().unwrap().1, json!({"state": "held", "ask": e["id"]}));
    e
}

fn answer_of(e: &Value) -> String {
    format!("/api/voice-question/{}/answer", e["id"].as_str().unwrap())
}

/// Taps on its own thread and returns once the server has the answer (`next` no longer counts the ask as waiting).
fn tap_in_the_gap(f: &Fx, e: &Value) -> std::thread::JoinHandle<(u16, Value)> {
    let app = Arc::clone(&f.app);
    let req = request("POST", &answer_of(e), Some(&json!({"answers": good()})), vec![("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("Sec-Fetch-Site", "same-origin")], peer());
    let t = std::thread::spawn(move || {
        let out = handle(&app, &req);
        (out.code, serde_json::from_slice(&out.body).unwrap())
    });
    let t0 = Instant::now();
    while f.send(request("GET", "/api/voice-question/next", None, vec![("Host", "127.0.0.1:8765")], None)).0 != 204 {
        assert!(t0.elapsed() < Duration::from_secs(10), "the tap never arrived");
        assert!(!t.is_finished(), "the tap did not wait for a request: {:?}", t.join());
        std::thread::sleep(Duration::from_millis(20));
    }
    t
}

#[test]
fn a_renewed_request_is_the_same_ask() {
    let (f, clock) = tap_fx("renew");
    let e = held_once(&f, &clock);
    // between the two requests it stays listed and answerable, for the grace of 90 s
    let gap = f.listed();
    assert_eq!((gap["id"].clone(), gap["t"].clone(), gap["voice_until"].clone()), (e["id"].clone(), e["t"].clone(), json!(1_000_691.0)), "{gap}");
    *clock.lock().unwrap() = 1_000_650.0;
    let t = f.hold("toolu_1");
    let t0 = Instant::now();
    while f.listed()["voice_until"] != json!(1_001_340.0) {
        assert!(t0.elapsed() < Duration::from_secs(10), "the second request never held: {}", f.listed());
        std::thread::sleep(Duration::from_millis(20));
    }
    let open = f.open();
    assert_eq!(open.len(), 1, "one card: {open:?}");
    for key in ["id", "session", "t", "questions", "tap"] {
        assert_eq!(open[0][key], e[key], "{key}");
    }
    assert_eq!(f.page(&answer_of(&e), &json!({"answers": good()})), (200, json!({"ok": true})));
    assert_eq!(t.join().unwrap().1["answers"], good());
}

#[test]
fn an_answer_between_two_requests_is_kept_for_the_next() {
    let (f, clock) = tap_fx("gap_answer");
    let e = held_once(&f, &clock);
    let tap = tap_in_the_gap(&f, &e);
    let v = f.hold("toolu_1").join().unwrap().1;
    assert_eq!((v["state"].clone(), v["answers"].clone(), v["source"].clone()), (json!("answered"), good(), json!("page")), "{v}");
    assert_eq!(tap.join().unwrap(), (200, json!({"ok": true})));
}

#[test]
fn an_answer_no_request_comes_for_reaches_nobody() {
    let (f, clock) = tap_fx("gap_answer_lost");
    let e = held_once(&f, &clock);
    let tap = tap_in_the_gap(&f, &e);
    *clock.lock().unwrap() = 1_000_692.0; // past the grace
    let (code, v) = tap.join().unwrap();
    assert_eq!(code, 410, "{v}");
    assert!(v["why"].as_str().unwrap().contains("reached nobody"), "{v}");
}

#[test]
fn show_it_there_now_between_two_requests_is_told_to_the_next() {
    let (f, clock) = tap_fx("gap_release");
    let e = held_once(&f, &clock);
    let path = format!("/api/voice-question/{}/release", e["id"].as_str().unwrap());
    assert_eq!(f.page(&path, &json!({})), (200, json!({"ok": true})));
    let open = f.open();
    assert_eq!((open.len(), open[0]["lapsed"]["why"].clone()), (1, json!("released")), "{open:?}");
    assert_eq!(f.hold("toolu_1").join().unwrap().1, json!({"state": "released"}));
}

#[test]
fn an_ask_whose_hook_stops_renewing_lapses_after_the_grace() {
    let (f, clock) = tap_fx("stops");
    held_once(&f, &clock);
    *clock.lock().unwrap() = 1_000_690.0; // 89 s without a request
    assert_eq!(f.listed()["voice_until"], json!(1_000_691.0));
    *clock.lock().unwrap() = 1_000_692.0;
    let open = f.open();
    assert_eq!((open.len(), open[0]["id"].clone(), open[0]["lapsed"].clone()), (1, json!("toolu_1"), json!({"why": "timeout", "t": 1_000_691.0})), "{open:?}");
    assert_eq!(open[0].get("voice_until"), None);
}

#[test]
fn with_both_switches_off_nothing_is_held() {
    let f = fx_url("bothoff", Duration::from_secs(20), None);
    f.switch(false);
    assert_eq!(ask_once(&f), (200, json!({"state": "off"})));
}

/// The scanned ask of the same tool use, which stays in the transcript while nobody has answered it.
fn scanned() -> Value {
    json!({"id": SID, "name": "Alpha", "open_url": null, "needs_you": true, "status": "waiting", "open_questions": 1,
           "asks": [{"id": "toolu_1", "t": 5.0, "questions": []}], "doing": "Asking you a question",
           "activity": {"tool": "AskUserQuestion", "pending": true},
           "recent": [{"tool": "Bash", "pending": false, "phrase": "Running tests"}, {"tool": "AskUserQuestion", "pending": true, "phrase": "Asking you a question"}]})
}

fn tap_fx(name: &str) -> (Fx, Arc<std::sync::Mutex<f64>>) {
    let clock = Arc::new(std::sync::Mutex::new(1_000_000.0));
    let f = fx_clock(name, Duration::from_secs(60), None, Some(Arc::clone(&clock)));
    std::fs::write(f.dir.join("state/connector/tapq.json"), json!({"on": true}).to_string()).unwrap();
    f.agents(&[scanned()]);
    (f, clock)
}

/// Spec `layout1` (cardq, added 27 Dec): a question the phone no longer holds says why, and since when.
#[test]
fn a_question_whose_hold_ended_is_listed_with_why_and_when() {
    // a hold that nobody renews ends 90 s after its request did
    for (name, why, at) in [("timeout", "timeout", 1_000_691.0), ("released", "released", 1_000_100.0)] {
        let (f, clock) = tap_fx(&format!("lapsed_{name}"));
        let t = f.hold("toolu_1");
        let id = f.listed()["id"].as_str().unwrap().to_string();
        *clock.lock().unwrap() = if why == "released" { at } else { 1_000_601.0 };
        if why == "released" {
            assert_eq!(f.page(&format!("/api/voice-question/{id}/release"), &json!({})).0, 200);
        }
        t.join().unwrap();
        *clock.lock().unwrap() = if why == "released" { at } else { 1_000_692.0 };
        let open = f.open();
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!((open[0]["id"].clone(), open[0]["lapsed"].clone()), (json!("toolu_1"), json!({"why": why, "t": at})), "{name}: {open:?}");
    }
}

/// Spec `layout1` (cardq): the answered state comes from the server and lasts until the session moves on, not for a fixed time.
#[test]
fn a_taken_answer_is_still_told_an_hour_later_while_the_session_has_not_moved() {
    let (f, clock) = tap_fx("taken");
    let t = f.hold("toolu_1");
    let id = f.listed()["id"].as_str().unwrap().to_string();
    assert_eq!(f.page(&format!("/api/voice-question/{id}/answer"), &json!({"answers": good()})).0, 200);
    t.join().unwrap();
    *clock.lock().unwrap() = 1_003_600.0; // past the 120 s a finished ask is listed
    let mut v = Map::new();
    v.insert("agents".into(), json!([scanned()]));
    v.insert("jobs".into(), json!([]));
    v.insert("machine".into(), json!({}));
    v.insert("history".into(), json!([]));
    v.insert("headline".into(), json!({"needs_you": 1, "working": 0}));
    f.app.set_latest(Ok(Arc::new(Sample { v, t: now(), rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
    let (c, v) = f.send(request("GET", "/api/status", None, vec![("Host", "127.0.0.1:8765")], None));
    assert_eq!(c, 200, "{v}");
    assert_eq!((v["agents"][0]["answered_tap"].clone(), v["agents"][0]["needs_you"].clone()), (json!("Keep; B, and C, D"), json!(false)), "{v}");
    assert_eq!(v["questions"]["open"], json!([]), "nor is it listed as open again: {v}");
    let a = &v["agents"][0];
    assert_eq!((a["recent"][1]["pending"].clone(), a["recent"][1]["phrase"].clone(), a["doing"].clone(), a["activity"]["pending"].clone()), (json!(false), json!("Asked you a question"), json!("Asked you a question"), json!(false)), "no step still says it is asking: {a}");
    assert_eq!(a["recent"][0]["phrase"], json!("Running tests"), "{a}");
}

/// Spec `layout1` (cardq): "Other" is a typed answer. Only a hook that says it passes one on (`other`) gets it, and only from the page.
#[test]
fn a_typed_answer_is_taken_only_for_a_hook_that_passes_it_on() {
    let typed = json!({"Which scope?": "Half of it", "Which parts?": "A, the rest"});
    let (f, _) = tap_fx("other_no");
    let t = f.hold("toolu_1");
    let e = f.listed();
    assert_eq!(e.get("other"), None, "{e}");
    let path = format!("/api/voice-question/{}/answer", e["id"].as_str().unwrap());
    assert_eq!(f.page(&path, &json!({"answers": typed})).0, 422);
    assert_eq!(f.page(&path, &json!({"answers": good()})).0, 200);
    t.join().unwrap();

    let (f, _) = tap_fx("other_yes");
    let app = Arc::clone(&f.app);
    let req = Fx::ask_req(&json!({"session_id": SID, "tool_use_id": "toolu_1", "questions": questions(), "other": true}), &[]);
    let t = std::thread::spawn(move || serde_json::from_slice::<Value>(&handle(&app, &req).body).unwrap());
    let e = f.listed();
    assert_eq!(e["other"], json!(true), "{e}");
    let path = format!("/api/voice-question/{}/answer", e["id"].as_str().unwrap());
    for bad in ["x".repeat(2001), "two\nlines".into(), "bell\u{7}".into()] {
        let (c, v) = f.page(&path, &json!({"answers": {"Which scope?": bad, "Which parts?": "A"}}));
        assert_eq!(c, 422, "{v}");
    }
    // one typed and one tapped; what the body says about itself is not read
    let mixed = json!({"Which scope?": "x".repeat(2000), "Which parts?": "A, D"});
    assert_eq!(f.page(&path, &json!({"answers": mixed, "source": "voice", "typed": []})).0, 200);
    let reply = t.join().unwrap();
    assert_eq!((reply["answers"].clone(), reply["source"].clone(), reply["typed"].clone()), (mixed, json!("page"), json!(["Which scope?"])), "{reply}");
}

/// The hook takes a typed answer only from a reply that names the question in `typed` and says `source: page`.
#[test]
fn a_voice_answer_is_never_typed() {
    let (f, _) = tap_fx("voice_typed");
    let app = Arc::clone(&f.app);
    let req = Fx::ask_req(&json!({"session_id": SID, "tool_use_id": "toolu_1", "questions": questions(), "other": true}), &[]);
    let t = std::thread::spawn(move || serde_json::from_slice::<Value>(&handle(&app, &req).body).unwrap());
    let path = format!("/api/voice-question/{}/answer", f.listed()["id"].as_str().unwrap());
    let h = vec![("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("X-Connector-Secret", SECRET)];
    let body = json!({"answers": {"Which scope?": "Half of it", "Which parts?": "A"}});
    let (_, v) = f.send(request("POST", "/api/connector/run", Some(&json!({"method": "POST", "path": path, "body": body})), h, peer()));
    assert_eq!(v["status"], json!(422), "voice may not type: {v}");
    f.voice(&path, json!({"answers": good()}));
    assert_eq!(t.join().unwrap(), json!({"state": "answered", "answers": good(), "source": "voice", "typed": []}));
}

/// Sets the sample to one agent, whose transcript shows the ask `pending` or already answered.
fn sampled(f: &Fx, pending: bool) {
    let mut agent = scanned();
    if !pending {
        agent["asks"] = json!([]);
        agent["needs_you"] = json!(false);
    }
    let mut v = Map::new();
    v.insert("agents".into(), json!([agent]));
    v.insert("jobs".into(), json!([]));
    v.insert("machine".into(), json!({}));
    v.insert("history".into(), json!([]));
    v.insert("headline".into(), json!({"needs_you": 1, "working": 0}));
    f.app.set_latest(Ok(Arc::new(Sample { v, t: now(), rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
}

/// The mark of an answered ask is no timer's: it stands while the transcript shows the ask unanswered, whoever answered and
/// whichever switch held the ask, and goes once the transcript has moved past it.
#[test]
fn the_answered_mark_stays_until_the_transcript_moves_past_the_ask() {
    for (path, tap_on) in [("tap", true), ("voice", true), ("voice", false)] {
        let clock = Arc::new(std::sync::Mutex::new(1_000_000.0));
        let url = voice_server(r#"{"live": true, "questions_heard": true}"#);
        let f = fx_clock(&format!("mark_{path}_{tap_on}"), Duration::from_secs(60), Some(url), Some(Arc::clone(&clock)));
        std::fs::write(f.dir.join("state/connector/tapq.json"), json!({"on": tap_on}).to_string()).unwrap();
        f.switch(true);
        sampled(&f, true);
        let t = f.hold("toolu_1");
        let route = format!("/api/voice-question/{}/answer", f.listed()["id"].as_str().unwrap());
        if path == "tap" {
            assert_eq!(f.page(&route, &json!({"answers": good()})).0, 200);
        } else {
            f.voice(&route, json!({"answers": good()}));
        }
        t.join().unwrap();
        let agent = || f.send(request("GET", "/api/status", None, vec![("Host", "127.0.0.1:8765")], None)).1["agents"][0].clone();
        for later in [0.0, 3600.0] {
            *clock.lock().unwrap() = 1_000_000.0 + later;
            let a = agent();
            assert_eq!((a["answered_tap"].clone(), a["needs_you"].clone()), (json!("Keep; B, and C, D"), json!(false)), "{path}, tap switch {tap_on}, +{later} s: {a}");
        }
        sampled(&f, false);
        assert_eq!(agent().get("answered_tap"), None, "{path}, tap switch {tap_on}: the transcript moved past the ask");
    }
}
