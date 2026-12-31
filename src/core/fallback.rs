//! Named, logged and counted fallbacks. A step that cannot do what was asked fails loudly; the few places where the method
//! calls for a substitute (a damaged progress file read as empty, a memory cap taken from RAM) go through here, so each use
//! is named on stderr and counted. A command that ends by itself prints the first use of each kind (`what`) at once and one
//! line with the number of the later ones at its end ([`sum_repeats`]); elsewhere every use is a line.

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static COUNT: AtomicU64 = AtomicU64::new(0);
static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static TALLY: Mutex<Tally> = Mutex::new(Tally::new(Repeats::Each));

/// What stderr shows of the uses of a kind after its first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repeats {
    /// A line for each.
    Each,
    /// One line at the end with their number.
    Summed,
}

/// The kinds printed so far, in order of first use, each with its uses not yet on stderr. Filled only under [`Repeats::Summed`].
struct Tally {
    repeats: Repeats,
    kinds: Vec<(String, u64)>,
}

impl Tally {
    const fn new(repeats: Repeats) -> Self {
        Tally { repeats, kinds: Vec::new() }
    }

    /// The line for use number `n`, of kind `what`; `None` when it is held for the summary.
    fn line(&mut self, n: u64, what: &str, cause: impl std::fmt::Display, substitute: &str) -> Option<String> {
        if self.repeats == Repeats::Summed {
            if let Some(kind) = self.kinds.iter_mut().find(|k| k.0 == what) {
                kind.1 += 1;
                return None;
            }
            self.kinds.push((what.to_string(), 0));
        }
        Some(format!("job: fallback #{n} ({what}): {cause}; using {substitute}"))
    }

    /// One line per kind with held uses; they are then no longer held.
    fn summary(&mut self) -> Vec<String> {
        self.kinds
            .iter_mut()
            .filter(|k| k.1 > 0)
            .map(|(what, more)| format!("job: fallback ({what}): {} more like it; JOB_FALLBACK_ALL=1 prints each", std::mem::take(more)))
            .collect()
    }
}

/// Repeats are summed while this lives; dropping it (also while a panic unwinds) prints the summary.
#[must_use]
pub struct Summed(());

impl Drop for Summed {
    fn drop(&mut self) {
        flush();
    }
}

/// From now on print only the first use of each kind, and the number of the others when the returned value is dropped. Only
/// for a command that ends by itself: a server's stderr is its log, where each use stays a line.
pub fn sum_repeats() -> Summed {
    TALLY.lock().expect("fallback lock").repeats = Repeats::Summed;
    Summed(())
}

/// Print the summary of the held uses now. Call it before the process ends without dropping [`Summed`] (`exit`, `exec`).
pub fn flush() {
    let lines = TALLY.lock().expect("fallback lock").summary();
    let mut err = std::io::stderr().lock();
    for line in lines {
        // fallback: a closed stderr leaves nowhere to report the failed write
        if writeln!(err, "{line}").is_err() {
            return;
        }
    }
}

/// Tests only: the fallbacks of the calling thread, which the tests running beside it do not move.
#[cfg(test)]
pub(crate) mod own {
    use std::cell::Cell;
    thread_local!(pub(super) static USED: Cell<u64> = const { Cell::new(0) });
    pub(crate) fn count() -> u64 {
        USED.with(Cell::get)
    }
    thread_local!(pub(super) static SAID: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) });
    /// The lines the calling thread put on stderr.
    pub(crate) fn said() -> Vec<String> {
        SAID.with(|s| s.borrow().clone())
    }
}

/// Count one use of a fallback and log it on stderr: `job: fallback #N (what): cause; using <substitute>`, or under
/// [`sum_repeats`], for a kind already printed, only in the summary. Returns N.
pub fn used(what: &str, cause: impl std::fmt::Display, substitute: &str) -> u64 {
    let n = COUNT.fetch_add(1, Ordering::SeqCst) + 1;
    #[cfg(test)]
    own::USED.with(|c| c.set(c.get() + 1));
    let line = TALLY.lock().expect("fallback lock").line(n, what, cause, substitute);
    if let Some(line) = line {
        #[cfg(test)]
        own::SAID.with(|s| s.borrow_mut().push(line.clone()));
        eprintln!("{line}");
    }
    n
}

