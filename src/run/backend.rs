//! The `Backend` trait: how a job's unit is started, found, stopped, frozen and read.

use super::memcheck::HeldBytes;
use super::survivors::Survivor;
use crate::core::record::JobRecord;
use crate::core::Result;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

/// Readings of one job's cgroup (design section 5).
#[derive(Debug, Clone, PartialEq)]
pub struct JobStats {
    pub cpu_usec: u64,
    pub mem: Option<u64>,
    pub mem_peak: Option<u64>,
    /// anon + shmem: what the kernel cannot drop.
    pub held: Option<u64>,
    pub pids: Option<u64>,
    /// Threads running or ready to run right now.
    pub runnable: Option<u64>,
    /// `(rchar, wchar)` so far.
    pub io: Option<(u64, u64)>,
    /// CPU pressure totals (usec): some thread waited for a CPU / every thread did. None without a cgroup reading.
    pub cpu_some_usec: Option<u64>,
    pub cpu_full_usec: Option<u64>,
}

/// Counts of out-of-memory events per cgroup, taken before a command starts.
#[derive(Debug, Clone, Default)]
pub struct OomSnapshot(pub HashMap<PathBuf, u64>);

#[derive(Debug)]
pub enum LaunchError {
    /// `systemd-run` refused or could not run; the text is its stderr.
    Start(String),
    /// The unit started but its runner never took over.
    NotTaken(String),
    /// A state file or a reading failed.
    Other(crate::core::Error),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LaunchError::Start(m) | LaunchError::NotTaken(m) => f.write_str(m),
            LaunchError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LaunchError {}

impl From<crate::core::Error> for LaunchError {
    fn from(e: crate::core::Error) -> Self {
        LaunchError::Other(e)
    }
}

/// Record key naming the unit-name prefix of the implementation that starts a job (`job-` for the production tool,
/// `jobrs-test-` for a test run of the Rust tool). Python writes no such key, so a record without it counts as `job-`.
pub const UNIT_PREFIX_KEY: &str = "unit_prefix";
/// What a record without [`UNIT_PREFIX_KEY`] means: Python's units.
pub const DEFAULT_UNIT_PREFIX: &str = "job-";
/// Record key naming the kind of back-end that runs the job (`posix`). Python and the Systemd back-end write no such key, so a
/// record without it counts as `systemd`.
pub const BACKEND_KEY: &str = "backend";
/// What a record without [`BACKEND_KEY`] means.
pub const DEFAULT_BACKEND: &str = "systemd";

/// Mark a new job record with the unit prefix and the back-end kind of the back-end that will run it.
pub fn stamp(rec: &mut JobRecord, be: &dyn Backend) {
    rec.set(UNIT_PREFIX_KEY, be.unit_prefix());
    if be.kind() != DEFAULT_BACKEND {
        rec.set(BACKEND_KEY, be.kind());
    }
}

/// Why a job's unit ended before its runner took over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartFailure {
    /// The kernel killed it at a memory limit; `limit` is the unit's own, when it has one.
    OutOfMemory { limit: Option<String> },
    /// Another systemd result (`exit-code`, `signal`, `resources`, ...).
    Ended { result: String },
    /// No record says why; `why` says what was looked at.
    Unknown { why: String },
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartFailure::OutOfMemory { limit: Some(l) } => write!(f, "killed for memory while starting (limit {l}; raise --mem)"),
            StartFailure::OutOfMemory { limit: None } => write!(f, "killed for memory while starting (no limit of its own: the jobs cap or the machine ran out)"),
            StartFailure::Ended { result } => write!(f, "its unit ended with systemd result {result}"),
            StartFailure::Unknown { why } => write!(f, "cause unknown: {why}"),
        }
    }
}

