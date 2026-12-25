//! "Later": a waiting tree step or `plan/waiting.jsonl` item put aside until a date or an event (`job step set --aside-*`,
//! `job wait-item set`, `POST /api/aside[/back]`). Expected values come from the spec of the feature: the record's fields, the three
//! ways an event item comes back, and that what is aside is in no count. Projects, sessions and texts are made up; no message is sent.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::idle::Decision;
use job::web::nudge::{Deliver, Run, Side};
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

const PAST: &str = "2001-02-01";
const FAR: &str = "2098-02-01";

struct Sent(Mutex<Vec<String>>);

impl Deliver for Sent {
    fn run(&self, _side: Side, prompt: &str, _guard: Option<&std::path::Path>) -> Run {
        self.0.lock().unwrap().push(prompt.to_string());
        let t = prompt.split_once("Titles: ").unwrap().1.split_once(". <msg>").unwrap().0.to_string();
        Run::Done(0, format!("SENT {t}\n"))
    }
}

struct Fx {
    dir: PathBuf,
}

fn step(id: &str, extra: Value) -> Value {
    let mut s = json!({"id": id, "parent": "r", "state": "open", "title": "A made-up step", "short": "Ship it?", "question": format!("May {id} go out?"), "result": "built", "wait": "May it go out?"});
    s.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    s
}

fn item(id: &str, extra: Value) -> Value {
    let mut s = json!({"id": id, "kind": "review", "title": format!("Read {id}"), "reaches_others": false, "t": 1.0});
    s.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    s
}

fn until(d: &str) -> Value {
    json!({"aside": {"until": d, "at": "2000-12-26T09:00:00+11:00"}})
}

/// A project "alpha" with a root, steps and items, whose heading names session s1.
fn fx(name: &str, steps: &[Value], items: &[Value]) -> Fx {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("aside").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("code/alpha/plan")).unwrap();
    std::fs::write(dir.join("code/alpha/correspondence.md"), "# Alpha\n\n## Work\n<!-- session: s1 -->\nNow: made-up work.\n").unwrap();
    let root = json!({"id": "r", "parent": null, "state": "kept", "title": "Start", "short": "Start?", "result": "ok"});
    let lines = |v: &[Value]| v.iter().map(|x| format!("{x}\n")).collect::<String>();
    let all: Vec<Value> = std::iter::once(root).chain(steps.iter().cloned()).collect();
    std::fs::write(dir.join("code/alpha/plan/tree.jsonl"), lines(&all)).unwrap();
    std::fs::write(dir.join("code/alpha/plan/waiting.jsonl"), lines(items)).unwrap();
    std::fs::write(dir.join("config.toml"), format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/code\"]\n", dir.display())).unwrap();
    std::fs::write(dir.join("roster.md"), "").unwrap();
    Fx { dir }
}

