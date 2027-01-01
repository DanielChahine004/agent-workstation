//! The server side of the pull-request review page: review files of format 1, the user's decisions, the go and its outcomes.
//! Every file here is made up. Nothing is posted or pushed by any of this: the server only keeps a record.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::idle::Decision;
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Value};
use std::sync::Arc;

const PAGE: (&str, &str) = ("Sec-Fetch-Site", "same-origin");
const NAME: &str = "demo-12-abc1234";

struct Fx {
    app: Arc<App>,
    dir: common::Tmp,
}

fn toml(dir: &std::path::Path) -> String {
    format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away.md\"\naway_log = \"{0}/log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/projects\"]\nreview_dir = \"{0}/approvals\"\n", dir.display())
}

fn app_in(dir: &std::path::Path) -> Arc<App> {
    let home = dir.join("home").display().to_string();
    let cfg = Config::parse(Some(&toml(dir)), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.join("home"))));
    app.docs.load().unwrap(); // `serve` loads the project docs before it answers the status
    app
}

fn fx(name: &str) -> Fx {
    let dir = common::tmp(format!("review_pr/{name}"));
    for d in ["state", "approvals", "home"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("config.toml"), toml(&dir)).unwrap();
    Fx { app: app_in(&dir), dir }
}

/// A made-up review: a comment addressed to the user, a requested change that is pushed and answered, and a change of our own.
fn review() -> Value {
    json!({
        "format": 1, "id": NAME, "repo": "someone/project", "pr": 12, "branch": "me:fix-thing", "title": "Fix the thing",
        "base": "1111111", "head": "2222222", "checks": ["All local tests pass."],
        "items": [
            {"id": "to-you", "kind": "to_user", "by": "maintainer", "date": "2027-01-01", "url": "https://example.org/pr/12#c1", "title": "A note to you",
             "comment": "Please look at this yourself.", "short": "Look yourself.", "text": null, "text_label": "Your reply", "outside": ["post_reply"]},
            {"id": "fix", "kind": "requested", "by": "maintainer", "date": "2027-01-01", "url": "https://example.org/pr/12#c2", "title": "Move the check",
             "comment": "Move it.", "before": "The check sits here.", "after": "The check sits there.",
             "code": [{"file": "src/a.c", "before": "old();", "after": "new();"}],
             "text": "Done in 2222222.", "text_label": "Reply", "footer": "Posted by a robot", "outside": ["push", "post_reply"]},
            {"id": "note", "kind": "ours", "by": "us", "date": "2027-01-01", "title": "Say what changed", "why": "Readers should know.",
             "text": "New description.", "text_before": "Old description.", "text_label": "Description", "outside": ["edit_description"]}
        ]
    })
}

impl Fx {
    fn write_as(&self, file: &str, v: &Value) {
        std::fs::write(self.dir.join("approvals").join(file), serde_json::to_string_pretty(v).unwrap()).unwrap();
    }

    fn write(&self, v: &Value) {
        self.write_as(&format!("{NAME}.review.json"), v);
    }

    fn http(&self, method: &str, path: &str, body: &Value, extra: &[(&str, &str)]) -> (u16, Value) {
        let b = if method == "POST" { body.to_string().into_bytes() } else { vec![] };
        let mut headers: Vec<(String, String)> = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].iter().chain(extra).map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let content_length = (method == "POST").then_some(b.len());
        if let Some(n) = content_length {
            headers.push(("Content-Length".into(), n.to_string()));
        }
        let o = handle(&self.app, &Req { method: method.into(), target: path.into(), headers, content_length, body: b, peer: None });
        let text = String::from_utf8(o.body).unwrap();
        (o.code, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    fn token(&self) -> String {
        self.http("GET", "/api/nudge-template", &json!({}), &[]).1["token"].as_str().unwrap().to_string()
    }

    fn view_of(&self, name: &str) -> (u16, Value) {
        self.http("GET", &format!("/api/review/{name}"), &json!({}), &[])
    }

    fn view(&self) -> Value {
        let (code, v) = self.view_of(NAME);
        assert_eq!(code, 200, "{v}");
        v
    }

    fn item(&self, id: &str) -> Value {
        self.view()["items"].as_array().unwrap().iter().find(|i| i["id"] == id).unwrap_or_else(|| panic!("no item {id}")).clone()
    }

    /// A POST as the page's own tap sends it: same origin, with a fresh one-use token.
    fn tap(&self, path: &str, mut body: Value) -> (u16, Value) {
        body["token"] = json!(self.token());
        self.http("POST", &format!("/api/review/{NAME}/{path}"), &body, &[PAGE])
    }

    /// The user's decision on the item as the page shows it now.
    fn decide(&self, id: &str, mut body: Value) -> (u16, Value) {
        body["item"] = json!(id);
        body["hash"] = self.item(id)["hash"].clone();
        body["head"] = self.view()["head"].clone();
        self.tap("decide", body)
    }

    fn decide_all(&self) {
        for (id, body) in [("to-you", json!({"action": "approve", "text": "My own words."})), ("fix", json!({"action": "approve"})), ("note", json!({"action": "approve"}))] {
            let (code, v) = self.decide(id, body);
            assert_eq!(code, 200, "{id}: {v}");
        }
    }

    fn go(&self) -> (u16, Value) {
        let shown = self.view()["go"]["shown"].clone();
        self.tap("go", json!({"shown": shown}))
    }

    fn job(&self, args: &[&str]) -> (i32, String, String) {
        let o = common::job(&self.dir).args(args).output().unwrap();
        (o.status.code().unwrap(), String::from_utf8(o.stdout).unwrap(), String::from_utf8(o.stderr).unwrap())
    }

    /// `reviews_ver` of the status, after a reading as the sampler takes one.
    fn ver(&self) -> Value {
        let v = json!({"t": 1000.0, "jobs": [], "agents": [], "history": [], "machine": {}, "headline": {"needs_you": 0, "working": 0}});
        let s = Sample { v: v.as_object().unwrap().clone(), t: 1000.0, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } };
        self.app.set_latest(Ok(Arc::new(s)));
        let (code, status) = self.http("GET", "/api/status", &json!({}), &[("X-Not-A-Viewer", "1")]);
        assert_eq!(code, 200, "{status}");
        status["reviews_ver"].clone()
    }

