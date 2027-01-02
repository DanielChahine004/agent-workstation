//! A waiting runner moves to the updated `job`.
//!
//! A job that waits is held by its own `job _exec ID`, which decides its own admission. An update replaces the installed file,
//! so without this the jobs already waiting go on under the old rules until they start. At the top of each turn of a wait the
//! runner compares the installed file with the one it runs; when they differ it execs the new one: same pid, arguments and
//! environment. Everything it then needs is on the job's record, its place in line included (`launched`, `slot_queued_at`,
//! `queued_at`), and it holds no lock but the record lock, which the exec closes. A job admitted to memory, one queued for the
//! GPU included, keeps its runner: the successor would check its memory again and could take it out of line.
//!
//! Before that, the new file is asked whether it can take the job over (`job _handover ID`): an older binary (a rollback) does
//! not know the question, and would leave the stop signals blocked.

use super::proc;
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::{fallback, Error, Result};
use std::cell::Cell;
use std::ffi::CString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// What `job _handover ID` prints: how a runner hands a waiting job to another binary. Raise it when the successor needs
/// something a predecessor does not leave, and accept the older ones it can still take over.
pub const PROTOCOL: &str = "1";
/// Record key: how often the job's runner moved to an updated binary.
pub const COUNT_KEY: &str = "handovers";
/// Record key, left by a runner that moved after the start checks (`preflight`) had passed: the successor takes it off and
/// does not repeat them before the waits, where a folder or drive away for a moment would put the job back to held.
pub const CHECKED_KEY: &str = "handover_checked";
/// Record key: `{"count": moves that failed, "why": the last cause}`.
pub const FAILED_KEY: &str = "handover_failed";
/// A file that did not take over is asked once more after this long (a loaded machine may not answer in time), then no more.
pub const RETRY_AFTER: Duration = Duration::from_secs(600);
/// How long the new binary has to answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);

/// A file by device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId(u64, u64);

/// An installed file that did not take over.
#[derive(Debug, Clone, Copy)]
struct Refused {
    file: FileId,
    at: Instant,
    times: u32,
}

/// The runner's watch of the installed binary.
#[derive(Debug)]
pub struct Handover {
    installed: PathBuf,
    retry_after: Duration,
    refused: Cell<Option<Refused>>,
    /// The start checks have passed, in this runner or the one it took over from.
    checked: Cell<bool>,
}

impl Handover {
    pub fn new(installed: PathBuf, retry_after: Duration) -> Handover {
        Handover { installed, retry_after, refused: Cell::new(None), checked: Cell::new(false) }
    }

    /// The start checks have passed: a successor need not repeat them before the waits.
    pub fn checks_passed(&self) {
        self.checked.set(true);
    }

    /// Call only at the top of a turn of a wait, with no lock held and the command not started. Returns only when the runner
    /// stays: nothing was replaced, the job may not move now, or the move failed (written to the job's log and record, and
    /// counted; the wait goes on with this binary).
    pub fn look(&self, state: &State, id: &str, stopping: &dyn Fn() -> bool) {
        if let Err(e) = self.try_move(state, id, stopping) {
            fallback::used_once(id, "runner handover check", e, "the binary this runner started with");
        }
    }

    fn try_move(&self, state: &State, id: &str, stopping: &dyn Fn() -> bool) -> Result<()> {
        if stopping() || crate::core::exe::is_running(&self.installed)? {
            return Ok(());
        }
        let file = match std::fs::metadata(&self.installed) {
            Ok(m) => FileId(m.dev(), m.ino()),
            // an update renames over the file, so this is a removal: there is nothing to move to, and the wait goes on
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::Other(format!("the job binary {} was removed", self.installed.display()))),
            Err(e) => return Err(Error::io("read", &self.installed, e)),
        };
        let refused = self.refused.get().filter(|r| r.file == file);
        if refused.is_some_and(|r| r.times > 1 || r.at.elapsed() < self.retry_after) || !may_move(&state.read_job(id)?) {
            return Ok(());
        }
        if let Err(why) = self.move_to_installed(state, id, stopping) {
            // fallback: none before: the first refusal of this file
            self.refused.set(Some(Refused { file, at: Instant::now(), times: refused.map_or(0, |r| r.times) + 1 }));
            self.record_failure(state, id, &why.to_string())?;
        }
        Ok(())
    }

    /// Returns `Ok` only when the job turned out not to be movable after all.
    fn move_to_installed(&self, state: &State, id: &str, stopping: &dyn Fn() -> bool) -> Result<()> {
        let answer = proc::run(Command::new(&self.installed).args(["_handover", id]), Some(ANSWER_WITHIN))?;
        if !answer.succeeded() || answer.stdout.trim() != PROTOCOL {
            return Err(Error::Other(format!(
                "the new binary cannot take over (`job _handover {id}` answered {:?}, expected {PROTOCOL:?}): {}",
                answer.stdout.trim(),
                answer.stderr.trim()
            )));
        }
        // held across the exec, which closes it: no pause or other change of the record comes between the check and the move
        let g = state.lock_db()?;
        // a stop signals only, and may mark nothing: blocked before the check, one that arrives from here on stays pending for
        // the successor (which listens before it opens the mask), and an earlier one has raised its flag
        let _held = HeldStopSignals::hold()?;
        let mut rec = state.read_job(id)?;
        if stopping() || !may_move(&rec) {
            return Ok(());
        }
        let mut before = rec.clone();
        // fallback: a job that never moved has moved 0 times
        rec.set(COUNT_KEY, rec.i64(COUNT_KEY).unwrap_or(0) + 1);
        if self.checked.get() {
            rec.set(CHECKED_KEY, true);
        }
        state.write_job(&g, &mut rec)?;
        let failed = match super::exec::append_log(state, id, "moving to the updated job binary; it keeps its place in line") {
            Ok(()) => {
                fallback::flush();
                exec(&self.installed)
            }
            Err(e) => e,
        };
        state.write_job(&g, &mut before)?;
        Err(failed)
    }

    fn record_failure(&self, state: &State, id: &str, why: &str) -> Result<()> {
        state.update_job(id, |r| {
            // fallback: the first failure starts the count
            let count = r.get(FAILED_KEY).and_then(|f| f["count"].as_u64()).unwrap_or(0) + 1;
            r.set(FAILED_KEY, serde_json::json!({"count": count, "why": why}));
        })?;
        fallback::used("runner handover", format!("{id}: {why}"), "the binary this runner started with");
        super::exec::append_log(state, id, &format!("could not move to the updated job binary, so it waits on with the one it started with: {why}"))
    }
}

