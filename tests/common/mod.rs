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
    let dir = PathBuf::from(format!("/dev/shm/jobrs-test-{name}-{}", std::process::id()));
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
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
        let start = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().to_string();
        let mut d: Value = serde_json::from_str(&std::fs::read_to_string(t).unwrap()).unwrap();
        d["pid"] = json!(child.id());
        d["procStart"] = json!(start);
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