    /// The same folders under a server that has just started.
    fn restarted(self) -> Fx {
        Fx { app: app_in(&self.dir), dir: self.dir }
    }
}

fn action(v: &Value) -> &str {
    v["decision"]["action"].as_str().unwrap_or("undecided")
}

// ---------------------------------------------------------------- decisions

#[test]
fn approve_edit_empty_text_ask_for_a_change_and_own_reply_survive_a_reload_and_a_restart() {
    let f = fx("survive");
    f.write(&review());
    assert!(f.view()["items"].as_array().unwrap().iter().all(|i| i["decision"].is_null()), "nothing is decided at first");
    // own reply, in the user's words
    assert_eq!(f.decide("to-you", json!({"action": "approve", "text": "My own words."})).0, 200);
    // approve the draft as it stands
    assert_eq!(f.decide("fix", json!({"action": "approve"})).0, 200);
    assert_eq!(f.item("fix")["decision"]["text"], "Done in 2222222.", "an approval without a text approves the draft");
    // edit: the approved text is the user's
    assert_eq!(f.decide("fix", json!({"action": "approve", "text": "Done, thank you."})).0, 200);
    // ask for a change, with its note
    assert_eq!(f.decide("note", json!({"action": "change", "note": "Say it shorter."})).0, 200);
    let check = |f: &Fx, what: &str| {
        assert_eq!((action(&f.item("to-you")), f.item("to-you")["decision"]["text"].as_str()), ("approve", Some("My own words.")), "{what}");
        assert_eq!((action(&f.item("fix")), f.item("fix")["decision"]["text"].as_str()), ("approve", Some("Done, thank you.")), "{what}");
        assert_eq!((action(&f.item("note")), f.item("note")["decision"]["note"].as_str()), ("change", Some("Say it shorter.")), "{what}");
        assert!(f.item("fix")["decision"]["t"].as_f64().unwrap() > 1.7e9, "{what}: the time is kept");
    };
    check(&f, "reload");
    let f = f.restarted();
    check(&f, "restart");
    // an empty text is allowed and is kept as empty, not as the draft
    assert_eq!(f.decide("note", json!({"action": "approve", "text": ""})).0, 200);
    let f = f.restarted();
    assert_eq!((action(&f.item("note")), f.item("note")["decision"]["text"].as_str()), ("approve", Some("")));
    // the record is in the state folder, never beside the review file
    assert!(f.dir.join("state/reviews").is_dir());
    assert_eq!(std::fs::read_dir(f.dir.join("approvals")).unwrap().count(), 1);
}

#[test]
fn each_kind_takes_only_its_own_decisions() {
    let f = fx("kinds");
    f.write(&review());
    for (id, body, why) in [
        ("to-you", json!({"action": "approve"}), "reply"),
        ("to-you", json!({"action": "approve", "text": "  "}), "reply"),
        ("to-you", json!({"action": "change", "note": "x"}), "to_user"),
        ("fix", json!({"action": "no_reply"}), "to_user"),
        ("fix", json!({"action": "change"}), "note"),
        ("fix", json!({"action": "change", "note": " "}), "note"),
        ("fix", json!({"action": "merge"}), "merge"),
        ("fix", json!({"action": "approve", "text": 3}), "text"),
    ] {
        let (code, v) = f.decide(id, body.clone());
        assert_eq!(code, 400, "{id} {body}: {v}");
        assert!(v["why"].as_str().unwrap().contains(why), "{id} {body}: {v}");
    }
    assert_eq!(f.decide("to-you", json!({"action": "no_reply"})).0, 200);
    assert_eq!(action(&f.item("to-you")), "no_reply");
    let (code, v) = f.tap("decide", json!({"item": "nobody", "hash": "x", "head": "2222222", "action": "approve"}));
    assert_eq!((code, v["why"].as_str().unwrap().contains("nobody")), (404, true), "{v}");
    // a decision on the item as it was, not as it is shown now, is refused
    let (code, v) = f.tap("decide", json!({"item": "fix", "hash": "0000", "head": "2222222", "action": "approve"}));
    assert_eq!(code, 409, "{v}");
    assert_eq!(action(&f.item("fix")), "undecided");
}

