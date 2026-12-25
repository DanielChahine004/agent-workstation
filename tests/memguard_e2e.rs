//! End to end: `job memguard` (its own process) against real `jobrs-test-` units.
//!
//! Safety (live PC, Python's workstation runs in daily use): scratch state under the crate's target folder; units are named
//! `jobrs-test-<id>` in `jobrs-test.slice` (parent `jobrs.slice`, never `jobs.slice`), each with `MemoryMax=256M`; the guard
//! runs with `JOBRS_TEST_UNITS=1`, so it looks only at `jobrs-test-` jobs, and the cap is lowered to 200M with `JOBS_MEM_CAP`.
//! The test stops only the units of ids it made itself and the guard process it started.

mod common;
use job::core::config::Config;
use job::core::record::JobRecord;
use job::core::state::State;
use job::core::when;
use job::run::control::stop_job;
use job::run::env::{ensure_pyhook, make_env};
use job::run::launch::launch;
use job::run::systemd::Systemd;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PREFIX: &str = "jobrs-test-";
const SLICE: &str = "jobrs-test.slice";
const CAP: &str = "200M";

struct Fx {
    state: State,
    be: Systemd,
    ids: Vec<String>,
    guard: Option<std::process::Child>,
    dir: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("e2e-memguard").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let home = std::env::var("HOME").unwrap();
        let state_dir = dir.join("state");
        let cfg_file = dir.join("config.toml"); // not written: a missing file means defaults
        let env = {
            let (s, c, h) = (state_dir.display().to_string(), cfg_file.display().to_string(), home);
            move |n: &str| match n {
                "HOME" => Some(h.clone()),
                "JOBS_STATE" => Some(s.clone()),
                "JOB_CONFIG" => Some(c.clone()),
                "JOBS_MEM_CAP" => Some(CAP.to_string()),
                _ => None,
            }
        };
        let cfg = Config::parse(None, "test", &env).unwrap();
        let state = cfg.state();
        state.ensure_dirs().unwrap();
        let be = Systemd::new(cfg, cfg_file, PathBuf::from(common::job_path()), PREFIX, "jobrs-test.slice");
        Fx { state, be, ids: vec![], guard: None, dir }
    }

    fn start(&mut self, n: u8, cmd: &str) -> String {
        let id = when::job_id_at(when::now(), &when::local_zone(), [(std::process::id() & 0xff) as u8, n]).unwrap();
        let hook = ensure_pyhook(&self.state).unwrap();
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let env = make_env(std::env::vars(), &id, "rstest", 1, &home, &hook, false);
        self.state.write_env(&id, &env).unwrap();
        let rec = json!({
            "id": id, "name": "rs-test", "name_set": true, "project": "rstest", "by": "Rust memguard e2e", "session": null,
            "why": "end-to-end test of the memory guard", "eta": null, "cmd": cmd, "cwd": env!("CARGO_MANIFEST_DIR"),
            "gpu": false, "threads": 1, "mem_limit": "256M", "nice": 10, "after": [], "state": "starting",
            "submitted": when::now(), "log": self.state.log_path(&id).display().to_string(), "slice": SLICE, "unit_prefix": PREFIX,
        });
        let mut r = JobRecord::from_value(rec).unwrap();
        let g = self.state.lock_db().unwrap();
        self.state.write_job(&g, &mut r).unwrap();
        drop(g);
        self.ids.push(id.clone());
        launch(&self.state, &self.be, &r).unwrap();
        id
    }

    fn wait(&self, id: &str, what: &str, f: impl Fn(&JobRecord) -> bool) -> JobRecord {
        let t = Instant::now();
        loop {
            let r = self.state.read_job(id).unwrap();
            if f(&r) {
                return r;
            }
            assert!(t.elapsed() < Duration::from_secs(90), "{id}: timed out waiting for {what}; record: {}", r.to_text());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn frozen(rec: &JobRecord) -> bool {
        let cg = job::run::cgroup::dir(rec.str("cgroup").unwrap());
        std::fs::read_to_string(cg.join("cgroup.events")).unwrap().lines().any(|l| l == "frozen 1")
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        if let Some(g) = self.guard.as_mut() {
            let _ = g.kill();
            let _ = g.wait();
        }
        for id in &self.ids {
            let _ = job::core::userbus::command("systemctl").args(["--user", "stop", &self.be.unit(id)]).output();
        }
        let _ = &self.dir;
    }
}

/// Holds 60 MB, stays there and keeps working (about a quarter of a core): the guard freezes a job only beside one that works.
const STEADY: &str = "python3 -c \"import time; b = bytearray(b'x') * (60 << 20); t = time.time()\nwhile time.time() - t < 300:\n    sum(range(10**6)); time.sleep(0.05)\"";
/// Grows 10 MB a second to 140 MB, then stays.
const GROWING: &str = "python3 -c \"import time; l = []\nfor i in range(14):\n    l.append(bytearray(b'x') * (10 << 20)); time.sleep(1)\ntime.sleep(300)\"";

#[test]
fn a_growing_test_job_is_frozen_near_the_lowered_cap_and_thawed_when_memory_frees() {
    if common::skip_without_systemd("a_growing_test_job_is_frozen_near_the_lowered_cap_and_thawed_when_memory_frees") {
        return;
    }
    let mut fx = Fx::new("freeze-thaw");
    let a = fx.start(1, STEADY);
    let b = fx.start(2, GROWING);
    fx.wait(&a, "running", |r| r.state() == "running");
    fx.wait(&b, "running", |r| r.state() == "running");
    let child = common::job(&fx.dir)
        .arg("memguard")
        .env("JOBRS_TEST_UNITS", "1")
        .env("JOBS_STATE", fx.dir.join("state"))
        .env("JOB_CONFIG", fx.dir.join("config.toml"))
        .env("JOBS_MEM_CAP", CAP)
        .stdout(std::fs::File::create(fx.dir.join("guard.out")).unwrap())
        .stderr(std::fs::File::create(fx.dir.join("guard.err")).unwrap())
        .spawn()
        .unwrap();
    fx.guard = Some(child);
    let guard_out = || std::fs::read_to_string(fx.dir.join("guard.out")).unwrap() + &std::fs::read_to_string(fx.dir.join("guard.err")).unwrap();

    // 1. the newest growing job is frozen, the other keeps running
    let rb = fx.wait(&b, "frozen by the guard", |r| r.state() == "paused");
    let ap = rb.get("auto_paused").unwrap_or_else(|| panic!("no auto_paused: {}\n{}", rb.to_text(), guard_out()));
    assert!(ap["reason"].as_str().unwrap().starts_with("jobs memory at "), "{ap}");
    assert!(ap["reason"].as_str().unwrap().ends_with(" of 0 GB"), "cap is 200M: {ap}");
    assert!(ap["slice_bytes"].as_u64().unwrap() as f64 >= 0.9 * (200u64 << 20) as f64, "{ap}");
    let t = Instant::now();
    while !Fx::frozen(&rb) {
        assert!(t.elapsed() < Duration::from_secs(10), "cgroup of {b} never reported frozen");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fx.state.read_job(&a).unwrap().state(), "running");
    assert!(guard_out().contains(&format!("froze {b}: jobs memory at ")), "{}", guard_out());
    assert!(std::fs::read_to_string(fx.state.log_path(&b)).unwrap().contains(" paused by the memory guard: jobs memory at "));

    // 2. memory frees: the frozen job is thawed
    stop_job(&fx.state, &fx.be, &a, Some("memguard e2e")).unwrap();
    let rb = fx.wait(&b, "thawed by the guard", |r| r.state() == "running" && r.get("auto_resumed").is_some()); // the guard writes auto_resumed just after the thaw
    assert!(rb.get("auto_paused").is_none(), "{}", rb.to_text());
    assert!(!Fx::frozen(&rb), "cgroup still frozen");
    // the guard prints its line just after writing the record, so give the line a moment (a full test run once read it too early)
    let t0 = std::time::Instant::now();
    while !guard_out().contains(&format!("thawed {b} after ")) && t0.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(guard_out().contains(&format!("thawed {b} after ")), "{}", guard_out());
    assert!(std::fs::read_to_string(fx.state.log_path(&b)).unwrap().contains(" resumed by the memory guard after "));
}
