//! The memory start check (job.py:1170-1438): how much a job needs, whether it fits now, and the wait until it does.
//! Who of several waiting jobs may start is `backfill`'s.

use super::backend::Backend;
use super::backfill::{self, Decision, Verdict, View};
use super::gpu::GpuProbe;
use super::oom::gb;
use super::platform;
use crate::core::record::{JobRecord, LIVE};
use crate::core::state::{all_jobs, DbGuard, State};
use crate::core::units::parse_size;
use crate::core::{when, Error, Result};
use std::time::Duration;

/// Need of a job with no `--mem` and no earlier run of the same command.
pub const NEED_DEFAULT: u64 = 2 << 30;
/// The same for a `--gpu` job (JAX preallocates and compiles).
pub const NEED_GPU_DEFAULT: u64 = 4 << 30;
/// The need is the largest peak of this many last ended runs of the same command in the same directory.
pub const NEED_RUNS: usize = 3;
/// A job started this recently may still grow: its need less what it holds is kept free for it.
pub const RESERVE_S: f64 = 120.0;
/// A job waiting for memory looks again this often.
pub const WAIT_S: u64 = 5;

/// Memory readings the check needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub avail: u64,
    pub total: u64,
    pub jobs_cap: u64,
    /// Memory held by the jobs slice, less what jobs whose command has not started hold.
    pub jobs_used: u64,
    /// Ids of the jobs whose command has started, has not ended and is not paused, sorted.
    pub running: Vec<String>,
    /// Names (else ids) of the started jobs that are paused, in id order. Their memory is resident, so `jobs_used` counts it.
    pub paused: Vec<String>,
}

/// The job's command has started: the runner sets `started` with the command, so a live job without it is still waiting
/// (for memory, another job, the GPU or a machine, paused or not) or its runner is starting up.
fn started(j: &JobRecord) -> bool {
    j.f64("started").is_some_and(|t| t != 0.0)
}

/// Read the machine and the jobs slice. Any unreadable number is an error.
/// What the runners of waiting jobs hold (about 0.1 GB each) does not count: counted, it would keep a job that needs the
/// whole cap waiting with nothing running, and every job queued behind it.
pub fn reading(be: &dyn Backend, jobs: &[JobRecord]) -> Result<Reading> {
    let (avail, total) = platform::mem_avail_total()?;
    let jobs_used = be.jobs_held()?.saturating_sub(waiting_held(be, jobs)?);
    let mut live: Vec<&JobRecord> = jobs.iter().filter(|j| j.is_live() && started(j)).collect();
    live.sort_by(|a, b| a.id().cmp(b.id()));
    let running = live.iter().filter(|j| j.state() != "paused").map(|j| j.id().to_string()).collect();
    // fallback: a job with no name is shown by its ID
    let paused = live.iter().filter(|j| j.state() == "paused").map(|j| j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id()).to_string()).collect();
    Ok(Reading { avail, total, jobs_cap: be.jobs_cap()?, jobs_used, running, paused })
}