#[test]
fn a_changed_item_reopens_alone() {
    let f = fx("reopen_item");
    f.write(&review());
    f.decide_all();
    let mut r = review();
    r["items"][2]["text"] = json!("A newer description.");
    f.write(&r);
    assert_eq!((action(&f.item("to-you")), action(&f.item("fix")), action(&f.item("note"))), ("approve", "approve", "undecided"));
    assert_eq!(f.item("note")["reopened"], "item_changed");
    assert_eq!(f.item("note")["former"]["text"], "New description.", "what was decided before is still told");
    // the item back as it was: its hash is the old one, so the decision counts again
    f.write(&review());
    assert_eq!(action(&f.item("note")), "approve");
}

#[test]
fn a_changed_head_reopens_the_push_items() {
    let f = fx("reopen_head");
    f.write(&review());
    f.decide_all();
    let mut r = review();
    r["head"] = json!("3333333");
    f.write(&r);
    assert_eq!((action(&f.item("to-you")), action(&f.item("fix")), action(&f.item("note"))), ("approve", "undecided", "approve"), "only the item with a push");
    assert_eq!(f.item("fix")["reopened"], "head_changed");
    let mut r = review();
    r["items"][2]["outside"] = json!(["force_push", "edit_description"]);
    r["items"][1]["outside"] = json!(["post_reply"]);
    f.write(&r);
    for id in ["fix", "note"] {
        assert_eq!(f.decide(id, json!({"action": "approve"})).0, 200);
    }
    r["head"] = json!("4444444");
    f.write(&r);
    assert_eq!((action(&f.item("fix")), action(&f.item("note"))), ("approve", "undecided"), "a force_push item reopens too");
}

#[test]
fn the_hash_is_the_servers_and_stable_across_key_order_and_whitespace() {
    let f = fx("hash");
    f.write(&review());
    let before: Vec<Value> = ["to-you", "fix", "note"].iter().map(|i| f.item(i)["hash"].clone()).collect();
    assert!(before.iter().all(|h| h.as_str().is_some_and(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()))), "{before:?}");
    assert!(before[0] != before[1] && before[1] != before[2]);
    f.decide_all();
    // the same file with every object's keys in reverse order, on one line
    fn reversed(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(m.iter().rev().map(|(k, v)| (k.clone(), reversed(v))).collect()),
            Value::Array(a) => Value::Array(a.iter().map(reversed).collect()),
            v => v.clone(),
        }
    }
    let r = reversed(&review());
    assert_ne!(serde_json::to_string(&r).unwrap(), serde_json::to_string(&review()).unwrap(), "the key order differs");
    std::fs::write(f.dir.join("approvals").join(format!("{NAME}.review.json")), format!("  {}\n\n", serde_json::to_string(&r).unwrap().replace("\":", "\" :\t"))).unwrap();
    let after: Vec<Value> = ["to-you", "fix", "note"].iter().map(|i| f.item(i)["hash"].clone()).collect();
    assert_eq!(before, after);
    assert!(["to-you", "fix", "note"].iter().all(|i| action(&f.item(i)) == "approve"), "the decisions still count");
    // one character of an item's text is a new hash
    let mut r = review();
    r["items"][1]["comment"] = json!("Move it!");
    f.write(&r);
    assert_ne!(f.item("fix")["hash"], before[1]);
    // a hash a file carries is an unknown field
    r["items"][1]["hash"] = before[1].clone();
    f.write(&r);
    assert_eq!(f.view_of(NAME).0, 422);
}

// ---------------------------------------------------------------- refused files

