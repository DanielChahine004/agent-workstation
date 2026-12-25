//! Named, logged and counted fallbacks. A step that cannot do what was asked fails loudly; the few places where the method
//! calls for a substitute (a damaged progress file read as empty, a memory cap taken from RAM) go through here, so each use
//! is named on stderr and counted.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static COUNT: AtomicU64 = AtomicU64::new(0);
static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Tests only: the fallbacks of the calling thread, which the tests running beside it do not move.
#[cfg(test)]
pub(crate) mod own {
    use std::cell::Cell;
    thread_local!(pub(super) static USED: Cell<u64> = const { Cell::new(0) });
    pub(crate) fn count() -> u64 {
        USED.with(Cell::get)
    }
}

/// Log one use of a fallback on stderr: `job: fallback #N (what): cause; using <substitute>`. Returns N.
pub fn used(what: &str, cause: impl std::fmt::Display, substitute: &str) -> u64 {
    let n = COUNT.fetch_add(1, Ordering::SeqCst) + 1;
    #[cfg(test)]
    own::USED.with(|c| c.set(c.get() + 1));
    eprintln!("job: fallback #{n} ({what}): {cause}; using {substitute}");
    n
}

/// Like [`used`], but logs only the first time `key` is seen in this process. Returns whether it logged.
pub fn used_once(key: &str, what: &str, cause: impl std::fmt::Display, substitute: &str) -> bool {
    let first = SEEN.lock().expect("fallback lock").get_or_insert_with(HashSet::new).insert(format!("{what}\0{key}"));
    if first {
        used(what, cause, substitute);
    }
    first
}

/// An I/O result for a file that may vanish while it is read (a process that exited, a cgroup that was removed). Ok gives
/// `Some`; "not found" and "no such process" give `None` quietly; any other error gives `None` too, logged (once per error kind) and counted.
pub fn gone<T>(r: std::io::Result<T>, what: &str, path: &std::path::Path) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        // fallback: the file vanished while it was read, so its owner is gone
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => None,
        Err(e) => {
            used_once(&format!("{:?}", e.kind()), what, format!("{}: {e}", path.display()), "no reading");
            None
        }
    }
}

/// Fallbacks taken so far in this process.
pub fn count() -> u64 {
    COUNT.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gone_is_quiet_for_a_vanished_file_and_loud_for_any_other_error() {
        let p = std::path::Path::new("/proc/0/none");
        let before = own::count();
        let nf = std::io::Error::from(std::io::ErrorKind::NotFound);
        let srch = std::io::Error::from_raw_os_error(rustix::io::Errno::SRCH.raw_os_error());
        assert_eq!(gone::<u8>(Err(nf), "gone test", p), None);
        assert_eq!(gone::<u8>(Err(srch), "gone test", p), None);
        assert_eq!(gone(Ok(3u8), "gone test", p), Some(3));
        std::thread::spawn(|| used("unit test", "another test's", "nothing")).join().unwrap();
        assert_eq!(own::count(), before, "a vanished file must not count as a fallback");
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(gone::<u8>(Err(denied), "gone test denied", p), None);
        assert!(own::count() > before, "a permission error must be logged and counted");
    }

    #[test]
    fn once_logs_once_per_key_and_counts() {
        let before = count();
        assert!(used_once("file-a", "unit test", "damaged", "empty"));
        assert!(!used_once("file-a", "unit test", "damaged", "empty"));
        assert!(used_once("file-b", "unit test", "damaged", "empty"));
        assert!(count() >= before + 2);
    }
}