/// Memory held by the live jobs whose command has not started. A cgroup that is gone holds nothing.
fn waiting_held(be: &dyn Backend, jobs: &[JobRecord]) -> Result<u64> {
    let mut tot = 0u64;
    for j in jobs.iter().filter(|j| j.is_live() && !started(j)) {
        let Some(cg) = j.str("cgroup").filter(|c| !c.is_empty()) else { continue };
        match be.cgroup_held(cg) {
            Ok(n) => tot += n,
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(tot)
}

/// The job's `--mem` in bytes (None: none, or 0). A text that is not a size is logged and counted as a fallback, then read as none.
pub fn mem_limit(rec: &JobRecord) -> Option<u64> {
    let s = rec.str("mem_limit")?;
    match parse_size(s) {
        Ok(n) => Some(n).filter(|n| *n > 0),
        Err(e) => {
            crate::core::fallback::used_once(rec.id(), "--mem of a job record", format!("{s:?}: {e}"), "no limit");
            None
        }
    }
}

/// The last `NEED_RUNS` ended runs with a recorded peak, same command and directory as `rec` (oldest first).
pub fn runs<'a>(rec: &JobRecord, jobs: &'a [JobRecord]) -> Vec<&'a JobRecord> {
    let mut v: Vec<&JobRecord> = jobs
        .iter()
        .filter(|j| {
            j.f64("mem_peak").is_some_and(|p| p != 0.0)
                && j.f64("ended").is_some_and(|e| e != 0.0)
                && !LIVE.contains(&j.state())
                && j.id() != rec.id()
                && j.get("cmd") == rec.get("cmd")
                && j.get("cwd") == rec.get("cwd")
        })
        .collect();
    // fallback: a job with no end time sorts first, as Python
    v.sort_by(|a, b| a.f64("ended").unwrap_or(0.0).total_cmp(&b.f64("ended").unwrap_or(0.0)));
    let n = v.len().saturating_sub(NEED_RUNS);
    v.split_off(n)
}

/// `(bytes, how the need was found)`: `--mem`; else the largest peak of the last runs of the same command and directory;
/// else the default for a GPU job or other job.
pub fn need(rec: &JobRecord, jobs: &[JobRecord]) -> (u64, String) {
    if rec.str("on").is_some_and(|o| !o.is_empty()) {
        return (super::on::ON_MEM, "an --on job holds only its ssh client here".into());
    }
    if let Some(n) = mem_limit(rec) {
        return (n, "--mem".into());
    }
    let r = runs(rec, jobs);
    if !r.is_empty() {
        // fallback: a past run without a memory peak counts as 0 in the estimate, as Python
        let peak = r.iter().map(|j| j.f64("mem_peak").unwrap_or(0.0) as u64).max().unwrap_or(0);
        return (peak, format!("its largest peak in the last {} run{}; set --mem to change", r.len(), if r.len() > 1 { "s" } else { "" }));
    }
    if rec.bool("gpu") == Some(true) {
        return (NEED_GPU_DEFAULT, format!("default {} for a GPU job; set --mem", gb(NEED_GPU_DEFAULT)));
    }
    (NEED_DEFAULT, format!("default {}; set --mem", gb(NEED_DEFAULT)))
}

/// Reason the job can never start because its need is above the jobs cap or the machine's memory, or None.
/// `--force-mem` does not skip this: such a job could only be killed.
pub fn never(r: &Reading, need: &(u64, String)) -> Option<String> {
    let (n, how) = need;
    if r.jobs_cap > 0 && *n > r.jobs_cap {
        return Some(format!("this job needs {} ({how}), so it can never fit under the {} cap", gb(*n), gb(r.jobs_cap)));
    }
    if r.total > 0 && *n > r.total {
        return Some(format!("this job needs {} ({how}), so it can never fit in the machine's {}", gb(*n), gb(r.total)));
    }
    None
}

/// Memory kept for jobs started in the last `RESERVE_S`: each one's need less what its cgroup holds now (not below 0).
/// `held_of` gives a cgroup's held memory; one that cannot be read counts as 0 held, which keeps its whole need reserved.
pub fn promised(jobs: &[JobRecord], skip: &str, now: f64, held_of: &dyn Fn(&str) -> Option<u64>) -> u64 {
    let mut tot = 0u64;
    for j in jobs {
        if let Some((_, n)) = claim(j, now).filter(|_| j.id() != skip) {
            tot += n;
            continue;
        }
        // fallback: a job with no start time is treated as just started
        if j.id() == skip || !matches!(j.state(), "running" | "paused") || now - j.f64("started").unwrap_or(0.0) > RESERVE_S {
            continue;
        }
        let need = j
            .f64("mem_need")
            .filter(|n| *n != 0.0)
            .map(|n| n as u64)
            .or_else(|| mem_limit(j))
            // fallback: a job with no past peak needs the default amount (documented)
            .unwrap_or(if j.bool("gpu") == Some(true) { NEED_GPU_DEFAULT } else { NEED_DEFAULT });
        // fallback: a job with no cgroup reading holds 0
        let held = j.str("cgroup").and_then(held_of).unwrap_or(0);
        tot += need.saturating_sub(held);
    }
    tot
}

