//! A `--gpu` job's processes are all gone before its GPU lock is released, also those that left the shell's process group (as
//! `timeout` and `setsid` do) and ignore SIGTERM. Both real back-ends; a fake `nvidia-smi` on the runners' PATH, so no GPU is
//! read or used.
//!
//! Safety as in `systemd_e2e.rs`: scratch state under the crate's target folder, units `jobrs-test-<id>` in `jobrs-test.slice`,
//! only the jobs and processes the test made are stopped or killed.

#![cfg(target_os = "linux")] // a command can only leave its job's reach where `setsid` exists

mod common;
use job::core::config::Config;
use job::core::exe::write_exe;
use job::core::record::JobRecord;
use job::core::state::{FileLock, State};
use job::core::when;
use job::run::backend::Backend;
use job::run::control::stop_job;
use job::run::env::{ensure_pyhook, make_env};
use job::run::launch::launch;
use job::run::posix::Posix;
use job::run::systemd::Systemd;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const PREFIX: &str = "jobrs-test-";
/// Processes that leave the shell's group: several, so that one of them still being alive is seen.
const STRAYS: usize = 8;

static SEQ: AtomicU32 = AtomicU32::new(0);

struct Fx {
    dir: PathBuf,
    state: State,
    be: Box<dyn Backend>,
    ids: Vec<String>,
}

