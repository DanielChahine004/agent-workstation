//! The dashboard's loop routes (plan of the loop page): switch a loop on and off, list what was decided, overrule, and the
//! overrule reaching the session through its hook. Expected values are the spec's; the records are written by hand.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::routes::handle;
use job::web::App;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

const SID: &str = "11111111-2222-4333-8444-555555555555";

struct Fx {
    dir: PathBuf,
    app: Arc<App>,
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

impl Fx {
    /// With `voice_acts_need_tap`, the rule before 25 Dec 2026.
    fn new(name: &str) -> Fx {
        Fx::with(name, "voice_acts_need_tap = true\n")
    }

    fn with(name: &str, extra: &str) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("loop_web").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["state/jobs", "Code/alpha", "Code/bare"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let dir = std::fs::canonicalize(dir).unwrap();
        std::fs::write(dir.join("Code/alpha/correspondence.md"), "# Alpha\n").unwrap();
        std::fs::write(dir.join("Code/alpha/CLAUDE.md"), "## Objective\nObjective: a.\nConstraints: b.\nMeasures: c.\n").unwrap();
        std::fs::write(dir.join("Code/bare/correspondence.md"), "# Bare\n").unwrap();
        let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/Code\"]\nopt_root = \"{0}/opt\"\n{extra}", dir.display());
        let home = dir.display().to_string();
        let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
        let app = Arc::new(App::new(Ctx::with_config(cfg, dir.clone())));
        app.docs.load().unwrap();
        Fx { dir, app }
    }

    fn ask(&self, method: &str, target: &str, body: &str) -> (u16, Value) {
        self.ask_as(None, method, target, body)
    }

    fn ask_as(&self, voice: Option<&str>, method: &str, target: &str, body: &str) -> (u16, Value) {
        let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
        headers.extend(voice.map(|v| (job::web::routes::VOICE_HEADER.to_string(), v.to_string())));
        let content_length = (method == "POST").then_some(body.len());
        if let Some(n) = content_length {
            headers.push(("Content-Length".into(), n.to_string()));
        }
        let req = Req { method: method.into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None };
        let out = if voice.is_some() { job::web::routes::handle_voice(&self.app, &req) } else { handle(&self.app, &req) };
        (out.code, serde_json::from_slice(&out.body).unwrap_or(Value::Null))
    }

    fn row(&self, name: &str) -> Value {
        let (_, rows) = self.app.docs.snapshot().unwrap();
        rows.into_iter().find(|r| r["name"] == name).unwrap()
    }

    fn record(&self, rec: Value) {
        job::loops::record(self.app.docs.config(), "alpha", &rec).unwrap();
    }

    fn switch_on(&self) {
        let (code, a) = self.ask("POST", "/api/loop/alpha", &json!({"on": true, "until": now() + 3600.0}).to_string());
        assert_eq!((code, &a["ok"]), (200, &json!(true)), "{a}");
    }
}

fn answered(question: &str, choice: &str, holds: bool) -> Value {
    json!({"time": now(), "project": "alpha", "session": SID, "kind": "question", "outcome": "answered", "question": question, "choice": [choice],
           "why": "because", "serves": "c", "evidence": "f:1", "objection": "bigger", "reply": "small", "would_change": "size", "undo": "revert",
           "challenger": if holds { json!([{"holds": true, "fault": ""}]) } else { json!([{"holds": false, "fault": "no number"}, {"holds": true, "fault": ""}]) }})
}

fn parked(question: &str) -> Value {
    json!({"time": now(), "project": "alpha", "session": SID, "kind": "question", "outcome": "parked", "reason": "a taste", "question": question, "challenger": []})
}

