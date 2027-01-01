//! `job person` and the People routes. Expected values are the spec's rules; every person, place and project is made up.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::idle::Decision;
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

fn world(name: &str) -> common::Tmp {
    let d = common::tmp(format!("people/{name}"));
    std::fs::create_dir_all(d.join("state")).unwrap();
    std::fs::create_dir_all(d.join("code/demo_project/plan")).unwrap();
    std::fs::write(d.join("code/demo_project/correspondence.md"), "# Demo\n").unwrap();
    std::fs::write(d.join("code/demo_project/plan/survey.md"), "made-up survey\n").unwrap();
    d
}

/// `job person ARGS` on the world's state folder: (succeeded, stdout + stderr).
fn person(d: &Path, args: &[&str]) -> (bool, String) {
    let o = common::job(d).arg("person").args(args).env("JOBS_STATE", d.join("state")).env("JOB_PROJECT_ROOTS", d.join("code")).env("CLAUDE_CODE_SESSION_ID", "made-up-session").output().unwrap();
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
}

fn ok(d: &Path, args: &[&str]) -> String {
    let (ok, out) = person(d, args);
    assert!(ok, "job person {args:?}: {out}");
    out
}

fn refused(d: &Path, args: &[&str]) -> String {
    let (ok, out) = person(d, args);
    assert!(!ok, "job person {args:?} should be refused: {out}");
    out
}

fn listed(d: &Path) -> Value {
    serde_json::from_str(&ok(d, &["list", "--json"])).unwrap()
}

fn seed(d: &Path) {
    ok(d, &["add", "Ada Example", "--place", "Made-up Institute", "--line", "Detector physics"]);
    ok(d, &["add", "Adam Sample", "--through", "ada example"]);
    ok(d, &["note", "ada ex", "Prefers short mails."]);
    ok(d, &["add-item", "ada ex", "--title", "Ask for the tables", "--text", "The made-up paper has figures only.", "--project", "demo_project", "--link", "plan/survey.md", "--link-label", "Survey", "--date", "2026-12-28"]);
}

#[test]
fn people_notes_and_items_are_added_and_shown() {
    let d = world("add");
    seed(&d);
    let v = listed(&d);
    assert_eq!(v["people"][0]["name"], "Ada Example");
    assert_eq!(v["people"][1]["through"], "ada-example");
    assert_eq!(v["people"][0]["notes"], json!(["Prefers short mails."]));
    let i = &v["people"][0]["items"][0];
    assert_eq!((i["state"].as_str(), i["date"].as_str(), i["filed_by"].as_str(), i["link"]["label"].as_str()), (Some("open"), Some("2026-12-28"), Some("made-up-session"), Some("Survey")));
    let one: Value = serde_json::from_str(&ok(&d, &["show", "adam", "--json"])).unwrap();
    assert_eq!(one["name"], "Adam Sample");
    let shown = ok(&d, &["show", "Ada Example"]);
    assert!(shown.contains("Ask for the tables") && shown.contains("Prefers short mails."), "{shown}");
    ok(&d, &["set", "Adam", "--through", "none", "--line", "Made-up line"]);
    assert_eq!(listed(&d)["people"][1].get("through"), None);
}

#[test]
fn an_ambiguous_name_limits_circles_and_bad_links_are_refused_and_write_nothing() {
    let d = world("refuse");
    seed(&d);
    let before = std::fs::read(d.join("state/people.json")).unwrap();
    let e = refused(&d, &["note", "ada", "x"]);
    assert!(e.contains("Ada Example") && e.contains("Adam Sample"), "{e}");
    refused(&d, &["note", "Ada Example", &"x".repeat(201)]);
    refused(&d, &["add", "Bo Example", "--line", &"x".repeat(61)]);
    refused(&d, &["add", "Bo Example", "--through", "Nobody"]);
    refused(&d, &["set", "Ada Example", "--through", "Adam"]);
    refused(&d, &["add", "ADA EXAMPLE"]);
    refused(&d, &["add-item", "Ada Example", "--title", &"x".repeat(61), "--text", "y"]);
    refused(&d, &["add-item", "Ada Example", "--title", "x", "--text", &"y".repeat(301)]);
    for link in ["https://example.com/x", "/etc/hostname", "plan/none.md", "../x"] {
        refused(&d, &["add-item", "Ada Example", "--title", "x", "--text", "y", "--project", "demo_project", "--link", link]);
    }
    refused(&d, &["add-item", "Ada Example", "--title", "x", "--text", "y", "--link", "plan/survey.md"]);
    assert_eq!(std::fs::read(d.join("state/people.json")).unwrap(), before);
}

