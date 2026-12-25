//! The one "Waiting on you" list: which plans a batch tap may approve, the batch route, `job wait-item` and the outside items'
//! Done. Expected values are the spec's (the word list it names), not the code's.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::routes::handle;
use job::web::App;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Fx {
    app: Arc<App>,
    dir: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("waitq").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
        for p in ["alpha", "beta"] {
            std::fs::create_dir_all(dir.join("code").join(p).join("plan")).unwrap();
            std::fs::write(dir.join("code").join(p).join("correspondence.md"), format!("# {p}\n")).unwrap();
        }
        let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/code\"]\n", dir.display());
        let home = dir.display().to_string();
        let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
        let app = Arc::new(App::new(Ctx::with_config(cfg, dir.clone())));
        app.docs.load().unwrap();
        Fx { app, dir }
    }

    fn project(&self, p: &str) -> PathBuf {
        self.dir.join("code").join(p)
    }

    /// A tree with a root and these planned steps.
    fn tree(&self, p: &str, steps: &[Value]) {
        let mut all = vec![json!({"id": "r", "parent": null, "state": "kept", "title": "Start", "short": "Start", "result": "ok"})];
        all.extend_from_slice(steps);
        std::fs::write(self.project(p).join("plan/tree.jsonl"), all.iter().map(|s| format!("{s}\n")).collect::<String>()).unwrap();
    }

    fn step(&self, p: &str, id: &str) -> Value {
        let text = std::fs::read_to_string(self.project(p).join("plan/tree.jsonl")).unwrap();
        text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|s| s["id"] == id).unwrap()
    }

    fn row(&self, p: &str) -> Value {
        self.app.docs.snapshot().unwrap().1.into_iter().find(|r| r["name"] == p).unwrap()
    }

    fn drawn(&self, p: &str, id: &str) -> Value {
        self.row(p)["tree_steps"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap_or_else(|| panic!("{p}/{id} is not listed"))
    }

    fn post(&self, target: &str, body: &str, csrf: bool) -> (u16, String) {
        let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into())];
        if csrf {
            headers.push(("X-Requested-By".into(), "jobs-dashboard".into()));
            headers.push(("Sec-Fetch-Site".into(), "same-origin".into()));
        }
        let content_length = (!body.is_empty()).then_some(body.len());
        if let Some(n) = content_length {
            headers.push(("Content-Length".into(), n.to_string()));
        }
        let req = Req { method: "POST".into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None };
        let out = handle(&self.app, &req);
        (out.code, String::from_utf8_lossy(&out.body).into_owned())
    }

    /// A fresh one-use page token, as the page gets from `GET /api/nudge-template`.
    fn token(&self) -> String {
        self.app.tokens.issue_now()
    }

    fn batch(&self, steps: &[(&str, &str, &Value)]) -> Value {
        let list: Vec<Value> = steps.iter().map(|(p, id, rev)| json!({"project": p, "id": id, "rev": rev})).collect();
        let (code, body) = self.post("/api/tree/approve-batch", &json!({"steps": list, "token": self.token()}).to_string(), true);
        assert_eq!(code, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }
}

fn plan(id: &str, more: Value) -> Value {
    let mut s = json!({"id": id, "parent": "r", "state": "planned", "title": "A made-up plan", "short": "Try it?", "plan": "Rerun the fit.", "decides": "The method.", "in_repo": true});
    s.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    s
}

