//! "Whatever the app does on a tap, voice does on a read-back and the user's spoken yes" (the user, 25 Dec 2026), with the
//! config key `voice_acts_need_tap` (default false), and what still stays with the tap. The answers of the routes that run are
//! those `tests/voice_act.rs`, `tests/voice_question.rs` and the page's own tap give for the same routes.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::gocard::Hooks;
use job::web::http::{Peer, Req};
use job::web::idle::Decision;
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SECRET: &str = "s3cret-value";
const PORT: u16 = 8765;
const HELD: &str = "0101-100000-aaa1";
const NEED_TAP: &str = "voice_acts_need_tap = true\n";

struct Fx {
    app: Arc<App>,
    dir: common::Tmp,
}

/// `extra` is added to the config file.
fn fx(name: &str, extra: &str) -> Fx {
    fx_launch(name, extra, |_| {})
}

/// `launch` runs while a session is started (`/api/session/new`), in place of the real launcher.
fn fx_launch(name: &str, extra: &str, launch: fn(&std::path::Path)) -> Fx {
    let dir = common::tmp(format!("voice_all/{name}"));
    std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
    std::fs::create_dir_all(dir.join("state/connector")).unwrap();
    std::fs::create_dir_all(dir.join("Code/demo/plan")).unwrap();
    std::fs::write(dir.join("Code/demo/correspondence.md"), "# Demo\n").unwrap();
    let rec = json!({"id": HELD, "state": "held", "submitted": 1.0, "name": "alpha dev fields", "cmd": "true", "project": "alpha_main"});
    std::fs::write(dir.join(format!("state/jobs/{HELD}.json")), rec.to_string()).unwrap();
    // a voice server of the test's own with a live call, so a selector question is held
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/call", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut s, &mut buf).unwrap();
            let body = r#"{"live": true, "questions_heard": true}"#;
            std::io::Write::write_fmt(&mut s, format_args!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())).unwrap();
        }
    });
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/Code\"]\nopt_root = \"{0}/opt\"\nvoice_call_url = \"{url}\"\n{extra}", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let mut app = App::new(Ctx::with_config(cfg, dir.to_path_buf()));
    app.voice_q.wait = Duration::from_secs(60);
    let d = dir.to_path_buf();
    app.go_hooks = Hooks { launch: Box::new(move |_| { launch(&d); Ok(json!({})) }), watch: Box::new(|_| {}) }; // no session starts in a test
    // the status route answers from the latest sample: one with no sessions
    let app = Arc::new(app);
    let mut v = serde_json::Map::new();
    for (k, x) in [("agents", json!([])), ("jobs", json!([])), ("machine", json!({})), ("history", json!([]))] {
        v.insert(k.into(), x);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    app.docs.load().unwrap();
    app.set_latest(Ok(Arc::new(Sample { v, t: now, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
    std::fs::write(dir.join("state/connector/deliver.json"), json!({"secret": SECRET}).to_string()).unwrap();
    std::fs::write(dir.join("state/connector/act.json"), json!({"on": true}).to_string()).unwrap();
    Fx { app, dir }
}

fn request(method: &str, path: &str, body: Option<&Value>, h: &[(&str, &str)], peer: bool) -> Req {
    let bytes = body.map(|b| b.to_string().into_bytes());
    let len = bytes.as_ref().map(|b| ("Content-Length".to_string(), b.len().to_string()));
    let headers = h.iter().map(|(a, b)| (a.to_string(), b.to_string())).chain(len).collect();
    let peer = peer.then(|| Peer { addr: "127.0.0.1".parse().unwrap(), server_port: PORT });
    Req { method: method.into(), target: path.into(), headers, content_length: bytes.as_ref().map(Vec::len), body: bytes.unwrap_or_default(), peer }
}

fn send(app: &Arc<App>, req: &Req) -> (u16, Value) {
    let out = handle(app, req);
    (out.code, serde_json::from_slice(&out.body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.body).into_owned())))
}

impl Fx {
    /// What the voice connector sends to press a button.
    fn run(&self, path: &str, body: Value) -> Value {
        let h = [("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("X-Connector-Secret", SECRET)];
        let (c, v) = send(&self.app, &request("POST", "/api/connector/run", Some(&json!({"method": "POST", "path": path, "body": body})), &h, true));
        assert_eq!(c, 200, "{v}");
        v
    }
    fn get(&self, path: &str) -> Value {
        send(&self.app, &request("GET", path, None, &[("Host", "127.0.0.1:8765")], false)).1
    }
    fn job(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join(format!("state/jobs/{HELD}.json"))).unwrap()).unwrap()
    }
    fn route(&self, path: &str) -> Value {
        self.get("/api/routes")["routes"].as_array().unwrap().iter().find(|r| r["path"] == path && r["method"] == "POST").unwrap().clone()
    }
    /// A request as the page sends it, with a fresh page token.
    fn page(&self, path: &str) -> Value {
        let h = [("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("Sec-Fetch-Site", "same-origin")];
        send(&self.app, &request("POST", path, Some(&json!({"token": self.app.tokens.issue_now()})), &h, false)).1
    }
    fn record(&self, id: &str) -> String {
        std::fs::read_to_string(self.dir.join(format!("state/connector/pending/{id}.json"))).unwrap()
    }
    fn tree(&self, step: Value) -> PathBuf {
        let p = self.dir.join("Code/demo/plan/tree.jsonl");
        let root = json!({"id": "r", "parent": null, "state": "kept", "short": "root", "title": "Root", "result": "works"});
        std::fs::write(&p, format!("{root}\n{step}\n")).unwrap();
        p
    }
}

fn step_c(p: &std::path::Path) -> Value {
    serde_json::from_str(std::fs::read_to_string(p).unwrap().lines().nth(1).unwrap()).unwrap()
}

fn rev_of(step: &Value) -> String {
    job::core::batch::rev(step.as_object().unwrap()).0
}

fn planned() -> Value {
    json!({"id": "c", "parent": "r", "state": "planned", "short": "child", "title": "A child", "plan": "read the logs", "decides": "which way", "in_repo": true})
}

#[test]
fn a_weighty_act_runs_on_voice_without_a_tap_and_leaves_its_record() {
    let f = fx("weighty", "");
    let v = f.run(&format!("/api/hold-ok/{HELD}"), json!({}));
    assert_eq!((v["state"].clone(), v["status"].clone()), (json!("done"), json!(200)), "{v}");
    assert_eq!(f.job()["needs_ok"], json!(false), "the route ran");
    // the record the approval flow writes: what, when, who, and the outcome
    let id = v["id"].as_str().unwrap();
    let rec: Value = serde_json::from_str(&std::fs::read_to_string(f.dir.join(format!("state/connector/pending/{id}.json"))).unwrap()).unwrap();
    assert_eq!((rec["state"].clone(), rec["by"].clone(), rec["method"].clone(), rec["path"].clone(), rec["status"].clone()), (json!("done"), json!("voice"), json!("POST"), json!(format!("/api/hold-ok/{HELD}")), json!(200)));
    assert!(rec["created"].is_number() && rec["run_started"].is_number(), "{rec}");
    let acts = f.get("/api/voice-acts");
    assert!(acts["acts"].as_array().unwrap().is_empty(), "no card to tap: {acts}");
    assert_eq!(acts["recent"].as_array().unwrap().len(), 1, "the Map's line: {acts}");
    assert_eq!(f.route("/api/hold-ok/<job>")["tap"], json!(false));
}

#[test]
fn a_voice_stop_is_weighty_and_without_the_need_tap_key_runs_on_the_spoken_yes() {
    let f = fx("stop", "");
    let stop = f.route("/api/stop/<job>");
    assert_eq!((stop["weight"].clone(), stop["tap"].clone()), (json!("weighty"), json!(false)), "{stop}");
    let v = f.run("/api/stop/0101-100000-aaa1", json!({}));
    // no such job here: the route ran and answered, and the act left its record as every weighty act does
    assert_eq!((v["state"].clone(), v["id"].is_string()), (json!("done"), true), "{v}");
}

#[test]
fn with_voice_acts_need_tap_a_weighty_act_waits_for_the_tap() {
    let f = fx("weighty_tap", NEED_TAP);
    let v = f.run(&format!("/api/hold-ok/{HELD}"), json!({}));
    assert_eq!(v["state"], json!("pending"), "{v}");
    assert!(f.job().get("needs_ok").is_none(), "nothing ran");
    assert_eq!(f.route("/api/hold-ok/<job>")["tap"], json!(true));
}

#[test]
fn with_voice_may_act_off_no_weighty_act_runs() {
    let f = fx("off", "");
    std::fs::write(f.dir.join("state/connector/act.json"), json!({"on": false}).to_string()).unwrap();
    let v = f.run(&format!("/api/hold-ok/{HELD}"), json!({}));
    assert_eq!((v["state"].clone(), v["why"].clone()), (json!("refused"), json!("voice actions are off")));
    assert!(f.job().get("needs_ok").is_none());
}

#[test]
fn voice_approves_a_planned_step_and_the_step_says_so() {
    let f = fx("approve", "");
    let tree = f.tree(planned());
    let v = f.run("/api/tree/demo/step/c/approve", json!({"rev": rev_of(&planned())}));
    assert_eq!((v["state"].clone(), v["status"].clone()), (json!("done"), json!(200)), "{v}");
    let ok = step_c(&tree)["ok"].clone();
    assert!(ok["at"].is_string(), "{ok}");
    assert_eq!(ok["via"], json!("voice"));
    assert_eq!(f.route("/api/tree/<project>/step/<id>/approve")["weight"], json!("weighty"));
}

#[test]
fn voice_approves_a_batch_of_plans() {
    let f = fx("batch", "");
    let step = planned();
    let tree = f.tree(step.clone());
    let rev = job::core::batch::rev(step.as_object().unwrap()).0;
    let v = f.run("/api/tree/approve-batch", json!({"steps": [{"project": "demo", "id": "c", "rev": rev}]}));
    assert_eq!(v["result"]["approved"], json!([{"project": "demo", "id": "c"}]), "{v}");
    assert_eq!((step_c(&tree)["ok"]["batch"].clone(), step_c(&tree)["ok"]["via"].clone()), (json!(true), json!("voice")));
    assert_eq!(f.route("/api/tree/approve-batch")["weight"], json!("weighty"));
}

#[test]
fn voice_marks_a_waiting_item_done() {
    let f = fx("item", "");
    let file = f.dir.join("Code/demo/plan/waiting.jsonl");
    std::fs::write(&file, "{\"id\": \"x\", \"kind\": \"review\", \"title\": \"Read it\", \"reaches_others\": false, \"t\": 1}\n").unwrap();
    let v = f.run("/api/wait-item/demo/x/done", json!({}));
    assert_eq!((v["state"].clone(), v["status"].clone()), (json!("done"), json!(200)), "{v}");
    assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "");
    assert_eq!(f.route("/api/wait-item/<project>/<id>/done")["weight"], json!("light"));
}

#[test]
fn voice_turns_answer_by_voice_off_and_on() {
    let f = fx("switch", "");
    for on in [false, true] {
        let v = f.run("/api/connector/answer-by-voice", json!({"on": on}));
        assert_eq!((v["state"].clone(), v["status"].clone()), (json!("done"), json!(200)), "{v}");
        let file: Value = serde_json::from_str(&std::fs::read_to_string(f.dir.join("state/connector/voiceq.json")).unwrap()).unwrap();
        assert_eq!((file["on"].clone(), file["by"].clone()), (json!(on), json!("voice")));
    }
    assert_eq!(f.route("/api/connector/answer-by-voice")["weight"], json!("weighty"));
}

#[test]
fn with_voice_acts_need_tap_the_four_routes_are_never_again() {
    let f = fx("never_again", NEED_TAP);
    let tree = f.tree(planned());
    for (path, pattern) in [
        ("/api/tree/demo/step/c/approve", "/api/tree/<project>/step/<id>/approve"),
        ("/api/tree/approve-batch", "/api/tree/approve-batch"),
        ("/api/wait-item/demo/x/done", "/api/wait-item/<project>/<id>/done"),
        ("/api/connector/answer-by-voice", "/api/connector/answer-by-voice"),
    ] {
        let v = f.run(path, json!({}));
        assert_eq!(v["state"], json!("refused"), "{path}: {v}");
        assert!(v["why"].as_str().unwrap().contains("never"), "{v}");
        assert_eq!(f.route(pattern)["weight"], json!("never"), "{path}");
    }
    assert!(step_c(&tree).get("ok").is_none());
}

// ---------------------------------------------------------------- what stays with the tap: sign-in and new devices

#[test]
fn a_phone_sign_in_is_never_approved_by_voice() {
    let f = fx("signin", "");
    let v = f.run("/api/connector/approve", json!({"req_id": "x"}));
    assert_eq!(v["state"], json!("refused"), "{v}");
    assert_eq!(f.route("/api/connector/approve")["weight"], json!("never"));
}

/// Voice may ask; nothing runs until the tap.
fn stays_with_the_tap(name: &str, path: &str, body: Value) {
    let f = fx(name, "");
    let v = f.run(path, body);
    assert_eq!(v["state"], json!("pending"), "{v}");
    assert!(v.get("status").is_none(), "the route did not run: {v}");
    assert!(f.get("/api/voice-acts")["recent"].as_array().unwrap().is_empty());
    assert_eq!(f.route(path)["tap"], json!(true));
}

#[test]
fn starting_a_claude_sign_in_waits_for_the_tap() {
    stays_with_the_tap("cli_start", "/api/cli-auth/start", json!({}));
}

#[test]
fn the_claude_sign_in_code_waits_for_the_tap() {
    stays_with_the_tap("cli_code", "/api/cli-auth/code", json!({"code": "abc"}));
}

#[test]
fn adding_the_phone_waits_for_the_tap() {
    stays_with_the_tap("phone", "/api/setup/phone", json!({}));
}

// ---------------------------------------------------------------- answers that name what cannot be undone

/// Holds a selector question that names a merge, answers it by voice, and returns (the voice run, the ask's answer, the Map's lines).
fn answer_a_merge_question(f: &Fx) -> (Value, Value, Value) {
    let questions = json!([{"question": "Merge it now?", "header": "Branch", "options": [{"label": "Yes"}, {"label": "No"}]}]);
    let ask = json!({"session_id": "aaaabbbb-1111", "tool_use_id": "toolu_1", "questions": questions});
    let req = request("POST", "/api/voice-question/ask", Some(&ask), &[("Host", "127.0.0.1:8765")], true);
    let app = Arc::clone(&f.app);
    let held = std::thread::spawn(move || send(&app, &req).1);
    let t0 = Instant::now();
    let id = loop {
        let status = f.get("/api/status");
        if let Some(e) = status["questions"]["open"].as_array().and_then(|a| a.iter().find(|e| e.get("voice_until").is_some())) {
            break e["id"].as_str().unwrap().to_string();
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "the question is never listed");
        std::thread::sleep(Duration::from_millis(20));
    };
    let path = format!("/api/voice-question/{id}/answer");
    let answers = json!({"answers": {"Merge it now?": "Yes"}});
    let v = f.run(&path, answers.clone());
    let recent = f.get("/api/voice-acts")["recent"].clone();
    if v["status"] != json!(200) {
        let page = [("Host", "127.0.0.1:8765"), ("X-Requested-By", "jobs-dashboard"), ("Sec-Fetch-Site", "same-origin")];
        assert_eq!(send(&f.app, &request("POST", &path, Some(&answers), &page, true)).0, 200, "the tap releases the ask");
    }
    (v, held.join().unwrap(), recent)
}

#[test]
fn voice_answers_a_question_that_names_a_merge_and_the_record_marks_it() {
    let f = fx("merge_q", "");
    let (v, ask, recent) = answer_a_merge_question(&f);
    assert_eq!(v["status"], json!(200), "{v}");
    assert_eq!(ask["answers"], json!({"Merge it now?": "Yes"}));
    assert!(recent[0]["title"].as_str().unwrap().ends_with("(cannot be undone)"), "{recent}");
}

#[test]
fn with_voice_acts_need_tap_that_question_needs_the_tap() {
    let f = fx("merge_q_tap", NEED_TAP);
    let (v, _, recent) = answer_a_merge_question(&f);
    assert_eq!(v["status"], json!(409), "{v}");
    assert!(recent.as_array().unwrap().is_empty(), "{recent}");
}

#[test]
fn voice_answers_a_step_that_names_a_merge_and_the_reply_marks_it() {
    let f = fx("merge_step", "");
    let tree = f.tree(json!({"id": "c", "parent": "r", "state": "open", "short": "child", "title": "Merge the branch", "result": "running", "wait": "Which?"}));
    let v = f.run("/api/tree/demo/step/c/answer", json!({"text": "left"}));
    assert_eq!(v["status"], json!(200), "{v}");
    let reply = step_c(&tree)["reply"].clone();
    assert_eq!((reply["text"].clone(), reply["via"].clone(), reply["cannot_be_undone"].clone()), (json!("left"), json!("voice"), json!(true)));
}

// ---------------------------------------------------------------- the review's findings

#[test]
fn switching_the_release_by_voice_waits_for_the_tap() {
    stays_with_the_tap("use", "/api/versions/use", json!({"tag": "v0.0.1"}));
}

#[test]
fn adding_a_fork_by_voice_waits_for_the_tap() {
    stays_with_the_tap("fork", "/api/versions/fork", json!({"repo": "o/r", "add": true}));
}

#[test]
fn adding_a_machine_by_voice_waits_for_the_tap() {
    stays_with_the_tap("machine", "/api/setup/machine", json!({"host": "-x", "user": "u", "password": "pw-s3cret"}));
}

#[test]
fn a_finished_record_does_not_hold_the_password() {
    for action in ["approve", "refuse"] {
        let f = fx(&format!("password_{action}"), "");
        // a host the route refuses at once: nothing is contacted
        let v = f.run("/api/setup/machine", json!({"host": "-x", "user": "u", "password": "pw-s3cret"}));
        let id = v["id"].as_str().unwrap().to_string();
        let done = f.page(&format!("/api/voice-acts/{id}/{action}"));
        assert_eq!(done["ok"], json!(true), "{done}");
        assert!(!f.record(&id).contains("pw-s3cret"), "{action}: {}", f.record(&id));
    }
}

/// The record folder cannot be written from the moment the act runs.
fn spoil_the_records(dir: &std::path::Path) {
    let p = dir.join("state/connector/pending");
    std::fs::rename(&p, dir.join("state/connector/pending.was")).unwrap();
    std::fs::write(&p, "not a folder").unwrap();
}

const NEW_SESSION: &str = "/api/session/new";

fn new_session() -> Value {
    json!({"place": "wsl", "dir": "/tmp", "model": "claude-opus-5-5"})
}

#[test]
fn an_act_that_ran_is_answered_done_when_its_record_cannot_be_written() {
    let f = fx_launch("unwritable", "", spoil_the_records);
    let v = f.run(NEW_SESSION, new_session());
    assert_eq!((v["state"].clone(), v["status"].clone()), (json!("done"), json!(200)), "{v}");
    assert!(v["warning"].as_str().unwrap().contains("record could not be written"), "{v}");
}

#[test]
fn a_tapped_act_that_ran_is_read_as_done_when_its_record_cannot_be_written() {
    let f = fx_launch("unwritable_tap", NEED_TAP, spoil_the_records);
    let id = f.run(NEW_SESSION, new_session())["id"].as_str().unwrap().to_string();
    let v = f.page(&format!("/api/voice-acts/{id}/approve"));
    assert_eq!((v["ok"].clone(), v["state"].clone()), (json!(true), json!("done")), "{v}");
    assert!(v["warning"].as_str().unwrap().contains("record could not be written"), "{v}");
    let h = [("Host", "127.0.0.1:8765"), ("X-Connector-Secret", SECRET)];
    let (_, p) = send(&f.app, &request("GET", &format!("/api/connector/pending/{id}"), None, &h, true));
    assert_eq!((p["state"].clone(), p["status"].clone()), (json!("done"), json!(200)), "{p}");
}

#[test]
fn voice_approves_only_the_plan_version_it_read_back() {
    let f = fx("rev", "");
    let tree = f.tree(planned());
    let mut other = planned();
    other["plan"] = json!("an older plan");
    for body in [json!({}), json!({"rev": rev_of(&other)})] {
        let v = f.run("/api/tree/demo/step/c/approve", body.clone());
        assert_eq!(v["status"], json!(409), "{body}: {v}");
        assert!(v["result"].as_str().unwrap().contains("the plan changed and must be read again"), "{v}");
        assert!(step_c(&tree).get("ok").is_none(), "{body}");
    }
    for step in [json!({"project": "demo", "id": "c"}), json!({"project": "demo", "id": "c", "rev": rev_of(&other)})] {
        let v = f.run("/api/tree/approve-batch", json!({"steps": [step]}));
        assert!(v["result"].to_string().contains("the plan changed and must be read again"), "{v}");
        assert!(step_c(&tree).get("ok").is_none(), "{step}");
    }
    // the app's tap keeps its rule: no rev needed
    assert_eq!(f.page("/api/tree/demo/step/c/approve"), json!({"ok": true}));
}

#[test]
fn a_light_act_records_what_it_acted_on_and_that_voice_did_it() {
    let f = fx("light_record", "");
    f.run("/api/pr-seen", json!({"repo": "o/n", "number": 7}));
    let line = f.get("/api/voice-acts")["recent"][0].clone();
    assert_eq!((line["path"].clone(), line["by"].clone(), line["body"].clone()), (json!("/api/pr-seen"), json!("voice"), json!({"repo": "o/n", "number": 7})), "{line}");
}

// ---------------------------------------------------------------- what the card, the route list and a step's GET carry

#[test]
fn the_waiting_card_never_shows_the_machine_password() {
    let f = fx("card_password", "");
    let v = f.run("/api/setup/machine", json!({"host": "-x", "user": "u", "password": "pw-s3cret"}));
    let id = v["id"].as_str().unwrap().to_string();
    for path in ["/api/voice-acts", "/api/status", "/api/routes", &format!("/api/connector/pending/{id}")] {
        assert!(!f.get(path).to_string().contains("pw-s3cret"), "{path}");
    }
    let act = f.get("/api/voice-acts")["acts"][0].clone();
    assert_eq!(act["body"]["password"], json!("given"), "{act}");
    assert_eq!(act["touches"]["shown"], json!("host: -x, user: u, password: given"), "{act}");
    assert!(f.record(&id).contains("pw-s3cret"), "the waiting record keeps it until the act runs or is refused");
}

#[test]
fn changing_the_update_mode_waits_for_the_tap() {
    stays_with_the_tap("mode", "/api/versions/mode", json!({"mode": "auto"}));
}

#[test]
fn every_action_route_says_whether_it_waits_for_the_tap() {
    let f = fx("tap_field", "");
    let routes = f.get("/api/routes")["routes"].as_array().unwrap().clone();
    let actions: Vec<&Value> = routes.iter().filter(|r| r["method"] == "POST").collect();
    assert!(actions.len() > 20);
    for r in actions {
        assert!(r["tap"].is_boolean(), "{r}");
    }
}

#[test]
fn a_steps_get_carries_the_rev_voice_approves_it_by() {
    let f = fx("step_rev", "");
    let tree = f.tree(planned());
    let step = f.get("/api/tree/demo/step/c");
    assert_eq!((step["plan"].clone(), step["rev"].clone()), (json!("read the logs"), json!(rev_of(&planned()))), "{step}");
    let v = f.run("/api/tree/demo/step/c/approve", json!({"rev": step["rev"]}));
    assert_eq!(v["status"], json!(200), "{v}");
    assert_eq!(step_c(&tree)["ok"]["via"], json!("voice"));
}

// ---------------------------------------------------------------- what an act is called (31 Dec 2026)

/// The line that says which act ran names a step by the label the waiting list shows and an item by its title, not by an id.
#[test]
fn an_approval_by_voice_names_the_step_by_the_waiting_lists_label() {
    let f = fx("label_approve", "");
    let step = json!({"id": "c", "parent": "r", "state": "planned", "short": "Finer grid?", "title": "A made-up plan", "plan": "Rerun the made-up fit.", "decides": "which grid", "in_repo": true});
    f.tree(step.clone());
    let waiting = f.get("/api/status")["waiting"].as_array().unwrap().iter().find(|w| w["id"] == "c").unwrap()["q"].clone();
    assert_eq!(waiting, json!("Finer grid?"));
    let v = f.run("/api/tree/demo/step/c/approve", json!({"rev": rev_of(&step)}));
    assert_eq!(v["status"], json!(200), "{v}");
    assert_eq!(f.get("/api/voice-acts")["recent"][0]["title"], json!("approve the plan \u{201c}Finer grid?\u{201d} of demo"));
}

#[test]
fn a_waiting_item_marked_done_by_voice_is_named_by_its_title() {
    let f = fx("label_item", "");
    let item = json!({"id": "i", "kind": "review", "title": "Read the made-up draft", "reaches_others": false, "t": 1.0});
    std::fs::write(f.dir.join("Code/demo/plan/waiting.jsonl"), format!("{item}\n")).unwrap();
    let v = f.run("/api/wait-item/demo/i/done", json!({}));
    assert_eq!(v["status"], json!(200), "{v}");
    assert_eq!(f.get("/api/voice-acts")["recent"][0]["title"], json!("mark \u{201c}Read the made-up draft\u{201d} of demo done"));
}
