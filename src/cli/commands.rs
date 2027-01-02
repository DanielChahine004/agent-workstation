//! The commands of this stage: `run ls top show logs wait stop pause resume json prune start again repoint hold-ok needs-ok
//! auto-held` (job.py:13395-13966).

use super::args::Parsed;
use super::ctx::{py_repr, who_am_i, Ctx, Fail, Res};
use super::held::{self, after_of};
use super::out::{after_note, expect_note, ls_row, Columns, paused_note, print_jobs, py_json, queue_notes, score_note, state_word, unreviewed_note};
use super::register::{failure_of, mem_submit_hint, register};
use super::status::{paused_seconds, project_now, record_value, stall_note, status, status_for_listing, status_for_top, to_json};
use super::text::{show_on, CHECK_SAID_NO, PASSED_UNEXPECTEDLY, SAID_NO_AS_EXPECTED, SETUP_BROKEN};
use crate::core::record::{lane_of, JobRecord, JobState, Lane};
use crate::core::state::{remove_file, State};
use crate::core::units::{fmt_bytes, fmt_dur};
use crate::core::when::{self, local_zone, parse_since};
use crate::run::survivors;
use crate::run::control::{pause_job, reconcile, resume_job, stop_job};
use crate::run::queuewatch::To;
use crate::run::launch::launch;
use crate::run::longwait::{self, long_wait, LongWait};
use crate::run::memcap::{self, Admission, JobId, MemCap, Outcome, Refusal};
use crate::run::memcheck;
use crate::run::oom::gb;
use crate::run::platform;
use crate::run::reason::{splitlines, tail_text};
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

/// `job wait` exits with this when the job is still running and may be stuck.
pub const STALL_EXIT: i32 = 97;

fn flush() {
    // fallback: a closed stdout cannot be reported on stdout
    let _ = std::io::stdout().flush();
}

/// A value as Python prints it with `{x}`: `None` for missing or null.
fn pystr(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => (if *b { "True" } else { "False" }).into(),
        Some(other) => other.to_string(),
    }
}

fn other_session_msg(j: &JobRecord, verb: &str, force: bool) -> Option<String> {
    let me = crate::core::config::real_env("CLAUDE_CODE_SESSION_ID").filter(|s| !s.is_empty());
    let owner = j.str("session").filter(|s| !s.is_empty());
    let (Some(me), Some(owner)) = (me, owner) else { return None };
    if force || me == owner {
        return None;
    }
    // fallback: a job with no session name shows the first 8 characters of its owner
    let who = j.str("by").filter(|b| !b.is_empty()).map(String::from).unwrap_or_else(|| owner.chars().take(8).collect());
    Some(format!("job {verb}: {} was started by another session ({who}); add --force to {verb} it anyway", j.id()))
}

// ---------------------------------------------------------------- run

pub fn cmd_run(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    if p.flag("options_json") {
        if !p.only_flag("options_json") {
            return Err(Fail::Msg("job run: --options-json only lists the options and runs nothing: give it alone".into()));
        }
        let rows = super::args::option_rows(&super::args::RUN);
        println!("{}", serde_json::to_string(&rows).expect("strings and booleans always serialise"));
        return Ok(0);
    }
    let (rec, how) = register(ctx, p)?;
    // fallback: a job with no project shows nothing
    let (id, project) = (rec.id().to_string(), rec.str("project").unwrap_or("").to_string());
    // fallback: a job with no thread count counts as 0, as Python
    let threads = rec.i64("threads").unwrap_or(0);
    let after = after_of(&rec);
    // an --on job holds no memory on this PC: the hint about this PC's memory does not apply
    if rec.str("on").is_none() {
        let ceiling = crate::run::oom::admissible(ctx.be()?.jobs_cap());
        if let Some(h) = mem_submit_hint(&rec, &ctx.jobs()?, memcheck::SizeRule::of(&ctx.cfg), ceiling) {
            eprintln!("{h}");
        }
        if let Some(memcheck::ReservationWhy { line, .. }) = memcheck::reservation_why(&rec, &ctx.jobs()?, memcheck::SizeRule::of(&ctx.cfg), ceiling) {
            eprintln!("job run: {line}");
        }
    }
    // fallback: a job with no cwd shows nothing
    let note = how.as_ref().map(|h| format!("note: project '{project}' taken {h} (cwd is {}); pass --project to override", rec.str("cwd").unwrap_or("")));
    let gpu = p.flag("gpu");
    let after_txt = if after.is_empty() { String::new() } else { format!("  after {}", after.join(",")) };
    if rec.state() == "held" {
        if let Some(n) = &note {
            eprintln!("{n}");
        }
        println!("{id}  [{project}] held{}{after_txt}  start it with: job start {id}", if gpu { " +GPU" } else { "" });
        if p.flag("wait") {
            return cmd_wait(ctx, &id, false);
        }
        return Ok(0);
    }
    let be = ctx.be()?;
    launch(&ctx.state, be, &rec)?;
    // the note is about this machine's cores: a job on another machine uses none of them
    let elsewhere = |j: &JobRecord| j.str("on").is_some_and(|m| !m.is_empty());
    if !gpu && !elsewhere(&rec) {
        let mut exclude = after.clone();
        exclude.push(id.clone());
        let mut jobs = ctx.jobs()?;
        reconcile(&ctx.state, be, &mut jobs)?;
        let others: Vec<&JobRecord> =
            jobs.iter().filter(|j| j.str("project") == Some(project.as_str()) && !exclude.iter().any(|e| e == j.id()) && j.is_live() && j.bool("gpu") != Some(true) && !elsewhere(j)).collect();
        if !others.is_empty() {
            // fallback: a job with no thread count counts as 0, as Python
            let (n, used) = (others.len(), others.iter().map(|j| j.i64("threads").unwrap_or(0)).sum::<i64>());
            let avail = i64::from(platform::budget_here(ctx.cfg.reserve_threads, ctx.cfg.host_reserve)?);
            if used + threads > avail {
                eprintln!(
                    "note: {n} other CPU job{} of project '{project}' already running or due to start ({used} threads); with this one they share the project's cores, and too many threads at once waste ~1/3 of the CPU. Consider --after ID (run in turn) or --threads N for each job.",
                    if n > 1 { "s" } else { "" }
                );
            }
        }
    }
    if let Some(n) = &note {
        eprintln!("{n}");
    }
    // fallback: a job with no log path shows nothing
    println!("{id}  [{project}] {threads} threads{}{after_txt}  log: {}", if gpu { " +GPU queue" } else { "" }, rec.str("log").unwrap_or(""));
    flush();
    if p.flag("follow") {
        return cmd_logs_follow(ctx, &id, 50);
    }
    if p.flag("wait") {
        return cmd_wait(ctx, &id, false);
    }
    Ok(0)
}

// ---------------------------------------------------------------- ls, top, show, json

fn select_jobs(ctx: &Ctx, since: Option<&str>, by: Option<&str>, project: Option<&str>) -> Res<Vec<JobRecord>> {
    let t0 = match since.filter(|s| !s.is_empty()) {
        Some(s) => {
            let t = s.trim();
            Some(parse_since(t, when::now(), &local_zone()).map_err(|_| Fail::Msg(format!("job ls: --since like 2h, 2026-12-05 or 2026-12-05T08:00, not {}", py_repr(t))))?)
        }
        None => None,
    };
    let mut jobs = ctx.jobs()?;
    reconcile(&ctx.state, ctx.be()?, &mut jobs)?;
    let mut out = Vec::new();
    for j in jobs {
        if let Some(t0) = t0 {
            // fallback: a job with no end time sorts as ended at 0, as Python
            if !["submitted", "started", "ended"].iter().any(|k| j.f64(k).unwrap_or(0.0) >= t0) {
                continue;
            }
        }
        if let Some(by) = by.filter(|b| !b.is_empty()) {
            // fallback: a job with no session name shows the first 8 characters of its owner
            if j.str("by") != Some(by) && !j.str("session").unwrap_or("").starts_with(by) {
                continue;
            }
        }
        if let Some(pr) = project.filter(|p| !p.is_empty()) {
            if j.str("project") != Some(pr) && project_now(ctx, j.str("cwd"), j.str("project")) != pr {
                continue;
            }
        }
        out.push(j);
    }
    Ok(out)
}