impl Fx {
    fn project(&self) -> PathBuf {
        self.dir.join("code/alpha")
    }
    fn job(&self, args: &[&str]) -> (i32, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_job"));
        for (k, _) in std::env::vars() {
            if k.starts_with("JOB_") || k.starts_with("JOBS_") {
                c.env_remove(k);
            }
        }
        let o = c.args(args).arg("--project").arg(self.project()).env("JOB_CONFIG", self.dir.join("config.toml")).env("JOBS_STATE", self.dir.join("state")).env("HOME", &self.dir).output().unwrap();
        (o.status.code().unwrap(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    }
    fn text(&self, file: &str) -> String {
        std::fs::read_to_string(self.project().join("plan").join(file)).unwrap()
    }
    fn record(&self, file: &str, id: &str) -> Value {
        self.text(file).lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|v| v["id"] == id).unwrap()
    }
    fn app(&self) -> (Arc<App>, Arc<Sent>) {
        let text = std::fs::read_to_string(self.dir.join("config.toml")).unwrap();
        let home = self.dir.display().to_string();
        let cfg = Config::parse(Some(&text), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
        let app = Arc::new(App::new(Ctx::with_config(cfg, self.dir.clone())));
        app.docs.load().unwrap();
        let sent = Arc::new(Sent(Mutex::new(vec![])));
        app.nudge.set_deliver(sent.clone());
        let mut v = serde_json::Map::new();
        v.insert("agents".into(), json!([{"id": "s1", "name": "Alpha", "status": "idle", "host": "wsl", "status_t": 1.0, "jobs": [], "user_t": 0, "git_t": 0}]));
        app.set_latest(Ok(Arc::new(Sample { v, t: 1.0, decision: Decision { block: json!({}), start: None, end_rush: false } })));
        (app, sent)
    }
}

/// The project's row of `/api/status` `plan_docs`.
fn row(app: &Arc<App>) -> Value {
    app.docs.snapshot().unwrap().1.into_iter().find(|r| r["name"] == "alpha").unwrap()
}

fn ids(row: &Value, key: &str) -> Vec<String> {
    row[key].as_array().map(|a| a.iter().map(|x| x["id"].as_str().unwrap().to_string()).collect()).unwrap_or_default()
}

fn post(app: &Arc<App>, path: &str, body: Value) -> (u16, String) {
    let body = body.to_string().into_bytes();
    let headers = vec![("Host".to_string(), "127.0.0.1:1".to_string()), ("X-Requested-By".to_string(), "jobs-dashboard".to_string()), ("Content-Length".to_string(), body.len().to_string())];
    let out = handle(app, &Req { method: "POST".into(), target: path.into(), headers, content_length: Some(body.len()), body, peer: None });
    (out.code, String::from_utf8_lossy(&out.body).into_owned())
}

#[test]
fn the_command_writes_the_record_and_refuses_bad_ones() {
    let f = fx("cli", &[step("a", json!({})), step("answered", json!({"reply": {"text": "Yes.", "at": "2000-12-26T09:00:00+11:00"}}))], &[item("i", json!({}))]);
    for (cmd, file, id) in [("step", "tree.jsonl", "a"), ("wait-item", "waiting.jsonl", "i")] {
        let (c, out) = f.job(&[cmd, "set", id, "--aside-until", FAR]);
        assert_eq!(c, 0, "{out}");
        let a = f.record(file, id)["aside"].clone();
        assert_eq!((a["until"].clone(), a.get("when"), a.get("watch"), a.get("back")), (json!(FAR), None, None, None));
        assert!(a["at"].as_str().unwrap().starts_with("20"), "{a}");
        let (c, out) = f.job(&[cmd, "set", id, "--aside-when", "the parts arrive"]);
        assert_eq!(c, 0, "{out}");
        let a = f.record(file, id)["aside"].clone();
        assert_eq!((a["when"].clone(), a["watch"].clone(), a.get("until")), (json!("the parts arrive"), json!("user"), None));
        assert_eq!(f.job(&[cmd, "set", id, "--watch", "session"]).0, 0);
        assert_eq!(f.record(file, id)["aside"]["watch"], "session");
        assert_eq!(f.job(&[cmd, "set", id, "--aside-back", "reported by the session"]).0, 0);
        let a = f.record(file, id)["aside"].clone();
        assert_eq!((a["back"].clone(), a.get("when"), a.get("watch"), a.get("until")), (json!("reported by the session"), None, None, None));
        let before = f.text(file);
        let long = "x".repeat(121);
        let bad: [&[&str]; 6] = [&["--aside-back", "brought back"], &["--watch", "session"], &["--aside-until", PAST], &["--aside-until", "soon"], &["--aside-when", &long], &["--aside-until", FAR, "--aside-when", "x"]];
        for args in bad {
            let (c, out) = f.job(&[&[cmd, "set", id], args].concat());
            assert_ne!(c, 0, "{args:?}: {out}");
        }
        assert_eq!(f.text(file), before, "a refusal writes nothing");
    }
    let (c, out) = f.job(&["step", "set", "answered", "--aside-until", FAR]);
    assert!(c != 0 && out.contains("nothing to put aside"), "{out}");
    let (c, out) = f.job(&["step", "set", "a", "--aside-until", FAR, "--note", "plan/n.md"]);
    assert!(c != 0 && out.contains("on their own"), "{out}");
    let help = f.job(&["step", "--help"]).1;
    for word in ["--aside-until", "--aside-when", "--aside-back", "--watch", "aside    {"] {
        assert!(help.contains(word), "{word}: {help}");
    }
    // a new question is not the one that was put aside
    assert_eq!(f.job(&["step", "set", "a", "--aside-until", FAR]).0, 0);
    assert_eq!(f.job(&["step", "set", "a", "--wait", "May a smaller one go out?"]).0, 0);
    assert!(f.record("tree.jsonl", "a").get("aside").is_none());
}

#[test]
fn what_is_aside_is_in_no_count_and_a_due_date_returns_with_no_write() {
    let f = fx("counts", &[step("later", until(FAR)), step("due", until(PAST)), step("plain", json!({}))], &[item("il", until(FAR)), item("idue", until(PAST))]);
    let (tree, items) = (f.text("tree.jsonl"), f.text("waiting.jsonl"));
    let (app, _) = f.app();
    let r = row(&app);
    assert_eq!((ids(&r, "tree_steps"), r["tree_wait"].clone(), ids(&r, "wait_items"), ids(&r, "aside")), (vec!["due".into(), "plain".into()], json!(2), vec!["idue".into()], vec!["il".into(), "later".into()]));
    assert_eq!((r["tree_steps"][0]["back"].clone(), r["wait_items"][0]["back"].clone(), r["tree_steps"][1].get("back")), (json!("1 Feb"), json!("1 Feb"), None));
    assert_eq!((r["aside"][1]["t"].clone(), r["aside"][1]["until"].clone(), r["aside"][1]["what"].clone()), (json!("step"), json!("1 Feb"), json!("May later go out?")));
    assert_eq!((f.text("tree.jsonl"), f.text("waiting.jsonl")), (tree, items), "reading writes nothing");
    // the next write of each file writes the marker
    assert_eq!(f.job(&["step", "set", "plain", "--note", "plan/n.md"]).0, 0);
    assert_eq!(f.job(&["wait-item", "done", "il"]).0, 0);
    for (file, id) in [("tree.jsonl", "due"), ("waiting.jsonl", "idue")] {
        let a = f.record(file, id)["aside"].clone();
        assert_eq!((a["back"].clone(), a.get("until")), (json!("1 Feb"), None), "{file}");
    }
    assert_eq!(f.record("tree.jsonl", "later")["aside"]["until"], FAR);
}

#[test]
fn the_routes_put_aside_tell_the_session_and_bring_back() {
    let f = fx("routes", &[step("a", json!({})), step("b", json!({}))], &[item("i", json!({}))]);
    let (app, sent) = f.app();
    let at = |kind: &str, id: &str, extra: Value| {
        let mut b = json!({"project": "alpha", "kind": kind, "id": id});
        b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        b
    };
    // a date: no message
    let (c, out) = post(&app, "/api/aside", at("step", "a", json!({"until": FAR})));
    assert_eq!(c, 200, "{out}");
    assert_eq!((ids(&row(&app), "tree_steps"), ids(&row(&app), "aside")), (vec!["b".into()], vec!["a".into()]));
    assert!(sent.0.lock().unwrap().is_empty());
    // an event: each put-aside tells the session once, also two in a row
    for (kind, id, cmd) in [("step", "b", "job step set b"), ("item", "i", "job wait-item set i")] {
        let (c, out) = post(&app, "/api/aside", at(kind, id, json!({"when": "the parts arrive"})));
        assert_eq!(c, 200, "{out}");
        assert!(app.nudge.wait_sent(20.0));
        let prompt = sent.0.lock().unwrap().last().unwrap().clone();
        for part in ["Titles: Alpha.", "the parts arrive", &format!("{cmd} --aside-back \"reported by the session\""), &format!("{cmd} --watch session"), "do nothing"] {
            assert!(prompt.contains(part), "{part}: {prompt}");
        }
    }
    assert_eq!(sent.0.lock().unwrap().len(), 2);
    let r = row(&app);
    assert_eq!((r.get("tree_wait"), r.get("wait_items"), r["aside"].as_array().unwrap().len()), (None, None, 3));
    assert_eq!((r["aside"][0]["when"].clone(), r["aside"][0]["watch"].clone()), (json!("the parts arrive"), json!("user")));
    // back, by the page's two buttons
    let (c, out) = post(&app, "/api/aside/back", at("step", "b", json!({"reason": "because"})));
    assert_eq!(c, 400, "{out}");
    assert_eq!(post(&app, "/api/aside/back", at("step", "b", json!({"reason": "you said it happened"}))).0, 200);
    assert_eq!(post(&app, "/api/aside/back", at("item", "i", json!({"reason": "brought back"}))).0, 200);
    assert_eq!(post(&app, "/api/aside/back", at("item", "i", json!({"reason": "brought back"}))).0, 409, "it is not aside");
    let r = row(&app);
    assert_eq!((r["tree_steps"][0]["back"].clone(), r["wait_items"][0]["back"].clone()), (json!("you said it happened"), json!("brought back")));
    // refusals
    assert_eq!(post(&app, "/api/aside", at("step", "b", json!({"until": PAST}))).0, 409);
    assert_eq!(post(&app, "/api/aside", at("step", "b", json!({}))).0, 400);
    assert_eq!(post(&app, "/api/aside", at("step", "nobody", json!({"until": FAR}))).0, 404);
    assert_eq!(post(&app, "/api/aside", at("item", "nobody", json!({"until": FAR}))).0, 404);
    // an answer ends the mark
    assert_eq!(post(&app, "/api/tree/alpha/step/b/answer", json!({"text": "Yes."})).0, 200);
    assert!(f.record("tree.jsonl", "b").get("aside").is_none());
}