#[test]
fn switching_on_needs_an_objective_and_at_most_a_day() {
    let f = Fx::new("switch");
    assert_eq!(f.row("alpha")["objective"], json!(true));
    assert!(f.row("alpha").get("loop").is_none(), "never looped");
    assert!(f.row("bare").get("objective").is_none());
    let (code, a) = f.ask("POST", "/api/loop/bare", &json!({"on": true, "until": now() + 60.0}).to_string());
    assert_eq!(code, 400);
    assert!(a["why"].as_str().unwrap().contains("CLAUDE.md"), "{a}");
    let (code, a) = f.ask("POST", "/api/loop/alpha", &json!({"on": true, "until": now() + 25.0 * 3600.0}).to_string());
    assert_eq!(code, 400, "{a}");
    let (code, _) = f.ask("POST", "/api/loop/none", "{\"on\": false}");
    assert_eq!(code, 404);
    f.switch_on();
    let l = f.row("alpha")["loop"].clone();
    assert_eq!((&l["on"], &l["used"], &l["passes"], &l["decided"], &l["parked"]), (&json!(true), &json!(0), &json!(40), &json!(0), &json!(0)));
    // a new end time keeps the start of the loop, so its counts stay
    let until = now() + 7200.0;
    let (code, _) = f.ask("POST", "/api/loop/alpha", &json!({"on": true, "until": until}).to_string());
    assert_eq!(code, 200);
    let l2 = f.row("alpha")["loop"].clone();
    assert_eq!((&l2["since"], l2["until"].as_f64()), (&l["since"], Some(until)));
    assert_eq!(f.ask("POST", "/api/loop/alpha", "{\"on\": false}").0, 200);
    assert_eq!(f.row("alpha")["loop"]["on"], json!(false));
}

#[test]
fn counts_list_and_overrule() {
    let f = Fx::new("overrule");
    f.switch_on();
    f.record(answered("Fonts from a web service?", "No", true));
    f.record(answered("Retry a download?", "3 times", false));
    f.record(parked("Ship before the check?"));
    let l = f.row("alpha")["loop"].clone();
    assert_eq!((&l["decided"], &l["parked"], &l["item"]["text"]), (&json!(2), &json!(1), &json!("Ship before the check?")));

    let (code, a) = f.ask("GET", "/api/loop/alpha/decisions", "");
    assert_eq!(code, 200);
    let r = a["records"].as_array().unwrap();
    let qs: Vec<&str> = r.iter().map(|x| x["question"].as_str().unwrap()).collect();
    assert_eq!(qs, ["Ship before the check?", "Retry a download?", "Fonts from a web service?"], "parked first, then newest first");
    assert!(r[1]["against"].as_str().unwrap().contains("no number"), "the challenger's objection shows");
    assert_eq!(r[2]["against"], json!("bigger"));
    assert_eq!(r[2]["choice"], json!("No"));

    let id = r[2]["id"].as_str().unwrap().to_string();
    let body = json!({"id": id, "text": "use the service"}).to_string();
    assert_eq!(f.ask("POST", "/api/loop/alpha/overrule", &body).0, 200);
    assert_eq!(f.ask("POST", "/api/loop/alpha/overrule", &body).0, 400, "once");
    let (_, a) = f.ask("GET", "/api/loop/alpha/decisions", "");
    assert_eq!(a["records"][2]["overruled"]["text"], json!("use the service"));

    // the session's next stop hook says it, once; no pass is counted for it
    let cfg = f.app.docs.config();
    let input = json!({"session_id": SID, "cwd": f.dir.join("Code/alpha"), "transcript_path": "/none"});
    let first = job::loops::stop::stop(cfg, &f.dir, &input).unwrap().unwrap()["reason"].as_str().unwrap().to_string();
    assert!(first.contains("OVERRULED") && first.contains("Fonts from a web service?") && first.contains("use the service"), "{first}");
    let second = job::loops::stop::stop(cfg, &f.dir, &input).unwrap().unwrap()["reason"].as_str().unwrap().to_string();
    assert!(!second.contains("OVERRULED") && second.contains("pass 1 of 40"), "{second}");

    // the parked question answered from the page no longer needs the user
    let (_, a) = f.ask("GET", "/api/loop/alpha/decisions", "");
    let body = json!({"id": a["records"][0]["id"], "text": "no"}).to_string();
    assert_eq!(f.ask("POST", "/api/loop/alpha/overrule", &body).0, 200);
    assert_eq!(f.row("alpha")["loop"]["parked"], json!(0));
}

