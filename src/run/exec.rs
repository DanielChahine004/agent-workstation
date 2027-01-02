//! The runner (`job _exec ID`): runs inside the job's unit. It waits for `--after` jobs, memory and the GPU, runs the command
//! with its output in the log, and writes the end state (job.py:13429 `cmd_exec`).

use super::memlog;
use super::gpuauto;
use super::linklost;
use super::lockout;
use crate::cli::text::{on_view, Ending, Expect, PASSED_UNEXPECTEDLY, facts};
use crate::core::exit_cause::{self, classify, ExitCause, Facts, Manager};
use super::backend::{Backend, OomSnapshot};
use super::handover::{self, Handover, HeldStopSignals};
use super::gpu::{wait_for_gpu, GpuProbe, NvidiaSmi, Turn};
use super::gpuidle;
use super::on;
use super::backend::UNIT_PREFIX_KEY;
use super::choose::{runner_kind, Kind};
use super::posix::{Posix, MEMORY_MAX_ENV};
use super::systemd::{jobs_slice_of, Systemd};
use super::{backfill, cgroup, commit::{self, CodeState}, diskfloor, diskio, env, longwait, memcheck, notmoved, preflight, quiet, reason, review, sealstat, slots, survivors};
use crate::core::config::{config_path, Config};
use crate::core::record::{JobRecord, JobState, JOB_FAULT_EXIT, EXPECTED_NO_KEY, EXPECT_FAIL_KEY, LIVE, SCORE_ENV, SETUP_BROKEN_ENV, SETUP_BROKEN_EXIT};
use super::jobscan::runner_jobs;
use crate::core::state::{create_dir_all, open_append, remove_file, write_atomic, FileLock, Mode, State};
use crate::core::units::fmt_dur;
use crate::core::{when, Error, Result};
use rustix::process::{kill_process_group, Pid, Signal};
use serde_json::Value;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The command's `oom_score_adj`: the kernel kills it before the runner that records the end.
pub const CHILD_OOM_ADJ: &str = "300";

/// Waits of the runner's loops.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Between looks at the `--after` jobs.
    pub after_poll: Duration,
    /// A job waiting for memory looks again this often.
    pub mem_wait: Duration,
    /// Between looks at the GPU queue.
    pub gpu_poll: Duration,
    /// Between looks at the running command.
    pub child_poll: Duration,
    /// After SIGTERM, the command's process group gets SIGKILL after this long (systemd's own backstop is 30 s).
    pub kill_after: Duration,
    /// Between memory-limit readings by a back-end that enforces `--mem` itself.
    pub watch_every: Duration,
    /// Between GPU utilisation readings while a `--gpu` job's command runs (`gpu_busy_sec`).
    pub gpu_sample: Duration,
    /// A job with no review that runs this long is marked, and its session told (`review::LONG`).
    pub long_run: Duration,
    /// Between CPU readings of a running job, for its idle mark.
    pub idle_sample: Duration,
    /// How long a job's processes use under 1 % of a core before it is marked idle.
    pub idle_after: Duration,
    /// A job that has waited this long for memory or the GPU records why it stays here (`notmoved`)...
    pub reason_after: Duration,
    /// ...and again at most this often.
    pub reason_every: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            after_poll: Duration::from_secs(3),
            mem_wait: Duration::from_secs(memcheck::WAIT_S),
            gpu_poll: Duration::from_secs(2),
            child_poll: Duration::from_millis(250),
            kill_after: Duration::from_secs(20),
            watch_every: Duration::from_secs(1),
            gpu_sample: Duration::from_secs(5),
            long_run: review::LONG,
            idle_sample: Duration::from_secs(10),
            idle_after: Duration::from_secs(180),
            reason_after: Duration::from_secs(120),
            reason_every: Duration::from_secs(300),
        }
    }
}

/// A stop request (SIGTERM or SIGINT) and the command's process group, if it runs.
#[derive(Debug, Default)]
pub struct Stop {
    flag: AtomicBool,
    /// Raised by the signal handler itself, before the watching thread has run.
    signalled: Arc<AtomicBool>,
    at: Mutex<Option<Instant>>,
    child_pgid: AtomicI32,
}

impl Stop {
    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst) || self.signalled.load(Ordering::SeqCst)
    }

    /// The process group a stop signals from now on (a group leader's pid).
    pub(crate) fn watch_child(&self, pid: u32) {
        self.child_pgid.store(pid as i32, Ordering::SeqCst);
    }

    pub(crate) fn kill_child(&self) {
        self.signal(Signal::KILL);
    }

    /// Record the request (the first one's time) and send SIGTERM to the command's process group.
    pub fn request(&self) {
        if !self.flag.swap(true, Ordering::SeqCst) {
            *self.at.lock().expect("stop lock") = Some(Instant::now());
        }
        self.signal(Signal::TERM);
    }

    pub(crate) fn since(&self) -> Option<Duration> {
        self.at.lock().expect("stop lock").map(|t| t.elapsed())
    }

    fn signal(&self, sig: Signal) {
        if let Some(pg) = Pid::from_raw(self.child_pgid.load(Ordering::SeqCst)) {
            match kill_process_group(pg, sig) {
                Ok(()) => {}
                // fallback: ESRCH means the group has already ended, as Python's ProcessLookupError
                Err(rustix::io::Errno::SRCH) => {}
                Err(e) => eprintln!("job: cannot send {sig:?} to process group {}: {e}", pg.as_raw_nonzero()),
            }
        }
    }
}

/// Install SIGTERM and SIGINT handlers before anything else, so an early `job stop` is still recorded as `stopped`.
pub fn install_signals() -> Result<Arc<Stop>> {
    let stop = Arc::new(Stop::default());
    // held while the watching thread starts, so that it never takes them: at a handover the main thread holds them again and
    // a stop stays pending for the successor, whose mask this call then opens
    let held = HeldStopSignals::hold()?;
    for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(sig, stop.signalled.clone()).map_err(|e| Error::Other(format!("cannot install signal handlers: {e}")))?;
    }
    let mut sigs = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT])
        .map_err(|e| Error::Other(format!("cannot install signal handlers: {e}")))?;
    let s = stop.clone();
    std::thread::spawn(move || {
        for _ in sigs.forever() {
            s.request();
        }
    });
    held.release()?;
    Ok(stop)
}

pub struct Ctx<'a> {
    pub state: &'a State,
    pub cfg: &'a Config,
    pub be: &'a dyn Backend,
    pub probe: &'a dyn GpuProbe,
    pub timing: Timing,
    pub home: &'a Path,
    /// The watch of the installed binary; None: the runner stays on the one it runs (the in-process tests).
    pub handover: Option<&'a Handover>,
}

/// Entry point of `job _exec ID`. Exit 0 when the end was recorded (whatever the command's exit); 1 when the runner itself
/// failed (the cause is on stderr and, when the record can be written, in the record's note).
pub fn main(id: &str) -> ExitCode {
    match from_env(id) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("job _exec {id}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn from_env(id: &str) -> Result<()> {
    let stop = install_signals()?;
    let cfg = Config::load()?;
    let state = cfg.state();
    match setup_and_run(&cfg, &state, id, &stop) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Record the cause so the job does not sit as live until it is marked lost; if even that fails, say so too.
            let note = format!("the runner failed: {e}");
            match state.update_job(id, |r| {
                if r.is_live() {
                    r.set("state", "failed");
                    r.set("ended", when::now());
                    r.set("note", note.clone());
                }
            }) {
                Ok(_) => match remove_file(&state.env_path(id)) {
                    Ok(_) => Err(e),
                    Err(e3) => Err(Error::Other(format!("{e}; and the environment file could not be removed: {e3}"))),
                },
                Err(e2) => Err(Error::Other(format!("{e}; and the record could not be updated: {e2}"))),
            }
        }
    }
}

fn setup_and_run(cfg: &Config, state: &State, id: &str, stop: &Stop) -> Result<()> {
    let rec = state.read_job(id)?;
    let exe = crate::core::exe::installed()?;
    let cfg_path = config_path(&crate::core::config::real_env)?;
    let (be, probe): (Box<dyn Backend>, Box<dyn GpuProbe>) = match runner_kind()? {
        Kind::Posix => {
            // The runner leads its own session (a launcher's `sh` is gone) and, on Linux, adopts the command's orphans.
            // a runner that moved to an updated binary leads it already, and a session leader may not start another
            let me = rustix::process::getpid();
            if rustix::process::getsid(None).map_err(|e| Error::Other(format!("cannot read the runner's session: {e}")))? != me {
                rustix::process::setsid().map_err(|e| Error::Other(format!("cannot start a session for the runner: {e}")))?;
            }
            #[cfg(target_os = "linux")]
            rustix::process::set_child_subreaper(Some(rustix::process::getpid())).map_err(|e| Error::Other(format!("cannot become a child subreaper: {e}")))?;
            // fallback: a record with no unit prefix is Python's, whose prefix is `job-`
            let prefix = rec.str(UNIT_PREFIX_KEY).unwrap_or(super::backend::DEFAULT_UNIT_PREFIX).to_string();
            let mut be = Posix::new(cfg.clone(), cfg_path, exe.clone(), &prefix);
            if let Some(m) = env_opt(MEMORY_MAX_ENV)? {
                be = be.with_memory_max(&m);
            }
            (Box::new(be), Box::new(NvidiaSmi::posix(cfg)))
        }
        Kind::Systemd => {
            let slice = need_str(&rec, "slice")?;
            let jobs_slice = jobs_slice_of(slice)?;
            let cg = cgroup::own()?;
            // The unit is named `<prefix><id>.service`; the runner asks about units with the same prefix.
            let prefix = cg
                .rsplit('/')
                .next()
                .and_then(|n| n.strip_suffix(&format!("{id}.service")))
                .ok_or_else(|| Error::Other(format!("not running in a unit named <prefix>{id}.service (cgroup {cg})")))?
                .to_string();
            (Box::new(Systemd::new(cfg.clone(), cfg_path, exe.clone(), &prefix, &jobs_slice)), Box::new(NvidiaSmi::new(cfg, &jobs_slice)))
        }
    };
    let home = std::env::var("HOME").map(std::path::PathBuf::from).map_err(|_| Error::Config("HOME is not set".into()))?;
    let handover = Handover::new(handover::watched_path(cfg, &home, exe), cfg.handover_retry);
    let ctx = Ctx { state, cfg, be: &*be, probe: &*probe, timing: Timing::default(), home: &home, handover: Some(&handover) };
    run(&ctx, id, stop)
}

/// An environment variable that may be unset (None); any other failure is an error.
fn env_opt(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(Error::Config(format!("{name}: {e}"))),
    }
}

fn stamp() -> Result<String> {
    when::format_in(when::now(), &when::local_zone(), "%Y-%m-%d %H:%M:%S")
}

/// Python's `str(value)` for the few fields written into the log header.
fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(o) => o.to_string(),
    }
}

/// The record key of a stop that could not end the job's run on its machine: what is left there and how to end it.
pub const STOP_FAULT_KEY: &str = "remote_stop_fault";

fn need_str<'a>(rec: &'a JobRecord, k: &str) -> Result<&'a str> {
    // the submitter may be an older binary than this runner (an update between the two)
    rec.str(k).ok_or_else(|| Error::Record(format!("{}: record has no `{k}`: started by an older job; run it again", rec.id())))
}

fn stop_note(state: &State, id: &str, place: &str) -> Result<String> {
    let by = state.read_job(id)?.str("stopped_by").filter(|b| !b.is_empty()).map(str::to_string);
    // fallback: no session name means no "from" text
    Ok(["stopped".to_string(), by.map(|b| format!("from {b}")).unwrap_or_default(), place.to_string()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" "))
}

pub(crate) fn rc_of(s: std::process::ExitStatus) -> i64 {
    // fallback: a status with neither code nor signal cannot occur; 0 for the signal
    s.code().map(i64::from).unwrap_or_else(|| -(s.signal().unwrap_or(0) as i64))
}

/// Tries to tell the session of a long unreviewed job before the job is marked with the failure.
const TELL_TRIES: u32 = 5;

/// Where the telling of one long unreviewed job stands.
struct LongWatch {
    /// When to look again.
    next: f64,
    /// Tells that failed.
    tries: u32,
    /// The request now out, as `job tell` writes one.
    sent: Option<PathBuf>,
}

/// One pass for a job that runs with no review: once it has run [`Timing::long_run`] (pauses aside), tell the session that
/// submitted it, and mark it after the message was delivered, or after [`TELL_TRIES`] failures with the last of them. The job
/// is never stopped or failed for this. `ended`: the command has finished, so this is the last pass.
fn watch_long(ctx: &Ctx, id: &str, started: f64, long: &mut Option<LongWatch>, ended: bool) {
    let Some(w) = long else { return };
    match long_pass(ctx, id, started, w, ended) {
        Ok(true) => *long = None,
        Ok(false) => {}
        Err(e) => {
            // fallback: a pass that cannot read or mark the record is logged, and the job runs on
            crate::core::fallback::used("over-2-h mark", format!("{id}: {e}"), "the job runs on, not marked");
            *long = None;
        }
    }
}

fn long_pass(ctx: &Ctx, id: &str, started: f64, w: &mut LongWatch, ended: bool) -> Result<bool> {
    let rec = ctx.state.read_job(id)?;
    let now = when::now();
    let ran = now - started - memcheck::paused_in_run(&rec);
    let limit = ctx.timing.long_run.as_secs_f64();
    let gap = ctx.timing.long_run.min(Duration::from_secs(60)).as_secs_f64();
    let begun = w.tries > 0 || w.sent.is_some();
    if !begun && (rec.state() == "paused" || ran < limit) {
        w.next = now + (limit - ran).max(gap.min(1.0));
        return Ok(false);
    }
    let mark = |untold: Option<String>| -> Result<bool> {
        ctx.state.update_job(id, |r| {
            r.set(review::UNREVIEWED, now);
            if let Some(why) = &untold {
                r.set(review::UNTOLD, why.clone());
            }
        })?;
        append_log(ctx.state, id, review::UNREVIEWED_TEXT)?;
        Ok(true)
    };
    let Some(session) = rec.str("session").filter(|s| !s.is_empty()) else { return mark(Some("the record names no session".into())) };
    let undelivered = || mark(Some("the job ended before the message was delivered".into()));
    let failed = match &w.sent {
        Some(path) => {
            let read = std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()));
            match read {
                Ok(v) if v["state"] == "sent" => return mark(None),
                Ok(v) if v["state"] != "failed" => {
                    if ended {
                        return undelivered();
                    }
                    w.next = now + gap;
                    return Ok(false);
                }
                // fallback: a failed request with no cause says so
                Ok(v) => v["why"].as_str().unwrap_or("no cause was recorded").to_string(),
                Err(e) => format!("{}: {e}", path.display()),
            }
        }
        None => match request_tell(ctx, id, session, &rec, w.tries, now) {
            Ok(path) => {
                w.sent = Some(path);
                if ended {
                    return undelivered();
                }
                w.next = now + gap;
                return Ok(false);
            }
            Err(e) => e.to_string(),
        },
    };
    w.sent = None;
    w.tries += 1;
    crate::core::fallback::used("over-2-h tell", format!("{id}: {failed}"), "tried again later");
    if w.tries >= TELL_TRIES || ended {
        return mark(Some(format!("not told after {} tries: {failed}", w.tries)));
    }
    w.next = now + gap;
    Ok(false)
}

/// Queues the message for the dashboard, as `job tell` does; the request's state says how it went.
fn request_tell(ctx: &Ctx, id: &str, session: &str, rec: &JobRecord, n: u32, now: f64) -> Result<PathBuf> {
    // fallback: a record with no step serves none
    let step = rec.str("step").unwrap_or("none");
    let text = format!("Job {id} (step {step}) has run over 2 h with no review. It keeps running: do not stop it for this. Have a fresh agent review it now, and pass --review AGENT_ID to any further run of over 2 h.");
    queue_tell(ctx.state, &format!("long-{id}-{n}.json"), id, session, &text, now)
}

/// The sender of every message the job manager sends to a session.
pub const SENDER: &str = "Job manager";

/// One message of the job manager about job `id` to `session`, as the request file `name` the dashboard delivers.
pub(crate) fn queue_tell(state: &State, name: &str, id: &str, session: &str, text: &str, now: f64) -> Result<PathBuf> {
    let dir = crate::web::tell::dir(state.dir());
    create_dir_all(&dir)?;
    let request = serde_json::json!({"id": id, "t": now, "from": SENDER, "to": session, "text": text, "state": "queued"});
    let path = dir.join(name);
    write_atomic(&path, request.to_string().as_bytes(), Mode::Default)?;
    Ok(path)
}