impl Fx {
    fn new(name: &str, posix: bool) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stoplock").join(format!("{name}-{}", if posix { "posix" } else { "systemd" }));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // no process has the GPU open, and it is idle
        write_exe(&bin.join("nvidia-smi"), "#!/bin/sh\ncase \"$1\" in --query-gpu=*) echo 0 ;; esac\n", 0o755).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let home = std::env::var("HOME").unwrap();
        let (sd, cfg_file) = (dir.join("state"), dir.join("config.toml")); // the config is not written: defaults
        let cfg = Config::parse(None, "test", &{
            let (s, c) = (sd.display().to_string(), cfg_file.display().to_string());
            move |n: &str| match n {
                "HOME" => Some(home.clone()),
                "JOBS_STATE" => Some(s.clone()),
                "JOB_CONFIG" => Some(c.clone()),
                _ => None,
            }
        })
        .unwrap();
        let state = cfg.state();
        state.ensure_dirs().unwrap();
        let exe = PathBuf::from(common::job_path());
        let vars = vec![("PATH".to_string(), path)];
        let be: Box<dyn Backend> = if posix {
            Box::new(Posix::new(cfg, cfg_file, exe, PREFIX).with_config_env(vars))
        } else {
            Box::new(Systemd::new(cfg, cfg_file, exe, PREFIX, "jobrs.slice").with_config_env(vars))
        };
        Fx { dir, state, be, ids: vec![] }
    }

    fn start_gpu(&mut self, cmd: &str) -> String {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let id = when::job_id_at(when::now(), &when::local_zone(), [(std::process::id() & 0xff) as u8, n as u8]).unwrap();
        let hook = ensure_pyhook(&self.state).unwrap();
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        self.state.write_env(&id, &make_env(std::env::vars(), &id, "rstest", 1, &home, &hook, false)).unwrap();
        let mut rec = json!({
            "id": id, "name": "rs-test", "name_set": true, "project": "rstest", "by": "Rust e2e test", "session": null,
            "why": "the GPU lock outlives the job's processes", "eta": null, "cmd": cmd, "cwd": env!("CARGO_MANIFEST_DIR"),
            // force_mem: the test must not depend on the machine's free memory
            "gpu": true, "force_mem": true, "threads": 1, "mem_limit": "256M", "nice": 10, "after": [], "state": "starting",
            "submitted": when::now(), "log": self.state.log_path(&id).display().to_string(), "slice": "jobrs-test.slice", "unit_prefix": PREFIX,
        });
        if self.be.kind() == "posix" {
            rec["backend"] = json!("posix");
        }
        let mut r = JobRecord::from_value(rec).unwrap();
        let g = self.state.lock_db().unwrap();
        self.state.write_job(&g, &mut r).unwrap();
        drop(g);
        self.ids.push(id.clone());
        launch(&self.state, &*self.be, &r).unwrap();
        id
    }

    fn wait(&self, id: &str, what: &str, f: impl Fn(&JobRecord) -> bool) -> JobRecord {
        let t = Instant::now();
        loop {
            let r = self.state.read_job(id).unwrap();
            if f(&r) {
                return r;
            }
            assert!(t.elapsed() < Duration::from_secs(60), "{id}: timed out waiting for {what}; record: {}", r.to_text());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn strays(&self) -> Vec<i32> {
        match std::fs::read_to_string(self.dir.join("pids")) {
            Ok(t) => t.lines().map(|l| l.parse().unwrap()).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => panic!("cannot read the pid list: {e}"),
        }
    }

    /// Shell text that starts the strays: each in a session of its own, deaf to SIGTERM; returns once all have said so.
    fn start_strays(&self) -> String {
        let pids = self.dir.join("pids").display().to_string();
        format!(
            "for i in $(seq {STRAYS}); do setsid bash -c 'trap \"\" TERM; echo $$ >> \"{pids}\"; exec sleep 120' & done; \
             while [ \"$(cat '{pids}' 2>/dev/null | wc -l)\" -lt {STRAYS} ]; do sleep 0.02; done"
        )
    }

    /// Job A runs `cmd` with the strays; job B queues for the GPU; `end` ends A. Neither a watcher of the lock nor B's command
    /// may find a stray alive once A's lock is free.
    fn check(&mut self, tail: &str, end: impl Fn(&Fx, &str), state: &str) {
        let go = self.dir.join("go");
        let cmd = format!("{}; while [ ! -e '{}' ]; do sleep 0.02; done; {tail}", self.start_strays(), go.display());
        let a = self.start_gpu(&cmd);
        self.wait(&a, "running", |r| r.state() == "running");
        let t = Instant::now();
        while self.strays().len() < STRAYS {
            assert!(t.elapsed() < Duration::from_secs(30), "the strays never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        let pids = self.dir.join("pids").display().to_string();
        let b = self.start_gpu(&format!("for p in $(cat '{pids}'); do if grep -qs '^State:[[:space:]]*[^ZX]' /proc/$p/status; then echo alive $p; fi; done; echo B-ran"));
        self.wait(&b, "queued", |r| r.state() == "queued");
        let (state_dir, strays, seen) = (self.state.clone(), self.strays(), b.clone());
        let watch = std::thread::spawn(move || loop {
            if let Some(lock) = FileLock::try_acquire(&state_dir.gpu_lock_path()).unwrap() {
                let alive: Vec<i32> = strays.iter().copied().filter(|p| common::pid_alive(*p)).collect();
                drop(lock);
                return alive;
            }
            // B took the lock first: its command looks for itself
            if !state_dir.read_job(&seen).unwrap().is_live() {
                return vec![];
            }
            std::thread::sleep(Duration::from_micros(200));
        });
        std::fs::write(&go, "").unwrap();
        end(self, &a);
        let ra = self.wait(&a, "an end state", |r| !r.is_live());
        assert_eq!(ra.state(), state, "{}", ra.to_text());
        let alive = watch.join().unwrap();
        assert!(alive.is_empty(), "the GPU lock of {a} was free while its processes {alive:?} were alive");
        let rb = self.wait(&b, "an end state", |r| !r.is_live());
        let log = std::fs::read_to_string(self.state.log_path(&b)).unwrap();
        assert_eq!(rb.state(), "done", "{}", rb.to_text());
        assert!(log.contains("B-ran\n") && !log.contains("\nalive "), "the second GPU job started beside the first one's processes: {log}");
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        for id in &self.ids {
            if let Err(e) = self.be.stop(id, Duration::from_secs(1)) {
                eprintln!("cannot stop test job {id}: {e}");
            }
        }
        // only what this test started
        for p in self.strays() {
            if std::fs::read(format!("/proc/{p}/cmdline")).is_ok_and(|c| c.starts_with(b"sleep\x00120\x00")) {
                unsafe { libc::kill(p, libc::SIGKILL) };
            }
        }
    }
}

fn stopped(posix: bool) {
    let mut fx = Fx::new("stopped", posix);
    fx.check(
        "sleep 120",
        |fx, a| {
            stop_job(&fx.state, &*fx.be, a, Some("test-session")).unwrap();
        },
        "stopped",
    );
}

#[test]
fn a_stopped_gpu_job_holds_the_lock_until_its_processes_are_gone_systemd() {
    if !common::skip_without_systemd("a_stopped_gpu_job_holds_the_lock_until_its_processes_are_gone_systemd") {
        stopped(false);
    }
}

#[test]
fn a_finished_gpu_job_holds_the_lock_until_its_processes_are_gone_systemd() {
    if !common::skip_without_systemd("a_finished_gpu_job_holds_the_lock_until_its_processes_are_gone_systemd") {
        Fx::new("done", false).check("exit 0", |_, _| {}, "done");
    }
}

#[test]
fn a_failed_gpu_job_holds_the_lock_until_its_processes_are_gone_systemd() {
    if !common::skip_without_systemd("a_failed_gpu_job_holds_the_lock_until_its_processes_are_gone_systemd") {
        // as a command cut off by its own time limit ends
        Fx::new("failed", false).check("timeout 0.1 sleep 120", |_, _| {}, "failed");
    }
}

#[test]
fn a_stopped_gpu_job_holds_the_lock_until_its_processes_are_gone_posix() {
    stopped(true);
}

#[test]
fn a_finished_gpu_job_holds_the_lock_until_its_processes_are_gone_posix() {
    Fx::new("done", true).check("exit 0", |_, _| {}, "done");
}

#[test]
fn prune_keeps_the_record_that_names_a_process_still_alive() {
    let fx = Fx::new("prune", true);
    let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let pid = child.id() as i32;
    let start = job::run::ptable::snapshot().unwrap().into_iter().find(|p| p.pid == pid).unwrap().start;
    let id = "1217-120000-aa01";
    let mut r = JobRecord::from_value(json!({"id": id, "state": "done", "ended": 1.0, "survivors": [{"pid": pid, "start": start, "name": "sleep"}]})).unwrap();
    let g = fx.state.lock_db().unwrap();
    fx.state.write_job(&g, &mut r).unwrap();
    drop(g);
    let prune = || {
        let o = common::job(&fx.dir).env("JOBS_STATE", fx.state.dir()).env("JOB_BACKEND", "posix").args(["prune", "0"]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    prune();
    assert!(fx.state.job_path(id).exists(), "a live survivor's record was pruned");
    child.kill().unwrap();
    child.wait().unwrap();
    prune();
    assert!(!fx.state.job_path(id).exists(), "an old record with no live survivor is pruned");
}

/// An ended record that names `pid` as left behind, and `job stop` on it: exit code and what it printed.
fn stop_left_behind(name: &str, pid: i32) -> (bool, String) {
    let fx = Fx::new(name, true);
    let start = job::run::ptable::snapshot().unwrap().into_iter().find(|p| p.pid == pid).unwrap().start;
    let id = "1217-120000-aa01";
    let mut r = JobRecord::from_value(json!({"id": id, "state": "done", "ended": 1.0, "gpu": true, "survivors": [{"pid": pid, "start": start, "name": "left"}]})).unwrap();
    let g = fx.state.lock_db().unwrap();
    fx.state.write_job(&g, &mut r).unwrap();
    drop(g);
    let o = common::job(&fx.dir).env("JOBS_STATE", fx.state.dir()).env("JOB_BACKEND", "posix").args(["stop", id]).output().unwrap();
    (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

#[test]
fn job_stop_on_an_ended_job_kills_what_it_left_behind() {
    let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let pid = child.id() as i32;
    let (ok, said) = stop_left_behind("stop-left", pid);
    let gone = child.try_wait().unwrap().is_some();
    if !gone {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert!(gone, "the process is still alive: {said}");
    assert_eq!((ok, said), (true, format!("1217-120000-aa01: killed left (pid {pid}), left by the job; nothing of it is held now\n")));
}

#[test]
fn job_stop_says_how_to_end_a_process_it_may_not_signal() {
    if rustix::process::getuid().is_root() {
        eprintln!("skipped: root may signal every process, so none refuses");
        return;
    }
    let (ok, said) = stop_left_behind("stop-refused", 1);
    let want = "1217-120000-aa01: still alive after SIGKILL: left (pid 1); end it with `sudo kill -9 1`\n";
    assert_eq!((ok, said.as_str()), (false, want));
}
