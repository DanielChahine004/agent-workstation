//! A waiting runner moves to the updated `job`.
//!
//! A job that waits is held by its own `job _exec ID`, which decides its own admission. An update replaces the installed file,
//! so without this the jobs already waiting go on under the old rules until they start. At the top of each turn of a wait the
//! runner compares the installed file with the one it runs; when they differ it execs the new one: same pid, arguments and
//! environment. Everything it then needs is on the job's record, its place in line included (`launched`, `slot_queued_at`,
//! `queued_at`), and it holds no lock but the record lock, which the exec closes. A job admitted to memory, one queued for the
//! GPU included, keeps its runner: the successor would check its memory again and could take it out of line.
//!
//! The file followed is the one the runner was installed as: its own path, or the install path of `install.json` where that
//! is a link that `job use` and the automatic update switch ([`watched_path`]).
//!
//! Before that, the new file is asked whether it can take the job over (`job _handover ID`): an older binary (a rollback) does
//! not know the question, and would leave the stop signals blocked.

use super::{proc, slots};
use crate::core::config::Config;
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::push::notify::dur_words;
use crate::core::{fallback, Error, Result};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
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
/// How long the new binary has to answer. Well under the unit's `TimeoutStopSec` (30 s).
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// One state of a file. Device and inode alone do not tell two builds apart: a file system hands a freed inode to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
    size: u64,
    /// Seconds and nanoseconds, of the content and of the inode.
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileId {
    /// Of the file at `path`, links followed.
    fn of(path: &Path) -> Result<FileId> {
        let m = std::fs::metadata(path).map_err(|e| Error::io("read", path, e))?;
        Ok(FileId { dev: m.dev(), ino: m.ino(), size: m.size(), modified: (m.mtime(), m.mtime_nsec()), changed: (m.ctime(), m.ctime_nsec()) })
    }
}

/// The path whose file the runner started from `own` follows: the install path of `install.json` where this runner's file is
/// installed through it (the path leads to it, or it is one of the versions `job use` keeps), else `own`.
pub fn watched_path(cfg: &Config, home: &Path, own: PathBuf) -> PathBuf {
    match install_path(cfg, home, &own) {
        Ok(Some(install)) => install,
        Ok(None) => own,
        Err(why) => {
            fallback::used("install path of a runner", why, "the runner's own path: a switched link is not followed");
            own
        }
    }
}

fn install_path(cfg: &Config, home: &Path, own: &Path) -> Result<Option<PathBuf>> {
    let said = |f: crate::cli::ctx::Fail| Error::Other(crate::cli::ctx::describe(&f));
    // none: this machine was not set up with `job install`, so nothing switches a link
    if !crate::cli::install::manifest_path().map_err(said)?.exists() {
        return Ok(None);
    }
    let install = crate::cli::install::read_manifest().map_err(said)?.exe;
    let versions = crate::cli::versions::versions_dir(cfg, home);
    // no such folder: `job use` has kept no version yet
    let kept = versions.canonicalize().is_ok_and(|d| own.starts_with(d));
    Ok((kept || crate::core::exe::is_running(&install)?).then_some(install))
}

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
    /// See [`watched_path`].
    watched: PathBuf,
    retry_after: Duration,
    refused: Cell<Option<Refused>>,
    /// The causes already said of a look that could not be made.
    unread: RefCell<HashSet<String>>,
    /// The start checks have passed, in this runner or the one it took over from.
    checked: Cell<bool>,
}

impl Handover {
    pub fn new(watched: PathBuf, retry_after: Duration) -> Handover {
        Handover { watched, retry_after, refused: Cell::new(None), unread: Default::default(), checked: Cell::new(false) }
    }

    /// The start checks have passed: a successor need not repeat them before the waits.
    pub fn checks_passed(&self) {
        self.checked.set(true);
    }