/// A job that waits and was not yet admitted to memory. A paused one keeps its runner.
fn may_move(rec: &JobRecord) -> bool {
    matches!(rec.state(), "starting" | "waiting") && !rec.contains("mem_admitted")
}

/// Replace this process by `path`, with the same arguments and environment. Returns only the cause when it cannot.
fn exec(path: &Path) -> Error {
    let c = |bytes: Vec<u8>| CString::new(bytes).map_err(|e| Error::Other(format!("cannot exec {}: {e}", path.display())));
    let program = match c(path.as_os_str().as_bytes().to_vec()) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let args = match std::env::args_os().map(|a| c(a.into_vec())).collect::<Result<Vec<_>>>() {
        Ok(a) => a,
        Err(e) => return e,
    };
    let mut argv: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    // SAFETY: `program` and every entry of `argv` are NUL-terminated strings that live across the call, and `argv` ends in null.
    // `std`'s `Command::exec` is not used: it may reset the signal mask.
    unsafe { libc::execv(program.as_ptr(), argv.as_ptr()) };
    Error::io("exec", path, std::io::Error::last_os_error())
}

/// SIGTERM and SIGINT blocked for the calling thread until this is dropped. A blocked signal stays pending across an exec.
#[must_use]
pub struct HeldStopSignals(());

impl HeldStopSignals {
    pub fn hold() -> Result<HeldStopSignals> {
        mask_stop_signals(libc::SIG_BLOCK)?;
        Ok(HeldStopSignals(()))
    }

    /// Unblock, also what the predecessor of an exec left blocked.
    pub fn release(self) -> Result<()> {
        std::mem::forget(self);
        mask_stop_signals(libc::SIG_UNBLOCK)
    }
}

impl Drop for HeldStopSignals {
    fn drop(&mut self) {
        if let Err(e) = mask_stop_signals(libc::SIG_UNBLOCK) {
            eprintln!("job: a stop may not reach this runner: {e}");
        }
    }
}

fn mask_stop_signals(how: libc::c_int) -> Result<()> {
    // SAFETY: the set is initialised by `sigemptyset` before use; the calls read and write only it and this thread's mask.
    let rc = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(how, &set, std::ptr::null_mut())
    };
    if rc != 0 {
        return Err(Error::Other(format!("cannot change the signal mask: {}", std::io::Error::from_raw_os_error(rc))));
    }
    Ok(())
}

/// `job _handover ID`: can this binary take over the waiting job? It reads what its runner would read and prints [`PROTOCOL`].
pub fn answer(id: &str) -> Result<()> {
    let state = crate::core::config::Config::load()?.state();
    state.read_job(id)?;
    state.read_env(id)?;
    let (has, reads) = (crate::core::versions::state_format(state.dir()).map_err(|e| Error::Other(e.to_string()))?, crate::core::versions::STATE_FORMAT);
    if has > reads {
        return Err(Error::Other(format!("the state folder is format {has}; this binary reads formats up to {reads}")));
    }
    println!("{PROTOCOL}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_job_that_waits_and_has_not_started_may_move() {
        let may = |s: &str| may_move(&JobRecord::parse(s).unwrap());
        for s in [r#"{"id":"a","state":"starting"}"#, r#"{"id":"a","state":"waiting"}"#] {
            assert!(may(s), "{s}");
        }
        for s in [r#"{"id":"a","state":"running"}"#, r#"{"id":"a","state":"paused"}"#, r#"{"id":"a","state":"done"}"#, r#"{"id":"a","state":"stopped"}"#, r#"{"id":"a","state":"waiting","mem_admitted":1.0}"#, r#"{"id":"a","state":"queued"}"#, r#"{"id":"a","state":"queued","mem_admitted":1.0}"#] {
            assert!(!may(s), "{s}");
        }
    }
}