/// `(when, bytes)` of a job let past the memory wait whose command has not started: all of it is kept for the job, as what
/// its runner holds is not counted. A job queued for the GPU reserves nothing.
pub fn claim(j: &JobRecord, now: f64) -> Option<(f64, u64)> {
    let at = j.f64("mem_admitted")?;
    if !j.is_live() || started(j) || j.state() == "queued" || now - at > RESERVE_S {
        return None;
    }
    Some((at, j.f64("mem_claim")? as u64))
}

/// Seconds a job was paused since its command started; pauses while it waited are not part of its run.
pub fn paused_in_run(j: &JobRecord) -> f64 {
    // fallback: a job never paused has no paused seconds
    j.f64("paused_sec").unwrap_or(0.0) - j.f64("paused_before_start").unwrap_or(0.0)
}

/// Plain-words reason there is too little memory to start the job now, or None. Room is the smaller of free memory and what
/// is left under the jobs cap, both less `kept` (what recently started jobs may still take). `force_mem` skips the check.
pub fn problem(rec: &JobRecord, r: &Reading, need: &(u64, String), kept: u64) -> Option<String> {
    if rec.bool("force_mem") == Some(true) || rec.str("on").is_some_and(|o| !o.is_empty()) {
        return None;
    }
    let (n, how) = need;
    let mut bits = Vec::new();
    if (r.avail as i128) - (kept as i128) < *n as i128 {
        bits.push(format!("free {}", gb(r.avail)));
    }
    if r.jobs_cap > 0 && (r.jobs_cap as i128) - (r.jobs_used as i128) - (kept as i128) < *n as i128 {
        bits.push(format!("jobs hold {} of their {} cap", gb(r.jobs_used), gb(r.jobs_cap)));
    }
    if bits.is_empty() {
        return None;
    }
    if kept > 0 {
        bits.push(format!("{} kept for jobs that just started", gb(kept)));
    }
    let mut held_by = if r.running.is_empty() { "no job is running".to_string() } else { format!("held by running {}", r.running.join(", ")) };
    if !r.paused.is_empty() {
        held_by.push_str(&format!("; held by paused {}", r.paused.join(", ")));
    }
    Some(format!("too little memory: {}; this job needs {} ({how}); {held_by}", bits.join(", "), gb(*n)))
}

/// The live jobs waiting for memory that came before this one, oldest first. Without backfill only the oldest may start.
pub fn waiters_ahead<'a>(rec: &JobRecord, jobs: &'a [JobRecord]) -> Vec<&'a JobRecord> {
    // fallback: a job with no launch time sorts by its submit time, as Python
    let key = |j: &JobRecord| (j.f64("launched").filter(|x| *x != 0.0).or(j.f64("submitted")).unwrap_or(0.0), j.id().to_string());
    let order = |a: &(f64, String), b: &(f64, String)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1));
    let me = key(rec);
    let mut v: Vec<&JobRecord> = jobs
        .iter()
        .filter(|j| j.get("mem_wait").is_some_and(|v| !v.is_null() && v.as_str() != Some("")) && j.is_live() && j.id() != rec.id() && order(&key(j), &me).is_lt())
        .collect();
    v.sort_by(|a, b| order(&key(a), &key(b)));
    v
}

fn set_wait(state: &State, id: &str, why: Option<&str>) -> Result<()> {
    let g = state.lock_db()?;
    let mut rec = state.read_job(id)?;
    let cur = rec.str("mem_wait").map(str::to_string);
    if cur.as_deref() == why || (why.is_some() && !rec.is_live()) {
        return Ok(());
    }
    match why {
        Some(w) => rec.set("mem_wait", w),
        None => {
            rec.remove("mem_wait");
        }
    }
    state.write_job(&g, &mut rec)
}