/// Count `n` uses without a line: the caller says one with [`say_once`] if the substitute changed what it did.
pub fn counted(n: u64) {
    COUNT.fetch_add(n, Ordering::SeqCst);
    #[cfg(test)]
    own::USED.with(|c| c.set(c.get() + n));
}

/// The line of uses already [`counted`], only the first time `key` is seen in this process.
pub fn say_once(key: &str, what: &str, cause: impl std::fmt::Display, substitute: &str) {
    let key = format!("say\0{what}\0{key}");
    // each test is a thread, and says its own line
    #[cfg(test)]
    let key = format!("{key}\0{:?}", std::thread::current().id());
    if SEEN.lock().expect("fallback lock").get_or_insert_with(HashSet::new).insert(key) {
        let line = format!("job: fallback #{} ({what}): {cause}; using {substitute}", count());
        #[cfg(test)]
        own::SAID.with(|s| s.borrow_mut().push(line.clone()));
        eprintln!("{line}");
    }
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

    /// Everything stderr gets for these uses `(kind, cause)`: the lines at once, then the summary.
    fn printed(repeats: Repeats, uses: &[(&str, &str)]) -> Vec<String> {
        let mut t = Tally::new(repeats);
        let mut out: Vec<String> = (1u64..).zip(uses).filter_map(|(n, (what, cause))| t.line(n, what, cause, "none")).collect();
        out.extend(t.summary());
        out
    }

    #[test]
    fn one_use_is_one_line_with_no_summary() {
        assert_eq!(printed(Repeats::Summed, &[("kind a", "x")]), ["job: fallback #1 (kind a): x; using none"]);
    }

    #[test]
    fn forty_uses_of_a_kind_are_the_first_line_and_a_summary_of_39() {
        assert_eq!(
            printed(Repeats::Summed, &[("kind a", "x"); 40]),
            ["job: fallback #1 (kind a): x; using none", "job: fallback (kind a): 39 more like it; JOB_FALLBACK_ALL=1 prints each"]
        );
    }

    #[test]
    fn two_kinds_mixed_are_summed_apart() {
        assert_eq!(
            printed(Repeats::Summed, &[("kind a", "x"), ("kind b", "y"), ("kind a", "z"), ("kind b", "w"), ("kind a", "v")]),
            [
                "job: fallback #1 (kind a): x; using none",
                "job: fallback #2 (kind b): y; using none",
                "job: fallback (kind a): 2 more like it; JOB_FALLBACK_ALL=1 prints each",
                "job: fallback (kind b): 1 more like it; JOB_FALLBACK_ALL=1 prints each",
            ]
        );
    }

    #[test]
    fn without_summing_every_use_is_a_line() {
        assert_eq!(printed(Repeats::Each, &[("kind a", "x"), ("kind a", "z")]), ["job: fallback #1 (kind a): x; using none", "job: fallback #2 (kind a): z; using none"]);
    }

    #[test]
    fn a_summary_is_printed_once_and_later_uses_are_summed_afresh() {
        let mut t = Tally::new(Repeats::Summed);
        assert!(t.line(1, "kind a", "x", "none").is_some());
        assert_eq!(t.line(2, "kind a", "x", "none"), None);
        assert_eq!(t.summary().len(), 1);
        assert!(t.summary().is_empty());
        assert_eq!(t.line(3, "kind a", "x", "none"), None);
        assert_eq!(t.summary(), ["job: fallback (kind a): 1 more like it; JOB_FALLBACK_ALL=1 prints each"]);
    }

    #[test]
    fn every_use_counts_printed_or_not() {
        let (all, mine) = (count(), own::count());
        for _ in 0..40 {
            used("count test", "x", "none");
        }
        assert_eq!(own::count(), mine + 40);
        assert!(count() >= all + 40);
    }
}