/// A job that passed a blocked head and ran longer than its eta delayed it at most that much: said on both records and in
/// both logs.
fn record_overrun(state: &State, rec: &JobRecord, ran: f64) -> Result<()> {
    let (Some(head), Some(eta)) = (rec.str("backfill_past"), rec.str("eta").and_then(when::eta_seconds)) else { return Ok(()) };
    let over = ran - memcheck::paused_in_run(rec) - eta;
    if over <= 0.0 {
        return Ok(());
    }
    let min = (over / 60.0).ceil() as u64;
    // fallback: a job with no name is shown by its ID
    let name_of = |r: &JobRecord| r.str("name").filter(|n| !n.is_empty()).unwrap_or(r.id()).to_string();
    let head_rec = state.read_job_opt(head)?;
    // fallback: a head whose record is gone (pruned) is shown by its ID
    let head_name = head_rec.as_ref().map(name_of).unwrap_or_else(|| head.to_string());
    let mine = format!("backfilled past {head_name}, overran its eta by {min} min");
    state.update_job(rec.id(), |r| r.set("backfill_overran", mine.clone()))?;
    append_log(state, rec.id(), &mine)?;
    if head_rec.is_some() {
        let theirs = format!("{} backfilled past this job, overran its eta by {min} min", name_of(rec));
        state.update_job(head, |r| {
            // fallback: the first overrun starts the list
            let mut list = r.get("backfill_overruns").and_then(Value::as_array).cloned().unwrap_or_default();
            list.push(Value::String(theirs.clone()));
            r.set("backfill_overruns", Value::Array(list));
        })?;
        append_log(state, head, &theirs)?;
    }
    Ok(())
}

pub(crate) fn append_log(state: &State, id: &str, line: &str) -> Result<()> {
    use std::io::Write;
    let path = state.log_path(id);
    open_append(&path)?.write_all(format!("### {line}\n").as_bytes()).map_err(|e| Error::io("write", &path, e))
}

/// `round(x, 1)` of Python (correctly rounded decimal, half to even on the exact binary value).
/// A `--gpu` job's hold on the GPU while its command runs.
struct GpuHold {
    /// When the last reading was taken.
    since: Instant,
    watch: gpuidle::Watch,
    /// The record has its idle mark: it is set once.
    marked: bool,
}

/// Takes one reading into the job's GPU share, writes the share to the record, and marks the job once when it has been idle
/// while another waits. A reading that gives nothing (no `nvidia-smi`, or it failed) counts as unread, not as idle.
fn gpu_sample(ctx: &Ctx, id: &str, hold: &mut Option<GpuHold>) {
    let Some(h) = hold.as_mut() else { return };
    let now = Instant::now();
    let secs = now.duration_since(h.since).as_secs_f64();
    h.since = now;
    let util = match ctx.probe.util() {
        Ok(Some(u)) => Some(u),
        // fallback: logged and counted once; the time is recorded as unread
        Ok(None) => {
            crate::core::fallback::used_once("none", "GPU busy reading", "no GPU utilisation to read", "time recorded as unread");
            None
        }
        // fallback: logged and counted once; the time is recorded as unread
        Err(e) => {
            crate::core::fallback::used_once("err", "GPU busy reading", e, "time recorded as unread");
            None
        }
    };
    let idle = h.watch.add(ctx.cfg.gpu_idle, secs, util);
    if let Err(e) = note_gpu(ctx, id, h, idle) {
        // fallback: the job runs on; the next reading writes again
        crate::core::fallback::used_once(id, "GPU share", e, "not written this round");
    }
}

fn note_gpu(ctx: &Ctx, id: &str, h: &mut GpuHold, idle: Option<(f64, f64)>) -> Result<()> {
    let mark = match idle.filter(|_| !h.marked) {
        Some(window) => {
            let waiting = gpuidle::waiters(&runner_jobs(ctx.state, None)?.jobs, id);
            (!waiting.is_empty()).then(|| gpuidle::idle_value(when::now(), window, &waiting))
        }
        None => None,
    };
    let share = h.watch.share.to_value();
    ctx.state.update_job(id, |r| {
        r.set(gpuidle::SHARE_KEY, share.clone());
        if let Some(v) = &mark {
            r.set(gpuidle::IDLE_KEY, v.clone());
        }
    })?;
    h.marked |= mark.is_some();
    Ok(())
}

/// Ends what is left of the job and names in its record what SIGKILL did not end, before anything of the job is released.
/// Returns that as a note.
fn end_processes(ctx: &Ctx, id: &str, cg: &str, gpu: bool) -> Result<Option<String>> {
    let left = ctx.be.cleanup(cg)?;
    if left.is_empty() {
        return Ok(None);
    }
    let list = serde_json::to_value(&left).map_err(|e| Error::Other(format!("cannot write the survivor list: {e}")))?;
    ctx.state.update_job(id, |r| r.set(survivors::KEY, list.clone()))?;
    let (holds, it) = if left.len() == 1 { ("its", "it is") } else { ("their", "they are") };
    let effect = if gpu { format!("it holds the GPU lock and {holds} memory stays counted") } else { format!("{holds} memory stays counted") };
    let effect = if left.len() == 1 { effect } else { effect.replacen("it holds", "they hold", 1) };
    Ok(Some(format!("still alive after SIGKILL: {}; {effect} until {it} gone: {}", survivors::named(&left), survivors::how_to_free(id, &left))))
}

/// Ends the job's processes when the runner leaves by an error while the command runs; dropped before the GPU lock.
struct EndOnError<'a, 'b> {
    ctx: &'a Ctx<'b>,
    id: &'a str,
    cg: &'a str,
    gpu: bool,
    armed: bool,
}

impl Drop for EndOnError<'_, '_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match end_processes(self.ctx, self.id, self.cg, self.gpu) {
            Ok(None) => {}
            Ok(Some(n)) => eprintln!("job _exec {}: {n}", self.id),
            Err(e) => eprintln!("job _exec {}: the job's processes could not be ended: {e}", self.id),
        }
    }
}

fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().expect("a formatted float parses")
}

/// The folders to hide from the command of job `id` as it starts, searched now and written to its record. None without a
/// rule or for a `--score` job. A back-end that cannot hide them fails the job unless it was let through.
fn hidden_at_start(ctx: &Ctx, id: &str) -> Result<Vec<String>> {
    let rec = ctx.state.read_job(id)?;
    let (Some(file), false) = (&ctx.cfg.sealed_rule, rec.bool("score") == Some(true)) else { return Ok(vec![]) };
    let found = lockout::search(&lockout::Rule::load(file)?, &ctx.cfg.project_roots, ctx.home, Path::new(need_str(&rec, "cwd")?))?.map_err(Error::Other)?;
    let posix = ctx.be.kind() == "posix";
    if posix && !found.folders.is_empty() && rec.bool(lockout::ALLOWED) != Some(true) {
        return Err(Error::Other(format!("sealed folders, which this machine cannot hide, are there now: {}", found.folders.join(", "))));
    }
    ctx.state.update_job(id, |r| r.set(lockout::HIDDEN, serde_json::json!(found.folders)))?;
    Ok(if posix { vec![] } else { found.folders })
}

/// Asked at the top of every turn of a wait: was a stop requested? Before that, a replaced binary takes the runner over.
fn stop_asked(ctx: &Ctx, id: &str, stop: &Stop) -> bool {
    if let Some(h) = ctx.handover {
        h.look(ctx.state, id, &|| stop.is_set());
    }
    stop.is_set()
}

/// Wait while a disk this job would fill is under the floor, saying which on the record (`disk_wait`). False: stopped meanwhile.
fn wait_for_disk(ctx: &Ctx, id: &str, rec: &JobRecord, stop: &Stop) -> Result<bool> {
    let mut waited = false;
    let go = loop {
        let Some(low) = diskfloor::low_for(ctx.cfg, rec)? else { break true };
        if stop_asked(ctx, id, stop) {
            break false;
        }
        mark_disk_wait(ctx, id, &low)?;
        // a runner that moved may arrive here holding its slot: others may take it meanwhile, and this job keeps its place
        if ctx.state.read_job(id)?.contains(slots::HELD_KEY) {
            ctx.state.update_job(id, |r| {
                r.remove(slots::HELD_KEY);
            })?;
        }
        waited = true;
        std::thread::sleep(ctx.timing.mem_wait);
    };
    if waited {
        ctx.state.update_job(id, |r| {
            r.remove("disk_wait");
        })?;
    }
    Ok(go)
}

fn mark_disk_wait(ctx: &Ctx, id: &str, low: &diskfloor::Low) -> Result<()> {
    let why = low.why();
    let rec = ctx.state.read_job(id)?;
    if rec.str("disk_wait") != Some(why.as_str()) || rec.contains("mem_wait") {
        ctx.state.update_job(id, |r| {
            if r.state() != "paused" {
                r.set("state", "waiting");
            }
            r.set("disk_wait", why.clone());
            // a job that waits for disk space is no memory waiter: a runner that moved may arrive here as one
            r.remove("mem_wait");
        })?;
    }
    Ok(())
}

/// The idle mark of one running job (`quiet`).
struct IdleWatch {
    command: i32,
    looked: Instant,
    quiet: quiet::Quiet,
    paused_sec: Option<f64>,
}

impl IdleWatch {
    fn new(command: i32) -> IdleWatch {
        IdleWatch { command, looked: Instant::now(), quiet: Default::default(), paused_sec: None }
    }

    /// Read the job's CPU use once; put the mark on its record or take it off.
    fn look(&mut self, ctx: &Ctx, id: &str) -> Result<()> {
        self.looked = Instant::now();
        let rec = ctx.state.read_job(id)?;
        // a pause (the runner is frozen with the job) is no part of a quiet stretch
        let paused_sec = rec.f64("paused_sec");
        if rec.state() != "running" || paused_sec != self.paused_sec {
            self.paused_sec = paused_sec;
            self.quiet.reset();
        }
        let since = match ctx.be.stats(&rec) {
            Some(s) if rec.state() == "running" => {
                // the runner's own use is not the job's
                let own = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
                let own = own.tv_sec as u64 * 1_000_000 + own.tv_nsec as u64 / 1000;
                let now = when::now();
                self.quiet.sample(now, s.cpu_usec.saturating_sub(own)).filter(|since| now - since >= ctx.timing.idle_after.as_secs_f64())
            }
            _ => {
                self.quiet.reset();
                None
            }
        };
        let mark = since.map(|since| Ok::<_, Error>(serde_json::json!({"since": since, "waits_on": quiet::waits_on(self.command)?.word()}))).transpose()?;
        if rec.get(quiet::IDLE_KEY) != mark.as_ref() {
            ctx.state.update_job(id, |r| match &mark {
                Some(m) => r.set(quiet::IDLE_KEY, m.clone()),
                None => {
                    r.remove(quiet::IDLE_KEY);
                }
            })?;
        }
        Ok(())
    }
}

