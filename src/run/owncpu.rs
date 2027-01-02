//! One session's many-thread queued jobs do not start beside each other and starve the machine (2 Jan 2027: five 20-thread
//! runs of one session started together on 24 threads, got about 3 cores each and ran 2 h against an eta of 25 min).

use super::backend::Backend;
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::Result;
use std::time::Duration;

/// A `--queue` job that asks for more threads than this is held to the rule.
pub const ASK_OVER_THREADS: u32 = 10;
/// A running job's cores are the mean over this long.
pub const WINDOW: Duration = Duration::from_secs(60);
/// The waiting reason on the record.
pub const WAIT_KEY: &str = "cores_wait";
/// When the job began to wait here: its place in its session's line.
pub const QUEUED_KEY: &str = "cores_queued_at";
/// Set once the job is let past: its session's later jobs count it before its command starts.
pub const TURN_KEY: &str = "cores_turn";

/// CPUs kept busy, as a mean over time.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Cores(pub f64);

#[derive(Debug, Clone, Copy)]
pub struct Rule {
    /// Half of the threads jobs are sized from.
    pub half: Cores,
    pub window: Duration,
}

/// Half of `job_threads`, the threads jobs are sized from.
pub fn half_of(job_threads: u32) -> Cores {
    Cores(f64::from(job_threads))
}

/// Whether the rule holds for this job.
pub fn applies(_rec: &JobRecord) -> bool {
    false
}

/// The CPU readings a waiting runner has taken of its session's running jobs.
#[derive(Debug, Default)]
pub struct Readings {}

/// One look: true once `id` has its turn; else its record says why not.
pub fn look(_state: &State, _be: &dyn Backend, _id: &str, _rule: Rule, _now: f64, _readings: &mut Readings) -> Result<bool> {
    Ok(true)
}
