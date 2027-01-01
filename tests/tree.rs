//! The decision tree (`plan/tree.jsonl`): the validator, `job step` and the `/api/tree` routes. Expected values are the field
//! table of the tree-first spec and the error wording of the page's `trParse`.

mod common;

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

fn scratch(name: &str) -> common::Tmp {
    let d = common::tmp(format!("tree/{name}"));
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

/// The status parses every loop project's tree at each build, so a time must cost a match and not a pattern compiled anew:
/// 4000 timed steps (8000 time fields) took many seconds when each compiled its own. The limit is about 5 times the
/// slowest of five debug runs on a 24-thread desktop (0.24 s), for a runner with 3 slow CPUs.
#[test]
fn a_long_tree_of_timed_steps_parses_fast() {
    let timed = |i: usize| child(json!({"id": format!("c{i}"), "written": "2026-01-02T03:04:05+11:00", "date": "2026-01-02"}));
    let mut lines = vec![root()];
    lines.extend((0..4000).map(timed));
    let text = file(&lines);
    let began = std::time::Instant::now();
    assert_eq!(tree::parse(&text).unwrap().steps.len(), 4001);
    let took = began.elapsed();
    assert!(took < std::time::Duration::from_millis(1200), "{took:?}");
}

/// The shapes of `written` and `date`, one call after another (each shape is compiled once and shared).
#[test]
fn times_and_dates_are_told_by_their_shape() {
    for (field, value, ok) in [
        ("written", "2026-01-02T03:04Z", true),
        ("written", "2026-01-02T03:04:05.5+11:00", true),
        ("written", "2026-01-02 03:04:05Z", false),
        ("written", "2026-13-02T03:04:05Z", false),
        ("date", "2026-01-02", true),
        ("date", "2026-1-2", false),
        ("date", "2026-01-02T03:04Z", false),
    ] {
        let got = tree::parse(&file(&[root(), child(json!({field: value}))]));
        assert_eq!(got.is_ok(), ok, "{field} {value}: {:?}", got.err());
    }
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
    common::job_in_home(dir).current_dir(dir).env("JOBS_STATE", dir.join("state")).args(args).output().expect("run job")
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

fn repo(name: &str) -> common::Tmp {
    let d = scratch(name);
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&d).status().unwrap().success());
    std::fs::create_dir_all(d.join("sub")).unwrap();
    std::fs::write(d.join("evidence.txt"), "x").unwrap();
    d
}

