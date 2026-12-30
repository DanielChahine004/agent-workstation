//! End to end: real `systemd-run --user` units started by the `Systemd` back-end and the `_exec` runner.
//!
//! Safety (live PC, Python's workstation runs in daily use): scratch state under the crate's target folder; units are named
//! `jobrs-test-<id>` in `jobrs-test.slice` (outside `jobs.slice`), each with `MemoryMax=256M`; the tests stop only the units
//! of ids they made themselves.

#![cfg(target_os = "linux")] // systemd exists on Linux only

mod common;
use job::core::config::Config;
use job::core::record::JobRecord;
use job::core::state::{all_jobs, State};
use job::core::when;
use job::run::backend::{Backend, LaunchError};
use job::run::control::{mark_lost, pause_job, reconcile, resume_job, stop_job};
use job::run::env::{ensure_pyhook, make_env};
use job::run::launch::launch;
use job::run::systemd::Systemd;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const PREFIX: &str = "jobrs-test-";
const SLICE: &str = "jobrs-test.slice";

struct Fx {
    state: State,
    be: Systemd,
    ids: Vec<String>,
    _dir: common::Tmp,
}

static SEQ: AtomicU32 = AtomicU32::new(0);

impl Fx {
    fn new(name: &str) -> Fx {
        Fx::capped(name, None)
    }

    /// `cap`: the `MemoryMax` of every unit, in place of the record's.
    fn capped(name: &str, cap: Option<&str>) -> Fx {
        Fx::build(name, cap, None)
    }