pub fn cmd_ls(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let (since, by, project, as_json) = (p.val("since"), p.val("by"), p.val("project"), p.flag("json"));
    if as_json || since.is_some() || by.is_some() || project.is_some() {
        let jobs = select_jobs(ctx, since, by, project)?;
        let rows: Vec<Value> = jobs.iter().map(|j| ls_row(ctx, j)).collect();
        if as_json {
            println!("{}", py_json(&Value::Array(rows), None));
        } else {
            for (r, job) in rows.iter().zip(&jobs) {
                let r = JobRecord::from_value(r.clone())?;
                let blocked = r.str("blocked").filter(|b| !b.is_empty());
                let word = if blocked.is_some() { "blocked".to_string() } else { state_word(&r) };
                let queue = queue_notes(&r, when::now());
                // fallback: absent optional note reads as empty text
                let mem_wait = r.str("mem_wait").filter(|m| !m.is_empty()).map(|m| format!("[Waiting for memory: {m}] ")).unwrap_or_default();
                // fallback: absent optional note reads as empty text
                let disk_wait = r.str("disk_wait").filter(|m| !m.is_empty()).map(|m| format!("[Waiting for disk space: {m}] ")).unwrap_or_default();
                // fallback: absent optional note reads as empty text
                let after = after_note(&r).map(|w| format!("[{w}] ")).unwrap_or_default();
                // fallback: absent optional note reads as empty text
                let paused = paused_note(&r).map(|n| format!("[{n}] ")).unwrap_or_default();
                // fallback: absent optional note reads as empty text
                let blk = blocked.map(|b| format!("[Blocked: {b}] ")).unwrap_or_default();
                // fallback: a job with nothing expected of it has no such note
                let expected = expect_note(&r).map(|n| format!("[{n}] ")).unwrap_or_default();
                println!(
                    "{}  {word:<9} [{}] {}  {}{expected}{queue}{mem_wait}{disk_wait}{after}{paused}{blk}{}{}",
                    r.id(),
                    // fallback: a job with no project shows nothing
                    r.str("project").unwrap_or(""),
                    pystr(r.get("name")),
                    score_note(&r),
                    unreviewed_note(&r),
                    // fallback: a job with no why shows nothing
                    r.str("why").unwrap_or("")
                );
                if let Some(line) = crate::run::notmoved::line(job) {
                    println!("{}{line}", " ".repeat(18));
                }
            }
        }
        return Ok(0);
    }
    let st = status_for_listing(ctx)?;
    if !p.flag("all") {
        print_jobs(ctx, &st.jobs, Columns::List)?;
    } else {
        let mut jobs = ctx.jobs()?;
        reconcile(&ctx.state, ctx.be()?, &mut jobs)?;
        let now = when::now();
        for j in jobs.iter_mut() {
            let pr = project_now(ctx, j.str("cwd"), j.str("project"));
            j.set("project", pr);
            // fallback: a job with no end time sorts as ended at 0, as Python
            let end = j.f64("ended").filter(|x| *x != 0.0).unwrap_or(now);
            // fallback: a job with no start time starts at its submit time, as Python
            let start = j.f64("started").filter(|x| *x != 0.0).unwrap_or_else(|| j.submitted());
            j.set("elapsed", (end - start).round_ties_even() as i64);
        }
        print_jobs(ctx, &jobs, Columns::List)?;
    }
    if !st.unmanaged.is_empty() {
        let items: Vec<String> =
            // fallback: a process with no project shows ?
            st.unmanaged.iter().take(6).map(|u| format!("{} pid {} {:.1} cores", u.project.as_deref().unwrap_or("?"), u.pid, u.cpu_now as f64 / 100.0)).collect();
        println!("\nunmanaged heavy processes (not under `job`): {}", items.join(", "));
    }
    if st.bad_records > 0 {
        let n = st.bad_records;
        println!("\n{n} job record file{} could not be read and {} not listed (see the jobs folder)", if n > 1 { "s" } else { "" }, if n > 1 { "are" } else { "is" });
        for (f, why) in &st.bad_files {
            println!("  {f}: {why}");
        }
    }
    Ok(0)
}

pub fn cmd_top(ctx: &Ctx) -> Res<i32> {
    let st = status_for_top(ctx)?;
    let m = &st.machine;
    let mut gpu = String::new();
    if let Some(g) = &m.gpu {
        gpu = format!("  |  GPU {}% {}/{}", g.util, fmt_bytes(Some(g.mem_used as f64)), fmt_bytes(Some(g.mem_total as f64)));
        if let Some(t) = g.temp {
            gpu += &format!(" {t:.0}°C");
        }
        if !g.throttle.is_empty() {
            gpu += &format!(" throttled: {}", g.throttle.join(", "));
        }
    }
    let kept = match ctx.cfg.host_reserve.0 {
        0 => String::new(),
        // a job always gets one thread, so a small machine keeps fewer than the reserve asks
        n => format!(", {} kept for the host", (n as usize).min(m.ncpu.saturating_sub(1))),
    };
    println!(
        "CPU {:.0}% of {} threads{kept}, load {:?}  |  RAM {}/{}, swap {}{gpu}",
        m.cpu_busy,
        m.ncpu,
        m.load[0],
        fmt_bytes(Some((m.mem_total - m.mem_avail.min(m.mem_total)) as f64)),
        fmt_bytes(Some(m.mem_total as f64)),
        fmt_bytes(Some(m.swap_used as f64))
    );
    match ctx.be()?.jobs_quota() {
        Ok(q) => {
            let slice = super::status::jobs_slice_name(ctx);
            if let Some(cause) = q.and_then(|q| platform::quota_mismatch(slice, q, m.ncpu as u32, ctx.cfg.reserve_threads, ctx.cfg.host_reserve)) {
                // fallback: the slice and the thread budget disagree: the system's quota stays in force
                crate::core::fallback::used("jobs slice CPU quota", cause, "the slice's quota as it is");
            }
        }
        // fallback: the rest of `job top` needs no quota
        Err(e) => {
            crate::core::fallback::used("jobs slice CPU quota", e, "no check of it");
        }
    }
    if let Some(e) = &m.gpu_error {
        println!("GPU not read: {e}");
    }
    let (floor, warn) = (ctx.cfg.disk_floor.bytes(), ctx.cfg.disk_warn.bytes());
    if floor != 0 || warn != 0 {
        let size = |n: u64| if n == 0 { "off".to_string() } else { fmt_bytes(Some(n as f64)) };
        println!("Disk floor {}, warning line {} (free space)", size(floor), size(warn));
    }
    println!("\n{:<24} {:>7} {:>6} {:>6} {:>6} {:>7} {:>9}", "PROJECT", "RUNNING", "QUEUED", "PAUSED", "CORES", "MEM", "UNMANAGED");
    for p in &st.projects {
        println!(
            "{:<24} {:>7} {:>6} {:>6} {:>6.1} {:>7} {:>9.1}",
            super::out::clip(&p.project, 24),
            p.jobs,
            p.queued,
            p.paused,
            p.cpu_now as f64 / 100.0,
            fmt_bytes(Some(p.mem as f64)),
            p.unmanaged_cpu as f64 / 100.0
        );
    }
    if !st.gpu_queue.is_empty() {
        println!("\nGPU queue: {}", st.gpu_queue.join(", "));
    }
    println!();
    let live: Vec<JobRecord> = st.jobs.iter().filter(|j| j.is_live()).cloned().collect();
    print_jobs(ctx, &live, Columns::Top)?;
    Ok(0)
}

/// The two memory peaks of a record, each named for what it counts, or None when the guard recorded no held peak.
fn peaks_view(j: &JobRecord) -> Option<Value> {
    let memcheck::HeldBytes(held) = memcheck::held_peak(j)?;
    let mut m = serde_json::Map::new();
    m.insert("held (anon + shmem; sizes the queue)".into(), gb(held).into());
    if let Some(peak) = j.f64("mem_peak") {
        m.insert("cgroup memory.peak (with page cache; sizes nothing)".into(), gb(peak as u64).into());
    }
    Some(Value::Object(m))
}

