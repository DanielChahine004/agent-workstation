//! The host reserve (`host_reserve_threads`): threads no job is handed. And a test server (`job serve --port 0`) scans neither the
//! whole disk nor the Windows drives. Each thread test states its
//! machine's CPU count (`JOBRS_TEST_NCPU`), so it gives the same answer on any runner.

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Output, Stdio};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

/// The machine the thread tests state: its CPU count.
const CPUS: u32 = 16;

fn job(dir: &Path, host_reserve: &str, args: &[&str]) -> Output {
    job_on(dir, CPUS, host_reserve, args)
}

fn job_on(dir: &Path, cpus: u32, host_reserve: &str, args: &[&str]) -> Output {
    common::job(dir)
        .args(args)
        .current_dir(dir)
        .env("JOBS_STATE", dir.join("state"))
        .env("JOB_BACKEND", "posix")
        .env("JOBRS_TEST_UNITS", "1")
        .env("JOB_RESERVE", "2")
        .env("JOBRS_TEST_NCPU", cpus.to_string())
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
    let n = CPUS;
    let dir = common::tmp("host_reserve/on");
    assert_eq!(threads_of_a_job(&dir, "4", &[]), n - 4);
    let top = text(&job(&dir, "4", &["top"]));
    let first = top.lines().next().expect("a first line");
    assert!(first.contains(&format!("of {n} threads, 4 kept for the host, load ")), "{first}");
    // the last 4 are not handed out on request either: the job starts, with fewer, and the fallback is named
    let all = n.to_string();
    assert_eq!(threads_of_a_job(&dir, "4", &["--threads", &all]), n - 4);
    let o = job(&dir, "4", &["run", "--wait", "--why", "w", "--step", "none", "--eta", "1m", "--mem", "256M", "--threads", &all, "--", "true"]);
    assert!(o.status.success(), "{}", text(&o));
    let notes: Vec<String> = text(&o).lines().filter(|l| l.contains("kept for the host")).map(String::from).collect();
    assert!(notes.len() == 1 && notes[0].contains("fallback #") && notes[0].contains(&format!("{} threads", n - 4)), "{notes:?}");
    assert_eq!(threads_of_a_job(&dir, "4", &["--threads", "3"]), 3);
}

#[test]
fn with_no_host_reserve_only_reserve_threads_is_kept() {
    let n = CPUS;
    let dir = common::tmp("host_reserve/off");
    assert_eq!(threads_of_a_job(&dir, "0", &[]), n - 2);
    let top = text(&job(&dir, "0", &["top"]));
    assert!(!top.contains("kept for the host"), "{top}");
}

/// A reserve of the machine's whole CPU count or more: one thread is handed out, the clamp is named and counted, and `job top`
/// says how many are really kept.
#[test]
fn a_reserve_as_large_as_the_machine_leaves_a_job_one_thread_and_says_so() {
    // CPUs, host reserve, threads asked beyond the one there is, the reserve that wins (JOB_RESERVE is 2)
    for (cpus, host, kept) in [(4, "4", 4), (3, "4", 4), (2, "0", 2)] {
        let dir = common::tmp(format!("host_reserve/tiny{cpus}"));
        let o = job_on(&dir, cpus, host, &["run", "--wait", "--why", "w", "--step", "none", "--eta", "1m", "--mem", "256M", "--", "sh", "-c", "echo T=$JOB_THREADS"]);
        assert!(o.status.success(), "{}", text(&o));
        let named: Vec<String> = text(&o).lines().filter(|l| l.contains("thread reserve not below the CPU count")).map(String::from).collect();
        let cause = format!("{kept} threads are to stay free, the machine has {cpus}");
        assert!(named.len() == 1 && named[0].contains("fallback #") && named[0].contains(&cause), "{}", text(&o));
        let id = String::from_utf8_lossy(&o.stdout).split_whitespace().next().expect("an id").to_string();
        let log = text(&job_on(&dir, cpus, host, &["logs", &id]));
        assert!(log.lines().any(|l| l == "T=1"), "{log}");
        // only making a job reports it: a command that sizes nothing, or refuses, is not preceded by it
        for args in [&["ls"][..], &["run", "--step", "none", "--eta", "1m", "--", "true"]] {
            let o = job_on(&dir, cpus, host, args);
            assert!(!text(&o).contains("fallback"), "{args:?}: {}", text(&o));
        }
        if host != "0" {
            let top = text(&job_on(&dir, cpus, host, &["top"]));
            let line = format!("of {cpus} threads, {} kept for the host, load ", cpus - 1);
            assert!(top.contains(&line), "{top}");
        }
    }
}

