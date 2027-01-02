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
    /// Variables set on every command of this fixture.
    env: Vec<(&'static str, String)>,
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
        Fx { dir, installed, backend: "posix", env: vec![] }
    }

    fn command(&self, program: &str, args: &[&str]) -> std::process::Command {
        let mut c = common::isolated(program, &self.dir);
        c.args(args)
            .current_dir(self.dir.join("work"))
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_BACKEND", self.backend)
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "handover-test");
        c.envs(self.env.iter().map(|(k, v)| (k, v)));
        c
    }

    fn job(&self, args: &[&str]) -> String {
        self.run_in(&self.dir.join("work"), args)
    }

    fn run_in(&self, cwd: &std::path::Path, args: &[&str]) -> String {
        let o = self.command(self.installed.to_str().unwrap(), args).current_dir(cwd).output().unwrap();
        let (out, err) = (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned());
        assert!(o.status.success(), "job {args:?} failed: {out}{err}");
        out
    }

    /// Submit a shell script as a job of 800 MB; its id.
    fn submit(&self, script: &str) -> String {
        self.submit_with(&self.dir.join("work"), &["--mem", "800M"], script)
    }

    fn submit_with(&self, cwd: &std::path::Path, extra: &[&str], script: &str) -> String {
        let mut args = vec!["run", "--why", "handover test", "--step", "none", "--eta", "1m", "--queue", "--project", "handover"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--", "sh", "-c", script]);
        self.run_in(cwd, &args).split_whitespace().next().unwrap().to_string()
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

    fn order(&self) -> String {
        std::fs::read_to_string(self.dir.join("order")).unwrap_or_default()
    }

    fn until(&self, what: &str, f: impl Fn() -> bool) {
        self.until_within(Duration::from_secs(60), what, f)
    }

    fn until_within(&self, limit: Duration, what: &str, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < limit, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn ends_as(&self, id: &str, state: &str) {
        self.until(&format!("{id} to be {state}"), || !["starting", "waiting", "queued", "running"].contains(&self.rec(id)["state"].as_str().unwrap()));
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
fn assert_goes_on_with_the_old_binary(name: &str, new_binary: impl Fn(&Fx) -> String, cause: &str) {
    let f = Fx::new(name);
    f.holder();
    let id = f.waiter("kept");
    let old = f.installed_inode();
    f.deploy(new_binary(&f));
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
    assert_goes_on_with_the_old_binary("refused", |_| "#!/bin/sh\necho broken on purpose >&2\nexit 1\n".into(), "broken on purpose");
}

#[test]
fn a_failed_exec_leaves_the_waiter_waiting_with_the_cause_in_its_log() {
    // it answers that it can take over and takes its interpreter away: the file is the one asked, and the exec itself fails
    let script = |f: &Fx| {
        let interpreter = f.dir.join("interpreter");
        std::os::unix::fs::symlink("/bin/sh", &interpreter).unwrap();
        format!("#!{i}\nrm '{i}'\necho 1\n", i = interpreter.display())
    };
    assert_goes_on_with_the_old_binary("noexec", script, "No such file or directory");
}

/// A GPU job past the memory check keeps its runner: checking memory again could take it out of the GPU line.
#[test]
fn jobs_admitted_to_memory_and_queued_for_the_gpu_do_not_move_and_keep_their_order() {
    let mut f = Fx::new("gpu");
    // a stand-in GPU, in use while `gpu_busy` is there
    let bin = f.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let busy = f.dir.join("gpu_busy");
    std::fs::write(&busy, "").unwrap();
    let smi = format!("#!/bin/sh\ncase \"$1\" in\n--query-compute-apps=*) if [ -e '{}' ]; then echo 1; fi ;;\n*) echo 0 ;;\nesac\n", busy.display());
    write_exe(&bin.join("nvidia-smi"), smi, 0o755).unwrap();
    f.env.push(("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())));
    let work = f.dir.join("work");
    let done = f.submit_with(&work, &["--mem", "64M"], "true");
    f.ends_as(&done, "done");
    let first = f.submit_with(&work, &["--mem", "64M", "--gpu", "--after", &done], "echo first >> ../order; sleep 1");
    f.until("the first to queue for the GPU", || f.rec(&first)["state"] == "queued");
    let second = f.submit_with(&work, &["--mem", "64M", "--gpu"], "echo second >> ../order");
    f.until("the second to queue for the GPU", || f.rec(&second)["state"] == "queued");
    f.holder();
    let control = f.waiter("control");
    let old = f.installed_inode();
    f.deploy_job();
    let new = f.installed_inode();
    f.until("the memory waiter to move", || f.runs_inode(&control) == new);
    std::thread::sleep(TWO_LOOKS);
    for id in [&first, &second] {
        let r = f.rec(id);
        assert_eq!((f.runs_inode(id), r["handovers"].as_u64(), r["state"].as_str()), (old, None, Some("queued")), "{r}");
    }
    std::fs::remove_file(busy).unwrap();
    f.ends_as(&first, "done");
    f.ends_as(&second, "done");
    assert_eq!(f.order(), "first\nsecond\n");
}

/// `job stop` from a terminal marks nothing on the record: only its signal says so. The log is made a FIFO, which holds the
/// runner where it writes "moving", after it has decided to move and before it execs.
#[test]
fn a_stop_sent_between_the_check_and_the_exec_stops_the_job() {
    let f = Fx::new("window");
    f.holder();
    let id = f.waiter("never");
    stop_between_check_and_exec(&f, &id);
}

/// Deploys this `job`, holds the waiter `id` between its check and its exec, stops it there and lets it go on.
fn stop_between_check_and_exec(f: &Fx, id: &str) {
    let log = f.dir.join("state/logs").join(format!("{id}.log"));
    let (aside, fifo) = (log.with_extension("aside"), log.with_extension("fifo"));
    std::fs::rename(&log, &aside).unwrap();
    let c = std::ffi::CString::new(log.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
    f.deploy_job();
    f.until("the move to be under way", || f.rec(id)["handovers"] == 1);
    std::thread::sleep(Duration::from_millis(500));
    let mut stop = f.command(common::job_path(), &["stop", id]).stdout(std::process::Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    std::fs::rename(&log, &fifo).unwrap();
    std::fs::rename(&aside, &log).unwrap();
    // opening to read lets the runner's open return; it writes its line and goes on
    let line = std::fs::read_to_string(&fifo).unwrap();
    assert!(line.contains("moving to the updated job binary"), "{line}");
    assert!(stop.wait().unwrap().success());
    f.ends_as(id, "stopped");
    assert_eq!(f.order(), "", "the command never started");
}

/// A moved runner has passed the checks of its start already: a folder or a drive that is away for a moment at the deploy
/// must not put it back to held. A runner that moved before its first check still makes it.
#[test]
fn a_moved_waiter_is_not_checked_again_until_it_starts() {
    let f = Fx::new("preflight");
    let work = f.dir.join("work");
    for d in ["checked", "unchecked"] {
        std::fs::create_dir_all(work.join(d)).unwrap();
    }
    let holder = f.holder();
    let checked = f.submit_with(&work.join("checked"), &["--mem", "800M"], "echo checked >> ../../order");
    f.until("it to wait for memory", || f.rec(&checked)["mem_wait"].is_string());
    let unchecked = f.submit_with(&work.join("unchecked"), &["--mem", "64M", "--after", &holder], "true");
    f.until("it to wait for the holder", || f.rec(&unchecked)["after_wait"].is_string());
    std::fs::rename(work.join("checked"), work.join("checked.away")).unwrap();
    std::fs::rename(work.join("unchecked"), work.join("unchecked.away")).unwrap();
    f.deploy_job();
    let new = f.installed_inode();
    f.until("both to move", || [&checked, &unchecked].iter().all(|id| f.rec(id)["state"] != "waiting" || f.runs_inode(id) == new));
    std::thread::sleep(TWO_LOOKS);
    assert_eq!(f.rec(&checked)["state"], "waiting", "{}", f.rec(&checked));
    std::fs::rename(work.join("checked.away"), work.join("checked")).unwrap();
    f.release();
    f.ends_as(&checked, "done");
    f.until("the other to be put back", || f.rec(&unchecked)["state"] != "waiting");
    assert_eq!(f.rec(&unchecked)["state"], "held", "{}", f.rec(&unchecked));
    assert_eq!(f.order(), "checked\n");
}

/// A stand-in that cannot take over the first time it is asked and is this `job` afterwards.
#[test]
fn a_new_binary_refused_once_is_asked_again_and_takes_over() {
    let mut f = Fx::new("retry");
    f.env.push(("JOBRS_TEST_HANDOVER_RETRY", "1".into()));
    f.holder();
    let id = f.waiter("retried");
    let real = f.dir.join("install/job.real");
    write_exe(&real, std::fs::read(common::job_path()).unwrap(), 0o755).unwrap();
    let mark = f.dir.join("asked");
    f.deploy(format!("#!/bin/sh\nif [ ! -e '{m}' ]; then : > '{m}'; echo not yet >&2; exit 1; fi\nexec '{r}' \"$@\"\n", m = mark.display(), r = real.display()));
    let new = std::fs::metadata(&real).unwrap().ino();
    f.until("the second try", || f.runs_inode(&id) == new);
    let r = f.rec(&id);
    assert_eq!((r["handover_failed"]["count"].as_u64(), r["handovers"].as_u64()), (Some(1), Some(1)), "{r}");
    f.release();
    f.ends_as(&id, "done");
}

#[test]
fn a_new_binary_refused_twice_is_not_asked_a_third_time() {
    let mut f = Fx::new("twice");
    f.env.push(("JOBRS_TEST_HANDOVER_RETRY", "1".into()));
    f.holder();
    let id = f.waiter("kept");
    f.deploy("#!/bin/sh\necho broken on purpose >&2\nexit 1\n");
    f.until("two tries", || f.rec(&id)["handover_failed"]["count"] == 2);
    std::thread::sleep(TWO_LOOKS);
    let log = f.log(&id);
    assert_eq!((log.matches("(tries again in 1s)").count(), log.matches("(final for this file)").count()), (1, 1), "{log}");
    assert_eq!(f.rec(&id)["handover_failed"]["count"], 2, "{}", f.log(&id));
    f.release();
    f.ends_as(&id, "done");
}

#[test]
fn a_move_that_cannot_be_written_to_the_log_is_not_counted() {
    let f = Fx::new("nolog");
    f.holder();
    let id = f.waiter("unlogged");
    let log = f.dir.join("state/logs").join(format!("{id}.log"));
    let aside = log.with_extension("aside");
    std::fs::rename(&log, &aside).unwrap();
    std::fs::create_dir(&log).unwrap();
    let old = f.installed_inode();
    f.deploy_job();
    f.until("the failure to be recorded", || f.rec(&id)["handover_failed"].is_object());
    let r = f.rec(&id);
    assert_eq!((r["handovers"].as_u64(), f.runs_inode(&id)), (None, old), "{r}");
    std::fs::remove_dir(&log).unwrap();
    std::fs::rename(&aside, &log).unwrap();
    f.release();
    f.ends_as(&id, "done");
}

/// A waiter for a slot, and one that holds a slot while it waits for memory: both move and keep what they had.
#[test]
fn slot_waiters_move_and_keep_their_slot_and_place() {
    let f = Fx::new("slots");
    std::fs::write(f.dir.join("config.toml"), format!("{CONFIG}[slots.build]\ncount = 1\n")).unwrap();
    f.holder();
    let work = f.dir.join("work");
    let holds = f.submit_with(&work, &["--mem", "800M", "--slot", "build"], "echo holds >> ../order; sleep 1");
    f.until("it to wait for memory", || f.rec(&holds)["mem_wait"].is_string());
    let queued = f.submit_with(&work, &["--mem", "64M", "--slot", "build"], "echo queued >> ../order");
    f.until("it to wait for the slot", || f.rec(&queued)["slot_wait"].is_string());
    let had = f.rec(&holds)["slot_held"].clone();
    let old = f.installed_inode();
    // the slot is renamed in the config while they wait: a successor could not give it to them, so they keep their runners
    let config = std::fs::read_to_string(f.dir.join("config.toml")).unwrap();
    std::fs::write(f.dir.join("config.toml"), config.replace("slots.build", "slots.other")).unwrap();
    f.deploy_job();
    f.until("both refusals", || [&holds, &queued].iter().all(|id| f.rec(id)["handover_failed"].is_object()));
    for id in [&holds, &queued] {
        let r = f.rec(id);
        assert_eq!((f.runs_inode(id), r["handovers"].as_u64(), r["state"].as_str()), (old, None, Some("waiting")), "{r}");
        assert!(r["handover_failed"]["why"].as_str().unwrap().contains("no slot named \"build\""), "{r}");
    }
    std::fs::write(f.dir.join("config.toml"), config).unwrap();
    f.deploy_job();
    let new = f.installed_inode();
    f.until("both to move", || [&holds, &queued].iter().all(|id| f.runs_inode(id) == new));
    std::thread::sleep(TWO_LOOKS);
    assert_eq!(f.rec(&holds)["slot_held"], had);
    assert!(f.rec(&queued)["slot_wait"].is_string(), "{}", f.rec(&queued));
    f.release();
    f.ends_as(&holds, "done");
    f.ends_as(&queued, "done");
    assert_eq!(f.order(), "holds\nqueued\n");
}

/// A count cut in the config leaves a job holding a slot that is not there.
#[test]
fn a_held_slot_number_the_config_no_longer_has_is_refused() {
    let f = Fx::new("cut");
    let config = |count: u32| std::fs::write(f.dir.join("config.toml"), format!("{CONFIG}[slots.build]\ncount = {count}\n")).unwrap();
    config(2);
    f.holder();
    let work = f.dir.join("work");
    let ids = [(); 2].map(|()| {
        let id = f.submit_with(&work, &["--mem", "800M", "--slot", "build"], "true");
        f.until("it to wait for memory", || f.rec(&id)["mem_wait"].is_string());
        id
    });
    let second = &ids[1];
    assert_eq!(f.rec(second)["slot_held"][0]["index"], 1);
    let asked = || f.command(f.installed.to_str().unwrap(), &["_handover", second]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&asked().stdout), "1\n");
    config(1);
    let o = asked();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && err.contains("build slot number 1"), "{:?} {err}", o.status);
    f.release();
    for id in &ids {
        f.ends_as(id, "done");
    }
}

#[test]
fn a_removed_binary_is_said_once_and_counted() {
    let f = Fx::new("removed");
    f.holder();
    let id = f.waiter("kept");
    std::fs::remove_file(&f.installed).unwrap();
    f.until("the failure to be recorded", || f.rec(&id)["handover_failed"].is_object());
    std::thread::sleep(TWO_LOOKS);
    let (r, log) = (f.rec(&id), f.log(&id));
    assert_eq!((r["state"].as_str(), r["handover_failed"]["count"].as_u64()), (Some("waiting"), Some(1)), "{r}");
    assert!(r["handover_failed"]["why"].as_str().unwrap().contains("was removed"), "{r}");
    assert_eq!(log.matches("was removed").count(), 1, "{log}");
    f.deploy_job();
    f.release();
    f.ends_as(&id, "done");
}

#[test]
fn twenty_waiters_move_once_each_and_start_once_each_in_order() {
    let f = Fx::new("twenty");
    f.holder();
    let names: Vec<String> = (1..=20).map(|n| format!("w{n:02}")).collect();
    let ids: Vec<String> = names
        .iter()
        .map(|name| {
            let id = f.submit(&format!("echo {name} >> ../order; sleep 0.2"));
            f.until("the waiter to wait", || f.rec(&id)["mem_wait"].is_string());
            id
        })
        .collect();
    f.deploy_job();
    let new = f.installed_inode();
    f.until("every waiter to move", || ids.iter().all(|id| f.runs_inode(id) == new));
    f.release();
    // one fits at a time, and each looks every 5 s
    f.until_within(Duration::from_secs(300), "every waiter to end", || ids.iter().all(|id| f.rec(id)["state"] == "done"));
    assert_eq!(f.order(), names.iter().map(|n| format!("{n}\n")).collect::<String>());
    for id in &ids {
        assert_eq!((f.rec(id)["handovers"].as_u64(), f.log(id).matches("moving to the updated").count()), (Some(1), 1), "{}", f.log(id));
    }
}

/// A stand-in whose question hangs; it notes in `asked` that it was asked.
fn hanging(asked: &std::path::Path) -> String {
    format!("#!/bin/sh\n: > '{}'\nexec sleep 60\n", asked.display())
}

/// A rollback renamed in while the new file is asked must not be run unasked.
#[test]
fn a_file_renamed_in_while_the_new_one_is_asked_is_not_run_unasked() {
    let f = Fx::new("swapped");
    f.holder();
    let id = f.waiter("kept");
    let old = f.installed_inode();
    let (older, asked) = (f.dir.join("install/older"), f.dir.join("older_ran"));
    write_exe(&older, format!("#!/bin/sh\necho \"$1\" >> '{}'\nexit 1\n", asked.display()), 0o755).unwrap();
    f.deploy(format!("#!/bin/sh\nmv '{}' \"$0\"\necho 1\n", older.display()));
    f.until("the older build to be asked and refused", || f.rec(&id)["handover_failed"].is_object());
    assert_eq!(std::fs::read_to_string(&asked).unwrap(), "_handover\n");
    assert_eq!((f.runs_inode(&id), f.rec(&id)["handovers"].as_u64()), (old, None), "{}", f.log(&id));
    f.release();
    f.ends_as(&id, "done");
}

/// `job use` and the automatic update rename a new link over the install path. The runner of a kept version follows that
/// link; one started from elsewhere (a build under work) keeps to its own file.
#[test]
fn a_runner_of_a_job_use_install_follows_the_switched_link() {
    let mut f = Fx::new("jobuse");
    let versions = f.dir.join("versions");
    let job = std::fs::read(common::job_path()).unwrap();
    for v in ["v1", "v2"] {
        std::fs::create_dir_all(versions.join(v)).unwrap();
        write_exe(&versions.join(v).join("job"), &job, 0o755).unwrap();
    }
    std::fs::remove_file(&f.installed).unwrap();
    std::os::unix::fs::symlink(versions.join("v1/job"), &f.installed).unwrap();
    std::fs::write(f.dir.join("install.json"), serde_json::json!({"kind": "posix", "exe": f.installed, "pids": [], "units": []}).to_string()).unwrap();
    f.env.push(("JOB_VERSIONS_DIR", versions.display().to_string()));
    f.holder();
    let id = f.waiter("switched");
    let dev = f.dir.join("dev/job");
    std::fs::create_dir_all(dev.parent().unwrap()).unwrap();
    write_exe(&dev, &job, 0o755).unwrap();
    let o = f.command(dev.to_str().unwrap(), &["run", "--why", "handover test", "--step", "none", "--eta", "1m", "--queue", "--project", "handover", "--mem", "800M", "--", "true"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let other = String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap().to_string();
    f.until("the other to wait", || f.rec(&other)["mem_wait"].is_string());
    let link = f.installed.with_file_name(".job-link");
    std::os::unix::fs::symlink(versions.join("v2/job"), &link).unwrap();
    std::fs::rename(link, &f.installed).unwrap();
    let new = f.installed_inode();
    f.until("the waiter to move", || f.runs_inode(&id) == new);
    std::thread::sleep(TWO_LOOKS);
    assert_eq!(f.runs_inode(&other), std::fs::metadata(&dev).unwrap().ino());
    f.release();
    f.ends_as(&id, "done");
}

/// A question that hung leaves the threads that read its answer: none of them may take a stop sent to the runner.
#[test]
fn a_stop_is_not_taken_by_a_thread_a_hung_question_left_behind() {
    let f = Fx::new("reader");
    f.holder();
    let id = f.waiter("never");
    // the sleeper leaves the probe's process group and holds its output open, so the readers live on
    f.deploy("#!/bin/sh\nsetsid sleep 60 &\nexit 0\n");
    f.until("the question to be given up", || f.rec(&id)["handover_failed"].is_object());
    stop_between_check_and_exec(&f, &id);
}

#[test]
fn a_question_with_no_answer_is_given_up_after_10_s() {
    let f = Fx::new("cap");
    f.holder();
    let id = f.waiter("kept");
    let asked = f.dir.join("asked");
    f.deploy(hanging(&asked));
    f.until("the question", || asked.exists());
    let t = Instant::now();
    f.until_within(Duration::from_secs(20), "it to be given up", || f.rec(&id)["handover_failed"].is_object());
    assert!(t.elapsed() >= Duration::from_secs(9), "given up after {:?}", t.elapsed());
    f.release();
    f.ends_as(&id, "done");
}

#[test]
fn a_stop_while_the_new_binary_does_not_answer_ends_the_job_at_once() {
    let f = Fx::new("hung");
    f.holder();
    let id = f.waiter("never");
    let asked = f.dir.join("asked");
    f.deploy(hanging(&asked));
    f.until("the question", || asked.exists());
    let t = Instant::now();
    let mut stop = f.command(common::job_path(), &["stop", &id]).stdout(std::process::Stdio::null()).spawn().unwrap();
    f.ends_as(&id, "stopped");
    assert!(t.elapsed() < Duration::from_secs(8), "the stop took {:?}", t.elapsed());
    assert!(stop.wait().unwrap().success());
    assert!(f.rec(&id)["handover_failed"].is_null(), "{}", f.rec(&id));
}

#[test]
fn a_pause_while_the_new_binary_is_asked_is_no_failed_try() {
    let f = Fx::new("paused");
    f.holder();
    let id = f.waiter("paused");
    let asked = f.dir.join("asked");
    let real = f.dir.join("install/job.real");
    write_exe(&real, std::fs::read(common::job_path()).unwrap(), 0o755).unwrap();
    // hangs the first time, is this `job` afterwards
    f.deploy(format!("#!/bin/sh\nif [ ! -e '{m}' ]; then : > '{m}'; exec sleep 60; fi\nexec '{r}' \"$@\"\n", m = asked.display(), r = real.display()));
    f.until("the question", || asked.exists());
    f.job(&["pause", &id]);
    std::thread::sleep(Duration::from_secs(32));
    f.job(&["resume", &id]);
    let new = std::fs::metadata(&real).unwrap().ino();
    f.until("the next try", || f.runs_inode(&id) == new);
    assert!(f.rec(&id)["handover_failed"].is_null(), "{}", f.rec(&id));
    f.release();
    f.ends_as(&id, "done");
}

/// A file system hands a freed inode number to the next file, so a file is more than its device and inode.
#[test]
fn a_good_build_in_the_inode_of_a_refused_file_is_asked() {
    let f = Fx::new("inode");
    f.holder();
    let id = f.waiter("later");
    f.deploy("#!/bin/sh\necho broken on purpose >&2\nexit 1\n");
    f.until("the refusal", || f.rec(&id)["handover_failed"].is_object());
    let refused = f.installed_inode();
    // written in place: the same device and inode
    write_exe(&f.installed, std::fs::read(common::job_path()).unwrap(), 0o755).unwrap();
    assert_eq!(f.installed_inode(), refused);
    f.until("the waiter to move", || f.runs_inode(&id) == refused);
    f.release();
    f.ends_as(&id, "done");
}
