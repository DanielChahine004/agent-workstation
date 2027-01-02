//! A job that waits is held by its own `job _exec` process. When an update replaces the installed `job`, that process moves to
//! the new file (same pid, same place in line), so a fix to the waiting rules reaches the jobs already waiting. A runner whose
//! command runs never moves.

#![cfg(target_os = "linux")] // reads /proc/<pid>/exe
mod common;

use job::core::exe::write_exe;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Room for one job of 800 MB: every later one waits for memory.
const CONFIG: &str = "mem_cap = \"1G\"\n";

struct Fx {
    dir: common::Tmp,
    installed: PathBuf,
    backend: &'static str,
}

impl Drop for Fx {
    fn drop(&mut self) {
        common::kill_processes_in(&self.dir);
    }
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = common::tmp(format!("handover/{name}-{}", std::process::id()));
        for d in ["install", "state", "work"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let installed = dir.join("install/job");
        write_exe(&installed, std::fs::read(common::job_path()).unwrap(), 0o755).unwrap();
        std::fs::write(dir.join("config.toml"), CONFIG).unwrap();
        Fx { dir, installed, backend: "posix" }
    }

    fn job(&self, args: &[&str]) -> String {
        let o = common::isolated(self.installed.to_str().unwrap(), &self.dir)
            .args(args)
            .current_dir(self.dir.join("work"))
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_BACKEND", self.backend)
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "handover-test")
            .output()
            .unwrap();
        let (out, err) = (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned());
        assert!(o.status.success(), "job {args:?} failed: {out}{err}");
        out
    }

    /// Submit a shell script as a job of 800 MB; its id.
    fn submit(&self, script: &str) -> String {
        let out = self.job(&["run", "--why", "handover test", "--step", "none", "--eta", "1m", "--mem", "800M", "--queue", "--project", "handover", "--", "sh", "-c", script]);
        out.split_whitespace().next().unwrap().to_string()
    }

    /// A job that runs until the file `go` is there.
    fn holder(&self) -> String {
        let id = self.submit("while [ ! -e ../go ]; do sleep 0.2; done");
        self.until("the holder to run", || self.rec(&id)["state"] == "running");
        id
    }

    /// A job that notes `name` in the file `order` when it starts.
    fn waiter(&self, name: &str) -> String {
        let id = self.submit(&format!("echo {name} >> ../order; sleep 1"));
        self.until("the waiter to wait", || self.rec(&id)["mem_wait"].is_string());
        id
    }

    fn release(&self) {
        std::fs::write(self.dir.join("go"), "").unwrap();
    }

    fn rec(&self, id: &str) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("state/jobs").join(format!("{id}.json"))).unwrap()).unwrap()
    }

    fn log(&self, id: &str) -> String {
        std::fs::read_to_string(self.dir.join("state/logs").join(format!("{id}.log"))).unwrap()
    }

    fn pid(&self, id: &str) -> u64 {
        self.rec(id)["unit_pid"].as_u64().unwrap()
    }

    /// The inode of the file the job's runner runs.
    fn runs_inode(&self, id: &str) -> u64 {
        std::fs::metadata(format!("/proc/{}/exe", self.pid(id))).unwrap().ino()
    }

    fn installed_inode(&self) -> u64 {
        std::fs::metadata(&self.installed).unwrap().ino()
    }

    /// An update: a new file written beside the installed one and renamed over it.
    fn deploy(&self, body: impl AsRef<[u8]>) {
        let new = self.installed.with_file_name("job.new");
        write_exe(&new, body, 0o755).unwrap();
        std::fs::rename(new, &self.installed).unwrap();
    }

    fn deploy_job(&self) {
        self.deploy(std::fs::read(common::job_path()).unwrap());
    }

    fn until(&self, what: &str, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn ends_as(&self, id: &str, state: &str) {
        self.until(&format!("{id} to be {state}"), || !["starting", "waiting", "running"].contains(&self.rec(id)["state"].as_str().unwrap()));
        assert_eq!(self.rec(id)["state"], state, "{}", self.log(id));
    }
}

/// Longer than two looks of the memory wait (`memcheck::WAIT_S` = 5 s).
const TWO_LOOKS: Duration = Duration::from_secs(12);

#[test]
fn three_waiters_move_to_the_new_binary_once_and_start_in_the_order_they_were_submitted() {
    let f = Fx::new("order");
    f.holder();
    let ids = [f.waiter("first"), f.waiter("second"), f.waiter("third")];
    let pids = ids.each_ref().map(|id| f.pid(id));
    let old = f.installed_inode();
    f.deploy_job();
    let new = f.installed_inode();
    assert_ne!(old, new);
    f.until("every waiter to move", || ids.iter().all(|id| f.runs_inode(id) == new));
    std::thread::sleep(TWO_LOOKS);
    for (id, pid) in ids.iter().zip(pids) {
        let r = f.rec(id);
        assert_eq!((r["handovers"].as_u64(), f.pid(id), r["state"].as_str()), (Some(1), pid, Some("waiting")), "{r}");
        assert_eq!(f.log(id).matches("moving to the updated job binary").count(), 1, "{}", f.log(id));
    }
    f.release();
    for id in &ids {
        f.ends_as(id, "done");
    }
    assert_eq!(std::fs::read_to_string(f.dir.join("order")).unwrap(), "first\nsecond\nthird\n");
}

