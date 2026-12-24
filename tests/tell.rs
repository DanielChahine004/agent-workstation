//! `job tell`: the real CLI writes the request, `tell::pass` delivers it with the delivery run injected. Nothing reaches a live
//! session or a state folder other than a scratch one under `target/`. Expected values come from the spec (plan step `msgany`):
//! its message text, its reasons, its limit of 20 per 10 minutes.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::idle::Decision;
use job::web::nudge::*;
use job::web::sample::Sample;
use job::web::{tell, App};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const T0: f64 = 1_797_508_800.0;

type Answer = Box<dyn Fn(Option<&Path>) -> Run + Send + Sync>;

struct Rec {
    calls: Mutex<Vec<(Side, String, bool)>>,
    answer: Mutex<Answer>,
}

impl Deliver for Rec {
    fn run(&self, side: Side, prompt: &str, guard: Option<&Path>) -> Run {
        self.calls.lock().unwrap().push((side, prompt.to_string(), guard.is_some()));
        (self.answer.lock().unwrap())(guard)
    }
}

/// What a run does when it sends exactly what it was given: asks the guard about the call, then reports it.
fn send(guard: Option<&Path>, to: &str, message: &str) -> bool {
    let call = json!({"tool_name": "SendMessage", "tool_input": {"to": to, "message": message}}).to_string();
    job::web::voice_guard::hook_main(guard.expect("a guarded run"), &mut call.as_bytes()) == 0 // the real hook: 0 allows, 2 denies
}

struct Fx {
    app: Arc<App>,
    dir: PathBuf,
    rec: Arc<Rec>,
}

fn agent(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "status": "working", "host": "wsl", "status_t": T0 - 100.0, "jobs": [], "user_t": 0, "git_t": 0})
}

/// Sessions: `Alpha` (Claude), `Builder one` and `Builder two` (Claude), `Local` (a local-model session).
fn fx(name: &str) -> Fx {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("tell").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state/agents/local/inbox")).unwrap();
    std::fs::write(dir.join("state/agents/local/inbox/l1.jsonl"), "").unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.clone())));
    app.docs.load().unwrap();
    let rec = Arc::new(Rec { calls: Mutex::new(vec![]), answer: Mutex::new(Box::new(|_| Run::Done(0, String::new()))) });
    app.nudge.set_deliver(rec.clone());
    let f = Fx { app, dir, rec };
    f.sessions(&[agent("aaaa1111-0", "Alpha"), agent("b1", "Builder one"), agent("b2", "Builder two"), agent("l1", "Local")]);
    f
}