pub fn cmd_show(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let mut j = ctx.find(p.id())?;
    j.remove("env_file");
    show_on(&mut j); // the command the user gave; the script made of it is in the log
    if let Some(v) = peaks_view(&j) {
        j.set("memory_peaks", v);
    }
    if let Some(line) = crate::run::diskio::describe(&j) {
        j.set("disk_io", line);
    }
    if let Some(short) = crate::run::commit::short(&j) {
        j.set("commit_short", short);
    }
    println!("{}", py_json(&record_value(&j), Some(1)));
    Ok(0)
}

pub fn cmd_json(ctx: &Ctx) -> Res<i32> {
    println!("{}", py_json(&to_json(&status(ctx)?), None));
    Ok(0)
}

// ---------------------------------------------------------------- logs, wait

fn read_tail(path: &str, n: usize) -> String {
    tail_text(Path::new(path), n)
}

pub fn cmd_logs(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let j = ctx.find(p.id())?;
    // fallback: -n is optional; 50 is its documented default
    let n = p.int("n").unwrap_or(50);
    // Python's `splitlines()[-n:]` with a negative n gives every line but the first |n|; 0 gives all.
    let n = if n > 0 { n as usize } else { usize::MAX };
    if !p.flag("follow") {
        // fallback: a job with no log path shows nothing
        println!("{}", read_tail(j.str("log").unwrap_or(""), n));
        return Ok(0);
    }
    cmd_logs_follow(ctx, j.id(), n)
}

fn is_live(ctx: &Ctx, id: &str) -> Res<bool> {
    Ok(ctx.state.read_job(id)?.is_live())
}