/// One look at the machine and the other jobs: may the job `me` start now? `gpu` is why the GPU may not be taken.
fn look(be: &dyn Backend, me: &JobRecord, need_v: &(u64, String), jobs: &[JobRecord], use_backfill: bool, gpu: Option<&str>) -> Result<Decision> {
    let r = reading(be, jobs)?;
    let now = when::now();
    let held_of = |cg: &str| match be.cgroup_held(cg) {
        Ok(n) => Ok(n),
        // a cgroup that is gone holds nothing
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => {
            crate::core::fallback::used_once(cg, "held memory of a cgroup", &e, "no job passes a waiting one");
            Err(e.to_string())
        }
    };
    let only = |verdict| Ok(Decision { verdict, reserve: None });
    if me.bool("force_mem") == Some(true) {
        return only(Verdict::Start { passed: None });
    }
    if use_backfill {
        return Ok(backfill::decide(me, need_v, jobs, &View { r: &r, now, held_of: &held_of, gpu }));
    }
    // fallback: an unreadable cgroup keeps its job's whole need reserved
    if let Some(why) = problem(me, &r, need_v, promised(jobs, me.id(), now, &|cg| held_of(cg).ok())) {
        return only(Verdict::Wait(why));
    }
    only(match waiters_ahead(me, jobs).first() {
        // fallback: a job with no name is shown by its ID
        Some(a) => Verdict::Wait(format!("next in line after {}, which waits for memory too", a.str("name").filter(|n| !n.is_empty()).unwrap_or(a.id()))),
        None => Verdict::Start { passed: None },
    })
}

/// Why the GPU may not be taken by a job that would pass, or None: nothing has it open. Read only when a GPU job is `me`
/// or ahead of it, as the reading runs `nvidia-smi`.
fn gpu_state(probe: &dyn GpuProbe, me: &JobRecord, jobs: &[JobRecord]) -> Option<String> {
    let asks = me.bool("gpu") == Some(true) || waiters_ahead(me, jobs).iter().any(|j| j.bool("gpu") == Some(true));
    if !asks {
        // not consulted for a CPU job; a GPU waiter that shows up between this and the claim does not pass
        return Some("the GPU's use was not read".into());
    }
    match super::gpu::users(probe, jobs) {
        Ok(u) if u.is_empty() => None,
        Ok(u) => Some(format!("the GPU is in use by {}", u.join("; "))),
        Err(e) => {
            crate::core::fallback::used_once("backfill", "GPU check", &e, "no GPU job passes a waiting one");
            Some(format!("the GPU's use cannot be read: {e}"))
        }
    }
}

/// Keep the head's start on its record, unless an earlier one is there.
fn reserve(state: &State, g: &DbGuard, reserve: &Option<(String, f64)>) -> Result<()> {
    let Some((head, at)) = reserve else { return Ok(()) };
    let Some(mut rec) = state.read_job_opt(head)? else { return Ok(()) };
    if rec.is_live() && rec.f64("backfill_start").is_none_or(|kept| *at < kept) {
        rec.set("backfill_start", *at);
        state.write_job(g, &mut rec)?;
    }
    Ok(())
}

/// Let the job past the wait, if a fresh look under `db.lock` still says so, and record its claim: two waiters that look at
/// once must not both take the same memory.
fn admit(state: &State, be: &dyn Backend, id: &str, need_v: &(u64, String), gpu: Option<&str>) -> Result<Verdict> {
    let g = state.lock_db()?;
    let jobs = all_jobs(state)?.jobs;
    let decision = look(be, &state.read_job(id)?, need_v, &jobs, true, gpu)?;
    reserve(state, &g, &decision.reserve)?;
    if let Verdict::Start { passed } = &decision.verdict {
        let mut me = state.read_job(id)?;
        me.remove("mem_wait");
        me.remove("backfill_start");
        me.set("mem_admitted", when::now());
        me.set("mem_claim", need_v.0);
        if let Some(p) = passed {
            me.set("backfill_past", p.id.clone());
            me.set("backfill_note", backfill::passed_note(&p.name));
        }
        state.write_job(&g, &mut me)?;
    }
    Ok(decision.verdict)
}