struct Server {
    child: Child,
    dir: common::Tmp,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// A server as a page script that sets no `JOBRS_TEST_UNITS` starts it, with stand-ins that log every program a scan starts.
    /// The stand-in `nice` never lets a `du` of `/` run.
    fn start(name: &str, du_root: bool) -> Server {
        let dir = common::tmp(format!("host_reserve/{name}"));
        for d in ["state", "bin", "home", "small/sub"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let log = dir.join("calls.log");
        let stub = |p: &str, body: String| job::core::exe::write_exe(&dir.join("bin").join(p), format!("#!/bin/sh\n{body}\n"), 0o755).unwrap();
        for p in ["claude", "gh", "ssh", "git", "curl", "powershell.exe"] {
            stub(p, "exit 1".into());
        }
        stub("nice", format!("echo \"nice $*\" >> '{}'\nfor a; do last=$a; done\n[ \"$last\" = / ] && exit 1\nexec /usr/bin/nice \"$@\"", log.display()));
        stub("python", format!("[ \"$2\" = -c ] && {{ echo True; exit 0; }}\necho \"python $*\" >> '{}'\nexit 1", log.display()));
        let mut c = common::job(&dir);
        c.args(["serve", "--port", "0"])
            .env("HOME", dir.join("home"))
            .env("PATH", format!("{}:/usr/bin:/bin", dir.join("bin").display()))
            .env("JOBS_STATE", dir.join("state"))
            .env("JOB_BACKUPS", dir.join("backups"))
            .env("JOB_BACKEND", "posix")
            .env("JOB_UPDATE", "stay")
            .env("JOB_WIN_PYTHON", dir.join("bin/python"))
            .env_remove("JOBRS_TEST_UNITS")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if du_root {
            c.env("JOB_DU_ROOT", dir.join("small"));
        }
        let mut child = c.spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        assert!(first.starts_with("serving on "), "{first:?}");
        Server { child, dir }
    }

    fn calls(&self) -> String {
        match std::fs::read_to_string(self.dir.join("calls.log")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => panic!("cannot read the call log: {e}"),
        }
    }
}

#[test]
fn a_server_on_port_0_scans_neither_the_root_nor_the_windows_drives() {
    let s = Server::start("quiet", false);
    // the scan threads of a server that has them start their first scan at once
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(s.calls(), "");
}

// Linux only: the scan runs GNU `du` and `ionice`; macOS has neither in that form, so there the scan fails and says so
#[cfg(target_os = "linux")]
#[test]
fn a_server_on_port_0_scans_the_made_up_du_root_it_is_given() {
    let s = Server::start("small", true);
    let file = s.dir.join("state/du.json");
    let end = Instant::now() + Duration::from_secs(60);
    while !file.exists() {
        assert!(Instant::now() < end, "no du.json; calls: {}", s.calls());
        std::thread::sleep(Duration::from_millis(100));
    }
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    // the made-up folder is stored as `/`, the shape the page reads
    assert!(v["entries"].as_array().unwrap().iter().any(|e| e[0] == "/"), "{v}");
    let calls = s.calls();
    let small = s.dir.join("small").display().to_string();
    assert!(calls.lines().all(|l| l.ends_with(&small)), "{calls}");
}

/// `job top` of a test run (`JOBRS_TEST_UNITS`) on a systemd machine whose live `jobs.slice` allows `live` and whose test slice
/// `jobrs.slice` allows `test` (as `systemctl show` words it). The stand-in `systemctl` is first on PATH and no user manager is
/// reachable, so no real unit is read or touched.
#[cfg(target_os = "linux")]
fn top_with_slices(name: &str, live: &str, test: &str) -> String {
    let dir = common::tmp(format!("host_reserve/{name}"));
    for d in ["bin", "state", "run"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let body = format!("#!/bin/sh\ncase \"$*\" in\n*'show jobs.slice'*CPUQuotaPerSecUSec*) echo 'CPUQuotaPerSecUSec={live}' ;;\n*'show jobrs.slice'*CPUQuotaPerSecUSec*) echo 'CPUQuotaPerSecUSec={test}' ;;\n*-.slice*) echo / ;;\nesac\n");
    job::core::exe::write_exe(&dir.join("bin/systemctl"), body, 0o755).unwrap();
    let o = common::job(&dir)
        .arg("top")
        .current_dir(&*dir)
        .env("PATH", format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap()))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("JOBRS_TEST_UNITS", "1")
        .env("JOBS_STATE", dir.join("state"))
        .env("JOB_BACKEND", "systemd")
        .env("JOB_RESERVE", "2")
        .env("JOB_HOST_RESERVE", "4")
        .env("JOBRS_TEST_NCPU", "24")
        .output()
        .expect("run job");
    assert!(o.status.success(), "{}", text(&o));
    text(&o)
}

/// The slice checked is the one the run's own environment names: a test run says nothing about the live `jobs.slice`.
#[cfg(target_os = "linux")]
#[test]
fn job_top_reads_only_the_slice_its_environment_names() {
    for test in ["infinity", "20s"] {
        let out = top_with_slices("quota_live_differs", "22s", test);
        assert!(!out.contains("jobs slice CPU quota"), "{out}");
    }
}

/// 24 threads with 4 kept: jobs are sized from 20, so the slice should allow 2000%. A slice allowing more leaves the kept
/// threads unprotected and is to be lowered; one allowing less was made smaller than the plan, so the plan is to follow it
/// (24 - 18 = 6 threads kept).
#[cfg(target_os = "linux")]
#[test]
fn job_top_says_once_when_the_slice_quota_and_the_thread_budget_differ() {
    for (quota, says) in [
        ("22s", ["jobrs.slice allows 2200% CPU, more than the 2000% jobs are sized for (20 threads)", "set CPUQuota=2000%"]),
        ("18s", ["jobrs.slice allows 1800% CPU, less than the 2000% jobs are sized for (20 threads)", "set host_reserve_threads = 6"]),
    ] {
        let out = top_with_slices("quota_differs", "infinity", quota);
        let named: Vec<&str> = out.lines().filter(|l| l.contains("jobs slice CPU quota")).collect();
        assert!(named.len() == 1 && named[0].contains("fallback #") && says.iter().all(|s| named[0].contains(s)), "{out}");
    }
}
