//! A test's own folder under the build folder's tmp, removed when the test is done with it (the folders left there reached 8 GB).
//! tests/lint.rs keeps every test on this way in.
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const ROOT: &str = env!("CARGO_TARGET_TMPDIR");

/// Removed, with what is in it, when dropped: keep it alive as long as anything uses a path below it. A test that is failing
/// keeps it for a look and says where.
#[must_use]
pub struct Tmp(PathBuf);

/// The new empty folder `<build tmp>/<rel>`.
pub fn tmp(rel: impl AsRef<Path>) -> Tmp {
    let rel = rel.as_ref();
    assert!(rel.components().next().is_some() && rel.components().all(|c| matches!(c, Component::Normal(_))), "a test folder is named below the build tmp, not {rel:?}");
    let dir = Path::new(ROOT).join(rel);
    remove(&dir);
    for _ in 0..1000 {
        match std::fs::create_dir_all(&dir) {
            Ok(()) => return Tmp(dir),
            // another test just removed the emptied parent folder
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("cannot make {}: {e}", dir.display()),
        }
    }
    panic!("cannot make {}: its parent keeps being removed", dir.display());
}

/// One folder for all users in a test process at the same time, removed when the last one drops it (a `static` is never
/// dropped). `fill` runs each time the folder is made anew; its name is `<name>-<pid>-<n>`.
pub fn shared_tmp(slot: &Mutex<Weak<Tmp>>, name: &str, fill: impl FnOnce(&Path)) -> Arc<Tmp> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let mut slot = slot.lock().unwrap();
    if let Some(t) = slot.upgrade() {
        return t;
    }
    let t = Arc::new(tmp(format!("{name}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst))));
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
            eprintln!("test folder kept for a look: {}", self.0.display());
            return;
        }
        remove(&self.0);
        // the group folders above it, once empty
        let mut up = self.0.parent();
        while let Some(p) = up.filter(|p| *p != Path::new(ROOT)) {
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
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for Tmp {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl AsRef<Path> for Tmp {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}
