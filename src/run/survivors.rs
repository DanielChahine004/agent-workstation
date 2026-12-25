//! The processes of a job that SIGKILL did not end in time (one stuck in a driver, say). The job's record names them, and
//! while one lives its memory stays counted and, if the job had the GPU, no `--gpu` job starts.

use super::ptable::{self, Proc};
use crate::core::record::JobRecord;
use crate::core::{Error, Result};
use rustix::process::{kill_process, Pid, Signal};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// The longest the runner waits, after SIGKILL, for the job's processes to go. A stop sends SIGKILL to the command's group
/// after 20 s and systemd ends the whole unit, runner included, after 30 s: this wait fits between.
pub const KILL_WAIT: Duration = Duration::from_secs(5);

/// Record key of the list.
pub const KEY: &str = "survivors";

/// One process: `start` tells it from a later one that reuses the pid.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Survivor {
    pub pid: i32,
    pub start: String,
    pub name: String,
}

/// SIGKILL every process `members` names, again and again, until it names none or [`KILL_WAIT`] has passed; `collect` reaps
/// the runner's own children between rounds. Returns the processes still alive at the end.
pub fn kill_all(members: &dyn Fn() -> Result<Vec<i32>>, collect: &dyn Fn() -> Result<()>) -> Result<Vec<Survivor>> {
    let t = Instant::now();
    loop {
        let left = members()?;
        if left.is_empty() {
            return Ok(vec![]);
        }
        if t.elapsed() >= KILL_WAIT {
            return describe(&left);
        }
        for pid in &left {
            send(*pid, Signal::KILL)?;
        }
        collect()?;
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Send `sig` to `pid`. Neither a process that has ended nor one that refuses (another user's, such as a root child of the
/// job) is an error, so the others are still signalled; one that stays alive is found by looking again, and named.
pub fn send(pid: i32, sig: Signal) -> Result<()> {
    let p = Pid::from_raw(pid).ok_or_else(|| Error::Other(format!("bad pid {pid}")))?;
    match kill_process(p, sig) {
        Ok(()) => Ok(()),
        // fallback: a process that has ended needs no signal; one that refuses it stays in the caller's list of the living
        Err(rustix::io::Errno::SRCH | rustix::io::Errno::PERM) => Ok(()),
        Err(e) => Err(Error::Other(format!("cannot send {sig:?} to process {pid}: {e}"))),
    }
}

/// The shell line that ends `left` by hand.
pub fn by_hand(left: &[Survivor]) -> String {
    format!("sudo kill -9 {}", left.iter().map(|s| s.pid.to_string()).collect::<Vec<_>>().join(" "))
}

/// How to free what job `id` left behind.
pub fn how_to_free(id: &str, left: &[Survivor]) -> String {
    format!("`job stop {id}` kills again, else `{}`", by_hand(left))
}

/// `name (pid N)` of each.
pub fn named(left: &[Survivor]) -> String {
    left.iter().map(|s| format!("{} (pid {})", s.name, s.pid)).collect::<Vec<_>>().join(", ")
}

fn describe(pids: &[i32]) -> Result<Vec<Survivor>> {
    let all = ptable::snapshot()?;
    let mut out = vec![];
    for p in all.iter().filter(|p| pids.contains(&p.pid) && !ptable::is_zombie(p)) {
        // fallback: a process that ended while it was named is no survivor
        let Some(name) = ptable::name(p.pid)? else { continue };
        out.push(Survivor { pid: p.pid, start: p.start.clone(), name });
    }
    Ok(out)
}

/// The list in the job's record; a list that does not parse is an error, never "none".
pub fn of(rec: &JobRecord) -> Result<Vec<Survivor>> {
    match rec.get(KEY) {
        None => Ok(vec![]),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| Error::Record(format!("{}: bad `{KEY}`: {e}", rec.id()))),
    }
}

/// `(job id, process, table entry)` of every recorded survivor still alive. The process table is read only when a record has a list.
pub fn alive(jobs: &[JobRecord]) -> Result<Vec<(String, Survivor, Proc)>> {
    let mut listed = vec![];
    for j in jobs {
        listed.extend(of(j)?.into_iter().map(|s| (j.id().to_string(), s)));
    }
    if listed.is_empty() {
        return Ok(vec![]);
    }
    let all = ptable::snapshot()?;
    Ok(listed
        .into_iter()
        .filter_map(|(id, s)| all.iter().find(|p| p.pid == s.pid && p.start == s.start && !ptable::is_zombie(p)).map(|p| (id, s, p.clone())))
        .collect())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Process 1 refuses the signal of anyone but root, as a root child of a job does.
    #[test]
    fn a_process_that_refuses_the_signal_is_a_survivor_and_the_others_are_still_killed() {
        if rustix::process::getuid().is_root() {
            eprintln!("skipped: root may signal every process, so none refuses");
            return;
        }
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id() as i32;
        let left = kill_all(&|| Ok(vec![1, pid]), &|| Ok(())).unwrap();
        assert_eq!(left.iter().map(|s| s.pid).collect::<Vec<_>>(), [1]);
        assert!(child.try_wait().unwrap().is_some(), "the process after the one that refused was never signalled");
    }
}
