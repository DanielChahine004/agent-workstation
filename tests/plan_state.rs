//! The files the gauges write (`plan_usage.json`, its history, `token_ledger.json`, `usage.json`, `claude_bg_usage.jsonl`) are the
//! files Python writes: compat/state/check_state.py validates each against the schema recorded from Python's own files.

use job::web::plan::claude::{Claude, Login};
use job::web::plan::ledger::{note_bg_usage, Ledger};
use job::web::plan::poll::PlanUsage;
use job::web::plan::projects::Projects;
use job::web::plan::spend::Spend;
use serde_json::json;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

struct Fake;

impl Claude for Fake {
    fn usage(&self) -> Result<String, String> {
        Ok(r#"{"result": "Current session: 12% used (resets 8pm (UTC))\nCurrent week (all models): 3.5% used (resets Dec 9, 1:20am (UTC))\n"}"#.into())
    }
    fn version(&self) -> Result<String, String> {
        Ok("2.0.0".into())
    }
    fn auth_status(&self) -> Result<String, String> {
        Err("not used".into())
    }
    fn login(&self) -> Result<Login, String> {
        Err("not used".into())
    }
}

#[test]
fn every_file_the_gauges_write_validates_against_pythons_schemas() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("plan-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let st = root.join("state");
    std::fs::create_dir_all(&st).unwrap();
    let now = job::core::when::now();
    let clock: job::web::plan::Clock = Arc::new(move || now);
    // the plan reading and its history row (a poll writes both)
    let p = PlanUsage::new(Arc::new(Fake), st.join("plan_usage.json"), clock.clone());
    assert!(p.tick(true));
    // a ledger with one transcript message, and the dashboard's own background call
    let t = root.join("claude/projects/p");
    std::fs::create_dir_all(&t).unwrap();
    let msg = json!({"type": "assistant", "sessionId": "s1", "timestamp": jiff::Timestamp::now().to_string(), "cwd": "/x/Code/alpha",
                     "message": {"id": "m1", "model": "claude-opus-5-5", "usage": {"input_tokens": 5, "output_tokens": 6}, "content": [{"type": "tool_use", "name": "Bash", "input": {"command": "ls /x/Code/alpha/src"}}]}});
    std::fs::write(t.join("s1.jsonl"), format!("{msg}\n")).unwrap();
    let projects = Arc::new(Projects::new(vec![root.join("Code")], root.join("opt"), None, std::path::Path::new("/x")));
    let bg = st.join("claude_bg_usage.jsonl");
    note_bg_usage(&json!({"modelUsage": {"claude-haiku-5-5": {"inputTokens": 1, "outputTokens": 2}}}), &bg, now, || "abc123".into()).unwrap();
    let mut l = Ledger::new(st.join("token_ledger.json"), vec![root.join("claude/projects")], bg, clock.clone(), jiff::tz::TimeZone::UTC, projects);
    l.refresh();
    assert_eq!(l.msgs.len(), 2);
    l.save(now).unwrap();
    // the spend ledger after a few samples
    let s = Spend::new(st.join("usage.json"), Arc::new(move || now), jiff::tz::TimeZone::UTC, || Ok(vec![]));
    s.add(&[("alpha".into(), 1.0)], &[], &[]);
    let checker = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("compat/state/check_state.py");
    let o = Command::new("python3").arg("-I").arg(checker).arg(&st).output().expect("python3 runs");
    let out = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "check_state refused the files:\n{out}");
    for f in ["plan_usage.json", "plan_usage_history.json", "token_ledger.json", "claude_bg_usage.jsonl"] {
        assert!(st.join(f).exists(), "{f} was not written");
    }
}
