//! A job that has waited long to start. `job wait` returns for it once, and the job's runner tells the session that submitted
//! it once, through the same request `job tell` writes: both ask [`long_wait`] and say [`LongWait::line`].

use super::backfill::NO_ESTIMATE;
use super::control::clock_start;
use super::handover::HeldStopSignals;
use crate::cli::out::{after_note, wait_notes};
use crate::core::record::{lane_of, JobRecord, Lane};
use crate::core::state::State;
use crate::core::units::fmt_dur;
use crate::core::{when, Error, Result};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

/// A wait is long once it is over this and over the job's own `--eta`, or over this with no estimate of its start.
const LONG_WAIT: Duration = Duration::from_secs(15 * 60);
/// Record key: when a `job wait` returned for this job's long wait.
pub const REPORTED_KEY: &str = "long_wait_reported_at";
/// Record key: when the runner queued the message about this job's long wait to its session.
const TOLD_KEY: &str = "long_wait_told_at";

/// A job that has waited long and has not started.
pub struct LongWait {
    waited_s: f64,
    /// The state and the waiting notes, as `job ls` shows them.
    reason: String,
}

impl LongWait {
    /// What is said of job `j`; `wait_on`: how to wait on, with its commands quoted.
    pub fn line(&self, j: &JobRecord, wait_on: &str) -> String {
        let id = j.id();
        // a job already submitted to a cluster machine has no other place to suggest
        let elsewhere = if j.str("on").is_some_and(|m| !m.is_empty()) {
            String::new()
        } else {
            format!("; or, if the job can run on a cluster machine, stop it (job stop {id}) and submit it again with job run --on MACHINE")
        };
        format!("{id} still waiting after {}, not started. Reason: {}. Ways out: wait on with {wait_on}{elsewhere}.", fmt_dur(Some(self.waited_s)), self.reason)
    }
}

/// From when the job's wait counts: its submit, or the end of the last job it waits for (`--after`). None while one of those
/// is still live (the job waits behind it by design), and while it follows a held job and its record does not say so yet: the
/// runner's look-out starts before the runner has written why it waits, and a report then would give no reason.
fn waiting_since(state: &State, j: &JobRecord) -> Result<Option<f64>> {
    let mut since = clock_start(j);
    for dep in j.after()? {
        // fallback: a dependency whose record is gone (pruned) ended long ago and moves no clock
        let Some(d) = state.read_job_opt(&dep)? else { continue };
        if lane_of(d.state()).is_some() {
            return Ok(None);
        }
        if d.state() == "held" && after_note(j).is_none() {
            return Ok(None);
        }
        // fallback: a held dependency has not ended; nothing runs for it, so the wait counts on
        since = d.f64("ended").map_or(since, |e| since.max(e));
    }
    Ok(Some(since))
}

/// The long wait of a job that is waiting or queued; None for any other job, for one behind a live `--after` job and for a
/// wait that is not long yet.
pub fn long_wait(state: &State, j: &JobRecord, now: f64) -> Result<Option<LongWait>> {
    // a job still `starting` has not been looked at by its runner: nothing says yet why it would wait
    if lane_of(j.state()) != Some(Lane::Queued) || j.state() == "starting" {
        return Ok(None);
    }
    let Some(since) = waiting_since(state, j)? else { return Ok(None) };
    let waited_s = now - since;
    let least = LONG_WAIT.as_secs_f64();
    if waited_s <= least {
        return Ok(None);
    }
    let reason = format!("{} {}", j.state(), wait_notes(j, now)).trim_end().to_string();
    // fallback: a job with no clear eta has the 15 minutes alone
    let eta_s = j.str("eta").and_then(when::eta_seconds).unwrap_or(0.0);
    Ok((waited_s > eta_s || reason.contains(NO_ESTIMATE)).then_some(LongWait { waited_s, reason }))
}

const THREAD_NAME: &str = "long-wait";

/// The runner's look-out while its job waits to start; dropping it ends the look-out.
pub struct Watch {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    /// Look at job `id` every `every` until it starts, ends, or its session has been told.
    pub fn start(state: State, id: String, every: Duration) -> Result<Watch> {
        let (stop, stopped) = channel::<()>();
        // the thread inherits the mask and keeps it: a stop it took while the runner moves (`handover`) would be lost at the exec
        let held = HeldStopSignals::hold()?;
        let thread = std::thread::Builder::new().name(THREAD_NAME.to_string()).spawn(move || {
            while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                match look(&state, &id) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(e) => {
                        // fallback: a look that fails is logged, and the job goes on waiting
                        crate::core::fallback::used("long-wait tell", format!("{id}: {e}"), "tried again later");
                    }
                }
            }
        }).map_err(|e| Error::Other(format!("cannot start the long-wait look-out: {e}")))?;
        drop(held);
        Ok(Watch { stop: Some(stop), thread: Some(thread) })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop = None; // the thread sees the channel close
        if let Some(Err(_)) = self.thread.take().map(JoinHandle::join) {
            // fallback: the job runs on; the panic's own text is on stderr, in the job's log
            crate::core::fallback::used("long-wait tell", "the look-out panicked".to_string(), "no message to the session");
        }
    }
}