    /// `jobs_cap`: the jobs cap (`mem_cap`), which the test slice, having no `MemoryMax`, gives way to.
    fn build(name: &str, cap: Option<&str>, jobs_cap: Option<&str>) -> Fx {
        let dir = common::tmp(format!("e2e/{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        let home = std::env::var("HOME").unwrap();
        let state_dir = dir.join("state");
        let cfg_file = dir.join("config.toml"); // not written: a missing file means defaults
        if let Some(c) = jobs_cap {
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
        let be = Systemd::new(cfg, cfg_file, PathBuf::from(common::job_path()), PREFIX, "jobrs.slice");
        let be = match cap {
            Some(m) => be.with_memory_max(m),
            None => be,
        };
        Fx { state, be, ids: vec![], _dir: dir }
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
            "submitted": when::now(), "log": self.state.log_path(&id).display().to_string(), "slice": SLICE, "unit_prefix": PREFIX,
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
        // Stop only the units this test made.
        for id in &self.ids {
            let _ = job::core::userbus::command("systemctl").args(["--user", "stop", &self.be.unit(id)]).output();
        }
    }
}

#[test]
fn a_job_runs_in_its_own_unit_and_ends_done() {
    if common::skip_without_systemd("a_job_runs_in_its_own_unit_and_ends_done") {
        return;
    }
    let mut fx = Fx::new("done");
    let id = fx.start("echo hello-from-the-job; sleep 1; echo $JOB_ID $JOB_PROJECT $OMP_NUM_THREADS", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let cg = r.str("cgroup").unwrap();
    assert!(cg.ends_with(&format!("/{SLICE}/{PREFIX}{id}.service")), "{cg}");
    assert!(!cg.contains("/jobs.slice/"), "the test unit must be outside jobs.slice: {cg}");
    assert!(r.f64("started").unwrap() > 0.0 && r.i64("unit_pid").unwrap() > 0);
    assert!(r.f64("mem_need").unwrap() as u64 == 256 << 20, "need is --mem: {}", r.to_text());
    assert!(fx.be.live().unwrap().contains(&id), "list-units sees the unit");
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
    assert!(!fx.be.live().unwrap().contains(&id), "the unit is gone after the end");
}

#[test]
fn a_failing_command_records_exit_and_reason() {
    if common::skip_without_systemd("a_failing_command_records_exit_and_reason") {
        return;
    }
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
    if common::skip_without_systemd("after_waits_for_a_dependency_and_skips_after_a_failure") {
        return;
    }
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
    if common::skip_without_systemd("stop_ends_the_command_and_records_stopped") {
        return;
    }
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
    if common::skip_without_systemd("stop_while_waiting_for_a_dependency") {
        return;
    }
    let mut fx = Fx::new("stop_waiting");
    let a = fx.start("sleep 300", json!({}));
    let b = fx.start("echo B", json!({"after": [a.clone()]}));
    fx.wait(&b, "waiting", |r| r.state() == "waiting");
    let rb = stop_job(&fx.state, &fx.be, &b, None).unwrap();
    assert_eq!(rb.state(), "stopped", "{}", rb.to_text());
    assert_eq!(rb.str("note"), Some(format!("stopped while waiting for {a}").as_str()));
    stop_job(&fx.state, &fx.be, &a, None).unwrap();
}

#[test]
fn pause_freezes_the_unit_and_resume_thaws_it() {
    if common::skip_without_systemd("pause_freezes_the_unit_and_resume_thaws_it") {
        return;
    }
    let mut fx = Fx::new("pause");
    let id = fx.start("sleep 300", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
    let cg = job::run::cgroup::dir(r.str("cgroup").unwrap());
    let frozen = || std::fs::read_to_string(cg.join("cgroup.events")).unwrap().lines().any(|l| l == "frozen 1");
    let (ok, msg) = pause_job(&fx.state, &fx.be, &id, None).unwrap();
    assert!(ok, "{msg}");
    assert_eq!(msg, format!("{id} paused (CPU released, memory kept; `job resume {id}` continues it)"));
    let p = fx.rec(&id);
    assert_eq!((p.state(), p.str("paused_from")), ("paused", Some("running")));
    let t = Instant::now();
    while !frozen() {
        assert!(t.elapsed() < Duration::from_secs(10), "cgroup never reported frozen");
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
    if common::skip_without_systemd("a_memory_kill_is_recorded_with_its_limit_and_hint") {
        return;
    }
    let mut fx = Fx::new("oom");
    // 400 MB of touched pages against a 256M cap
    let id = fx.start("python3 -c \"b = b'x' * (400 * 1024 * 1024); print(len(b))\"", json!({}));
    let r = fx.ended(&id);
    assert_eq!(r.state(), "failed", "{}", r.to_text());
    let note = r.str("note").unwrap();
    assert!(note.starts_with("killed: out of memory: the kernel killed "), "{note}");
    assert!(note.contains("(limit: --mem 256M); peak ") && note.contains("rerun with --mem "), "{note}");
    assert!(r.str("reason").unwrap().starts_with("killed: out of memory"), "{}", r.to_text());
    assert!(r.str("hint").unwrap().contains("used more RAM than the machine allows"), "{}", r.to_text());
    assert!(r.f64("mem_peak").is_some());
}

#[test]
fn a_memory_kill_at_the_jobs_cap_advises_no_size() {
    if common::skip_without_systemd("a_memory_kill_at_the_jobs_cap_advises_no_size") {
        return;
    }
    let mut fx = Fx::build("oomcap", None, Some("256M"));
    // 400 MB of touched pages against a 256M cap
    let id = fx.start("python3 -c \"b = b'x' * (400 * 1024 * 1024); print(len(b))\"", json!({}));
    let r = fx.ended(&id);
    assert_eq!(r.state(), "failed", "{}", r.to_text());
    let note = r.str("note").unwrap();
    assert!(note.starts_with("killed: out of memory: the kernel killed "), "{note}");
    assert!(note.contains("the limit is the machine's cap of 0.2 GB") && !note.contains("rerun with"), "{note}");
    assert!(r.str("reason").unwrap().starts_with("killed: out of memory"), "{}", r.to_text());
    assert!(r.str("hint").unwrap().contains("used more RAM than the machine allows"), "{}", r.to_text());
    assert!(r.f64("mem_peak").is_some());
}

#[test]
fn a_refused_start_marks_the_record_failed_and_removes_the_env() {
    let mut fx = Fx::new("refused");
    let r = fx.submit("echo x", json!({"nice": 99})); // Nice=99 is out of range: systemd-run refuses
    let e = launch(&fx.state, &fx.be, &r).unwrap_err();
    assert!(matches!(e, LaunchError::Start(_)), "{e}");
    assert!(e.to_string().starts_with("systemd-run failed: "), "{e}");
    let r = fx.rec(r.id());
    assert_eq!(r.state(), "failed");
    assert!(r.str("note").unwrap().starts_with("systemd-run failed: "));
    assert!(!fx.state.env_path(r.id()).exists());
}

#[test]
fn reconcile_marks_a_live_job_without_a_unit_as_lost() {
    if common::skip_without_systemd("reconcile_marks_a_live_job_without_a_unit_as_lost") {
        return;
    }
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
fn a_unit_that_never_runs_the_runner_is_marked_lost() {
    if common::skip_without_systemd("a_unit_that_never_runs_the_runner_is_marked_lost") {
        return;
    }
    let mut fx = Fx::new("not_taken");
    // systemd-run accepts it; the unit then fails at once (no such working directory), so the runner never takes over.
    let r = fx.submit("echo x", json!({"cwd": "/nonexistent-dir-for-the-test"}));
    let e = launch(&fx.state, &fx.be, &r).unwrap_err();
    assert!(matches!(e, LaunchError::NotTaken(_)), "{e}");
    assert!(e.to_string().contains("failed to start"), "{e}");
    let r = fx.rec(r.id());
    assert_eq!(r.state(), "lost", "{}", r.to_text());
    let note = r.str("note").unwrap();
    assert!(note.starts_with(&format!("failed to start: its unit ended with systemd result exit-code; see: journalctl --user -u {PREFIX}")), "{note}");
    assert!(!fx.state.env_path(r.id()).exists(), "env file removed");
}

#[test]
fn readings_of_a_running_job_and_of_the_jobs_slice() {
    if common::skip_without_systemd("readings_of_a_running_job_and_of_the_jobs_slice") {
        return;
    }
    let mut fx = Fx::new("readings");
    // holds 60 MB of touched pages until stopped
    let id = fx.start("python3 -c \"import time; b = b'x' * (60 * 1024 * 1024); time.sleep(30)\"", json!({}));
    let r = fx.wait(&id, "running", |r| r.state() == "running");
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
    assert!(s.runnable.is_some() && s.io.is_some(), "{s:?}");
    assert!(s.held.unwrap() < 256 << 20);
    let cg = r.str("cgroup").unwrap();
    assert!(fx.be.cgroup_held(cg).unwrap() >= 55 << 20);
    // the jobs slice here is `jobrs.slice`: it has no limit, so the cap is the configured one (75 % of RAM)
    let cap = fx.be.jobs_cap().unwrap();
    assert_eq!(cap, Config::parse(None, "t", &|n| (n == "HOME").then(|| std::env::var("HOME").unwrap())).unwrap().mem_cap().unwrap());
    // A parent cgroup's `memory.stat` lags its children's by the kernel's periodic statistics flush (about 2 s), so wait for it.
    let t = Instant::now();
    while fx.be.jobs_held().unwrap() < 55 << 20 {
        assert!(t.elapsed() < Duration::from_secs(8), "the slice never showed the job's 60 MB: {}", fx.be.jobs_held().unwrap());
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(fx.be.oom_killed(&r).is_none(), "no memory kill");
    let r = stop_job(&fx.state, &fx.be, &id, None).unwrap();
    assert_eq!(r.state(), "stopped");
    assert!(fx.be.stats(&r).is_none(), "the cgroup is gone after the unit ends");
}

/// 26 Dec, `--mem 64M`: the kernel killed the runner before it took over and the message said only "failed to start".
#[test]
fn a_runner_killed_for_memory_while_starting_is_named_in_the_message_and_the_record() {
    if common::skip_without_systemd("a_runner_killed_for_memory_while_starting_is_named_in_the_message_and_the_record") {
        return;
    }
    let mut fx = Fx::capped("start_oom", Some("1M"));
    let rec = fx.submit("true", json!({}));
    let id = rec.id().to_string();
    let e = launch(&fx.state, &fx.be, &rec).unwrap_err().to_string();
    assert!(e.contains("failed to start: killed for memory while starting (limit 1M"), "{e}");
    assert!(e.contains(&format!("journalctl --user -u {PREFIX}{id}")), "{e}");
    let r = fx.rec(&id);
    assert_eq!(r.state(), "lost");
    let note = r.str("note").unwrap();
    assert!(note.starts_with("failed to start: killed for memory while starting (limit 1M"), "{note}");
}