#[test]
fn an_overrule_rides_along_with_the_next_question() {
    let f = Fx::new("ask");
    f.switch_on();
    f.record(answered("Fonts from a web service?", "No", true));
    let (_, a) = f.ask("GET", "/api/loop/alpha/decisions", "");
    assert_eq!(f.ask("POST", "/api/loop/alpha/overrule", &json!({"id": a["records"][0]["id"]}).to_string()).0, 200);
    // a question that names a deletion is refused without any model; the overrule comes with the refusal, once
    std::fs::write(f.dir.join("transcript.jsonl"), "").unwrap();
    let input = json!({"session_id": SID, "transcript_path": f.dir.join("transcript.jsonl"), "cwd": f.dir.join("Code/alpha"), "tool_name": "AskUserQuestion", "tool_input": {"questions": [{"question": "Delete the data?", "options": []}]}});
    let reason = || job::loops::ask::ask(f.app.docs.config(), &f.dir, &input).unwrap().unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_string();
    let first = reason();
    assert!(first.contains("tap") && first.contains("OVERRULED") && first.contains("Fonts from a web service?"), "{first}");
    assert!(!reason().contains("OVERRULED"));
}

#[test]
fn only_the_first_switch_on_starts_the_sessions() {
    let f = Fx::new("start");
    let on = |h: f64| f.ask("POST", "/api/loop/alpha", &json!({"on": true, "until": now() + h * 3600.0}).to_string()).1;
    assert!(on(1.0)["told_now"].is_array(), "a loop that starts tells the project's idle sessions");
    assert!(on(2.0)["told_now"].is_null(), "a new end time tells nobody");
    let text = job::loops::web::start_message("alpha", &f.dir.join("Code/alpha"), now() + 60.0).unwrap();
    assert!(text.contains("The loop is on for alpha until") && text.contains("Code/alpha"), "{text}");
}

#[test]
fn voice_answers_a_parked_question_that_names_a_merge() {
    let f = Fx::with("voice_merge", "");
    f.switch_on();
    f.record(parked("Merge branch x?"));
    let (_, a) = f.ask("GET", "/api/loop/alpha/decisions", "");
    let (code, out) = f.ask_as(Some("voice"), "POST", "/api/loop/alpha/overrule", &json!({"id": a["records"][0]["id"], "text": "yes"}).to_string());
    assert_eq!(code, 200, "{out}");
}

#[test]
fn voice_answers_no_hard_act_and_only_the_asker_is_told() {
    let f = Fx::new("voice");
    f.switch_on();
    f.record(parked("Merge branch x?"));
    f.record(parked("Blue or green?"));
    let (_, a) = f.ask("GET", "/api/loop/alpha/decisions", "");
    let id = |q: &str| a["records"].as_array().unwrap().iter().find(|r| r["question"] == q).unwrap()["id"].clone();
    let post = |voice, q: &str, text: &str| f.ask_as(voice, "POST", "/api/loop/alpha/overrule", &json!({"id": id(q), "text": text}).to_string());
    let (code, out) = post(Some("voice"), "Merge branch x?", "yes");
    assert_eq!(code, 409, "{out}");
    assert!(out["why"].as_str().unwrap().contains("needs a tap in the app"));
    assert_eq!(post(None, "Merge branch x?", " ").0, 400, "an empty answer could be read as a yes");
    assert_eq!(post(Some("voice"), "Blue or green?", "blue").0, 200);
    let take = |s: &str| job::loops::web::take_overrules(f.app.docs.config(), "alpha", s).unwrap();
    assert_eq!(take("22222222-2222-4333-8444-555555555555"), None);
    assert!(take(SID).unwrap().contains("The user, by voice, answered"));
    // a day later nobody is told
    assert_eq!(post(None, "Merge branch x?", "yes").0, 200);
    let file = f.dir.join("state/loop_overrules.json");
    let mut all: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    all["alpha"][id("Merge branch x?").as_str().unwrap()]["time"] = json!(now() - 90000.0);
    std::fs::write(&file, all.to_string()).unwrap();
    assert_eq!(take(SID), None);
}

