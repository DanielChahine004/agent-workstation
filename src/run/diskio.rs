//! The bytes a job read from and wrote to disk, for its whole process tree, taken by its runner while the command runs and at
//! its end, and kept in the job record.
//!
//! Two sources, named in the record:
//! * `cgroup`: `io.stat` of the job's cgroup, summed over devices. Only where the `io` controller reaches the cgroup.
//! * `process_tree`: `read_bytes` / `write_bytes` of `/proc/PID/io`, summed over the processes of the job's cgroup. The kernel
//!   adds a reaped child's counters to its parent, so a short-lived child is not lost. A process whose parent left the cgroup
//!   (it detached) is reaped outside: what it showed at its last sample is kept, and the rest is missed.

use super::cgroup;
use crate::core::record::JobRecord;
use crate::core::units::fmt_bytes;
use crate::core::{Error, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub const WRITTEN_KEY: &str = "written_bytes";
pub const READ_KEY: &str = "read_bytes";
pub const SOURCE_KEY: &str = "io_source";
/// What the source can miss (only a source that can).
pub const MISSES_KEY: &str = "io_misses";
/// Why there is no figure; never beside one.
pub const UNMEASURED_KEY: &str = "io_unmeasured";

/// Between two readings while the command runs.
pub const SAMPLE: Duration = Duration::from_secs(1);
/// The record is written with a new figure at most this often (the end always writes).
pub const PERSIST: Duration = Duration::from_secs(5);

const TREE_MISSES: &str = "bytes of a process that detached from the job after its last 1 s sample; counts data deleted before it reached the disk";
const ON_WHY: &str = "a cluster (--on) job: the run on the other machine is not read in this version";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IoBytes {
    pub written: u64,
    pub read: u64,
}

impl IoBytes {
    fn plus(self, o: IoBytes) -> IoBytes {
        IoBytes { written: self.written + o.written, read: self.read + o.read }
    }

    fn max(self, o: IoBytes) -> IoBytes {
        IoBytes { written: self.written.max(o.written), read: self.read.max(o.read) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoSource {
    Cgroup,
    ProcessTree,
}

impl IoSource {
    fn key(self) -> &'static str {
        match self {
            IoSource::Cgroup => "cgroup",
            IoSource::ProcessTree => "process_tree",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    Measured(IoBytes, IoSource),
    NotMeasured(String),
}

impl Reading {
    /// Put the reading on the record: the figure and its source, or the reason there is none. Never a 0 in place of one.
    pub fn write_to(&self, r: &mut JobRecord) {
        match self {
            Reading::Measured(b, source) => {
                r.remove(UNMEASURED_KEY);
                r.set(WRITTEN_KEY, b.written);
                r.set(READ_KEY, b.read);
                r.set(SOURCE_KEY, source.key());
                if *source == IoSource::ProcessTree {
                    r.set(MISSES_KEY, TREE_MISSES);
                }
            }
            Reading::NotMeasured(why) => r.set(UNMEASURED_KEY, why.clone()),
        }
    }
}

/// One process of the tree at one sample.
#[derive(Debug, Clone, Copy)]
struct Seen {
    bytes: IoBytes,
    /// Its parent was outside the cgroup, so its counters will be added to no process inside.
    detached: bool,
}

/// `(pid, start time)`: a reused pid is another process.
type Proc = (i32, u64);

/// The process-tree sum over samples: what the live processes show, plus what detached processes showed before they went.
#[derive(Debug, Default)]
struct Tree {
    last: HashMap<Proc, Seen>,
    gone: IoBytes,
    total: IoBytes,
}

impl Tree {
    fn take(&mut self, now: HashMap<Proc, Seen>) -> IoBytes {
        for (p, s) in &self.last {
            if s.detached && !now.contains_key(p) {
                self.gone = self.gone.plus(s.bytes);
            }
        }
        let live = now.values().fold(IoBytes::default(), |a, s| a.plus(s.bytes));
        self.last = now;
        // a child that has exited and is not yet reaped shows in no process: the sum never goes down
        self.total = self.total.max(live.plus(self.gone));
        self.total
    }
}

/// Takes the readings of one job; lives in its runner.
pub struct Meter {
    /// Set when this job cannot be measured at all.
    never: Option<String>,
    cgroup: String,
    tree: Tree,
    last: Reading,
}

impl Meter {
    /// `backend` is `Backend::kind`, `cgroup` the runner's own, `on` whether the run is on another machine.
    pub fn new(backend: &str, cgroup: &str, on: bool) -> Meter {
        let never = if on {
            Some(ON_WHY.to_string())
        } else if backend != crate::run::backend::DEFAULT_BACKEND {
            Some(format!("the {backend} back-end has no per-job cgroup"))
        } else {
            None
        };
        // fallback: not one: the reason a reading is absent until the first sample replaces it
        let last = Reading::NotMeasured(never.clone().unwrap_or_else(|| "no reading was taken".into()));
        Meter { never, cgroup: cgroup.to_string(), tree: Tree::default(), last }
    }

    /// Read now. A failed reading keeps the last figure; with none yet, the reading says why.
    pub fn sample(&mut self, id: &str) -> &Reading {
        if self.never.is_none() {
            match self.read(id) {
                Ok((b, source)) => {
                    // one source per job: figures of two sources are not comparable
                    if !matches!(self.last, Reading::Measured(_, s) if s != source) {
                        self.last = Reading::Measured(b, source);
                    }
                }
                Err(e) => {
                    crate::core::fallback::used_once(id, "disk bytes of a job", &e, "the last figure kept, or none");
                    if let Reading::NotMeasured(why) = &mut self.last {
                        *why = format!("cannot read the job's disk bytes: {e}");
                    }
                }
            }
        }
        &self.last
    }

    fn read(&mut self, id: &str) -> Result<(IoBytes, IoSource)> {
        let dir = cgroup::dir(&self.cgroup);
        let stat = dir.join("io.stat");
        match std::fs::read_to_string(&stat) {
            Ok(t) => Ok((parse_io_stat(&t).map_err(|e| Error::Other(format!("{}: {e}", stat.display())))?, IoSource::Cgroup)),
            // no `io` controller here: the named second source
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let members = cgroup::members(&dir, 0)?;
                crate::core::fallback::used_once(id, "disk bytes of a job", format!("{} is missing (no io controller)", stat.display()), "summed over the job's process tree");
                let now = read_tree(&members)?;
                Ok((self.tree.take(now), IoSource::ProcessTree))
            }
            Err(e) => Err(Error::io("read", &stat, e)),
        }
    }
}

/// The counters of the processes `members`; one that has just exited is left out.
fn read_tree(members: &[i32]) -> Result<HashMap<Proc, Seen>> {
    let mut out = HashMap::new();
    for &pid in members {
        let path = format!("/proc/{pid}/stat");
        let Some(stat) = crate::core::fallback::gone(std::fs::read(&path), "process stat", Path::new(&path)) else { continue };
        let Some(io) = super::ptable::io_text(pid) else { continue };
        let (ppid, start) = parse_stat(&String::from_utf8_lossy(&stat)).ok_or_else(|| Error::Other(format!("{path}: not a process stat line")))?;
        let bytes = parse_proc_io(&io).map_err(|e| Error::Other(format!("/proc/{pid}/io: {e}")))?;
        out.insert((pid, start), Seen { bytes, detached: !members.contains(&ppid) });
    }
    Ok(out)
}

/// `(ppid, start time)`: fields 4 and 22; the name (field 2) may hold spaces and brackets.
fn parse_stat(t: &str) -> Option<(i32, u64)> {
    let rest = &t[t.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // fallback: None is turned into an error naming the file by the caller
    Some((f.get(1)?.parse().ok()?, f.get(19)?.parse().ok()?))
}

fn parse_proc_io(t: &str) -> std::result::Result<IoBytes, String> {
    let get = |key: &str| {
        let v = t.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(": ")).ok_or_else(|| format!("no {key}"))?;
        v.trim().parse::<u64>().map_err(|e| format!("bad {key} {v:?}: {e}"))
    };
    Ok(IoBytes { written: get("write_bytes")?, read: get("read_bytes")? })
}

/// `rbytes` and `wbytes` of a cgroup's `io.stat`, summed over its devices.
fn parse_io_stat(t: &str) -> std::result::Result<IoBytes, String> {
    let mut sum = IoBytes::default();
    for line in t.lines() {
        for word in line.split_whitespace().skip(1) {
            let (k, v) = word.split_once('=').ok_or_else(|| format!("bad field {word:?}"))?;
            let slot = match k {
                "rbytes" => &mut sum.read,
                "wbytes" => &mut sum.written,
                _ => continue,
            };
            *slot += v.parse::<u64>().map_err(|e| format!("bad {k} {v:?}: {e}"))?;
        }
    }
    Ok(sum)
}

/// The line `job show` prints, or None for a job that has not started.
pub fn describe(r: &JobRecord) -> Option<String> {
    if let (Some(w), Some(read)) = (r.f64(WRITTEN_KEY), r.f64(READ_KEY)) {
        let source = match r.str(SOURCE_KEY) {
            Some("cgroup") => "cgroup".to_string(),
            Some("process_tree") => match r.str(MISSES_KEY) {
                Some(m) => format!("process tree; misses {m}"),
                None => "process tree".to_string(),
            },
            other => format!("unknown source {other:?}"),
        };
        return Some(format!("written {}, read {} ({source})", fmt_bytes(Some(w)), fmt_bytes(Some(read))));
    }
    let why = match r.str(UNMEASURED_KEY) {
        Some(w) => w,
        None if r.str("on").is_some_and(|o| !o.is_empty()) => ON_WHY,
        None if r.get("started").is_some_and(|v| *v != Value::Null) => "this record holds no reading",
        None => return None,
    };
    Some(format!("not measured: {why}"))
}

/// The `WRITTEN` cell of `job top`: the figure and its source, `-` without one.
pub fn written_cell(r: &JobRecord) -> String {
    let Some(w) = r.f64(WRITTEN_KEY) else { return "-".into() };
    let source = match r.str(SOURCE_KEY) {
        Some("cgroup") => "cgrp",
        Some("process_tree") => "tree",
        _ => "?",
    };
    format!("{} {source}", fmt_bytes(Some(w)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_stat_is_summed_over_devices() {
        // the example of the kernel's cgroup-v2 documentation (IO interface files)
        let t = "8:16 rbytes=1459200 wbytes=314773504 rios=192 wios=353 dbytes=0 dios=0\n8:0 rbytes=90430464 wbytes=299008000 rios=8950 wios=1252 dbytes=50331648 dios=3021\n";
        assert_eq!(parse_io_stat(t), Ok(IoBytes { read: 91_889_664, written: 613_781_504 }));
        assert!(parse_io_stat("8:0 wbytes=x").is_err());
    }

    #[test]
    fn a_detached_process_keeps_its_last_figure_and_a_reaped_child_is_not_counted_twice() {
        let seen = |written, detached| Seen { bytes: IoBytes { written, read: 0 }, detached };
        let mut t = Tree::default();
        // parent 1 (10 bytes), child 2 (5), detached 3 (7)
        assert_eq!(t.take(HashMap::from([((1, 0), seen(10, false)), ((2, 0), seen(5, false)), ((3, 0), seen(7, true))])).written, 22);
        // 2 was reaped (its 5 are now in 1); 3 is gone and nobody inside holds its 7
        assert_eq!(t.take(HashMap::from([((1, 0), seen(16, false))])).written, 23);
        // exited, not yet reaped: the sum does not go down
        assert_eq!(t.take(HashMap::new()).written, 23);
    }

    #[test]
    fn a_cluster_job_and_another_back_end_say_why_not() {
        assert_eq!(*Meter::new("systemd", "/x", true).sample("a"), Reading::NotMeasured(ON_WHY.into()));
        assert_eq!(*Meter::new("posix", "posix:1", false).sample("a"), Reading::NotMeasured("the posix back-end has no per-job cgroup".into()));
        let r = JobRecord::from_value(serde_json::json!({"id": "a", "state": "done", "on": "node1"})).unwrap();
        assert_eq!(describe(&r), Some(format!("not measured: {ON_WHY}")));
    }
}