#[test]
fn a_file_with_an_unknown_field_kind_or_action_is_refused_by_name_with_the_reason() {
    let f = fx("refused");
    type Edit = Box<dyn Fn(&mut Value)>;
    let cases: Vec<(&str, Edit, &str)> = vec![
        ("field of the file", Box::new(|r| r["reviewer"] = json!("x")), "reviewer"),
        ("field of an item", Box::new(|r| r["items"][1]["colour"] = json!("red")), "colour"),
        ("field of another kind", Box::new(|r| r["items"][0]["why"] = json!("x")), "why"),
        ("field of a code part", Box::new(|r| r["items"][1]["code"][0]["lines"] = json!(3)), "lines"),
        ("action", Box::new(|r| r["items"][1]["outside"] = json!(["push", "merge"])), "merge"),
        ("kind", Box::new(|r| r["items"][1]["kind"] = json!("gift")), "gift"),
        ("format", Box::new(|r| r["format"] = json!(2)), "format"),
        ("push and force_push", Box::new(|r| r["items"][2]["outside"] = json!(["force_push"])), "force_push"),
        ("a reply with no comment to answer", Box::new(|r| { r["items"][1].as_object_mut().unwrap().remove("url"); }), "url"),
        ("a draft for the user's own reply", Box::new(|r| r["items"][0]["text"] = json!("A draft.")), "to_user"),
        ("two items of one id", Box::new(|r| r["items"][2]["id"] = json!("fix")), "fix"),
        ("a missing field", Box::new(|r| { r.as_object_mut().unwrap().remove("branch"); }), "branch"),
    ];
    for (what, change, names) in cases {
        let mut r = review();
        change(&mut r);
        f.write(&r);
        let (code, v) = f.view_of(NAME);
        assert_eq!(code, 422, "{what}: {v}");
        let why = v["refused"].as_str().unwrap_or_else(|| panic!("{what}: {v}"));
        assert!(why.contains(names), "{what}: the reason names `{names}`: {why}");
        assert_eq!(v["name"], NAME, "{what}");
        // the list names it as refused, with the same reason
        let (_, list) = f.http("GET", "/api/reviews", &json!({}), &[]);
        let row = &list["files"][0];
        assert_eq!((row["name"].as_str(), row["ok"].as_bool(), row["refused"].as_str()), (Some(NAME), Some(false), Some(why)), "{what}: {list}");
        // and nothing can be decided on it
        let (code, _) = f.tap("decide", json!({"item": "fix", "hash": "x", "head": "2222222", "action": "approve"}));
        assert_eq!(code, 422, "{what}");
    }
    std::fs::write(f.dir.join("approvals").join(format!("{NAME}.review.json")), "{not json").unwrap();
    assert_eq!(f.view_of(NAME).0, 422);
}

#[test]
fn a_file_whose_name_and_example_flag_disagree_is_refused() {
    let f = fx("example_name");
    let mut ex = review();
    ex["example"] = json!(true);
    // flag without the name
    f.write(&ex);
    let (code, v) = f.view_of(NAME);
    assert_eq!(code, 422, "{v}");
    assert!(v["refused"].as_str().unwrap().contains("example"), "{v}");
    // name without the flag
    let named = format!("{NAME}.example");
    std::fs::remove_file(f.dir.join("approvals").join(format!("{NAME}.review.json"))).unwrap();
    for plain in [review(), { let mut r = review(); r["example"] = json!(false); r }] {
        f.write_as(&format!("{named}.review.json"), &plain);
        let (code, v) = f.view_of(&named);
        assert_eq!(code, 422, "{v}");
        assert!(v["refused"].as_str().unwrap().contains("example"), "{v}");
    }
    // both agree
    f.write_as(&format!("{named}.review.json"), &ex);
    let (code, v) = f.view_of(&named);
    assert_eq!((code, v["example"].as_bool()), (200, Some(true)), "{v}");
    // the id inside is the file's name
    let mut other = review();
    other["id"] = json!("something-else");
    f.write(&other);
    let (code, v) = f.view_of(NAME);
    assert_eq!(code, 422, "{v}");
    assert!(v["refused"].as_str().unwrap().contains("something-else"), "{v}");
}

// ---------------------------------------------------------------- the page's token

#[test]
fn a_decision_or_a_go_without_the_pages_token_is_refused() {
    let f = fx("token");
    f.write(&review());
    let hash = f.item("fix")["hash"].clone();
    let body = |tok: Option<String>| {
        let mut b = json!({"item": "fix", "hash": hash, "head": "2222222", "action": "approve"});
        if let Some(t) = tok {
            b["token"] = json!(t);
        }
        b
    };
    let path = format!("/api/review/{NAME}/decide");
    // what an agent's request looks like: the dashboard's header, and no token; or a token with no browser mark; or a forged one
    assert_eq!(f.http("POST", &path, &body(None), &[]).0, 403);
    assert_eq!(f.http("POST", &path, &body(None), &[PAGE]).0, 403);
    assert_eq!(f.http("POST", &path, &body(Some(f.token())), &[]).0, 403);
    assert_eq!(f.http("POST", &path, &body(Some(f.token())), &[("Sec-Fetch-Site", "cross-site")]).0, 403);
    assert_eq!(f.http("POST", &path, &body(Some("forged".into())), &[PAGE]).0, 403);
    assert_eq!(action(&f.item("fix")), "undecided", "nothing was recorded");
    // a token is good once
    let t = f.token();
    assert_eq!(f.http("POST", &path, &body(Some(t.clone())), &[PAGE]).0, 200);
    assert_eq!(f.http("POST", &path, &body(Some(t)), &[PAGE]).0, 403);
    // the go and the force-push confirmation, the same
    f.decide_all();
    let shown = f.view()["go"]["shown"].clone();
    for p in ["go", "go/force"] {
        let path = format!("/api/review/{NAME}/{p}");
        assert_eq!(f.http("POST", &path, &json!({"shown": shown}), &[PAGE]).0, 403, "{p}");
        assert_eq!(f.http("POST", &path, &json!({"shown": shown, "token": f.token()}), &[]).0, 403, "{p}");
    }
    assert!(f.view()["sent"].is_null(), "no go was recorded");
    // and no command writes a decision or a go
    for args in [&["review", "decide", NAME, "fix", "approve"][..], &["review", "go", NAME, "--record"][..], &["review", "approve", NAME][..]] {
        let (code, _, _) = f.job(args);
        assert_ne!(code, 0, "{args:?}");
    }
    assert!(f.view()["sent"].is_null());
}