#[test]
fn a_plain_plan_is_batched_and_every_word_of_the_list_is_not() {
    let fx = Fx::new("words");
    let words = [
        "Merge the branch.", "Merging it in.", "Delete the old runs.", "A deletion of runs.", "Remove the cache.", "Wipe the folder.", "Force-push the branch.", "Force push it.",
        "Post the report.", "Send the reply.", "It sends mail.", "Submit both papers.", "The submission.", "Reply to her.", "Email the author.", "Publish the page.",
        "Push to upstream.", "Spend the credit.", "Spending on cloud.", "Pay the fee.", "Buy a disk.", "A purchase.", "Score on sealed data.", "Read runs/x_sealed/y.",
        "Score the held-out set.", "Use the held out rows.", "The holdout score.", "Read data/held_out/.", "Change the objective.",
    ];
    let mut steps: Vec<Value> = words.iter().enumerate().map(|(i, w)| plan(&format!("w{i}"), json!({"plan": w}))).collect();
    // each of the named text fields is read
    for (id, k) in [("t", "title"), ("s", "short"), ("d", "decides")] {
        steps.push(plan(id, json!({k: "Submit it?"})));
    }
    steps.push(plan("others", json!({"reaches_others": true})));
    // words that only look like them
    steps.push(plan("ok1", json!({"plan": "Rerun the fit with emergent noise.", "reaches_others": false})));
    steps.push(plan("ok2", json!({})));
    fx.tree("alpha", &steps);
    let ids: Vec<String> = steps.iter().map(|s| s["id"].as_str().unwrap().to_string()).collect();
    for id in &ids {
        assert_eq!(fx.drawn("alpha", id)["batch"], json!(id.starts_with("ok")), "{id}: {}", fx.step("alpha", id));
    }
    let revs: Vec<Value> = ids.iter().map(|i| fx.drawn("alpha", i)["rev"].clone()).collect();
    let asked: Vec<(&str, &str, &Value)> = ids.iter().zip(&revs).map(|(i, r)| ("alpha", i.as_str(), r)).collect();
    let v = fx.batch(&asked);
    assert_eq!(v["approved"], json!([{"project": "alpha", "id": "ok1"}, {"project": "alpha", "id": "ok2"}]));
    assert_eq!(v["refused"].as_array().unwrap().len(), ids.len() - 2);
    for id in &ids {
        assert_eq!(fx.step("alpha", id).get("ok").is_some(), id.starts_with("ok"), "{id}");
    }
    let ok = &fx.step("alpha", "ok1")["ok"];
    assert_eq!(ok["batch"], true);
    assert!(ok["at"].as_str().is_some_and(|a| a.starts_with("20")), "{ok}");
}

#[test]
fn a_step_that_changed_since_it_was_drawn_or_is_not_open_is_refused() {
    let fx = Fx::new("changed");
    fx.tree("alpha", &[plan("a", json!({})), plan("b", json!({})), plan("c", json!({"wait": "Which?"})), plan("done", json!({"ok": {"at": "2026-12-01T10:00:00+11:00"}}))]);
    fx.tree("beta", &[plan("z", json!({}))]);
    let (a, b, c, z) = (fx.drawn("alpha", "a")["rev"].clone(), fx.drawn("alpha", "b")["rev"].clone(), json!("not-drawn"), fx.drawn("beta", "z")["rev"].clone());
    assert_eq!((&fx.drawn("alpha", "c")["ask"], fx.drawn("alpha", "c").get("batch")), (&json!(true), None), "a plan that asks something is answered, not batched");
    // the plan of `a` is rewritten after it was drawn
    fx.tree("alpha", &[plan("a", json!({"plan": "Rerun something else."})), plan("b", json!({})), plan("c", json!({"wait": "Which?"})), plan("done", json!({"ok": {"at": "2026-12-01T10:00:00+11:00"}}))]);
    let v = fx.batch(&[("alpha", "a", &a), ("alpha", "b", &b), ("alpha", "c", &c), ("alpha", "done", &b), ("alpha", "nope", &b), ("gamma", "a", &a), ("beta", "z", &z)]);
    assert_eq!(v["approved"], json!([{"project": "alpha", "id": "b"}, {"project": "beta", "id": "z"}]));
    let why: Vec<(String, String)> = v["refused"].as_array().unwrap().iter().map(|r| (r["id"].as_str().unwrap().into(), r["why"].as_str().unwrap().into())).collect();
    assert_eq!(why.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["a", "c", "done", "nope", "a"]);
    assert!(why[0].1.contains("changed"), "{why:?}");
    assert!(fx.step("alpha", "a").get("ok").is_none());
    assert_eq!(fx.step("alpha", "done")["ok"], json!({"at": "2026-12-01T10:00:00+11:00"}));
    // the single Approve of a row refuses a changed step the same way, and writes no `batch`
    let (code, body) = fx.post("/api/tree/alpha/step/a/approve", &json!({"rev": a, "token": fx.token()}).to_string(), true);
    assert_eq!(code, 409, "{body}");
    let rev = fx.drawn("alpha", "a")["rev"].clone();
    assert_eq!(fx.post("/api/tree/alpha/step/a/approve", &json!({"rev": rev, "token": fx.token()}).to_string(), true).0, 200);
    assert!(fx.step("alpha", "a")["ok"].get("batch").is_none());
}