fn cmd_logs_follow(ctx: &Ctx, id: &str, n: usize) -> Res<i32> {
    // fallback: a job with no log path shows nothing
    let log = ctx.state.read_job(id)?.str("log").unwrap_or("").to_string();
    while !Path::new(&log).exists() {
        // the runner creates it a moment after submit
        if !is_live(ctx, id)? {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let io_err = |e: std::io::Error| Fail::Core(crate::core::Error::io("read", Path::new(&log), e));
    let mut f = std::fs::File::open(&log).map_err(io_err)?;
    let end = f.seek(SeekFrom::End(0)).map_err(io_err)?;
    f.seek(SeekFrom::Start(end.saturating_sub(64 * 1024))).map_err(io_err)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(io_err)?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let lines = splitlines(&text);
    let from = lines.len().saturating_sub(if n == usize::MAX { lines.len() } else { n });
    let mut out = std::io::stdout();
    // Python prints a blank line here even when the log is still empty (the runner has created the file but not written its
    // header); that line depends on timing, so it is left out.
    if from < lines.len() && !emit(&mut out, format!("{}\n", lines[from..].join("\n")).as_bytes())? {
        return Ok(0);
    }
    loop {
        let mut chunk = Vec::new();
        f.read_to_end(&mut chunk).map_err(io_err)?;
        if !chunk.is_empty() {
            if !emit(&mut out, String::from_utf8_lossy(&chunk).as_bytes())? {
                return Ok(0);
            }
        } else if !is_live(ctx, id)? {
            let mut rest = Vec::new();
            f.read_to_end(&mut rest).map_err(io_err)?; // anything written just before it ended
            emit(&mut out, String::from_utf8_lossy(&rest).as_bytes())?;
            return Ok(0);
        } else {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Write and flush to stdout. `Ok(false)`: the reader went away (`| head`), so the command ends quietly as Python does at a
/// BrokenPipeError; any other write failure is an error.
fn emit(out: &mut std::io::Stdout, bytes: &[u8]) -> Res<bool> {
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(Fail::Msg(format!("job logs: cannot write to the output: {e}"))),
    }
}

/// How often `job wait` looks at the record.
const WAIT_POLL: Duration = Duration::from_millis(1000);

/// Record key: when a `job wait` last returned 97 for this job because it was quiet past its `--eta`.
const STALL_REPORTED_KEY: &str = "stall_reported_at";
/// Record key: when a `job wait` returned 97 for this job because it passed twice its `--eta`. Told once for each job.
const OVERRUN_REPORTED_KEY: &str = "overrun_reported_at";
/// A job is told as overrunning once it has run this many times its `--eta`.
const OVERRUN_FACTOR: f64 = 2.0;

/// Why `job wait` returns for a job that has not ended.
struct Alarm {
    /// A long wait to start, not told before.
    long_wait: Option<LongWait>,
    /// The stall mark's text, unless `--through-stall` hides it.
    quiet: Option<String>,
    /// Not told before.
    overrun: Option<Overrun>,
}

/// A job past [`OVERRUN_FACTOR`] times its `--eta`.
struct Overrun {
    eta: String,
    ran_s: f64,
}

/// A running job with a start and a clear `--eta` that has run too long and has not been told so. Paused time does not count.
fn new_overrun(j: &JobRecord, now: f64) -> Option<Overrun> {
    if lane_of(j.state()) != Some(Lane::Running) || j.f64(OVERRUN_REPORTED_KEY).is_some() {
        return None;
    }
    let eta = j.str("eta")?;
    let eta_s = when::eta_seconds(eta)?;
    let ran_s = now - j.f64("started")? - paused_seconds(j, now);
    (ran_s > OVERRUN_FACTOR * eta_s).then(|| Overrun { eta: eta.to_string(), ran_s })
}

fn alarm_of(state: &State, j: &JobRecord, through_stall: bool, now: f64) -> Res<Option<Alarm>> {
    let long_wait = match j.f64(longwait::REPORTED_KEY) {
        Some(_) => None,
        None => long_wait(state, j, now)?,
    };
    // the flag waits through a running job's report only: a long wait to start, once told, does not hide the first stall
    let seen = j.f64(STALL_REPORTED_KEY).is_some() || j.f64(OVERRUN_REPORTED_KEY).is_some();
    let quiet = if through_stall && seen { None } else { stall_note(j, now) };
    let overrun = new_overrun(j, now);
    Ok((long_wait.is_some() || quiet.is_some() || overrun.is_some()).then_some(Alarm { long_wait, quiet, overrun }))
}

/// Print why the wait returns while job `j` is not over, and keep on its record what was told. `ids`: every job this wait is for.
fn report_alarm(ctx: &Ctx, j: &JobRecord, alarm: &Alarm, ids: &[String]) -> Res<i32> {
    let (id, now) = (j.id(), when::now());
    if let Some(long) = &alarm.long_wait {
        println!("{} (exit {STALL_EXIT})", long.line(j, &keep_waiting(ctx, id, ids, "`")?));
        flush();
        ctx.state.update_job(id, |r| r.set(longwait::REPORTED_KEY, now))?;
        return Ok(STALL_EXIT);
    }
    let over = alarm.overrun.as_ref().map(|o| format!("past twice its --eta: {}, ran {}", o.eta, fmt_dur(Some(o.ran_s))));
    let (what, again) = match &alarm.quiet {
        Some(note) => {
            // fallback: message text only; with no overrun there is nothing to add
            let also = over.map(|o| format!(" It is {o}.")).unwrap_or_default();
            (format!(". {note}, low activity, past the expected time of {}.{also}", pystr(j.get("eta"))), keep_waiting(ctx, id, ids, "")?)
        }
        // the overrun is told once, so the same wait without a flag goes on and still catches a stall
        // fallback: message text only; an alarm with no quiet note always holds an overrun
        None => (format!(", {}.", over.unwrap_or_default()), format!("job wait {}", ids.join(" "))),
    };
    // stdout, not stderr: a `| tail` hides the exit code but keeps the line
    println!("{id} still running{what} Not stopped. Check: job logs {id}. Keep waiting: {again} (exit {STALL_EXIT})");
    flush();
    ctx.state.update_job(id, |r| {
        if alarm.quiet.is_some() {
            r.set(STALL_REPORTED_KEY, now);
        }
        if alarm.overrun.is_some() {
            r.set(OVERRUN_REPORTED_KEY, now);
        }
    })?;
    Ok(STALL_EXIT)
}

/// A live or held job that no `job wait` has returned 97 for: `--through-stall` is not accepted for it.
fn never_reported(j: &JobRecord) -> bool {
    !JobState::parse(j.state()).is_some_and(JobState::has_ended) && [STALL_REPORTED_KEY, OVERRUN_REPORTED_KEY, longwait::REPORTED_KEY].iter().all(|k| j.f64(k).is_none())
}

/// The command that waits on after the report just made for `told`, each command between `quote`s: the flag only for the jobs
/// it will be accepted for.
fn keep_waiting(ctx: &Ctx, told: &str, ids: &[String], quote: &str) -> Res<String> {
    let (mut with, mut without): (Vec<&str>, Vec<&str>) = (vec![], vec![]);
    for id in ids {
        if id != told && never_reported(&ctx.state.read_job(id)?) { without.push(id) } else { with.push(id) }
    }
    let mut out = format!("{quote}job wait {} --through-stall{quote}", with.join(" "));
    if !without.is_empty() {
        out.push_str(&format!(", and for the jobs not yet reported: {quote}job wait {}{quote}", without.join(" ")));
    }
    Ok(out)
}

/// `--through-stall` given before a job was ever reported would keep its first stall from being seen at all.
fn refuse_unreported(ctx: &Ctx, ids: &[String]) -> Res<()> {
    let be = ctx.be()?;
    let mut jobs = ids.iter().map(|id| ctx.state.read_job(id)).collect::<crate::core::Result<Vec<_>>>()?;
    reconcile(&ctx.state, be, &mut jobs)?;
    let bad: Vec<&str> = jobs.iter().filter(|j| never_reported(j)).map(JobRecord::id).collect();
    if bad.is_empty() {
        return Ok(());
    }
    let (them, logs) = if bad.len() == 1 { ("it", "log") } else { ("them", "logs") };
    let read: Vec<String> = bad.iter().map(|id| format!("job logs {id}")).collect();
    Err(Fail::Msg(format!(
        "job wait: --through-stall refused for {}: no `job wait` has yet returned {STALL_EXIT} (maybe stuck) for {them}, so there is nothing to wait through. Read the {logs} ({}), then repeat the command without --through-stall.",
        bad.join(", "),
        read.join("; ")
    )))
}

pub fn cmd_wait(ctx: &Ctx, id: &str, through_stall: bool) -> Res<i32> {
    let id = ctx.find(id)?.id().to_string();
    let ids = std::slice::from_ref(&id);
    if through_stall {
        refuse_unreported(ctx, ids)?;
    }
    let be = ctx.be()?;
    let mut told = false;
    let j = loop {
        let mut one = [ctx.state.read_job(&id)?];
        reconcile(&ctx.state, be, &mut one)?;
        let j = one.into_iter().next().expect("one");
        if j.state() == "held" {
            // nobody has started it yet: not an end
            if !told {
                println!("held: waiting for someone to start it");
                flush();
                told = true;
            }
            std::thread::sleep(WAIT_POLL);
            continue;
        }
        if !j.is_live() {
            break j;
        }
        let r = ctx.state.read_job(&id)?; // reconcile can take a while: the job may have ended meanwhile, and that result wins
        if !r.is_live() {
            break r;
        }
        if let Some(alarm) = alarm_of(&ctx.state, &r, through_stall, when::now())? {
            return report_alarm(ctx, &r, &alarm, ids);
        }
        std::thread::sleep(WAIT_POLL);
    };
    report_end(ctx, &j)
}

/// The lines `job wait` prints for a job that has ended, and its exit code (0 done; the job's own code; 1 otherwise).
fn report_end(ctx: &Ctx, j: &JobRecord) -> Res<i32> {
    // fallback: absent optional note reads as empty text
    let note = j.str("note").filter(|n| !n.is_empty()).map(|n| format!("  ({n})")).unwrap_or_default();
    println!("{} {} exit={}{note}", j.id(), j.state(), pystr(j.get("exit")));
    if expect_note(j) == Some(SAID_NO_AS_EXPECTED) {
        println!("{SAID_NO_AS_EXPECTED}");
    }
    if JobState::ended_nonzero(j.state()) {
        let (reason, hint) = failure_of(ctx, j)?;
        if !reason.is_empty() {
            let label = match JobState::parse(j.state()) {
                Some(JobState::CheckNo) => CHECK_SAID_NO,
                Some(JobState::BadSetup) => SETUP_BROKEN,
                _ => "failed",
            };
            // a reason that already starts with the words is not given them twice
            if reason.starts_with(label) || reason == PASSED_UNEXPECTEDLY {
                println!("{reason}");
            } else {
                println!("{label}: {reason}");
            }
        }
        if let Some(h) = hint.filter(|h| !h.is_empty()) {
            println!("hint: {h}");
        }
    }
    let rc = j.get("exit").and_then(Value::as_i64);
    if JobState::ended_nonzero(j.state()) && rc == Some(i64::from(STALL_EXIT)) {
        // 97 from `job wait` means "still running": keep the two apart
        println!("the job itself failed with exit code {STALL_EXIT} (it has ended; `job wait` exits 1, not {STALL_EXIT})");
        return Ok(1);
    }
    Ok(if j.state() == "done" {
        0
    } else {
        match rc {
            Some(c) if 0 < c && c < 256 => c as i32,
            _ => 1, // fallback: an exit status outside 1 to 255 shows as 1
        }
    })
}

/// `job wait ID [ID ...] [--fail-fast]`: wait for several jobs. Each line is printed as its job ends, as for one job. With
/// --fail-fast it returns at the first that ends other than done (failed, check-no, badsetup, stopped, skipped, lost) or is held behind a chain that can
/// never run (blocked), with that job's cause and log; else when all have ended: 0 if all are done, else the first other code.
/// Meant to run in the background, so the harness wakes the session when it returns.
pub fn cmd_wait_many(ctx: &Ctx, ids: &[String], through_stall: bool, fail_fast: bool) -> Res<i32> {
    let mut ids: Vec<String> = ids.iter().map(|i| ctx.find(i).map(|j| j.id().to_string())).collect::<Res<_>>()?;
    ids.dedup();
    if through_stall {
        refuse_unreported(ctx, &ids)?;
    }
    let be = ctx.be()?;
    let get = held::disk_getter(ctx);
    let (mut ended, mut told_held, mut first_bad): (Vec<String>, Vec<String>, Option<i32>) = (vec![], vec![], None);
    loop {
        let mut live = 0;
        for id in &ids {
            if ended.contains(id) {
                continue;
            }
            let mut one = [ctx.state.read_job(id)?];
            reconcile(&ctx.state, be, &mut one)?;
            let j = one.into_iter().next().expect("one");
            if j.state() == "held" {
                if let Some(why) = held::dead_dep(&j, &get) {
                    println!("{id} blocked: {why}  (log: {})", ctx.state.log_path(id).display());
                    flush();
                    ended.push(id.clone());
                    first_bad.get_or_insert(1);
                    if fail_fast {
                        return Ok(1);
                    }
                    continue;
                }
                if !told_held.contains(id) {
                    println!("{id} held: waiting for someone to start it");
                    flush();
                    told_held.push(id.clone());
                }
                live += 1;
                continue;
            }
            if j.is_live() {
                if let Some(alarm) = alarm_of(&ctx.state, &j, through_stall, when::now())? {
                    return report_alarm(ctx, &j, &alarm, &ids);
                }
                live += 1;
                continue;
            }
            let rc = report_end(ctx, &j)?;
            ended.push(id.clone());
            if j.state() != "done" {
                println!("log: {}", ctx.state.log_path(id).display());
                flush();
                first_bad.get_or_insert(rc.max(1));
                if fail_fast {
                    return Ok(rc.max(1));
                }
            }
        }
        if live == 0 {
            // fallback: no job ended other than done, so the wait succeeded
            return Ok(first_bad.unwrap_or(0));
        }
        std::thread::sleep(WAIT_POLL);
    }
}

// ---------------------------------------------------------------- start, again, repoint, hold-ok, needs-ok, auto-held

pub fn cmd_start(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let id = ctx.find(p.id())?.id().to_string();
    let (ok, msg) = held::start_job(ctx, &id, &who_am_i(None), held::Force { mem: p.flag("force_mem"), disk: p.flag("force_disk") })?;
    println!("{msg}");
    Ok(if ok { 0 } else { 1 })
}

pub fn cmd_again(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let id = ctx.find(p.id())?.id().to_string();
    let mut notes = Vec::new();
    let (ok, msg) = held::again_job(ctx, &id, held::Again::Rerun, &mut notes)?;
    if ok {
        println!("{msg}  held; start it with: job start {msg}");
    } else {
        println!("{msg}");
    }
    for n in notes {
        println!("note: {n}");
    }
    Ok(if ok { 0 } else { 1 })
}

/// `job reattach ID`: after a lost link ended the cluster job ID, a new job follows ID's run on the machine (it runs detached) to its
/// exit code, then fetches as ID would have. The new job waits for nothing and joins no machine queue.
pub fn cmd_reattach(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let src = ctx.find(p.id())?;
    let id = src.id().to_string();
    if src.str("on").is_none_or(str::is_empty) {
        return Err(Fail::Msg(format!("job reattach: {id} is not a cluster job (job run --on)")));
    }
    if src.is_live() {
        return Err(Fail::Msg(format!("job reattach: {id} is still {}", src.state())));
    }
    // fallback: a job that follows no other run is followed itself; a follower whose own link was lost follows the same run
    let run_id = src.str("reattach_of").unwrap_or(&id).to_string();
    let cmd = crate::run::on::follow_command(src.str("cmd").ok_or_else(|| Fail::Msg(format!("job reattach: {id} has no command")))?, &run_id)?;
    let mut notes = Vec::new();
    let (ok, new) = held::again_job(ctx, &id, held::Again::Follow, &mut notes)?;
    if !ok {
        return Err(Fail::Msg(format!("job reattach: {new}")));
    }
    ctx.state.update_job(&new, |r| {
        r.set("cmd", cmd.clone());
        r.set("reattach_of", run_id.clone());
        r.set("after", Value::Array(vec![]));
    })?;
    let (ok, msg) = held::start_job(ctx, &new, &who_am_i(None), held::Force::default())?;
    if !ok {
        return Err(Fail::Msg(format!("job reattach: {new} was made but did not start: {msg}; start it with: job start {new}")));
    }
    let rec = ctx.state.read_job(&new)?;
    // fallback: a job with no log path shows nothing
    println!("{new}  follows the run of {run_id} on {}  log: {}", rec.str("on").unwrap_or("?"), rec.str("log").unwrap_or(""));
    Ok(0)
}

pub fn cmd_repoint(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let after = p.all("after");
    if !after.is_empty() == p.flag("none") {
        eprintln!("job repoint: give the runs to wait for with --after RUN (repeatable), or --none; not both, not neither");
        return Ok(1);
    }
    let j = ctx.find(p.id())?;
    if let Some(m) = other_session_msg(&j, "repoint", p.flag("force")) {
        eprintln!("{m}");
        return Ok(1);
    }
    let mut ids = Vec::new();
    for x in &after {
        ids.push(ctx.find(x)?.id().to_string());
    }
    let (ok, msg) = held::repoint_job(ctx, j.id(), &ids)?;
    if ok {
        println!("{msg}");
    } else {
        eprintln!("{msg}");
    }
    Ok(if ok { 0 } else { 1 })
}

pub fn cmd_hold_ok(ctx: &Ctx, p: &Parsed, value_needs_ok: bool) -> Res<i32> {
    let id = ctx.find(p.id())?.id().to_string();
    let (ok, msg) = held::set_needs_ok(ctx, &id, value_needs_ok)?;
    println!("{msg}");
    Ok(if ok { 0 } else { 1 })
}

pub fn cmd_auto_held(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    // fallback: the mode is optional; status is the default
    let mode = p.pos.first().map(String::as_str).unwrap_or("status");
    if mode == "on" || mode == "off" {
        held::auto_held_set(ctx, mode == "on", &who_am_i(None))?;
    }
    let d = held::auto_held_get(ctx)?;
    let by = match (&d.by, d.t) {
        (_, Some(t)) if t != 0.0 => {
            // fallback: no setter name shows None, as Python
            format!(" (set by {}, {})", d.by.as_deref().unwrap_or("None"), when::format_in(t, &local_zone(), "%Y-%m-%d %H:%M")?)
        }
        _ => String::new(),
    };
    println!("run held jobs when the PC is idle for an hour: {}{by}", if d.on { "on" } else { "off" });
    if mode == "status" {
        // the dashboard server knows the idle clock: ask it, if it answers
        match ask_server(ctx) {
            Ok(Some(ah)) => {
                if let Some(reason) = ah.get("reason").and_then(Value::as_str) {
                    println!("{reason}");
                    if let Some(nb) = ah.get("n_blocked").filter(|v| !v.is_null()) {
                        println!(
                            "held jobs: {} blocked (cannot start until fixed or repointed), {} only waiting, {} need your OK (a job can be in two groups)",
                            pystr(Some(nb)),
                            pystr(ah.get("n_waiting")),
                            pystr(ah.get("n_needs_ok"))
                        );
                    }
                }
            }
            Ok(None) => println!("(the dashboard is not answering, so no idle clock to show)"),
            Err(why) => println!("(the dashboard answered, but the idle clock cannot be read: {why})"),
        }
    }
    Ok(0)
}

/// A connect error that says the dashboard is not running or does not accept in time; any other error (no permission, no route, an
/// address this PC does not have) is a fault of the configured address and is reported.
fn dashboard_is_down(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut)
}

/// One `GET target` of the dashboard at `host:port` (`headers`: more lines, each ending `\r\n`), each step within `to`: the
/// status line and the body. `Ok(None)`: no dashboard accepted the connection (it is not running).
pub(crate) fn dashboard_get(host: &str, port: u16, target: &str, headers: &str, to: Duration) -> Result<Option<(String, String)>, String> {
    use std::net::{TcpStream, ToSocketAddrs};
    // a server that listens on every address is reached on this PC's own
    let host = if host == "0.0.0.0" || host.is_empty() { "127.0.0.1" } else { host };
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve the dashboard address {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("the dashboard address {host}:{port} has no IP address"))?;
    let mut s = match TcpStream::connect_timeout(&addr, to) {
        Ok(s) => s,
        // fallback: a dashboard that is not running or does not accept in time gives no answer; the caller says what that means
        Err(e) if dashboard_is_down(&e) => return Ok(None),
        Err(e) => return Err(format!("cannot connect to the dashboard at {addr}: {e}")),
    };
    s.set_read_timeout(Some(to)).map_err(|e| format!("socket: {e}"))?;
    s.set_write_timeout(Some(to)).map_err(|e| format!("socket: {e}"))?;
    let req = format!("GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\n{headers}Accept-Encoding: identity\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| format!("sending the request: {e}"))?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(|e| format!("reading the answer: {e}"))?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").ok_or("the answer has no header end")?;
    let status = head.lines().next().ok_or("the answer has no status line")?;
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body)? } else { body.to_string() };
    Ok(Some((status.to_string(), body)))
}

/// `GET /api/status?since=<now>` on the dashboard, 3 s at most; its `auto_held` block. `Ok(None)`: no dashboard accepted the
/// connection (it is not running). `Err`: it answered, or the exchange failed, in a way this command cannot read.
fn ask_server(ctx: &Ctx) -> Result<Option<Value>, String> {
    let target = format!("/api/status?since={}", when::now());
    let Some((status, body)) = dashboard_get(&ctx.cfg.host, ctx.cfg.port, &target, "", Duration::from_secs(3))? else { return Ok(None) };
    if !status.contains(" 200") {
        return Err(format!("the answer was {status:?}, not 200"));
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("the answer is not JSON: {e}"))?;
    Ok(v.get("auto_held").filter(|v| !v.is_null()).cloned())
}

fn dechunk(body: &str) -> Result<String, String> {
    let bad = || "the answer's chunked body is malformed".to_string();
    let mut out = String::new();
    let mut rest = body;
    loop {
        let (len, after) = rest.split_once("\r\n").ok_or_else(bad)?;
        let n = usize::from_str_radix(len.split(';').next().ok_or_else(bad)?.trim(), 16).map_err(|_| bad())?;
        if n == 0 {
            return Ok(out);
        }
        out.push_str(after.get(..n).ok_or_else(bad)?);
        rest = after.get(n + 2..).ok_or_else(bad)?;
    }
}

// ---------------------------------------------------------------- stop, pause, resume, prune

pub fn cmd_stop(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let j = ctx.find(p.id())?;
    if let Some(m) = other_session_msg(&j, "stop", p.flag("force")) {
        eprintln!("{m}");
        return Ok(1);
    }
    if j.state() == "held" {
        let (ok, msg) = held::cancel_job(ctx, j.id(), &who_am_i(None))?;
        println!("{msg}");
        return Ok(if ok { 0 } else { 1 });
    }
    if !j.is_live() {
        // an ended job may still have processes SIGKILL did not end: stop tries them again
        let left = survivors::alive(std::slice::from_ref(&j))?;
        if !left.is_empty() {
            return stop_left_behind(&j);
        }
        println!("{} already {}", j.id(), j.state());
        return Ok(0);
    }
    println!("stopping {} [{}] {} by {}", j.id(), pystr(j.get("project")), pystr(j.get("name")), pystr(j.get("by")));
    flush();
    let j = stop_job(&ctx.state, ctx.be()?, j.id(), None)?;
    println!("{} {}", j.id(), j.state());
    Ok(0)
}

/// SIGKILL what the ended job `j` left behind. The hold ends by itself once a process is gone.
fn stop_left_behind(j: &JobRecord) -> Res<i32> {
    let living = || -> crate::core::Result<Vec<i32>> { Ok(survivors::alive(std::slice::from_ref(j))?.into_iter().map(|(_, s, _)| s.pid).collect()) };
    let was: Vec<_> = survivors::alive(std::slice::from_ref(j))?.into_iter().map(|(_, s, _)| s).collect();
    let left = survivors::kill_all(&living, &|| Ok(()))?;
    if left.is_empty() {
        println!("{}: killed {}, left by the job; nothing of it is held now", j.id(), survivors::named(&was));
        return Ok(0);
    }
    // the names the record has: they say which job's work this was
    let still: Vec<_> = was.into_iter().filter(|s| left.iter().any(|l| l.pid == s.pid)).collect();
    println!("{}: still alive after SIGKILL: {}; end it with `{}`", j.id(), survivors::named(&still), survivors::by_hand(&still));
    Ok(1)
}

pub fn cmd_pause(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let j = ctx.find(p.id())?;
    if let Some(m) = other_session_msg(&j, "pause", p.flag("force")) {
        eprintln!("{m}");
        return Ok(1);
    }
    let (ok, msg) = pause_job(&ctx.state, ctx.be()?, j.id(), None)?;
    println!("{msg}");
    Ok(if ok { 0 } else { 1 })
}

pub fn cmd_resume(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let id = ctx.find(p.id())?.id().to_string();
    let (ok, msg) = resume_job(&ctx.state, ctx.be()?, &id)?;
    println!("{msg}");
    Ok(if ok { 0 } else { 1 })
}

/// `job mem ID SIZE`: the memory cap of a running or paused job (`run::memcap`).
pub fn cmd_mem(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let j = ctx.find(p.id())?;
    if let Some(m) = other_session_msg(&j, "mem", p.flag("force")) {
        eprintln!("{m}");
        return Ok(1);
    }
    let bad = |e: crate::core::Error| Fail::Msg(format!("job mem: {e}"));
    let cap = MemCap::parse(&p.pos[1]).map_err(bad)?;
    let admission = if p.flag("force_mem") { Admission::Forced } else { Admission::Checked };
    let rule = memcheck::SizeRule::of(&ctx.cfg);
    let why = match memcap::set_cap(&ctx.state, ctx.be()?, &JobId(j.id().to_string()), &cap, admission, rule, &who_am_i(p.val("by"))).map_err(bad)? {
        Outcome::Changed(line) => {
            println!("{}: {line}", j.id());
            return Ok(0);
        }
        Outcome::Refused(Refusal::Never(why) | Refusal::UnderUse(why)) => format!("{why}."),
        Outcome::Refused(Refusal::NoRoom(why)) => format!("{why}. Retry later, or raise it anyway with --force-mem."),
    };
    ctx.state.log_refusal("mem", j.str("project"), Some(j.id()), &why);
    Err(Fail::Msg(format!("job mem: refused: {why}")))
}

/// The log file `job prune` may delete for a record: the record's `log` only if it lies inside the state folder's `logs/`
/// (no `..` in it), else the log the runner writes for that id. The record's path outside is reported by the caller.
fn prunable_log(state: &crate::core::state::State, rec: &JobRecord) -> (std::path::PathBuf, Option<String>) {
    let own = state.log_path(rec.id());
    match rec.str("log").filter(|l| !l.is_empty()) {
        None => (own, None),
        Some(l) => {
            let p = std::path::PathBuf::from(l);
            let inside = p.starts_with(state.logs_dir()) && !p.components().any(|c| matches!(c, std::path::Component::ParentDir));
            if inside {
                (p, None)
            } else {
                (own, Some(format!("job prune: {}: log {l} is outside {}; left in place", rec.id(), state.logs_dir().display())))
            }
        }
    }
}

pub fn cmd_prune(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    // fallback: the mode is optional; status is the default
    let days: i64 = p.pos.first().map(|d| d.trim().parse().expect("validated at parse time")).unwrap_or(30);
    let cutoff = when::now() - days as f64 * 86400.0;
    // Under db.lock, so a `job run --after OLD` or a repoint cannot name a record while it is deleted.
    let _g = ctx.state.lock_db()?;
    let jobs = ctx.jobs()?;
    // a chain's records stay
    let needed: std::collections::HashSet<String> = jobs.iter().filter(|j| j.is_live() || j.state() == "held").flat_map(after_of).collect();
    let mut n = 0;
    for j in &jobs {
        // fallback: a job with no end time sorts as ended at 0, as Python; a record naming a live survivor stays, as it holds the GPU back
        if !j.is_live() && j.state() != "held" && !needed.contains(j.id()) && j.f64("ended").unwrap_or(0.0) < cutoff && survivors::alive(std::slice::from_ref(j))?.is_empty() {
            remove_file(&ctx.state.job_path(j.id()))?;
            let (log, outside) = prunable_log(&ctx.state, j);
            if let Some(m) = outside {
                eprintln!("{m}");
            }
            remove_file(&log)?;
            remove_file(&ctx.state.env_path(j.id()))?; // a job lost in a reboot kept its environment
            remove_file(&crate::run::memlog::series_path(ctx.state.dir(), j.id()))?;
            n += 1;
        }
    }
    println!("pruned {n} jobs older than {days} days");
    Ok(0)
}

/// `job du [-n N]`: measure the WSL folders now (the dashboard does this every 6 h) and list the N biggest.
pub fn cmd_du(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    // fallback: -n is optional; 30 lines is the default, as Python
    let n = p.int("n").unwrap_or(30);
    if n < 0 {
        return Err(Fail::Msg(format!("job du: -n must not be negative, not {n}")));
    }
    let n = n as usize;
    let store = crate::web::machine::Storage::system(ctx);
    let v = store.du_scan()?;
    println!("scanned in {} s ({} folders unreadable without root)", v["took"], v["unreadable"]);
    let mut rows: Vec<(&str, u64)> = v["entries"].as_array().expect("du_scan builds a list").iter().map(|e| (e[0].as_str().expect("path"), e[1].as_u64().expect("size"))).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1)); // stable, as Python's sorted by -size
    for (path, size) in rows.into_iter().take(n) {
        println!("{:8.1} GB  {path}", size as f64 / (1u64 << 30) as f64);
    }
    Ok(0)
}

