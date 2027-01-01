//! End to end: real runners started by the `Posix` back-end (no systemd), the same scenarios as `systemd_e2e.rs`.
//!
//! Safety (live PC, Python's workstation runs in daily use): scratch state under the crate's target folder; job records name
//! the prefix `jobrs-test-`, so no record of Python's is ever looked at; each test stops only the jobs it made itself; no unit
//! of systemd is created, stopped or read.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))] // helpers only the Linux-gated tests use
mod common;

use job::core::config::Config;
use job::core::record::JobRecord;
use job::core::state::{all_jobs, State};
use job::core::when;
use job::run::backend::{Backend, LaunchError};
use job::run::control::{mark_lost, pause_job, reconcile, resume_job, stop_job};
use job::run::env::{ensure_pyhook, make_env};
use job::run::launch::launch;
use job::run::posix::Posix;
use job::run::systemd::Systemd;
use job::run::ptable;
use serde_json::json;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const PREFIX: &str = "jobrs-test-";
const SLICE: &str = "jobrs-test.slice";

struct Fx {
    state: State,
    be: Posix,
    ids: Vec<String>,
    dir: common::Tmp,
}

static SEQ: AtomicU32 = AtomicU32::new(0);

impl Fx {
    fn new(name: &str) -> Fx {
        Fx::capped(name, None)
    }

    /// `cap`: the jobs cap (`mem_cap`); None: the default.
    fn capped(name: &str, cap: Option<&str>) -> Fx {
        let dir = common::tmp(format!("e2e-posix/{name}"));
        let home = std::env::var("HOME").unwrap();
        let state_dir = dir.join("state");
        let cfg_file = dir.join("config.toml"); // not written: a missing file means defaults
        if let Some(c) = cap {
            // the runner is another process: it reads the cap from the config file, not from this test's environment
            std::fs::create_dir_all(&*dir).unwrap();
            std::fs::write(&cfg_file, format!("mem_cap = \"{c}\"\n")).unwrap();
        }
        let env = {
            let (s, c, h) = (state_dir.display().to_string(), cfg_file.display().to_string(), home);
            move |n: &str| match n {
                "HOME" => Some(h.clone()),
                "JOBS_STATE" => Some(s.clone()),
                "JOB_CONFIG" => Some(c.clone()),
                _ => None,
            }
        };
        let cfg = Config::parse(None, "test", &env).unwrap();
        let state = cfg.state();
        state.ensure_dirs().unwrap();
        let be = Posix::new(cfg, cfg_file, PathBuf::from(common::job_path()), PREFIX);
        Fx { state, be, ids: vec![], dir }
    }

    /// A new job record and env file, as `job run` writes them (state `starting`), not launched yet.
    fn submit(&mut self, cmd: &str, extra: serde_json::Value) -> JobRecord {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let id = when::job_id_at(when::now(), &when::local_zone(), [(std::process::id() & 0xff) as u8, n as u8]).unwrap();
        let hook = ensure_pyhook(&self.state).unwrap();
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let env = make_env(std::env::vars(), &id, "rstest", 1, &home, &hook, false);
        self.state.write_env(&id, &env).unwrap();
        let mut rec = json!({
            "id": id, "name": "rs-test", "name_set": true, "project": "rstest", "by": "Rust e2e test", "session": null,
            "why": "end-to-end test of the Rust runner", "eta": null, "cmd": cmd, "cwd": env!("CARGO_MANIFEST_DIR"),
            "gpu": false, "threads": 1, "mem_limit": "256M", "nice": 10, "after": [], "state": "starting",
            "submitted": when::now(), "log": self.state.log_path(&id).display().to_string(), "slice": SLICE, "unit_prefix": PREFIX, "backend": "posix",
        });
        for (k, v) in extra.as_object().unwrap() {
            rec[k] = v.clone();
        }
        let mut r = JobRecord::from_value(rec).unwrap();
        let g = self.state.lock_db().unwrap();
        self.state.write_job(&g, &mut r).unwrap();
        drop(g);
        self.ids.push(r.id().to_string());
        r
    }

    fn start(&mut self, cmd: &str, extra: serde_json::Value) -> String {
        let r = self.submit(cmd, extra);
        launch(&self.state, &self.be, &r).unwrap();
        r.id().to_string()
    }

    fn rec(&self, id: &str) -> JobRecord {
        self.state.read_job(id).unwrap()
    }