#[test]
fn the_batch_and_done_routes_want_the_page() {
    let fx = Fx::new("csrf");
    fx.tree("alpha", &[plan("a", json!({}))]);
    let body = json!({"steps": [{"project": "alpha", "id": "a", "rev": fx.drawn("alpha", "a")["rev"]}]}).to_string();
    assert_eq!(fx.post("/api/tree/approve-batch", &body, false).0, 403);
    assert_eq!(fx.post("/api/wait-item/alpha/x/done", "", false).0, 403);
    assert!(fx.step("alpha", "a").get("ok").is_none());
    assert_eq!(fx.post("/api/tree/approve-batch", &json!({"token": fx.token()}).to_string(), true).0, 400);
    // the CSRF header alone, as any local program can send it, approves nothing; nor does a used, made-up or cross-site token
    let rev = fx.drawn("alpha", "a")["rev"].clone();
    let used = fx.token();
    fx.app.tokens.take(Some(&used), job::core::when::now());
    for token in [Value::Null, json!("forged"), json!(used)] {
        let one = json!({"rev": rev, "token": token}).to_string();
        let many = json!({"steps": [{"project": "alpha", "id": "a", "rev": rev}], "token": token}).to_string();
        assert_eq!(fx.post("/api/tree/alpha/step/a/approve", &one, true).0, 403, "{token}");
        assert_eq!(fx.post("/api/tree/approve-batch", &many, true).0, 403, "{token}");
    }
    assert_eq!(fx.post("/api/tree/alpha/step/a/approve", "", true).0, 403);
    let body_of = json!({"token": fx.token()}).to_string();
    let headers = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into()), ("Content-Length".into(), body_of.len().to_string())];
    let cross = Req { method: "POST".into(), target: "/api/tree/alpha/step/a/approve".into(), headers, content_length: Some(body_of.len()), body: body_of.into_bytes(), peer: None };
    assert_eq!(handle(&fx.app, &cross).code, 403, "no Sec-Fetch-Site: not the page");
    assert!(fx.step("alpha", "a").get("ok").is_none());
    // the server reads a body only where a route takes one: both approvals send one
    for path in ["/api/tree/approve-batch", "/api/tree/alpha/step/a/approve"] {
        let headers = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
        let req = Req { method: "POST".into(), target: path.into(), headers, content_length: Some(body.len()), body: vec![], peer: None };
        assert!(job::web::routes::wants_body(&req), "{path}: the body would be left unread");
    }
}