/// In the job's runner, before the GPU queue and the command: wait (state `waiting`, the reason in `mem_wait`) while
/// there is too little room or an older job waits for memory (with `use_backfill`, a job that ends in time passes one that
/// cannot start). Returns the need (bytes) to record, or None if a stop arrived.
#[allow(clippy::too_many_arguments)]
pub fn wait_for_memory(state: &State, be: &dyn Backend, probe: &dyn GpuProbe, id: &str, rec: &JobRecord, use_backfill: bool, stopped: &dyn Fn() -> bool, pause: Duration) -> Result<Option<u64>> {
    let mut jobs = all_jobs(state)?.jobs;
    let need_v = need(rec, &jobs);
    let mut waited = false;
    loop {
        if stopped() {
            return Ok(None);
        }
        // the record as it is now (a pause shows there); `force_mem` is the caller's
        // fallback: a record missing from the scan is judged as the runner read it at its start
        let me = jobs.iter().find(|j| j.id() == id).unwrap_or(rec);
        // read before the lock: it can take seconds
        let gpu = if use_backfill { gpu_state(probe, me, &jobs) } else { None };
        let decision = look(be, me, &need_v, &jobs, use_backfill, gpu.as_deref())?;
        if decision.reserve.is_some() {
            reserve(state, &state.lock_db()?, &decision.reserve)?;
        }
        let mut verdict = decision.verdict;
        if use_backfill && rec.bool("force_mem") != Some(true) && matches!(verdict, Verdict::Start { .. }) {
            verdict = admit(state, be, id, &need_v, gpu.as_deref())?;
        }
        let why = match verdict {
            Verdict::Start { .. } => break,
            Verdict::Wait(why) => why,
        };
        if !waited {
            state.update_job(id, |r| r.set("state", "waiting"))?;
            waited = true;
        }
        set_wait(state, id, Some(&why))?;
        std::thread::sleep(pause);
        jobs = all_jobs(state)?.jobs;
    }
    if waited {
        set_wait(state, id, None)?;
    }
    Ok(if stopped() { None } else { Some(need_v.0) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    fn reading_of(avail: u64, used: u64, cap: u64) -> Reading {
        Reading { avail, total: 64 << 30, jobs_cap: cap, jobs_used: used, running: vec![], paused: vec![] }
    }

    #[test]
    fn need_prefers_mem_then_history_then_default() {
        let rec = j(r#"{"id":"b","state":"starting","cmd":"x","cwd":"/w","mem_limit":"3G"}"#);
        assert_eq!(need(&rec, &[]), (3 << 30, "--mem".into()));
        let rec = j(r#"{"id":"b","state":"starting","cmd":"x","cwd":"/w"}"#);
        let hist = [
            j(r#"{"id":"a1","state":"done","cmd":"x","cwd":"/w","mem_peak":1000,"ended":1.0}"#),
            j(r#"{"id":"a2","state":"done","cmd":"x","cwd":"/w","mem_peak":5000,"ended":2.0}"#),
            j(r#"{"id":"a3","state":"done","cmd":"x","cwd":"/w","mem_peak":3000,"ended":3.0}"#),
            j(r#"{"id":"a4","state":"done","cmd":"x","cwd":"/w","mem_peak":2000,"ended":4.0}"#),
            j(r#"{"id":"o","state":"done","cmd":"other","cwd":"/w","mem_peak":9999,"ended":5.0}"#),
            j(r#"{"id":"r","state":"running","cmd":"x","cwd":"/w","mem_peak":9999,"ended":5.0}"#),
        ];
        // last 3 ended runs of the same command: a2, a3, a4 -> largest peak 5000
        let (n, how) = need(&rec, &hist);
        assert_eq!(n, 5000);
        assert!(how.contains("last 3 runs"), "{how}");
        assert_eq!(need(&rec, &[]), (NEED_DEFAULT, "default 2.0 GB; set --mem".into()));
        let g = j(r#"{"id":"b","state":"starting","cmd":"x","cwd":"/w","gpu":true}"#);
        assert_eq!(need(&g, &[]).0, NEED_GPU_DEFAULT);
    }

    #[test]
    fn an_on_job_holds_only_its_ssh_client_and_skips_the_check() {
        // job.py 38ab811 test_mem_checks_skip_an_on_job: --mem 999G on a cluster machine is not a PC memory need
        let rec = j(r#"{"id":"b","state":"starting","cmd":"ssh node1 x","cwd":"/w","mem_limit":"999G","on":"node1"}"#);
        let n = need(&rec, &[]);
        assert_eq!(n.0, 100 << 20);
        assert_eq!(never(&reading_of(1, 0, 12 << 30), &n), None);
        assert_eq!(problem(&rec, &reading_of(0, 12 << 30, 12 << 30), &n, 0), None);
        let local = j(r#"{"id":"b","state":"starting","cmd":"x","cwd":"/w","mem_limit":"999G"}"#);
        assert_eq!(need(&local, &[]).0, 999 << 30, "a local job is unchanged");
    }

    #[test]
    fn never_names_the_limit() {
        let r = reading_of(60 << 30, 0, 12 << 30);
        assert_eq!(
            never(&r, &(13 << 30, "--mem".into())).unwrap(),
            "this job needs 13.0 GB (--mem), so it can never fit under the 12.0 GB cap"
        );
        let r = Reading { avail: 1, total: 8 << 30, jobs_cap: 0, jobs_used: 0, running: vec![], paused: vec![] };
        assert!(never(&r, &(9 << 30, "x".into())).unwrap().contains("in the machine's 8.0 GB"));
        assert!(never(&reading_of(1, 0, 12 << 30), &(12 << 30, "x".into())).is_none());
    }

    #[test]
    fn problem_uses_the_smaller_room_and_the_reserve() {
        let rec = j(r#"{"id":"b","state":"starting"}"#);
        let need2 = (2u64 << 30, "default 2.0 GB; set --mem".to_string());
        assert_eq!(problem(&rec, &reading_of(30 << 30, 1 << 30, 12 << 30), &need2, 0), None);
        let w = problem(&rec, &reading_of(1 << 30, 1 << 30, 12 << 30), &need2, 0).unwrap();
        assert_eq!(w, "too little memory: free 1.0 GB; this job needs 2.0 GB (default 2.0 GB; set --mem); no job is running");
        let w = problem(&rec, &reading_of(30 << 30, 11 << 30, 12 << 30), &need2, 1 << 30).unwrap();
        assert_eq!(
            w,
            "too little memory: jobs hold 11.0 GB of their 12.0 GB cap, 1.0 GB kept for jobs that just started; this job needs 2.0 GB (default 2.0 GB; set --mem); no job is running"
        );
        let forced = j(r#"{"id":"b","state":"starting","force_mem":true}"#);
        assert_eq!(problem(&forced, &reading_of(0, 12 << 30, 12 << 30), &need2, 0), None);
    }

    #[test]
    fn promised_reserves_the_unheld_part_of_recent_jobs() {
        let now = 1000.0;
        let jobs = [
            j(r#"{"id":"a","state":"running","started":950.0,"mem_need":4000,"cgroup":"/a"}"#), // recent: 4000 - 1500
            j(r#"{"id":"b","state":"running","started":100.0,"mem_need":4000,"cgroup":"/b"}"#), // old: ignored
            j(r#"{"id":"c","state":"running","started":990.0,"mem_limit":"1K","cgroup":"/c"}"#), // 1024 - 9000 -> 0
            j(r#"{"id":"d","state":"running","started":990.0,"cgroup":"/gone"}"#),               // default 2 GB, unreadable held
            j(r#"{"id":"s","state":"running","started":990.0,"mem_need":777}"#),                  // skipped by id
        ];
        let held = |cg: &str| match cg {
            "/a" => Some(1500),
            "/c" => Some(9000),
            _ => None,
        };
        assert_eq!(promised(&jobs, "s", now, &held), 2500 + NEED_DEFAULT);
    }

    #[test]
    fn only_started_jobs_memory_counts_and_an_unreadable_waiter_is_an_error() {
        let be = crate::run::fake::Fake::new();
        be.set_used(1000);
        let jobs = [
            j(r#"{"id":"w","state":"waiting","cgroup":"/w"}"#),
            j(r#"{"id":"r","state":"running","started":5.0,"cgroup":"/r"}"#),
            j(r#"{"id":"p","state":"paused","started":5.0,"cgroup":"/p"}"#),
            j(r#"{"id":"d","state":"done","cgroup":"/d"}"#),
        ];
        be.cg_held.lock().unwrap().extend([("/w".to_string(), 100), ("/r".to_string(), 600), ("/p".to_string(), 200), ("/d".to_string(), 50)]);
        let r = reading(&be, &jobs).unwrap();
        assert_eq!((r.jobs_used, r.running, r.paused), (900, vec!["r".to_string()], vec!["p".to_string()]));
        be.unreadable.lock().unwrap().insert("/w".into());
        assert!(reading(&be, &jobs).unwrap_err().to_string().contains("unreadable"));
    }

    #[test]
    fn only_the_oldest_waiter_may_start() {
        let me = j(r#"{"id":"m","state":"starting","submitted":50.0}"#);
        let jobs = [
            j(r#"{"id":"w2","state":"waiting","mem_wait":"x","submitted":30.0}"#),
            j(r#"{"id":"w1","state":"waiting","mem_wait":"x","submitted":10.0,"name":"first"}"#),
            j(r#"{"id":"late","state":"waiting","mem_wait":"x","submitted":90.0}"#),
            j(r#"{"id":"done","state":"done","mem_wait":"x","submitted":1.0}"#),
        ];
        assert_eq!(waiters_ahead(&me, &jobs).iter().map(|j| j.id()).collect::<Vec<_>>(), ["w1", "w2"]);
        assert!(waiters_ahead(&me, &jobs[2..]).is_empty());
    }

    #[test]
    fn a_waiter_is_told_that_paused_jobs_hold_memory_as_paused() {
        let be = crate::run::fake::Fake::new();
        be.set_used(11 << 30);
        let jobs = [
            j(r#"{"id":"r","state":"running","started":5.0,"cgroup":"/r"}"#),
            j(r#"{"id":"p1","name":"gate","state":"paused","started":5.0,"cgroup":"/p"}"#),
            j(r#"{"id":"p2","state":"paused","started":5.0,"cgroup":"/q"}"#),
        ];
        let rec = j(r#"{"id":"b","state":"starting"}"#);
        let need = (2u64 << 30, "--mem".to_string());
        let r = reading(&be, &jobs).unwrap();
        assert_eq!(r.jobs_used, 11 << 30, "paused memory is resident: it still counts against the cap");
        let w = problem(&rec, &Reading { avail: 30 << 30, ..r }, &need, 0).unwrap();
        assert!(w.ends_with("; held by running r; held by paused gate, p2"), "{w}");
        let r = reading(&be, &jobs[1..]).unwrap();
        let w = problem(&rec, &Reading { avail: 30 << 30, ..r }, &need, 0).unwrap();
        assert!(w.ends_with("; no job is running; held by paused gate, p2"), "{w}");
    }
}
