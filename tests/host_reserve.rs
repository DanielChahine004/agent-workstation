//! The host reserve (`host_reserve_threads`): threads no job is handed. Thread counts are checked against `getconf`, not against the code under test.

mod common;

use std::path::Path;
use std::process::{Command, Output};

fn ncpu() -> u32 {
    let o = Command::new("getconf").arg("_NPROCESSORS_ONLN").output().expect("run getconf");
    let n: u32 = String::from_utf8_lossy(&o.stdout).trim().parse().expect("a number");
    assert!(n > 4, "this test needs more than 4 CPUs, getconf says {n}");
    n
}

fn job(dir: &Path, host_reserve: &str, args: &[&str]) -> Output {
    common::job(dir)
        .args(args)
        .current_dir(dir)
        .env("JOBS_STATE", dir.join("state"))
        .env("JOB_BACKEND", "posix")
        .env("JOBRS_TEST_UNITS", "1")
        .env("JOB_RESERVE", "2")
        .env("JOB_HOST_RESERVE", host_reserve)
        .env("JOB_BY", "host-reserve-test")
        .output()
        .expect("run job")
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// Runs a job that prints its `$JOB_THREADS`; returns that number.
fn threads_of_a_job(dir: &Path, host_reserve: &str, extra: &[&str]) -> u32 {
    let mut a = vec!["run", "--wait", "--why", "host reserve test", "--step", "none", "--eta", "1m", "--mem", "256M"];
    a.extend_from_slice(extra);
    a.extend_from_slice(&["--", "sh", "-c", "echo T=$JOB_THREADS"]);
    let o = job(dir, host_reserve, &a);
    assert!(o.status.success(), "{}", text(&o));
    let id = String::from_utf8_lossy(&o.stdout).split_whitespace().next().expect("an id").to_string();
    let log = text(&job(dir, host_reserve, &["logs", &id]));
    let t = log.lines().find_map(|l| l.strip_prefix("T=")).unwrap_or_else(|| panic!("no T= line in {log}"));
    t.parse().expect("a number")
}

#[test]
fn a_host_reserve_lowers_the_threads_a_job_is_handed() {
    let n = ncpu();
    let dir = common::tmp("host_reserve/on");
    assert_eq!(threads_of_a_job(&dir, "4", &[]), n - 4);
    let top = text(&job(&dir, "4", &["top"]));
    let first = top.lines().next().expect("a first line");
    assert!(first.contains(&format!("of {n} threads, 4 kept for the host, load ")), "{first}");
    // the last 4 are not handed out on request either
    let all = n.to_string();
    let o = job(&dir, "4", &["run", "--why", "w", "--step", "none", "--eta", "1m", "--mem", "256M", "--threads", &all, "--", "true"]);
    assert!(!o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("kept for the host"), "{}", text(&o));
    assert_eq!(threads_of_a_job(&dir, "4", &["--threads", "3"]), 3);
}

#[test]
fn with_no_host_reserve_only_reserve_threads_is_kept() {
    let n = ncpu();
    let dir = common::tmp("host_reserve/off");
    assert_eq!(threads_of_a_job(&dir, "0", &[]), n - 2);
    let top = text(&job(&dir, "0", &["top"]));
    assert!(!top.contains("kept for the host"), "{top}");
}
