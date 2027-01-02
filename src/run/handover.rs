//! A waiting runner moves to the updated `job`.
//!
//! A job that waits is held by its own `job _exec ID`, which decides its own admission. An update replaces the installed file,
//! so without this the jobs already waiting go on under the old rules until they start. At the top of each turn of a wait the
//! runner compares the installed file with the one it runs; when they differ it execs the new one: same pid, arguments and
//! environment. Everything it then needs is on the job's record, its place in line included (`launched`, `slot_queued_at`,
//! `queued_at`), and it holds no lock but the record lock, which the exec closes.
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
use std::time::Duration;

/// What `job _handover ID` prints: how a runner hands a waiting job to another binary. Raise it when the successor needs
/// something a predecessor does not leave, and accept the older ones it can still take over.
pub const PROTOCOL: &str = "1";
/// Record key: how often the job's runner moved to an updated binary.
pub const COUNT_KEY: &str = "handovers";
/// Record key: `{"count": moves that failed, "why": the last cause}`.
pub const FAILED_KEY: &str = "handover_failed";
/// How long the new binary has to answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);

/// A file by device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId(u64, u64);

/// The runner's watch of the installed binary.
#[derive(Debug)]
pub struct Handover {
    installed: PathBuf,
    /// The installed file that did not take over: not tried again until another replaces it.
    refused: Cell<Option<FileId>>,
}

impl Handover {
    pub fn new(installed: PathBuf) -> Handover {
        Handover { installed, refused: Cell::new(None) }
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
        if self.refused.get() == Some(file) || !may_move(&state.read_job(id)?) {
            return Ok(());
        }
        if let Err(why) = self.move_to_installed(state, id, stopping) {
            self.refused.set(Some(file));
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
        let mut rec = state.read_job(id)?;
        // `job stop` marks the record before it signals, so a stop under way is seen here or waits for the lock
        if stopping() || rec.contains("stopped_by") || !may_move(&rec) {
            return Ok(());
        }
        let before = rec.clone();
        // fallback: a job that never moved has moved 0 times
        rec.set(COUNT_KEY, rec.i64(COUNT_KEY).unwrap_or(0) + 1);
        state.write_job(&g, &mut rec)?;
        super::exec::append_log(state, id, "moving to the updated job binary; it keeps its place in line")?;
        fallback::flush();
        // a stop that arrives from here on stays pending until the new runner listens for it
        hold_stop_signals(true)?;
        let failed = exec(&self.installed);
        hold_stop_signals(false)?;
        let mut back = before;
        state.write_job(&g, &mut back)?;
        Err(failed)
    }

    fn record_failure(&self, state: &State, id: &str, why: &str) -> Result<()> {
        state.update_job(id, |r| {
            // fallback: the first failure starts the count
            let count = r.get(FAILED_KEY).and_then(|f| f["count"].as_u64()).unwrap_or(0) + 1;
            r.set(FAILED_KEY, serde_json::json!({"count": count, "why": why}));
        })?;
        super::exec::append_log(state, id, &format!("could not move to the updated job binary, so it waits on with the one it started with: {why}"))?;
        fallback::used("runner handover", format!("{id}: {why}"), "the binary this runner started with");
        Ok(())
    }
}

/// A job that waits and holds nothing only this process knows of. A job let past the memory wait moves only once it is queued
/// for the GPU, where it reserves nothing; a paused one keeps its runner.
fn may_move(rec: &JobRecord) -> bool {
    match rec.state() {
        "queued" => true,
        "starting" | "waiting" => !rec.contains("mem_admitted"),
        _ => false,
    }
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

/// Block (`true`) or unblock SIGTERM and SIGINT for the calling thread. A blocked signal stays pending across an exec.
pub fn hold_stop_signals(hold: bool) -> Result<()> {
    // SAFETY: the set is initialised by `sigemptyset` before use; the calls read and write only it and this thread's mask.
    let rc = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(if hold { libc::SIG_BLOCK } else { libc::SIG_UNBLOCK }, &set, std::ptr::null_mut())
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
