//! The made-up Claude home of `tests/data/agents/`, copied into `/dev/shm` (a path with no tmp, plan or scratch part, which the
//! Python rules would read as notes), with registry files named by the pids of `sleep` processes this test starts.
#![allow(dead_code, unused_imports)]

mod tmp;
pub use tmp::{shared_tmp, tmp, tmp_outside_checkout, Tmp};

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

pub const NOW: f64 = 1797402000.0;

pub fn copy_dir(from: &Path, to: &Path, home: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let dest = to.join(&name);
        if p.is_dir() {
            copy_dir(&p, &dest, home);
        } else {
            let text = std::fs::read_to_string(&p).unwrap().replace("@HOME@", &home.to_string_lossy());
            std::fs::write(&dest, text).unwrap();
        }
    }
}

pub fn slug(p: &Path) -> String {
    p.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

pub struct Fixture {
    pub dir: PathBuf,
    pub home: PathBuf,
    pub sleepers: Vec<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for s in &mut self.sleepers {
            let _ = s.kill();
            let _ = s.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The copied home; its sessions are alive as long as the returned value is.
pub fn home_fixture(name: &str) -> Fixture {
    // Linux: /dev/shm; elsewhere the temp folder (macOS: /var/folders/.../T, which has no tmp, plan or scratch part either)
    let base = if cfg!(target_os = "linux") { PathBuf::from("/dev/shm") } else { std::env::temp_dir() };
    let dir = base.join(format!("jobrs-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agents/home"), &home, &home);
    std::fs::create_dir_all(home.join("Code/beta")).unwrap(); // an empty folder: Git keeps none
    let proj = home.join(".claude/projects");
    std::fs::rename(proj.join("_SLUG_"), proj.join(slug(&home.join("Code/alpha")))).unwrap();
    std::fs::rename(proj.join("_SLUGB_"), proj.join(slug(&home.join("Code/beta")))).unwrap();
    let sessions = home.join(".claude/sessions");
    std::fs::write(sessions.join("d.key"), "not a secret").unwrap(); // a registry *.key file: the scan must never open it (made here, not kept in Git)
    let mut templates: Vec<PathBuf> = std::fs::read_dir(&sessions).unwrap().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().ends_with(".json.in")).collect();
    templates.sort();
    let mut sleepers = vec![];
    for t in &templates {
        let child = Command::new("sleep").arg("600").spawn().unwrap();
        let mut d: Value = serde_json::from_str(&std::fs::read_to_string(t).unwrap()).unwrap();
        d["pid"] = json!(child.id());
        // Linux: the kernel start time of the process (the scan tells a reused pid by it); macOS has none to read
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
            d["procStart"] = json!(stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().to_string());
        }
        std::fs::write(sessions.join(format!("{}.json", child.id())), d.to_string()).unwrap();
        std::fs::remove_file(t).unwrap();
        sleepers.push(child);
    }
    Fixture { dir, home, sleepers }
}

/// True, after printing why, when this machine has no systemd user manager the test can use (a CI runner or a container has
/// none): the test then returns early and shows up as skipped in the output, not as a failure.
pub fn skip_without_systemd(test: &str) -> bool {
    let ok = job::core::userbus::command("systemctl").args(["--user", "show", "-p", "ControlGroup", "--value", "--", "-.slice"]).output().is_ok_and(|o| o.status.success() && !o.stdout.trim_ascii().is_empty());
    if !ok {
        eprintln!("skipped {test}: needs a systemd user manager (systemctl --user), and none answers here");
    }
    !ok
}

/// SIGKILL every process whose working folder is below `dir` (the commands a test server started outlive it).
/// Linux reads `/proc/<pid>/cwd`; macOS has no `/proc`, so it asks `lsof -d cwd` (`p<pid>` and `n<path>` lines).
pub fn kill_processes_in(dir: &Path) {
    #[cfg(target_os = "linux")]
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        if std::fs::read_link(e.path().join("cwd")).is_ok_and(|c| c.starts_with(dir)) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("lsof").args(["-d", "cwd", "-Fpn"]).output().expect("run lsof");
        let mut pid = 0;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(p) = line.strip_prefix('p') {
                pid = p.parse::<i32>().expect("lsof prints a pid after p");
            } else if let Some(path) = line.strip_prefix('n') {
                if pid > 0 && Path::new(path).starts_with(dir) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
        }
    }
}

/// Whether the process runs (a zombie, which no one has reaped, does not).
pub fn pid_alive(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists() && std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z "))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("ps").args(["-o", "state=", "-p", &pid.to_string()]).output().expect("run ps");
        let state = String::from_utf8_lossy(&out.stdout);
        !state.trim().is_empty() && !state.trim().starts_with('Z')
    }
}

// Running the built `job`. A test's result must not depend on the owner's ~/.config/job/config.toml, so these are the only
// ways in (tests/lint.rs checks it). Each drops the caller's `JOB_*`, `JOBS_*`, `XDG_CONFIG_HOME` and session id, then names
// a config of the test's own; what a test sets afterwards wins.

/// The built binary as a path (an argument of another program, `Posix::new`); spawn it with `job` or `job_in_home`.
pub fn job_path() -> &'static str {
    env!("CARGO_BIN_EXE_job")
}

fn without_the_callers_settings(program: &str) -> Command {
    let mut c = Command::new(program);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("JOB_") || k.starts_with("JOBS_") || k == "XDG_CONFIG_HOME" || k == "CLAUDE_CODE_SESSION_ID" {
            c.env_remove(k);
        }
    }
    // a result must not depend on how full this machine's disks are; the disk floor's own tests set it again
    c.env("JOB_DISK_FLOOR", "0").env("JOB_DISK_WARN", "0");
    // no test asks a dashboard of this machine for its CPU reading; the tests of that path set it to 0
    c.env("JOB_CORES_LOCAL", "1");
    c
}

/// `program` (which runs `job` itself) with `JOB_CONFIG` = `dir/config.toml`: missing unless the test writes it.
pub fn isolated(program: &str, dir: &Path) -> Command {
    let mut c = without_the_callers_settings(program);
    c.env("JOB_CONFIG", dir.join("config.toml"));
    c
}

/// `job` with `JOB_CONFIG` = `dir/config.toml`.
pub fn job(dir: &Path) -> Command {
    isolated(job_path(), dir)
}

/// `job` with a scratch HOME and no `JOB_CONFIG`: it reads (and `install` writes) `home/.config/job/config.toml`.
pub fn job_in_home(home: &Path) -> Command {
    let mut c = without_the_callers_settings(job_path());
    c.env("HOME", home);
    c
}