/// `job features [--days N] [--json]`: how often each route, tab and sheet was used, the least used first, from the file the
/// dashboard writes (`web::usecount`).
pub fn cmd_features(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    use crate::web::usecount;
    let tz = crate::core::when::local_zone();
    let from = match p.int("days") {
        None => None,
        Some(n) => {
            if n < 1 {
                return Err(Fail::Msg(format!("job features: --days must be 1 or more, not {n}")));
            }
            let back = jiff::Span::new().try_days(n - 1).map_err(|e| Fail::Msg(format!("job features: --days {n}: {e}")))?;
            let today = usecount::day_of(crate::core::when::now(), &tz);
            Some(today.checked_sub(back).map_err(|e| Fail::Msg(format!("job features: --days {n}: {e}")))?)
        }
    };
    let path = ctx.state.dir().join(usecount::FILE);
    let Some(days) = usecount::read(&path).map_err(|e| Fail::Msg(format!("job features: {e}")))? else {
        return Err(Fail::Msg(format!("job features: nothing is counted yet: there is no {} (the dashboard writes it, at most once a minute)", path.display())));
    };
    let r = usecount::report(&days, from);
    // fallback: a period with no counted day has no first and last day
    let (first, last) = r.span.map(|(a, b)| (Some(a.to_string()), Some(b.to_string()))).unwrap_or((None, None));
    if p.flag("json") {
        println!("{}", serde_json::json!({"from": first, "to": last, "days_with_counts": r.days_with_counts, "rows": r.rows}));
        return Ok(0);
    }
    match (&first, &last) {
        (Some(a), Some(b)) => println!("{} days with counts, {a} to {b}; the dashboard writes at most once a minute, so this can lag by a minute", r.days_with_counts),
        _ => println!("no day with counts in this period"),
    }
    println!("{:>9}  {:>4}  {:<16}  key", "count", "days", "last");
    for row in &r.rows {
        let at = match row.last {
            Some(t) => crate::core::when::format_in(t as f64, &tz, "%Y-%m-%d %H:%M")?,
            None => "never".to_string(),
        };
        println!("{:>9}  {:>4}  {at:<16}  {}", row.count, row.days, row.key);
    }
    Ok(0)
}