// ---------------------------------------------------------------- the go

#[test]
fn the_go_is_refused_with_an_item_undecided_with_one_sent_back_for_an_example_and_without_checks() {
    let f = fx("go_refused");
    f.write(&review());
    let blocked = |f: &Fx, word: &str| {
        let v = f.view();
        assert_eq!(v["go"]["allowed"], false, "{word}: {v}");
        assert!(v["go"]["blocked"].as_array().unwrap().iter().any(|b| b.as_str().unwrap().contains(word)), "{word}: {}", v["go"]);
        let (code, r) = f.tap("go", json!({"shown": v["go"]["shown"]}));
        assert_eq!(code, 409, "{word}: {r}");
        assert!(r["why"].as_str().unwrap().contains(word), "{word}: {r}");
        assert!(f.view()["sent"].is_null(), "{word}");
    };
    // one item undecided
    assert_eq!(f.decide("to-you", json!({"action": "no_reply"})).0, 200);
    assert_eq!(f.decide("fix", json!({"action": "approve"})).0, 200);
    blocked(&f, "note");
    // one sent back
    assert_eq!(f.decide("note", json!({"action": "change", "note": "Shorter."})).0, 200);
    blocked(&f, "note");
    // all decided, none sent back: allowed
    assert_eq!(f.decide("note", json!({"action": "approve"})).0, 200);
    assert_eq!(f.view()["go"]["allowed"], true);
    // without checks
    let mut r = review();
    r.as_object_mut().unwrap().remove("checks");
    f.write(&r);
    blocked(&f, "checks");
    r["checks"] = json!([]);
    f.write(&r);
    blocked(&f, "checks");
    // an example, every item decided
    let mut ex = review();
    ex["example"] = json!(true);
    let named = format!("{NAME}.example");
    f.write_as(&format!("{named}.review.json"), &ex);
    for id in ["to-you", "fix", "note"] {
        let hash = f.view_of(&named).1["items"].as_array().unwrap().iter().find(|i| i["id"] == id).unwrap()["hash"].clone();
        let body = json!({"item": id, "hash": hash, "head": "2222222", "action": "approve", "text": "Fine.", "token": f.token()});
        assert_eq!(f.http("POST", &format!("/api/review/{named}/decide"), &body, &[PAGE]).0, 200);
    }
    let v = f.view_of(&named).1;
    assert_eq!(v["go"]["allowed"], false, "{v}");
    let (code, r) = f.http("POST", &format!("/api/review/{named}/go"), &json!({"shown": v["go"]["shown"], "token": f.token()}), &[PAGE]);
    assert_eq!(code, 409, "{r}");
    assert!(r["why"].as_str().unwrap().contains("example"), "{r}");
    assert!(f.view_of(&named).1["sent"].is_null());
}

