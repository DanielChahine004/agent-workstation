//! Shadow mode and the storage views (stage 5, part G). One test in its own process: the shadow flag is process-wide and cannot be
//! cleared. In shadow mode the part reads what Python wrote, writes nothing and runs no scan.

use job::core::config::Config;
use job::core::state::{self, State};
use job::core::{Error, Result};
use job::web::machine::{Scanner, Storage};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Nothing that scans runs in a preview: not `du` of the root, not `du` of the project folders, not a Windows drive.
struct ReadOnly(Arc<AtomicU64>);

impl Scanner for ReadOnly {
    fn du_root(&self) -> Result<(String, String)> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(Error::Other("a shadow server ran du of /".into()))
    }
    fn du_folders(&self, dir: &Path) -> Result<(String, String)> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok((format!("4096\t{}\0", dir.display()), String::new()))
    }
    fn windows(&self, _: &str, _: Option<&str>, _: &(dyn Fn(u64) + Sync)) -> Result<Vec<u8>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(Error::Other("a shadow server scanned a Windows drive".into()))
    }
}

fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap())).collect()
}

#[test]
fn shadow_reads_the_scans_python_wrote_and_runs_and_writes_nothing() {
    job::web::labels::set_main_project(Arc::new(|n| n.to_string())); // no App here: no worktree is mapped to a main project
    let dir: PathBuf = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("shadow-storage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("Code/alpha")).unwrap();
    // what the Python server wrote
    std::fs::write(dir.join("state/du.json"), json!({"t": 1.0e9, "took": 90, "entries": [["/", 1000]], "unreadable": 0}).to_string()).unwrap();
    std::fs::write(dir.join("state/windu-C.json"), json!({"t": 1.0e9, "took": 5.0, "cpu": 2.0, "unreadable": 0, "tree": {"n": "C:", "s": 10}}).to_string()).unwrap();
    let before = tree(&dir.join("state"));
    let env = |k: &str| (k == "HOME").then(|| dir.display().to_string());
    let cfg = Config::parse(None, "test", &env).unwrap();
    let ran = Arc::new(AtomicU64::new(0));
    let s = Arc::new(Storage::new(cfg, State::new(dir.join("state")), dir.clone(), Box::new(ReadOnly(Arc::clone(&ran)))));

    state::set_shadow();
    assert!(state::is_shadow());

    // reads: Python's files are shown as they are
    let d = s.disks().unwrap();
    let block = s.disks_block(&d).unwrap();
    assert_eq!(block["breakdown"]["took"], 90);
    assert_eq!(block["scans"]["C:"], json!({"t": 1.0e9, "took": 5.0, "cpu": 2.0, "unreadable": 0}));
    assert_eq!(s.disk_tree("C:").unwrap().unwrap()["tree"]["n"], "C:");
    // the Workspaces view reads folders; its `du` size poll does not run, and the answer says so
    let ws = s.workspaces().unwrap();
    assert_eq!(ws["sizes"], "preview: not run");
    s.refresh_facts().unwrap();
    assert_eq!(s.workspaces_now().unwrap()["roots"][0]["items"][0]["name"], "alpha");

    // acts: refused, and nothing is run
    for (what, r) in [
        ("du scan", s.du_scan().map(|_| ())),
        ("windows scan", s.win_scan("C:", Some(1), None).map(|_| ())),
        ("windows request", s.request_windu(Some(vec!["C:".into()]))),
    ] {
        assert!(matches!(r, Err(Error::Shadow { .. })), "{what}: {r:?}");
    }
    s.start_loops().unwrap(); // starts no thread: nothing to wait for
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(ran.load(Ordering::SeqCst), 0, "a scan ran in shadow mode");
    assert_eq!(tree(&dir.join("state")), before, "the state folder changed");
}