pub trait Backend {
    /// Prefix of the unit names this back-end starts and looks for (`<prefix><id>.service`).
    fn unit_prefix(&self) -> &str;
    /// The kind of this back-end as a record says it (`systemd`, `posix`): two kinds never claim each other's records.
    fn kind(&self) -> &str {
        DEFAULT_BACKEND
    }
    /// Whether this back-end started the job's unit. It must never mark, stop, freeze or thaw a job that another
    /// implementation or another kind of back-end started: its units go by other names, so their absence says nothing.
    fn owns(&self, rec: &JobRecord) -> bool {
        // fallback: a record with no unit prefix uses the default prefix, and one with no back-end kind is systemd's, as Python
        rec.str(UNIT_PREFIX_KEY).unwrap_or(DEFAULT_UNIT_PREFIX) == self.unit_prefix() && rec.str(BACKEND_KEY).unwrap_or(DEFAULT_BACKEND) == self.kind()
    }
    /// Ask the system to run `job _exec ID` for the record. Returns when the system accepted it; see
    /// [`super::launch::launch`] for the wait until the runner has taken over.
    fn launch(&self, rec: &JobRecord) -> std::result::Result<(), LaunchError>;
    /// Whether the job's unit is active (or starting or stopping).
    fn is_active(&self, id: &str) -> Result<bool>;
    /// Ids of the jobs whose units exist now. An error never means "none": the caller skips that round.
    fn live(&self) -> Result<HashSet<String>>;
    /// `(file, cause)` of each of this back-end's own files that cannot be read (the Posix pid files); the status names them.
    /// Reads only. Systemd has none.
    fn damaged(&self) -> Result<Vec<(String, String)>> {
        Ok(vec![])
    }
    /// SIGTERM the job; the runner SIGKILLs after 20 s. Blocks until the unit is gone, at most `grace` plus 15 s.
    fn stop(&self, id: &str, grace: Duration) -> Result<()>;
    fn freeze(&self, id: &str) -> Result<()>;
    fn thaw(&self, id: &str) -> Result<()>;
    /// Move the memory a frozen job's cgroup holds to swap. An error says why it cannot.
    fn reclaim(&self, _cgroup: &str, _bytes: HeldBytes) -> Result<()> {
        Err(crate::core::Error::Other(format!("the {} back-end has no memory reclaim", self.kind())))
    }
    /// Readings of the job's cgroup; None when it is gone or the record has no cgroup.
    fn stats(&self, rec: &JobRecord) -> Option<JobStats>;
    /// Memory the jobs slice may hold. Unreadable is an error.
    fn jobs_cap(&self) -> Result<u64>;
    /// The CPU quota the system holds for this run's jobs slice now; None: no such slice, or no quota of its own.
    /// Unreadable is an error.
    fn jobs_quota(&self) -> Result<Option<crate::core::units::CpuPct>> {
        Ok(None)
    }
    /// Memory the jobs hold now (anon + shmem of the jobs slice).
    fn jobs_held(&self) -> Result<u64>;
    /// Like `jobs_held`, but a jobs slice with no cgroup is an error: the memory guard must not decide on a reading it never took
    /// (Python's guard raises there; the start check reads "no cgroup" as nothing held).
    fn jobs_held_strict(&self) -> Result<u64> {
        self.jobs_held()
    }
    /// Make sure the jobs slice exists, so the memory guard can read it before any job has run (after a reboot the slice has
    /// no cgroup until something starts it). A back-end without such a slice does nothing.
    fn ensure_jobs_slice(&self) -> Result<()> {
        Ok(())
    }
    /// Memory the machine can still give out (MemAvailable), for the guard's hard floor. Unreadable is an error.
    fn mem_avail(&self) -> Result<u64> {
        Ok(super::platform::mem_avail_total()?.0)
    }
    /// The hard memory limit of the job's unit as the system reports it now; None: unlimited.
    fn unit_mem_max(&self, id: &str) -> Result<Option<u64>> {
        Err(crate::core::Error::Other(format!("{id}: the {} back-end cannot change the memory cap of a live job", self.kind())))
    }
    /// Set the hard memory limit of the job's live unit (None: unlimited), with no swap under a limit. The caller reads it back.
    fn set_unit_mem_max(&self, id: &str, _max: Option<u64>) -> Result<()> {
        Err(crate::core::Error::Other(format!("{id}: the {} back-end cannot change the memory cap of a live job", self.kind())))
    }
    /// Memory held (anon + shmem) by one job's cgroup, e.g. `/user.slice/.../job-X.service`.
    fn cgroup_held(&self, cgroup: &str) -> Result<u64>;
    /// Out-of-memory counts of the cgroup and every cgroup above it, now.
    fn oom_snapshot(&self, cgroup: &str) -> OomSnapshot;
    /// The note of a memory kill since `before`, or None when the cgroup shows no `oom_kill`.
    fn oom_note(&self, rec: &JobRecord, cgroup: &str, before: &OomSnapshot) -> Option<String>;
    /// The note of a memory kill (for a runner that could not record its own end), or None.
    fn oom_killed(&self, rec: &JobRecord) -> Option<String> {
        let cg = rec.str("cgroup")?;
        self.oom_note(rec, cg, &OomSnapshot::default())
    }
    /// Called by the runner about once a second while the command runs, for a back-end that enforces the job's memory limit
    /// itself (no cgroup does it). Returns the memory-kill note when the job is over its limit; the runner then stops it.
    fn watch(&self, _rec: &JobRecord, _cg: &str) -> Option<String> {
        None
    }
    /// Called by the runner after the command has ended: SIGKILL every process the job left behind and wait, at most
    /// [`super::survivors::KILL_WAIT`], until they are gone. Returns those still alive then.
    fn cleanup(&self, cg: &str) -> Result<Vec<Survivor>>;
    /// Called by the runner about once a poll while the command runs: collect the exit status of processes the command orphaned
    /// (for a back-end whose runner adopts them), leaving the command `keep` (its pid) to the caller.
    fn reap_orphans(&self, _keep: u32) -> Result<()> {
        Ok(())
    }
    /// Called by the runner once the command has started (`pid`, which leads a session of its own): a back-end that finds a job's
    /// processes by session writes the session down, so the processes can be ended when the runner is gone.
    fn note_command(&self, _id: &str, _pid: u32) -> Result<()> {
        Ok(())
    }
    /// The highest memory one process of the job reached, as the finished command's accounting says (for a back-end whose
    /// readings are samples). Called by the runner after the command has ended; None when the back-end has no such figure.
    fn final_peak(&self) -> Option<u64> {
        None
    }
    /// Why the unit of a job whose runner never took over ended. `rec`: the job's record, which names its limit.
    fn start_failure(&self, _rec: &JobRecord) -> StartFailure {
        StartFailure::Unknown { why: "this back-end records no cause".to_string() }
    }
    /// Where to look when a job's runner never took over.
    fn start_failure_hint(&self, id: &str) -> String {
        format!("journalctl --user -u job-{id}")
    }
    /// The cgroup this process runs in.
    fn own_cgroup(&self) -> Result<String>;
    /// Text for "the jobs cap" in notes, like `12.0 GB`.
    fn jobs_cap_text(&self) -> Result<String> {
        Ok(super::oom::gb(self.jobs_cap()?))
    }
}