fn lines(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("plan/tree.jsonl")).unwrap().lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// `repo` writes `evidence.txt`, which this answered step names.
const ROOT: [&str; 16] = ["step", "add", "--id", "r", "--parent", "none", "--state", "kept", "--short", "root?", "--title", "The root", "--result", "works", "--file", "evidence.txt"];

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
    record(&d.join("state"), DONE, json!({"state": "done", "step": "p", "cwd": d.display().to_string()}));
    std::fs::write(d.join("a.png"), "x").unwrap();
    std::fs::write(d.join("b.png"), "x").unwrap();
    let out = good(&d, &["step", "set", "p", "--state", "kept", "--result", "kept it", "--run", DONE]);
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
    refused(&d, &["step", "set", "r", "--short", "a name far too long for the map label?"], r#""short" is 38 characters; at most 28"#);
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

// ---------- after, --ready, --all

/// A planned step `id`, approved when `ok`, waiting on the steps `after`.
fn step_after(id: &str, ok: bool, after: &[&str]) -> Value {
    let mut s = planned(json!({"id": id}));
    if ok {
        s["ok"] = json!({"at": "2026-12-25T10:00:00+11:00"});
    }
    if !after.is_empty() {
        s["after"] = json!(after);
    }
    s
}

fn put_tree(dir: &Path, steps: &[Value]) {
    std::fs::create_dir_all(dir.join("plan")).unwrap();
    std::fs::write(dir.join("plan/tree.jsonl"), file(steps)).unwrap();
}

#[test]
fn after_rules_in_the_file() {
    let cases: Vec<(Vec<Value>, &str)> = vec![
        (vec![root(), child(json!({"after": "r"}))], r#"line 2: "after" must be a list of step ids"#),
        (vec![root(), child(json!({"after": [""]}))], r#"line 2: "after" must be a list of step ids"#),
        (vec![root(), child(json!({"after": ["zz"]}))], r#"line 2: after "zz" is not an id in the file"#),
        (vec![root(), child(json!({"after": ["c"]}))], "line 2: after: cycle c -> c"),
        (vec![root(), step_after("a", false, &["b"]), step_after("b", false, &["d"]), step_after("d", false, &["a"])], "after: cycle a -> b -> d -> a"),
    ];
    for (steps, want) in cases {
        let got = tree::parse(&file(&steps)).unwrap_err();
        assert!(got.contains(want), "{got:?} does not say {want:?}");
    }
    // two ways to the same step are no cycle
    tree::parse(&file(&[root(), step_after("a", false, &[]), step_after("b", false, &["a"]), step_after("d", false, &["a", "b"])])).unwrap();
}

#[test]
fn cli_after_add_set_clear() {
    let d = repo("cli-after");
    good(&d, &ROOT);
    let add = |id: &'static str| ["step", "add", "--id", id, "--parent", "r", "--state", "planned", "--short", "next?", "--title", "Next", "--plan", "run it", "--decides", "keep or drop"];
    good(&d, &add("a"));
    good(&d, &[&add("b")[..], &["--after", "a", "--after", "r"]].concat());
    assert_eq!(lines(&d)[2]["after"], json!(["a", "r"]));
    assert!(good(&d, &["step", "show", "b"]).contains(r#"after: ["a","r"]"#));
    refused(&d, &[&add("c")[..], &["--after", "zz"]].concat(), r#"after "zz" is not an id"#);
    refused(&d, &["step", "set", "a", "--after", "a"], "after: cycle a -> a");
    refused(&d, &["step", "set", "a", "--after", "b"], "after: cycle a -> b -> a");
    refused(&d, &["step", "set", "b", "--after", "a", "--clear-after"], "--clear-after");
    good(&d, &["step", "set", "b", "--after", "r"]);
    assert_eq!(lines(&d)[2]["after"], json!(["r"]));
    assert!(good(&d, &["step", "set", "b", "--clear-after"]).contains("removed after"));
    assert!(lines(&d)[2].get("after").is_none());
}

/// r, k kept; o open; x dead; p1, p2 ready; p3, p4 approved and held; p5 not approved.
fn ready_tree() -> Vec<Value> {
    let at = |id: &str, state: &str| child(json!({"id": id, "state": state}));
    vec![root(), at("k", "kept"), at("o", "open"), at("x", "dead"), step_after("p1", true, &["k"]), step_after("p2", true, &[]),
         step_after("p3", true, &["k", "o"]), step_after("p4", true, &["x", "p1"]), step_after("p5", false, &["k"])]
}

#[test]
fn cli_list_ready() {
    let d = repo("cli-ready");
    put_tree(&d, &ready_tree());
    let out = good(&d, &["step", "list", "--ready"]);
    let line = |id: &str| out.lines().find(|l| l.split_whitespace().next() == Some(id)).unwrap_or_else(|| panic!("no {id} in {out}"));
    assert!(!line("p1").contains("waits on") && !line("p2").contains("waits on"), "{out}");
    assert!(line("p3").ends_with("waits on o (open)"), "{out}");
    assert!(line("p4").ends_with("waits on x (dead), p1 (planned)"), "{out}");
    assert_eq!(out.lines().count(), 4, "{out}");
    let j: Value = serde_json::from_str(&good(&d, &["step", "list", "--ready", "--json"])).unwrap();
    let ids = |k: &str| j[k].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(ids("ready"), ["p1", "p2"]);
    assert_eq!(ids("not_ready"), ["p3", "p4"]);
    assert_eq!(j["not_ready"][0]["waits_on"], json!([{"id": "o", "state": "open"}]));
    refused(&d, &["step", "list", "--ready", "--planned"], "--ready");
}

#[test]
fn an_old_tree_without_after_is_unchanged() {
    let d = repo("cli-old");
    let old = [root(), child(json!({})), planned(json!({}))];
    put_tree(&d, &old);
    let mut j: Value = serde_json::from_str(&good(&d, &["step", "list", "--json"])).unwrap();
    // the kept root shows nothing for its answer: that is said, and nothing else is added
    assert!(j[0].as_object_mut().unwrap().shift_remove("unproven").is_some());
    assert_eq!(j, Value::Array(old.to_vec()));
}

fn git(dir: &Path, args: &[&str]) {
    let o = Command::new("git").current_dir(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", said(&o));
}

/// `<home>/Code` with: a (repo: tree, Objective), a-wt (worktree of a), b (tree, no Objective), c (no tree, Objective), a hidden
/// folder and a plain file.
fn projects(name: &str) -> common::Tmp {
    let home = scratch(name);
    let code = home.join("Code");
    for p in ["a", "b", "c", ".hidden"] {
        std::fs::create_dir_all(code.join(p)).unwrap();
    }
    std::fs::write(code.join("notes.txt"), "x").unwrap();
    for p in ["a", "c"] {
        std::fs::write(code.join(p).join("CLAUDE.md"), "## Objective\nObjective: fit it.\n").unwrap();
    }
    std::fs::write(code.join("b/CLAUDE.md"), "# B\n").unwrap();
    put_tree(&code.join("a"), &[root(), child(json!({"id": "o", "question": "Is it open?"})), child(json!({"id": "x", "state": "dead"})),
        child(json!({"id": "w", "state": "kept", "wait": "Which way?"})), child(json!({"id": "n", "state": "kept", "wait": "Which?", "reply": {"text": "left", "at": "2026-12-25T10:00:00Z"}})),
        step_after("p1", true, &[]), step_after("p3", true, &["o"])]);
    git(&code.join("a"), &["init", "-q"]);
    git(&code.join("a"), &["add", "."]);
    git(&code.join("a"), &["commit", "-qm", "a"]);
    git(&code.join("a"), &["worktree", "add", "-q", "-b", "wt", "../a-wt"]);
    assert!(code.join("a-wt/plan/tree.jsonl").is_file());
    put_tree(&code.join("b"), &[root()]);
    home
}

#[test]
fn cli_list_all() {
    let home = projects("all");
    let j: Value = serde_json::from_str(&good(&home, &["step", "list", "--all", "--json"])).unwrap();
    let names: Vec<&str> = j["projects"].as_array().unwrap().iter().map(|p| p["project"].as_str().unwrap()).collect();
    assert_eq!(names, ["a", "b"]);
    let a = &j["projects"][0];
    let ids: Vec<&str> = a["steps"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["o", "w", "p1", "p3"]);
    assert_eq!((a["kept"].as_u64(), a["dead"].as_u64()), (Some(3), Some(1)));
    assert_eq!(j["no_tree"], json!(["c"]));
    assert_eq!(j["no_objective"], json!(["b"]));

    let out = good(&home, &["step", "list", "--all"]);
    assert!(out.contains("a  (kept 3, dead 1)") && out.contains("b  (kept 1, dead 0)") && out.contains("Is it open?"), "{out}");
    assert!(out.lines().any(|l| l.trim_start().starts_with("p1") && l.ends_with("[ok]")), "{out}");
    assert!(!out.contains("a-wt"), "{out}");
    assert_eq!(out.lines().last().unwrap(), "no tree: c; no Objective: b");

    let ready = good(&home, &["step", "list", "--ready", "--all"]);
    assert!(ready.lines().any(|l| l.trim_start().starts_with("p1")) && ready.contains("waits on o (open)"), "{ready}");
    assert!(!ready.lines().any(|l| l.starts_with("b  ")), "a project with nothing approved has no block: {ready}");
    assert_eq!(ready.lines().last().unwrap(), "no tree: c; no Objective: b");
    let j: Value = serde_json::from_str(&good(&home, &["step", "list", "--ready", "--all", "--json"])).unwrap();
    assert_eq!(j["projects"][0]["ready"][0]["id"], "p1");
    assert_eq!(j["projects"][0]["not_ready"][0]["id"], "p3");

    for extra in [["--project", "x"], ["--planned", "--json"]] {
        let o = job(&home, &[&["step", "list", "--all"][..], &extra].concat());
        assert!(!o.status.success() && said(&o).contains("--all"), "{extra:?}: {}", said(&o));
    }
}

#[test]
fn cli_list_all_names_a_broken_tree_and_shows_the_rest() {
    let home = projects("all-broken");
    std::fs::write(home.join("Code/b/plan/tree.jsonl"), "not json\n").unwrap();
    let o = job(&home, &["step", "list", "--all"]);
    let out = said(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(out.contains("plan/tree.jsonl line 1: not valid JSON") && out.contains("Is it open?"), "{out}");
}

// ---------- facts from the job records, and evidence for an answer

/// A job record of the state folder `state`, shaped as the job manager writes one.
fn record(state: &Path, id: &str, extra: Value) {
    let mut r = json!({"id": id, "name": "made-up", "submitted": 1_790_000_000.0});
    for (k, v) in extra.as_object().unwrap() {
        r[k] = v.clone();
    }
    std::fs::create_dir_all(state.join("jobs")).unwrap();
    std::fs::write(state.join("jobs").join(format!("{id}.json")), r.to_string()).unwrap();
}

const DONE: &str = "0101-100000-d0d0";
const FAILED: &str = "0101-100000-fa11";
const HELD: &str = "0101-100000-4e1d";

/// The past case: a step typed "planned", with no run named, whose id 6 jobs of its project carry (one from a worktree, one
/// from a worktree since removed, one running). A job of another project with the same step id counts for neither.
#[test]
fn a_step_shows_the_jobs_that_carry_its_id_whatever_its_state_says() {
    let home = projects("facts");
    let code = home.join("Code");
    let state = home.join("state");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let job_in = |id: &str, dir: &Path, project: &str, extra: Value| {
        let mut r = json!({"step": "p1", "cwd": dir.display().to_string(), "project": project});
        for (k, v) in extra.as_object().unwrap() {
            r[k] = v.clone();
        }
        record(&state, id, r);
    };
    // 1_790_000_000 is 2026-09-21 14:13:20 UTC and 1_790_003_600 an hour later (`date -u -d @N`)
    job_in("0101-100000-0001", &code.join("a"), "a", json!({"state": "done", "started": 1_790_000_100.0, "ended": 1_790_003_600.0}));
    job_in("0101-100000-0002", &code.join("a-wt"), "a", json!({"state": "done"}));
    job_in("0101-100000-0003", &code.join("a-gone"), "a", json!({"state": "done"}));
    job_in("0101-100000-0004", &code.join("a"), "a", json!({"state": "failed"}));
    job_in("0101-100000-0005", &code.join("a"), "a", json!({"state": "held"}));
    job_in("0101-100000-0006", &code.join("b"), "b", json!({"state": "failed"}));
    let run = |args: &[&str]| {
        let o = common::job_in_home(&home).current_dir(code.join("a")).env("JOBS_STATE", &state).env("TZ", "UTC").args(args).output().expect("run job");
        assert!(o.status.success(), "{args:?}: {}", said(&o));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let out = run(&["step", "list"]);
    let p1 = out.lines().find(|l| l.starts_with("p1 ")).unwrap();
    assert!(p1.ends_with("  · 1 held, 3 done, 1 failed  · last 2026-09-21 15:13"), "{p1}");
    assert!(out.lines().find(|l| l.starts_with("o ")).unwrap().ends_with("Is it open?"), "a step with no jobs shows nothing extra: {out}");
    let shown = run(&["step", "show", "p1"]);
    assert!(shown.contains("jobs: 1 held, 3 done, 1 failed") && shown.contains("last_activity: 2026-09-21 15:13"), "{shown}");
    let j: Value = serde_json::from_str(&run(&["step", "show", "p1", "--json"])).unwrap();
    assert_eq!(j["facts"], json!({"jobs": {"held": 1, "done": 3, "failed": 1}, "last_t": 1_790_003_600.0}));

    // a running job is counted as running, and the step's own write is an activity: it is stamped
    job_in("0101-100000-0007", &code.join("a"), "a", json!({"state": "running", "submitted": now, "started": now}));
    let o = common::job_in_home(&home).current_dir(code.join("a")).env("JOBS_STATE", &state).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").args(["step", "set", "p1", "--tried", "six made-up runs"]).output().unwrap();
    assert!(o.status.success(), "{}", said(&o));
    let p1 = lines(&code.join("a")).into_iter().find(|s| s["id"] == "p1").unwrap();
    let written: jiff::Timestamp = p1["written"].as_str().expect("a written step is stamped").parse().unwrap();
    assert!((written.as_second() as f64 - now).abs() < 120.0, "{written}");
    let o = common::job_in_home(&home).current_dir(code.join("a")).env("JOBS_STATE", &state).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").args(["step", "show", "p1"]).output().unwrap();
    assert!(said(&o).contains("jobs: 1 running, 1 held, 3 done, 1 failed"), "{}", said(&o));
}

fn answered(extra: &[&'static str]) -> Vec<&'static str> {
    [&["step", "set", "c", "--state", "kept", "--result", "yes"][..], extra].concat()
}

/// A repo with an open step `c`, one commit and the records of a done, a failed and a held job; gives the commit.
fn evidence_repo(name: &str) -> (common::Tmp, String) {
    let d = repo(name);
    put_tree(&d, &[root(), child(json!({}))]);
    git(&d, &["init", "-q"]);
    git(&d, &["add", "evidence.txt"]);
    git(&d, &["commit", "-qm", "e"]);
    let o = Command::new("git").current_dir(&d).args(["rev-parse", "HEAD"]).output().unwrap();
    let commit = String::from_utf8(o.stdout).unwrap().trim().to_string();
    for (id, state) in [(DONE, "done"), (FAILED, "failed"), (HELD, "held")] {
        record(&d.join("state"), id, json!({"state": state, "step": "c", "cwd": d.display().to_string()}));
    }
    (d, commit)
}

#[test]
fn an_answer_needs_evidence_that_exists() {
    let (d, commit) = evidence_repo("evidence");
    refused(&d, &answered(&[]), "no evidence");
    refused(&d, &answered(&["--file", "missing.txt"]), "file missing.txt: no such file");
    refused(&d, &answered(&["--file", "../evidence/evidence.txt"]), "no such file in the project");
    refused(&d, &answered(&["--fig", "no.png", "--caption", "c"]), "file no.png: no such file");
    refused(&d, &answered(&["--run", "0101-100000-ffff"]), "run 0101-100000-ffff: no job record");
    refused(&d, &answered(&["--commit", "0123456789abcdef"]), "commit 0123456789abcdef: git cat-file -e finds no such commit");
    refused(&d, &answered(&["--commit", "HEAD"]), "7 to 40 hex digits");
    // one good item does not carry a bad one
    refused(&d, &answered(&["--file", "evidence.txt", "--file", "missing.txt"]), "file missing.txt");
    refused(&d, &["step", "add", "--id", "n", "--parent", "r", "--state", "dead", "--short", "n?", "--title", "N", "--result", "no"], "no evidence");

    let commit: &'static str = Box::leak(commit.into_boxed_str());
    for kind in [&["--file", "evidence.txt"][..], &["--fig", "evidence.txt", "--caption", "c"], &["--run", DONE], &["--commit", commit]] {
        put_tree(&d, &[root(), child(json!({}))]);
        good(&d, &answered(kind));
        assert_eq!(lines(&d)[1]["state"], "kept", "{kind:?}");
    }
    let at = "2026-12-25T10:00:00+11:00";
    put_tree(&d, &[root(), child(json!({"wait": "Which?", "reply": {"text": "left", "at": at}}))]);
    good(&d, &answered(&[]));
    // an approval of the plan, the user's or the stand-in's, says nothing about the answer
    for ok in [json!({"at": at}), json!({"at": at, "by": "stand-in"})] {
        put_tree(&d, &[root(), child(json!({"ok": ok}))]);
        refused(&d, &answered(&[]), "no evidence");
    }
}

#[test]
fn a_named_run_that_did_not_finish_needs_a_reason() {
    let (d, _) = evidence_repo("run-notes");
    refused(&d, &["step", "set", "c", "--run", FAILED], "run 0101-100000-fa11 ended failed, not done");
    refused(&d, &answered(&["--run", FAILED]), "--run-note 0101-100000-fa11=WHY");
    refused(&d, &["step", "set", "c", "--run", DONE, "--run-note", "0101-100000-fa11=x"], "does not name this run");
    refused(&d, &["step", "set", "c", "--run", FAILED, "--run-note", "0101-100000-fa11="], "ID=WHY");
    // a run still going is allowed on an open step, not on an answered one
    good(&d, &["step", "set", "c", "--run", HELD]);
    refused(&d, &answered(&[]), "run 0101-100000-4e1d is still held");
    good(&d, &["step", "set", "c", "--run", FAILED, "--run-note", "0101-100000-fa11=out of memory"]);
    let note = &lines(&d)[1]["run_notes"]["0101-100000-fa11"];
    assert_eq!(note["why"], "out of memory");
    note["at"].as_str().expect("a reason says when it was given").parse::<jiff::Timestamp>().unwrap();
    // the stored reason counts on the next write
    good(&d, &answered(&[]));
}

#[test]
fn an_old_tree_lists_and_names_the_answers_with_no_evidence() {
    let d = repo("unproven");
    put_tree(&d, &[root(), child(json!({"id": "bare", "state": "dead"})), child(json!({"id": "shown", "state": "kept", "files": ["evidence.txt"]})), child(json!({"id": "going"}))]);
    let out = good(&d, &["step", "list"]);
    let marked: Vec<&str> = out.lines().filter(|l| l.contains("[no evidence]")).map(|l| l.split_whitespace().next().unwrap()).collect();
    assert_eq!(marked, ["r", "bare"], "{out}");
    assert_eq!(out.lines().last().unwrap(), "answered with no evidence that holds: 2: r, bare");
    assert_eq!(lines(&d).len(), 4);
}

#[test]
fn the_tree_api_adds_each_steps_facts() {
    let (a, demo, _dir) = app("routes-facts");
    record(&demo.parent().unwrap().join("state"), DONE, json!({"state": "done", "step": "c", "project": "demo", "cwd": demo.display().to_string(), "ended": 1_790_003_600.0}));
    let (code, b) = ask(&a, "GET", "/api/tree/demo", "");
    assert_eq!(code, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["steps"][1]["facts"], json!({"jobs": {"done": 1}, "last_t": 1_790_003_600.0}));
    assert!(v["steps"][0].get("facts").is_none());
    let (_, b) = ask(&a, "GET", "/api/tree/demo/step/c", "");
    assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["facts"]["jobs"], json!({"done": 1}));
}

/// Longer than the time the cache reads a just-changed file again.
const PAST_SETTLE: std::time::Duration = std::time::Duration::from_millis(2100);

/// Expected values: the records written here. No sampler runs in this test, so each route reads the records itself; a job that ended
/// 1 s ago shows as ended in the tree and in the job news, and a request after no change parses no record.
#[test]
fn the_tree_and_the_job_news_read_kept_records_and_show_a_job_that_just_ended() {
    let (a, demo, _dir) = app("routes-kept");
    let state = demo.parent().unwrap().join("state");
    let put = |extra: Value| {
        let mut r = json!({"step": "c", "project": "demo", "cwd": demo.display().to_string(), "session": "s1"});
        r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        record(&state, DONE, r);
    };
    let get = |target: &str| {
        let (code, b) = ask(&a, "GET", target, "");
        assert_eq!(code, 200, "{b}");
        serde_json::from_str::<Value>(&b).unwrap()
    };
    put(json!({"state": "running"}));
    std::thread::sleep(PAST_SETTLE);
    assert!(a.latest().is_none(), "no sample yet");
    assert_eq!(get("/api/tree/demo")["steps"][1]["facts"]["jobs"], json!({"running": 1}));
    assert_eq!(get("/api/job-news?session=s1&since=0")["jobs"], json!([]));
    let parses = a.jobs.parses();
    assert!(parses > 0);
    get("/api/tree/demo");
    get("/api/tree/demo/step/c");
    get("/api/job-news?session=s1&since=0");
    assert_eq!(a.jobs.parses(), parses, "a request with no change on disk parsed a record");
    let ended = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - 1.0;
    put(json!({"state": "done", "ended": ended}));
    assert_eq!(get("/api/tree/demo")["steps"][1]["facts"]["jobs"], json!({"done": 1}));
    let news = get("/api/job-news?session=s1&since=0");
    assert_eq!((news["jobs"][0]["id"].clone(), news["jobs"][0]["state"].clone()), (json!(DONE), json!("done")), "{news}");
    // the one changed file, read by each of the two requests while it is young; no other
    assert_eq!(a.jobs.parses(), parses + 2);
}

/// Expected values: the two records written here. The sampler's pass parses them; a route that shares its cache parses none.
#[test]
fn a_route_after_a_sample_reads_what_the_sampler_parsed() {
    let (a, demo, _dir) = app("routes-shared");
    let state = demo.parent().unwrap().join("state");
    record(&state, DONE, json!({"state": "done", "session": "s1", "ended": 1_790_003_600.0}));
    record(&state, FAILED, json!({"state": "failed", "session": "s1", "ended": 1_790_003_600.0}));
    std::thread::sleep(PAST_SETTLE);
    let mut sampler = a.sampler(1_790_003_700.0);
    sampler.sample(&a.ctx, &a.agents).unwrap();
    assert_eq!(a.jobs.parses(), 2);
    let (code, b) = ask(&a, "GET", "/api/job-news?session=s1&since=0", "");
    assert_eq!(code, 200, "{b}");
    assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["jobs"].as_array().unwrap().len(), 2, "{b}");
    assert_eq!(a.jobs.parses(), 2, "the route parsed a record the sampler had read");
}

/// `job` in `dir` with the posix back-end, as the run tests use it.
fn posix_job(home: &Path, dir: &Path, args: &[&str]) -> String {
    let o = common::job_in_home(home).current_dir(dir).env("JOBS_STATE", home.join("state")).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").env("JOB_BY", "tree-test").args(args).output().expect("run job");
    assert!(o.status.success(), "{args:?}: {}", said(&o));
    said(&o)
}

/// A job run from a worktree stays counted once the worktree is gone; an old record that cannot be placed is said, not dropped.
#[test]
fn a_job_from_a_removed_worktree_is_still_counted() {
    let home = projects("gone-wt");
    let code = home.join("Code");
    git(&code.join("a"), &["worktree", "add", "-q", "-b", "side", "../.worktrees/a/side"]);
    let wt = code.join(".worktrees/a/side");
    let out = posix_job(&home, &wt, &["run", "--why", "count test", "--step", "p1", "--eta", "1m", "--mem", "100M", "--hold", "--", "true"]);
    let id = out.split_whitespace().find(|w| w.len() == 16 && w.as_bytes()[4] == b'-').expect("job run prints the id").to_string();
    let rec: Value = serde_json::from_str(&std::fs::read_to_string(home.join("state/jobs").join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(rec["step_tree"], json!(code.join("a").canonicalize().unwrap().display().to_string()));
    record(&home.join("state"), "0101-100000-01d0", json!({"state": "done", "step": "p1", "project": ".worktrees", "cwd": wt.display().to_string()}));
    record(&home.join("state"), "0101-100000-01d1", json!({"state": "done", "step": "p1", "project": "b", "cwd": code.join("b-gone").display().to_string()}));
    git(&code.join("a"), &["worktree", "remove", "--force", "../.worktrees/a/side"]);
    let out = posix_job(&home, &code.join("a"), &["step", "list"]);
    let p1 = out.lines().find(|l| l.starts_with("p1 ")).unwrap();
    assert!(p1.contains("  · 1 held, 1 not placed  · last "), "{p1}");
    let j: Value = serde_json::from_str(&posix_job(&home, &code.join("a"), &["step", "show", "p1", "--json"])).unwrap();
    assert_eq!((&j["facts"]["jobs"], &j["facts"]["unplaced"]), (&json!({"held": 1}), &json!(1)));
}

#[test]
fn an_evidence_file_is_a_file_of_the_project_with_something_in_it() {
    let (d, _) = evidence_repo("files");
    let outside = scratch("files-outside");
    std::fs::write(outside.join("o.txt"), "x").unwrap();
    std::os::unix::fs::symlink(outside.join("o.txt"), d.join("link.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, d.join("linked")).unwrap();
    std::fs::write(d.join("empty.txt"), "").unwrap();
    for (path, why) in [("plan/tree.jsonl", "the tree file itself"), (".git/HEAD", "inside .git"), ("empty.txt", "is empty"),
        ("link.txt", "outside the project"), ("linked/o.txt", "outside the project")] {
        refused(&d, &answered(&["--file", path]), why);
    }
}

#[test]
fn a_named_run_is_of_this_step_and_project() {
    let (d, _) = evidence_repo("own-runs");
    let other = repo("own-runs-other");
    put_tree(&other, &[root(), child(json!({}))]);
    record(&d.join("state"), "0101-100000-0ff1", json!({"state": "done", "step": "r", "cwd": d.display().to_string()}));
    record(&d.join("state"), "0101-100000-0ff0", json!({"state": "done", "step": "c", "cwd": other.display().to_string()}));
    refused(&d, &answered(&["--run", "0101-100000-0ff1"]), "run 0101-100000-0ff1 is of step r, not of this step");
    refused(&d, &["step", "set", "c", "--run", "0101-100000-0ff0"], "run 0101-100000-0ff0 is not a job of this project");
}

#[test]
fn a_reason_is_given_after_the_run_ended_and_says_something() {
    let (d, _) = evidence_repo("reasons");
    refused(&d, &["step", "set", "c", "--run", HELD, "--run-note", "0101-100000-4e1d=slow"], "wait for it or stop it");
    for blank in ["0101-100000-fa11=.", "0101-100000-fa11=\u{200b}", "0101-100000-fa11=\u{3164} - "] {
        refused(&d, &["step", "set", "c", "--run", FAILED, "--run-note", blank], "ID=WHY");
    }
    // a reason stored before the run ended (the run was held then) does not explain how it ended
    record(&d.join("state"), FAILED, json!({"state": "failed", "step": "c", "cwd": d.display().to_string(), "ended": 1_790_000_000.0}));
    put_tree(&d, &[root(), child(json!({"runs": [FAILED], "run_notes": {FAILED: {"why": "early", "at": "2026-01-01T00:00:00Z"}}}))]);
    refused(&d, &answered(&[]), "given before the run ended");
    good(&d, &["step", "set", "c", "--run-note", "0101-100000-fa11=out of memory"]);
    good(&d, &answered(&[]));
}

#[test]
fn only_an_answer_to_the_steps_question_is_evidence() {
    let (d, _) = evidence_repo("replies");
    let at = "2026-12-25T10:00:00+11:00";
    put_tree(&d, &[root(), planned(json!({"id": "c", "reply": {"text": "do not run this", "at": at}}))]);
    refused(&d, &answered(&[]), "no evidence");
    // the answer route records what was answered, so clearing the question later keeps the proof
    put_tree(&d, &[root(), child(json!({"wait": "Which way?"}))]);
    tree::answer(&d, "c", "left", job::core::tap_only::By::Tap, false).unwrap();
    assert_eq!(lines(&d)[1]["reply"]["to"], "Which way?");
    good(&d, &answered(&["--clear-wait"]));
}

/// `--clear-reply` never takes a step's evidence away: the user's answer stays in `asked`, which counts.
#[test]
fn clearing_the_reply_of_an_answered_step_keeps_its_evidence() {
    let (d, _) = evidence_repo("cleared-reply");
    put_tree(&d, &[root(), child(json!({"wait": "Which way?"}))]);
    tree::answer(&d, "c", "left", job::core::tap_only::By::Tap, false).unwrap();
    good(&d, &answered(&["--clear-wait"]));
    good(&d, &["step", "set", "c", "--clear-reply"]);
    let c = &lines(&d)[1];
    assert!(c.get("reply").is_none(), "{c}");
    assert_eq!((&c["asked"][0]["question"], &c["asked"][0]["text"]), (&json!("Which way?"), &json!("left")));
    let shown = good(&d, &["step", "show", "c"]);
    assert!(!shown.contains("unproven"), "{shown}");
    good(&d, &["step", "set", "c", "--result", "another"]);
    // a reply from before `asked` existed goes there as it is cleared
    put_tree(&d, &[root(), child(json!({"state": "kept", "result": "yes", "reply": {"text": "left", "at": "2026-12-25T10:00:00+11:00", "to": "Which way?"}}))]);
    good(&d, &["step", "set", "c", "--clear-reply"]);
    assert_eq!(lines(&d)[1]["asked"][0]["question"], "Which way?");
}

/// A comment on a plan answers no question: kept in `asked` or not, it is no evidence.
#[test]
fn a_cleared_comment_on_a_plan_is_still_no_evidence() {
    let (d, _) = evidence_repo("cleared-comment");
    put_tree(&d, &[root(), planned(json!({"id": "c"}))]);
    tree::answer(&d, "c", "do not run this", job::core::tap_only::By::Tap, false).unwrap();
    refused(&d, &answered(&["--clear-reply"]), "no evidence");
    good(&d, &["step", "set", "c", "--clear-reply"]);
    assert!(lines(&d)[1]["asked"][0].get("question").is_none());
    refused(&d, &answered(&[]), "no evidence");
}

#[test]
fn an_unproven_answer_is_named_everywhere_and_may_still_be_edited() {
    let (a, demo, _dir) = app("routes-unproven");
    std::fs::write(demo.join("plan/tree.jsonl"), file(&[root(), child(json!({"state": "dead", "runs": ["gone"], "wait": "Which?"}))])).unwrap();
    let (code, b) = ask(&a, "GET", "/api/tree/demo", "");
    assert_eq!(code, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert!(v["steps"][1]["unproven"][0].as_str().unwrap().starts_with("run gone:"), "{b}");
    let d = demo.clone();
    let j: Value = serde_json::from_str(&good(&d, &["step", "list", "--json", "--project", "."])).unwrap();
    assert!(j[1]["unproven"].is_array(), "{j}");
    assert!(good(&d, &["step", "show", "c", "--project", "."]).contains("unproven: run gone:"));
    good(&d, &["step", "set", "c", "--clear-wait", "--project", "."]);
    good(&d, &["step", "set", "c", "--found", "typo fixed", "--project", "."]);
    refused(&d, &["step", "set", "c", "--result", "another", "--project", "."], "run gone:");
}

#[test]
fn a_record_that_cannot_be_read_or_dated_is_named() {
    let (a, demo, _dir) = app("routes-bad-record");
    let state = demo.parent().unwrap().join("state");
    record(&state, DONE, json!({"state": "done", "step": "c", "cwd": demo.display().to_string(), "submitted": 1e18}));
    std::fs::write(state.join("jobs/0101-100000-bbbb.json"), "{bad").unwrap();
    let (code, b) = ask(&a, "GET", "/api/tree/demo", "");
    assert_eq!(code, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["bad_records"]["count"], 2, "{b}");
    let o = common::job_in_home(&demo).current_dir(&demo).env("JOBS_STATE", &state).args(["step", "list", "--project", "."]).output().unwrap();
    let out = said(&o);
    assert!(o.status.success() && out.contains("0101-100000-bbbb.json") && out.contains(&format!("{DONE}: submitted is not a time")), "{out}");
    let o = common::job_in_home(&demo).current_dir(&demo).env("JOBS_STATE", &state).args(["step", "set", "c", "--run", "0101-100000-bbbb", "--project", "."]).output().unwrap();
    assert!(!o.status.success() && said(&o).contains("run 0101-100000-bbbb: its record cannot be read"), "{}", said(&o));
}

#[test]
fn a_running_job_is_active_now() {
    let (a, demo, _dir) = app("routes-running");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    record(&demo.parent().unwrap().join("state"), DONE, json!({"state": "running", "step": "c", "cwd": demo.display().to_string(), "submitted": now - 7200.0, "started": now - 7200.0}));
    let (_, b) = ask(&a, "GET", "/api/tree/demo", "");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert!((v["steps"][1]["facts"]["last_t"].as_f64().unwrap() - now).abs() < 60.0, "{b}");
}

#[test]
fn naming_other_runs_keeps_the_failed_one_and_its_reason() {
    let (d, _) = evidence_repo("keep-failed");
    good(&d, &["step", "set", "c", "--run", FAILED, "--run", HELD, "--run-note", "0101-100000-fa11=out of memory"]);
    let out = good(&d, &["step", "set", "c", "--run", DONE]);
    assert!(out.contains("kept run 0101-100000-fa11"), "{out}");
    assert_eq!(lines(&d)[1]["runs"], json!([DONE, FAILED]), "the failed run stays, the held one is replaced");
    assert_eq!(lines(&d)[1]["run_notes"][FAILED]["why"], "out of memory");
}

/// A reason written before reasons carried their time: a plain string.
#[test]
fn a_reason_stored_as_a_plain_string_still_loads() {
    let (d, _) = evidence_repo("old-note");
    let mut step = child(json!({"state": "dead", "runs": [FAILED]}));
    step["run_notes"] = json!({FAILED: "out of memory"});
    put_tree(&d, &[root(), step]);
    let out = good(&d, &["step", "list"]);
    assert!(!out.lines().find(|l| l.starts_with("c ")).unwrap().contains("[no evidence]"), "{out}");
    good(&d, &["step", "set", "c", "--found", "typo fixed"]);
    assert_eq!(lines(&d)[1]["run_notes"][FAILED], "out of memory");
}

// ---------- routes

/// The third value is the folder the demo project lies in.
fn app(name: &str) -> (Arc<App>, PathBuf, common::Tmp) {
    let dir = scratch(name);
    let demo = dir.join("demo");
    std::fs::create_dir_all(demo.join("plan")).unwrap();
    std::fs::write(demo.join("correspondence.md"), "# Demo\n").unwrap();
    std::fs::write(demo.join("plan/tree.jsonl"), file(&[root(), child(json!({"wait": "Which?", "figs": [{"path": "plan/a b.png", "caption": "c"}]})), planned(json!({"after": ["c"]}))])).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    app.docs.load().unwrap();
    (app, demo, dir)
}

fn ask_as(app: &Arc<App>, method: &str, target: &str, body: &str, from_page: bool) -> (u16, String) {
    let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into())];
    if from_page {
        headers.push(("X-Requested-By".into(), "jobs-dashboard".into()));
    }
    // the page's Approve: a one-use page token, from a request the browser marks as the page's own
    let mut body = body.to_string();
    if from_page && target.ends_with("/approve") {
        headers.push(("Sec-Fetch-Site".into(), "same-origin".into()));
        body = json!({"token": app.tokens.issue_now()}).to_string();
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
    let (a, demo, _dir) = app("routes-read");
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
    let (a, demo, _dir) = app("routes-write");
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
    let (a, demo, _dir) = app("routes-lock");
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
    let (a, demo, _dir) = app("routes-nolock");
    assert_eq!(ask(&a, "POST", "/api/tree/demo/step/p/approve", "").0, 200);
    let names: Vec<String> = std::fs::read_dir(demo.join("plan")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, vec!["tree.jsonl".to_string()], "only the tree file is in plan/");
}

#[test]
fn a_label_that_is_not_a_question_is_refused() {
    let d = repo("cli-q");
    refused(&d, &["step", "add", "--id", "r", "--parent", "none", "--state", "kept", "--short", "Edge fix", "--title", "The root", "--result", "works"], "short question");
}


/// The reported case (25 Dec 2026): a planned, approved step whose run had been going for hours was listed as ready. A step
/// with a live run, or a held run that may start by itself, is not ready; a held run that needs the user's Start, an ended
/// run and a run of another project's step of the same id change nothing.
#[cfg(target_os = "linux")]
#[test]
fn cli_list_ready_leaves_out_a_step_with_a_run() {
    let home = scratch("ready-run");
    let (a, b) = (home.join("Code/a"), home.join("Code/b"));
    let steps = [vec![root()], ["live", "auto", "ask", "ended", "other", "wt"].map(|id| step_after(id, true, &[])).to_vec()].concat();
    for d in [&a, &b] {
        std::fs::create_dir_all(d).unwrap();
        put_tree(d, &steps);
        git(d, &["init", "-q"]);
        git(d, &["add", "."]);
        git(d, &["commit", "-qm", "tree"]);
    }
    git(&a, &["worktree", "add", "-q", "-b", "side", "../a-wt"]);
    let posix = |dir: &Path, args: &[&str]| {
        let o = common::job_in_home(&home).current_dir(dir).env("JOBS_STATE", home.join("state")).env("JOB_BACKEND", "posix").env("JOBRS_TEST_UNITS", "1").env("JOB_BY", "tree-test").args(args).output().expect("run job");
        assert!(o.status.success(), "{args:?}: {}", said(&o));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let run = |dir: &Path, step: &str, extra: &[&str], cmd: &[&str]| {
        let args = [&["run", "--why", "ready test", "--step", step, "--eta", "1m", "--mem", "100M"][..], extra, &["--"], cmd].concat();
        posix(dir, &args).split_whitespace().next().expect("job run prints the id").to_string()
    };
    let live = run(&a, "live", &[], &["sleep", "120"]);
    let auto = run(&a, "auto", &["--hold", "--auto-ok"], &["true"]);
    run(&a, "ask", &["--hold"], &["true"]);
    let ended = run(&a, "ended", &[], &["true"]);
    posix(&a, &["wait", &ended]);
    let other = run(&b, "other", &[], &["sleep", "120"]);
    let wt = run(&home.join("Code/a-wt"), "wt", &[], &["sleep", "120"]);

    let out = posix(&a, &["step", "list", "--ready"]);
    let all = posix(&a, &["step", "list", "--ready", "--all"]);
    let json: Value = serde_json::from_str(&posix(&a, &["step", "list", "--ready", "--json"])).unwrap();
    for id in [&live, &other, &wt] {
        posix(&a, &["stop", "--force", id]);
    }
    let block_a: Vec<&str> = all.lines().skip_while(|l| *l != "a").skip(1).take_while(|l| l.starts_with("  ")).map(str::trim_start).collect();
    for lines in [out.lines().collect::<Vec<_>>(), block_a] {
        let line = |id: &str| *lines.iter().find(|l| l.split_whitespace().next() == Some(id)).unwrap_or_else(|| panic!("no {id} in {lines:?}"));
        for id in ["ask", "ended", "other"] {
            assert!(!line(id).contains("run "), "{id} is ready: {lines:?}");
        }
        assert!(line("live").ends_with(&format!("run {live} is going (running)")), "{lines:?}");
        assert!(line("auto").ends_with(&format!("run {auto} is going (held)")), "{lines:?}");
        assert!(line("wt").ends_with(&format!("run {wt} is going (running)")), "{lines:?}");
        // the ready ones come first
        let order: Vec<&str> = lines.iter().map(|l| l.split_whitespace().next().unwrap()).collect();
        assert_eq!(order, ["ask", "ended", "other", "live", "auto", "wt"]);
    }
    let ids = |k: &str| json[k].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(ids("ready"), ["ask", "ended", "other"]);
    assert_eq!(ids("not_ready"), ["live", "auto", "wt"]);
    assert_eq!(json["not_ready"][0]["run"], json!({"id": live, "state": "running"}));
}

// ---------- old answers (`was`), `revises` and the approval mark

fn today() -> String {
    String::from_utf8(Command::new("date").arg("+%F").output().unwrap().stdout).unwrap().trim().to_string()
}

fn step<'a>(all: &'a [Value], id: &str) -> &'a Value {
    all.iter().find(|s| s["id"] == id).unwrap()
}

#[test]
fn a_changed_answer_keeps_the_old_one() {
    let d = repo("was");
    good(&d, &ROOT);
    good(&d, &["step", "set", "r", "--found", "first finding"]);
    let before = today();
    // the first `found` of a kept step is a change too: the pair it replaces had none
    let was = lines(&d)[0]["was"].clone();
    assert_eq!(was.as_array().unwrap().len(), 1, "{was}");
    assert_eq!((was[0]["result"].clone(), was[0].get("found")), (json!("works"), None));
    good(&d, &["step", "set", "r", "--result", "works less"]);
    let was = lines(&d)[0]["was"].clone();
    assert_eq!((was[1]["result"].clone(), was[1]["found"].clone()), (json!("works"), json!("first finding")), "{was}");
    assert!([before, today()].iter().any(|t| was[1]["until"] == t.as_str()), "{was}");
    // an edit of something else, or the same words again, adds nothing
    good(&d, &["step", "set", "r", "--title", "Another title", "--result", "works less"]);
    assert_eq!(lines(&d)[0]["was"], was);
    // a dead step keeps its answers as well, and the list survives the state change
    good(&d, &["step", "set", "r", "--state", "dead"]);
    good(&d, &["step", "set", "r", "--result", "no", "--found", "second finding"]);
    let was = lines(&d)[0]["was"].clone();
    assert_eq!(was.as_array().unwrap().len(), 3, "{was}");
    assert_eq!((was[2]["result"].clone(), was[2]["found"].clone()), (json!("works less"), json!("first finding")));
    assert!(good(&d, &["step", "show", "r"]).contains("works less"));
    // an open step has no answer to keep
    good(&d, &["step", "add", "--id", "o", "--parent", "r", "--state", "open", "--short", "open?", "--title", "Open", "--result", "running"]);
    good(&d, &["step", "set", "o", "--result", "still running"]);
    assert!(lines(&d)[1].get("was").is_none());
}

#[test]
fn a_bad_was_list_is_refused_by_line() {
    for bad in [json!("old"), json!([{"result": "x"}]), json!([{"until": "2026-12-01"}]), json!([{"result": "x", "until": "yesterday"}]), json!([{"result": "x", "until": "2026-12-01", "extra": 1}])] {
        let e = tree::parse(&file(&[root(), child(json!({"was": bad.clone()}))])).err().unwrap_or_else(|| panic!("accepted {bad}"));
        assert!(e.starts_with("plan/tree.jsonl line 2: ") && e.contains("\"was\""), "{e}");
    }
    assert!(tree::parse(&file(&[root(), child(json!({"was": [{"result": "x", "until": "2026-12-01"}]}))])).is_ok());
}

#[test]
fn replied_at_is_a_list_of_times() {
    for bad in [json!("2026-12-24T10:00:00Z"), json!(["today"])] {
        let e = tree::parse(&file(&[root(), child(json!({"replied_at": bad.clone()}))])).err().unwrap_or_else(|| panic!("accepted {bad}"));
        assert!(e.contains("\"replied_at\""), "{e}");
    }
}

#[test]
fn revises_names_a_step_and_shows_both_ways() {
    let d = repo("revises");
    good(&d, &ROOT);
    let add = ["step", "add", "--id", "f", "--parent", "r", "--state", "open", "--short", "fix?", "--title", "A fix", "--result", "running"];
    refused(&d, &[&add[..], &["--revises", "zz"]].concat(), r#"revises "zz" is not an id in the file"#);
    refused(&d, &[&add[..], &["--revises", "f"]].concat(), "cannot revise itself");
    good(&d, &[&add[..], &["--revises", "r"]].concat());
    let shown = |id: &str| -> Value { serde_json::from_str(&good(&d, &["step", "show", id, "--json"])).unwrap() };
    assert_eq!(shown("f")["revises"], json!(["r"]));
    assert_eq!(shown("r")["revised_by"], json!(["f"]));
    assert!(good(&d, &["step", "show", "r"]).contains(r#"revised_by: ["f"]"#));
    assert!(good(&d, &["step", "show", "f"]).contains(r#"revises: ["r"]"#));
    let all: Value = serde_json::from_str(&good(&d, &["step", "list", "--json"])).unwrap();
    assert_eq!(step(all.as_array().unwrap(), "r")["revised_by"], json!(["f"]));
    // computed when read: the file holds one side only
    assert!(lines(&d)[0].get("revised_by").is_none());
    good(&d, &["step", "set", "f", "--clear-revises"]);
    assert!(lines(&d)[1].get("revises").is_none() && shown("r").get("revised_by").is_none());
    good(&d, &["step", "set", "f", "--revises", "r"]);
    assert_eq!(lines(&d)[1]["revises"], json!(["r"]));
}

#[test]
fn the_tree_api_says_who_revised_a_step() {
    let (a, demo, _dir) = app("routes-revised");
    std::fs::write(demo.join("plan/tree.jsonl"), file(&[root(), child(json!({"revises": ["r"]}))])).unwrap();
    let (c, b) = ask(&a, "GET", "/api/tree/demo/step/r", "");
    assert_eq!(c, 200, "{b}");
    assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["revised_by"], json!(["c"]));
}

#[test]
fn only_a_new_plan_or_decision_drops_the_approval() {
    let d = repo("okmark");
    std::fs::create_dir_all(d.join("plan")).unwrap();
    let approved = || std::fs::write(d.join("plan/tree.jsonl"), file(&[root(), planned(json!({"ok": {"at": "2026-12-24T10:00:00Z"}}))])).unwrap();
    for edit in [["--title", "Other"], ["--short", "other?"], ["--question", "Other?"], ["--note", "n.md"], ["--tried", "a try"], ["--plan", "run it"], ["--decides", "keep or drop"]] {
        approved();
        let out = good(&d, &["step", "set", "p", edit[0], edit[1]]);
        assert!(!out.contains("removed") && lines(&d)[1].get("ok").is_some(), "{edit:?}: {out}");
    }
    for edit in [&["--plan", "other"][..], &["--decides", "other"], &["--reaches-others"]] {
        approved();
        let out = good(&d, &[&["step", "set", "p"][..], edit].concat());
        assert!(out.contains("removed ok") && lines(&d)[1].get("ok").is_none(), "{edit:?}: {out}");
    }
}

// ---------- every violation at once, --dry-run

#[test]
fn every_violation_is_listed_at_once() {
    let d = repo("violations");
    good(&d, &ROOT);
    let (short, title, found) = (long(30), long(33), long(201));
    let before = std::fs::read(d.join("plan/tree.jsonl")).unwrap();
    let o = job(&d, &["step", "set", "r", "--short", &short, "--title", &title, "--found", &found]);
    let out = said(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    for want in [
        "\"short\" is the map's label",
        "\"short\" is 30 characters; at most 28",
        "\"title\" is 33 characters; at most 32",
        "\"found\" must be one sentence of at most 200 characters (it is 201)",
    ] {
        assert_eq!(out.lines().filter(|l| l.contains(want)).count(), 1, "one line for {want}:\n{out}");
    }
    assert_eq!(std::fs::read(d.join("plan/tree.jsonl")).unwrap(), before);
    // add: a field, a missing link and the evidence rule are told together
    let out = said(&job(&d, &["step", "add", "--id", "c", "--parent", "nobody", "--state", "kept", "--short", "c?", "--title", &title, "--result", "r"]));
    for want in ["\"title\" is 33", "parent \"nobody\" is not an id", "no evidence"] {
        assert!(out.contains(want), "{want}:\n{out}");
    }
    assert_eq!(std::fs::read(d.join("plan/tree.jsonl")).unwrap(), before);
}

#[test]
fn dry_run_validates_prints_and_writes_nothing() {
    let d = repo("dry");
    let mut first: Vec<&str> = ROOT.to_vec();
    first.push("--dry-run");
    let o = job(&d, &first);
    assert!(o.status.success(), "{}", said(&o));
    let shown: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((shown["id"].as_str(), shown["title"].as_str()), (Some("r"), Some("The root")));
    assert!(!d.join("plan").exists(), "a dry run made plan/");
    good(&d, &ROOT);
    let before = std::fs::read(d.join("plan/tree.jsonl")).unwrap();
    let o = job(&d, &["step", "set", "r", "--title", "Another", "--dry-run"]);
    assert!(o.status.success(), "{}", said(&o));
    assert_eq!(serde_json::from_slice::<Value>(&o.stdout).unwrap()["title"], "Another");
    assert_eq!(std::fs::read(d.join("plan/tree.jsonl")).unwrap(), before);
    refused(&d, &["step", "set", "r", "--title", &long(33), "--dry-run"], "\"title\" is 33");
    // the aside options too
    good(&d, &["step", "set", "r", "--wait", "Which?"]);
    let before = std::fs::read(d.join("plan/tree.jsonl")).unwrap();
    let o = job(&d, &["step", "set", "r", "--aside-when", "the data arrives", "--dry-run"]);
    assert!(o.status.success(), "{}", said(&o));
    assert_eq!(serde_json::from_slice::<Value>(&o.stdout).unwrap()["aside"]["when"], "the data arrives");
    assert_eq!(std::fs::read(d.join("plan/tree.jsonl")).unwrap(), before);
}

// ---------- answered questions stay

#[test]
fn an_answered_question_stays_in_the_record() {
    use job::core::tap_only::By;
    let d = repo("asked");
    put_tree(&d, &[root(), child(json!({"wait": "Which way?", "options": ["left", "right"]}))]);
    tree::answer(&d, "c", "left", By::Tap, false).unwrap();
    good(&d, &["step", "set", "c", "--wait", "How far?", "--clear-reply"]);
    tree::answer(&d, "c", "two", By::Voice, false).unwrap();
    good(&d, &["step", "set", "c", "--clear-wait", "--clear-reply"]);
    let one: Value = serde_json::from_str(&good(&d, &["step", "show", "c", "--json"])).unwrap();
    assert!(one.get("wait").is_none() && one.get("reply").is_none(), "{one}");
    let asked = one["asked"].as_array().unwrap_or_else(|| panic!("no history: {one}"));
    assert_eq!(asked.len(), 2, "{one}");
    assert_eq!((&asked[0]["question"], &asked[0]["options"], &asked[0]["text"], &asked[0]["by"]), (&json!("Which way?"), &json!(["left", "right"]), &json!("left"), &json!("tap")));
    assert_eq!((&asked[1]["question"], &asked[1]["text"], &asked[1]["by"]), (&json!("How far?"), &json!("two"), &json!("voice")));
    asked[0]["at"].as_str().unwrap().parse::<jiff::Timestamp>().unwrap();
}

#[test]
fn a_reply_from_before_the_history_is_kept_when_cleared() {
    let d = repo("asked-old");
    let at = "2026-12-24T10:00:00+11:00";
    put_tree(&d, &[root(), child(json!({"wait": "Old one?", "options": ["yes"], "reply": {"text": "yes", "at": at}}))]);
    good(&d, &["step", "set", "c", "--clear-wait"]);
    good(&d, &["step", "set", "c", "--clear-reply"]);
    assert_eq!(lines(&d)[1]["asked"], json!([{"question": "Old one?", "options": ["yes"], "text": "yes", "at": at, "by": "tap"}]));
}

// ---------- the uncommitted tree is named

/// git in `dir` with an identity of its own (the test's HOME holds none).
fn git_as(dir: &Path, args: &[&str]) {
    let mut a = vec!["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    a.extend(args);
    git(dir, &a);
}

#[test]
fn a_tracked_tree_that_differs_from_head_names_the_commit() {
    let d = repo("commit hint");
    let o = job(&d, &ROOT);
    assert!(o.status.success() && !said(&o).contains("git -C"), "untracked: {}", said(&o));
    git_as(&d, &["add", "plan/tree.jsonl"]);
    git_as(&d, &["commit", "-qm", "tree"]);
    let o = job(&d, &["step", "set", "r", "--title", "New title"]);
    assert!(o.status.success(), "{}", said(&o));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "set r\n", "stdout is what scripts read");
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    let hints: Vec<&str> = err.lines().filter(|l| l.contains("git -C")).collect();
    assert_eq!(hints.len(), 1, "{err}");
    // the line holds the command itself: run it, and the tree is committed
    let command = &hints[0][hints[0].find("git -C").unwrap()..];
    assert!(Command::new("sh").args(["-c", command]).current_dir("/").env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.invalid").status().unwrap().success(), "{command}");
    let status = Command::new("git").args(["status", "--porcelain", "--", "plan/tree.jsonl"]).current_dir(&d).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&status.stdout), "");
}
