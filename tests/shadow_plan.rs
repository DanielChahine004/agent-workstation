//! Shadow mode and the Claude plan gauges (stage 5, part F): with the process-wide shadow flag set, the gauges write nothing, start no
//! `claude -p /usage` and no sign-in, and read the files Python's live server writes. One test in its own process: the flag cannot be cleared.

use job::cli::ctx::Ctx;
use job::core::state;
use job::web::http::Req;
use job::web::plan::{auth::SHADOW_REFUSAL, ledger};
use job::web::{routes, App};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `(relative path, size, modified time)` of every file under `root`.
fn digest(root: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
    let mut out = vec![];
    let mut todo = vec![root.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            if m.is_dir() {
                todo.push(e.path());
            } else {
                out.push((e.path().strip_prefix(root).unwrap().display().to_string(), m.len(), m.modified().unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn req(method: &str, target: &str, body: &str) -> Req {
    let headers = [("Host", "127.0.0.1:8766"), ("X-Requested-By", "jobs-dashboard")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    Req { method: method.into(), target: target.into(), headers, body: body.as_bytes().to_vec(), content_length: Some(body.len()), peer: None }
}

fn json_of(o: &job::web::http::Out) -> Value {
    serde_json::from_slice(&o.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.body)))
}

#[test]
fn the_gauges_write_nothing_and_run_no_command_that_changes_state_in_shadow_mode() {
    let root: PathBuf = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("shadow-plan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (st, bin) = (root.join("state"), root.join("bin"));
    for d in [st.join("plan-usage"), bin.clone(), root.join("claude/projects"), root.join("Code"), root.join("opt")] {
        std::fs::create_dir_all(d).unwrap();
    }
    // a stand-in claude that records every call, and answers `auth status` only
    let exe = bin.join("claude");
    std::fs::write(&exe, format!("#!/bin/sh\necho \"$@\" >> {}/calls.log\necho '{{\"loggedIn\": true}}'\n", root.display())).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("JOBS_STATE", &st);
    std::env::set_var("JOB_CONFIG", root.join("config.toml"));
    std::env::set_var("JOBS_CLAUDE_WSL", &exe);
    std::env::set_var("JOB_CLAUDE_HOMES", root.join("claude"));
    std::env::set_var("JOB_PROJECT_ROOTS", root.join("Code"));
    std::env::set_var("JOBS_OPT", root.join("opt"));
    std::env::remove_var("JOBS_CLAUDE_EXE");

    // what Python's live server has written: the plan reading and its history, the spend ledger, a token ledger, the token log
    let reference = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("compat/plan/reference");
    let now = job::core::when::now();
    let plan = json!({"t": now - 30.0, "five_hour": {"pct": 12.0, "resets": now + 7200.0}, "week": {"pct": 40.0, "resets": now + 3.0 * 86400.0}, "error": null, "attempt": now - 7200.0, "stop": null});
    std::fs::write(st.join("plan_usage.json"), plan.to_string()).unwrap();
    std::fs::write(st.join("plan_usage_history.json"), json!([[now - 3600.0, 10.0, null, 39.0, now + 3.0 * 86400.0]]).to_string()).unwrap();
    std::fs::copy(reference.join("usage_buckets.json"), st.join("usage.json")).unwrap();
    std::fs::create_dir_all(st.join("tokenlog")).unwrap();
    for e in std::fs::read_dir(reference.join("tokenlog_ok")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), st.join("tokenlog").join(e.file_name())).unwrap();
    }
    std::fs::write(st.join("claude_bg_usage.jsonl"), "").unwrap();
    // one session with one message, so the ledger has something new to read and to save
    std::fs::create_dir_all(root.join("claude/projects/p")).unwrap();
    let msg = json!({"type": "assistant", "sessionId": "s1", "timestamp": jiff::Timestamp::now().to_string(), "message": {"id": "m1", "model": "claude-opus-5-5", "usage": {"input_tokens": 5}}});
    std::fs::write(root.join("claude/projects/p/s1.jsonl"), format!("{msg}\n")).unwrap();

    state::set_shadow();
    assert!(state::is_shadow());
    let before = digest(&st);

    let app = Arc::new(App::new(Ctx::load().unwrap().without_support_check()));
    let fallbacks = job::core::fallback::count();
    // no `/usage` call, however long a page is open; the reading is Python's
    assert!(!app.plan.usage.tick(true), "a shadow server never polls");
    let snap = app.plan.usage.snapshot().unwrap();
    assert_eq!(snap["week"]["pct"], 40.0);
    // Python writes a newer reading: the shadow server shows it (the test writes it past the flag, as another process would)
    std::fs::write(st.join("plan_usage.json"), json!({"t": now, "five_hour": null, "week": {"pct": 41.0, "resets": now + 3.0 * 86400.0}, "error": null, "attempt": now - 7200.0, "stop": null}).to_string()).unwrap();
    assert_eq!(app.plan.usage.snapshot().unwrap()["week"]["pct"], 41.0);
    // the same for the spend ledger: Python adds an hour, the shadow server's report shows it
    let since = |app: &App| app.plan.spend.report(30)["since"].as_i64().unwrap();
    let first = since(&app);
    let mut buckets: Value = serde_json::from_str(&std::fs::read_to_string(st.join("usage.json")).unwrap()).unwrap();
    buckets["buckets"][(first - 3600).to_string()] = json!({"by": {"alpha": {"cpu": 1.0, "gpu": 0.0, "gpu_held": 0.0}}});
    std::fs::write(st.join("usage.json"), buckets.to_string()).unwrap();
    assert_eq!(since(&app), first - 3600);
    let before = {
        let _ = before;
        digest(&st)
    };

    // the sign-in status is a read; starting or finishing a sign-in is refused
    assert_eq!(app.plan.auth.check(true), None, "a preview asks no claude whether it is signed in");
    assert_eq!(app.plan.auth.snapshot()["preview"], "preview: not run");
    assert_eq!(app.plan.auth.start().unwrap_err(), SHADOW_REFUSAL);
    assert_eq!(app.plan.auth.submit(&json!("made-up-code-1234")).0, 409);

    // every route
    let usage = routes::handle(&app, &req("GET", "/api/usage", ""));
    assert_eq!(usage.code, 200);
    assert_eq!(json_of(&usage)["days"].as_array().unwrap().len(), 30);
    let tokens = routes::handle(&app, &req("GET", "/api/tokens", ""));
    assert_eq!(tokens.code, 200);
    assert!(json_of(&tokens)["state"].is_string());
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let b = routes::handle(&app, &req("GET", "/api/usage-breakdown", ""));
        if json_of(&b)["ready"] == true {
            assert_eq!(json_of(&b)["msgs"], 1, "the ledger read the message");
            break;
        }
        assert!(std::time::Instant::now() < end, "the usage breakdown was never ready");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let start = routes::handle(&app, &req("POST", "/api/cli-auth/start", ""));
    // the router refuses every POST of a preview server before any route (stage 4); the part's own refusal is tested on the sign-in above
    assert_eq!((start.code, String::from_utf8_lossy(&start.body).into_owned()), (403, "preview: read only".to_string()));
    let code = routes::handle(&app, &req("POST", "/api/cli-auth/code", r#"{"code": "made-up-code-1234"}"#));
    assert_eq!((code.code, String::from_utf8_lossy(&code.body).into_owned()), (403, "preview: read only".to_string()));

    // a sample is no new usage; a background call is no new line
    let sample = json!({"history": [{"cpu_by": {"alpha": 2.0}}], "jobs": []});
    app.plan.spend.add_sample(sample.as_object().unwrap());
    app.plan.spend.add_sample(sample.as_object().unwrap());
    assert!(ledger::note_bg_usage(&json!({"modelUsage": {"m": {"inputTokens": 1}}}), &st.join("claude_bg_usage.jsonl"), now, || "x".into()).is_err());

    assert!(!st.join("token_ledger.json").exists(), "the ledger was saved");
    assert_eq!(job::core::fallback::count(), fallbacks, "a part of the gauges tried a write or a command in shadow mode and fell back");
    assert_eq!(digest(&st), before, "a file of the state folder changed, appeared or went");
    job::web::plan::start_threads(&app).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500)); // the sign-in thread would have run `claude auth status` by now
    assert!(!root.join("calls.log").exists(), "a preview server started claude: {:?}", std::fs::read_to_string(root.join("calls.log")));
}
