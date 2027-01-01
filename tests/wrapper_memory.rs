//! A job's runner (`job _exec`) lives as long as its job, and there may be dozens of them: what one holds must not grow with
//! the number of job records. A real runner is held waiting for memory in a made-up state folder, then its private memory is read.
//!
//! Safety: the state, home and config are this test's own, under its scratch folder; the only process signalled is the runner
//! this test started. No unit of systemd is created or read (`JOB_BACKEND=posix`).

#![cfg(target_os = "linux")] // reads /proc
mod common;

use job::core::record::JobRecord;
use job::core::state::State;
use job::core::when;
use serde_json::json;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const RECORDS: usize = 3000;
const POLLS: u64 = 20;
/// A runner that parsed 3,000 records held about 50 MB; one that reads only what it needs, under 5 MB.
const BOUND_KB: u64 = 15 * 1024;

struct Runner(Child);

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn put(state: &State, v: serde_json::Value) {
    std::fs::write(state.job_path(v["id"].as_str().unwrap()), JobRecord::from_value(v).unwrap().to_text()).unwrap();
}

/// An ended job's record of the shape and size of a real one (some 35 fields, 1.5 kB).
fn ended(i: usize, now: f64) -> serde_json::Value {
    let id = format!("0101-000000-{i:05}");
    let mut v = json!({"id": id, "state": "done", "cmd": format!("bash run_{i}.sh {}", "x".repeat(300)), "cwd": format!("/made/up/project_{}", i % 20),
        "name": format!("run-{i}"), "project": "made", "why": "y".repeat(90), "cgroup": "/made/up.slice/".repeat(7), "submitted": now - 1e5 + i as f64,
        "ended": now - 9e4 + i as f64, "held_peak": 100 << 20, "mem_peak": 120 << 20});
    for k in 0..22 {
        v[format!("field_{k}")] = json!(format!("value {i} {k}"));
    }
    v
}

fn pss_anon_kb(pid: u32) -> u64 {
    let text = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).unwrap();
    text.lines().find_map(|l| l.strip_prefix("Pss_Anon:")).unwrap().trim().trim_end_matches(" kB").parse().unwrap()
}

#[test]
fn a_waiting_runner_holds_a_few_megabytes_however_many_records_there_are() {
    let dir = common::tmp("wrapper-memory");
    let (home, state_dir) = (dir.join("home"), dir.join("state"));
    std::fs::create_dir_all(&home).unwrap();
    let state = State::new(state_dir.clone());
    state.ensure_dirs().unwrap();
    let now = when::now();
    for i in 0..RECORDS {
        put(&state, ended(i, now));
    }
    // a job that "just started" and keeps more than any machine has: nothing can be admitted
    put(&state, json!({"id": "0101-000001-b01d", "state": "running", "started": now + 1e6, "mem_reserve": 1u64 << 50, "submitted": now - 10.0, "unit_prefix": "jobrs-test-"}));
    let id = "0101-000002-0a17";
    put(&state, json!({"id": id, "state": "starting", "cmd": "true", "cwd": env!("CARGO_MANIFEST_DIR"), "mem_limit": "256M", "gpu": false,
        "threads": 1, "after": [], "submitted": now, "unit_prefix": "jobrs-test-", "backend": "posix"}));
    state.write_env(id, &Default::default()).unwrap();
    let mut runner = Runner(
        common::job(&dir)
            .args(["_exec", id])
            .env("HOME", &home)
            .env("JOBS_STATE", &state_dir)
            .env("JOB_BACKEND", "posix")
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let t = Instant::now();
    while !state.read_job(id).unwrap().str("mem_wait").is_some_and(|w| w.starts_with("too little memory")) {
        assert!(t.elapsed() < Duration::from_secs(60), "never waited for memory: {}", state.read_job(id).unwrap().to_text());
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(POLLS * job::run::memcheck::WAIT_S + 2));
    assert!(runner.0.try_wait().unwrap().is_none(), "the runner ended");
    assert_eq!(state.read_job(id).unwrap().state(), "waiting");
    let kb = pss_anon_kb(runner.0.id());
    assert!(kb < BOUND_KB, "the waiting runner holds {kb} kB of private memory with {RECORDS} records, over {BOUND_KB} kB");
    eprintln!("the waiting runner holds {kb} kB after {POLLS} polls with {RECORDS} records");
}
