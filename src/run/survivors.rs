//! The processes of a job that SIGKILL did not end in time (one stuck in a driver, say). The job's record names them, and
//! while one lives no `--gpu` job starts and its memory stays counted.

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
            let p = Pid::from_raw(*pid).ok_or_else(|| Error::Other(format!("bad pid {pid}")))?;
            match kill_process(p, Signal::KILL) {
                Ok(()) => {}
                // fallback: a process that has already ended needs no signal
                Err(rustix::io::Errno::SRCH) => {}
                Err(e) => return Err(Error::Other(format!("cannot send SIGKILL to process {pid}: {e}"))),
            }
        }
        collect()?;
        std::thread::sleep(Duration::from_millis(20));
    }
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
