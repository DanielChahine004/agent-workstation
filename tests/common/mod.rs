//! The made-up Claude home of `tests/data/agents/`, copied into `/dev/shm` (a path with no tmp, plan or scratch part, which the
//! Python rules would read as notes), with registry files named by the pids of `sleep` processes this test starts.
#![allow(dead_code)]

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
    let ok = Command::new("systemctl").args(["--user", "show", "-p", "ControlGroup", "--value", "--", "-.slice"]).output().is_ok_and(|o| o.status.success() && !o.stdout.trim_ascii().is_empty());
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