    /// Call only at the top of a turn of a wait, with no lock held and the command not started. Returns only when the runner
    /// stays: nothing was replaced, the job may not move now, or the move failed (written to the job's log and record, and
    /// counted; the wait goes on with this binary).
    pub fn look(&self, state: &State, id: &str, stopping: &dyn Fn() -> bool) {
        let Err(e) = self.try_move(state, id, stopping) else { return };
        let why = e.to_string();
        // it looks again every turn, so each cause is said once
        if self.unread.borrow_mut().insert(why.clone()) {
            if let Err(e) = self.record_failure(state, id, &why, "") {
                fallback::used_once(id, "runner handover record", format!("{why}; and it could not be recorded: {e}"), "the binary this runner started with");
            }
        }
    }

    fn try_move(&self, state: &State, id: &str, stopping: &dyn Fn() -> bool) -> Result<()> {
        if stopping() || crate::core::exe::is_running(&self.watched)? {
            return Ok(());
        }
        // the file itself, not a link to it: what is asked is what is run, however the link is switched meanwhile
        let target = match self.watched.canonicalize() {
            Ok(t) => t,
            // an update renames over the file, so this is a removal: there is nothing to move to, and the wait goes on
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::Other(format!("the job binary {} was removed", self.watched.display()))),
            Err(e) => return Err(Error::io("read", &self.watched, e)),
        };
        let file = FileId::of(&target)?;
        let refused = self.refused.get().filter(|r| r.file == file);
        if refused.is_some_and(|r| r.times > 1 || r.at.elapsed() < self.retry_after) || !may_move(&state.read_job(id)?) {
            return Ok(());
        }
        if let Err(why) = self.ask_and_move(state, id, &target, file, stopping) {
            // fallback: none before: the first refusal of this file
            let times = refused.map_or(0, |r| r.times) + 1;
            self.refused.set(Some(Refused { file, at: Instant::now(), times }));
            let next = if times > 1 { " (final for this file)".to_string() } else { format!(" (tries again in {})", dur_words(self.retry_after.as_secs_f64())) };
            self.record_failure(state, id, &why.to_string(), &next)?;
        }
        Ok(())
    }

    /// Ask `target` (the state `file`) whether it can take over and run it if so. `Ok` when the runner stays for a reason that
    /// is not the file's: a stop, a pause, another file by now, or a job that may not move any more.
    fn ask_and_move(&self, state: &State, id: &str, target: &Path, file: FileId, stopping: &dyn Fn() -> bool) -> Result<()> {
        let paused_before = state.read_job(id)?.f64("paused_sec");
        if let Err(why) = ask(target, id, stopping) {
            // a stop ended the question, or a pause ran out its time (the asked process is frozen with the job)
            let rec = state.read_job(id)?;
            let interrupted = stopping() || rec.state() == "paused" || rec.f64("paused_sec") != paused_before;
            return if interrupted { Ok(()) } else { Err(why) };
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
        let stayed = super::exec::append_log(state, id, "moving to the updated job binary; it keeps its place in line").and_then(|()| -> Result<Option<Error>> {
            fallback::flush();
            // The last look before the exec: a file renamed in since it was asked (a rollback) is not run unasked. Not
            // `fexecve` of one open file: macOS has none, and what is left is the moment between this look and the exec.
            if FileId::of(target)? != file || FileId::of(&self.watched)? != file {
                super::exec::append_log(state, id, "the job binary changed again meanwhile, so it looks once more")?;
                return Ok(None);
            }
            Ok(Some(exec(target)))
        });
        state.write_job(&g, &mut before)?;
        match stayed {
            Ok(None) => Ok(()),
            Ok(Some(failed)) | Err(failed) => Err(failed),
        }
    }

    /// Count the failure on the record and say it in the job's log, each also when the other cannot be written. `next`: what follows.
    fn record_failure(&self, state: &State, id: &str, why: &str, next: &str) -> Result<()> {
        let recorded = state.update_job(id, |r| {
            // fallback: the first failure starts the count
            let count = r.get(FAILED_KEY).and_then(|f| f["count"].as_u64()).unwrap_or(0) + 1;
            r.set(FAILED_KEY, serde_json::json!({"count": count, "why": why}));
        });
        fallback::used("runner handover", format!("{id}: {why}"), "the binary this runner started with");
        let said = super::exec::append_log(state, id, &format!("could not move to the updated job binary, so it waits on with the one it started with: {why}{next}"));
        recorded.map(|_| ()).and(said)
    }
}