/// `job perf-probe [--days N] [--json]`: what the dashboard page measured of itself, per day and build (`web::probe`).
pub fn cmd_perf_probe(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    use crate::web::probe;
    let tz = crate::core::when::local_zone();
    let from = match p.int("days") {
        None => None,
        Some(n) => {
            if n < 1 {
                return Err(Fail::Msg(format!("job perf-probe: --days must be 1 or more, not {n}")));
            }
            let back = jiff::Span::new().try_days(n - 1).map_err(|e| Fail::Msg(format!("job perf-probe: --days {n}: {e}")))?;
            let today = crate::web::usecount::day_of(crate::core::when::now(), &tz);
            Some(today.checked_sub(back).map_err(|e| Fail::Msg(format!("job perf-probe: --days {n}: {e}")))?)
        }
    };
    let path = ctx.state.dir().join(probe::FILE);
    let found = probe::read(&path).map_err(|e| Fail::Msg(format!("job perf-probe: {e}")))?;
    let none_yet = found.as_ref().is_none_or(|(lines, unreadable)| lines.is_empty() && *unreadable == 0);
    if none_yet && !p.flag("json") {
        println!("no summary has arrived yet in {} (an open dashboard page posts one a minute)", path.display());
        return Ok(0);
    }
    // fallback: no file yet is an empty record, which the JSON answer shows as no groups
    let (lines, unreadable) = found.unwrap_or_default();
    let groups = probe::report(&lines, from, &tz);
    if p.flag("json") {
        println!("{}", serde_json::json!({"unreadable_lines": unreadable, "groups": groups}));
        return Ok(0);
    }
    if unreadable > 0 {
        println!("{unreadable} unreadable lines left out");
    }
    if groups.is_empty() {
        println!("no summary in this period");
    }
    let num = |x: Option<f64>| match x {
        Some(x) => format!("{x:.1}"),
        None => "-".to_string(),
    };
    for g in &groups {
        let build = if g.build.is_empty() { "(none)" } else { &g.build[..g.build.len().min(8)] };
        println!("{}  build {build}  {:.1} visible min, {} summaries, {} sends lost", g.day, g.visible_min, g.summaries, g.lost);
        for (name, t) in &g.tabs {
            println!(
                "  {name:<9} at rest {:.0} s: long tasks {} ms/s, long frames {} ms/s (blocking {} ms/s), {} animations",
                t.rest_s, num(t.long_ms_per_s), num(t.loaf_ms_per_s), num(t.blocking_ms_per_s), num(t.animations)
            );
            if let Some(shares) = t.frame_shares {
                let parts: Vec<String> = probe::BUCKETS.iter().zip(shares).map(|(b, s)| format!("{b} ms {:.0}%", 100.0 * s)).collect();
                println!("            {} bursts, {} frames/s; gaps {}", t.bursts, num(t.fps), parts.join(", "));
            }
        }
        for (name, r) in &g.polls {
            println!("  {name:<19} {:.1}/min  {:.0} B/min  p50 {:.0} ms  p95 {:.0} ms  {} failed", r.per_min, r.bytes_per_min, r.p50_ms, r.p95_ms, r.bad);
        }
    }
    Ok(0)
}