#[test]
fn the_go_records_what_was_shown_and_the_manager_writes_each_outcome_once() {
    let f = fx("go");
    f.write(&review());
    f.decide_all();
    assert_eq!(f.decide("note", json!({"action": "approve", "text": ""})).0, 200, "an empty text: nothing is posted for it");
    let v = f.view();
    // the last screen: the push once and first, then each item's own actions; nothing for the empty text
    let lines: Vec<(&str, Option<&str>)> = v["go"]["actions"].as_array().unwrap().iter().map(|a| (a["action"].as_str().unwrap(), a["item"].as_str())).collect();
    assert_eq!(lines, [("push", None), ("post_reply", Some("to-you")), ("post_reply", Some("fix"))], "{}", v["go"]);
    assert!(v["go"]["actions"][0]["line"].as_str().unwrap().contains("me:fix-thing"));
    // a go for another list than the one shown is refused
    let (code, r) = f.tap("go", json!({"shown": "0000"}));
    assert_eq!(code, 409, "{r}");
    // before the go the manager has nothing to act on
    let (code, _, err) = f.job(&["review", "go", NAME]);
    assert_eq!(code, 1, "{err}");
    let (code, r) = f.go();
    assert_eq!(code, 200, "{r}");
    let sent = &r["sent"];
    assert_eq!((sent["state"].as_str(), sent["base"].as_str(), sent["head"].as_str()), (Some("ready"), Some("1111111"), Some("2222222")), "{sent}");
    // the exact text: the user's own words bare, a draft with its footer
    assert_eq!(sent["actions"][1]["text"], "My own words.");
    assert_eq!(sent["actions"][2]["text"], "Done in 2222222.\n\nPosted by a robot");
    assert_eq!(sent["actions"][2]["url"], "https://example.org/pr/12#c2");
    let hashes: Vec<&Value> = sent["items"].as_array().unwrap().iter().map(|i| &i["hash"]).collect();
    assert_eq!(hashes, [&f.item("to-you")["hash"], &f.item("fix")["hash"], &f.item("note")["hash"]]);
    // a second go while this one stands is refused
    assert_eq!(f.go().0, 409);
    // it survives a restart, and the manager reads it from the server's record
    let f = f.restarted();
    let (code, out, err) = f.job(&["review", "go", NAME]);
    assert_eq!(code, 0, "{err}");
    let read: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((read["state"].as_str(), read["head"].as_str(), read["branch"].as_str(), read["repo"].as_str()), (Some("ready"), Some("2222222"), Some("me:fix-thing"), Some("someone/project")));
    assert_eq!(read["actions"].as_array().unwrap().len(), 3);
    // outcomes: in order, each once
    let (code, _, err) = f.job(&["review", "outcome", NAME, "2", "done", "https://example.org/pr/12#r1"]);
    assert_eq!(code, 1, "the push comes first: {err}");
    let (code, _, err) = f.job(&["review", "outcome", NAME, "1", "done", "not a link"]);
    assert_eq!(code, 1, "{err}");
    let (code, _, err) = f.job(&["review", "outcome", NAME, "1", "done", "https://example.org/commit/2222222"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = f.job(&["review", "outcome", NAME, "1", "done", "https://example.org/commit/2222222"]);
    assert_eq!(code, 1, "an outcome is written once: {err}");
    assert_eq!(f.view()["sent"]["state"], "acting");
    let (code, _, err) = f.job(&["review", "outcome", NAME, "2", "failed", "the", "comment", "was", "deleted"]);
    assert_eq!(code, 0, "{err}");
    let sent = f.view()["sent"].clone();
    assert_eq!(sent["state"], "failed");
    assert_eq!(sent["actions"][0]["outcome"]["done"]["link"], "https://example.org/commit/2222222");
    assert_eq!(sent["actions"][1]["outcome"]["failed"]["reason"], "the comment was deleted");
    assert!(sent["actions"][2]["outcome"].is_null());
    // after a failure nothing more is acted on under this go
    let (code, _, err) = f.job(&["review", "outcome", NAME, "3", "done", "https://example.org/pr/12#r2"]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(f.job(&["review", "go", NAME]).0, 1, "a failed go is spent");
    // the user may go again; the old go is kept with its outcomes
    let (code, r) = f.go();
    assert_eq!(code, 200, "{r}");
    assert_eq!((r["sent"]["state"].as_str(), r["past"].as_array().unwrap().len()), (Some("acting"), 1), "{r}");
    // the push that was done is not done again: it keeps its outcome, and the new go starts at the reply that failed
    assert_eq!(r["sent"]["actions"][0]["outcome"]["done"]["link"], "https://example.org/commit/2222222", "{r}");
    let (code, _, err) = f.job(&["review", "outcome", NAME, "1", "done", "https://example.org/commit/2222222"]);
    assert_eq!(code, 1, "{err}");
    for (n, link) in [("2", "https://example.org/pr/12#r1"), ("3", "https://example.org/pr/12#r2")] {
        let (code, _, err) = f.job(&["review", "outcome", NAME, n, "done", link]);
        assert_eq!(code, 0, "{n}: {err}");
    }
    assert_eq!(f.view()["sent"]["state"], "done");
    // one use: all done and nothing changed, so there is nothing to go for
    let (code, r) = f.go();
    assert_eq!(code, 409, "{r}");
    assert_eq!(f.job(&["review", "go", NAME]).0, 1);
}

#[test]
fn the_go_is_void_after_an_item_edit_after_a_head_change_and_after_a_new_decision() {
    type Step = Box<dyn Fn(&Fx)>;
    let file_back: fn() -> Step = || Box::new(|f| f.write(&review()));
    let changes: Vec<(&str, Step, Step)> = vec![
        ("an item edit", Box::new(|f| {
            let mut r = review();
            r["items"][2]["text"] = json!("Another description.");
            f.write(&r);
        }), file_back()),
        ("a head change", Box::new(|f| {
            let mut r = review();
            r["head"] = json!("3333333");
            f.write(&r);
        }), file_back()),
        ("a base change", Box::new(|f| {
            let mut r = review();
            r["base"] = json!("0000000");
            f.write(&r);
        }), file_back()),
        ("another branch", Box::new(|f| {
            let mut r = review();
            r["branch"] = json!("me:other");
            f.write(&r);
        }), file_back()),
        ("a new decision", Box::new(|f| assert_eq!(f.decide("fix", json!({"action": "approve", "text": "Other words."})).0, 200)),
         Box::new(|f| assert_eq!(f.decide("fix", json!({"action": "approve"})).0, 200))),
        ("an item sent back", Box::new(|f| assert_eq!(f.decide("note", json!({"action": "change", "note": "No."})).0, 200)),
         Box::new(|f| assert_eq!(f.decide("note", json!({"action": "approve"})).0, 200))),
    ];
    for (i, (what, change, back)) in changes.into_iter().enumerate() {
        let f = fx(&format!("void{i}"));
        f.write(&review());
        f.decide_all();
        assert_eq!(f.go().0, 200, "{what}");
        assert_eq!(f.job(&["review", "go", NAME]).0, 0, "{what}");
        change(&f);
        let sent = f.view()["sent"].clone();
        assert_eq!(sent["state"], "void", "{what}: {sent}");
        assert!(sent["changed"].as_str().is_some_and(|c| !c.is_empty()), "{what}: it says what changed: {sent}");
        let (code, _, err) = f.job(&["review", "go", NAME]);
        assert_eq!(code, 1, "{what}: the manager is told no");
        assert!(err.contains("void"), "{what}: {err}");
        // putting everything back as it was does not bring the go back: the user goes again
        back(&f);
        let v = f.view();
        assert_eq!((v["sent"]["state"].as_str(), v["go"]["allowed"].as_bool()), (Some("void"), Some(true)), "{what}: {v}");
        assert_eq!(f.job(&["review", "go", NAME]).0, 1, "{what}: still no after the change is undone");
        // a push the manager made before it saw the change is still written down, and it is told to stop
        let (code, _, err) = f.job(&["review", "outcome", NAME, "1", "done", "https://example.org/x"]);
        assert_eq!(code, 0, "{what}: {err}");
        assert!(err.contains("void"), "{what}: {err}");
        assert_eq!(f.view()["sent"]["state"], "void", "{what}");
        // and the go the user gives next does not push again
        let (code, r) = f.go();
        assert_eq!(code, 200, "{what}: {r}");
        assert_eq!((r["sent"]["state"].as_str(), r["sent"]["actions"][0]["outcome"]["done"]["link"].as_str()), (Some("acting"), Some("https://example.org/x")), "{what}: {r}");
    }
}

#[test]
fn a_decision_on_a_commit_the_page_did_not_show_is_refused() {
    let f = fx("seen_head");
    f.write(&review());
    let hash = f.item("fix")["hash"].clone();
    let mut r = review();
    r["head"] = json!("3333333"); // the file moves on while the page still shows 2222222
    f.write(&r);
    let (code, v) = f.tap("decide", json!({"item": "fix", "hash": hash, "head": "2222222", "action": "approve"}));
    assert_eq!(code, 409, "{v}");
    assert!(v["why"].as_str().unwrap().contains("3333333"), "{v}");
    assert!(f.item("fix")["decision"].is_null());
    let (code, v) = f.tap("decide", json!({"item": "fix", "hash": hash, "action": "approve"}));
    assert_eq!(code, 400, "the page says which commit it showed: {v}");
}

#[test]
fn a_text_that_would_go_nowhere_or_say_nothing_is_not_sent() {
    // a reply typed to an item that posts nothing
    let f = fx("nowhere");
    let mut r = review();
    r["items"][0]["outside"] = json!([]);
    f.write(&r);
    let (code, v) = f.decide("to-you", json!({"action": "approve", "text": "My own words."}));
    assert_eq!(code, 400, "{v}");
    assert_eq!(f.decide("to-you", json!({"action": "no_reply"})).0, 200);
    // a text of blanks posts nothing, footer included
    assert_eq!(f.decide("fix", json!({"action": "approve", "text": "  \n "})).0, 200);
    assert_eq!(f.decide("note", json!({"action": "approve"})).0, 200);
    let v = f.view();
    let acts: Vec<&str> = v["go"]["actions"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap()).collect();
    assert_eq!(acts, ["push", "edit_description"], "{v}");
    // a new pull request: it is opened before anything is posted to it, and without its text nothing can be
    let f = fx("nopr");
    let mut r = review();
    r.as_object_mut().unwrap().remove("pr");
    r["items"][2]["outside"] = json!(["open_draft_pr"]);
    f.write(&r);
    f.decide_all();
    let v = f.view();
    let acts: Vec<&str> = v["go"]["actions"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap()).collect();
    assert_eq!(acts, ["push", "open_draft_pr", "post_reply", "post_reply"], "{v}");
    assert_eq!(f.decide("note", json!({"action": "approve", "text": ""})).0, 200);
    let v = f.view();
    assert_eq!(v["go"]["allowed"], false, "{v}");
    assert!(v["go"]["blocked"].to_string().contains("pull request"), "{v}");
    // and a file opens it, or replaces the description, once
    let mut two = r.clone();
    two["items"][1]["outside"] = json!(["push", "open_draft_pr"]);
    f.write(&two);
    let (code, v) = f.view_of(NAME);
    assert_eq!(code, 422, "{v}");
    assert!(v["refused"].as_str().unwrap().contains("open_draft_pr"), "{v}");
}

#[test]
fn a_force_push_needs_its_own_recorded_second_confirmation() {
    let f = fx("force");
    let mut r = review();
    r["items"][1]["outside"] = json!(["force_push", "post_reply"]);
    f.write(&r);
    f.decide_all();
    let v = f.view();
    assert_eq!(v["go"]["force_push"], true);
    assert!(v["go"]["actions"][0]["line"].as_str().unwrap().contains("REPLACE"), "{}", v["go"]);
    let (code, r) = f.go();
    assert_eq!((code, r["sent"]["state"].as_str()), (200, Some("needs_force")), "{r}");
    // until the second tap the manager has no go
    let (code, _, err) = f.job(&["review", "go", NAME]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("force"), "{err}");
    assert_eq!(f.job(&["review", "outcome", NAME, "1", "done", "https://example.org/x"]).0, 1);
    let shown = f.view()["go"]["shown"].clone();
    assert_eq!(f.tap("go/force", json!({"shown": "0000"})).0, 409, "the confirmation is of the list shown");
    let (code, r) = f.tap("go/force", json!({"shown": shown}));
    assert_eq!((code, r["sent"]["state"].as_str()), (200, Some("ready")), "{r}");
    assert!(r["sent"]["force_confirmed"].as_f64().is_some(), "the second tap is recorded with its time: {r}");
    let f = f.restarted();
    assert_eq!(f.job(&["review", "go", NAME]).0, 0);
    // a review with no force push has nothing to confirm
    let g = fx("force_none");
    g.write(&review());
    g.decide_all();
    assert_eq!(g.go().0, 200);
    let shown = g.view()["go"]["shown"].clone();
    assert_eq!(g.tap("go/force", json!({"shown": shown})).0, 409);
}

// ---------------------------------------------------------------- the list and its version

#[test]
fn the_list_names_each_file_with_its_state_and_the_status_carries_its_version() {
    let f = fx("list");
    let ver = |f: &Fx| f.ver();
    let list = |f: &Fx| f.http("GET", "/api/reviews", &json!({}), &[]).1;
    assert_eq!(list(&f), json!({"configured": true, "files": []}));
    f.write(&review());
    std::fs::write(f.dir.join("approvals/notes.txt"), "not a review").unwrap();
    std::fs::write(f.dir.join("approvals/bad.review.json"), "[]").unwrap();
    let l = list(&f);
    let rows = l["files"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{l}");
    assert_eq!((rows[0]["name"].as_str(), rows[0]["ok"].as_bool()), (Some("bad"), Some(false)));
    let row = &rows[1];
    assert_eq!((row["name"].as_str(), row["ok"].as_bool(), row["title"].as_str(), row["repo"].as_str(), row["pr"].as_u64()), (Some(NAME), Some(true), Some("Fix the thing"), Some("someone/project"), Some(12)));
    assert_eq!((row["items"].as_u64(), row["decided"].as_u64(), row["sent_back"].as_u64(), row["go"].as_str(), row["example"].as_bool()), (Some(3), Some(0), Some(0), Some("none"), Some(false)), "{row}");
    let v0 = ver(&f);
    assert!(v0.is_string(), "{v0}");
    assert_eq!(f.decide("note", json!({"action": "change", "note": "Shorter."})).0, 200);
    let row = list(&f)["files"][1].clone();
    assert_eq!((row["decided"].as_u64(), row["sent_back"].as_u64()), (Some(1), Some(1)), "{row}");
    let v1 = ver(&f);
    assert_ne!(v0, v1, "a decision is a new version");
    f.decide_all();
    assert_eq!(f.go().0, 200);
    assert_eq!(list(&f)["files"][1]["go"], "ready");
    assert_ne!(ver(&f), v1, "a go is a new version");
    // the commands read the same record
    let (code, out, err) = f.job(&["review", "ls"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(NAME) && out.contains("ready") && out.contains("bad") && out.contains("refused"), "{out}");
    let (code, out, _) = f.job(&["review", "show", NAME]);
    assert_eq!(code, 0);
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["items"].as_array().unwrap().len(), 3);
    let (code, out, err) = f.job(&["review", "check", &f.dir.join("approvals/bad.review.json").display().to_string()]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(err.contains("bad.review.json"), "{err}");
    assert_eq!(f.job(&["review", "check", &f.dir.join(format!("approvals/{NAME}.review.json")).display().to_string()]).0, 0);
}

#[test]
fn without_a_review_folder_the_routes_say_so() {
    let dir = common::tmp("review_pr/unset");
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let text = toml(&dir).lines().filter(|l| !l.starts_with("review_dir")).collect::<Vec<_>>().join("\n");
    let home = dir.join("home").display().to_string();
    let cfg = Config::parse(Some(&text), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.join("home"))));
    app.docs.load().unwrap();
    let f = Fx { app, dir };
    assert_eq!(f.http("GET", "/api/reviews", &json!({}), &[]), (200, json!({"configured": false, "files": []})));
    let (code, v) = f.view_of(NAME);
    assert_eq!(code, 404, "{v}");
    assert!(v["why"].as_str().unwrap().contains("review_dir"), "{v}");
    assert!(f.ver().is_string());
}