/// A tree whose two steps hold the pictures `plan/one.png` and `plan/two.jpg` (spec parkpics).
fn tree_with_pictures(f: &Fx) {
    let step = |id: &str, parent: Value, path: &str, caption: &str| {
        json!({"id": id, "parent": parent, "state": "open", "short": id, "title": id, "result": "open", "figs": [{"path": path, "caption": caption}]}).to_string()
    };
    std::fs::create_dir_all(f.dir.join("Code/alpha/plan")).unwrap();
    std::fs::write(f.dir.join("Code/alpha/plan/tree.jsonl"), format!("{}\n{}\n", step("a", Value::Null, "plan/one.png", "First."), step("b", json!("a"), "plan/two.jpg", "Second."))).unwrap();
}

fn pictures_of(f: &Fx, question: &str) -> Value {
    tree_with_pictures(f);
    f.record(parked(question));
    let (code, a) = f.ask("GET", "/api/loop/alpha/decisions", "");
    assert_eq!(code, 200, "{a}");
    a["records"][0]["pictures"].clone()
}

#[test]
fn a_question_gets_the_tree_pictures_it_names_in_its_order() {
    let f = Fx::new("pictures_two");
    let p = pictures_of(&f, "Which layout (two.jpg, or one.png)? See two.jpg.");
    assert_eq!(p, json!([{"step": "b", "path": "plan/two.jpg", "caption": "Second."}, {"step": "a", "path": "plan/one.png", "caption": "First."}]));
}

#[test]
fn a_named_picture_that_no_step_has_is_said_to_be_missing() {
    let f = Fx::new("pictures_missing");
    let p = pictures_of(&f, "Keep gone_3.svg and one.png?");
    assert_eq!(p, json!([{"missing": "gone_3.svg"}, {"step": "a", "path": "plan/one.png", "caption": "First."}]));
}

#[test]
fn a_question_that_names_no_file_has_no_pictures() {
    let f = Fx::new("pictures_none");
    assert_eq!(pictures_of(&f, "Ship before the check? (version 1.2, not one.pngs)"), json!([]));
}

#[test]
fn a_cleared_reply_keeps_the_time_that_answered_a_parked_question() {
    let f = Fx::new("cleared");
    let mut rec = parked("Blue or green?");
    rec["time"] = json!(now() - 5.0);
    f.record(rec);
    let dir = f.dir.join("Code/alpha");
    std::fs::create_dir_all(dir.join("plan")).unwrap();
    std::fs::write(dir.join("plan/tree.jsonl"), concat!(r#"{"id":"r","parent":null,"state":"open","short":"Which colour?","title":"Root","result":"asked","wait":"Blue or green?"}"#, "\n")).unwrap();
    let listed = || f.ask("GET", "/api/loop/alpha/decisions", "").1["records"].as_array().unwrap().len();
    assert_eq!(listed(), 1);
    assert_eq!(f.ask("POST", "/api/tree/alpha/step/r/answer", &json!({"text": "blue"}).to_string()).0, 200);
    assert_eq!(listed(), 0);
    let step = || -> Value { serde_json::from_str(std::fs::read_to_string(dir.join("plan/tree.jsonl")).unwrap().trim()).unwrap() };
    let at = step()["reply"]["at"].clone();
    let o = common::job_in_home(&f.dir).env("JOBS_STATE", f.dir.join("state")).args(["step", "set", "r", "--clear-reply", "--project"]).arg(&dir).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(step().get("reply").is_none());
    assert_eq!(step()["replied_at"], json!([at]));
    assert_eq!(listed(), 0, "the question the user answered is back");
}
