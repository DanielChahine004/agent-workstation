//! Every job record says which code ran: `commit` and `dirty`, read when the command starts, and `JOB_COMMIT` / `JOB_DIRTY`
//! for the command. Runs on the Posix back-end in temporary repositories.

mod common;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let o = Command::new("git").arg("-C").arg(cwd).args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", text(&o.stderr));
    text(&o.stdout).trim().to_string()
}

struct Fx {
    state: PathBuf,
    /// Outside every repository (the crate's own target folder lies inside one).
    work: PathBuf,
    ids: Vec<String>,
    _dir: common::Tmp,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let tag = format!("{name}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst));
        let dir = common::tmp(format!("job_commit/{tag}"));
        let state = dir.join("state");
        let work = std::env::temp_dir().join(format!("job-commit-{tag}"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        Fx { state, work, ids: vec![], _dir: dir }
    }

    /// A repository with one commit of one tracked file; returns HEAD.
    fn repo(&self) -> String {
        git(&self.work, &["init", "-q", "-b", "main"]);
        std::fs::write(self.work.join("fit.py"), "1\n").unwrap();
        git(&self.work, &["add", "-A"]);
        git(&self.work, &["commit", "-qm", "one"]);
        git(&self.work, &["rev-parse", "HEAD"])
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job(self.state.parent().unwrap());
        c.args(args)
            .current_dir(&self.work)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", &self.state)
            .env("JOB_BACKEND", "posix")
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "commit-test")
            .env("TZ", "UTC");
        c
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    /// A folder holding a `git` that runs `body` and then the real git; `$3` is the subcommand (`git -C DIR sub`).
    fn shim(&self, body: &str) -> PathBuf {
        let dir = self.state.parent().unwrap().join(format!("shim-{}", SEQ.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&dir).unwrap();
        let real = Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
        let script = format!("#!/bin/sh\n{body}\nexec {} \"$@\"\n", text(&real.stdout).trim());
        job::core::exe::write_exe(&dir.join("git"), &script, 0o755).unwrap();
        dir
    }

    /// Put `dir` in front of a registered job's own PATH, which the submitting process and the runner do not have.
    fn prefix_job_path(&self, id: &str, dir: &Path) {
        let file = self.state.join("env").join(format!("{id}.json"));
        let mut env: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        env["PATH"] = Value::String(format!("{}:{}", dir.display(), env["PATH"].as_str().unwrap()));
        std::fs::write(&file, env.to_string()).unwrap();
    }

    fn start_and_wait(&self, id: &str) -> String {
        let o = self.job(&["start", id]);
        assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
        let w = self.job(&["wait", id]);
        assert!(w.status.success(), "{}{}", text(&w.stdout), text(&w.stderr));
        text(&self.job(&["logs", id]).stdout)
    }

    fn submit(&mut self, extra: &[&str], script: &str) -> (Output, String) {
        self.submit_with_git(None, extra, script)
    }

    /// As `submit`, with `shim` in front of the submitting process's PATH (and so of the job's).
    fn submit_with_git(&mut self, shim: Option<&Path>, extra: &[&str], script: &str) -> (Output, String) {
        let mut a = vec!["run", "--why", "commit test", "--step", "none", "--eta", "1m"];
        a.extend_from_slice(extra);
        a.extend_from_slice(&["--", script]);
        // a stale value from a calling job must not reach the command
        let mut c = self.cmd(&a);
        if let Some(dir) = shim {
            c.env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()));
        }
        let o = c.env("JOB_COMMIT", "stale").env("JOB_DIRTY", "stale").output().expect("run job");
        let id = text(&o.stdout).split_whitespace().next().unwrap_or("").to_string();
        assert_eq!(id.len(), 16, "{}{}", text(&o.stdout), text(&o.stderr));
        self.ids.push(id.clone());
        (o, id)
    }

    /// Run to the end; the record as `job show` prints it and the command's log.
    fn run(&mut self) -> (Value, String) {
        let (o, id) = self.submit(&["--wait"], "echo commit=${JOB_COMMIT-unset} dirty=${JOB_DIRTY-unset}");
        assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
        (self.show(&id), text(&self.job(&["logs", &id]).stdout))
    }

    fn show(&self, id: &str) -> Value {
        serde_json::from_slice(&self.job(&["show", id]).stdout).unwrap()
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        for id in &self.ids {
            let _ = self.cmd(&["stop", "--force", id]).output();
        }
        let _ = std::fs::remove_dir_all(&self.work);
    }
}

#[test]
fn the_record_and_the_command_hold_head_and_dirty_follows_tracked_files() {
    let mut fx = Fx::new("dirty");
    let head = fx.repo();
    let short = &head[..7];
    let check = |fx: &mut Fx, dirty: bool, what: &str| {
        let (s, log) = fx.run();
        assert_eq!((s["commit"].as_str(), s["dirty"].as_bool()), (Some(head.as_str()), Some(dirty)), "{what}: {s}");
        assert!(log.contains(&format!("commit={head} dirty={}\n", u8::from(dirty))), "{what}: {log}");
        let want = if dirty { format!("{short} + changes") } else { short.to_string() };
        assert_eq!(s["commit_short"].as_str(), Some(want.as_str()), "{what}: {s}");
        assert!(s.get("commit_why").is_none() && s.get("commit_submitted").is_none(), "{what}: {s}");
    };
    check(&mut fx, false, "clean");
    std::fs::write(fx.work.join("new.txt"), "x").unwrap();
    check(&mut fx, false, "an untracked file alone");
    std::fs::write(fx.work.join("fit.py"), "2\n").unwrap();
    check(&mut fx, true, "an edited tracked file");
    git(&fx.work, &["add", "fit.py"]);
    check(&mut fx, true, "a staged change");
}

#[test]
fn a_held_job_records_the_commit_it_starts_on_and_keeps_the_one_it_was_registered_at() {
    let mut fx = Fx::new("held");
    let first = fx.repo();
    let (_, id) = fx.submit(&["--hold"], "echo commit=$JOB_COMMIT dirty=$JOB_DIRTY");
    let s = fx.show(&id);
    assert_eq!((s["commit"].as_str(), s["dirty"].as_bool()), (Some(first.as_str()), Some(false)), "{s}");
    std::fs::write(fx.work.join("fit.py"), "2\n").unwrap();
    git(&fx.work, &["commit", "-qam", "two"]);
    let second = git(&fx.work, &["rev-parse", "HEAD"]);
    let o = fx.job(&["start", &id]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let w = fx.job(&["wait", &id]);
    assert!(w.status.success(), "{}{}", text(&w.stdout), text(&w.stderr));
    let s = fx.show(&id);
    assert_eq!((s["commit"].as_str(), s["commit_submitted"].as_str(), s["dirty_submitted"].as_bool()), (Some(second.as_str()), Some(first.as_str()), Some(false)), "{s}");
    assert!(text(&fx.job(&["logs", &id]).stdout).contains(&format!("commit={second} dirty=0\n")));
}

#[test]
fn outside_git_the_record_says_why_there_is_no_commit() {
    let mut fx = Fx::new("nogit");
    let (s, log) = fx.run();
    assert!(s["commit"].is_null() && s.as_object().unwrap().contains_key("commit"), "{s}");
    assert_eq!(s["commit_why"].as_str(), Some("not a git repository"), "{s}");
    assert!(s.get("dirty").is_none_or(Value::is_null), "{s}");
    assert!(log.contains("commit=unset dirty=unset\n") && !log.contains("warning:"), "{log}");
}

#[test]
fn a_git_that_fails_is_warned_about_with_its_cause() {
    let mut fx = Fx::new("unborn");
    git(&fx.work, &["init", "-q", "-b", "main"]); // no commit: HEAD names none
    let (o, id) = fx.submit(&["--wait"], "true");
    let err = text(&o.stderr);
    assert!(err.contains("warning: job: no commit recorded") && err.contains("rev-parse"), "{err}");
    let s = fx.show(&id);
    assert!(s["commit"].is_null() && s["commit_why"].as_str().is_some_and(|w| w.contains("rev-parse")), "{s}");
    assert!(text(&fx.job(&["logs", &id]).stdout).contains("### warning: job: no commit recorded"));
}

const SHOW_ENV: &str = "echo commit=${JOB_COMMIT-unset} dirty=${JOB_DIRTY-unset}";

#[test]
fn a_tree_edited_between_registration_and_start_keeps_both_dirty_values() {
    let mut fx = Fx::new("redirty");
    let head = fx.repo();
    let (_, id) = fx.submit(&["--hold"], SHOW_ENV);
    std::fs::write(fx.work.join("fit.py"), "2\n").unwrap();
    fx.start_and_wait(&id);
    let s = fx.show(&id);
    assert_eq!((s["dirty"].as_bool(), s["dirty_submitted"].as_bool(), s["commit_submitted"].as_str()), (Some(true), Some(false), Some(head.as_str())), "{s}");
}

#[test]
fn a_git_that_hangs_is_given_up_on_and_the_job_still_runs() {
    let mut fx = Fx::new("slow");
    let head = fx.repo();
    // the sleep is a child that holds git's pipes, as a slow hook does
    let shim = fx.shim("if [ \"$3\" = status ]; then sleep 120; fi");
    let t = std::time::Instant::now();
    let (o, id) = fx.submit_with_git(Some(&shim), &["--wait"], SHOW_ENV);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(t.elapsed().as_secs() < 90, "{:?}", t.elapsed());
    let s = fx.show(&id);
    assert!(s["commit"].as_str() == Some(head.as_str()) && s["dirty"].is_null(), "{s}");
    assert!(s["commit_why"].as_str().is_some_and(|w| w.contains("timed out")), "{s}");
}

#[test]
fn the_start_read_uses_the_jobs_path() {
    let mut fx = Fx::new("jobpath");
    fx.repo();
    let (_, id) = fx.submit(&["--hold"], SHOW_ENV);
    let other = "a".repeat(40);
    let shim = fx.shim(&format!("if [ \"$3\" = rev-parse ]; then echo {other}; exit 0; fi"));
    fx.prefix_job_path(&id, &shim);
    let log = fx.start_and_wait(&id);
    assert_eq!(fx.show(&id)["commit"].as_str(), Some(other.as_str()));
    assert!(log.contains(&format!("commit={other} dirty=0\n")), "{log}");
}

#[test]
fn a_failed_read_at_start_keeps_the_registered_commit_and_says_so() {
    let mut fx = Fx::new("startfail");
    let head = fx.repo();
    let (_, id) = fx.submit(&["--hold"], SHOW_ENV);
    let shim = fx.shim("echo 'fatal: boom' >&2; exit 128");
    fx.prefix_job_path(&id, &shim);
    let log = fx.start_and_wait(&id);
    let s = fx.show(&id);
    assert_eq!((s["commit"].as_str(), s["dirty"].as_bool(), s["commit_read"].as_str()), (Some(head.as_str()), Some(false), Some("registration")), "{s}");
    assert!(s["commit_why"].as_str().is_some_and(|w| w.contains("boom")), "{s}");
    assert_eq!(s["commit_short"].as_str(), Some(format!("{} (read at registration)", &head[..7]).as_str()), "{s}");
    assert!(log.contains(&format!("commit={head} dirty=0\n")) && log.contains("### warning: job: "), "{log}");
}

#[test]
fn a_dangling_git_file_is_a_failure_with_a_warning() {
    let mut fx = Fx::new("dangling");
    std::fs::write(fx.work.join(".git"), "gitdir: /nonexistent/worktree\n").unwrap();
    let (o, id) = fx.submit(&["--wait"], SHOW_ENV);
    let err = text(&o.stderr);
    // git 2.56 names the broken `.git` file, older versions the folder it points at
    let broken = |w: &str| w.contains("/nonexistent/worktree") || w.contains("gitfile does not point to a valid repository");
    assert!(err.contains("warning: job: no commit recorded") && broken(&err), "{err}");
    let s = fx.show(&id);
    assert!(s["commit"].is_null() && s["commit_why"].as_str().is_some_and(broken), "{s}");
}

#[test]
fn a_known_commit_is_kept_when_status_fails() {
    let mut fx = Fx::new("bare");
    let head = fx.repo();
    git(&fx.work, &["config", "core.bare", "true"]); // HEAD reads, `status` has no work tree
    let (s, log) = fx.run();
    assert!(s["commit"].as_str() == Some(head.as_str()) && s["dirty"].is_null(), "{s}");
    assert!(s["commit_why"].as_str().is_some_and(|w| w.contains("work tree")), "{s}");
    assert!(log.contains(&format!("commit={head} dirty=unset\n")), "{log}");
}

#[test]
fn a_status_that_complains_is_not_read_as_clean() {
    let mut fx = Fx::new("complain");
    fx.repo();
    let shim = fx.shim("if [ \"$3\" = status ]; then echo \"warning: could not open 'x': Permission denied\" >&2; exit 0; fi");
    let (o, id) = fx.submit_with_git(Some(&shim), &["--wait"], SHOW_ENV);
    assert!(text(&o.stderr).contains("Permission denied"), "{}", text(&o.stderr));
    let s = fx.show(&id);
    assert!(s["dirty"].is_null() && s["commit_why"].as_str().is_some_and(|w| w.contains("Permission denied")), "{s}");
}
