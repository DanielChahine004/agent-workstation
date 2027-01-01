//! A test's own folder, under the build folder's tmp or the system's, removed when the test is done with it (the folders left there reached 8 GB).
//! tests/lint.rs keeps every test on this way in.
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const ROOT: &str = env!("CARGO_TARGET_TMPDIR");

/// Removed, with what is in it, when dropped: keep it alive as long as anything uses a path below it. A test that is failing
/// keeps it for a look and says where.
#[must_use]
pub struct Tmp {
    dir: PathBuf,
    /// The folder this one was made below: it and what is above it stay.
    root: PathBuf,
}

/// A new empty folder `<build tmp>/<pid>-<n>/<rel>`: every call has its own, so no two tests, threads or processes can meet in
/// one. Nothing below the build tmp is shared either: macOS answers "Invalid argument" to a `mkdir` inside a folder that
/// another thread is removing, which a group folder shared between tests was (each guard removes its emptied parents).
pub fn tmp(rel: impl AsRef<Path>) -> Tmp {
    below(PathBuf::from(ROOT), rel.as_ref())
}

/// As [`tmp`], below the system's temporary folder: for a test whose folder must not lie in the checkout, because a file of the
/// checkout is found by a search upwards (a `job run --on` machine refuses a `pixi.toml` at or above the run's folder).
pub fn tmp_outside_checkout(rel: impl AsRef<Path>) -> Tmp {
    below(std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())), rel.as_ref())
}

fn below(root: PathBuf, rel: &Path) -> Tmp {
    assert!(rel.components().next().is_some() && rel.components().all(|c| matches!(c, Component::Normal(_))), "a test folder is named below the build tmp, not {rel:?}");
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = root.join(format!("{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst))).join(rel);
    remove(&dir); // an earlier process with this pid may have failed and kept it
    if let Err(e) = std::fs::create_dir_all(&dir) {
        panic!("cannot make {}: {e}", dir.display());
    }
    Tmp { dir, root }
}

/// One folder for all users in a test process at the same time, removed when the last one drops it (a `static` is never
/// dropped). `fill` runs each time the folder is made anew.
pub fn shared_tmp(slot: &Mutex<Weak<Tmp>>, name: &str, fill: impl FnOnce(&Path)) -> Arc<Tmp> {
    let mut slot = slot.lock().unwrap();
    if let Some(t) = slot.upgrade() {
        return t;
    }
    let t = Arc::new(tmp(name));
    fill(&t);
    *slot = Arc::downgrade(&t);
    t
}

/// A process the test just stopped may still be writing: try for 5 s, then fail with the cause.
fn remove(dir: &Path) {
    let mut last = None;
    for _ in 0..100 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("cannot remove the test folder {}: {}", dir.display(), last.unwrap());
}

impl Drop for Tmp {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("test folder kept for a look: {}", self.dir.display());
            return;
        }
        remove(&self.dir);
        // the group folders above it, once empty
        let mut up = self.dir.parent();
        while let Some(p) = up.filter(|p| *p != self.root) {
            match std::fs::remove_dir(p) {
                Ok(()) => up = p.parent(),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound) => break,
                Err(e) => panic!("cannot remove the empty test folder {}: {e}", p.display()),
            }
        }
    }
}

impl std::ops::Deref for Tmp {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.dir
    }
}

impl AsRef<std::ffi::OsStr> for Tmp {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.dir.as_os_str()
    }
}

impl AsRef<Path> for Tmp {
    fn as_ref(&self) -> &Path {
        &self.dir
    }
}