fn job(dir: &Path, args: &[&str]) -> (bool, String) {
    let o = common::job_in_home(dir).args(["wait-item"]).args(args).arg("--project").arg(dir).env_clear().env("HOME", dir).output().unwrap();
    (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

#[test]
fn wait_item_writes_checked_lines_and_done_removes_them() {
    let fx = Fx::new("items");
    let d = fx.project("alpha");
    let file = d.join("plan/waiting.jsonl");
    let long = "x".repeat(161);
    for (bad, why) in [
        (vec!["add", "--kind", "chore", "--title", "t"], "kind"),
        (vec!["add", "--kind", "review", "--title", "t", "--url", "http://example.org"], "https"),
        (vec!["add", "--kind", "review", "--title", long.as_str()], "160"),
        (vec!["add", "--kind", "review", "--title", ""], "160"),
        (vec!["add", "--kind", "review", "--title", "t", "--file", "../beta/x"], "relative"),
        (vec!["add", "--kind", "review", "--title", "t", "--id", "a/b"], "id"),
        (vec!["add", "--title", "t"], "--kind"),
        (vec!["done", "nothing"], "nothing"),
    ] {
        let (ok, out) = job(&d, &bad);
        assert!(!ok && out.contains(why), "{bad:?}: {out}");
        assert!(!file.exists(), "{bad:?} wrote the file");
    }
    let (ok, out) = job(&d, &["add", "--id", "rev1", "--kind", "review", "--title", "Review the made-up draft", "--url", "https://example.org/d"]);
    assert!(ok, "{out}");
    let title = "y".repeat(160);
    let (ok, out) = job(&d, &["add", "--kind", "reply", "--title", &title, "--file", "plan/draft.txt", "--reaches-others"]);
    assert!(ok, "{out}");
    let (ok, out) = job(&d, &["add", "--id", "rev1", "--kind", "fetch", "--title", "again"]);
    assert!(!ok && out.contains("rev1"), "{out}");
    let items = fx.row("alpha")["wait_items"].clone();
    assert_eq!(items.as_array().unwrap().len(), 2, "{items}");
    assert_eq!((&items[0]["id"], &items[0]["kind"], &items[0]["url"], &items[0]["reaches_others"]), (&json!("rev1"), &json!("review"), &json!("https://example.org/d"), &json!(false)));
    assert_eq!((&items[1]["file"], &items[1]["reaches_others"]), (&json!("plan/draft.txt"), &json!(true)));
    assert!(items[0]["t"].as_f64().unwrap() > 1.7e9);
    // the page's Done
    assert_eq!(fx.post("/api/wait-item/alpha/rev1/done", "", true).0, 200);
    assert_eq!(fx.row("alpha")["wait_items"].as_array().unwrap().len(), 1);
    assert_eq!(fx.post("/api/wait-item/alpha/rev1/done", "", true).0, 404);
    // the CLI's
    let second = items[1]["id"].as_str().unwrap();
    assert!(job(&d, &["done", second]).0);
    assert!(fx.row("alpha").get("wait_items").is_none());
    // a broken line is named, never skipped
    std::fs::write(&file, "{\"id\": \"q\"}\n").unwrap();
    let row = fx.row("alpha");
    assert!(row["wait_items_error"].as_str().unwrap().starts_with("plan/waiting.jsonl line 1:"), "{row}");
    // a project the dashboard does not show refuses the item
    let other = fx.dir.join("unseen");
    std::fs::create_dir_all(&other).unwrap();
    let (ok, out) = job(&other, &["add", "--kind", "review", "--title", "t"]);
    assert!(!ok && out.contains("correspondence.md"), "{out}");
}

/// The texts an independent review found passing the first word list (25 Dec 2026), names replaced.
const LEAKS: &[&str] = &[
    "Open a PR against the fork.", "Open a pull request.", "Request review from Sam.", "Invite Sam to the repo.", "Open an issue on Geant4.",
    "Mail Sam the draft.", "Share the results with Sam.", "Notify the collaborators.", "Comment on the GitHub issue.", "Message the supervisor on Slack.",
    "Tell Sam the result.", "Ask the supervisor on Overleaf.", "Tweet the figure.", "Resubmit the paper.", "Repost the note.",
    "Upload the dataset to Zenodo.", "Release v1.0.", "Tag v1.0 and cut a release.", "Deploy the site.", "Make the repo public.", "Expose the dashboard publicly.",
    "rm the old runs.", "rm -rf runs/old.", "Clean out runs/ with git clean -fdx.", "Prune the old checkpoints.", "Clear the cache dir.", "Overwrite the frozen results.",
    "Truncate the log.", "Discard the old branch.", "Replace runs/final with the new fit.", "Move the old runs to /dev/null.", "Wiping the folder.",
    "Rewrite the git history.", "Squash and amend the public commits.",
    "Rent an A100 on AWS for $40.", "Top up API credits.", "Upgrade the subscription.",
    "Update the objectives.", "Revise the Done line of the plan.", "Edit the project goal.",
    "Unblind the test set.", "Score on the test set.", "Unseal the truth file.", "Unsealed data check.", "Look at the ground truth labels.", "Read the hidden split.", "Use the withheld rows.",
    "Kill the other session's jobs.", "Cancel the jobs of Gamma.", "Halt the other jobs.", "Stopping Gamma and its many queued GPU jobs.",
];

#[test]
fn the_reviewers_leak_texts_are_refused_even_when_marked_in_repo() {
    let fx = Fx::new("leaks");
    let mut steps: Vec<Value> = LEAKS.iter().enumerate().map(|(i, w)| plan(&format!("l{i}"), json!({"plan": w}))).collect();
    steps.push(plan("ok", json!({})));
    fx.tree("alpha", &steps);
    let passed: Vec<&str> = LEAKS.iter().enumerate().filter(|(i, _)| fx.drawn("alpha", &format!("l{i}"))["batch"] != json!(false)).map(|(_, w)| *w).collect();
    assert!(passed.is_empty(), "{} of {} pass: {passed:?}", passed.len(), LEAKS.len());
    assert_eq!(fx.drawn("alpha", "ok")["batch"], true);
}

#[test]
fn a_plan_not_marked_in_repo_is_never_batched_and_every_string_field_is_read() {
    let fx = Fx::new("fields");
    let bare = |id: &str, more: Value| {
        let mut s = plan(id, more);
        s.as_object_mut().unwrap().remove("in_repo");
        s
    };
    fx.tree("alpha", &[
        bare("unmarked", json!({})), plan("false", json!({"in_repo": false})), plan("text", json!({"in_repo": "yes"})),
        plan("tried", json!({"tried": "Upload it."})), plan("found", json!({"found": "Send it to Sam."})), plan("note", json!({"note": "plan/release.md"})),
        plan("caption", json!({"figs": [{"path": "plan/a.png", "caption": "The test set."}]})), plan("other", json!({"method": "Deploy the site."})),
        plan("deep", json!({"more": {"a": ["Mail Sam."]}})), plan("ok", json!({"tried": "Fitted it twice."})),
    ]);
    for id in ["unmarked", "false", "text", "tried", "found", "note", "caption", "other", "deep"] {
        assert_eq!(fx.drawn("alpha", id)["batch"], false, "{id}");
    }
    assert_eq!(fx.drawn("alpha", "ok")["batch"], true);
    let rev = fx.drawn("alpha", "unmarked")["rev"].clone();
    let v = fx.batch(&[("alpha", "unmarked", &rev)]);
    assert!(v["refused"][0]["why"].as_str().unwrap().contains("in_repo"), "{v}");
}

#[test]
fn job_step_marks_in_repo_forgets_it_on_a_new_plan_and_cannot_approve() {
    let fx = Fx::new("step-cli");
    let d = fx.project("alpha");
    let step = |args: &[&str]| {
        let o = common::job_in_home(&d).arg("step").args(args).arg("--project").arg(&d).env_clear().env("HOME", &d).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    let ran = |args: &[&str]| {
        let (ok, out) = step(args);
        assert!(ok, "{args:?}: {out}");
    };
    std::fs::write(d.join("evidence.txt"), "x").unwrap(); // the answered root names what shows its answer
    ran(&["add", "--id", "r", "--parent", "none", "--state", "kept", "--short", "Start?", "--title", "Start", "--result", "ok", "--file", "evidence.txt"]);
    ran(&["add", "--id", "p", "--parent", "r", "--state", "planned", "--short", "Try it?", "--title", "A made-up plan", "--plan", "Rerun the fit.", "--decides", "The method.", "--in-repo"]);
    assert_eq!(fx.step("alpha", "p")["in_repo"], true);
    ran(&["set", "p", "--plan", "Rerun another fit."]);
    assert!(fx.step("alpha", "p").get("in_repo").is_none(), "the mark was of the old plan");
    ran(&["set", "p", "--in-repo"]);
    assert_eq!(fx.step("alpha", "p")["in_repo"], true);
    for args in [&["set", "p", "--ok", "x"][..], &["set", "p", "--approve"], &["approve", "p"]] {
        assert!(!step(args).0, "{args:?}");
    }
    assert!(fx.step("alpha", "p").get("ok").is_none());
}
