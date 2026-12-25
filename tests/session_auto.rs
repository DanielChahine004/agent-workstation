//! A helper session a session asks for (`job session propose`) starts by itself (the user, 25 Dec 2026): the config key
//! `session_needs_go` (default false). The dashboard server starts it; the Go card stays for one that could not start.
//! No test starts a real session: the launcher is a recorder.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::gocard::{shown_hash, Hooks, SgError, Store};
use job::web::agents_api::auto_sessions;
use job::web::App;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct Fx {
    app: Arc<App>,
    dir: PathBuf,
    launched: Arc<Mutex<Vec<Value>>>,
}

/// `extra` is added to the config file; `fail` is the launcher's error, if it is to fail.
fn fx(name: &str, extra: &str, fail: Option<&'static str>) -> Fx {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("session_auto").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n{extra}", dir.display());
    std::fs::write(dir.join("config.toml"), &toml).unwrap();
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let mut app = App::new(Ctx::with_config(cfg, dir.clone()));
    let launched: Arc<Mutex<Vec<Value>>> = Arc::default();
    let l = Arc::clone(&launched);
    app.go_hooks = Hooks {
        launch: Box::new(move |r| {
            l.lock().unwrap().push(r.clone());
            match fail {
                Some(m) => Err(SgError { code: 500, msg: m.into() }),
                None => Ok(json!({})),
            }
        }),
        watch: Box::new(|_| {}),
    };
    Fx { app: Arc::new(app), dir, launched }
}

impl Fx {
    /// `job session propose`, as a session runs it; its output.
    fn propose(&self) -> String {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_job"))
            .args(["session", "propose", "--title", "Helper", "--place", "wsl", "--model", "claude-opus-5-5", "--why", "a side task", "--prompt", "do it", "--dir"])
            .arg(&self.dir)
            .env_clear()
            .env("HOME", &self.dir)
            .env("JOB_CONFIG", self.dir.join("config.toml"))
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }
    fn record(&self) -> Value {
        let recs = Store { paths: &self.app.go_paths }.records(job::core::when::now()).unwrap();
        assert_eq!(recs.len(), 1, "{recs:?}");
        recs[0].clone()
    }
}

#[test]
fn a_proposed_session_starts_by_itself_once() {
    let f = fx("starts", "", None);
    let said = f.propose();
    assert!(said.contains("starts by itself"), "{said}");
    auto_sessions(&f.app).unwrap();
    auto_sessions(&f.app).unwrap();
    let launched = f.launched.lock().unwrap();
    assert_eq!(launched.len(), 1, "started once");
    assert_eq!((launched[0]["title"].clone(), launched[0]["prompt"].clone()), (json!("Helper"), json!("do it")));
    assert_eq!(f.record()["status"], json!("started"));
}

#[test]
fn with_session_needs_go_it_waits_for_go() {
    let f = fx("needs_go", "session_needs_go = true\n", None);
    let said = f.propose();
    assert!(said.contains("the user starts it with Go on the dashboard"), "{said}");
    auto_sessions(&f.app).unwrap();
    assert!(f.launched.lock().unwrap().is_empty());
    let r = f.record();
    assert_eq!(r["status"], json!("ready"));
    let done = Store { paths: &f.app.go_paths }.go(r["id"].as_str().unwrap(), &shown_hash(&r).unwrap(), &f.app.go_hooks, &job::core::when::now).unwrap();
    assert_eq!(done["status"], json!("started"));
}

#[test]
fn a_record_proposed_before_this_change_still_waits_for_go() {
    let f = fx("old", "", None);
    Store { paths: &f.app.go_paths }.propose("Old", "wsl", &f.dir.display().to_string(), "claude-opus-5-5", "auto", "", "", "p", job::core::when::now()).unwrap();
    auto_sessions(&f.app).unwrap();
    assert!(f.launched.lock().unwrap().is_empty());
    assert_eq!(f.record()["status"], json!("ready"));
}

#[test]
fn one_that_cannot_start_by_itself_is_left_on_the_go_card_with_the_reason() {
    let f = fx("fails", "", Some("tmux is missing"));
    f.propose();
    auto_sessions(&f.app).unwrap();
    auto_sessions(&f.app).unwrap();
    assert_eq!(f.launched.lock().unwrap().len(), 1, "not tried again");
    let r = f.record();
    assert_eq!((r["status"].clone(), r["error"].clone()), (json!("ready"), json!("tmux is missing")));
    assert_eq!(r["why"], json!("did not start by itself: tmux is missing | a side task"), "the card shows why");
}