/// A job that waits and was not yet admitted to memory. A paused one keeps its runner.
fn may_move(rec: &JobRecord) -> bool {
    matches!(rec.state(), "starting" | "waiting") && !rec.contains("mem_admitted")
}

/// Ask the binary at `target` whether it can take over job `id`; a stop ends the question at once.
fn ask(target: &Path, id: &str, stopping: &dyn Fn() -> bool) -> Result<()> {
    let answer = proc::run_group_unless(Command::new(target).args(["_handover", id]), ANSWER_WITHIN, stopping)?;
    if !answer.succeeded() || answer.stdout.trim() != PROTOCOL {
        return Err(Error::Other(format!(
            "the new binary cannot take over (`job _handover {id}` answered {:?}, expected {PROTOCOL:?}): {}",
            answer.stdout.trim(),
            answer.stderr.trim()
        )));
    }
    Ok(())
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

/// SIGTERM and SIGINT blocked for the calling thread until this is dropped, which restores the mask it found. A blocked
/// signal stays pending across an exec; a thread started meanwhile has them blocked for good.
#[must_use]
pub struct HeldStopSignals {
    found: libc::sigset_t,
}

impl HeldStopSignals {
    pub fn hold() -> Result<HeldStopSignals> {
        Ok(HeldStopSignals { found: change_mask(libc::SIG_BLOCK, &stop_signals())? })
    }

    /// Unblock both, also what the predecessor of an exec left blocked.
    pub fn release(self) -> Result<()> {
        std::mem::forget(self);
        change_mask(libc::SIG_UNBLOCK, &stop_signals()).map(|_| ())
    }
}

impl Drop for HeldStopSignals {
    fn drop(&mut self) {
        if let Err(e) = change_mask(libc::SIG_SETMASK, &self.found) {
            eprintln!("job: a stop may not reach this runner: {e}");
        }
    }
}

fn stop_signals() -> libc::sigset_t {
    // SAFETY: the set is initialised by `sigemptyset` before it is used; the calls write only it.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        set
    }
}

/// Change this thread's signal mask and return the one it had.
fn change_mask(how: libc::c_int, set: &libc::sigset_t) -> Result<libc::sigset_t> {
    // SAFETY: `set` is an initialised set and `had` is written by the call; only this thread's mask changes.
    let (rc, had) = unsafe {
        let mut had: libc::sigset_t = std::mem::zeroed();
        (libc::pthread_sigmask(how, set, &mut had), had)
    };
    if rc != 0 {
        return Err(Error::Other(format!("cannot change the signal mask: {}", std::io::Error::from_raw_os_error(rc))));
    }
    Ok(had)
}

/// `job _handover ID`: can this binary take over the waiting job? It reads what its runner would read and prints [`PROTOCOL`].
/// A slot the job asks for or holds that the config no longer has is refused: a successor would put the job back to held, or
/// fail it at its start, while this runner still has the config it started with.
pub fn answer(id: &str) -> Result<()> {
    let cfg = Config::load()?;
    let state = cfg.state();
    let rec = state.read_job(id)?;
    if let Some(name) = slots::asked(&rec)?.iter().find(|n| !cfg.slots.contains_key(n)) {
        return Err(Error::Config(slots::unknown(name.as_str(), &cfg.slots)));
    }
    if let Some(c) = slots::held(&rec)?.iter().find(|c| cfg.slots.get(&c.name).is_none_or(|d| c.index.0 >= d.count)) {
        return Err(Error::Config(format!("the job holds {} slot number {}, which the config no longer has", c.name, c.index.0)));
    }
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