    fn wait(&self, id: &str, what: &str, f: impl Fn(&JobRecord) -> bool) -> JobRecord {
        let t = Instant::now();
        loop {
            let r = self.rec(id);
            if f(&r) {
                return r;
            }
            assert!(t.elapsed() < Duration::from_secs(60), "{id}: timed out waiting for {what}; record: {}", r.to_text());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn ended(&self, id: &str) -> JobRecord {
        self.wait(id, "an end state", |r| !r.is_live())
    }

    fn log(&self, id: &str) -> String {
        std::fs::read_to_string(self.state.log_path(id)).unwrap()
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        // Stop only the runners this test made.
        for id in &self.ids {
            let _ = self.be.stop(id, Duration::from_secs(1));
        }
    }
}

#[test]
fn a_job_runs_in_its_own_unit_and_ends_done() {
    let mut fx = Fx::new("done");
    let id = fx.start("echo hello-from-the-job; sleep 1; echo $JOB_ID $JOB_PROJECT $OMP_NUM_THREADS", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let cg = r.str("cgroup").unwrap();
    let pid = r.i64("unit_pid").unwrap();
    assert_eq!(cg, format!("posix:{pid}"), "the runner's pid names the job's tree");
    #[cfg(target_os = "linux")]
    assert!(!std::fs::read_to_string("/proc/self/cgroup").unwrap().is_empty(), "this process has a cgroup");
    assert!(!cg.contains("slice"), "no systemd unit: {cg}");
    assert!(r.f64("started").unwrap() > 0.0 && pid > 0);
    assert!(r.f64("mem_need").unwrap() as u64 == 256 << 20, "need is --mem: {}", r.to_text());
    assert!(fx.be.live().unwrap().contains(&id), "the pid file names a live runner");
    let r = fx.ended(&id);
    assert_eq!((r.state(), r.i64("exit")), ("done", Some(0)), "{}", r.to_text());
    assert!(r.f64("cpu_sec").is_some() && r.f64("mem_peak").unwrap() > 0.0, "{}", r.to_text());
    assert!(r.get("note").unwrap().is_null());
    let log = fx.log(&id);
    assert!(log.starts_with(&format!("### job {id} [rstest] by Rust e2e test -- end-to-end test of the Rust runner\n### ")), "{log}");
    assert!(log.contains("  cwd=") && log.contains("  threads=1\n### $ echo hello-from-the-job"), "{log}");
    assert!(log.contains("hello-from-the-job\n"), "{log}");
    assert!(log.contains(&format!("{id} rstest 1\n")), "env of the job: {log}");
    assert!(log.trim_end().rsplit('\n').next().unwrap().contains(" done (exit 0) after "), "{log}");
    assert!(!fx.state.env_path(&id).exists(), "env file removed at the end");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!fx.be.live().unwrap().contains(&id), "the runner is gone after the end");
}

#[test]
fn a_failing_command_records_exit_and_reason() {
    let mut fx = Fx::new("failed");
    let id = fx.start("echo error: boom-line >&2; exit 3", json!({}));
    let r = fx.ended(&id);
    assert_eq!((r.state(), r.i64("exit")), ("failed", Some(3)), "{}", r.to_text());
    assert_eq!(r.str("reason"), Some("error: boom-line"), "{}", r.to_text());
    assert!(r.get("hint").unwrap().is_null());
    assert!(fx.log(&id).contains(" failed (exit 3) after "));
}

#[test]
fn after_waits_for_a_dependency_and_skips_after_a_failure() {
    let mut fx = Fx::new("after");
    let a = fx.start("sleep 2; echo A", json!({}));
    let b = fx.start("echo B", json!({"after": [a.clone()]}));
    let w = fx.wait(&b, "waiting", |r| r.state() == "waiting");
    assert!(w.str("cgroup").is_some());
    let rb = fx.ended(&b);
    let ra = fx.rec(&a);
    assert_eq!((ra.state(), rb.state()), ("done", "done"), "{}", rb.to_text());
    assert!(rb.f64("started").unwrap() >= ra.f64("ended").unwrap(), "B starts after A ends");
    // a dependency that failed: skipped
    let f = fx.start("exit 1", json!({}));
    fx.ended(&f);
    let c = fx.start("echo never", json!({"after": [f.clone()]}));
    let rc = fx.ended(&c);
    assert_eq!(rc.state(), "skipped", "{}", rc.to_text());
    assert_eq!(rc.str("note"), Some(format!("skipped: {f} failed").as_str()));
    assert!(fx.log(&c).contains(&format!(" skipped: {f} failed\n")));
    assert!(!fx.log(&c).contains("never"));
}

#[test]
fn stop_ends_the_command_and_records_stopped() {
    let mut fx = Fx::new("stop");
    let id = fx.start("echo started; sleep 300", json!({}));
    fx.wait(&id, "running", |r| r.state() == "running");
    let r = stop_job(&fx.state, &fx.be, &id, Some("test-session")).unwrap();
    assert_eq!(r.state(), "stopped", "{}", r.to_text());
    assert_eq!(r.str("note"), Some("stopped from test-session"));
    assert_eq!(r.i64("exit"), Some(-15), "SIGTERM reached the command: {}", r.to_text());
    assert!(fx.log(&id).contains(" stopped (exit -15) after "));
    assert!(!fx.be.live().unwrap().contains(&id));
}

#[test]
fn stop_while_waiting_for_a_dependency() {
    let mut fx = Fx::new("stop_waiting");
    let a = fx.start("sleep 300", json!({}));
    let b = fx.start("echo B", json!({"after": [a.clone()]}));
    fx.wait(&b, "waiting", |r| r.state() == "waiting");
    let rb = stop_job(&fx.state, &fx.be, &b, None).unwrap();
    assert_eq!(rb.state(), "stopped", "{}", rb.to_text());
    assert_eq!(rb.str("note"), Some(format!("stopped while waiting for {a}").as_str()));
    stop_job(&fx.state, &fx.be, &a, None).unwrap();
}

// The record says `running` before the command exists (the runner still reads the commit), so a pause can come first: the
// command must then start paused. A slow `git` on the job's PATH holds that window open. macOS CI, 26 Dec 2026.
#[test]
fn a_pause_that_comes_before_the_command_exists_still_stops_it() {
    let mut fx = Fx::new("pause_early");
    let r = fx.submit("sleep 300", json!({}));
    let shim = fx.dir.join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    job::core::exe::write_exe(&shim.join("git"), "#!/bin/sh\nsleep 2\nexit 1\n", 0o755).unwrap();
    let hook = ensure_pyhook(&fx.state).unwrap();
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap());
    let env = make_env(std::env::vars().filter(|(k, _)| k != "PATH").chain([("PATH".to_string(), path)]), r.id(), "rstest", 1, &home, &hook, false);
    fx.state.write_env(r.id(), &env).unwrap();
    launch(&fx.state, &fx.be, &r).unwrap();
    let id = r.id().to_string();
    let rec = fx.wait(&id, "running", |r| r.state() == "running");
    let runner: i32 = rec.str("cgroup").unwrap().strip_prefix("posix:").unwrap().parse().unwrap();
    let (ok, msg) = pause_job(&fx.state, &fx.be, &id, None).unwrap();
    assert!(ok, "{msg}");
    assert!(!fx.rec(&id).contains("commit_why"), "the pause came after the commit read: the window this test is for was missed");
    fx.wait(&id, "the commit read", |r| r.contains("commit_why"));
    // the command is now started: it and everything below the runner must be stopped, and stay so
    let stopped = || {
        let all = ptable::snapshot().unwrap();
        let below = ptable::descendants(&all, runner);
        !below.is_empty() && below.iter().all(|pid| all.iter().find(|p| p.pid == *pid).unwrap().state == 'T')
    };
    let t = Instant::now();
    while !stopped() {
        assert!(t.elapsed() < Duration::from_secs(10), "the command runs although the job is paused");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fx.rec(&id).state(), "paused");
    stop_job(&fx.state, &fx.be, &id, None).unwrap();
    fx.ended(&id);
}

#[test]
fn pause_freezes_the_unit_and_resume_thaws_it() {
    let mut fx = Fx::new("pause");
    let id = fx.start("sleep 300", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let runner: i32 = r.str("cgroup").unwrap().strip_prefix("posix:").unwrap().parse().unwrap();
    // frozen: every process below the runner is in state T (stopped); the runner itself keeps running
    let frozen = || {
        let all = ptable::snapshot().unwrap();
        let below = ptable::descendants(&all, runner);
        let me = all.iter().find(|p| p.pid == runner).unwrap();
        !below.is_empty() && below.iter().all(|pid| all.iter().find(|p| p.pid == *pid).unwrap().state == 'T') && me.state != 'T'
    };
    let (ok, msg) = pause_job(&fx.state, &fx.be, &id, None).unwrap();
    assert!(ok, "{msg}");
    assert_eq!(msg, format!("{id} paused (CPU released, memory kept; `job resume {id}` continues it)"));
    let p = fx.rec(&id);
    assert_eq!((p.state(), p.str("paused_from")), ("paused", Some("running")));
    let t = Instant::now();
    while !frozen() {
        assert!(t.elapsed() < Duration::from_secs(10), "the tree never stopped");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(pause_job(&fx.state, &fx.be, &id, None).unwrap(), (true, format!("{id} already paused")));
    let (ok, msg) = resume_job(&fx.state, &fx.be, &id).unwrap();
    assert!((ok, msg.as_str()) == (true, format!("{id} resumed").as_str()), "{msg}");
    let r = fx.rec(&id);
    assert_eq!(r.state(), "running");
    assert!(r.contains("paused_sec") && !r.contains("paused_from") && !r.contains("paused_at"), "{}", r.to_text());
    assert!(!frozen());
    assert_eq!(resume_job(&fx.state, &fx.be, &id).unwrap(), (false, format!("{id} is running, not paused")));
    // stopping a paused job thaws it first
    pause_job(&fx.state, &fx.be, &id, None).unwrap();
    let r = stop_job(&fx.state, &fx.be, &id, None).unwrap();
    assert_eq!(r.state(), "stopped", "{}", r.to_text());
}

#[test]
fn a_memory_kill_is_recorded_with_its_limit_and_hint() {
    let mut fx = Fx::new("oom");
    // 400 MB of touched pages against a 256M cap; held until stopped, because the Posix runner reads memory once a second
    let id = fx.start("python3 -c \"import time; b = b'x' * (400 * 1024 * 1024); print(len(b)); time.sleep(60)\"", json!({"check": true}));
    let r = fx.ended(&id);
    assert_eq!(r.state(), "failed", "{}", r.to_text());
    let note = r.str("note").unwrap();
    assert!(note.starts_with("killed: out of memory: the runner stopped the job"), "{note}");
    assert!(note.contains("(limit: --mem 256M); peak ") && note.contains("rerun with --mem "), "{note}");
    assert!(r.str("reason").unwrap().starts_with("killed: out of memory"), "{}", r.to_text());
    assert!(r.str("hint").unwrap().contains("used more RAM than the machine allows"), "{}", r.to_text());
    assert!(r.f64("mem_peak").is_some());
}

#[test]
fn a_memory_kill_at_the_jobs_cap_advises_no_size() {
    let mut fx = Fx::capped("oomcap", Some("256M"));
    // 400 MB of touched pages against a 256M cap; held until stopped, because the Posix runner reads memory once a second
    let id = fx.start("python3 -c \"import time; b = b'x' * (400 * 1024 * 1024); print(len(b)); time.sleep(60)\"", json!({"check": true}));
    let r = fx.ended(&id);
    assert_eq!(r.state(), "failed", "{}", r.to_text());
    let note = r.str("note").unwrap();
    assert!(note.starts_with("killed: out of memory: the runner stopped the job"), "{note}");
    assert!(note.contains("the limit is the machine's cap of 0.2 GB") && !note.contains("rerun with"), "{note}");
    assert!(r.str("reason").unwrap().starts_with("killed: out of memory"), "{}", r.to_text());
    assert!(r.str("hint").unwrap().contains("used more RAM than the machine allows"), "{}", r.to_text());
    assert!(r.f64("mem_peak").is_some());
}

#[test]
fn a_refused_start_marks_the_record_failed_and_removes_the_env() {
    let mut fx = Fx::new("refused");
    let r = fx.submit("echo x", json!({"nice": 99})); // nice 99 is out of range: the back-end refuses
    let e = launch(&fx.state, &fx.be, &r).unwrap_err();
    assert!(matches!(e, LaunchError::Start(_)), "{e}");
    assert!(e.to_string().starts_with("nice 99 is out of range"), "{e}");
    let r = fx.rec(r.id());
    assert_eq!(r.state(), "failed");
    assert!(r.str("note").unwrap().starts_with("nice 99 is out of range"));
    assert!(!fx.state.env_path(r.id()).exists());
}

#[test]
fn reconcile_marks_a_live_job_without_a_unit_as_lost() {
    let mut fx = Fx::new("reconcile");
    let r = fx.submit("echo x", json!({"state": "running", "submitted": when::now() - 100.0}));
    let id = r.id().to_string();
    let mut jobs = all_jobs(&fx.state).unwrap().jobs;
    reconcile(&fx.state, &fx.be, &mut jobs).unwrap();
    let r = fx.rec(&id);
    assert_eq!(r.state(), "lost", "{}", r.to_text());
    assert!(jobs.iter().find(|j| j.id() == id).unwrap().state() == "lost", "the list is updated too");
    // a fresh live record (inside the 15 s settle time) is left alone
    let n = fx.submit("echo x", json!({"state": "running"}));
    let mut jobs = all_jobs(&fx.state).unwrap().jobs;
    reconcile(&fx.state, &fx.be, &mut jobs).unwrap();
    assert_eq!(fx.rec(n.id()).state(), "running");
    // marking an ended job again changes nothing
    let again = mark_lost(&fx.state, &id, Some("x"), None, false).unwrap();
    assert_eq!(again.state(), "lost");
}

#[test]
fn a_missing_working_directory_is_a_refused_start() {
    let mut fx = Fx::new("no_cwd");
    let r = fx.submit("echo x", json!({"cwd": "/nonexistent-dir-for-the-test"}));
    let e = launch(&fx.state, &fx.be, &r).unwrap_err();
    assert!(matches!(e, LaunchError::Start(_)), "{e}");
    assert!(e.to_string().contains("/nonexistent-dir-for-the-test does not exist"), "{e}");
    let r = fx.rec(r.id());
    assert_eq!(r.state(), "failed", "{}", r.to_text());
    assert!(!fx.state.env_path(r.id()).exists(), "env file removed");
}

#[test]
fn a_runner_that_ends_at_once_is_an_error_and_the_record_does_not_stay_live() {
    let mut fx = Fx::new("not_taken");
    // the stand-in `ends _exec ID` exits at once, so no runner ever takes over the record
    let dir = &fx.dir;
    job::core::exe::write_exe(&dir.join("ends"), "#!/bin/sh\nexit 0\n", 0o755).unwrap();
    let cfg = Config::parse(None, "t", &|n| match n {
        "HOME" => Some(std::env::var("HOME").unwrap()),
        "JOBS_STATE" => Some(dir.join("state").display().to_string()),
        _ => None,
    })
    .unwrap();
    let dud = Posix::new(cfg, dir.join("config.toml"), dir.join("ends"), PREFIX);
    let r = fx.submit("echo x", json!({}));
    let e = launch(&fx.state, &dud, &r).unwrap_err();
    let r = fx.rec(r.id());
    assert!(matches!(e, LaunchError::Start(_) | LaunchError::NotTaken(_)), "{e}");
    assert!(!r.is_live(), "{}", r.to_text());
    assert!(!fx.state.env_path(r.id()).exists(), "env file removed");
}

#[test]
fn readings_of_a_running_job_and_of_the_jobs_slice() {
    let mut fx = Fx::new("readings");
    // holds 60 MB of touched pages until stopped, and says so once they are all touched: the readings are then of memory that
    // no longer grows between the process table and the per-process files
    let id = fx.start("python3 -c \"import time; b = b'x' * (60 * 1024 * 1024); print('touched', flush=True); time.sleep(300)\"", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    fx.wait(&id, "the 60 MB", |_| fx.log(&id).lines().any(|l| l == "touched"));
    let t = Instant::now();
    let s = loop {
        let s = fx.be.stats(&r).expect("a running job's cgroup has readings");
        if s.held.unwrap_or(0) >= 55 << 20 {
            break s;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "the job never held 60 MB: {s:?}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(s.cpu_usec > 0 && s.mem.unwrap() >= s.held.unwrap() && s.mem_peak.unwrap() >= s.mem.unwrap());
    assert!(s.pids.unwrap() >= 2, "runner and command: {s:?}");
    // macOS keeps no I/O counters per process
    assert!(s.runnable.is_some() && (!cfg!(target_os = "linux") || s.io.is_some()), "{s:?}");
    assert!(s.held.unwrap() < 256 << 20);
    let cg = r.str("cgroup").unwrap();
    assert!(fx.be.cgroup_held(cg).unwrap() >= 55 << 20);
    // no slice: the cap is the configured one (75 % of RAM)
    let cap = fx.be.jobs_cap().unwrap();
    assert_eq!(cap, Config::parse(None, "t", &|n| (n == "HOME").then(|| std::env::var("HOME").unwrap())).unwrap().mem_cap().unwrap());
    let t = Instant::now();
    while fx.be.jobs_held().unwrap() < 55 << 20 {
        assert!(t.elapsed() < Duration::from_secs(8), "the slice never showed the job's 60 MB: {}", fx.be.jobs_held().unwrap());
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(fx.be.oom_killed(&r).is_none(), "no memory kill");
    let r = stop_job(&fx.state, &fx.be, &id, None).unwrap();
    assert_eq!(r.state(), "stopped");
    assert!(fx.be.stats(&r).is_none(), "no readings after the runner ends");
}

// Linux only: the runner is a child subreaper (macOS has none)
#[cfg(target_os = "linux")]
#[test]
fn processes_the_command_orphans_stay_in_the_tree_and_die_with_the_job() {
    let mut fx = Fx::new("orphans");
    let pidfile = fx.dir.join("orphan.pid");
    // setsid: the orphan leaves the command's process group, so only the runner's cleanup can end it
    let cmd = format!("(setsid sleep 300 & echo $! > {}); echo made; sleep 1; echo end", pidfile.display());
    let id = fx.start(&cmd, json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let t = Instant::now();
    while !pidfile.exists() || std::fs::read_to_string(&pidfile).unwrap().trim().is_empty() {
        assert!(t.elapsed() < Duration::from_secs(10), "no orphan pid");
        std::thread::sleep(Duration::from_millis(50));
    }
    let orphan: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
    let runner: i32 = r.str("cgroup").unwrap().strip_prefix("posix:").unwrap().parse().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let all = ptable::snapshot().unwrap();
    assert!(ptable::descendants(&all, runner).contains(&orphan), "the orphan is below the runner (subreaper): {all:?}");
    let r = fx.ended(&id);
    assert_eq!(r.state(), "done", "{}", r.to_text());
    assert!(ptable::snapshot().unwrap().iter().all(|p| p.pid != orphan), "the orphan of the command ended with the job");
}

#[test]
fn a_hung_command_is_killed_after_the_grace() {
    let mut fx = Fx::new("kill_tree");
    let id = fx.start("trap '' TERM; sleep 300", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let runner: i32 = r.str("cgroup").unwrap().strip_prefix("posix:").unwrap().parse().unwrap();
    // The runner escalates to SIGKILL 20 s after SIGTERM; this back-end waits for that, so use a shorter grace to see the
    // second line of defence: the whole tree is killed when the runner does not end in time.
    let t = Instant::now();
    fx.be.stop(&id, Duration::from_secs(0)).unwrap();
    assert!(t.elapsed() < Duration::from_secs(40), "{:?}", t.elapsed());
    let all = ptable::snapshot().unwrap();
    assert!(all.iter().all(|p| p.pid != runner || ptable::is_zombie(p)), "runner gone");
    assert!(!fx.be.live().unwrap().contains(&id));
}

#[test]
fn a_process_below_the_runner_finds_its_job_and_one_outside_finds_none() {
    let mut fx = Fx::new("own");
    let id = fx.start("sleep 300", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let runner: i32 = r.str("cgroup").unwrap().strip_prefix("posix:").unwrap().parse().unwrap();
    // the record says "running" before the command is spawned, and the runner's own `git` (the commit read) is below it until
    // then: wait for the command itself and check the table it was seen in
    let seen = std::cell::OnceCell::new();
    wait_for("the command `sleep` below the runner", 60, || {
        let all = ptable::snapshot().unwrap();
        let below = ptable::descendants(&all, runner);
        let up = below.iter().any(|p| ptable::name(*p).unwrap().as_deref() == Some("sleep"));
        if up {
            seen.set((all, below)).unwrap();
        }
        up
    });
    let (all, below) = seen.into_inner().unwrap();
    for pid in &below {
        assert_eq!(ptable::runner_of(&all, *pid).unwrap(), Some((runner, id.clone())), "pid {pid}");
    }
    assert_eq!(ptable::runner_of(&all, runner).unwrap(), Some((runner, id.clone())), "the runner is its own job");
    assert_eq!(ptable::runner_of(&all, 1).unwrap(), None, "init is below no runner");
}

// ---- stage 6a fix round: one test per review finding ----

fn runner_of_job(r: &JobRecord) -> i32 {
    r.str("cgroup").unwrap().strip_prefix("posix:").unwrap().parse().unwrap()
}

fn kill9(pid: i32) {
    assert!(Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap().success());
}

/// A process that runs (a zombie, ended and not yet collected, does not).
fn runs(pid: i32) -> bool {
    ptable::snapshot().unwrap().iter().any(|p| p.pid == pid && !ptable::is_zombie(p))
}

fn wait_for(what: &str, secs: u64, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn finding_1_the_two_back_ends_never_claim_each_others_records() {
    let fx = Fx::new("owns");
    let sys = Systemd::new(Config::parse(None, "t", &|n| (n == "HOME").then(|| std::env::var("HOME").unwrap())).unwrap(), PathBuf::from("/x/config.toml"), PathBuf::from("/x/job"), PREFIX, SLICE);
    let posix_rec = JobRecord::parse(&format!(r#"{{"id":"0101-000000-0001","state":"running","unit_prefix":"{PREFIX}","backend":"posix"}}"#)).unwrap();
    let systemd_rec = JobRecord::parse(&format!(r#"{{"id":"0101-000000-0002","state":"running","unit_prefix":"{PREFIX}"}}"#)).unwrap();
    assert!(fx.be.owns(&posix_rec) && !sys.owns(&posix_rec), "a Posix record belongs to Posix alone");
    assert!(sys.owns(&systemd_rec) && !fx.be.owns(&systemd_rec), "a record with no back-end key belongs to Systemd alone, as Python's do");
    assert_ne!(Posix::PREFIX, "job-", "the production prefixes differ too");
    // reconcile on the Posix side leaves a running systemd job alone
    let id = "0101-000000-0003";
    let old = when::now() - 100.0;
    let mut rec = JobRecord::parse(&format!(r#"{{"id":"{id}","state":"running","submitted":{old},"started":{old},"cmd":"x","project":"p","unit_prefix":"{PREFIX}"}}"#)).unwrap();
    let g = fx.state.lock_db().unwrap();
    fx.state.write_job(&g, &mut rec).unwrap();
    drop(g);
    let mut jobs = all_jobs(&fx.state).unwrap().jobs;
    reconcile(&fx.state, &fx.be, &mut jobs).unwrap();
    assert_eq!(fx.rec(id).state(), "running", "a systemd job is not marked lost by the Posix back-end");
}

// Linux only: proportional memory (Pss) from smaps; macOS counts resident size
#[cfg(target_os = "linux")]
#[test]
fn finding_2_memory_shared_after_a_fork_counts_once() {
    let mut fx = Fx::new("pss");
    // the parent holds 400 MB; 4 children share it copy-on-write; --mem 1G. Per-process anon memory adds up to 2 GB.
    let script = "import os, time\nb = b'x' * (400 * 1024 * 1024)\nkids = []\nfor _ in range(4):\n    pid = os.fork()\n    if pid == 0:\n        time.sleep(4)\n        os._exit(0)\n    kids.append(pid)\nfor k in kids:\n    os.waitpid(k, 0)\n";
    let file = fx.dir.join("fork.py");
    std::fs::write(&file, script).unwrap();
    let id = fx.start(&format!("python3 {}", file.display()), json!({"mem_limit": "1G"}));
    let r = fx.ended(&id);
    assert_eq!(r.state(), "done", "shared pages counted once, so the job is not killed: {}", r.to_text());
    let peak = r.f64("mem_peak").unwrap();
    assert!(peak > 300e6 && peak < 900e6, "peak {peak} is one copy of the 400 MB, not five: {}", r.to_text());
}

/// The runner has written down the session of the job's command.
#[cfg(target_os = "linux")]
fn command_recorded(fx: &Fx, id: &str) -> bool {
    fx.state.dir().join("posix").join(format!("{PREFIX}{id}.cmd")).exists()
}

// Linux only: ends the command by its session id, which the macOS process table does not give
#[cfg(target_os = "linux")]
#[test]
fn finding_3_stop_and_reconcile_end_the_job_when_its_runner_is_gone() {
    let mut fx = Fx::new("runner_gone");
    let id = fx.start("sleep 301", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let runner = runner_of_job(&r);
    // under load the runner can be "running" before its command has forked, and forked before the runner has written the
    // command's session down, which is all `stop` and `live` have to find it by once the runner is gone: wait for that record
    wait_for("the command to start", 60, || command_recorded(&fx, &id) && !ptable::descendants(&ptable::snapshot().unwrap(), runner).is_empty());
    let below = ptable::descendants(&ptable::snapshot().unwrap(), runner);
    kill9(runner);
    wait_for("the runner to end", 60, || !runs(runner));
    assert!(below.iter().any(|p| runs(*p)), "the command outlived its runner (the fault)");
    let r = stop_job(&fx.state, &fx.be, &id, None).unwrap();
    assert_eq!(r.state(), "lost", "{}", r.to_text());
    wait_for("the command to end", 60, || below.iter().all(|p| !runs(*p)));

    // the same through reconcile, which asks `live()`
    let id = fx.start("sleep 302", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let runner = runner_of_job(&r);
    wait_for("the command to start", 60, || command_recorded(&fx, &id) && !ptable::descendants(&ptable::snapshot().unwrap(), runner).is_empty());
    let below = ptable::descendants(&ptable::snapshot().unwrap(), runner);
    kill9(runner);
    wait_for("the runner to end", 60, || !runs(runner));
    assert!(!fx.be.live().unwrap().contains(&id));
    wait_for("the command to end", 60, || below.iter().all(|p| !runs(*p)));
}

#[test]
fn finding_4_a_job_paused_while_it_waits_does_not_start_until_resumed() {
    let mut fx = Fx::new("pause_waiting");
    let a = fx.start("sleep 3", json!({}));
    let b = fx.start("echo ran-b", json!({"after": [a.clone()]}));
    fx.wait(&b, "waiting", |r| r.state() == "waiting");
    let (ok, msg) = pause_job(&fx.state, &fx.be, &b, None).unwrap();
    assert!(ok, "{msg}");
    fx.ended(&a);
    std::thread::sleep(Duration::from_secs(5)); // the wait loop sees `a` done (it polls every 3 s) and reaches the start
    let r = fx.rec(&b);
    assert_eq!((r.state(), r.str("paused_from")), ("paused", Some("waiting")), "still paused: {}", r.to_text());
    assert!(!std::fs::read_to_string(fx.state.log_path(&b)).unwrap_or_default().contains("ran-b"), "the command has not run");
    let (ok, msg) = resume_job(&fx.state, &fx.be, &b).unwrap();
    assert!(ok, "{msg}");
    let r = fx.ended(&b);
    assert_eq!(r.state(), "done", "{}", r.to_text());
    assert!(fx.log(&b).contains("ran-b"));
}

#[test]
fn finding_5_the_peak_of_a_short_job_is_recorded() {
    let mut fx = Fx::new("short_peak");
    // 300 MB for 0.3 s: between two one-second readings
    let id = fx.start("python3 -c \"import time; b = b'x' * (300 * 1024 * 1024); time.sleep(0.3)\"", json!({"mem_limit": "1G"}));
    let r = fx.ended(&id);
    assert_eq!(r.state(), "done", "{}", r.to_text());
    assert!(r.f64("mem_peak").unwrap() > 250e6, "peak {} misses the 300 MB: {}", r.f64("mem_peak").unwrap(), r.to_text());
}

#[test]
fn finding_6_ended_orphans_are_collected_while_the_job_runs() {
    let mut fx = Fx::new("zombies");
    let id = fx.start("for i in $(seq 200); do (sleep 0.01 &); done; echo all-started; sleep 300", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let runner = runner_of_job(&r);
    fx.wait(&id, "the 200 orphans", |_| fx.log(&id).lines().any(|l| l == "all-started"));
    let left = || ptable::snapshot().unwrap().iter().filter(|p| p.ppid == runner).count();
    // The command alone is left under the runner once every orphan has ended and been collected; a zombie never goes away by itself.
    let t = std::time::Instant::now();
    while left() > 1 {
        assert!(t.elapsed() < Duration::from_secs(60), "{} processes stay under the runner: ended orphans are not collected", left());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(fx.rec(&id).is_live(), "the job still runs");
    stop_job(&fx.state, &fx.be, &id, None).unwrap();
}

#[test]
fn fix4_a_garbage_pid_file_is_named_and_the_other_jobs_are_still_checked() {
    // stage 6 fix 4 (review item 11): one garbage pid file made `live()` fail, so no job was checked for loss, with a log line only
    let mut fx = Fx::new("garbage_pid");
    let id = fx.start("sleep 300", json!({}));
    fx.wait(&id, "running", |r| r.state() == "running");
    let bad_id = "0101-000001-0001";
    let dir = fx.state.dir().join("posix");
    let bad_file = dir.join(format!("{PREFIX}{bad_id}.pid"));
    std::fs::write(&bad_file, "garbage").unwrap();
    let live = fx.be.live().expect("one damaged pid file must not stop the check");
    assert!(live.contains(&id), "the good running job is still found");
    assert!(live.contains(bad_id), "a job whose pid file cannot be read is not marked lost");
    let bad = fx.be.damaged().unwrap();
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(bad[0].0, bad_file.display().to_string());
    assert!(bad[0].1.contains("expected `<pid> <start time>`"), "{bad:?}");
    std::fs::remove_file(&bad_file).unwrap();
    assert!(fx.be.damaged().unwrap().is_empty());
}

#[test]
fn fix4_pause_and_resume_of_a_finished_job_answer_its_state_whoever_started_it() {
    // stage 6 fix 4 (the Posix HTTP compare): a finished record of another back-end answered "started by another implementation"
    // where the golden says "is done"; an ended job has no unit to act on, so the state is the answer
    let fx = Fx::new("finished_other");
    let id = "0101-100000-aaa1";
    let mut rec = JobRecord::parse(&format!(r#"{{"id":"{id}","state":"done","submitted":1.0,"started":1.0,"ended":2.0,"name":"x","cmd":"true","project":"p","unit_prefix":"job-"}}"#)).unwrap();
    let g = fx.state.lock_db().unwrap();
    fx.state.write_job(&g, &mut rec).unwrap();
    drop(g);
    assert_eq!(pause_job(&fx.state, &fx.be, id, None).unwrap(), (false, format!("{id} is done")));
    assert_eq!(resume_job(&fx.state, &fx.be, id).unwrap(), (false, format!("{id} is done, not paused")));
    // a live job of another back-end is still refused
    let live = "0101-100000-aaa2";
    let mut rec = JobRecord::parse(&format!(r#"{{"id":"{live}","state":"running","submitted":1.0,"started":1.0,"name":"x","cmd":"true","project":"p","unit_prefix":"job-"}}"#)).unwrap();
    let g = fx.state.lock_db().unwrap();
    fx.state.write_job(&g, &mut rec).unwrap();
    drop(g);
    let (ok, msg) = pause_job(&fx.state, &fx.be, live, None).unwrap();
    assert!(!ok && msg.contains("started by another implementation"), "{msg}");
}