#[test]
fn the_command_never_marks_an_item_raised_or_dropped() {
    let d = world("user_only");
    seed(&d);
    for args in [&["raised", "Ada Example", "i1"][..], &["drop", "Ada Example", "i1"], &["set", "Ada Example", "--state", "raised"], &["add-item", "Ada Example", "--title", "x", "--text", "y", "--state=dropped"], &["set", "Ada Example", "--raised"]] {
        let e = refused(&d, args);
        assert!(e.contains("only the user"), "{args:?}: {e}");
    }
    assert_eq!(listed(&d)["people"][0]["items"][0]["state"], "open");
    assert!(ok(&d, &["--help"]).contains("add-item"));
}

fn app(d: &Path) -> Arc<App> {
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/code\"]\n", d.display());
    let home = d.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, d.to_path_buf())));
    app.docs.load().unwrap();
    app
}

fn ask(app: &Arc<App>, method: &str, target: &str, body: &str, same_origin: bool) -> (u16, String) {
    let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
    if same_origin {
        headers.push(("Sec-Fetch-Site".into(), "same-origin".into()));
    }
    let content_length = (method == "POST").then_some(body.len());
    if let Some(n) = content_length {
        headers.push(("Content-Length".into(), n.to_string()));
    }
    let req = Req { method: method.into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None };
    let out = handle(app, &req);
    (out.code, String::from_utf8_lossy(&out.body).into_owned())
}

#[test]
fn only_the_page_with_its_token_changes_an_items_state() {
    let d = world("route");
    seed(&d);
    let a = app(&d);
    let read = |a: &Arc<App>| -> Value {
        let (c, b) = ask(a, "GET", "/api/people", "", true);
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    };
    let v = read(&a);
    assert_eq!((v["open"].as_u64(), v["people"][0]["items"][0]["id"].as_str()), (Some(1), Some("i1")));
    assert_eq!(v["people"][0]["items"][0]["project_label"], "Demo project");
    let body = |token: Option<&str>| {
        let mut b = json!({"person": "ada-example", "item": "i1", "state": "raised"});
        if let Some(t) = token {
            b["token"] = json!(t);
        }
        b.to_string()
    };
    let token = a.tokens.issue_now();
    for (b, same) in [(body(None), true), (body(Some("forged")), true), (body(Some(&token)), false)] {
        let (c, out) = ask(&a, "POST", "/api/people/item", &b, same);
        assert_eq!(c, 403, "{b} {same}: {out}");
    }
    assert_eq!(read(&a)["open"], 1);
    let token = a.tokens.issue_now();
    let (c, out) = ask(&a, "POST", "/api/people/item", &body(Some(&token)), true);
    assert_eq!(c, 200, "{out}");
    let v = read(&a);
    assert_eq!((v["open"].as_u64(), v["people"][0]["items"][0]["state"].as_str()), (Some(0), Some("raised")));
    assert_eq!(v["people"][0]["items"][0]["set"]["by"], "the dashboard");
    let (c, _) = ask(&a, "POST", "/api/people/item", &body(Some(&token)), true);
    assert_eq!(c, 403, "a token is used once");
    let token = a.tokens.issue_now();
    let (c, out) = ask(&a, "POST", "/api/people/item", &json!({"person": "ada-example", "item": "i9", "state": "open", "token": token}).to_string(), true);
    assert_eq!(c, 400, "{out}");
}

#[test]
fn the_status_names_a_version_that_moves_with_the_book_and_the_open_count() {
    let d = world("status");
    seed(&d);
    let a = app(&d);
    let status = |a: &Arc<App>| -> Value {
        let v = json!({"t": 1000.0, "jobs": [], "agents": [], "history": [], "machine": {}, "headline": {"needs_you": 0, "working": 0}});
        a.set_latest(Ok(Arc::new(Sample { v: v.as_object().unwrap().clone(), t: 1000.0, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
        let (c, b) = ask(a, "GET", "/api/status", "", true);
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    };
    let first = status(&a);
    assert_eq!(first["people_open"], 1);
    ok(&d, &["add-item", "Adam", "--title", "Second point", "--text", "Made up."]);
    let second = status(&a);
    assert_eq!(second["people_open"], 2);
    assert_ne!(first["people_ver"], second["people_ver"]);
    assert!(first["people_ver"].is_string());
}