/// Run one job to its end state. `Ok` means the end (or a stop, a skip, back to held) is recorded.
pub fn run(ctx: &Ctx, id: &str, stop: &Stop) -> Result<()> {
    let state = ctx.state;
    let rec = state.read_job(id)?;
    let mut envmap = state.read_env(id)?;
    env::repoint_pyhook(&mut envmap, &ctx.cfg.opt_root.join("jobs/pyhook"), &env::ensure_pyhook(state)?);
    let cg = ctx.be.own_cgroup()?;
    let pid = std::process::id();
    let mut log = open_append(&state.log_path(id))?;
    // recorded before any wait: the memory start check leaves out what the runners of waiting jobs hold
    state.update_job(id, |r| {
        r.set("cgroup", cg.clone());
        r.set("unit_pid", pid);
    })?;

    // every wait before the command starts (--after, disk, slot, memory, GPU, machine queue) is looked at from here
    let lookout = longwait::Watch::start(ctx.cfg.state(), id.to_string(), ctx.timing.after_poll)?;
    let after = rec.after()?;
    if !after.is_empty() {
        // --after: wait until every dependency is done; give up if one of them did not succeed.
        state.update_job(id, |r| r.set("state", "waiting"))?;
        loop {
            if stop_asked(ctx, id, stop) {
                let note = stop_note(state, id, &format!("while waiting for {}", after.join(", ")))?;
                state.update_job(id, |r| {
                    r.set("state", "stopped");
                    r.set("ended", when::now());
                    r.set("note", note.clone());
                    r.remove("after_wait");
                })?;
                remove_file(&state.env_path(id))?;
                return Ok(());
            }
            let mut deps: Vec<JobRecord> = Vec::new();
            for d in &after {
                deps.push(match state.read_job_opt(d)? {
                    Some(r) => r,
                    // a dependency whose record is gone (pruned) counts as lost, as in Python; an unreadable one is an error
                    None => JobRecord::parse(&format!(r#"{{"id":{},"state":"lost"}}"#, Value::String(d.clone()))).expect("a literal record"),
                });
            }
            super::control::reconcile(state, ctx.be, &mut deps)?;
            let bad: Vec<&JobRecord> = deps.iter().filter(|d| !LIVE.contains(&d.state()) && !matches!(d.state(), "done" | "held")).collect();
            if !bad.is_empty() {
                let note = format!("skipped: {}", bad.iter().map(|d| format!("{} {}", d.id(), d.state())).collect::<Vec<_>>().join(", "));
                use std::io::Write;
                log.write_all(format!("### {} {note}\n", stamp()?).as_bytes()).map_err(|e| Error::io("write", &state.log_path(id), e))?;
                state.update_job(id, |r| {
                    r.set("state", "skipped");
                    r.set("ended", when::now());
                    r.set("note", note.clone());
                    r.remove("after_wait");
                })?;
                remove_file(&state.env_path(id))?;
                return Ok(());
            }
            // held dependencies are not started yet (or put back): wait, do not skip
            let held: Vec<&str> = deps.iter().filter(|d| d.state() == "held").map(|d| d.id()).collect();
            let want: Option<String> = (!held.is_empty()).then(|| format!("waiting for held job {}", held.join(", ")));
            if state.read_job(id)?.str("note").map(str::to_string) != want {
                // fallback: no note means null
                state.update_job(id, |r| r.set("note", want.clone().map(Value::String).unwrap_or(Value::Null)))?;
            }
            let why = after_wait(&deps, when::now());
            if state.read_job(id)?.str("after_wait") != why.as_deref() {
                state.update_job(id, |r| match &why {
                    Some(w) => r.set("after_wait", w.clone()),
                    None => {
                        r.remove("after_wait");
                    }
                })?;
            }
            if why.is_none() {
                break;
            }
            std::thread::sleep(ctx.timing.after_poll);
        }
    }

    let back_to_held = |why: String| -> Result<()> {
        // ready to be started again once fixed; the environment file stays
        state.update_job(id, |r| {
            r.set("state", "held");
            r.set("blocked", why.clone());
            for k in ["started", "queued_at", "cgroup", "unit_pid", "gpu_wait", "launched", "note", diskio::WRITTEN_KEY, diskio::READ_KEY, diskio::SOURCE_KEY, diskio::MISSES_KEY, diskio::UNMEASURED_KEY] {
                r.set(k, Value::Null);
            }
            for k in ["mem_admitted", "mem_claim", "backfill_past", "backfill_note", "backfill_start", backfill::PASSED_SINCE_KEY, backfill::PASSED_BY_KEY, slots::HELD_KEY, slots::HELD_AT_KEY, slots::WAIT_KEY, slots::QUEUED_KEY, notmoved::KEY, "mem_wait", gpuauto::WAIT_KEY, handover::COUNT_KEY, handover::CHECKED_KEY, handover::FAILED_KEY] {
                r.remove(k);
            }
        })?;
        Ok(())
    };
    let disks = |rec: &JobRecord| -> Result<Option<preflight::Disks>> {
        if rec.f64("disk").is_some_and(|d| d != 0.0) {
            Ok(Some(preflight::read_disks(ctx.cfg)?))
        } else {
            Ok(None)
        }
    };

    // an --on job holds only its ssh client here: no PC memory check
    let on_name = rec.str("on").filter(|o| !o.is_empty()).map(String::from);
    let is_on = on_name.is_some();
    // asked on every turn of the memory and GPU waits: stop requested? On the way, why the job stays on this PC
    let watch = std::cell::RefCell::new(notmoved::Watch::new(ctx.timing.reason_after, ctx.timing.reason_every));
    let stopped = || {
        if !is_on {
            if let Err(e) = watch.borrow_mut().tick(ctx.cfg, state, id, envmap.get("PATH").map(String::as_str)) {
                // fallback: the job goes on waiting; only its line about moving is missing
                crate::core::fallback::used("not-moved reason", format!("{id}: {e}"), "no reason recorded this time");
            }
        }
        stop_asked(ctx, id, stop)
    };
    // a runner that took over a wait past the start checks does not repeat them before waiting on; they run again before the start
    let mut checked_before = rec.bool(handover::CHECKED_KEY) == Some(true);
    if checked_before {
        state.update_job(id, |r| {
            r.remove(handover::CHECKED_KEY);
        })?;
        // also said now: it may move again before it reaches them
        if let Some(h) = ctx.handover {
            h.checks_passed();
        }
    }
    // the disk floor before the waits, and again after them: a job under it takes no memory claim and no GPU
    let (stated, reserved, gpu_lock, claims) = loop {
        if !wait_for_disk(ctx, id, &rec, stop)? {
            let note = stop_note(state, id, "while waiting for disk space")?;
            state.update_job(id, |r| {
                r.set("state", "stopped");
                r.set("ended", when::now());
                r.set("note", note.clone());
            })?;
            remove_file(&state.env_path(id))?;
            return Ok(());
        }
        // before waiting for memory: a job that can never fit goes back to held, not into the wait
        if !std::mem::take(&mut checked_before) {
            if let Some(why) = preflight::preflight(state, ctx.be, &rec, disks(&rec)?.as_ref(), ctx.cfg.disk_floor, ctx.home, memcheck::SizeRule::of(ctx.cfg))? {
                return back_to_held(why);
            }
        }
        if let Some(h) = ctx.handover {
            h.checks_passed();
        }
        // the named slots first: a job waiting for one reserves no memory and holds no GPU
        let asked = slots::asked(&rec)?;
        let mut claims = vec![];
        if !asked.is_empty() {
            if let Some(name) = asked.iter().find(|n| !ctx.cfg.slots.contains_key(n)) {
                return back_to_held(slots::unknown(name.as_str(), &ctx.cfg.slots));
            }
            match slots::wait_for_slots(state, ctx.be, id, &ctx.cfg.slots, &|| stop_asked(ctx, id, stop), ctx.timing.gpu_poll)? {
                Some(c) => claims = c,
                None => {
                    let note = stop_note(state, id, "while waiting for a slot")?;
                    state.update_job(id, |r| {
                        r.set("state", "stopped");
                        r.set("ended", when::now());
                        r.set("note", note.clone());
                        r.remove(slots::WAIT_KEY);
                    })?;
                    remove_file(&state.env_path(id))?;
                    return Ok(());
                }
            }
        }
        // a GPU run nobody OK'd waits out the CPU jobs' memory first, claiming none of its own
        if gpuauto::applies(&rec) && !gpuauto::wait(state, ctx.be, id, ctx.cfg.gpu_auto_cpu_max, &stopped, ctx.timing.mem_wait)? {
            let note = stop_note(state, id, "while waiting for memory")?;
            state.update_job(id, |r| {
                r.remove("mem_wait");
                r.remove(gpuauto::WAIT_KEY);
                r.set("state", "stopped");
                r.set("ended", when::now());
                r.set("note", note.clone());
            })?;
            remove_file(&state.env_path(id))?;
            return Ok(());
        }
        // before the GPU queue: never hold the GPU while waiting for memory
        let mem_wait = if is_on { Some((memcheck::StatedNeed(on::ON_MEM), memcheck::Reservation(on::ON_MEM))) } else { memcheck::wait_for_memory(state, ctx.be, ctx.probe, id, &rec, ctx.cfg.backfill, memcheck::SizeRule::of(ctx.cfg), &stopped, ctx.timing.mem_wait, memlog::Limits::of(ctx.cfg))?.filter(|_| !stop.is_set()) };
        let (stated, reserved) = match mem_wait {
            Some(n) => n,
            None => {
                let note = stop_note(state, id, "while waiting for memory")?;
                let g = state.lock_db()?;
                let mut r = state.read_job(id)?;
                r.remove("mem_wait");
                r.set("state", "stopped");
                r.set("ended", when::now());
                r.set("note", note);
                state.write_job(&g, &mut r)?;
                drop(g);
                remove_file(&state.env_path(id))?;
                return Ok(());
            }
        };
        let mut gpu_lock: Option<FileLock> = None;
        // the machine's own queue, not the PC's GPU one
        if let Some(on_name) = &on_name {
            if !on::queue_wait(state, ctx.be, id, &rec, &|| stop_asked(ctx, id, stop), ctx.timing.gpu_poll)? {
                let note = stop_note(state, id, &format!("while waiting for {on_name}"))?;
                state.update_job(id, |r| {
                    r.set("state", "stopped");
                    r.set("ended", when::now());
                    r.set("note", note.clone());
                })?;
                remove_file(&state.env_path(id))?;
                return Ok(());
            }
        }
        if rec.bool("gpu") == Some(true) {
            let mark = |r: &mut JobRecord| {
                r.set("cgroup", cg.clone());
                r.set("unit_pid", pid);
            };
            match wait_for_gpu(state, ctx.be, ctx.probe, id, &mark, &stopped, ctx.timing.gpu_poll)? {
                Turn::Taken(l) => gpu_lock = Some(l),
                Turn::Stopped => {
                    let note = stop_note(state, id, "while queued for the GPU")?;
                    state.update_job(id, |r| {
                        r.set("state", "stopped");
                        r.set("ended", when::now());
                        r.set("note", note.clone());
                    })?;
                    remove_file(&state.env_path(id))?;
                    return Ok(());
                }
            }
        }
        // the CPU jobs may have grown during the other waits
        let grown = gpuauto::applies(&rec) && gpuauto::block(state, ctx.be, id, ctx.cfg.gpu_auto_cpu_max)?.is_some();
        if !grown && diskfloor::low_for(ctx.cfg, &rec)?.is_none() {
            break (stated, reserved, gpu_lock, claims);
        }
        drop(gpu_lock);
        state.update_job(id, |r| {
            for k in ["mem_admitted", "mem_claim", "backfill_start", backfill::PASSED_SINCE_KEY, backfill::PASSED_BY_KEY, "queued_at", "gpu_wait", slots::HELD_KEY, slots::HELD_AT_KEY, slots::QUEUED_KEY] {
                r.remove(k);
            }
        })?;
    };
    // things may have changed while it waited
    if let Some(why) = preflight::preflight(state, ctx.be, &rec, disks(&rec)?.as_ref(), ctx.cfg.disk_floor, ctx.home, memcheck::SizeRule::of(ctx.cfg))? {
        return back_to_held(why);
    }
    if let Some(why) = review::blocks_start(&rec).map_err(Error::Record)? {
        return back_to_held(why);
    }

    // A job paused while it waited (nothing of it runs yet to freeze) starts only once it is resumed.
    let mut was_paused = false;
    let started = loop {
        // a resumed job is at its start again: the floor is looked at once more
        let low = if was_paused { diskfloor::low_for(ctx.cfg, &rec)? } else { None };
        if let Some(low) = &low {
            mark_disk_wait(ctx, id, low)?;
        }
        let g = state.lock_db()?;
        let mut r = state.read_job(id)?;
        was_paused |= r.state() == "paused";
        if r.state() != "paused" && low.is_none() {
            r.remove("disk_wait");
            let started = when::now();
            r.set("state", "running");
            r.set("started", started);
            r.set("cgroup", cg.clone());
            r.set("unit_pid", pid);
            r.set(memcheck::MEM_NEED_KEY, stated.0);
            r.set(memcheck::MEM_RESERVE_KEY, reserved.0);
            r.remove("mem_admitted");
            r.remove("mem_claim");
            r.remove("backfill_start");
            r.remove(notmoved::KEY);
            // what was paused before now is no part of the run (a holder's end, an overrun)
            if let Some(p) = r.get("paused_sec").cloned() {
                r.set("paused_before_start", p);
            }
            state.write_job(&g, &mut r)?;
            break started;
        }
        drop(g);
        if stop.is_set() {
            let note = stop_note(state, id, "while paused")?;
            state.update_job(id, |r| {
                r.set("state", "stopped");
                r.set("ended", when::now());
                r.set("note", note.clone());
            })?;
            remove_file(&state.env_path(id))?;
            return Ok(());
        }
        std::thread::sleep(ctx.timing.child_poll);
    };
    drop(lookout);
    let oom0: OomSnapshot = ctx.be.oom_snapshot(&cg);
    // an --on job's `cmd` is the script the tool made: the header leads with the words the user gave
    let command = match on_view(&rec) {
        Some(v) => format!("{}\n### ran on {} by this script:\n### $ {}", v.command, py_str(rec.get("on")), v.script),
        None => py_str(rec.get("cmd")),
    };
    let header = format!(
        "### job {id} [{}] by {} -- {}\n### {}  cwd={}  threads={}\n### $ {command}\n",
        py_str(rec.get("project")),
        py_str(rec.get("by")),
        py_str(rec.get("why")),
        stamp()?,
        py_str(rec.get("cwd")),
        py_str(rec.get("threads"))
    );
    {
        use std::io::Write;
        log.write_all(header.as_bytes()).map_err(|e| Error::io("write", &state.log_path(id), e))?;
        if let Some(note) = state.read_job(id)?.str("backfill_note") {
            log.write_all(format!("### {note}\n").as_bytes()).map_err(|e| Error::io("write", &state.log_path(id), e))?;
        }
    }
    let log_err = log.try_clone().map_err(|e| Error::io("duplicate", &state.log_path(id), e))?;
    // searched again now, after every wait: what was made while the job waited is hidden too
    let folders = hidden_at_start(ctx, id)?;
    // the code the command runs on, read now: a held or queued job starts long after it was registered
    let code = CodeState::of_job(rec.str("code"), Path::new(need_str(&rec, "cwd")?), envmap.get("PATH").map(String::as_str));
    let stamped = state.update_job(id, |r| code.write_at_start(r))?;
    if let Some(warning) = code.warning_at_start(&stamped) {
        append_log(state, id, &warning)?;
    }
    commit::set_env(&stamped, &mut envmap);
    // a desk command runs only as the user's tap saw it: the record, its scripts and its saved environment are compared here, after every wait
    crate::cmdcard::desk::at_spawn(&rec, state).map_err(|e| Error::Other(format!("desk command not run: {e}")))?;
    // only a scoring run's command reads `JOB_SCORE`: one inherited from whoever submitted the job is removed
    if rec.scoring() {
        envmap.insert(SCORE_ENV.into(), "1".into());
    } else {
        envmap.remove(SCORE_ENV);
    }
    slots::set_env(&ctx.cfg.slots, &claims, &mut envmap)?;
    let shell = ["/bin/bash", "-c", need_str(&rec, "cmd")?];
    let mut cmd = if folders.is_empty() {
        let mut c = Command::new(shell[0]);
        c.args(&shell[1..]);
        c
    } else {
        lockout::hidden_command(&folders, &shell)
    };
    cmd.current_dir(need_str(&rec, "cwd")?)
        .env_clear()
        .envs(&envmap)
        .env(SETUP_BROKEN_ENV, SETUP_BROKEN_EXIT.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    // SAFETY: the closure runs between fork and exec and calls only async-signal-safe syscalls without allocating
    // (`setsid`, `open`, `write`, `close`); an error makes the spawn fail loudly with its cause.
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid().map_err(std::io::Error::from)?;
            // Linux only: macOS has no OOM score, so the command keeps the default
            #[cfg(target_os = "linux")]
            let fd = rustix::fs::open(rustix::cstr!("/proc/self/oom_score_adj"), rustix::fs::OFlags::WRONLY, rustix::fs::Mode::empty())
                .map_err(std::io::Error::from)?;
            #[cfg(target_os = "linux")]
            rustix::io::write(&fd, CHILD_OOM_ADJ.as_bytes()).map_err(std::io::Error::from)?;
            Ok(())
        });
    }
    // a stop that came since the last wait (during the checks for the start) has no command to signal yet: none is started
    if stop.is_set() {
        let note = stop_note(state, id, "before its command started")?;
        state.update_job(id, |r| {
            r.set("state", "stopped");
            r.set("ended", when::now());
            r.set("note", note.clone());
            r.remove("started");
        })?;
        remove_file(&state.env_path(id))?;
        return Ok(());
    }
    // fallback: message text only
    // fallback: the directory name in this error message only; a record without one shows a question mark
    let mut child = cmd.spawn().map_err(|e| Error::Other(format!("cannot start the command (bash -c in {}): {e}", rec.str("cwd").unwrap_or("?"))))?;
    stop.child_pgid.store(child.id() as i32, Ordering::SeqCst); // setsid: the group id is the pid
    let mut on_error = EndOnError { ctx, id, cg: &cg, gpu: rec.bool("gpu") == Some(true), armed: true };
    ctx.be.note_command(id, child.id())?;
    // The record says `running` while the commit is still being read, so a pause may have come before the command existed.
    // Without systemd a freeze reaches only what runs at that moment: freeze again, now that it does.
    if ctx.be.kind() == "posix" {
        let _g = state.lock_db()?;
        if state.read_job(id)?.state() == "paused" {
            ctx.be.freeze(id)?;
        }
    }
    if stop.is_set() {
        stop.request();
    }
    let mut watched: Option<Instant> = None;
    // a --gpu job's GPU use: utilisation x time since the last reading (job.py `gpu_sample`)
    let mut gpu_hold = (rec.bool("gpu") == Some(true)).then(|| GpuHold { since: Instant::now(), watch: Default::default(), marked: false });
    // watches a job with no review for running too long; None once marked, or with a review
    // an `unchecked` review of a short eta is a string: only a checked one is an object
    let mut long = (!rec.get("review").is_some_and(|v| v.is_object()) && !rec.contains(review::UNREVIEWED)).then_some(LongWatch { next: started + ctx.timing.long_run.as_secs_f64(), tries: 0, sent: None });
    // an --on job's processes here are only its ssh client: their use says nothing of the run
    let mut idle = (!is_on).then(|| IdleWatch::new(child.id() as i32));
    let mut meter = diskio::Meter::new(ctx.be.kind(), &cg, is_on);
    let (mut sampled, mut persisted): (Option<Instant>, Option<(Instant, diskio::Reading)>) = (None, None);
    let status = loop {
        // the bytes read and written, kept in the record while the command runs: a runner that is killed leaves its last figure
        if sampled.is_none_or(|t| t.elapsed() >= diskio::SAMPLE) {
            sampled = Some(Instant::now());
            let reading = meter.sample(id).clone();
            if persisted.as_ref().is_none_or(|(t, last)| t.elapsed() >= diskio::PERSIST && *last != reading) {
                state.update_job(id, |r| reading.write_to(r))?;
                persisted = Some((Instant::now(), reading));
            }
        }
        if let Some(w) = idle.as_mut().filter(|w| w.looked.elapsed() >= ctx.timing.idle_sample) {
            if let Err(e) = w.look(ctx, id) {
                crate::core::fallback::used_once(id, "idle mark", e, "no idle mark this round");
            }
        }
        if long.as_ref().is_some_and(|w| when::now() >= w.next) {
            watch_long(ctx, id, started, &mut long, false);
        }
        if let Some(s) = child.try_wait().map_err(|e| Error::Other(format!("cannot wait for the command: {e}")))? {
            break s;
        }
        // orphans of the command that have ended are collected now, not at the end (a zombie holds a process slot)
        ctx.be.reap_orphans(child.id())?;
        // A back-end with no cgroup limit enforces `--mem` here; over it, the job is stopped like `job stop` does.
        if watched.is_none_or(|t| t.elapsed() >= ctx.timing.watch_every) {
            watched = Some(Instant::now());
            if ctx.be.watch(&rec, &cg).is_some() {
                stop.request();
            }
        }
        if gpu_hold.as_ref().is_some_and(|h| h.since.elapsed() >= ctx.timing.gpu_sample) {
            gpu_sample(ctx, id, &mut gpu_hold);
        }
        // KillMode=mixed: systemd signals only this runner; escalate ourselves before its 30 s timeout.
        if stop.since().is_some_and(|t| t > ctx.timing.kill_after) {
            stop.signal(Signal::KILL);
        }
        std::thread::sleep(ctx.timing.child_poll);
    };
    let mut rc = rc_of(status);
    // ssh's own error after the run reached the machine: the run is detached and may go on, so the job follows it again
    let mut link_fault = None;
    if is_on && classify(rc, Facts { on: true, ..Facts::ran(false, false) }) == ExitCause::SshError && !stop.is_set() {
        // fallback: a job that follows no other run has its own
        let run_id = rec.str("reattach_of").unwrap_or(id);
        match linklost::logged(&state.log_path(id), run_id)? {
            linklost::Logged::Not => {}
            // a command from before the script said where it is never says `reached`: its 255 stands, unless it is a follower
            linklost::Logged::Unknown if !rec.str("cmd").is_some_and(on::says_where_it_is) && rec.str("reattach_of").is_none() => {}
            logged @ (linklost::Logged::MayGoOn | linklost::Logged::Unknown) => {
                // without marker lines nothing can be said of the start: never the short bound of an unanswered one
                let start = if logged == linklost::Logged::Unknown && rec.str("cmd").is_some_and(on::says_where_it_is) { linklost::Start::Unknown } else { linklost::Start::Seen };
                let followed = linklost::follow(ctx, id, run_id, &rec, start, &envmap, stop)?;
                (rc, link_fault) = (followed.rc, followed.fault);
            }
            // the link broke between the run's last line and ssh's own end: the machine's code stands, and the normal end follows
            linklost::Logged::Ended(code) => rc = code,
            linklost::Logged::Lost => (rc, link_fault) = (JOB_FAULT_EXIT, Some("outcome lost on the node: the run left no readable exit code (it was killed, the machine restarted, or its disk filled)".into())),
        }
    }
    // a `job reattach` follows only: where the machine has no run it started nothing, and says so
    if is_on && rc == JOB_FAULT_EXIT && !stop.is_set() && link_fault.is_none() {
        if let Some(run_id) = rec.str("reattach_of") {
            if linklost::logged(&state.log_path(id), run_id)? == linklost::Logged::Not {
                // fallback: message text only; a cluster job's record has `on`
                link_fault = Some(format!("no run of {run_id} on {}: nothing was started", rec.str("on").unwrap_or("?")));
            }
        }
    }
    watch_long(ctx, id, started, &mut long, true);
    let ran_until = when::now();
    // a stopped --on job also stops its run on the machine, which a lost link would have left going (it runs detached)
    let remote_stop_failed: Option<String> = match (&on_name, stop.is_set()) {
        (Some(name), true) => {
            // fallback: a job that follows no other run stops its own; a follower stops the run it follows
            let run_id = rec.str("reattach_of").unwrap_or(id);
            let machine = on::machine_for(&ctx.cfg.machines_file, &ctx.cfg.never_on, name).and_then(|m| Ok((need_str(&rec, "project")?, m)));
            let (ssh, outcome) = match machine {
                Ok((project, m)) => (m.ssh.clone(), on::stop_remote(&["ssh"], &m, project, run_id)),
                Err(e) => (name.clone(), on::RemoteStop::Unreachable { why: e.to_string() }),
            };
            let said = outcome.say(name, &ssh, run_id);
            use std::io::Write;
            open_append(&state.log_path(id))?.write_all(format!("### stopping the run on {name}: {said}\n").as_bytes()).map_err(|e| Error::io("write", &state.log_path(id), e))?;
            outcome.failed().then_some(said)
        }
        // fallback: a job that was not stopped, or not a cluster job, has no run on a machine to stop
        _ => None,
    };
    gpu_sample(ctx, id, &mut gpu_hold);
    // the shell has ended; what it started (also outside its process group) ends now, before anything of the job is released
    meter.sample(id); // processes the command left are still there
    let left_note = end_processes(ctx, id, &cg, on_error.gpu)?;
    let disk_bytes = meter.sample(id).clone();
    on_error.armed = false; // only now: an error above leaves the guard to try again
    let final_peak = ctx.be.final_peak();

    let cur = state.read_job(id)?;
    let s = ctx.be.stats(&cur);
    if s.is_none() {
        crate::core::fallback::used("end-of-run readings", format!("no cgroup readings for {id}"), "cpu_sec and mem_peak null");
    }
    let oom_note = ctx.be.oom_note(&cur, &cg, &oom0);
    if let Some(note) = &oom_note {
        memlog::kill(state, memlog::Limits::of(ctx.cfg), ctx.be, id, note);
    }
    let manager = if oom_note.is_some() {
        Manager::OomKilled
    } else if stop.is_set() {
        Manager::Stopped
    } else {
        Manager::Ran
    };
    let gpu_oom = rc != 0 && reason::gpu_out_of_memory(&reason::tail_text(&state.log_path(id), 200), &reason::record_commands(&rec));
    let mut cause = classify(rc, Facts { on: is_on, gpu_oom, manager, ..facts(rec.str("cmd"), rec.bool("check") == Some(true)) });
    let mut judged: Option<Ending> = None; // set only when the command ran to its own end
    let (mut end_state, mut note): (&str, Option<String>) = match manager {
        Manager::OomKilled => (cause.state().as_str(), oom_note),
        Manager::Stopped => {
            let by = cur.str("stopped_by").filter(|b| !b.is_empty()).is_some();
            (cause.state().as_str(), if by { Some(stop_note(state, id, "")?) } else { None })
        }
        Manager::Ran => {
            let expect = if rec.bool(EXPECT_FAIL_KEY) == Some(true) { Expect::Fail } else { Expect::Pass };
            let e = Ending::of(cause.state(), expect);
            judged = Some(e);
            (e.state().as_str(), None)
        }
    };
    if let (Some(fault), false) = (link_fault, stop.is_set()) {
        (end_state, note, judged) = ("failed", Some(fault), None);
    }
    // what the exit itself says; a later fault that changes the state is the job tool's own
    let exit_end = end_state.to_string();
    // a run not known to have ended on its machine is not `stopped`: the job failed, and says what is left
    if let Some(fault) = remote_stop_failed {
        end_state = "failed";
        note = Some(match note {
            Some(n) => format!("{n}; {fault}"),
            None => fault.clone(),
        });
        state.update_job(id, |r| r.set(STOP_FAULT_KEY, fault.clone()))?;
    }
    // --fetch: only a run that ended `done` is fetched; a failed fetch fails the job, with the cause
    let (end_state, note, fetched) = if is_on {
        let e = linklost::fetch(ctx, id, &rec, rc, end_state, note, stop)?;
        (e.state, e.note, e.fetched)
    } else {
        (end_state.to_string(), note, None)
    };
    let note = match (note, left_note) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (a, b) => a.or(b),
    };
    // a scoring run that ended `done` says so beside its folders; if it cannot, the job fails with the cause
    let (end_state, note) = if end_state == JobState::Done.as_str() && cur.scoring() {
        match mark_scored(state, &cur) {
            Ok(line) => {
                append_log(state, id, &line)?;
                (end_state, note)
            }
            Err(e) => {
                let fault = format!("the run scored, but {} was not written: {e}", sealstat::FILE);
                (JobState::Failed.as_str().to_string(), Some(match note {
                    Some(n) => format!("{n}; {fault}"),
                    None => fault,
                }))
            }
        }
    } else {
        (end_state, note)
    };
    if end_state != exit_end {
        cause = if end_state == JobState::Stopped.as_str() { ExitCause::Stopped } else { ExitCause::JobFault };
    }
    cause.count_unclassified(id, rc);
    {
        use std::io::Write;
        let footer = format!(
            "\n### {} {end_state} (exit {rc}) after {}{}\n",
            stamp()?,
            fmt_dur(Some(when::now() - started)),
            // fallback: no note means no text
            note.as_ref().map(|n| format!("  {n}")).unwrap_or_default()
        );
        // the command has ended, so no one else writes the log now
        open_append(&state.log_path(id))?.write_all(footer.as_bytes()).map_err(|e| Error::io("write", &state.log_path(id), e))?;
    }
    // a later fault (a remote run not stopped, a failed fetch) makes the job `failed`: what was expected no longer counts
    let expected_no = judged == Some(Ending::SaidNoAsExpected) && end_state == JobState::Done.as_str();
    let passed_unwanted = judged == Some(Ending::PassedUnexpectedly) && end_state == JobState::CheckNo.as_str();
    let why_failed = JobState::ended_nonzero(&end_state).then(|| {
        // a command that succeeded has no error line to look for
        if passed_unwanted {
            return (PASSED_UNEXPECTEDLY.to_string(), None);
        }
        // once, from the log's tail (the footer line is already in it)
        // fallback: logged each time by fallback::used
        let cap = ctx.be.jobs_cap_text().unwrap_or_else(|e| {
            crate::core::fallback::used("jobs cap text", e, "`?`");
            "?".into()
        });
        reason::failure_reason(&reason::tail_text(&state.log_path(id), 200), 160, &cap, &reason::record_commands(&rec))
    });
    let cpu_sec = s.as_ref().map(|s| round1(s.cpu_usec as f64 / 1e6));
    // CPU pressure: `cpu_wait_sec` = some thread waited for a CPU, `cpu_stall_sec` = all did (null without a reading)
    let psi = |u: Option<u64>| u.map(|u| round1(u as f64 / 1e6));
    let (cpu_wait_sec, cpu_stall_sec) = (s.as_ref().and_then(|s| psi(s.cpu_some_usec)), s.as_ref().and_then(|s| psi(s.cpu_full_usec)));
    let gpu_busy_sec = gpu_hold.map(|h| round1(h.watch.share.busy.0));
    // the samples of a short job miss its peak; the finished command's own accounting does not
    let mem_peak = match (s.as_ref().and_then(|s| s.mem_peak), final_peak) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    state.update_job(id, |r| {
        r.set("state", end_state.clone());
        r.remove(quiet::IDLE_KEY);
        disk_bytes.write_to(r);
        if let Some(files) = &fetched {
            r.set("fetched", files.clone());
        }
        r.set("exit", rc);
        r.set(exit_cause::KEY, cause.words());
        if expected_no {
            r.set(EXPECTED_NO_KEY, true);
        }
        r.set("ended", when::now());
        // fallback: an unmeasured value is stored as null
        r.set("note", note.clone().map(Value::String).unwrap_or(Value::Null));
        // fallback: an unmeasured value is stored as null
        r.set("cpu_sec", cpu_sec.map(Value::from).unwrap_or(Value::Null));
        // fallback: an unmeasured value is stored as null
        r.set("mem_peak", mem_peak.map(Value::from).unwrap_or(Value::Null));
        // fallback: an unmeasured value is stored as null (a job without --gpu has no GPU time)
        r.set("gpu_busy_sec", gpu_busy_sec.map(Value::from).unwrap_or(Value::Null));
        // fallback: an unmeasured value is stored as null
        r.set("cpu_wait_sec", cpu_wait_sec.map(Value::from).unwrap_or(Value::Null));
        // fallback: an unmeasured value is stored as null
        r.set("cpu_stall_sec", cpu_stall_sec.map(Value::from).unwrap_or(Value::Null));
        if let Some((line, hint)) = &why_failed {
            r.set("reason", if line.is_empty() { Value::Null } else { Value::String(line.clone()) });
            // fallback: an unmeasured value is stored as null
            r.set("hint", hint.clone().map(Value::String).unwrap_or(Value::Null));
        }
    })?;
    // after the end state: the record of an overrun is a note on a finished job and never changes its result
    if let Err(e) = record_overrun(state, &cur, ran_until - started) {
        crate::core::fallback::used("overrun record", format!("{id}: {e}"), "the job's result kept, the overrun not fully recorded");
    }
    remove_file(&state.env_path(id))?;
    drop(gpu_lock);
    Ok(())
}