#[test]
fn a_stop_reaches_a_runner_that_moved() {
    let f = Fx::new("stop");
    f.holder();
    let id = f.waiter("stopped");
    f.deploy_job();
    let new = f.installed_inode();
    f.until("the waiter to move", || f.runs_inode(&id) == new);
    f.until("it to be waiting again", || f.rec(&id)["handovers"] == 1);
    f.job(&["stop", &id]);
    f.ends_as(&id, "stopped");
    assert!(!f.dir.join("order").exists());
}

#[test]
fn a_running_jobs_runner_stays_on_the_binary_it_started_with() {
    let f = Fx::new("running");
    let holder = f.holder();
    let waiter = f.waiter("later");
    let old = f.installed_inode();
    f.deploy_job();
    let new = f.installed_inode();
    f.until("the waiter to move", || f.runs_inode(&waiter) == new);
    std::thread::sleep(TWO_LOOKS);
    assert_eq!(f.runs_inode(&holder), old);
    assert!(f.rec(&holder)["handovers"].is_null());
    f.release();
    f.ends_as(&holder, "done");
}

/// The same in a systemd unit, as on a desktop: the runner is the unit's main process and reads its prefix from its cgroup.
#[test]
fn a_systemd_units_runner_moves_too_and_its_job_runs() {
    if common::skip_without_systemd("a_systemd_units_runner_moves_too_and_its_job_runs") {
        return;
    }
    let mut f = Fx::new("systemd");
    f.backend = "systemd";
    let holder = f.submit("while [ ! -e ../go ]; do sleep 0.2; done");
    f.until("the holder to run", || f.rec(&holder)["state"] == "running");
    // it waits for the holder, not for memory: this machine's jobs slice may have its own cap
    let id = f.job(&["run", "--why", "handover test", "--step", "none", "--eta", "1m", "--mem", "64M", "--queue", "--project", "handover", "--after", &holder, "--", "sh", "-c", "echo moved >> ../order"]);
    let id = id.split_whitespace().next().unwrap();
    f.until("the waiter to wait", || f.rec(id)["state"] == "waiting");
    let pid = f.pid(id);
    f.deploy_job();
    let new = f.installed_inode();
    f.until("the waiter to move", || f.runs_inode(id) == new);
    assert_eq!((f.pid(id), f.rec(id)["handovers"].as_u64()), (pid, Some(1)));
    f.release();
    f.ends_as(id, "done");
    assert_eq!(std::fs::read_to_string(f.dir.join("order")).unwrap(), "moved\n");
}

/// The waiter stays, says why once, and its job runs when there is room.
fn assert_goes_on_with_the_old_binary(name: &str, new_binary: &str, cause: &str) {
    let f = Fx::new(name);
    f.holder();
    let id = f.waiter("kept");
    let old = f.installed_inode();
    f.deploy(new_binary);
    f.until("the failure to be recorded", || f.rec(&id)["handover_failed"].is_object());
    std::thread::sleep(TWO_LOOKS);
    let (r, log) = (f.rec(&id), f.log(&id));
    assert_eq!(f.runs_inode(&id), old);
    assert_eq!((r["state"].as_str(), r["handover_failed"]["count"].as_u64(), r["handovers"].as_u64().unwrap_or(0)), (Some("waiting"), Some(1), 0), "{r}");
    assert!(r["handover_failed"]["why"].as_str().unwrap().contains(cause), "{r}");
    assert_eq!(log.matches("could not move to the updated job binary").count(), 1, "{log}");
    assert!(log.contains(cause), "{log}");
    f.release();
    f.ends_as(&id, "done");
}

#[test]
fn a_new_binary_that_cannot_take_over_leaves_the_waiter_waiting_with_the_cause_in_its_log() {
    assert_goes_on_with_the_old_binary("refused", "#!/bin/sh\necho broken on purpose >&2\nexit 1\n", "broken on purpose");
}

#[test]
fn a_failed_exec_leaves_the_waiter_waiting_with_the_cause_in_its_log() {
    // it answers that it can take over, then stops being executable: the exec itself fails
    assert_goes_on_with_the_old_binary("noexec", "#!/bin/sh\nchmod a-x \"$0\"\necho 1\n", "Permission denied");
}
