//! The decision tree (`plan/tree.jsonl`): the validator, `job step` and the `/api/tree` routes. Expected values are the field
//! table of the tree-first spec and the error wording of the page's `trParse`.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::core::state::FileLock;
use job::core::tree;
use job::web::http::Req;
use job::web::routes::handle;
use job::web::App;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

fn scratch(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("tree").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn root() -> Value {
    json!({"id": "r", "parent": null, "state": "kept", "short": "root", "title": "The root", "result": "works"})
}

fn child(extra: Value) -> Value {
    let mut c = json!({"id": "c", "parent": "r", "state": "open", "short": "child", "title": "A child", "result": "running"});
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    c
}

fn planned(extra: Value) -> Value {
    let mut c = json!({"id": "p", "parent": "r", "state": "planned", "short": "next", "title": "Next step", "plan": "run it", "decides": "keep or drop"});
    for (k, v) in extra.as_object().unwrap() {
        if v.is_null() {
            c.as_object_mut().unwrap().remove(k);
        } else {
            c[k] = v.clone();
        }
    }
    c
}

fn file(lines: &[Value]) -> String {
    lines.iter().map(|l| format!("{l}\n")).collect()
}

fn long(n: usize) -> String {
    "é".repeat(n)
}

#[test]
fn good_trees_parse() {
    let at = json!({"at": "2026-12-24T10:00:00+11:00"});
    let ok = file(&[
        root(),
        child(json!({"wait": long(200), "options": [long(24), "b", "c"], "reply": {"text": long(500), "at": "2026-12-24T10:00:00Z"},
                     "question": long(80), "tried": long(160), "found": long(200), "date": "2026-12-24", "runs": ["0101-100000-aaa1"],
                     "figs": [{"path": "plan/x.png", "caption": long(140)}], "note": "plan/n.md", "result": long(32)})),
        planned(json!({"ok": at, "plan": long(160), "decides": long(120)})),
    ]);
    assert_eq!(tree::parse(&ok).unwrap().steps.len(), 3);
    // a planned step may carry a result; a blank line is skipped
    assert!(tree::parse(&format!("{}\n\n{}\n", root(), planned(json!({"result": "soon"})))).is_ok());
}

#[test]
fn each_rule_names_the_line_and_the_field() {
    let cases: Vec<(Value, &str)> = vec![
        (child(json!({"state": "done"})), r#""state" must be kept, dead, open or planned (got "done")"#),
        (child(json!({"id": ""})), r#""id" must be a non-empty string"#),
        (child(json!({"parent": 3})), r#""parent" must be an id, or null for the root"#),
        (child(json!({"short": long(29)})), r#""short" is 29 characters; at most 28"#),
        (child(json!({"title": long(33)})), r#""title" is 33 characters; at most 32"#),
        (child(json!({"result": long(33)})), r#""result" is 33 characters; at most 32"#),
        (child(json!({"fig": "a.png"})), r#""fig" is replaced by "figs""#),
        (child(json!({"note": ""})), r#""note" must be a path"#),
        (child(json!({"question": long(81)})), r#""question" must be the step's question in at most 80 characters"#),
        (child(json!({"tried": long(161)})), r#""tried" must be one sentence of at most 160 characters"#),
        (child(json!({"found": long(201)})), r#""found" must be one sentence of at most 200 characters"#),
        (child(json!({"figs": [{"path": "a", "caption": long(141)}]})), r#""figs" must be a list"#),
        (child(json!({"runs": [""]})), r#""runs" must be a list of job ids"#),
        (child(json!({"date": "24 Dec"})), r#""date" must be YYYY-MM-DD"#),
        (child(json!({"id": "r"})), r#"id "r" is already used on line 1"#),
        (child(json!({"parent": null})), "a second root (line 1 is the root already)"),
        (child(json!({"parent": "zz"})), r#"parent "zz" is not an id in the file"#),
        (child(json!({"parent": "c"})), r#""c" is in a cycle and never reaches the root"#),
        (child(json!({"wait": long(201)})), r#""wait" must be one sentence of at most 200 characters"#),
        (child(json!({"options": ["a"]})), r#""options" needs "wait""#),
        (child(json!({"wait": "w", "options": []})), r#""options" must be a list of 1 to 3 strings"#),
        (child(json!({"wait": "w", "options": ["a", "b", "c", "d"]})), r#""options" must be a list of 1 to 3 strings"#),
        (child(json!({"wait": "w", "options": [long(25)]})), r#""options" must be a list of 1 to 3 strings"#),
        (child(json!({"reply": {"text": long(501), "at": "2026-12-24T10:00:00Z"}})), r#""reply" must be"#),
        (child(json!({"reply": {"text": "yes", "at": "today"}})), r#""reply" must be"#),
        (child(json!({"ok": true})), r#""ok" must be {"at": an ISO time}"#),
        (child(json!({"plan": "x"})), r#""plan" is only for a planned step"#),
        (child(json!({"decides": "x"})), r#""decides" is only for a planned step"#),
        (planned(json!({"plan": null})), r#""plan" must be"#),
        (planned(json!({"plan": long(161)})), r#""plan" must be"#),
        (planned(json!({"decides": null})), r#""decides" must be"#),
        (planned(json!({"decides": long(121)})), r#""decides" must be"#),
    ];
    for (line, want) in cases {
        let e = tree::parse(&file(&[root(), line.clone()])).err().unwrap_or_else(|| panic!("accepted {line}"));
        assert!(e.starts_with("plan/tree.jsonl line 2: ") && e.contains(want), "{line}\n  got {e}\n  want {want}");
    }
    let mut no_result = child(json!({}));
    no_result.as_object_mut().unwrap().remove("result");
    assert!(tree::parse(&file(&[root(), no_result])).unwrap_err().contains(r#""result" must be a non-empty string"#));
    assert_eq!(tree::parse("\n").unwrap_err(), "plan/tree.jsonl is empty: it needs one root line");
    assert_eq!(tree::parse("{\n").unwrap_err(), "plan/tree.jsonl line 1: not valid JSON");
    assert_eq!(tree::parse("[1]\n").unwrap_err(), "plan/tree.jsonl line 1: not a JSON object");
    assert!(tree::parse(&file(&[child(json!({}))])).unwrap_err().contains(r#"has no root: one line needs "parent": null"#));
}

// ---------- CLI

fn job(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_job")).current_dir(dir).env("HOME", dir).env("XDG_CONFIG_HOME", dir.join("no-xdg")).env("JOBS_STATE", dir.join("state")).args(args).output().expect("run job")
}

fn said(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

fn good(dir: &Path, args: &[&str]) -> String {
    let o = job(dir, args);
    assert!(o.status.success(), "{args:?}: {}", said(&o));
    said(&o)
}

/// Refused with `want` in the text, and the tree file untouched.
fn refused(dir: &Path, args: &[&str], want: &str) {
    let path = dir.join("plan/tree.jsonl");
    let before = std::fs::read(&path).ok();
    let o = job(dir, args);
    assert!(!o.status.success() && said(&o).contains(want), "{args:?}: {:?} {}", o.status.code(), said(&o));
    assert_eq!(std::fs::read(&path).ok(), before, "{args:?} changed the file");
}

fn repo(name: &str) -> PathBuf {
    let d = scratch(name);
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&d).status().unwrap().success());
    std::fs::create_dir_all(d.join("sub")).unwrap();
    d
}

fn lines(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("plan/tree.jsonl")).unwrap().lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

const ROOT: [&str; 14] = ["step", "add", "--id", "r", "--parent", "none", "--state", "kept", "--short", "root?", "--title", "The root", "--result", "works"];

#[test]
fn cli_add_set_list_show() {
    let d = repo("cli");
    // from a subfolder: the tree is that of the git top level
    good(&d.join("sub"), &ROOT);
    assert_eq!(lines(&d)[0]["parent"], Value::Null);
    good(&d, &["step", "add", "--id", "p", "--parent", "r", "--state", "planned", "--short", "next?", "--title", "Next step", "--plan", "run it", "--decides", "keep or drop",
        "--fig", "a.png", "--caption", "first", "--fig", "b.png", "--caption", "second", "--run", "j1", "--run", "j2", "--date", "2026-12-24"]);
    assert_eq!(lines(&d)[1]["figs"], json!([{"path": "a.png", "caption": "first"}, {"path": "b.png", "caption": "second"}]));
    assert_eq!(lines(&d)[1]["runs"], json!(["j1", "j2"]));
    good(&d, &["step", "set", "r", "--wait", "Which way?", "--option", "left", "--option", "right"]);
    assert_eq!(lines(&d)[0]["options"], json!(["left", "right"]));

    let all = good(&d, &["step", "list"]);
    assert_eq!(all.lines().count(), 2, "{all}");
    assert!(all.lines().next().unwrap().contains("waiting") && all.contains("The root") && all.contains("planned"), "{all}");
    assert!(!good(&d, &["step", "list", "--planned"]).contains("The root"));
    assert!(!good(&d, &["step", "list", "--waiting"]).contains("Next step"));
    assert_eq!(good(&d, &["step", "list", "--answered"]), "");
    let j: Value = serde_json::from_str(&good(&d, &["step", "list", "--json"])).unwrap();
    assert_eq!(j.as_array().unwrap().len(), 2);
    let one: Value = serde_json::from_str(&good(&d, &["step", "show", "p", "--json"])).unwrap();
    assert_eq!(one["decides"], "keep or drop");
    assert!(good(&d, &["step", "show", "p"]).contains("keep or drop"));

    // --project names the folder from anywhere
    let other = scratch("cli-elsewhere");
    assert!(good(&other, &["step", "list", "--project", d.to_str().unwrap()]).contains("Next step"));

    // planned -> kept needs --result; it drops plan and decides, and says so
    refused(&d, &["step", "set", "p", "--state", "kept"], "--result");
    let out = good(&d, &["step", "set", "p", "--state", "kept", "--result", "kept it"]);
    assert!(out.contains("removed") && out.contains("plan") && out.contains("decides"), "{out}");
    assert!(lines(&d)[1].get("plan").is_none() && lines(&d)[1]["result"] == "kept it");

    good(&d, &["step", "set", "r", "--clear-wait"]);
    assert!(lines(&d)[0].get("wait").is_none() && lines(&d)[0].get("options").is_none());
}

#[test]
fn cli_refusals() {
    let d = repo("cli-refusals");
    refused(&d, &["step", "list"], "plan/tree.jsonl");
    refused(&d, &["step", "add", "--id", "c", "--parent", "r", "--state", "open", "--short", "c?", "--title", "c", "--result", "r"], "has no root");
    assert!(!d.join("plan/tree.jsonl").exists());
    good(&d, &ROOT);
    let only = "only the user sets this, by tapping on the project's map";
    refused(&d, &["step", "set", "r", "--ok"], only);
    refused(&d, &["step", "set", "r", "--reply", "yes"], only);
    refused(&d, &["step", "set", "r", "--reply=yes"], only);
    refused(&d, &["step", "add", "--ok"], only);
    refused(&d, &["step", "set", "r", "--short", "a name far too long for the map label?"], r#"line 1: "short""#);
    refused(&d, &["step", "set", "zz", "--result", "x"], "zz");
    refused(&d, &["step", "set", "r"], "nothing to change");
    refused(&d, &["step", "set", "r", "--fig", "a.png"], "--caption");
    refused(&d, &["step", "add", "--id", "r", "--parent", "r", "--state", "open", "--short", "c?", "--title", "c", "--result", "r"], "already used");
    // a new question must not stay hidden behind the answer to the old one
    let mut l = lines(&d)[0].clone();
    l["wait"] = json!("Old?");
    l["reply"] = json!({"text": "yes", "at": "2026-12-24T10:00:00Z"});
    std::fs::write(d.join("plan/tree.jsonl"), file(&[l])).unwrap();
    refused(&d, &["step", "set", "r", "--wait", "New?"], "--clear-reply");
    good(&d, &["step", "set", "r", "--wait", "New?", "--clear-reply"]);
    assert!(lines(&d)[0].get("reply").is_none());
    // a changed plan loses the approval given to the old one
    std::fs::write(d.join("plan/tree.jsonl"), file(&[root(), planned(json!({"ok": {"at": "2026-12-24T10:00:00Z"}}))])).unwrap();
    assert!(good(&d, &["step", "set", "p", "--plan", "something else"]).contains("removed ok"));
    assert!(lines(&d)[1].get("ok").is_none());
}

// ---------- routes

fn app(name: &str) -> (Arc<App>, PathBuf) {
    let dir = scratch(name);
    let demo = dir.join("demo");
    std::fs::create_dir_all(demo.join("plan")).unwrap();
    std::fs::write(demo.join("correspondence.md"), "# Demo\n").unwrap();
    std::fs::write(demo.join("plan/tree.jsonl"), file(&[root(), child(json!({"wait": "Which?", "figs": [{"path": "plan/a b.png", "caption": "c"}]})), planned(json!({}))])).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir)));
    app.docs.load().unwrap();
    (app, demo)
}

fn ask_as(app: &Arc<App>, method: &str, target: &str, body: &str, from_page: bool) -> (u16, String) {
    let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into())];
    if from_page {
        headers.push(("X-Requested-By".into(), "jobs-dashboard".into()));
    }
    let content_length = (method == "POST" && !body.is_empty()).then_some(body.len());
    if let Some(n) = content_length {
        headers.push(("Content-Length".into(), n.to_string()));
    }
    let req = Req { method: method.into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None };
    let out = handle(app, &req);
    (out.code, String::from_utf8_lossy(&out.body).into_owned())
}

fn ask(app: &Arc<App>, method: &str, target: &str, body: &str) -> (u16, String) {
    ask_as(app, method, target, body, true)
}

#[test]
fn routes_read() {
    let (a, demo) = app("routes-read");
    let (c, b) = ask(&a, "GET", "/api/tree/demo", "");
    assert_eq!(c, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["fig_base"], "/api/plan-doc/demo/file?path=");
    assert_eq!(v["steps"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect::<Vec<_>>(), ["r", "c", "p"]);
    let (c, b) = ask(&a, "GET", "/api/tree/demo/step/c", "");
    assert_eq!(c, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((v["parent_short"].clone(), v["kids"].clone(), v["fig_urls"].clone()), (json!("root"), json!([]), json!(["/api/plan-doc/demo/file?path=plan%2Fa%20b.png"])));
    let (_, b) = ask(&a, "GET", "/api/tree/demo/step/r", "");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((v["parent_short"].clone(), v["kids"].clone()), (Value::Null, json!(["c", "p"])));
    assert_eq!(ask(&a, "GET", "/api/tree/demo/step/zz", "").0, 404);
    assert_eq!(ask(&a, "GET", "/api/tree/nope", "").0, 404);
    std::fs::write(demo.join("plan/tree.jsonl"), "{\n").unwrap();
    assert_eq!(ask(&a, "GET", "/api/tree/demo", ""), (422, "plan/tree.jsonl line 1: not valid JSON".into()));
    std::fs::remove_file(demo.join("plan/tree.jsonl")).unwrap();
    assert_eq!(ask(&a, "GET", "/api/tree/demo", "").0, 404);
}

#[test]
fn routes_approve_and_answer() {
    let (a, demo) = app("routes-write");
    let before = lines(&demo);
    // not the page: refused, nothing written
    assert_eq!(ask_as(&a, "POST", "/api/tree/demo/step/p/approve", "", false).0, 403);
    assert_eq!(ask_as(&a, "POST", "/api/tree/demo/step/c/answer", r#"{"text":"left"}"#, false).0, 403);
    assert_eq!(lines(&demo), before);

    let (c, b) = ask(&a, "POST", "/api/tree/demo/step/c/approve", "");
    assert_eq!(c, 409, "a non-planned step: {b}");
    for bad in [r#"{"text":""}"#.to_string(), r#"{"text":3}"#.into(), "{}".into(), json!({"text": long(501)}).to_string()] {
        assert_eq!(ask(&a, "POST", "/api/tree/demo/step/c/answer", &bad).0, 400, "{bad}");
    }
    assert_eq!(ask(&a, "POST", "/api/tree/demo/step/zz/approve", "").0, 404);
    assert_eq!(lines(&demo), before);

    // a comment on a plan approves nothing, and the tree stays valid; an approved plan takes no more comments
    assert_eq!(ask(&a, "POST", "/api/tree/demo/step/p/answer", r#"{"text":"use two"}"#).0, 200);
    assert_eq!((lines(&demo)[2]["reply"]["text"].clone(), lines(&demo)[2].get("ok")), (json!("use two"), None));
    assert!(tree::parse(&std::fs::read_to_string(demo.join("plan/tree.jsonl")).unwrap()).is_ok());
    assert_eq!(ask(&a, "POST", "/api/tree/demo/step/p/approve", "").0, 200);
    let (c, b) = ask(&a, "POST", "/api/tree/demo/step/p/answer", r#"{"text":"left"}"#);
    assert_eq!(c, 409, "approved, and no wait: {b}");
    let at = lines(&demo)[2]["ok"]["at"].as_str().unwrap().to_string();
    at.parse::<jiff::Timestamp>().unwrap_or_else(|e| panic!("{at}: {e}"));
    assert_eq!(ask(&a, "POST", "/api/tree/demo/step/c/answer", &json!({"text": long(500)}).to_string()).0, 200);
    assert_eq!(lines(&demo)[1]["reply"]["text"], long(500));
    assert_eq!(lines(&demo)[1]["wait"], "Which?");
    assert!(tree::parse(&std::fs::read_to_string(demo.join("plan/tree.jsonl")).unwrap()).is_ok());
}

#[test]
fn an_approve_keeps_a_change_made_while_it_waited_for_the_lock() {
    let (a, demo) = app("routes-lock");
    let lock = FileLock::acquire_dir(&demo.join("plan")).unwrap();
    let t = std::thread::spawn(move || ask(&a, "POST", "/api/tree/demo/step/p/approve", "").0);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(lines(&demo)[2].get("ok").is_none(), "approve wrote without the lock");
    let mut all = lines(&demo);
    all[0]["result"] = json!("changed");
    std::fs::write(demo.join("plan/tree.jsonl"), file(&all)).unwrap();
    drop(lock);
    assert_eq!(t.join().unwrap(), 200);
    assert_eq!(lines(&demo)[0]["result"], "changed");
    assert!(lines(&demo)[2]["ok"]["at"].is_string());
}

#[test]
fn a_write_leaves_no_lock_file_in_plan() {
    let (a, demo) = app("routes-nolock");
    assert_eq!(ask(&a, "POST", "/api/tree/demo/step/p/approve", "").0, 200);
    let names: Vec<String> = std::fs::read_dir(demo.join("plan")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, vec!["tree.jsonl".to_string()], "only the tree file is in plan/");
}

#[test]
fn a_label_that_is_not_a_question_is_refused() {
    let d = repo("cli-q");
    refused(&d, &["step", "add", "--id", "r", "--parent", "none", "--state", "kept", "--short", "Edge fix", "--title", "The root", "--result", "works"], "short question");
}