/// One look. True: nothing is left to look for.
fn look(state: &State, id: &str) -> Result<bool> {
    let rec = state.read_job(id)?;
    // fallback: a record with no session has nobody to tell
    let session = rec.str("session").unwrap_or("");
    if session.is_empty() || rec.f64(TOLD_KEY).is_some() || matches!(lane_of(rec.state()), Some(Lane::Running)) {
        return Ok(true);
    }
    let now = when::now();
    let Some(long) = long_wait(state, &rec, now)? else { return Ok(false) };
    // queued and marked under one hold of the record lock, which a moving runner holds across its exec: else the successor
    // could queue the message again
    let held = state.lock_db()?;
    let mut rec = state.read_job(id)?;
    super::exec::queue_tell(state, &format!("wait-{id}.json"), id, session, &long.line(&rec, &format!("`job wait {id}`")), now)?;
    rec.set(TOLD_KEY, now);
    state.write_job(&held, &mut rec)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use serde_json::json;

    const A: &str = "1217-110000-aa01";
    const B: &str = "1217-110000-aa02";

    /// The runner's look-out can look before the runner has written why the job waits: nothing is reported then.
    #[test]
    fn a_job_that_has_waited_long_is_not_told_before_its_record_says_why() {
        let state = State::new(scratch("longwait_reason"));
        state.ensure_dirs().unwrap();
        let now = 1_798_880_421.0;
        let rec = |v: serde_json::Value| JobRecord::from_value(v).unwrap();
        let mut held = rec(json!({"id": B, "state": "held"}));
        state.write_job(&state.lock_db().unwrap(), &mut held).unwrap();
        let said = |job: serde_json::Value| long_wait(&state, &rec(job), now).unwrap().is_some();
        let mut job = json!({"id": A, "state": "starting", "eta": "10m", "submitted": now - 3600.0, "after": [B]});
        assert!(!said(job.clone()), "starting: the runner has not looked at it");
        job["state"] = json!("waiting");
        assert!(!said(job.clone()), "waiting behind a held job, with no reason written yet");
        job["after_wait"] = json!("waits for a held job");
        assert!(said(job));
    }

    /// A moved runner (`handover`) holds the record lock across its exec: a message queued but not yet marked as told would be
    /// queued again by the successor.
    #[test]
    fn the_message_and_its_mark_are_written_under_one_hold_of_the_record_lock() {
        let state = State::new(scratch("longwait_lock"));
        state.ensure_dirs().unwrap();
        let mut job = JobRecord::from_value(json!({"id": A, "state": "waiting", "session": "sess-1", "submitted": when::now() - 3600.0})).unwrap();
        state.write_job(&state.lock_db().unwrap(), &mut job).unwrap();
        let request = crate::web::tell::dir(state.dir()).join(format!("wait-{A}.json"));
        std::thread::scope(|s| {
            let held = state.lock_db().unwrap();
            let looking = s.spawn(|| look(&state, A).unwrap());
            std::thread::sleep(Duration::from_millis(500));
            let queued_under_the_lock = request.exists();
            drop(held);
            assert!(looking.join().unwrap());
            assert!(!queued_under_the_lock);
        });
        assert!(request.exists() && state.read_job(A).unwrap().f64(TOLD_KEY).is_some());
    }

    /// A stop that arrives while a runner moves stays pending only if every thread alive at the exec blocks it: one taken by
    /// the look-out would be lost with the old image.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_look_out_thread_never_takes_a_stop_signal() {
        let _watch = Watch::start(State::new(scratch("longwait_mask")), A.to_string(), Duration::from_secs(60)).unwrap();
        let stops = 1u64 << (libc::SIGTERM - 1) | 1u64 << (libc::SIGINT - 1);
        let masks = || -> Vec<u64> {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                // a thread of another test may end between the listing and the read
                .filter_map(|t| std::fs::read_to_string(t.unwrap().path().join("status")).ok())
                .filter(|s| s.lines().next().is_some_and(|l| l.ends_with(THREAD_NAME)))
                .map(|s| u64::from_str_radix(s.lines().find_map(|l| l.strip_prefix("SigBlk:")).unwrap().trim(), 16).unwrap())
                .collect()
        };
        let t = std::time::Instant::now();
        while masks().is_empty() && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let seen = masks();
        assert!(!seen.is_empty() && seen.iter().all(|m| m & stops == stops), "{seen:x?}");
    }
}