/// Write the status beside the folders of a scoring run that ended `done`; returns the lines for its log.
fn mark_scored(state: &State, rec: &JobRecord) -> Result<String> {
    let named = sealstat::Named::of(rec)?;
    let dirs: Vec<String> = named.made.iter().chain(&named.scored).map(|d| d.path().display().to_string()).collect();
    if dirs.is_empty() {
        return Ok(format!("this record names no --sealed or --sealed-make folder (registered before them): no {} written", sealstat::FILE));
    }
    let mut said = format!("{} written beside: {}", sealstat::FILE, dirs.join(", "));
    for dir in sealstat::mark(state, rec, &named, when::now())? {
        said += &format!("\n{}: scored, generation not recorded", dir.path().display());
    }
    Ok(said)
}

/// Why a `--after` job still waits, from its dependencies in the order given: the first unfinished one, when it ends if
/// that is known, and how many more. None: every one is done. (A failed one never gets here: the job is skipped.)
fn after_wait(deps: &[JobRecord], now: f64) -> Option<String> {
    let mut unfinished = deps.iter().filter(|d| d.state() != "done");
    let first = unfinished.next()?;
    let mut text = format!("waits for {} ({}) to end", first.id(), reason::clip(&crate::cli::held::purpose(first), 40));
    match first.state() {
        "running" => {
            // a run with no eta or no start time gets no time left
            if let (Some(eta), Some(start)) = (first.str("eta").and_then(when::eta_seconds), first.f64("started")) {
                // fallback: a job never paused has no paused time
                let left = eta - (now - start - first.f64("paused_sec").unwrap_or(0.0));
                if left > 0.0 {
                    text += &format!(", about {} min left", (left / 60.0).ceil());
                } else {
                    text += ", past its eta";
                }
            }
        }
        "held" => text += "; that job is held, not started yet",
        "link-lost" => text += "; the link to its machine dropped, it is being reattached",
        "paused" => text += "; that job is paused",
        _ => text += "; that job is queued itself",
    }
    let rest = unfinished.count();
    if rest > 0 {
        text += &format!("; and {rest} more");
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::all_jobs;
    use crate::core::slots::{SlotDef, SlotIndex, SlotName};
    use crate::core::testutil::scratch;
    use crate::run::fake::{Fake, Probe};
    use serde_json::json;
    use std::sync::atomic::Ordering::SeqCst;

    struct Fx {
        cfg: Config,
        state: State,
        fake: Fake,
        probe: Probe,
        home: std::path::PathBuf,
    }

    fn fast() -> Timing {
        Timing {
            long_run: Duration::from_secs(2 * 3600),
            after_poll: Duration::from_millis(30),
            mem_wait: Duration::from_millis(30),
            idle_sample: Duration::from_millis(100),
            idle_after: Duration::from_millis(300),
            gpu_poll: Duration::from_millis(30),
            child_poll: Duration::from_millis(20),
            kill_after: Duration::from_millis(400),
            watch_every: Duration::from_millis(100),
            gpu_sample: Duration::from_millis(50),
            reason_after: Duration::from_millis(100),
            reason_every: Duration::from_millis(100),
        }
    }

    fn fx(name: &str) -> Fx {
        fx_env(name, &[])
    }

    /// A runner whose disk floor is 15G and whose disks report what the returned file says is free.
    fn fx_floor(name: &str, free: &str) -> (Fx, std::path::PathBuf) {
        let file = scratch(&format!("{name}_free")).join("free");
        std::fs::write(&file, free).unwrap();
        let path = file.display().to_string();
        (fx_env(name, &[("JOB_DISK_FLOOR", "15G"), ("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_FREE", &path)]), file)
    }

    #[test]
    fn a_job_under_the_disk_floor_waits_with_the_reason_and_starts_when_space_returns() {
        let (f, free) = fx_floor("exec_floor_wait", "9G");
        let f = std::sync::Arc::new(f);
        f.submit(A, "echo go", json!({}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("the disk wait", || f.rec(A).str("disk_wait").is_some() || f.rec(A).state() == "done");
        assert_eq!(f.rec(A).state(), "waiting");
        assert_eq!(f.rec(A).str("disk_wait"), Some("the test disk has 9.0G free, under the disk floor of 15.0G (config key disk_floor): free space, or add --force-disk for this one job"));
        std::fs::write(&free, "100G").unwrap();
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "done");
        assert!(!r.contains("disk_wait"), "the reason is cleared: {}", r.to_text());
    }

    #[test]
    fn a_stop_while_waiting_for_disk_space_is_recorded_as_stopped() {
        let (f, _) = fx_floor("exec_floor_stop", "9G");
        f.submit(A, "echo never", json!({"stopped_by": "someone"}));
        let stop = Stop::default();
        stop.request();
        run(&f.ctx(), A, &stop).unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "stopped");
        assert_eq!(r.str("note"), Some("stopped from someone while waiting for disk space"));
    }

    #[test]
    fn force_disk_runs_a_job_under_the_floor() {
        let (f, _) = fx_floor("exec_floor_force", "9G");
        f.submit(A, "echo go", json!({"force_disk": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    fn fx_env(name: &str, extra: &[(&str, &str)]) -> Fx {
        let dir = scratch(name);
        let home = std::env::var("HOME").unwrap();
        let sd = dir.display().to_string();
        let cfg = Config::parse(None, "t", &|n| match n {
            "HOME" => Some(home.clone()),
            "JOBS_STATE" => Some(sd.clone()),
            _ => extra.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string()).or_else(|| (n == "JOB_DISK_FLOOR").then(|| "0".to_string())),
        })
        .unwrap();
        let state = cfg.state();
        state.ensure_dirs().unwrap();
        Fx { cfg, state, fake: Fake::new(), probe: Probe(Default::default(), Default::default(), Default::default(), Default::default()), home: home.into() }
    }

    impl Fx {
        fn ctx(&self) -> Ctx<'_> {
            Ctx { state: &self.state, cfg: &self.cfg, be: &self.fake, probe: &self.probe, timing: fast(), home: &self.home, handover: None }
        }

        fn submit(&self, id: &str, cmd: &str, extra: serde_json::Value) {
            let hook = env::ensure_pyhook(&self.state).unwrap();
            let e = env::make_env([("PATH".to_string(), std::env::var("PATH").unwrap())], id, "p", 1, &self.home, &hook, false);
            self.state.write_env(id, &e).unwrap();
            let mut rec = json!({
                "id": id, "name": "t", "project": "p", "by": "tester", "why": "unit test", "cmd": cmd,
                "cwd": env!("CARGO_MANIFEST_DIR"), "gpu": false, "threads": 1, "mem_limit": "1M", "nice": 10, "after": [],
                "state": "starting", "submitted": when::now(), "slice": "jobs-p.slice",
            });
            for (k, v) in extra.as_object().unwrap() {
                rec[k] = v.clone();
            }
            let mut r = JobRecord::from_value(rec).unwrap();
            let g = self.state.lock_db().unwrap();
            self.state.write_job(&g, &mut r).unwrap();
        }

        fn rec(&self, id: &str) -> JobRecord {
            self.state.read_job(id).unwrap()
        }

        fn log(&self, id: &str) -> String {
            std::fs::read_to_string(self.state.log_path(id)).unwrap()
        }
    }

    const A: &str = "1217-120000-aa01";
    const B: &str = "1217-120000-aa02";

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_job_that_has_waited_long_to_start_tells_its_session_once() {
        let f = fx("exec_long_wait");
        f.submit(B, "true", json!({"state": "held"}));
        f.submit(A, "true", json!({"session": "sess-1", "after": [B], "eta": "10m", "submitted": when::now() - 3600.0}));
        let dir = crate::web::tell::dir(f.state.dir());
        let requests = || -> Vec<serde_json::Value> {
            let all = std::fs::read_dir(&dir).map(|d| d.map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect::<Vec<_>>()).unwrap_or_default();
            all.iter().map(|p| serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()).collect()
        };
        std::thread::scope(|s| {
            let runner = s.spawn(|| run(&f.ctx(), A, &Stop::default()).unwrap());
            let t = Instant::now();
            while requests().is_empty() && t.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(300)); // ten looks: no second request
            let all = requests();
            // the runner is released before any assert: a panic inside the scope would wait for it for ever
            f.state.update_job(B, |r| r.set("state", "done")).unwrap();
            runner.join().unwrap();
            assert_eq!(all.len(), 1, "{all:?}");
            let (v, text) = (&all[0], all[0]["text"].as_str().unwrap());
            assert_eq!((v["from"].as_str(), v["to"].as_str(), v["state"].as_str()), (Some("Job manager"), Some("sess-1"), Some("queued")));
            assert!(text.starts_with(&format!("{A} still waiting after 1h00m, not started. Reason: waiting [")) && text.contains("that job is held") && text.contains(&format!("`job wait {A}`")), "{text}");
            // what `job tell` itself would refuse, the server would not deliver
            assert_eq!(crate::web::tell::refusal("Job manager", text), None);
        });
        assert!(f.rec(A).f64("long_wait_told_at").is_some());
    }

    #[test]
    fn a_job_behind_a_live_after_job_tells_nobody() {
        let f = fx("exec_long_wait_by_design");
        f.submit(B, "true", json!({"state": "waiting"}));
        f.submit(A, "true", json!({"session": "sess-1", "after": [B], "eta": "10m", "submitted": when::now() - 3600.0}));
        let dir = crate::web::tell::dir(f.state.dir());
        let requests = || std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or_default();
        std::thread::scope(|s| {
            let runner = s.spawn(|| run(&f.ctx(), A, &Stop::default()).unwrap());
            std::thread::sleep(Duration::from_millis(500)); // some fifteen looks
            let while_live = requests();
            // the runner is released before any assert: a panic inside the scope would wait for it for ever
            f.state.update_job(B, |r| {
                r.set("state", "done");
                r.set("ended", when::now());
            })
            .unwrap();
            runner.join().unwrap();
            assert_eq!((while_live, requests()), (0, 0));
        });
        assert!(f.rec(A).f64("long_wait_told_at").is_none());
    }

    #[test]
    fn a_job_over_the_long_limit_with_no_review_is_marked_once_its_session_was_told() {
        let f = fx("exec_unreviewed");
        f.submit(A, "sleep 2; echo end", json!({"session": "sess-1", "step": "arms"}));
        let dir = crate::web::tell::dir(f.state.dir());
        let requests = || -> Vec<std::path::PathBuf> {
            let mut all: Vec<_> = std::fs::read_dir(&dir).map(|d| d.map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect()).unwrap_or_default();
            all.sort();
            all
        };
        // as the dashboard answers a request: fail the first, send the second
        let answer = |path: &Path, state: &str| {
            let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!((v["to"].as_str(), v["state"].as_str()), (Some("sess-1"), Some("queued")));
            assert!(v["text"].as_str().unwrap().contains(A));
            assert_eq!(v["from"], "Job manager");
            // what `job tell` itself would refuse, the server would not deliver
            assert_eq!(crate::web::tell::refusal(v["from"].as_str().unwrap(), v["text"].as_str().unwrap()), None);
            v["state"] = json!(state);
            v["why"] = json!("made up");
            write_atomic(path, v.to_string().as_bytes(), Mode::Default).unwrap();
        };
        std::thread::scope(|s| {
            let runner = s.spawn(|| {
                let mut ctx = f.ctx();
                ctx.timing.long_run = Duration::from_millis(100);
                run(&ctx, A, &Stop::default()).unwrap();
            });
            wait_until("the first request", || requests().len() == 1);
            assert!(!f.rec(A).contains(review::UNREVIEWED), "not marked before the tell succeeded");
            answer(&requests()[0], "failed");
            wait_until("the second request", || requests().len() == 2);
            assert!(!f.rec(A).contains(review::UNREVIEWED));
            answer(&requests()[1], "sent");
            wait_until("the mark", || f.rec(A).contains(review::UNREVIEWED));
            runner.join().unwrap();
        });
        // the job ran to its end: it is never stopped for this
        assert_eq!((f.rec(A).state(), f.rec(A).i64("exit")), ("done", Some(0)));
        assert_eq!(requests().len(), 2, "told once");
        assert!(!f.rec(A).contains(review::UNTOLD) && f.log(A).contains("\nend\n"));
        assert_eq!(f.log(A).matches("### over 2 h, no review").count(), 1);
    }

    #[test]
    fn a_tell_that_keeps_failing_marks_the_job_with_the_failure() {
        let f = fx("exec_untold");
        // the folder of the requests is a file: no request can be written
        f.submit(A, "sleep 2", json!({"session": "sess-1"}));
        std::fs::write(crate::web::tell::dir(f.state.dir()), "").unwrap();
        let checked = json!({"agent": "rev", "began": 1.0, "ended": 2.0, "script": "/w/a.py", "name": "a.py", "files": ["/w/a.py"], "report": "go"});
        f.submit(B, "sleep 1", json!({"session": "sess-1", "review": checked}));
        for id in [A, B] {
            let mut ctx = f.ctx();
            ctx.timing.long_run = Duration::from_millis(100);
            run(&ctx, id, &Stop::default()).unwrap();
        }
        assert_eq!(f.rec(A).state(), "done");
        assert!(f.rec(A).str(review::UNTOLD).unwrap().contains("5 tries"), "{:?}", f.rec(A).str(review::UNTOLD));
        assert!(f.rec(A).contains(review::UNREVIEWED) && !f.rec(B).contains(review::UNREVIEWED));
    }

    #[test]
    fn a_review_that_was_not_checked_does_not_switch_the_mark_off() {
        // a run of a short eta keeps a review that failed the checks as `unchecked`; running long, it has none
        let f = fx("exec_unchecked");
        f.submit(A, "sleep 2", json!({"session": "sess-1", "review": "unchecked: x"}));
        std::fs::write(crate::web::tell::dir(f.state.dir()), "").unwrap();
        let mut ctx = f.ctx();
        ctx.timing.long_run = Duration::from_millis(100);
        run(&ctx, A, &Stop::default()).unwrap();
        assert!(f.rec(A).contains(review::UNREVIEWED));
    }

    #[test]
    fn a_record_without_the_newer_fields_runs() {
        // an older `job run` may have submitted it: only what every version has written
        let f = fx("exec_old_record");
        f.submit(A, "true", json!({}));
        let old = json!({"id": A, "state": "starting", "cmd": "true", "cwd": env!("CARGO_MANIFEST_DIR"), "slice": "jobs-p.slice"});
        std::fs::write(f.state.jobs_dir().join(format!("{A}.json")), old.to_string()).unwrap();
        run(&f.ctx(), A, &Stop::default()).unwrap();
        assert_eq!((f.rec(A).state(), f.rec(A).i64("exit")), ("done", Some(0)));
    }

    #[test]
    fn a_record_lacking_a_needed_field_says_to_run_it_again() {
        let f = fx("exec_lacking");
        f.submit(A, "true", json!({"cmd": null}));
        let e = run(&f.ctx(), A, &Stop::default()).unwrap_err().to_string();
        assert!(e.contains(&format!("{A}: record has no `cmd`")) && e.contains("started by an older job; run it again"), "{e}");
    }

    // Linux only: reads the command's /proc/self/oom_score_adj
    #[cfg(target_os = "linux")]
    #[test]
    fn done_job_has_header_footer_and_env() {
        let f = fx("exec_done");
        f.submit(A, "echo out; echo err >&2; echo adj=$(cat /proc/self/oom_score_adj) id=$JOB_ID", json!({}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!((r.state(), r.i64("exit")), ("done", Some(0)), "{}", r.to_text());
        assert_eq!(r.str("cgroup"), Some("/fake.slice/job-test.service"));
        assert_eq!(r.i64("unit_pid"), Some(std::process::id() as i64));
        assert!(r.get("note").unwrap().is_null() && r.get("cpu_sec").unwrap().is_null() && r.get("mem_peak").unwrap().is_null());
        assert_eq!(r.i64("mem_need"), Some(1 << 20));
        let log = f.log(A);
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines[0], format!("### job {A} [p] by tester -- unit test"));
        assert!(lines[1].starts_with("### 20") && lines[1].ends_with(&format!("  cwd={}  threads=1", env!("CARGO_MANIFEST_DIR"))), "{log}");
        assert!(lines[2].starts_with("### $ echo out; echo err >&2;"), "{log}");
        assert!(log.contains("\nout\nerr\nadj=300 id=1217-120000-aa01\n"), "the command's output and OOM score: {log}");
        assert!(log.contains("\n\n### 20") && log.trim_end().ends_with("s"), "{log}");
        // The run time is whatever the machine took: under load the echo takes over a second (gate 1226-144712-435d).
        let end = lines.last().unwrap().split(" done (exit 0) after ").nth(1).unwrap_or_else(|| panic!("no done line: {log}"));
        assert!(end.strip_suffix('s').is_some_and(|n| n.parse::<u32>().is_ok()), "the run time in whole seconds: {log}");
        assert!(!f.state.env_path(A).exists());
    }

    #[test]
    fn the_log_header_of_an_on_job_leads_with_the_given_words() {
        let f = fx("exec_on_header");
        f.submit(A, "true # generated", json!({"on": "node1", "run_cmd": "python check.py"}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let log = f.log(A);
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(&lines[2..5], ["### $ python check.py", "### ran on node1 by this script:", "### $ true # generated"], "{log}");
    }

    #[test]
    fn the_end_record_keeps_cpu_wait_and_stall_and_a_gpu_job_its_busy_time() {
        use crate::run::backend::JobStats;
        // job.py tests/test_memguard.py `test_end_record_keeps_cpu_wait_and_gpu_busy`: pressure totals 3e6 and 1e6 usec give 3.0 and 1.0 s
        let stats = JobStats { cpu_usec: 1_000_000, mem: Some(0), mem_peak: Some(0), held: None, pids: Some(1), runnable: None, io: None, cpu_some_usec: Some(3_000_000), cpu_full_usec: Some(1_000_000) };
        let f = fx("exec_psi_gpu");
        *f.fake.stats.lock().unwrap() = Some(stats);
        *f.probe.2.lock().unwrap() = Some(50.0);
        // long enough that a runner held up between starting the command and its first reading still counts 0.8 s of it
        f.submit(A, "sleep 3", json!({"gpu": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!((r.state(), r.f64("cpu_sec"), r.f64("cpu_wait_sec"), r.f64("cpu_stall_sec")), ("done", Some(1.0), Some(3.0), Some(1.0)), "{}", r.to_text());
        // 50 % of the command's wall time (`ended - started` also holds the setup and the end bookkeeping, so a margin)
        let wall = r.f64("ended").unwrap() - r.f64("started").unwrap();
        let busy = r.f64("gpu_busy_sec").unwrap();
        // (a loaded machine stretches the wall time but not the 3 s command, so the busy time may only fall short of half the wall time)
        assert!(busy > 0.4 && busy < 0.5 * wall + 0.1, "busy {busy} s for {wall} s at 50 %");
        // a job without --gpu has no GPU time: null; no cgroup readings: both waits null
        let f = fx("exec_psi_none");
        f.submit(B, "echo go", json!({}));
        run(&f.ctx(), B, &Stop::default()).unwrap();
        let r = f.rec(B);
        for k in ["gpu_busy_sec", "cpu_wait_sec", "cpu_stall_sec"] {
            assert!(r.get(k).is_some_and(|v| v.is_null()), "{k}: {}", r.to_text());
        }
    }

    #[test]
    fn a_job_with_no_cpu_use_is_marked_idle_and_the_mark_goes_when_it_works() {
        let f = std::sync::Arc::new(fx("exec_idle"));
        // the backend's CPU total of the job: far above the runner's own, which is taken off it
        const START: u64 = 1 << 50;
        f.fake.cg_cpu.lock().unwrap().insert(A.into(), START);
        let go = f.cfg.state_dir.join("go");
        f.submit(A, &format!("while [ ! -e '{}' ]; do sleep 5; done", go.display()), json!({}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("the idle mark", || f.rec(A).get("idle").is_some());
        let r = f.rec(A);
        assert_eq!(r.state(), "running");
        assert_eq!(r.get("idle").unwrap()["waits_on"], if cfg!(target_os = "linux") { "sleep" } else { "unknown" });
        // a full core again at every reading
        let used = std::cell::Cell::new(START);
        wait_until("the mark cleared", || {
            used.set(used.get() + 1_000_000);
            f.fake.cg_cpu.lock().unwrap().insert(A.into(), used.get());
            std::thread::sleep(Duration::from_millis(20));
            f.rec(A).get("idle").is_none()
        });
        assert_eq!(f.rec(A).state(), "running", "nothing is stopped by the mark");
        std::fs::write(&go, "").unwrap();
        t.join().unwrap();
    }

    #[test]
    fn the_command_gets_exactly_the_env_file() {
        let f = fx("exec_env");
        f.submit(A, "env | sort | grep -E '^(JOB_ID|OMP_NUM_THREADS|PYTHONPATH|SECRET)='; echo n=$(env | wc -l)", json!({}));
        // the stored PYTHONPATH names the Python tool's hook folder: the runner replaces it
        let mut e = f.state.read_env(A).unwrap();
        e.insert("PYTHONPATH".into(), f.cfg.opt_root.join("jobs/pyhook").display().to_string());
        e.insert("SECRET".into(), "kept".into());
        let m: serde_json::Map<String, Value> = e.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
        f.state.write_env(A, &m).unwrap();
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let log = f.log(A);
        assert!(log.contains("JOB_ID=1217-120000-aa01\n") && log.contains("OMP_NUM_THREADS=1\n") && log.contains("SECRET=kept\n"), "{log}");
        assert!(log.contains(&format!("PYTHONPATH={}\n", f.state.pyhook_dir().display())), "{log}");
    }

    #[test]
    fn failed_job_has_exit_reason_and_hint() {
        let f = fx("exec_failed");
        f.submit(A, "echo 'bash: nothing: command not found' >&2; exit 127", json!({}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!((r.state(), r.i64("exit")), ("failed", Some(127)));
        assert_eq!(r.str("reason"), Some("bash: nothing: command not found"));
        assert_eq!(r.str("hint"), Some(reason::HINT_ENV));
        assert!(f.log(A).contains(" failed (exit 127) after "));
    }

    #[test]
    fn the_record_holds_the_cause_of_the_exit() {
        // expected words: the shell's codes (126, 127, 128 + signal), timeout's 124, cargo's 101; the GPU line is PyTorch's
        let cases: [(&str, bool, &str, &str); 9] = [
            ("exit 0", false, "done", "success"),
            ("exit 1", false, "failed", "error exit"),
            ("exit 101", true, "check-no", "check said no"),
            ("exit 127", true, "badsetup", "broken setup"),
            ("exit 137", false, "failed", "killed (signal 9)"),
            ("exit 202", true, "check-no", "check said no"),
            ("exit 202", false, "failed", "unclassified"),
            ("echo 'torch.cuda.OutOfMemoryError: CUDA out of memory.' >&2; exit 1", false, "failed", "GPU out of memory"),
            ("echo 'torch.cuda.OutOfMemoryError: CUDA out of memory.' >&2; exit 1", true, "failed", "GPU out of memory"),
        ];
        for (i, (cmd, check, state, cause)) in cases.into_iter().enumerate() {
            let f = fx(&format!("exec_cause{i}"));
            f.submit(A, cmd, json!({"check": check}));
            run(&f.ctx(), A, &Stop::default()).unwrap();
            let r = f.rec(A);
            assert_eq!((r.state(), r.str("cause")), (state, Some(cause)), "{cmd} check={check}");
        }
    }

    #[test]
    fn dependency_that_failed_skips_and_one_that_is_done_lets_it_run() {
        let f = fx("exec_after");
        f.submit(A, "exit 1", json!({"state": "failed", "ended": 1.0}));
        f.submit(B, "echo b", json!({"after": [A]}));
        run(&f.ctx(), B, &Stop::default()).unwrap();
        let r = f.rec(B);
        assert_eq!(r.state(), "skipped");
        assert_eq!(r.str("note"), Some(format!("skipped: {A} failed").as_str()));
        assert!(f.log(B).contains(&format!(" skipped: {A} failed\n")));
        assert!(!f.state.env_path(B).exists());
        // a missing dependency counts as lost
        let c = "1217-120000-aa03";
        f.submit(c, "echo c", json!({"after": ["1217-120000-ffff"]}));
        run(&f.ctx(), c, &Stop::default()).unwrap();
        assert_eq!(f.rec(c).str("note"), Some("skipped: 1217-120000-ffff lost"));
        // done dependency
        let d = "1217-120000-aa04";
        f.submit(d, "echo d", json!({"state": "done", "ended": 1.0}));
        let e = "1217-120000-aa05";
        f.submit(e, "echo e", json!({"after": [d]}));
        run(&f.ctx(), e, &Stop::default()).unwrap();
        assert_eq!(f.rec(e).state(), "done");
    }

    #[test]
    fn held_dependency_is_waited_for_with_a_note_not_skipped() {
        let f = fx("exec_after_held");
        f.submit(A, "echo a", json!({"state": "held"}));
        f.submit(B, "echo b", json!({"after": [A]}));
        let f = std::sync::Arc::new(f);
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), B, &Stop::default()).unwrap());
        wait_until("the waiting note", || f.rec(B).str("note") == Some(format!("waiting for held job {A}").as_str()));
        assert_eq!(f.rec(B).state(), "waiting");
        f.state.update_job(A, |r| r.set("state", "done")).unwrap();
        t.join().unwrap();
        let r = f.rec(B);
        assert_eq!(r.state(), "done");
        assert!(r.get("note").unwrap().is_null(), "the wait note is cleared: {}", r.to_text());
    }

    #[test]
    fn a_stop_before_the_start_is_recorded_as_stopped() {
        let f = fx("exec_stop_early");
        f.submit(A, "echo never", json!({"stopped_by": "someone"}));
        let stop = Stop::default();
        stop.request();
        run(&f.ctx(), A, &stop).unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "stopped");
        assert_eq!(r.str("note"), Some("stopped from someone while waiting for memory"));
        assert!(!f.state.env_path(A).exists());
    }

    #[test]
    fn a_stop_signals_the_command_group_and_escalates_to_kill() {
        let f = fx("exec_stop_kill");
        // TERM is ignored by bash and inherited as ignored by sleep: only the escalation ends it
        // the file says the trap is in place: "running" alone does not, and a stop before it ends bash with TERM (exit -15)
        let trapped = f.state.dir().join("trapped");
        f.submit(A, &format!("trap '' TERM; touch '{}'; sleep 30", trapped.display()), json!({"stopped_by": "me"}));
        let stop = std::sync::Arc::new(Stop::default());
        let s = stop.clone();
        let st = f.state.clone();
        let t0 = Instant::now();
        std::thread::spawn(move || {
            wait_until("trap set", || trapped.exists() && st.read_job(A).unwrap().state() == "running");
            s.request();
        });
        run(&f.ctx(), A, &stop).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(10), "escalation after kill_after (0.4 s)");
        let r = f.rec(A);
        assert_eq!((r.state(), r.i64("exit")), ("stopped", Some(-9)), "{}", r.to_text());
        assert_eq!(r.str("note"), Some("stopped from me"));
    }

    #[test]
    fn a_missing_directory_puts_the_job_back_to_held() {
        let f = fx("exec_held");
        f.submit(A, "echo x", json!({"cwd": "/no/such/dir", "queued_at": 5.0, "note": "n"}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "held");
        assert_eq!(r.str("blocked"), Some("the working directory /no/such/dir does not exist"));
        for k in ["started", "queued_at", "cgroup", "unit_pid", "gpu_wait", "launched", "note"] {
            assert!(r.get(k).unwrap().is_null(), "{k}");
        }
        assert!(f.state.env_path(A).exists(), "the env file stays for the next start");
    }

    #[test]
    fn a_job_that_can_never_fit_goes_back_to_held() {
        let f = fx("exec_never");
        f.submit(A, "echo x", json!({"mem_limit": "13G"})); // the fake cap is 12 GB
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "held");
        assert_eq!(r.str("blocked"), Some("this job needs 13.0 GB (--mem), so it can never fit under the 12.0 GB cap"));
    }

    #[test]
    fn too_little_memory_waits_then_starts() {
        let f = std::sync::Arc::new(fx("exec_mem_wait"));
        f.fake.held.store(11800 << 20, SeqCst); // 200 MB left under the 12 GB cap
        f.submit(A, "echo go", json!({"mem_limit": "512M"}));
        f.submit(B, "echo go", json!({"mem_limit": "512M"}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("mem_wait", || f.rec(A).str("mem_wait").is_some());
        assert_eq!(f.rec(A).state(), "waiting");
        f.fake.held.store(10 << 30, SeqCst); // now 2 GB left
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "done");
        assert!(!r.contains("mem_wait"), "the reason is cleared: {}", r.to_text());
        assert_eq!(r.i64("mem_need"), Some(512 << 20));
    }

    #[test]
    fn a_job_waiting_for_memory_records_why_it_stays_here_until_it_starts() {
        let f = std::sync::Arc::new(fx("exec_not_moved"));
        f.fake.held.store(11800 << 20, SeqCst);
        f.submit(A, "echo go", json!({"mem_limit": "512M"}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("the reason", || f.rec(A).contains(notmoved::KEY));
        let r = f.rec(A);
        assert_eq!(notmoved::line(&r), Some("stays here: no --fetch"), "{}", r.to_text());
        f.fake.held.store(10 << 30, SeqCst);
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "done");
        assert!(!r.contains(notmoved::KEY), "a job that started has no reason: {}", r.to_text());
    }

    /// The fault of a whole-cap job that waited for ever: the only memory "held" was that of jobs still waiting (itself
    /// included), whose commands had not started.
    #[test]
    fn a_whole_cap_job_starts_when_only_waiting_jobs_hold_memory() {
        // A small cap: the wait also reads the machine's own free memory, which a test must not depend on.
        let mut f = fx("exec_mem_whole_cap");
        f.fake.cap = 600 << 20;
        let f = std::sync::Arc::new(f);
        for (id, state) in [(B, "waiting"), ("1217-120000-aa03", "queued"), ("1217-120000-aa04", "paused"), ("1217-120000-aa05", "starting")] {
            f.submit(id, "echo w", json!({"state": state, "cgroup": format!("/cg/{id}"), "submitted": 4e9}));
            f.fake.cg_held.lock().unwrap().insert(format!("/cg/{id}"), 100 << 20);
        }
        f.fake.cg_held.lock().unwrap().insert(f.fake.cgroup.clone(), 100 << 20);
        f.fake.held.store(500 << 20, SeqCst); // the five runners above and nothing else
        f.submit(A, "echo go", json!({"mem_limit": "600M", "submitted": 1.0}));
        let g = f.clone();
        let stop = std::sync::Arc::new(Stop::default());
        let s = stop.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &s).unwrap());
        wait_until("the whole-cap job's end", || f.rec(A).state() == "done");
        t.join().unwrap();
    }

    #[test]
    fn a_job_waiting_for_memory_names_the_running_jobs_that_hold_it() {
        let f = std::sync::Arc::new(fx("exec_mem_names"));
        let started = when::now() - 1000.0;
        for id in [B, "1217-120000-aa03"] {
            f.submit(id, "sleep 9", json!({"state": "running", "started": started, "cgroup": format!("/cg/{id}")}));
        }
        f.submit("1217-120000-aa04", "echo w", json!({"state": "waiting", "cgroup": "/cg/w", "submitted": 4e9}));
        f.fake.held.store(11800 << 20, SeqCst);
        f.submit(A, "echo go", json!({"mem_limit": "512M", "submitted": 1.0}));
        let g = f.clone();
        let stop = std::sync::Arc::new(Stop::default());
        let s = stop.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &s).unwrap());
        wait_until("mem_wait", || f.rec(A).str("mem_wait").is_some());
        let why = f.rec(A).str("mem_wait").unwrap().to_string();
        stop.request();
        t.join().unwrap();
        assert!(why.contains(&format!("; held by running {B}, 1217-120000-aa03; start cannot be estimated: ")), "{why}");
    }

    const H: &str = "1217-120000-bf01";
    const J: &str = "1217-120000-bf02";
    const K: &str = "1217-120000-bf03";

    /// A 600 MB cap with two running jobs holding 50 MB (`ha`) and 55 MB (`hb`), and `big`, first in line, asking 550 MB:
    /// it starts only when both have ended.
    struct Line {
        f: std::sync::Arc<Fx>,
        stops: Vec<std::sync::Arc<Stop>>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    impl Line {
        fn new(name: &str, env: &[(&str, &str)], hb_eta: Option<&str>) -> Line {
            Line::with(name, env, hb_eta, &|_| {})
        }

        /// `new`, with the two holders changed by `tweak` before `big` first looks.
        fn with(name: &str, env: &[(&str, &str)], hb_eta: Option<&str>, tweak: &dyn Fn(&Fx)) -> Line {
            let mut f = fx_env(name, env);
            f.fake.cap = 600 << 20;
            let started = when::now() - 990.0;
            for (id, n, mb, eta) in [(A, "ha", 50u64, Some("1h")), (B, "hb", 55, hb_eta)] {
                f.submit(id, "sleep 9", json!({"name": n, "state": "running", "started": started, "eta": eta, "cgroup": format!("/cg/{n}")}));
                f.fake.cg_held.lock().unwrap().insert(format!("/cg/{n}"), mb << 20);
            }
            f.fake.held.store(105 << 20, SeqCst);
            tweak(&f);
            let mut l = Line { f: std::sync::Arc::new(f), stops: vec![], threads: vec![] };
            l.start(H, "echo big", json!({"name": "big", "mem_limit": "550M", "eta": "1h", "submitted": 1.0}));
            wait_until("big waits", || l.f.rec(H).str("mem_wait").is_some());
            l
        }

        fn start(&mut self, id: &'static str, cmd: &str, extra: serde_json::Value) {
            self.f.submit(id, cmd, extra);
            let (g, stop) = (self.f.clone(), std::sync::Arc::new(Stop::default()));
            self.stops.push(stop.clone());
            self.threads.push(std::thread::spawn(move || run(&g.ctx(), id, &stop).unwrap()));
        }

        fn waits(&self, id: &str, part: &str) {
            wait_until(&format!("{id} waiting with {part:?}"), || self.f.rec(id).str("mem_wait").is_some_and(|w| w.contains(part)));
        }

        fn end_holders(&self) {
            for id in [A, B] {
                self.f.state.update_job(id, |r| {
                    r.set("state", "done");
                    r.set("ended", when::now());
                })
                .unwrap();
            }
            self.f.fake.held.store(0, SeqCst);
        }

        fn finish(self) {
            for s in &self.stops {
                s.request();
            }
            for t in self.threads {
                t.join().unwrap();
            }
        }
    }

    /// The case of the report: a short job passes the job that cannot start yet, a long one does not.
    #[test]
    fn a_short_job_passes_the_blocked_head_and_a_long_one_does_not() {
        let mut l = Line::new("exec_bf_case", &[], Some("2h"));
        l.waits(H, "; expected to start in 1 h");
        l.waits(H, "when ha, hb end");
        l.start(J, "echo short", json!({"name": "short", "mem_limit": "200M", "eta": "10m", "submitted": 2.0}));
        wait_until("the short job's end", || l.f.rec(J).state() == "done");
        assert_eq!(l.f.rec(J).str("backfill_note"), Some("started ahead of big: ends before big can start"));
        assert!(l.f.log(J).contains("### started ahead of big: ends before big can start\n"), "{}", l.f.log(J));
        assert_eq!(l.f.rec(H).state(), "waiting");
        l.start(K, "echo long", json!({"name": "long", "mem_limit": "200M", "eta": "3h", "submitted": 3.0}));
        l.waits(K, "next in line after big, which waits for memory too; cannot pass it: eta 3h ends after big's expected start in 1 h");
        assert_eq!(l.f.rec(K).state(), "waiting");
        l.end_holders();
        wait_until("both end", || l.f.rec(H).state() == "done" && l.f.rec(K).state() == "done");
        assert!(l.f.rec(H).f64("started").unwrap() <= l.f.rec(K).f64("started").unwrap(), "big kept its place");
        for id in [H, J, K] {
            let r = l.f.rec(id);
            assert!(!r.contains("mem_wait") && !r.contains("mem_admitted") && !r.contains("mem_claim"), "{}", r.to_text());
        }
        l.finish();
    }

    #[test]
    fn a_head_with_no_estimate_is_passed_and_both_records_and_the_memory_log_say_so() {
        let mut l = Line::new("exec_bf_no_eta", &[], None);
        l.waits(H, "; start cannot be estimated: hb has no eta");
        l.start(J, "echo short", json!({"name": "short", "mem_limit": "200M", "eta": "10m", "submitted": 2.0}));
        wait_until("the short job's end", || l.f.rec(J).state() == "done");
        assert_eq!(l.f.rec(J).str("backfill_note"), Some("started ahead of big, whose start cannot be estimated"));
        assert!(l.f.log(J).contains("### started ahead of big, whose start cannot be estimated\n"), "{}", l.f.log(J));
        assert_eq!(l.f.rec(H).state(), "waiting");
        assert!(l.f.rec(H).f64("passed_unestimated_since").is_some(), "{}", l.f.rec(H).to_text());
        assert_eq!(l.f.rec(H).i64("passed_unestimated"), Some(1));
        l.waits(H, "; passed by 1 short job while its start cannot be estimated");
        let log = std::fs::read_to_string(l.f.state.dir().join(memlog::FILE)).unwrap();
        let admitted = log.lines().map(|t| serde_json::from_str::<serde_json::Value>(t).unwrap()).find(|v| v["id"] == J && v["decision"] == "admitted").unwrap();
        assert_eq!((&admitted["passed_head"], &admitted["head_start_unknown"]), (&json!(H), &json!(true)), "{admitted}");
        l.finish();
    }

    #[test]
    fn an_overrun_of_a_backfilled_job_is_recorded_on_both_jobs() {
        let mut l = Line::new("exec_bf_overrun", &[], Some("2h"));
        l.start(J, "sleep 2", json!({"name": "short", "mem_limit": "200M", "eta": "1s", "submitted": 2.0}));
        wait_until("the overrun on the short job", || l.f.rec(J).str("backfill_overran").is_some());
        assert_eq!(l.f.rec(J).str("backfill_overran"), Some("backfilled past big, overran its eta by 1 min"));
        wait_until("the overrun on big", || l.f.rec(H).contains("backfill_overruns"));
        assert_eq!(l.f.rec(H).get("backfill_overruns"), Some(&json!(["short backfilled past this job, overran its eta by 1 min"])));
        l.finish();
    }

    fn short(mb: u32, eta: &str, submitted: f64) -> serde_json::Value {
        json!({"name": format!("short{submitted}"), "mem_limit": format!("{mb}M"), "eta": eta, "submitted": submitted})
    }

    /// A job that passed and overran holds memory with no known end: only a short job passes then, so overruns of long jobs do
    /// not chain.
    #[test]
    fn no_long_job_passes_while_a_job_the_head_needs_is_past_its_eta() {
        let mut l = Line::new("exec_bf_chain", &[], Some("2h"));
        l.start(J, "sleep 30", short(200, "1s", 2.0));
        wait_until("the first short job runs past its eta", || {
            let r = l.f.rec(J);
            r.state() == "running" && r.f64("started").is_some_and(|t| when::now() > t + 1.0)
        });
        l.start(K, "echo k", short(100, "11m", 3.0));
        l.waits(K, "cannot pass it: short2 is past its eta, so big's start cannot be estimated: only a job with an eta of 10 min or less may pass");
        assert_eq!(l.f.rec(K).state(), "waiting");
        l.finish();
    }

    /// A 10 h job 1 min over its eta does not let a 9 h job pass.
    #[test]
    fn a_holder_just_past_a_long_eta_lets_no_long_job_pass() {
        let mut l = Line::with("exec_bf_over_10h", &[], Some("10h"), &|f| {
            f.state.update_job(B, |r| r.set("started", when::now() - 36060.0)).unwrap();
        });
        l.start(J, "echo j", short(200, "9h", 2.0));
        l.waits(J, "cannot pass it: hb is past its eta");
        assert_eq!(l.f.rec(J).state(), "waiting");
        l.finish();
    }

    #[test]
    fn the_heads_start_is_kept_and_never_moves_later() {
        let mut l = Line::new("exec_bf_fixed_start", &[], Some("2h"));
        wait_until("big's start stored", || l.f.rec(H).f64("backfill_start").is_some());
        let first = l.f.rec(H).f64("backfill_start").unwrap();
        l.f.state.update_job(B, |r| r.set("eta", "5h")).unwrap();
        l.start(J, "echo j", short(200, "3h", 2.0));
        l.waits(J, "cannot pass it: eta 3h ends after big's expected start in 1 h");
        assert_eq!(l.f.rec(H).f64("backfill_start"), Some(first));
        l.f.state.update_job(B, |r| r.set("eta", "30m")).unwrap();
        wait_until("an earlier start replaces it", || l.f.rec(H).f64("backfill_start").is_some_and(|t| t < first));
        l.finish();
    }

    /// Room could come from `hb` alone, but `ha` has memory and no eta.
    #[test]
    fn one_holder_without_an_eta_leaves_no_estimate_though_another_would_do() {
        let l = Line::with("exec_bf_one_no_eta", &[], Some("10h"), &|f| {
            f.state.update_job(A, |r| {
                r.remove("eta");
            })
            .unwrap();
        });
        l.waits(H, "; start cannot be estimated: ha has no eta");
        l.finish();
    }

    #[test]
    fn a_holder_whose_memory_cannot_be_read_leaves_no_estimate() {
        let l = Line::new("exec_bf_unreadable", &[], Some("2h"));
        l.f.fake.unreadable.lock().unwrap().insert("/cg/ha".into());
        l.waits(H, "; start cannot be estimated: cannot read the memory ha holds");
        l.finish();
    }

    /// Paused 5 h before it started: it still ends 1 h after its start.
    #[test]
    fn a_pause_before_the_start_does_not_move_a_holders_end() {
        let mut l = Line::with("exec_bf_paused_before", &[], Some("1h"), &|f| {
            f.state.update_job(B, |r| {
                r.set("paused_sec", 18000);
                r.set("paused_before_start", 18000);
            })
            .unwrap();
        });
        l.start(J, "echo j", short(200, "3h", 2.0));
        l.waits(J, "cannot pass it: eta 3h ends after big's expected start in");
        assert_eq!(l.f.rec(J).state(), "waiting");
        l.finish();
    }

    #[test]
    fn the_start_records_the_pauses_before_it_and_an_overrun_counts_only_later_ones() {
        let f = fx("exec_bf_paused_overrun");
        f.submit(H, "echo h", json!({"name": "big", "state": "done", "ended": 1.0}));
        f.submit(A, "sleep 2", json!({"name": "s", "eta": "1s", "backfill_past": H, "paused_sec": 18000}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!(r.i64("paused_before_start"), Some(18000));
        assert_eq!(r.str("backfill_overran"), Some("backfilled past big, overran its eta by 1 min"), "{}", r.to_text());
    }

    #[test]
    fn a_failed_overrun_record_leaves_the_jobs_result() {
        let f = fx("exec_bf_overrun_fails");
        std::fs::write(f.state.job_path(H), "{not json").unwrap();
        f.submit(A, "sleep 2", json!({"eta": "1s", "backfill_past": H}));
        let before = crate::core::fallback::own::count();
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!((r.state(), r.i64("exit")), ("done", Some(0)), "{}", r.to_text());
        assert!(crate::core::fallback::own::count() > before, "counted");
    }

    #[test]
    fn a_gpu_job_does_not_pass_while_the_gpu_is_in_use_or_unreadable() {
        let mut l = Line::new("exec_bf_gpu", &[], Some("2h"));
        *l.f.probe.0.lock().unwrap() = vec!["? (outside the manager), pid 99".into()];
        let mut j = short(200, "10m", 2.0);
        j["gpu"] = json!(true);
        l.start(J, "echo j", j);
        l.waits(J, "cannot pass it: the GPU is in use by ? (outside the manager), pid 99");
        *l.f.probe.1.lock().unwrap() = Some("driver not loaded".into());
        l.waits(J, "cannot pass it: the GPU's use cannot be read: driver not loaded");
        assert_eq!(l.f.rec(J).state(), "waiting");
        *l.f.probe.1.lock().unwrap() = None;
        l.f.probe.0.lock().unwrap().clear();
        wait_until("it passes once the GPU is free", || l.f.rec(J).state() == "done");
        l.finish();
    }

    #[test]
    fn with_backfill_off_the_order_is_strictly_first_come() {
        let mut l = Line::new("exec_bf_off", &[("JOB_BACKFILL", "false")], Some("2h"));
        l.start(J, "echo short", json!({"name": "short", "mem_limit": "200M", "eta": "10m", "submitted": 2.0}));
        l.waits(J, "next in line after big");
        assert_eq!(l.f.rec(J).str("mem_wait"), Some("next in line after big, which waits for memory too"));
        assert!(!l.f.rec(H).str("mem_wait").unwrap().contains("expected"));
        assert_eq!(l.f.rec(J).state(), "waiting");
        l.finish();
    }

    #[test]
    fn force_mem_skips_the_wait_but_not_the_never_check() {
        let f = fx("exec_force");
        f.fake.held.store(12 << 30, SeqCst); // the cap is full
        f.submit(A, "echo go", json!({"mem_limit": "512M", "force_mem": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    #[test]
    fn a_job_that_waits_for_disk_space_is_no_memory_waiter() {
        // a runner that moved while it waited for memory finds the disk under its floor: younger jobs must not wait behind it
        let (f, free) = fx_floor("exec_floor_memwait", "9G");
        let f = std::sync::Arc::new(f);
        f.submit(A, "echo go", json!({"state": "waiting", "mem_wait": "too little memory: x"}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("the disk wait", || f.rec(A).str("disk_wait").is_some());
        assert!(!f.rec(A).contains("mem_wait"), "{}", f.rec(A).to_text());
        std::fs::write(&free, "100G").unwrap();
        t.join().unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    #[test]
    fn a_job_that_waits_for_disk_space_frees_its_slot_and_holds_no_one_back() {
        // a runner that moved while it held a slot and waited for memory finds the disk under its floor
        let (mut f, free) = fx_floor("exec_floor_slot", "9G");
        let build = SlotName::parse("build").unwrap();
        f.cfg.slots = [(build.clone(), SlotDef { count: 1, paths: vec![] })].into();
        let f = std::sync::Arc::new(f);
        f.submit(A, "echo go", json!({"state": "waiting", "slot_ask": ["build"], "slot_queued_at": 1.0, "slot_held": [{"name": "build", "index": 0}]}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("the disk wait", || f.rec(A).str("disk_wait").is_some());
        let a = f.rec(A);
        assert!(!a.contains("slot_held"), "{}", a.to_text());
        assert_eq!(a.f64("slot_queued_at"), Some(1.0), "its place stays");
        f.submit(B, "true", json!({"state": "waiting", "slot_ask": ["build"], "slot_queued_at": 2.0}));
        let younger = f.rec(B);
        let turn = slots::decide(&younger, &[a, younger.clone()], &f.cfg.slots).unwrap();
        assert_eq!(turn, slots::Turn::Take(vec![slots::Claim { name: build, index: SlotIndex(0) }]));
        f.state.update_job(B, |r| r.set("state", "done")).unwrap();
        std::fs::write(&free, "100G").unwrap();
        t.join().unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    /// A stop after the last wait, during the checks before the start: the command is not started.
    #[test]
    fn a_stop_during_the_checks_before_the_start_starts_no_command() {
        let f = std::sync::Arc::new(fx("exec_stop_before_start"));
        let stop = std::sync::Arc::new(Stop::default());
        let marker = scratch("exec_stop_before_start_marker").join("ran");
        f.submit(A, &format!("trap '' TERM; echo ran > '{}'", marker.display()), json!({}));
        let (g, s) = (f.clone(), stop.clone());
        // the first look at the jobs' cap after the job was admitted to memory is the second preflight's
        *f.fake.at_jobs_cap.lock().unwrap() = Some(Box::new(move || {
            if g.rec(A).contains("mem_admitted") {
                s.request();
            }
        }));
        run(&f.ctx(), A, &stop).unwrap();
        let r = f.rec(A);
        assert!(stop.is_set(), "the stop arrived");
        assert_eq!((r.state(), r.contains("started"), marker.exists()), ("stopped", false, false), "{}", r.to_text());
    }

    #[test]
    fn a_job_put_back_to_held_keeps_no_memory_wait() {
        let f = fx("exec_held_memwait");
        f.submit(A, "echo x", json!({"cwd": "/no/such/dir", "state": "waiting", "mem_wait": "x", "gpu_auto_wait": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "held");
        assert!(!r.contains("mem_wait") && !r.contains("gpu_auto_wait"), "{}", r.to_text());
    }

    #[test]
    fn gpu_jobs_run_in_queue_order_and_hold_the_lock() {
        let f = std::sync::Arc::new(fx("exec_gpu_queue"));
        // The GPU is busy with a process outside the queue, so A (queued first) is head but cannot start; B queues behind A.
        *f.probe.0.lock().unwrap() = vec!["x, pid 1".into()];
        f.submit(A, "sleep 0.6; echo A", json!({"gpu": true}));
        let g = f.clone();
        let ta = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("A holds the head of the queue", || f.rec(A).str("gpu_wait").is_some());
        f.submit(B, "echo B", json!({"gpu": true}));
        let g = f.clone();
        let tb = std::thread::spawn(move || run(&g.ctx(), B, &Stop::default()).unwrap());
        wait_until("B queued", || f.rec(B).state() == "queued");
        assert!(f.rec(B).f64("queued_at").unwrap() > f.rec(A).f64("queued_at").unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert!(f.rec(B).get("gpu_wait").is_none_or(|v| v.is_null()), "only the head looks at the GPU");
        f.probe.0.lock().unwrap().clear(); // the GPU is free: A, the head, takes it
        wait_until("A running", || f.rec(A).state() == "running");
        assert!(FileLock::try_acquire(&f.state.gpu_lock_path()).unwrap().is_none(), "the GPU lock is held while A runs");
        assert_eq!(f.rec(B).state(), "queued", "B waits while A holds the GPU");
        ta.join().unwrap();
        tb.join().unwrap();
        assert_eq!((f.rec(A).state(), f.rec(B).state()), ("done", "done"));
        assert!(f.rec(A).f64("ended").unwrap() <= f.rec(B).f64("started").unwrap(), "B started after A ended");
        // Waited for, not read once: a command another test is starting holds a copy of the lock from its fork to its exec.
        wait_until("the GPU lock released at the end", || FileLock::try_acquire(&f.state.gpu_lock_path()).unwrap().is_some());
    }

    /// A CPU job that is running and holds `bytes` by the reading the memory guard takes.
    fn cpu_job(f: &Fx, id: &str, cg: &str, bytes: u64) {
        f.submit(id, "true", json!({"state": "running", "cgroup": cg, "started": 1.0}));
        f.fake.cg_held.lock().unwrap().insert(cg.to_string(), bytes);
        f.fake.active.lock().unwrap().insert(id.to_string());
        f.fake.live.lock().unwrap().get_or_insert_with(Default::default).insert(id.to_string());
    }

    const C: &str = "1217-120000-aa03";
    const D: &str = "1217-120000-aa04";

    fn auto_gpu() -> serde_json::Value {
        json!({"gpu": true, "auto_started": true})
    }

    #[test]
    fn gpu_auto_start_waits_while_cpu_jobs_hold_too_much_and_starts_when_it_drops() {
        let f = std::sync::Arc::new(fx("exec_gpu_auto_mem"));
        cpu_job(&f, B, "/cpu/b", 9 << 30);
        cpu_job(&f, C, "/cpu/c", (9 << 30) + (1 << 28)); // together 18.25 GiB
        f.submit(A, "echo gpu", auto_gpu());
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("A waits or ran", || f.rec(A).str("mem_wait").is_some() || f.rec(A).state() == "done");
        assert_eq!((f.rec(A).state(), f.rec(A).str("mem_wait")), ("waiting", Some("waits: running jobs hold 18.2 GB, a GPU run starts under 12.0 GB")));
        // a CPU job registered later does not queue behind it
        f.submit(D, "echo cpu", json!({"submitted": when::now() + 100.0}));
        run(&f.ctx(), D, &Stop::default()).unwrap();
        assert_eq!((f.rec(D).state(), f.rec(A).state()), ("done", "waiting"));
        f.fake.cg_held.lock().unwrap().insert("/cpu/c".into(), 1 << 30); // 10 GiB together
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "done", "{}", r.to_text());
        assert!(!r.contains("mem_wait") && !r.contains("gpu_auto_wait"), "{}", r.to_text());
    }

    #[test]
    fn gpu_auto_start_waits_when_a_reading_fails() {
        let f = std::sync::Arc::new(fx("exec_gpu_auto_unread"));
        cpu_job(&f, B, "/cpu/b", 1 << 30);
        f.fake.unreadable.lock().unwrap().insert("/cpu/b".into());
        f.submit(A, "echo gpu", auto_gpu());
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("A waits or ran", || f.rec(A).str("mem_wait").is_some() || f.rec(A).state() == "done");
        assert_eq!(f.rec(A).state(), "waiting");
        assert_eq!(f.rec(A).str("mem_wait"), Some(format!("waits: the memory running jobs hold cannot be read: {B}: /cpu/b: memory.stat is unreadable").as_str()));
        f.fake.unreadable.lock().unwrap().clear();
        t.join().unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    #[test]
    fn gpu_auto_start_is_looked_at_again_after_the_wait_for_the_gpu() {
        let f = std::sync::Arc::new(fx("exec_gpu_auto_again"));
        *f.probe.0.lock().unwrap() = vec!["x, pid 1".into()];
        cpu_job(&f, B, "/cpu/b", 1 << 30);
        f.submit(A, "echo gpu", auto_gpu());
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("A queued for the GPU", || f.rec(A).str("gpu_wait").is_some());
        f.fake.cg_held.lock().unwrap().insert("/cpu/b".into(), 18 << 30);
        f.probe.0.lock().unwrap().clear();
        wait_until("A waits or ran", || f.rec(A).str("mem_wait").is_some() || f.rec(A).state() == "done");
        assert_eq!(f.rec(A).state(), "waiting", "{}", f.rec(A).to_text());
        wait_until("the GPU is not held while it waits", || FileLock::try_acquire(&f.state.gpu_lock_path()).unwrap().is_some());
        f.fake.cg_held.lock().unwrap().insert("/cpu/b".into(), 1 << 30);
        t.join().unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    #[test]
    fn a_gpu_job_started_by_hand_is_not_held_back_by_cpu_memory() {
        let f = fx("exec_gpu_hand");
        cpu_job(&f, B, "/cpu/b", 18 << 30);
        f.submit(A, "echo gpu", json!({"gpu": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    /// The whole path of a held GPU job chained after a run that is done: the idle runner's decision (PC busy), its start, then
    /// the runner's wait for CPU memory (18 GiB held, the limit is 12) and the run once it drops.
    #[test]
    fn gpu_job_after_a_done_run_starts_on_its_turn_and_still_waits_for_cpu_memory() {
        use crate::web::idle::{IdleRunner, Load};
        let f = std::sync::Arc::new(fx("exec_gpu_turn_mem"));
        cpu_job(&f, B, "/cpu/b", 18 << 30);
        f.submit(C, "true", json!({"state": "done"}));
        f.submit(A, "echo gpu", json!({"state": "held", "gpu": true, "needs_ok": false, "after": [C]}));
        let jobs = [f.rec(A), f.rec(B), f.rec(C)];
        let ah = crate::cli::held::AutoHeld { on: true, by: None, t: None, rush_until: None };
        let load = Load { cpu_busy: 90.0, gpu_util: None, gpu_unreadable: false };
        let d = IdleRunner::new(0.0).step(5.0, &ah, &jobs, &load, &|id| f.state.read_job_opt(id).unwrap());
        assert_eq!(d.start, Some((A.to_string(), false)));
        // what `start_job_auto` writes on the record it starts (that start needs a real back-end)
        f.state.update_job(A, |r| {
            r.set("state", "starting");
            r.set("auto_started", true);
        }).unwrap();
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("A waits or ran", || f.rec(A).str("mem_wait").is_some() || f.rec(A).state() == "done");
        assert_eq!((f.rec(A).state(), f.rec(A).str("mem_wait")), ("waiting", Some("waits: running jobs hold 18.0 GB, a GPU run starts under 12.0 GB")));
        f.fake.cg_held.lock().unwrap().insert("/cpu/b".into(), 1 << 30);
        t.join().unwrap();
        assert_eq!(f.rec(A).state(), "done");
    }

    #[test]
    fn two_auto_started_gpu_jobs_run_in_turn() {
        let f = std::sync::Arc::new(fx("exec_gpu_auto_turn"));
        f.submit(A, "sleep 0.6", auto_gpu());
        f.submit(B, "sleep 0.6", auto_gpu());
        let threads: Vec<_> = [A, B].into_iter().map(|id| { let g = f.clone(); std::thread::spawn(move || run(&g.ctx(), id, &Stop::default()).unwrap()) }).collect();
        for t in threads {
            t.join().unwrap();
        }
        let (a, b) = (f.rec(A), f.rec(B));
        assert_eq!((a.state(), b.state()), ("done", "done"));
        let (first, second) = if a.f64("started") <= b.f64("started") { (&a, &b) } else { (&b, &a) };
        assert!(first.f64("ended").unwrap() <= second.f64("started").unwrap(), "{} {}", a.to_text(), b.to_text());
    }

    #[test]
    fn a_process_outside_the_queue_with_the_gpu_open_holds_the_job_back() {
        let f = std::sync::Arc::new(fx("exec_gpu_outside"));
        *f.probe.0.lock().unwrap() = vec!["? (outside the manager), pid 99".into()];
        f.submit(A, "echo A", json!({"gpu": true}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("gpu_wait", || f.rec(A).str("gpu_wait").is_some());
        assert_eq!(f.rec(A).str("gpu_wait"), Some("GPU in use by ? (outside the manager), pid 99"));
        assert_eq!(f.rec(A).state(), "queued");
        // Waited for, not read once: a command another test is starting holds a copy of the lock from its fork to its exec.
        wait_until("the lock given back while the GPU is in use", || FileLock::try_acquire(&f.state.gpu_lock_path()).unwrap().is_some());
        f.probe.0.lock().unwrap().clear();
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "done");
        assert!(r.get("gpu_wait").unwrap().is_null());
    }

    #[test]
    fn a_failed_gpu_check_keeps_the_job_queued_and_it_runs_once_the_check_works() {
        // Review finding: a failed nvidia-smi ended the queued job as `failed`. Python waits; so does this.
        let f = std::sync::Arc::new(fx("exec_gpu_check_fails"));
        *f.probe.1.lock().unwrap() = Some("nvidia-smi failed: driver not loaded".into());
        f.submit(A, "echo A", json!({"gpu": true}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("gpu_wait", || f.rec(A).str("gpu_wait").is_some());
        let r = f.rec(A);
        assert_eq!(r.state(), "queued");
        assert_eq!(r.str("gpu_wait"), Some("GPU check failed, retrying: nvidia-smi failed: driver not loaded"));
        // the runner holds the lock for the moment of each check, so the lock is free between two checks, not at every instant
        wait_until("the lock is given back while the check fails", || FileLock::try_acquire(&f.state.gpu_lock_path()).unwrap().is_some());
        *f.probe.1.lock().unwrap() = None;
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "done");
        assert!(r.get("gpu_wait").unwrap().is_null());
    }

    #[test]
    fn an_unreadable_dependency_record_is_an_error_naming_the_file_not_a_lost_job() {
        // Review finding: any read error on an --after record was turned into a `lost` dependency.
        let f = fx("exec_after_unreadable");
        f.submit(B, "echo b", json!({"after": [A]}));
        std::fs::write(f.state.job_path(A), "{not json").unwrap();
        let e = run(&f.ctx(), B, &Stop::default()).unwrap_err().to_string();
        assert!(e.contains(&format!("{A}.json")), "{e}");
        assert_ne!(f.rec(B).state(), "skipped");
    }

    #[test]
    fn a_stop_while_queued_for_the_gpu() {
        let f = std::sync::Arc::new(fx("exec_gpu_stop"));
        *f.probe.0.lock().unwrap() = vec!["x, pid 1".into()];
        f.submit(A, "echo A", json!({"gpu": true}));
        let stop = std::sync::Arc::new(Stop::default());
        let (g, s) = (f.clone(), stop.clone());
        let t = std::thread::spawn(move || run(&g.ctx(), A, &s).unwrap());
        wait_until("gpu_wait", || f.rec(A).str("gpu_wait").is_some());
        stop.request();
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!((r.state(), r.str("note")), ("stopped", Some("stopped while queued for the GPU")));
    }

    /// A real process of this test, standing for one that SIGKILL did not end.
    #[cfg(target_os = "linux")]
    fn stuck() -> (std::process::Child, crate::run::survivors::Survivor) {
        let c = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = c.id() as i32;
        let start = crate::run::ptable::snapshot().unwrap().into_iter().find(|p| p.pid == pid).unwrap().start;
        (c, crate::run::survivors::Survivor { pid, start, name: "stuck".into() })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_outlives_sigkill_is_named_and_holds_the_gpu_until_it_is_gone() {
        let f = std::sync::Arc::new(fx("exec_survivor"));
        let (mut child, s) = stuck();
        let pid = s.pid;
        *f.fake.survivors.lock().unwrap() = vec![s];
        f.submit(A, "echo A", json!({"gpu": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        let free = format!("`job stop {A}` kills again, else `sudo kill -9 {pid}`");
        let said = format!("still alive after SIGKILL: stuck (pid {pid}); it holds the GPU lock and its memory stays counted until it is gone: {free}");
        assert_eq!((r.state(), r.i64("exit"), r.str("note")), ("done", Some(0), Some(said.as_str())), "{}", r.to_text());
        assert!(f.log(A).contains(&said), "{}", f.log(A));
        f.fake.survivors.lock().unwrap().clear();
        f.submit(B, "echo B", json!({"gpu": true}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), B, &Stop::default()).unwrap());
        wait_until("B held back", || f.rec(B).str("gpu_wait").is_some() || !f.rec(B).is_live());
        assert_eq!((f.rec(B).state(), f.rec(B).str("gpu_wait")), ("queued", Some(format!("GPU in use by stuck, pid {pid} (left by job {A}: {free})").as_str())));
        child.kill().unwrap();
        child.wait().unwrap();
        t.join().unwrap();
        assert_eq!(f.rec(B).state(), "done");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_survivor_of_a_job_without_the_gpu_does_not_hold_it() {
        let f = std::sync::Arc::new(fx("exec_survivor_cpu"));
        let (mut child, s) = stuck();
        let pid = s.pid;
        *f.fake.survivors.lock().unwrap() = vec![s];
        f.submit(A, "exit 3", json!({}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        let said = format!("still alive after SIGKILL: stuck (pid {pid}); its memory stays counted until it is gone: `job stop {A}` kills again, else `sudo kill -9 {pid}`");
        assert_eq!((r.state(), r.i64("exit"), r.str("note")), ("failed", Some(3), Some(said.as_str())), "{}", r.to_text());
        f.fake.survivors.lock().unwrap().clear();
        f.submit(B, "echo B", json!({"gpu": true}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), B, &Stop::default()).unwrap());
        wait_until("B ran or was held back", || f.rec(B).str("gpu_wait").is_some() || !f.rec(B).is_live());
        let seen = (f.rec(B).state().to_string(), f.rec(B).str("gpu_wait").map(str::to_string));
        child.kill().unwrap();
        child.wait().unwrap();
        t.join().unwrap();
        assert_eq!(seen, ("done".to_string(), None));
    }

    #[test]
    fn a_runner_error_while_the_command_runs_still_ends_its_processes() {
        let f = fx("exec_runner_error");
        f.fake.note_fails.store(true, SeqCst);
        f.submit(A, "sleep 0.2", json!({"gpu": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap_err();
        assert_eq!(*f.fake.acts.lock().unwrap(), ["cleanup"]);
    }

    #[test]
    fn a_job_killed_for_its_own_limit_carries_the_memory_picture() {
        let f = fx("exec_oom_picture");
        const OTHER: &str = "1217-120000-aa03";
        f.submit(OTHER, "true", json!({"state": "running", "started": when::now() - 30.0, "cgroup": "/r", "mem_reserve": 3u64 << 30}));
        f.submit(A, "true", json!({"mem_limit": "1G", "force_mem": true}));
        f.fake.oom.lock().unwrap().insert(A.into(), crate::run::oom::kill_note(1, "limit: --mem 1G", ""));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let k = f.rec(A).get("mem_kill").expect("the picture").clone();
        assert_eq!((&k["limit"], &k["jobs"][0]["id"], &k["jobs"][0]["reserved"]), (&json!("ownlimit"), &json!(OTHER), &json!(3u64 << 30)), "{k}");
    }

    #[test]
    fn nothing_but_the_job_files_change() {
        let f = fx("exec_files");
        f.submit(A, "echo x", json!({}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(f.state.dir()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["db.lock", "env", "jobs", "logs", "mem_log.jsonl", "mem_log.lock", "pyhook"]);
        assert_eq!(all_jobs(&f.state).unwrap().jobs.len(), 1);
    }

    /// Two `done` runs of `true` here that held `held`: what history needs to reserve less than `--mem`.
    fn two_done_runs(f: &Fx, held: u64) {
        for id in [B, "1217-120000-aa04"] {
            f.submit(id, "true", json!({"state": "done", "mem_limit": "6G", "name": "gate", "held_peak": held, "ended": 5.0}));
        }
    }

    // These records say `force_mem`: the runner reads this machine's free memory, and a runner with under 6 GB free
    // (a GitHub Mac) would wait for it for ever. The reservation and the guard do not read the flag.
    #[test]
    fn a_job_with_history_is_started_at_what_past_runs_held() {
        let f = fx("exec_history");
        two_done_runs(&f, 1 << 30);
        f.submit(A, "true", json!({"mem_limit": "6G", "name": "gate", "force_mem": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let r = f.rec(A);
        assert_eq!((r.i64("mem_need"), r.i64("mem_reserve")), (Some(6 << 30), Some(5 << 28)), "{}", r.to_text());
        assert_eq!(r.str("mem_reserve_why"), Some("reserves 1.2 GB (1.25 x the largest of 2 past runs); limit 6.0 GB"), "{}", r.to_text());
        assert_eq!(r.str("mem_limit"), Some("6G"), "the kill limit is unchanged");
        // the switch off: as before
        let f = fx_env("exec_history_off", &[("JOB_RESERVE_FROM_HISTORY", "false")]);
        two_done_runs(&f, 1 << 30);
        f.submit(A, "true", json!({"mem_limit": "6G", "name": "gate", "force_mem": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        assert_eq!((f.rec(A).i64("mem_reserve"), f.rec(A).get("mem_reserve_why")), (Some(6 << 30), None), "{}", f.rec(A).to_text());
    }

    /// The runner's record of a job with history, then frozen by the guard: does the guard resume it?
    fn thawed_after_a_run(name: &str, switch: &str) -> bool {
        const G: u64 = 1 << 30;
        let mut f = fx_env(name, &[("JOB_RESERVE_FROM_HISTORY", switch)]);
        two_done_runs(&f, G);
        f.submit(A, "true", json!({"mem_limit": "6G", "name": "gate", "force_mem": true}));
        run(&f.ctx(), A, &Stop::default()).unwrap();
        let now = when::now();
        f.state.update_job(A, |r| {
            r.set("state", "paused");
            r.set("paused_at", now - 20.0);
            r.set("paused_from", "running");
            r.set("auto_paused", json!({"t": now - 20.0, "reason": "x", "slice_bytes": 1}));
        })
        .unwrap();
        // another job runs beside it; the jobs hold 8 of the 10 GB cap, so 5 GB more (--mem less what it holds) does not fit,
        // and the 0.25 GB admission keeps for a job history reserved at 1.25 does
        const R: &str = "1217-120000-aa03";
        f.submit(R, "true", json!({"state": "running", "started": now - 30.0, "cgroup": "/r"}));
        f.fake.cap = 10 * G;
        f.fake.set_used(8 * G);
        f.fake.active.lock().unwrap().insert(A.into());
        f.fake.cg_held.lock().unwrap().extend([(f.fake.cgroup.clone(), G), ("/r".to_string(), 7 * G)]);
        crate::run::memguard::Guard::new().step(&f.state, &f.fake, now).unwrap();
        let acts = f.fake.acts.lock().unwrap().clone();
        acts.contains(&format!("thaw:{A}"))
    }

    #[test]
    fn the_guard_resumes_a_job_by_what_admission_keeps_for_it() {
        assert!(!thawed_after_a_run("exec_thaw_off", "false"), "without history admission keeps --mem");
        assert!(thawed_after_a_run("exec_thaw_on", "true"), "with history it keeps the reservation");
    }

    /// A runner of a `--gpu` job A that runs until `stop` exists, sampling a fake GPU at `util` % (or failing each reading
    /// with `unread`), with the idle rule "under 10 % for 1 s". The record says `running` before the command is started, which
    /// on a slow machine is seconds later: a test waits for what the record's share holds, never for a time.
    fn gpu_holder(name: &str, util: f64, unread: Option<&str>) -> (std::sync::Arc<Fx>, std::path::PathBuf, std::thread::JoinHandle<()>) {
        let f = std::sync::Arc::new(fx_env(name, &[("JOB_GPU_IDLE_AFTER", "1s"), ("JOB_GPU_IDLE_UNDER_PCT", "10")]));
        *f.probe.2.lock().unwrap() = Some(util);
        *f.probe.3.lock().unwrap() = unread.map(String::from);
        let stop = scratch(&format!("{name}_stop")).join("stop");
        f.submit(A, &format!("while [ ! -e {} ]; do sleep 0.05; done", stop.display()), json!({"gpu": true}));
        let g = f.clone();
        let t = std::thread::spawn(move || run(&g.ctx(), A, &Stop::default()).unwrap());
        wait_until("A running", || f.rec(A).state() == "running");
        (f, stop, t)
    }

    /// Seconds of A's GPU share under `key`; 0 before its first reading.
    fn share_s(f: &Fx, key: &str) -> f64 {
        f.rec(A).get("gpu_share").map_or(0.0, |s| s[key].as_f64().unwrap())
    }

    fn end_holder(f: &Fx, stop: &std::path::Path, t: std::thread::JoinHandle<()>) -> JobRecord {
        std::fs::write(stop, "").unwrap();
        t.join().unwrap();
        let r = f.rec(A);
        assert_eq!(r.state(), "done", "nothing is stopped: {}", r.to_text());
        r
    }

    #[test]
    fn an_idle_gpu_holder_is_marked_once_while_another_job_waits_for_the_gpu() {
        let (f, stop, t) = gpu_holder("exec_gpu_idle", 0.0, None);
        f.submit(B, "true", json!({"gpu": true, "state": "queued", "name": "waiter"}));
        wait_until("A is marked idle", || f.rec(A).get("gpu_idle").is_some());
        let first = f.rec(A).get("gpu_idle").unwrap().clone();
        assert_eq!(first["busy_pct"], json!(0.0), "{first}");
        assert_eq!(first["waiting"], json!([format!("waiter ({B}, by tester)")]), "{first}");
        // busy again, then idle again for longer than the window: the mark stays the first one
        *f.probe.2.lock().unwrap() = Some(100.0);
        wait_until("A was busy", || share_s(&f, "busy_s") >= 1.5);
        *f.probe.2.lock().unwrap() = Some(0.0);
        let held = share_s(&f, "held_s");
        wait_until("A idled again for longer than the window", || share_s(&f, "held_s") >= held + 2.0);
        assert_eq!(f.rec(A).get("gpu_idle"), Some(&first));
        let r = end_holder(&f, &stop, t);
        let s = r.get("gpu_share").unwrap();
        let (busy, held) = (s["busy_s"].as_f64().unwrap(), s["held_s"].as_f64().unwrap());
        assert!(busy >= 1.5 && held - busy >= 2.0, "busy for a part of the run: {s}");
        assert!((s["busy_pct"].as_f64().unwrap() - 100.0 * busy / held).abs() < 5.0, "{s}");
    }

    #[test]
    fn an_idle_gpu_holder_with_no_job_waiting_for_the_gpu_is_not_marked() {
        let (f, stop, t) = gpu_holder("exec_gpu_idle_alone", 0.0, None);
        // a --gpu job still waiting for memory does not wait for the GPU
        f.submit(B, "true", json!({"gpu": true, "state": "waiting"}));
        // the share shows while the job runs
        wait_until("A held the GPU for twice the window", || share_s(&f, "held_s") >= 2.0);
        let r = end_holder(&f, &stop, t);
        assert_eq!(r.get("gpu_idle"), None);
        let s = r.get("gpu_share").unwrap();
        assert_eq!((&s["busy_pct"], &s["busy_s"], &s["unread_s"]), (&json!(0.0), &json!(0.0), &json!(0.0)), "{s}");
        assert!(s["held_s"].as_f64().unwrap() >= 2.0, "{s}");
    }

    #[test]
    fn a_busy_gpu_holder_is_not_marked_and_neither_is_one_that_cannot_be_read() {
        let (f, stop, t) = gpu_holder("exec_gpu_busy", 50.0, None);
        f.submit(B, "true", json!({"gpu": true, "state": "queued"}));
        wait_until("A held the GPU for twice the window", || share_s(&f, "held_s") >= 2.0);
        let r = end_holder(&f, &stop, t);
        assert_eq!(r.get("gpu_idle"), None);
        assert_eq!(r.get("gpu_share").unwrap()["busy_pct"], json!(50.0), "{}", r.to_text());

        let (f, stop, t) = gpu_holder("exec_gpu_unread", 0.0, Some("nvidia-smi failed: driver not loaded"));
        f.submit(B, "true", json!({"gpu": true, "state": "queued"}));
        wait_until("A held the GPU unread for twice the window", || share_s(&f, "unread_s") >= 2.0);
        let r = end_holder(&f, &stop, t);
        assert_eq!(r.get("gpu_idle"), None);
        let s = r.get("gpu_share").unwrap();
        assert!(s["busy_pct"].is_null() && s["unread_s"].as_f64().unwrap() >= 2.0, "{s}");
    }
}
