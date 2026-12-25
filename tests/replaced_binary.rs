//! An update replaces the installed `job` while a `job run` of the old file is under way: the start still starts its job.
//! The command is held between its start and its start of the runner by giving it a config file that is a FIFO: it waits there,
//! the test replaces the installed file, then feeds it the config.

#![cfg(target_os = "linux")] // Linux reports a replaced running file as "<path> (deleted)"
mod common;

use job::core::exe::write_exe;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

const CONFIG: &str = "mem_cap = \"12G\"\n";

struct Fx {
    backend: &'static str,
    dir: PathBuf,
    installed: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("replaced_binary").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["install", "state", "work"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let installed = dir.join("install/job");
        write_exe(&installed, std::fs::read(common::job_path()).unwrap(), 0o755).unwrap();
        Fx { backend: "posix", dir, installed }
    }

    /// `job run` of the installed file, `replace` applied to that file while the command is under way.
    fn run_across(&self, replace: impl FnOnce(&Path)) -> Output {
        let config = self.dir.join("config.toml");
        let c = std::ffi::CString::new(config.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
        let mut child: Child = common::isolated(self.installed.to_str().unwrap(), &self.dir)
            .args(["run", "--why", "replaced binary test", "--step", "none", "--eta", "1m", "--mem", "64M", "--queue", "--project", "rstest", "--", "echo", "started after the update"])
            .current_dir(self.dir.join("work"))
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_BACKEND", self.backend)
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "replaced-binary-test")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // opening a FIFO for writing fails until a reader has it open: then the command is running and waits for its config
        let t = Instant::now();
        let mut feed = loop {
            match std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&config) {
                Ok(f) => break f,
                Err(e) => {
                    assert_eq!(e.raw_os_error(), Some(libc::ENXIO), "{e}");
                    assert!(child.try_wait().unwrap().is_none(), "job run ended before it read its config");
                    assert!(t.elapsed() < Duration::from_secs(60), "job run never read its config");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        replace(&self.installed);
        // later readers (the runner) find a plain file; the waiting command keeps the FIFO it has open
        let plain = self.dir.join("config.plain");
        std::fs::write(&plain, CONFIG).unwrap();
        std::fs::rename(&plain, &config).unwrap();
        feed.write_all(CONFIG.as_bytes()).unwrap();
        drop(feed);
        child.wait_with_output().unwrap()
    }

    fn assert_the_job_ran(&self, o: &Output) {
        let (out, err) = (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned());
        assert!(o.status.success(), "job run failed: {out}{err}");
        let id = out.split_whitespace().next().unwrap().to_string();
        let record = self.dir.join("state/jobs").join(format!("{id}.json"));
        let t = Instant::now();
        loop {
            let r: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
            if r["state"] == "done" {
                break;
            }
            assert!(!["failed", "lost", "stopped"].contains(&r["state"].as_str().unwrap()), "{r}");
            assert!(t.elapsed() < Duration::from_secs(60), "the job never ended: {r}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let log = std::fs::read_to_string(self.dir.join("state/logs").join(format!("{id}.log"))).unwrap();
        assert!(log.contains("\nstarted after the update\n"), "{log}");
    }
}

/// A new file written beside the installed one, then renamed over it.
fn new_file_beside(installed: &Path) -> PathBuf {
    let new = installed.with_file_name("job.new");
    write_exe(&new, std::fs::read(common::job_path()).unwrap(), 0o755).unwrap();
    new
}

#[test]
fn a_run_under_way_while_the_binary_is_renamed_over_starts_its_job() {
    let f = Fx::new("rename");
    let o = f.run_across(|p| std::fs::rename(new_file_beside(p), p).unwrap());
    f.assert_the_job_ran(&o);
}

#[test]
fn a_run_under_way_while_the_binary_is_unlinked_and_written_starts_its_job() {
    let f = Fx::new("unlink");
    let o = f.run_across(|p| {
        std::fs::remove_file(p).unwrap();
        write_exe(p, std::fs::read(common::job_path()).unwrap(), 0o755).unwrap();
    });
    f.assert_the_job_ran(&o);
}

/// The same through systemd (the failure as seen: `systemd-run failed: Failed to find executable .../job (deleted)`).
#[test]
fn a_systemd_run_under_way_while_the_binary_is_renamed_over_starts_its_job() {
    if common::skip_without_systemd("a_systemd_run_under_way_while_the_binary_is_renamed_over_starts_its_job") {
        return;
    }
    let mut f = Fx::new("systemd");
    f.backend = "systemd";
    let o = f.run_across(|p| std::fs::rename(new_file_beside(p), p).unwrap());
    f.assert_the_job_ran(&o);
}

/// `job use` and `job update` on a file install: a link to the new version is renamed over the file.
#[test]
fn a_run_under_way_while_a_link_to_a_new_version_takes_its_place_starts_its_job() {
    let f = Fx::new("link");
    let o = f.run_across(|p| {
        let version = new_file_beside(p);
        let link = p.with_file_name(".job-link");
        std::os::unix::fs::symlink(&version, &link).unwrap();
        std::fs::rename(&link, p).unwrap();
    });
    f.assert_the_job_ran(&o);
}

#[test]
fn a_run_under_way_while_the_binary_is_removed_says_so_and_names_the_path() {
    let f = Fx::new("removed");
    let o = f.run_across(|p| std::fs::remove_file(p).unwrap());
    let all = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let path = std::fs::canonicalize(f.dir.join("install")).unwrap().join("job");
    assert!(!o.status.success(), "{all}");
    assert!(all.contains(&format!("the job binary {} was removed", path.display())), "{all}");
    assert!(!all.contains("(deleted)"), "{all}");
}