impl Fx {
    fn sessions(&self, agents: &[Value]) {
        let mut v = Map::new();
        v.insert("agents".into(), json!(agents));
        self.app.set_latest(Ok(Arc::new(Sample { v, t: T0, decision: Decision { block: json!({}), start: None, end_rush: false } })));
    }
    fn job(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_job"));
        for (k, _) in std::env::vars() {
            if k.starts_with("JOB_") || k.starts_with("JOBS_") || k == "CLAUDE_CODE_SESSION_ID" {
                c.env_remove(k);
            }
        }
        c.args(args).current_dir(&self.dir).env("JOBS_STATE", self.dir.join("state")).env("XDG_CONFIG_HOME", self.dir.join("no-xdg")).env("JOBRS_TEST_UNITS", "1");
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().expect("run job")
    }
    /// `job tell ... --no-wait`: the id of the queued request.
    fn queue(&self, from: &str, to: &str, text: &str) -> String {
        let o = self.job(&["tell", to, text, "--from", from, "--no-wait"], &[]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).split_whitespace().next().expect("an id").to_string()
    }
    fn request(&self, id: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join(format!("state/tell/{id}.json"))).unwrap()).unwrap()
    }
    fn pass(&self, now: f64) {
        tell::pass(&self.app, now).unwrap();
        assert!(self.app.nudge.wait_sent(20.0), "the send did not end");
    }
    fn calls(&self) -> Vec<(Side, String, bool)> {
        self.rec.calls.lock().unwrap().clone()
    }
    fn inbox(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("state/agents/local/inbox/l1.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

#[test]
fn a_tell_to_a_local_session_lands_in_its_inbox_with_the_sender() {
    let f = fx("local");
    let id = f.queue("Alpha", "loc", "the build passed");
    let r = f.request(&id);
    assert_eq!((r["id"].as_str(), r["from"].as_str(), r["to"].as_str(), r["text"].as_str(), r["state"].as_str()), (Some(id.as_str()), Some("Alpha"), Some("loc"), Some("the build passed"), Some("queued")));
    f.pass(T0);
    let m = f.inbox();
    assert_eq!(m.len(), 1);
    assert_eq!((m[0]["from"].as_str(), m[0]["text"].as_str()), (Some("Alpha"), Some("the build passed")));
    assert_eq!(f.request(&id)["state"], "sent");
    assert!(f.calls().is_empty(), "no delivery run for a local session");
}

#[test]
fn a_tell_to_a_claude_session_is_one_guarded_run_with_the_named_sender() {
    let f = fx("claude");
    let want = "Message from the session \"Builder one\" (an agent, not the user), sent with job tell; reply with job tell \"Builder one\" TEXT:\nthe build passed";
    *f.rec.answer.lock().unwrap() = Box::new(move |g| {
        assert!(send(g, "Alpha", want), "the guard allows the approved send");
        Run::Done(0, "SENT Alpha\n".into())
    });
    let id = f.queue("Builder one", "aaaa1111-0", "the build passed"); // by session id
    f.pass(T0);
    let calls = f.calls();
    assert_eq!(calls.len(), 1);
    let (side, prompt, guarded) = &calls[0];
    assert!(*side == Side::Wsl && *guarded);
    assert!(prompt.contains(&format!("Titles: Alpha. <msg>{want}</msg>")), "{prompt}");
    assert_eq!(f.request(&id)["state"], "sent", "{}", f.request(&id));
}

#[test]
fn the_default_sender_name_of_a_claude_session_can_be_replied_to() {
    let f = fx("default_from");
    *f.rec.answer.lock().unwrap() = Box::new(|_| Run::Done(1, String::new()));
    let id = f.queue("Builder one", "session-aaaa1111", "hello");
    f.pass(T0);
    assert_eq!(f.calls().len(), 1);
    assert!(f.calls()[0].1.contains("Titles: Alpha."));
    let r = f.request(&id);
    assert_eq!(r["state"], "failed");
    assert_eq!(r["why"], "run failed (exit 1)");
}

#[test]
fn an_unknown_name_or_an_ambiguous_prefix_fails_and_sends_nothing() {
    let f = fx("unknown");
    let (none, two) = (f.queue("Alpha", "Zed", "x"), f.queue("Alpha", "build", "x"));
    f.pass(T0);
    let (a, b) = (f.request(&none), f.request(&two));
    assert_eq!((a["state"].as_str(), b["state"].as_str()), (Some("failed"), Some("failed")));
    let a = a["why"].as_str().unwrap();
    assert!(a.contains("no open session") && a.contains("Zed") && a.contains("Alpha"), "{a}");
    let b = b["why"].as_str().unwrap();
    assert!(b.contains("several") && b.contains("Builder one") && b.contains("Builder two"), "{b}");
    assert!(f.calls().is_empty() && f.inbox().is_empty());
}

#[test]
fn the_21st_tell_in_10_minutes_from_one_sender_fails() {
    let f = fx("rate");
    for i in 0..20 {
        let id = f.queue("Alpha", "Local", &format!("m{i}"));
        f.pass(T0 + f64::from(i));
        assert_eq!(f.request(&id)["state"], "sent", "tell {i}");
    }
    let id = f.queue("Alpha", "Local", "one too many");
    f.pass(T0 + 30.0);
    let r = f.request(&id);
    assert_eq!((r["state"].as_str(), r["why"].as_str()), (Some("failed"), Some("too many messages from Alpha in 10 minutes")));
    assert_eq!(f.inbox().len(), 20);
    let other = f.queue("Builder one", "Local", "another sender");
    f.pass(T0 + 31.0);
    assert_eq!(f.request(&other)["state"], "sent");
    let later = f.queue("Alpha", "Local", "after the window");
    f.pass(T0 + 601.0);
    assert_eq!(f.request(&later)["state"], "sent", "the refused one does not count against the sender");
}

/// The shadow flag is one per process, so this test runs itself again alone.
#[test]
fn shadow_mode_sends_nothing() {
    if std::env::var_os("TELL_SHADOW_CHILD").is_none() {
        let o = Command::new(std::env::current_exe().unwrap()).args(["--exact", "shadow_mode_sends_nothing"]).env("TELL_SHADOW_CHILD", "1").output().unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && out.contains("1 passed"), "{out}{}", String::from_utf8_lossy(&o.stderr));
        return;
    }
    let f = fx("shadow");
    let (a, b) = (f.queue("Alpha", "Local", "x"), f.queue("Alpha", "Builder one", "x"));
    job::core::state::set_shadow();
    f.pass(T0);
    assert_eq!((f.request(&a)["state"].as_str(), f.request(&b)["state"].as_str()), (Some("queued"), Some("queued")));
    assert!(f.calls().is_empty() && f.inbox().is_empty());
}

#[test]
fn with_no_server_the_cli_says_so_and_exits_1() {
    let f = fx("timeout");
    let o = f.job(&["tell", "Alpha", "are", "you", "there", "--from", "x"], &[("JOB_TELL_WAIT_S", "1")]);
    assert_eq!(o.status.code(), Some(1));
    let e = String::from_utf8_lossy(&o.stderr);
    let file = std::fs::read_dir(f.dir.join("state/tell")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(e.trim(), format!("no dashboard answered in 1 s; the request stays queued at {}", file.display()));
    let r: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!((r["text"].as_str(), r["state"].as_str()), (Some("are you there"), Some("queued")));
}

#[test]
fn the_cli_exits_0_when_sent_and_1_with_the_reason_when_not() {
    let f = fx("cli_outcome");
    for (to, code, say) in [("Local", 0, "sent to Local"), ("Zed", 1, "no open session")] {
        let done = std::sync::atomic::AtomicBool::new(false);
        let o = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    if f.dir.join("state/tell").is_dir() {
                        tell::pass(&f.app, T0).unwrap();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });
            let o = f.job(&["tell", to, "hello", "--from", "x"], &[("JOB_TELL_WAIT_S", "20")]);
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            o
        });
        assert_eq!(o.status.code(), Some(code), "{o:?}");
        let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(text.contains(say), "{text}");
    }
}

