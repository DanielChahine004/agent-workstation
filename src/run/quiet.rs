//! The idle mark: a running job whose processes used under 1 % of one core for a stretch is marked with what its lowest
//! process waits on. A fact on the record and card; nothing is stopped or paused by it.

use super::ptable::{self, Proc};
use crate::core::Result;

/// The record key: `{"since": epoch seconds, "waits_on": WaitsOn::word}`.
pub const IDLE_KEY: &str = "idle";
/// The share of one core under which a job does not count as working.
const WORKING: f64 = 0.01;
/// A longer gap between two looks (the PC slept, the job was frozen) says nothing about the job: the count starts again.
const MAX_GAP_S: f64 = 60.0;

/// What the lowest process of a job waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitsOn {
    Lock,
    Child,
    Network,
    Sleep,
    Unknown,
}

impl WaitsOn {
    pub const ALL: [WaitsOn; 5] = [WaitsOn::Lock, WaitsOn::Child, WaitsOn::Network, WaitsOn::Sleep, WaitsOn::Unknown];

    /// The word a record holds.
    pub const fn word(self) -> &'static str {
        match self {
            WaitsOn::Lock => "lock",
            WaitsOn::Child => "child",
            WaitsOn::Network => "network",
            WaitsOn::Sleep => "sleep",
            WaitsOn::Unknown => "unknown",
        }
    }

    pub fn parse(word: &str) -> Option<WaitsOn> {
        WaitsOn::ALL.into_iter().find(|w| w.word() == word)
    }

    /// The words of the card.
    pub const fn text(self) -> &'static str {
        match self {
            WaitsOn::Lock => "lock file",
            WaitsOn::Child => "child wait",
            WaitsOn::Network => "network",
            WaitsOn::Sleep => "sleep",
            WaitsOn::Unknown => "unknown",
        }
    }

    /// From a `/proc/PID/wchan` text, the kernel function the process sleeps in. A wait that could be on anything (poll,
    /// futex, pipe) is unknown.
    pub fn from_wchan(f: &str) -> WaitsOn {
        match f {
            "locks_lock_inode_wait" | "flock_lock_inode_wait" | "fcntl_setlk" | "do_lock_file_wait" => WaitsOn::Lock,
            "do_wait" | "do_wait4" => WaitsOn::Child,
            "hrtimer_nanosleep" | "do_nanosleep" | "common_nsleep" => WaitsOn::Sleep,
            "sk_wait_data" | "inet_csk_accept" | "inet_csk_wait_for_connect" | "wait_woken" | "__skb_wait_for_more_packets" => WaitsOn::Network,
            _ => WaitsOn::Unknown,
        }
    }
}

/// The CPU readings of one job, in the order taken.
#[derive(Debug, Default)]
pub struct Quiet {
    last: Option<(f64, u64)>,
    since: Option<f64>,
}

impl Quiet {
    pub fn reset(&mut self) {
        *self = Quiet::default();
    }

    /// One reading at `t` (seconds) of the CPU used so far. Returns since when the job has not worked, or None if it
    /// worked between this reading and the last (or there is no last one).
    pub fn sample(&mut self, t: f64, cpu_usec: u64) -> Option<f64> {
        if let Some((t0, c0)) = self.last {
            let dt = t - t0;
            // a total that fell (an ended process left the reading) counts as no use
            if dt > MAX_GAP_S || (cpu_usec.saturating_sub(c0) as f64) >= WORKING * dt * 1e6 {
                self.since = None;
            } else {
                self.since.get_or_insert(t0);
            }
        }
        self.last = Some((t, cpu_usec));
        self.since
    }
}

/// The deepest process at or below `root`; of equals, the youngest pid. None when `root` is gone.
pub fn lowest(all: &[Proc], root: i32) -> Option<i32> {
    let live = |pid: i32| all.iter().any(|p| p.pid == pid && !ptable::is_zombie(p));
    let depth = |mut pid: i32| {
        let mut d = 0;
        while pid != root && d <= all.len() {
            let Some(p) = all.iter().find(|p| p.pid == pid) else { break };
            pid = p.ppid;
            d += 1;
        }
        d
    };
    let mut tree = ptable::descendants(all, root);
    tree.push(root);
    tree.into_iter().filter(|p| live(*p)).max_by_key(|p| (depth(*p), *p))
}

/// What the lowest process below the command waits on now.
pub fn waits_on(command_pid: i32) -> Result<WaitsOn> {
    let Some(pid) = lowest(&ptable::snapshot()?, command_pid) else { return Ok(WaitsOn::Unknown) };
    // macOS has no /proc to read it from
    if !cfg!(target_os = "linux") {
        return Ok(WaitsOn::Unknown);
    }
    match std::fs::read_to_string(format!("/proc/{pid}/wchan")) {
        Ok(f) => Ok(WaitsOn::from_wchan(&f)),
        // fallback: a process that ended, or that the kernel does not let be read, shows as unknown on the card
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => Ok(WaitsOn::Unknown),
        Err(e) => Err(crate::core::Error::io("read", std::path::Path::new(&format!("/proc/{pid}/wchan")), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values: the spec's rule, under 1 % of one core (10 000 usec a second), on a fixture clock.
    #[test]
    fn quiet_counts_from_the_first_idle_reading_and_work_ends_it() {
        let mut q = Quiet::default();
        assert_eq!(q.sample(0.0, 5_000_000), None);
        // 0.5 % of a core
        for i in 1..=18 {
            assert_eq!(q.sample(f64::from(i) * 10.0, 5_000_000 + i as u64 * 50_000), Some(0.0), "at {i}0 s");
        }
        // 2 % of a core: working
        assert_eq!(q.sample(190.0, 5_900_000 + 200_000), None);
        assert_eq!(q.sample(200.0, 6_100_000), Some(190.0));
        // the PC slept: nothing is known about the hour
        assert_eq!(q.sample(3800.0, 6_100_000), None);
    }

    #[test]
    fn the_waits_the_kernel_names() {
        for (f, w) in [("locks_lock_inode_wait", WaitsOn::Lock), ("do_wait", WaitsOn::Child), ("hrtimer_nanosleep", WaitsOn::Sleep), ("sk_wait_data", WaitsOn::Network), ("futex_do_wait", WaitsOn::Unknown), ("0", WaitsOn::Unknown)] {
            assert_eq!(WaitsOn::from_wchan(f), w, "{f}");
        }
    }

    #[test]
    fn the_lowest_process_is_the_deepest() {
        let p = |pid, ppid| Proc { pid, ppid, state: 'S', cpu_usec: 0, rss: 0, start: String::new(), sid: None };
        let all = [p(10, 1), p(11, 10), p(12, 11), p(20, 10)];
        assert_eq!(lowest(&all, 10), Some(12));
        assert_eq!(lowest(&all, 20), Some(20));
        assert_eq!(lowest(&all, 99), None);
    }
}