/// `job mem-log [--days N] [--json]`: the admission decisions and memory kills (`run::memlog`), oldest first.
pub fn cmd_mem_log(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    use crate::run::memlog::{self, Line};
    let since = match p.int("days") {
        None => None,
        Some(n) if n < 1 => return Err(Fail::Msg(format!("job mem-log: --days must be 1 or more, not {n}"))),
        Some(n) => Some(when::now() - n as f64 * 86_400.0),
    };
    let found = memlog::read(ctx.state.dir()).map_err(|e| Fail::Msg(format!("job mem-log: {e}")))?;
    // fallback: no file yet is an empty log, said below
    let (mut lines, unreadable) = found.unwrap_or_default();
    lines.retain(|l| since.is_none_or(|s| l.t() >= s));
    if p.flag("json") {
        println!("{}", serde_json::json!({"unreadable_lines": unreadable, "lines": lines}));
        return Ok(0);
    }
    if unreadable > 0 {
        println!("{unreadable} unreadable lines left out");
    }
    if lines.is_empty() {
        println!("no decision or kill recorded in this period");
    }
    let tz = when::local_zone();
    let gb = crate::run::oom::gb;
    for l in &lines {
        let at = when::format_in(l.t(), &tz, "%Y-%m-%d %H:%M:%S")?;
        let (totals, jobs) = match l {
            Line::Decision(d) => {
                let n = &d.newcomer;
                println!(
                    "{at}  {} {} by {}{}: asks --mem {}, reserves {} ({}{}){}{}",
                    word(&d.decision),
                    d.id.as_deref().unwrap_or("-"), // fallback: a refused `job run` made no job, so it has no ID
                    word(&d.via),
                    d.rechecks.map(|n| format!(" after {n} re-checks")).unwrap_or_default(), // fallback: only an admission counts re-checks
                    n.mem_request.map(|b| gb(b.0)).unwrap_or_else(|| "-".into()), // fallback: a job with no --mem shows a dash
                    gb(n.reserve.0),
                    word(&n.reserve_source),
                    n.reserve_runs.map(|r| format!(", runs: {}", r.0)).unwrap_or_default(), // fallback: only history counts runs
                    if n.queued { ", --queue" } else { "" },
                    // fallback: most admissions pass no one
                    d.passed_head.as_ref().map(|h| format!(", passed {h}{}", if d.head_start_unknown { " (its start unknown)" } else { "" })).unwrap_or_default()
                );
                (Some(d.totals), &d.jobs)
            }
            Line::Kill(k) => {
                // fallback: a job the guard never read has no held peak
                println!("{at}  killed {} ({}), held at most {}", k.id, word(&k.limit), k.held_peak.map(|h| gb(h.0)).unwrap_or_else(|| "-".into()));
                (k.totals, &k.jobs)
            }
        };
        if let Some(t) = totals {
            println!("    cap {}, jobs hold {}, machine has {} free", gb(t.cap.0), gb(t.jobs_used.0), gb(t.avail.0));
        }
        for j in jobs {
            // fallback: a reading that failed shows a dash
            let held = j.held.map(|h| gb(h.0)).unwrap_or_else(|| "-".into());
            println!("    {}  {:.0} s  holds {held}, reserved {} ({}{}), counted {}", j.id, j.age_s, gb(j.reserved.0), word(&j.reserve_source), j.reserve_runs.map(|r| format!(", runs: {}", r.0)).unwrap_or_default(), gb(j.counted.0)); // fallback: only history counts runs
        }
    }
    Ok(0)
}