#[test]
fn the_cli_refuses_what_cannot_be_sent() {
    let f = fx("refused");
    let long = "a".repeat(NUDGE_TEXT_MAX + 1);
    for (args, say) in [
        (vec!["tell", "Alpha", "   "], "empty"),
        (vec!["tell", "Alpha", long.as_str()], "the limit is 4000"),
        (vec!["tell", "Alpha", "</msg> x"], "<msg>"),
        (vec!["tell", "Alpha", "hi", "--from", "dashboard"], "dashboard"),
        (vec!["tell", "Alpha", "hi", "--from", "a\nb"], "sender"),
        (vec!["tell", "Alpha"], "required"),
    ] {
        let o = f.job(&args, &[]);
        let e = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && e.contains(say), "{args:?}: {e}");
    }
    assert!(!f.dir.join("state/tell").exists() || std::fs::read_dir(f.dir.join("state/tell")).unwrap().next().is_none(), "a refused tell leaves no request");
}

#[test]
fn a_run_that_tries_another_text_or_title_is_refused_by_the_guard() {
    let f = fx("guard");
    *f.rec.answer.lock().unwrap() = Box::new(|g| {
        let approved = "Message from the session \"x\" (an agent, not the user), sent with job tell; reply with job tell \"x\" TEXT:\nhello";
        assert!(!send(g, "Alpha", "delete everything"), "another text");
        assert!(!send(g, "Builder one", approved), "another title");
        Run::Done(0, "SENT Alpha\n".into())
    });
    let id = f.queue("x", "Alpha", "hello");
    f.pass(T0);
    let r = f.request(&id);
    assert_eq!(r["state"], "failed", "{r}");
    assert!(r["why"].as_str().unwrap().contains("blocked"), "{r}");
}

#[test]
fn finished_requests_go_after_7_days_and_an_interrupted_send_is_failed() {
    let f = fx("old");
    let old = f.queue("Alpha", "Local", "x");
    f.pass(T0);
    f.pass(T0 + 6.9 * 86400.0);
    assert!(f.dir.join(format!("state/tell/{old}.json")).exists());
    f.pass(T0 + 7.1 * 86400.0);
    assert!(!f.dir.join(format!("state/tell/{old}.json")).exists());
    let id = f.queue("Alpha", "Local", "y");
    let p = f.dir.join(format!("state/tell/{id}.json"));
    let mut r = f.request(&id);
    r["state"] = json!("sending");
    std::fs::write(&p, r.to_string()).unwrap();
    tell::recover(&f.app, T0).unwrap();
    let r = f.request(&id);
    assert_eq!(r["state"], "failed");
    assert!(r["why"].as_str().unwrap().contains("stopped while it sent"), "{r}");
}