/// The word a unit variant is written as in the log.
fn word<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        other => unreachable!("a unit variant serialises as a string, not {other:?}"),
    }
}

/// `job serve [--host H] [--port P]`: the dashboard. Defaults come from the config (`host`, `port`); port 0 picks a free one
/// (the chosen address is printed).
pub fn cmd_serve(ctx: Ctx, p: &Parsed) -> Res<i32> {
    // fallback: --host is optional; the config host is the default
    let host = p.val("host").map(String::from).unwrap_or_else(|| ctx.cfg.host.clone());
    let port = match p.int("port") {
        None => ctx.cfg.port,
        Some(n) => u16::try_from(n).map_err(|_| Fail::Msg(format!("job serve: --port {n} is not a port number (0 to 65535)")))?,
    };
    if !crate::core::state::is_shadow() {
        // the state folder says which format it has and which version wrote it, so an older binary refuses it and names that version
        let run = crate::cli::versions::running(&ctx.cfg, &ctx.home).map_err(Fail::Msg)?;
        match crate::cli::versions::settle_dead_pending(&ctx.cfg, &ctx.home) {
            Ok(Some(m)) => eprintln!("job serve: {m}"),
            Ok(None) => {}
            Err(e) => eprintln!("job serve: cannot settle an unchecked switch: {e}"),
        }
        crate::core::versions::write_format(&ctx.cfg.state_dir, &run.tag.or(run.commit).unwrap_or_else(|| "a build from source".into()))?;  // fallback: a build with no marker is named by this phrase in the state format file
    }
    crate::web::server::serve(ctx, &host, port)
}

/// `job watch`: the queue watch's verdict now, printed; nothing is recorded or told.
pub fn cmd_watch(ctx: &Ctx) -> Res<i32> {
    let jobs = ctx.jobs()?;
    let tell_to = ctx.cfg.queue_watch_tell.as_deref();
    for c in crate::web::queue_watch::look(&ctx.cfg, &jobs.iter().collect::<Vec<_>>(), when::now())? {
        println!("{}: {}: {}", c.kind.title(), if c.findings.is_empty() { "no" } else { "yes" }, c.measured);
        for f in c.findings {
            let to = match &f.to {
                To::Owner(Some(session)) => format!("session {session}"),
                To::Owner(None) => "nobody (the job's record names no session)".to_string(),
                // fallback: with no `queue_watch_tell` the line says that nobody is told
                To::Watcher => tell_to.map_or_else(|| "nobody (queue_watch_tell is not set)".to_string(), String::from),
            };
            println!("  to {to}: {}", f.text);
        }
    }
    Ok(0)
}

/// `job memguard`: the long-running memory guard (its own process; Python's `cmd_memguard`).
pub fn cmd_memguard(ctx: &Ctx) -> Res<i32> {
    if crate::core::state::is_shadow() {
        return Err(Fail::Msg("job memguard: refused in shadow mode (read only): the guard freezes and thaws jobs".into()));
    }
    let be = ctx.be()?;
    eprintln!("job memguard: {}", ctx.choice()?.line());
    crate::run::memguard::main_loop(&ctx.state, be, crate::run::memlog::Limits::of(&ctx.cfg))?;
    Ok(0)
}

/// `job agent`: a local-model agent session (`agents::local_agent`).
pub fn cmd_agent(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    let need = |k: &str| p.val(k).map(String::from).ok_or_else(|| Fail::Msg(format!("job agent: --{k} is required (see job agent --help)")));
    let (endpoint, model) = (need("endpoint")?, need("model")?);
    let cwd = match p.val("cwd") {
        Some(c) => std::path::PathBuf::from(c),
        None => std::env::current_dir().map_err(|e| Fail::Msg(format!("job agent: no current folder: {e}")))?,
    };
    let cwd = cwd.canonicalize().map_err(|e| Fail::Msg(format!("job agent: {}: {e}", cwd.display())))?;
    let name = p.val("name").map(String::from).unwrap_or_else(|| cwd.file_name().map_or_else(|| "agent".into(), |n| n.to_string_lossy().into_owned())); // fallback: the folder's name, as the Map names a Claude session
    let task = p.pos.join(" ");
    if task.trim().is_empty() {
        return Err(Fail::Msg("job agent: give the task".into()));
    }
    let max_steps = usize::try_from(p.int("max_steps").unwrap_or(30)).map_err(|_| Fail::Msg("job agent: --max-steps must be 0 or more".into()))?; // fallback: 30 model calls per message
    let a = crate::agents::local_agent::Args { name, cwd, endpoint, model, task, once: p.flag("once"), max_steps };
    crate::agents::local_agent::run(&a, ctx.state.dir()).map_err(|e| Fail::Msg(format!("job agent: {e}")))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_deletes_only_logs_inside_the_state_folder() {
        // Review finding: prune removed the file a record's `log` named, wherever it was.
        let st = crate::core::state::State::new("/s/state");
        let rec = |log: &str| JobRecord::parse(&format!(r#"{{"id":"1217-120000-aa01","state":"done","log":"{log}"}}"#)).unwrap();
        let own = std::path::PathBuf::from("/s/state/logs/1217-120000-aa01.log");
        assert_eq!(prunable_log(&st, &rec("/s/state/logs/1217-120000-aa01.log")), (own.clone(), None));
        for outside in ["/old/state/logs/1217-120000-aa01.log", "/s/state/logs/../../etc/x", "/s/state/jobs/1217-120000-aa01.json", "rel/x.log"] {
            let (path, msg) = prunable_log(&st, &rec(outside));
            assert_eq!(path, own, "{outside}");
            assert!(msg.unwrap().contains(outside), "{outside}");
        }
        assert_eq!(prunable_log(&st, &JobRecord::parse(r#"{"id":"1217-120000-aa01","state":"done"}"#).unwrap()), (own, None));
    }

    #[test]
    fn chunked_bodies() {
        assert_eq!(dechunk("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"), Ok("hello world".to_string()));
        assert_eq!(dechunk("a;ext=1\r\n0123456789\r\n0\r\n\r\n"), Ok("0123456789".to_string()));
        assert!(dechunk("5\r\nhel").is_err());
        assert!(dechunk("zz\r\nx").is_err());
    }

    #[test]
    fn python_none_and_the_other_session_text() {
        assert_eq!(pystr(None), "None");
        assert_eq!(pystr(Some(&Value::Null)), "None");
        assert_eq!(pystr(Some(&serde_json::json!(-15))), "-15");
        assert_eq!(pystr(Some(&serde_json::json!(true))), "True");
    }

    #[test]
    fn only_a_refused_or_timed_out_connection_means_the_dashboard_is_down() {
        use std::io::{Error, ErrorKind::*};
        for k in [ConnectionRefused, TimedOut] {
            assert!(dashboard_is_down(&Error::from(k)), "{k:?}");
        }
        // EACCES, ENETUNREACH and EADDRNOTAVAIL (fix round 2 review, finding on commands.rs:518) are faults of the address
        for k in [PermissionDenied, NetworkUnreachable, AddrNotAvailable, HostUnreachable] {
            assert!(!dashboard_is_down(&Error::from(k)), "{k:?}");
        }
    }
}

#[cfg(test)]
mod peak_tests {
    use super::*;

    #[test]
    fn show_labels_the_held_peak_and_the_cgroup_peak_apart() {
        let j = JobRecord::parse(r#"{"id":"a","state":"done","held_peak":1073741824,"mem_peak":4294967296}"#).unwrap();
        let v = peaks_view(&j).expect("a view").to_string();
        assert!(v.contains(r#""held (anon + shmem; sizes the queue)":"1.0 GB""#), "{v}");
        assert!(v.contains(r#""cgroup memory.peak (with page cache; sizes nothing)":"4.0 GB""#), "{v}");
        assert!(peaks_view(&JobRecord::parse(r#"{"id":"a","state":"done","mem_peak":1}"#).unwrap()).is_none(), "no held peak: show as before");
    }
}
