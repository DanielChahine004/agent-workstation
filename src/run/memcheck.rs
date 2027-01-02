//! The memory start check (job.py:1170-1438): how much a job needs, whether it fits now, and the wait until it does.
//! Who of several waiting jobs may start is `backfill`'s.

use super::backend::Backend;
use super::backfill::{self, Decision, Verdict, View};
use super::gpu::GpuProbe;
use super::oom::gb;
use super::platform;
use crate::core::config::Config;
use crate::core::record::{JobRecord, LIVE};
use super::jobscan::runner_jobs;
use crate::core::state::{DbGuard, State};
use crate::core::units::parse_size;
use crate::core::{when, Error, Result};
use super::memlog;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Need of a job with no `--mem` and no earlier run of the same command.
pub const NEED_DEFAULT: u64 = 2 << 30;
/// The same for a `--gpu` job (JAX preallocates and compiles).
pub const NEED_GPU_DEFAULT: u64 = 4 << 30;
/// The need is the largest peak of this many last ended runs of the same command in the same directory.
pub const NEED_RUNS: usize = 3;
/// With [`SizeRule::History`]: the need is the largest held peak of this many last `done` runs ... (also the window of the
/// ended runs whose peak is a lower bound on the reservation, however they ended).
pub const HISTORY_RUNS: usize = 5;
/// History takes a reservation below `--mem` only on this many `done` runs of the same command and directory.
pub const HISTORY_LOWER_RUNS: usize = 2;
/// ... times this ...
pub const HISTORY_MARGIN: f64 = 1.25;
/// ... and at least this (never above `--mem`).
pub const HISTORY_FLOOR: u64 = 256 << 20;
/// Job names that say nothing about the command, so runs are not matched by them (nor by a name that starts with a quote).
pub const GENERIC_NAMES: [&str; 11] = ["run.sh", "t.sh", "timed.sh", "bash", "sh", "python", "python3", "for", "true", "test", "env"];
/// A job started this recently may still grow: its need less what it holds is kept free for it.
pub const RESERVE_S: f64 = 120.0;
/// A job that runs longer than [`RESERVE_S`], or is paused that long, is kept at this times the most it has held so far in
/// this run, never above its reservation. Lowered from 1.5 on 2 Jan 2027, when the median wait of local jobs had risen from
/// 70 s to 1,171 s: replayed on three recorded nights and that day, this gives mean waits of 7, 12, 8 and 11 min against
/// 12, 18, 10 and 28, with no kill at the cap on recorded memory under either.
pub const PEAK_KEEP_FACTOR: f64 = 1.1;
/// A job waiting for memory looks again this often.
pub const WAIT_S: u64 = 5;

/// Memory a job held at once: `anon + shmem`, what admission and the guard count. Not the cgroup's `memory.peak`
/// (`mem_peak` on a record), which also counts page cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HeldBytes(pub u64);

/// Record key of the largest [`HeldBytes`] the memory guard sampled.
pub const HELD_PEAK_KEY: &str = "held_peak";

/// What a job may come to hold (record key [`MEM_NEED_KEY`]): `--mem`, else the older estimate. History never lowers it. The
/// guard reckons with it what jobs just thawed may still take; its thaw test goes by admission's [`Figure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatedNeed(pub u64);

/// What admission counts a waiting or just-started job at (record key [`MEM_RESERVE_KEY`]), sized by what past runs held.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Reservation(pub u64);

/// Record key of the [`StatedNeed`].
pub const MEM_NEED_KEY: &str = "mem_need";
/// Record key of the [`Reservation`] of a started job.
pub const MEM_RESERVE_KEY: &str = "mem_reserve";
/// Record key of the phrase saying why history sized the reservation.
pub const MEM_RESERVE_WHY_KEY: &str = "mem_reserve_why";

/// Record key of the [`RunCount`] a history reservation rests on.
pub const MEM_RESERVE_RUNS_KEY: &str = "mem_reserve_runs";

/// How many past runs a reservation from history rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunCount(pub u32);

/// Where a reservation came from, and for one from history on how many runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReserveBasis {
    pub source: ReserveSource,
    pub runs: Option<RunCount>,
}

impl From<ReserveSource> for ReserveBasis {
    /// A source that rests on no count of runs.
    fn from(source: ReserveSource) -> ReserveBasis {
        ReserveBasis { source, runs: None }
    }
}

/// How a job's reservation is found: from what past runs held (config `reserve_from_history`), or the older rule alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeRule {
    History,
    Today,
}

impl SizeRule {
    pub fn of(cfg: &Config) -> SizeRule {
        if cfg.reserve_from_history { SizeRule::History } else { SizeRule::Today }
    }
}

/// The largest held memory the guard sampled for the job; None on a record without one.
pub fn held_peak(j: &JobRecord) -> Option<HeldBytes> {
    j.f64(HELD_PEAK_KEY).filter(|p| *p > 0.0).map(|p| HeldBytes(p as u64))
}

/// Which reading a [`MemNeed`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedSource {
    /// `held_peak`: memory held, without page cache.
    HeldPeak,
    /// The cgroup's `memory.peak` (page cache included), for a run with no held peak.
    CgroupPeak,
    /// The cgroup's `memory.peak` of a run killed for memory: the last 1 s sample can be far below what it grew to.
    KilledPeak,
}

/// What a run is known to have needed. Every hint, advice and estimate that sizes by a past run takes it from here
/// (tests/lint.rs refuses another read of `mem_peak`). Held memory is never clamped: above the cap, the job cannot fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemNeed {
    pub bytes: u64,
    pub source: NeedSource,
}

/// The held peak, else the cgroup peak (a fallback, counted each time; [`say_cgroup_peak`] says it where it decided
/// something), a cgroup peak
/// never above `ceiling` (its page cache can exceed what is admissible); None: neither.
pub fn held_or_peak(held: Option<HeldBytes>, peak: Option<u64>, ceiling: Option<MemCeiling>) -> Option<MemNeed> {
    let (bytes, source) = match (held, peak) {
        (Some(HeldBytes(h)), _) => (h, NeedSource::HeldPeak),
        (None, Some(p)) => {
            crate::core::fallback::counted(1);
            // fallback: no ceiling was read (admissible logs why), so nothing clamps
            (ceiling.map_or(p, |MemCeiling(c)| p.min(c)), NeedSource::CgroupPeak)
        }
        (None, None) => return None,
    };
    Some(MemNeed { bytes, source })
}

fn recorded_peak(j: &JobRecord) -> Option<u64> {
    j.f64("mem_peak").filter(|p| *p > 0.0).map(|p| p as u64) // the accessor's read
}

/// The run ended by a memory kill, at its own limit or the jobs cap (a record of an older runner says so in its note only).
fn memory_killed(j: &JobRecord) -> bool {
    let cause = crate::core::exit_cause::ExitCause::OutOfMemory.words();
    j.str(crate::core::exit_cause::KEY) == Some(cause.as_str()) || j.str("note").is_some_and(|n| n.starts_with(super::oom::OOM_NOTE))
}

/// The cgroup peak of a run killed for memory, else [`held_or_peak`] of the record.
pub fn mem_need(j: &JobRecord, ceiling: Option<MemCeiling>) -> Option<MemNeed> {
    if let (true, Some(bytes)) = (memory_killed(j), recorded_peak(j)) {
        return Some(MemNeed { bytes, source: NeedSource::KilledPeak });
    }
    held_or_peak(held_peak(j), recorded_peak(j), ceiling)
}

/// What the fallback decided. Each says its own line: a runner that said it at admission still says it in its kill note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackUse {
    /// The reservation and the guard's figure.
    Estimate,
    /// The `job run` warning.
    Hint,
    KillNote,
}

/// The line said when the cgroup peak of `n` records decided `used_in`, once per use and command.
pub fn say_cgroup_peak(n: usize, used_in: FallbackUse) {
    let records = if n == 1 { "1 record has".to_string() } else { format!("{n} records have") };
    crate::core::fallback::say_once(&format!("{used_in:?}"), "memory need of a run", format!("{records} no held_peak"), "mem_peak, which counts page cache");
}

/// A held peak is a sample, so what is sized from it gets a margin and a floor.
fn margined(held: u64) -> u64 {
    ((held as f64 * HISTORY_MARGIN) as u64).max(HISTORY_FLOOR)
}

/// What to reserve for `need`: a held one [`margined`], the margin alone never taking it above `ceiling`.
fn estimate_of(need: MemNeed, ceiling: Option<MemCeiling>) -> u64 {
    if need.source != NeedSource::HeldPeak {
        return need.bytes;
    }
    let want = margined(need.bytes);
    // fallback: no ceiling was read (admissible logs why), so nothing caps the margin
    ceiling.map_or(want, |MemCeiling(c)| want.min(c.max(need.bytes)))
}

/// `outcome` of the largest `value` of the [`mem_need`]s of `runs`, with that need. Where the runs that are no fallback would
/// give another outcome alone, the fallback is said.
pub fn sized_by<T: PartialEq>(used_in: FallbackUse, runs: &[&JobRecord], ceiling: Option<MemCeiling>, value: impl Fn(MemNeed) -> u64, outcome: impl Fn(Option<u64>) -> T) -> (T, Option<MemNeed>) {
    let needs: Vec<MemNeed> = runs.iter().filter_map(|j| mem_need(j, ceiling)).collect();
    let winner = needs.iter().copied().max_by_key(|n| value(*n));
    let result = outcome(winner.map(&value));
    let fell = needs.iter().filter(|n| n.source == NeedSource::CgroupPeak).count();
    if fell > 0 && outcome(needs.iter().filter(|n| n.source != NeedSource::CgroupPeak).map(|n| value(*n)).max()) != result {
        say_cgroup_peak(fell, used_in);
    }
    (result, winner)
}

/// `.worktrees/REPO/NAME` in a path or command, as the main checkout `REPO`.
fn main_checkout(text: &str) -> std::borrow::Cow<'_, str> {
    static WORKTREE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    WORKTREE.get_or_init(|| regex::Regex::new(r#"/\.worktrees/([^/\s'"]+)/[^/\s'"]+"#).expect("a fixed pattern")).replace_all(text, "/$1")
}

/// The project of a record, a worktree counted as its main checkout.
fn project_of(j: &JobRecord) -> Option<String> {
    // fallback: a record with no folder is no worktree; its stored project stands
    let cwd = j.str("cwd").unwrap_or("");
    if let Some((_, rest)) = cwd.split_once("/.worktrees/") {
        return rest.split('/').next().map(String::from);
    }
    j.str("project").filter(|p| !p.is_empty()).map(String::from)
}

/// The job's name, when it says which command this is.
fn telling_name(j: &JobRecord) -> Option<&str> {
    j.str("name").filter(|n| !n.is_empty() && !n.starts_with(['"', '\'']) && !GENERIC_NAMES.contains(n))
}

/// A past run [`history`] may size a job from. An --on job's peak is its ssh client's.
pub(crate) fn sizes_history(j: &JobRecord) -> bool {
    j.state() == "done" && held_peak(j).is_some() && j.str("on").is_none_or(str::is_empty)
}

/// Runs with the same command and directory, a worktree counted as its main checkout.
pub(crate) fn command_key(j: &JobRecord) -> Option<(String, String)> {
    Some((main_checkout(j.str("cmd")?).into_owned(), main_checkout(j.str("cwd")?).into_owned()))
}

/// Runs of the same project and telling job name.
pub(crate) fn named_key(j: &JobRecord) -> Option<(String, String)> {
    Some((project_of(j)?, telling_name(j)?.to_string()))
}

/// A past run [`runs`] may count, for a job with the same `cmd` and `cwd`.
pub(crate) fn sizes_runs(j: &JobRecord) -> bool {
    (held_peak(j).is_some() || recorded_peak(j).is_some()) && j.f64("ended").is_some_and(|e| e != 0.0) && !LIVE.contains(&j.state())
}

/// A past run whose peak is a lower bound on a reservation: any way it ended. An --on job's peak is its ssh client's.
pub(crate) fn sizes_floor(j: &JobRecord) -> bool {
    sizes_runs(j) && j.str("on").is_none_or(str::is_empty)
}

/// What past runs like a job say about its memory.
struct History<'a> {
    done: Option<DonePeak>,
    /// The last [`HISTORY_RUNS`] like runs that have a peak, however they ended.
    ended: Vec<&'a JobRecord>,
}

/// The largest held peak of the last [`HISTORY_RUNS`] like `done` runs that have one.
struct DonePeak {
    held: HeldBytes,
    runs: usize,
    /// The runs ran this command text (so these arguments) in this directory, not only under this job name.
    same_command: bool,
}

/// The last [`HISTORY_RUNS`] of `past` like `rec`, and whether they are like by command: of the same command and directory,
/// else of the same project and job name. A worktree counts as its main checkout.
fn last_like<'a>(rec: &JobRecord, past: &[&'a JobRecord]) -> (Vec<&'a JobRecord>, bool) {
    let like = |key: &dyn Fn(&JobRecord) -> Option<(String, String)>| -> Vec<&'a JobRecord> {
        // fallback: a job without the fields of this key matches no run by it
        let Some(mine) = key(rec) else { return Vec::new() };
        past.iter().copied().filter(|j| key(j).as_ref() == Some(&mine)).collect()
    };
    let mut same = like(&command_key);
    let same_command = !same.is_empty();
    if !same_command {
        same = like(&named_key);
    }
    // fallback: a job with no end time sorts first, as `runs`
    same.sort_by(|a, b| a.f64("ended").unwrap_or(0.0).total_cmp(&b.f64("ended").unwrap_or(0.0)));
    let older = same.len().saturating_sub(HISTORY_RUNS);
    (same.split_off(older), same_command)
}

/// A `--mem` over this many times the largest memory the job's last runs held is said at `job run`.
pub const OVER_ASK: u64 = 2;

/// A `--mem` found to be over [`OVER_ASK`] times what the last runs of the same command held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverAsk {
    pub asked: u64,
    /// The largest held peak of the last runs, and how many runs that is of.
    pub peak: HeldBytes,
    pub runs: usize,
    /// The `--mem` value that would do, as [`crate::run::oom::mem_suggest`] writes it.
    pub enough: String,
}

impl OverAsk {
    /// The line `job run` says.
    pub fn line(&self) -> String {
        let gb = crate::run::oom::gb;
        let runs = if self.runs == 1 { "its last run".to_string() } else { format!("its last {} runs", self.runs) };
        format!("job run: --mem {} is over {OVER_ASK} times the most {runs} held ({}); --mem {} would do, and a smaller ask lets waiting jobs start sooner", gb(self.asked), gb(self.peak.0), self.enough)
    }
}

/// Whether the `--mem` of `rec` is over [`OVER_ASK`] times the largest held peak of the last [`HISTORY_RUNS`] ended runs of the
/// same command and directory, and by at least what the advised value would free. None without `--mem`, without such a run, and
/// for an `--on` job (its memory is the cluster machine's). On 2 Jan 2027 jobs asked 2.7 times what they held, and the queue
/// reserves the whole ask for a job's first minutes.
pub fn over_ask(rec: &JobRecord, jobs: &[JobRecord]) -> Option<OverAsk> {
    if rec.str("on").is_some_and(|o| !o.is_empty()) {
        return None;
    }
    let asked = mem_limit(rec)?;
    let ended: Vec<&JobRecord> = jobs.iter().filter(|j| j.id() != rec.id() && sizes_floor(j)).collect();
    let (like, same_command) = last_like(rec, &ended);
    if !same_command {
        return None;
    }
    let peak = like.iter().filter_map(|j| held_peak(j)).max()?;
    let enough = crate::run::oom::mem_suggest(peak.0);
    // the advised value must itself be a smaller ask: a peak of a few MB advises 0.5G, which says nothing against --mem 0.5G
    let enough_bytes = parse_size(&enough).ok()?; // fallback: none: mem_suggest writes a size parse_size reads; an unreadable one says nothing
    (asked > OVER_ASK * peak.0 && asked > enough_bytes).then(|| OverAsk { asked, peak, runs: like.iter().filter(|j| held_peak(j).is_some()).count(), enough })
}

fn history<'a>(rec: &JobRecord, jobs: &'a [JobRecord]) -> History<'a> {
    let past: Vec<&JobRecord> = jobs.iter().filter(|j| j.id() != rec.id()).collect();
    let done: Vec<&JobRecord> = past.iter().copied().filter(|j| sizes_history(j)).collect();
    let (done, same_command) = last_like(rec, &done);
    let done = done.iter().filter_map(|j| held_peak(j)).max().map(|held| DonePeak { held, runs: done.len(), same_command });
    let ended: Vec<&JobRecord> = past.into_iter().filter(|j| sizes_floor(j)).collect();
    History { done, ended: last_like(rec, &ended).0 }
}

/// Why history sized a reservation, as the job's record keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationWhy {
    pub line: String,
    pub runs: RunCount,
}

fn why_of(rec: &JobRecord, need: &(Reservation, String, ReserveBasis)) -> Option<ReservationWhy> {
    let (Reservation(n), how, ReserveBasis { source, runs }) = need;
    if *source != ReserveSource::History {
        return None;
    }
    // fallback: the words for a job with no --mem
    let limit = mem_limit(rec).map_or_else(|| "no --mem limit".to_string(), |l| format!("limit {}", gb(l)));
    Some(ReservationWhy { line: format!("reserves {} ({how}); {limit}", gb(*n)), runs: runs.expect("a history reservation counts its runs") })
}

/// What history sized a job at and why, or None when history does not size it.
pub fn reservation_why(rec: &JobRecord, jobs: &[JobRecord], rule: SizeRule, ceiling: Option<MemCeiling>) -> Option<ReservationWhy> {
    why_of(rec, &need_from(rec, jobs, rule, ceiling))
}

/// Put `why` on the record, or take an earlier one off it.
pub fn record_why(rec: &mut JobRecord, why: Option<&ReservationWhy>) {
    match why {
        Some(w) => {
            rec.set(MEM_RESERVE_WHY_KEY, w.line.as_str());
            rec.set(MEM_RESERVE_RUNS_KEY, w.runs.0);
        }
        None => {
            rec.remove(MEM_RESERVE_WHY_KEY);
            rec.remove(MEM_RESERVE_RUNS_KEY);
        }
    }
}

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
    /// Names (else ids) of the started jobs that are paused, in id order. What they hold is part of `jobs_used`.
    pub paused: Vec<String>,
    /// What those paused jobs hold.
    pub paused_held: HeldBytes,
}

impl Reading {
    /// The most a job can be admitted with here ([`MemCeiling`]).
    pub fn ceiling(&self) -> Option<MemCeiling> {
        MemCeiling::of(self.jobs_cap, self.total)
    }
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
    let (avail, total) = (be.mem_avail()?, platform::mem_avail_total()?.1);
    let jobs_used = be.jobs_held()?.saturating_sub(waiting_held(be, jobs)?);
    let mut live: Vec<&JobRecord> = jobs.iter().filter(|j| j.is_live() && started(j)).collect();
    live.sort_by(|a, b| a.id().cmp(b.id()));
    let running = live.iter().filter(|j| j.state() != "paused").map(|j| j.id().to_string()).collect();
    // fallback: a job with no name is shown by its ID
    let paused = live.iter().filter(|j| j.state() == "paused").map(|j| j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id()).to_string()).collect();
    // only words a waiting line, so a reading that fails leaves the phrase out and admission goes on
    let paused_held = HeldBytes(match held_by(be, live.iter().filter(|j| j.state() == "paused").copied()) {
        Ok(n) => n,
        Err(e) => {
            crate::core::fallback::used_once("paused_held", "memory held by paused jobs", e, "a waiting line without it");
            0
        }
    });
    Ok(Reading { avail, total, jobs_cap: be.jobs_cap()?, jobs_used, running, paused, paused_held })
}

/// Memory held by the live jobs whose command has not started. A cgroup that is gone holds nothing.
fn waiting_held(be: &dyn Backend, jobs: &[JobRecord]) -> Result<u64> {
    held_by(be, jobs.iter().filter(|j| j.is_live() && !started(j)))
}

/// Memory these jobs' cgroups hold together.
fn held_by<'a>(be: &dyn Backend, jobs: impl Iterator<Item = &'a JobRecord>) -> Result<u64> {
    let mut tot = 0u64;
    for j in jobs {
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

/// The last `NEED_RUNS` ended runs with a recorded held or cgroup peak, same command and directory as `rec` (oldest first).
pub fn runs<'a>(rec: &JobRecord, jobs: &'a [JobRecord]) -> Vec<&'a JobRecord> {
    let mut v: Vec<&JobRecord> = jobs
        .iter()
        .filter(|j| {
            sizes_runs(j)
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

/// The guard's figure for the job: the need by the older rule, whatever history says.
pub fn stated_need(rec: &JobRecord, jobs: &[JobRecord], ceiling: Option<MemCeiling>) -> StatedNeed {
    StatedNeed(need(rec, jobs, SizeRule::Today, ceiling).0 .0)
}

/// `(reservation, how it was found)`: see [`need_from`].
pub fn need(rec: &JobRecord, jobs: &[JobRecord], rule: SizeRule, ceiling: Option<MemCeiling>) -> (Reservation, String) {
    let (n, how, _) = need_from(rec, jobs, rule, ceiling);
    (n, how)
}

/// [`need`], with where the figure came from. With [`SizeRule::History`]: what like `done` runs held (never above `--mem`, the
/// margin alone never above `ceiling`), and at least the largest peak of the like runs however they ended; below `--mem` only on
/// [`HISTORY_LOWER_RUNS`] `done` runs of the same command. Without such `done` runs, and with [`SizeRule::Today`], `--mem`; else
/// the largest peak of the last runs of the same command and directory; else the default for a GPU job or other job.
pub fn need_from(rec: &JobRecord, jobs: &[JobRecord], rule: SizeRule, ceiling: Option<MemCeiling>) -> (Reservation, String, ReserveBasis) {
    if rec.str("on").is_some_and(|o| !o.is_empty()) {
        return (Reservation(super::on::ON_MEM), "an --on job holds only its ssh client here".into(), ReserveSource::Remote.into());
    }
    if rule == SizeRule::Today {
        return need_without_history(rec, jobs, ceiling);
    }
    let History { done, ended } = history(rec, jobs);
    let limit = mem_limit(rec);
    let base = need_before_floor(rec, jobs, done, limit, ceiling);
    // The floor (the largest peak of any ended like run) only raises `base`, so the outcome compared is the reservation:
    // a run without a held peak under `base` changes nothing and is no fallback used.
    let (bytes, _) = sized_by(FallbackUse::Estimate, &ended, ceiling, |n| n.bytes, |n| {
        // fallback: no like run has a peak, so there is no lower bound
        let floor = n.unwrap_or(0);
        // fallback: no --mem: nothing caps the bound
        limit.map_or(floor, |l| floor.min(l)).max(base.0 .0)
    });
    if bytes > base.0 .0 {
        return (Reservation(bytes), format!("the largest peak of {}, however they ended", past_runs(ended.len())), history_basis(ended.len()));
    }
    base
}
/// The reservation before the floor of `need_from`.
fn need_before_floor(rec: &JobRecord, jobs: &[JobRecord], done: Option<DonePeak>, limit: Option<u64>, ceiling: Option<MemCeiling>) -> (Reservation, String, ReserveBasis) {
    let Some(DonePeak { held: HeldBytes(peak), runs: n, same_command }) = done else {
        return need_without_history(rec, jobs, ceiling);
    };
    let want = margined(peak);
    let sized = estimate_of(MemNeed { bytes: peak, source: NeedSource::HeldPeak }, ceiling);
    // fallback: no --mem: only the machine caps the margin
    let bytes = limit.map_or(sized, |l| sized.min(l));
    if let Some(l) = limit.filter(|l| bytes < *l && !(same_command && n >= HISTORY_LOWER_RUNS)) {
        return (Reservation(l), "--mem".into(), ReserveSource::MemLimit.into());
    }
    let runs = past_runs(n);
    let how = if bytes == want {
        format!("{HISTORY_MARGIN} x the largest of {runs}")
    } else if limit == Some(bytes) {
        format!("{HISTORY_MARGIN} x the largest of {runs}, capped at --mem")
    } else if ceiling.is_some_and(|MemCeiling(c)| bytes > c) {
        format!("the largest held peak of {runs}")
    } else {
        format!("{HISTORY_MARGIN} x the largest of {runs}, capped at what the machine admits")
    };
    (Reservation(bytes), how, history_basis(n))
}

fn past_runs(n: usize) -> String {
    format!("{n} past run{}", if n > 1 { "s" } else { "" })
}

fn history_basis(runs: usize) -> ReserveBasis {
    ReserveBasis { source: ReserveSource::History, runs: Some(RunCount(u32::try_from(runs).expect("at most HISTORY_RUNS runs"))) }
}

fn need_without_history(rec: &JobRecord, jobs: &[JobRecord], ceiling: Option<MemCeiling>) -> (Reservation, String, ReserveBasis) {
    if let Some(n) = mem_limit(rec) {
        return (Reservation(n), "--mem".into(), ReserveSource::MemLimit.into());
    }
    let r = runs(rec, jobs);
    if !r.is_empty() {
        // fallback: what the estimate would be with no run to go by
        let default = if rec.bool("gpu") == Some(true) { NEED_GPU_DEFAULT } else { NEED_DEFAULT };
        // fallback: every run of `runs` has a peak, so only the held-only trial takes the default
        let (bytes, winner) = sized_by(FallbackUse::Estimate, &r, ceiling, |n| estimate_of(n, ceiling), |n| n.unwrap_or(default));
        let by = match winner {
            Some(n) if n.source == NeedSource::HeldPeak && bytes > n.bytes => {
                let capped = if bytes < margined(n.bytes) { ", capped at what the machine admits" } else { "" };
                format!("{HISTORY_MARGIN} x its largest held peak in the last {} run{}{capped}", r.len(), if r.len() > 1 { "s" } else { "" })
            }
            _ => format!("its largest peak in the last {} run{}", r.len(), if r.len() > 1 { "s" } else { "" }),
        };
        return (Reservation(bytes), format!("{by}; set --mem to change"), ReserveSource::PastPeak.into());
    }
    if rec.bool("gpu") == Some(true) {
        return (Reservation(NEED_GPU_DEFAULT), format!("default {} for a GPU job; set --mem", gb(NEED_GPU_DEFAULT)), ReserveSource::Default.into());
    }
    (Reservation(NEED_DEFAULT), format!("default {}; set --mem", gb(NEED_DEFAULT)), ReserveSource::Default.into())
}

/// A limit no job can be admitted above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    JobsCap(u64),
    Machine(u64),
}

impl Bound {
    pub fn bytes(self) -> u64 {
        match self {
            Bound::JobsCap(n) | Bound::Machine(n) => n,
        }
    }
}

/// The limits admission checks, in the order it names them. 0 is a limit that is not there.
pub fn bounds(jobs_cap: u64, total: u64) -> impl Iterator<Item = Bound> {
    [Bound::JobsCap(jobs_cap), Bound::Machine(total)].into_iter().filter(|b| b.bytes() > 0)
}

/// The most memory a job can be admitted with here: the smallest of [`bounds`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemCeiling(pub u64);

impl MemCeiling {
    pub fn of(jobs_cap: u64, total: u64) -> Option<MemCeiling> {
        bounds(jobs_cap, total).map(Bound::bytes).min().map(MemCeiling)
    }
}

/// Reason the job can never start because its need is above the jobs cap or the machine's memory, or None.
/// `--force-mem` does not skip this: such a job could only be killed. A stated `--mem` is what is judged here, also where
/// history sizes the job lower.
pub fn never(r: &Reading, rec: &JobRecord, need: &(Reservation, String)) -> Option<String> {
    let stated = mem_limit(rec).filter(|_| rec.str("on").is_none_or(str::is_empty)).map(|n| (Reservation(n), "--mem".to_string()));
    // fallback: no --mem: the estimate is all there is to judge
    let (Reservation(n), how) = stated.as_ref().unwrap_or(need);
    bounds(r.jobs_cap, r.total).find(|b| *n > b.bytes()).map(|b| match b {
        Bound::JobsCap(c) => format!("this job needs {} ({how}), so it can never fit under the {} cap", gb(*n), gb(c)),
        Bound::Machine(t) => format!("this job needs {} ({how}), so it can never fit in the machine's {}", gb(*n), gb(t)),
    })
}

/// Where a counted or asked-for reservation came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveSource {
    /// The claim of a job let past the wait whose command has not started.
    Claim,
    /// 1.25 x what past runs like it held.
    History,
    /// The `mem_reserve` of its record, not sized by history.
    Recorded,
    /// The `mem_need` of a record of an older runner.
    Need,
    MemLimit,
    /// The largest [`MemNeed`] of past runs of the command.
    PastPeak,
    Default,
    /// An `--on` job: its ssh client only.
    Remote,
}

/// Which part of a job's reservation admission keeps free (the part it does not hold yet counts as taken).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// All of it: the job is let past and has not started.
    Claim,
    /// What it does not hold yet, off the machine's free memory and the cap: started in the last [`RESERVE_S`].
    Young,
    /// Running or paused longer than that: [`PEAK_KEEP_FACTOR`] x its peak, at most its reservation, less what it holds, off
    /// the cap only. A pause gives the job's room to no one.
    Aged,
}

/// The figure admission has for another job.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Figure {
    pub age_s: f64,
    pub reserved: Reservation,
    pub source: ReserveSource,
    pub runs: Option<RunCount>,
    /// The most the job has held in this run, which an [`Window::Aged`] figure is sized from; None: not used, or not recorded.
    pub peak: Option<HeldBytes>,
    /// What of a paused job's memory is in swap: it comes back at the thaw, so at least this is kept.
    pub swapped: HeldBytes,
    /// The job's `--mem`: as far as one that outgrew its reservation can still grow.
    pub limit: Option<u64>,
    pub window: Window,
}

impl Figure {
    /// What is kept free for the job, which holds `held` (None, no reading: 0, which keeps its whole need reserved).
    pub fn counted(&self, held: Option<u64>) -> u64 {
        if self.window == Window::Claim {
            return self.reserved.0;
        }
        // fallback: a job with no cgroup reading holds 0
        let held = held.unwrap_or(0);
        let size = held + self.swapped.0;
        let kept = if size > self.reserved.0 {
            // it outgrew its reservation, so that says nothing of what is left: it is sized by what it has now
            grown_to(size, self.limit)
        } else if self.window == Window::Aged {
            // fallback: no peak recorded (said by `figure`), so the whole reservation is kept
            self.peak.map_or(self.reserved.0, |HeldBytes(p)| self.reserved.0.min((p as f64 * PEAK_KEEP_FACTOR) as u64))
        } else {
            self.reserved.0
        };
        kept.saturating_sub(held).max(self.swapped.0)
    }
}

/// What a job that has outgrown what was expected of it may come to hold: [`HISTORY_MARGIN`] x its `size` now, at most its
/// `--mem`, and never below `size`.
pub fn grown_to(size: u64, limit: Option<u64>) -> u64 {
    let grown = (size as f64 * HISTORY_MARGIN) as u64;
    // fallback: no --mem: nothing bounds the job below the margin
    limit.map_or(grown, |l| grown.min(l)).max(size)
}

/// The figure for a job that runs, is paused or was let past the wait; None for any other.
pub fn figure(j: &JobRecord, now: f64) -> Option<Figure> {
    if let Some((at, n)) = claim(j, now) {
        return Some(Figure { age_s: now - at, reserved: Reservation(n), source: ReserveSource::Claim, runs: None, peak: None, swapped: HeldBytes(0), limit: None, window: Window::Claim });
    }
    if !matches!(j.state(), "running" | "paused") {
        return None;
    }
    // a job paused while it still waits holds no claim on memory, unless it was already let past the wait
    if j.state() == "paused" && !started(j) {
        let (at, bytes) = (j.f64("mem_admitted")?, j.f64("mem_claim")?);
        return Some(Figure { age_s: now - at, reserved: Reservation(bytes as u64), source: ReserveSource::Claim, runs: None, peak: None, swapped: HeldBytes(0), limit: mem_limit(j), window: Window::Aged });
    }
    // fallback: a job with no start time counts as started at 0, so it is not young
    let age_s = now - j.f64("started").unwrap_or(0.0);
    let set = |key: &str| j.f64(key).filter(|n| *n != 0.0).map(|n| n as u64);
    let (bytes, source) = if let Some(n) = set(MEM_RESERVE_KEY) {
        (n, if j.contains(MEM_RESERVE_WHY_KEY) { ReserveSource::History } else { ReserveSource::Recorded })
    } else if let Some(n) = set(MEM_NEED_KEY) {
        // fallback: a record of an older runner has one figure for both
        (n, ReserveSource::Need)
    } else if let Some(n) = mem_limit(j) {
        (n, ReserveSource::MemLimit)
    } else {
        // fallback: a job with no past peak needs the default amount (documented)
        (if j.bool("gpu") == Some(true) { NEED_GPU_DEFAULT } else { NEED_DEFAULT }, ReserveSource::Default)
    };
    let window = if age_s > RESERVE_S { Window::Aged } else { Window::Young };
    // the peak the memory guard keeps on the record of a running job (held memory, as admission counts)
    let peak = if window == Window::Aged { held_peak(j) } else { None };
    if window == Window::Aged && peak.is_none() {
        crate::core::fallback::used_once(j.id(), "peak held of a running job", "its record has no held_peak", "its whole reservation kept");
    }
    let runs = if source == ReserveSource::History { set(MEM_RESERVE_RUNS_KEY).map(|n| RunCount(n as u32)) } else { None };
    // fallback: a record with no figure had nothing swapped out (a resume takes it off)
    let swapped = HeldBytes(j.f64(super::memguard::MEM_SWAPPED_KEY).map_or(0, |n| n as u64));
    Some(Figure { age_s, reserved: Reservation(bytes), source, runs, peak, swapped, limit: mem_limit(j), window })
}

/// Memory spoken for that no cgroup holds yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Kept {
    /// For jobs that were just admitted or started: off the machine's free memory and the jobs cap.
    pub young: Reservation,
    /// What jobs that run or are paused longer may still take ([`Window::Aged`]): off the jobs cap.
    pub aged: Reservation,
}

impl Kept {
    /// With `more` for jobs about to start: off both limits.
    pub fn plus(self, more: Reservation) -> Kept {
        Kept { young: Reservation(self.young.0 + more.0), ..self }
    }

    /// Everything off the jobs cap.
    pub fn of_cap(self) -> Reservation {
        Reservation(self.young.0 + self.aged.0)
    }
}

/// What is kept for every job but `skip`: each one's [`Figure`] less what its cgroup holds now (not below 0). So a job counts
/// at the larger of the two. `held_of` gives a cgroup's held memory; one that cannot be read counts as 0 held,
/// which keeps its whole need reserved.
pub fn kept<'a>(jobs: impl IntoIterator<Item = &'a JobRecord>, skip: &str, now: f64, held_of: &dyn Fn(&str) -> Option<u64>) -> Kept {
    let mut k = Kept::default();
    for j in jobs.into_iter().filter(|j| j.id() != skip) {
        let Some(f) = figure(j, now) else { continue };
        // read only where it changes the sum
        let held = if f.window == Window::Claim { None } else { j.str("cgroup").and_then(held_of) };
        let sum = if f.window == Window::Aged { &mut k.aged } else { &mut k.young };
        sum.0 += f.counted(held);
    }
    k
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
/// is left under the jobs cap, each less what is [`Kept`] from it. `force_mem` skips the check.
pub fn problem(rec: &JobRecord, r: &Reading, need: &(Reservation, String), kept: Kept) -> Option<String> {
    if rec.bool("force_mem") == Some(true) || rec.str("on").is_some_and(|o| !o.is_empty()) {
        return None;
    }
    let (Reservation(n), how) = need;
    let mut bits = Vec::new();
    if (r.avail as i128) - (kept.young.0 as i128) < *n as i128 {
        bits.push(format!("free {}", gb(r.avail)));
    }
    if r.jobs_cap > 0 && (r.jobs_cap as i128) - (r.jobs_used as i128) - (kept.of_cap().0 as i128) < *n as i128 {
        bits.push(format!("jobs hold {} of their {} cap", gb(r.jobs_used), gb(r.jobs_cap)));
        if r.paused_held.0 > 0 {
            bits.push(format!("{} of it held by paused jobs", gb(r.paused_held.0)));
        }
        if kept.aged.0 > 0 {
            bits.push(format!("{} reserved by running or paused jobs and not held yet", gb(kept.aged.0)));
        }
    }
    if bits.is_empty() {
        return None;
    }
    if kept.young.0 > 0 {
        bits.push(format!("{} kept for jobs that just started", gb(kept.young.0)));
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
        .filter(|j| j.get("mem_wait").is_some_and(|v| !v.is_null() && v.as_str() != Some("")) && !j.contains(super::gpuauto::WAIT_KEY) && j.is_live() && j.id() != rec.id() && order(&key(j), &me).is_lt())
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
fn look(be: &dyn Backend, me: &JobRecord, need_v: &(Reservation, String), jobs: &[JobRecord], use_backfill: bool, gpu: Option<&str>, rule: SizeRule) -> Result<(Decision, Reading)> {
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
    let only = |verdict| Decision { verdict, reserve: None };
    if me.bool("force_mem") == Some(true) {
        return Ok((only(Verdict::Start { passed: None }), r));
    }
    if use_backfill {
        let d = backfill::decide(me, need_v, jobs, &View { r: &r, now, held_of: &held_of, gpu, rule });
        return Ok((d, r));
    }
    // fallback: an unreadable cgroup keeps its job's whole need reserved
    if let Some(why) = problem(me, &r, need_v, kept(jobs, me.id(), now, &|cg| held_of(cg).ok())) {
        return Ok((only(Verdict::Wait(why)), r));
    }
    let d = only(match waiters_ahead(me, jobs).first() {
        // fallback: a job with no name is shown by its ID
        Some(a) => Verdict::Wait(format!("next in line after {}, which waits for memory too", a.str("name").filter(|n| !n.is_empty()).unwrap_or(a.id()))),
        None => Verdict::Start { passed: None },
    });
    Ok((d, r))
}

/// Whether the runner's first look at `me`, among `jobs`, will be to wait for memory: what `job run` asks of a job it has
/// just registered. The GPU is not read, so no GPU job is counted as passing a waiting one.
pub fn waits_at_start(be: &dyn Backend, me: &JobRecord, jobs: &[JobRecord], use_backfill: bool, rule: SizeRule) -> Result<bool> {
    let (bytes, how, _) = need_from(me, jobs, rule, super::oom::admissible(be.jobs_cap()));
    let (decision, _) = look(be, me, &(bytes, how), jobs, use_backfill, Some("the GPU's use was not read"), rule)?;
    Ok(matches!(decision.verdict, Verdict::Wait(_)))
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

/// Change the record of the live job `id` where `change` says it has to; a job that is gone or ended is left.
fn change_live(state: &State, g: &DbGuard, id: &str, change: impl FnOnce(&mut JobRecord) -> bool) -> Result<()> {
    let Some(mut rec) = state.read_job_opt(id)? else { return Ok(()) };
    if rec.is_live() && change(&mut rec) {
        state.write_job(g, &mut rec)?;
    }
    Ok(())
}

/// Keep the head's start on its record, unless an earlier one is there.
fn reserve(state: &State, g: &DbGuard, reserve: &Option<(String, f64)>) -> Result<()> {
    let Some((head, at)) = reserve else { return Ok(()) };
    change_live(state, g, head, |rec| {
        let earlier = rec.f64("backfill_start").is_none_or(|kept| *at < kept);
        if earlier {
            rec.set("backfill_start", *at);
        }
        earlier
    })
}

/// Let the job past the wait, if a fresh look under `db.lock` still says so, and record its claim: two waiters that look at
/// once must not both take the same memory.
fn admit(state: &State, be: &dyn Backend, id: &str, need_v: &(Reservation, String), gpu: Option<&str>, rule: SizeRule) -> Result<(Verdict, Reading, Vec<JobRecord>)> {
    let g = state.lock_db()?;
    let jobs = runner_jobs(state, None)?.jobs;
    let (decision, seen) = look(be, &state.read_job(id)?, need_v, &jobs, true, gpu, rule)?;
    reserve(state, &g, &decision.reserve)?;
    if let Verdict::Start { passed } = &decision.verdict {
        let mut me = state.read_job(id)?;
        me.remove("mem_wait");
        me.remove("backfill_start");
        me.set("mem_admitted", when::now());
        me.set("mem_claim", need_v.0 .0);
        if let Some(p) = passed {
            me.set("backfill_past", p.id.clone());
            me.set("backfill_note", backfill::passed_note(p));
            if !p.start_known {
                change_live(state, &g, &p.id, |head| {
                    if !head.contains(backfill::PASSED_SINCE_KEY) {
                        head.set(backfill::PASSED_SINCE_KEY, when::now());
                    }
                    // fallback: the first pass starts the count
                    head.set(backfill::PASSED_BY_KEY, head.i64(backfill::PASSED_BY_KEY).unwrap_or(0) + 1);
                    true
                })?;
            }
        }
        state.write_job(&g, &mut me)?;
    }
    Ok((decision.verdict, seen, jobs))
}

/// In the job's runner, before the GPU queue and the command: wait (state `waiting`, the reason in `mem_wait`) while
/// there is too little room or an older job waits for memory (with `use_backfill`, a job that ends in time passes one that
/// cannot start). Returns both figures to record, or None if a stop arrived.
#[allow(clippy::too_many_arguments)]
pub fn wait_for_memory(state: &State, be: &dyn Backend, probe: &dyn GpuProbe, id: &str, rec: &JobRecord, use_backfill: bool, rule: SizeRule, stopped: &dyn Fn() -> bool, pause: Duration, limits: memlog::Limits) -> Result<Option<(StatedNeed, Reservation)>> {
    let mut jobs = runner_jobs(state, Some(rec))?.jobs;
    let ceiling = super::oom::admissible(be.jobs_cap());
    let sized = need_from(rec, &jobs, rule, ceiling);
    let why = why_of(rec, &sized);
    let (bytes, how, basis) = sized;
    let need_v = (bytes, how);
    let stated = stated_need(rec, &jobs, ceiling);
    if why.is_some() || rec.get(MEM_RESERVE_WHY_KEY).is_some() {
        state.update_job(id, |r| record_why(r, why.as_ref()))?;
    }
    let mut waited = false;
    let mut looks = 0u32;
    loop {
        if stopped() {
            return Ok(None);
        }
        // the record as it is now (a pause shows there); `force_mem` is the caller's
        // fallback: a record missing from the scan is judged as the runner read it at its start
        let me = jobs.iter().find(|j| j.id() == id).unwrap_or(rec);
        // read before the lock: it can take seconds
        let gpu = if use_backfill { gpu_state(probe, me, &jobs) } else { None };
        let (decision, mut seen) = look(be, me, &need_v, &jobs, use_backfill, gpu.as_deref(), rule)?;
        looks += 1;
        if decision.reserve.is_some() {
            reserve(state, &state.lock_db()?, &decision.reserve)?;
        }
        let mut verdict = decision.verdict;
        let mut fresh = None;
        if use_backfill && rec.bool("force_mem") != Some(true) && matches!(verdict, Verdict::Start { .. }) {
            let (v, r, j) = admit(state, be, id, &need_v, gpu.as_deref(), rule)?;
            (verdict, seen, fresh) = (v, r, Some(j));
        }
        // one line when the job is first queued and one when it is admitted, none for the looks in between
        let outcome = match &verdict {
            Verdict::Start { .. } => Some(memlog::Outcome::Admitted),
            Verdict::Wait(_) if !waited => Some(memlog::Outcome::Queued),
            Verdict::Wait(_) => None,
        };
        if let Some(o) = outcome {
            let rechecks = (o == memlog::Outcome::Admitted).then_some(looks - 1);
            // fallback: without the backfill's second look, the line shows the jobs of this one
            let passed = match &verdict {
                Verdict::Start { passed } => passed.as_ref(),
                Verdict::Wait(_) => None,
            };
            // fallback: without the backfill's second look, the line shows the jobs of this one
            memlog::decision(state, limits, be, fresh.as_deref().unwrap_or(&jobs), &seen, me, (need_v.0, basis), Some(id), o, memlog::Via::Runner, rechecks, passed);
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
        drop((jobs, fresh));
        std::thread::sleep(pause);
        jobs = runner_jobs(state, Some(rec))?.jobs;
    }
    if waited {
        set_wait(state, id, None)?;
    }
    Ok(if stopped() { None } else { Some((stated, need_v.0)) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::all_jobs; // record-scan: the ignored gate_sample test reads a state folder once

    fn j(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    fn reading_of(avail: u64, used: u64, cap: u64) -> Reading {
        Reading { avail, total: 64 << 30, jobs_cap: cap, jobs_used: used, running: vec![], paused: vec![], paused_held: HeldBytes(0) }
    }

    #[test]
    fn need_prefers_mem_then_history_then_default() {
        let rec = j(r#"{"id":"b","state":"starting","cmd":"x","cwd":"/w","mem_limit":"3G"}"#);
        assert_eq!(need(&rec, &[], SizeRule::Today, None), (Reservation(3 << 30), "--mem".into()));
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
        let (n, how) = need(&rec, &hist, SizeRule::Today, None);
        assert_eq!(n, Reservation(5000));
        assert!(how.contains("last 3 runs"), "{how}");
        assert_eq!(need(&rec, &[], SizeRule::Today, None), (Reservation(NEED_DEFAULT), "default 2.0 GB; set --mem".into()));
        let g = j(r#"{"id":"b","state":"starting","cmd":"x","cwd":"/w","gpu":true}"#);
        assert_eq!(need(&g, &[], SizeRule::Today, None).0, Reservation(NEED_GPU_DEFAULT));
    }

    #[test]
    fn an_on_job_holds_only_its_ssh_client_and_skips_the_check() {
        // job.py 38ab811 test_mem_checks_skip_an_on_job: --mem 999G on a cluster machine is not a PC memory need
        let rec = j(r#"{"id":"b","state":"starting","cmd":"ssh node1 x","cwd":"/w","mem_limit":"999G","on":"node1"}"#);
        let n = need(&rec, &[], SizeRule::Today, None);
        assert_eq!(n.0, Reservation(100 << 20));
        assert_eq!(never(&reading_of(1, 0, 12 << 30), &rec, &n), None);
        assert_eq!(problem(&rec, &reading_of(0, 12 << 30, 12 << 30), &n, Kept::default()), None);
        let local = j(r#"{"id":"b","state":"starting","cmd":"x","cwd":"/w","mem_limit":"999G"}"#);
        assert_eq!(need(&local, &[], SizeRule::Today, None).0, Reservation(999 << 30), "a local job is unchanged");
    }

    #[test]
    fn never_names_the_limit() {
        let bare = j(r#"{"id":"b","state":"starting"}"#);
        let r = reading_of(60 << 30, 0, 12 << 30);
        assert_eq!(
            never(&r, &bare, &(Reservation(13 << 30), "--mem".into())).unwrap(),
            "this job needs 13.0 GB (--mem), so it can never fit under the 12.0 GB cap"
        );
        let r = Reading { avail: 1, total: 8 << 30, jobs_cap: 0, jobs_used: 0, running: vec![], paused: vec![], paused_held: HeldBytes(0) };
        assert!(never(&r, &bare, &(Reservation(9 << 30), "x".into())).unwrap().contains("in the machine's 8.0 GB"));
        assert!(never(&reading_of(1, 0, 12 << 30), &bare, &(Reservation(12 << 30), "x".into())).is_none());
    }

    #[test]
    fn problem_uses_the_smaller_room_and_the_reserve() {
        let rec = j(r#"{"id":"b","state":"starting"}"#);
        let need2 = (Reservation(2u64 << 30), "default 2.0 GB; set --mem".to_string());
        assert_eq!(problem(&rec, &reading_of(30 << 30, 1 << 30, 12 << 30), &need2, Kept::default()), None);
        let w = problem(&rec, &reading_of(1 << 30, 1 << 30, 12 << 30), &need2, Kept::default()).unwrap();
        assert_eq!(w, "too little memory: free 1.0 GB; this job needs 2.0 GB (default 2.0 GB; set --mem); no job is running");
        let w = problem(&rec, &reading_of(30 << 30, 11 << 30, 12 << 30), &need2, Kept::default().plus(Reservation(1 << 30))).unwrap();
        assert_eq!(
            w,
            "too little memory: jobs hold 11.0 GB of their 12.0 GB cap, 1.0 GB kept for jobs that just started; this job needs 2.0 GB (default 2.0 GB; set --mem); no job is running"
        );
        let forced = j(r#"{"id":"b","state":"starting","force_mem":true}"#);
        assert_eq!(problem(&forced, &reading_of(0, 12 << 30, 12 << 30), &need2, Kept::default()), None);
    }

    #[test]
    fn the_unheld_part_of_each_reservation_is_kept() {
        let now = 1000.0;
        let jobs = [
            j(r#"{"id":"a","state":"running","started":950.0,"mem_need":4000,"cgroup":"/a"}"#), // recent: 4000 - 1500
            j(r#"{"id":"b","state":"running","started":100.0,"mem_need":4000,"cgroup":"/b"}"#), // old: 4000 off the cap only
            j(r#"{"id":"c","state":"running","started":990.0,"mem_limit":"1K","cgroup":"/c"}"#), // 1024 - 9000 -> 0
            j(r#"{"id":"d","state":"running","started":990.0,"cgroup":"/gone"}"#),               // default 2 GB, unreadable held
            j(r#"{"id":"s","state":"running","started":990.0,"mem_need":777}"#),                  // skipped by id
        ];
        let held = |cg: &str| match cg {
            "/a" => Some(1500),
            "/c" => Some(9000),
            _ => None,
        };
        assert_eq!(kept(&jobs, "s", now, &held), Kept { young: Reservation(2500 + NEED_DEFAULT), aged: Reservation(4000) });
        let paused = [j(r#"{"id":"p","state":"paused","started":100.0,"mem_need":4000,"cgroup":"/a"}"#)];
        // a job paused for long is kept like a running one: no peak here, so at its whole figure less the 1500 it holds
        assert_eq!(kept(&paused, "", now, &held), Kept { young: Reservation(0), aged: Reservation(2500) });
        let two = [j(r#"{"id":"e","state":"running","started":990.0,"mem_need":9000,"mem_reserve":4000,"cgroup":"/a"}"#)];
        assert_eq!(kept(&two, "", now, &held).young, Reservation(2500), "its reservation, not its stated need");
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
    fn a_queued_job_logs_one_line_when_queued_and_one_when_admitted_none_per_look() {
        for backfill_on in [true, false] {
            let dir = crate::core::testutil::scratch(if backfill_on { "memlog_wait_bf" } else { "memlog_wait" });
            let st = State::new(&dir);
            st.ensure_dirs().unwrap();
            let be = crate::run::fake::Fake::new();
            be.set_used(12 << 30);
            let mut me = j(r#"{"id":"1217-100000-aa01","state":"starting","cmd":"x","cwd":"/w","mem_limit":"1G","queue":true}"#);
            st.write_job(&st.lock_db().unwrap(), &mut me).unwrap();
            let probe = crate::run::fake::Probe(Default::default(), Default::default(), Default::default(), Default::default());
            let looks = std::cell::Cell::new(0);
            // room appears before the fifth look
            let stopped = || {
                looks.set(looks.get() + 1);
                if looks.get() == 5 {
                    be.set_used(0);
                }
                false
            };
            wait_for_memory(&st, &be, &probe, me.id(), &me, backfill_on, SizeRule::Today, &stopped, Duration::from_millis(1), Default::default()).unwrap().expect("admitted");
            let lines = crate::run::memlog::read(&dir).unwrap().expect("a file").0;
            let seen: Vec<_> = lines
                .iter()
                .map(|l| match l {
                    crate::run::memlog::Line::Decision(d) => (d.decision, d.rechecks, d.newcomer.queued),
                    crate::run::memlog::Line::Kill(_) => panic!("no kill"),
                })
                .collect();
            use crate::run::memlog::Outcome;
            assert_eq!(seen, [(Outcome::Queued, None, true), (Outcome::Admitted, Some(4), true)], "backfill {backfill_on}");
        }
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
        let need = (Reservation(2u64 << 30), "--mem".to_string());
        let r = reading(&be, &jobs).unwrap();
        assert_eq!(r.jobs_used, 11 << 30, "paused memory is resident: it still counts against the cap");
        let w = problem(&rec, &Reading { avail: 30 << 30, ..r }, &need, Kept::default()).unwrap();
        assert!(w.ends_with("; held by running r; held by paused gate, p2"), "{w}");
        let r = reading(&be, &jobs[1..]).unwrap();
        let w = problem(&rec, &Reading { avail: 30 << 30, ..r }, &need, Kept::default()).unwrap();
        assert!(w.ends_with("; no job is running; held by paused gate, p2"), "{w}");
    }

    const GIB: u64 = 1 << 30;
    const WT: &str = "/c/.worktrees/repo/wt-a";

    /// An ended run of `cmd` in `cwd` that held `held` bytes at most (0: none recorded).
    fn past(id: u32, state: &str, cmd: &str, cwd: &str, name: &str, held: u64) -> JobRecord {
        let mut v = serde_json::json!({"id": format!("h{id}"), "state": state, "cmd": cmd, "cwd": cwd, "name": name, "project": "repo",
            "ended": f64::from(id), "mem_peak": 6 * GIB});
        if held > 0 {
            v[HELD_PEAK_KEY] = held.into();
        }
        JobRecord::from_value(v).unwrap()
    }

    fn asks(cmd: &str, cwd: &str, name: &str, mem: &str) -> JobRecord {
        JobRecord::from_value(serde_json::json!({"id": "me", "state": "starting", "cmd": cmd, "cwd": cwd, "name": name, "project": "repo", "mem_limit": mem})).unwrap()
    }

    fn sized(me: &JobRecord, hist: &[JobRecord]) -> u64 {
        need(me, hist, SizeRule::History, None).0 .0
    }

    #[test]
    fn history_sizes_at_125_percent_of_the_largest_of_the_last_5_done_runs() {
        let me = asks("g", "/w", "fast.sh", "6G");
        // the first is older than the last 5, so its 4 GB does not count
        let hist: Vec<_> = [4, 1, 2, 1, 1, 1].iter().enumerate().map(|(i, g)| past(i as u32 + 1, "done", "g", "/w", "fast.sh", g * GIB)).collect();
        assert_eq!(need(&me, &hist, SizeRule::History, None), (Reservation(5 * GIB / 2), "1.25 x the largest of 5 past runs".into()));
        assert_eq!(need(&me, &hist[..2], SizeRule::History, None), (Reservation(5 * GIB), "1.25 x the largest of 2 past runs".into()));
        assert_eq!(need(&me, &hist[3..5], SizeRule::History, None), (Reservation(5 * GIB / 4), "1.25 x the largest of 2 past runs".into()));
    }

    #[test]
    fn a_mem_over_twice_what_the_last_runs_held_is_said_with_the_value_that_would_do() {
        let me = asks("g", "/w", "fast.sh", "8G");
        // the first is older than the last 5, so its 5 GB does not count; the largest of the rest is 2 GB
        let hist: Vec<_> = [5, 1, 2, 1, 1, 1].iter().enumerate().map(|(i, g)| past(i as u32 + 1, "done", "g", "/w", "fast.sh", g * GIB)).collect();
        let over = over_ask(&me, &hist).expect("8 GB is over twice 2 GB");
        assert_eq!((over.asked, over.peak, over.runs, over.enough.as_str()), (8 * GIB, HeldBytes(2 * GIB), 5, "3G"));
        assert_eq!(over.line(), "job run: --mem 8.0 GB is over 2 times the most its last 5 runs held (2.0 GB); --mem 3G would do, and a smaller ask lets waiting jobs start sooner");
        // exactly twice is not over; another command's runs say nothing; nor does a job without --mem
        assert_eq!(over_ask(&asks("g", "/w", "fast.sh", "4G"), &hist), None);
        assert_eq!(over_ask(&asks("other", "/w", "fast.sh", "8G"), &hist), None);
        assert_eq!(over_ask(&j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#), &hist), None);
        // a run of a few MB advises 0.5G: nothing to say against an ask of 0.5G
        let small = [past(1, "done", "g", "/w", "fast.sh", 7 << 20)];
        assert_eq!(over_ask(&asks("g", "/w", "fast.sh", "0.5G"), &small), None);
        assert_eq!(over_ask(&asks("g", "/w", "fast.sh", "1G"), &small).map(|o| o.enough), Some("0.5G".into()));
    }

    #[test]
    fn without_done_runs_that_have_a_held_peak_the_need_is_todays() {
        let me = asks("g", "/w", "fast.sh", "6G");
        let hist = [past(1, "failed", "g", "/w", "fast.sh", GIB), past(2, "stopped", "g", "/w", "fast.sh", GIB), past(3, "done", "g", "/w", "fast.sh", 0)];
        assert_eq!(need(&me, &hist, SizeRule::History, None), (Reservation(6 * GIB), "--mem".into()));
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        // no --mem: today's estimate, the largest cgroup peak of the last runs
        assert_eq!(need(&bare, &hist, SizeRule::History, None).0, Reservation(6 * GIB));
    }

    /// The ended runs of `scores.sh` that job 0102-025644-2314 was sized from at 03:00 on 2 Jan 2027: the records' figures.
    fn scores_runs() -> Vec<JobRecord> {
        const OOM: &str = "killed: out of memory: the kernel killed 1 process(es), then the rest of the job was stopped";
        // (id, ended, state, cmd, held_peak, mem_peak, note)
        let runs: [(&str, u32, &str, &str, u64, u64, &str); 5] = [
            ("0101-233712-d991", 1, "done", "env ONLY_SET=dev3d_lung OUT=/dev/null runs/h10/scores.sh", 321531904, 540758016, ""),
            ("0101-234309-6036", 2, "stopped", "runs/h10/scores.sh", 2005741568, 2072477696, ""),
            ("0102-001302-e26a", 3, "failed", "runs/h10/scores.sh", 2131857408, 2147483648, OOM),
            ("0102-003311-1ccb", 4, "failed", "runs/h10/scores.sh", 3016781824, 3221225472, OOM),
            ("0102-025549-17a3", 5, "failed", "runs/h10/scores.sh", 0, 192937984, ""),
        ];
        runs.iter()
            .map(|&(id, ended, state, cmd, held, peak, note)| {
                let mut v = serde_json::json!({"id": id, "ended": f64::from(ended), "state": state, "cmd": cmd, "cwd": "/c/h10", "name": "scores.sh", "project": "repo", "mem_peak": peak, "note": note});
                if held > 0 {
                    v[HELD_PEAK_KEY] = held.into();
                }
                JobRecord::from_value(v).unwrap()
            })
            .collect()
    }

    #[test]
    fn a_job_that_was_killed_before_is_not_reserved_from_one_smaller_done_run() {
        let runs = scores_runs();
        // job 2314 itself: another command than any of them, --mem 6G (it was reserved 401914880 B and peaked at 4.14 GiB)
        let me = asks("bash -c '. runs/env.sh && runs/h10/scores.sh'", "/c/h10", "scores.sh", "6G");
        assert_eq!(sized(&me, &runs), 6 * GIB);
        // without --mem, the largest peak of any run, here 1ccb's killed one
        let bare = j(r#"{"id":"me","state":"starting","cmd":"bash -c x","cwd":"/c/h10","name":"scores.sh","project":"repo"}"#);
        assert_eq!(sized(&bare, &runs), 3221225472);
    }

    #[test]
    fn mem_is_lowered_only_by_two_done_runs_of_the_same_command() {
        let me = asks("g", "/w", "fast.sh", "6G");
        let done = |id, cmd: &str| past(id, "done", cmd, "/w", "fast.sh", GIB);
        assert_eq!(sized(&me, &[done(1, "g")]), 6 * GIB, "one run");
        assert_eq!(sized(&me, &[done(1, "g x"), done(2, "g x")]), 6 * GIB, "other arguments");
        assert_eq!(sized(&me, &[done(1, "g"), done(2, "g")]), 5 * GIB / 4);
        // a killed run of the same command stays a lower bound
        let killed = past(3, "failed", "g", "/w", "fast.sh", 3 * GIB);
        assert_eq!(sized(&me, &[done(1, "g"), done(2, "g"), killed]), 3 * GIB);
    }

    #[test]
    fn the_decision_log_says_how_many_runs_a_history_reservation_rests_on() {
        let dir = crate::core::testutil::scratch("memlog_runs");
        let st = State::new(&dir);
        st.ensure_dirs().unwrap();
        let be = crate::run::fake::Fake::new();
        for id in [1, 2] {
            let mut r = past(id, "done", "g", "/w", "fast.sh", GIB);
            st.write_job(&st.lock_db().unwrap(), &mut r).unwrap();
        }
        let mut me = j(r#"{"id":"1217-100000-aa01","state":"starting","cmd":"g","cwd":"/w","mem_limit":"6G"}"#);
        st.write_job(&st.lock_db().unwrap(), &mut me).unwrap();
        let probe = crate::run::fake::Probe(Default::default(), Default::default(), Default::default(), Default::default());
        wait_for_memory(&st, &be, &probe, me.id(), &me, true, SizeRule::History, &|| false, Duration::from_millis(1), Default::default()).unwrap().expect("admitted");
        let log = std::fs::read_to_string(dir.join(crate::run::memlog::FILE)).unwrap();
        let line: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!((&line["newcomer"]["reserve_source"], &line["newcomer"]["reserve_runs"]), (&serde_json::json!("history"), &serde_json::json!(2)), "{line}");
    }

    #[test]
    fn a_worktree_counts_as_its_main_checkout() {
        let me = asks(&format!("fast.sh {WT}"), WT, "other", "6G");
        let hist = [1, 2].map(|i| past(i, "done", "fast.sh /c/repo", "/c/repo", "fast.sh", GIB));
        assert_eq!(sized(&me, &hist), 5 * GIB / 4);
        let hist = [1, 2].map(|i| past(i, "done", "fast.sh /c/.worktrees/repo/wt-b", "/c/.worktrees/repo/wt-b", "fast.sh", GIB));
        assert_eq!(sized(&me, &hist), 5 * GIB / 4);
    }

    #[test]
    fn the_name_matches_in_the_same_project_when_the_command_does_not_and_is_not_generic() {
        let hist = [past(1, "done", "old", "/w", "fast.sh", GIB)];
        // matched by name only, so other arguments: sizes a job with no --mem, never lowers one below its --mem
        let bare = j(r#"{"id":"me","state":"starting","cmd":"new","cwd":"/w","name":"fast.sh","project":"repo"}"#);
        assert_eq!(sized(&bare, &hist), 5 * GIB / 4);
        assert_eq!(sized(&asks("new", "/w", "fast.sh", "6G"), &hist), 6 * GIB);
        let mut other = asks("new", "/w", "fast.sh", "6G");
        other.set("project", "else");
        assert_eq!(sized(&other, &hist), 6 * GIB);
        for name in ["run.sh", "t.sh", "timed.sh", "bash", "sh", "python", "python3", "for", "true", "test", "env", "\"quoted", "'quoted"] {
            let hist = [past(1, "done", "old", "/w", name, GIB)];
            assert_eq!(sized(&asks("new", "/w", name, "6G"), &hist), 6 * GIB, "{name}");
        }
    }

    #[test]
    fn the_estimate_has_a_floor_and_never_passes_mem() {
        let hist = [1, 2].map(|i| past(i, "done", "g", "/w", "fast.sh", 1 << 20));
        assert_eq!(sized(&asks("g", "/w", "fast.sh", "6G"), &hist), 256 << 20);
        assert_eq!(sized(&asks("g", "/w", "fast.sh", "100M"), &hist), 100 << 20);
        let hist = [past(1, "done", "g", "/w", "fast.sh", 6 * GIB)];
        assert_eq!(sized(&asks("g", "/w", "fast.sh", "6G"), &hist), 6 * GIB);
    }

    #[test]
    fn the_switch_restores_todays_numbers_and_a_mem_over_the_cap_stays_refused() {
        let hist = [past(1, "done", "g", "/w", "fast.sh", GIB)];
        assert_eq!(need(&asks("g", "/w", "fast.sh", "6G"), &hist, SizeRule::Today, None), (Reservation(6 * GIB), "--mem".into()));
        assert_eq!(reservation_why(&asks("g", "/w", "fast.sh", "6G"), &hist, SizeRule::Today, None), None);
        let big = asks("g", "/w", "fast.sh", "16G");
        let n = need(&big, &hist, SizeRule::History, None);
        assert!(never(&reading_of(60 * GIB, 0, 12 * GIB), &big, &n).unwrap().contains("needs 16.0 GB (--mem)"));
    }

    #[test]
    fn the_reservation_line_and_the_waiting_text_say_the_same_figure() {
        let hist = [1, 2].map(|i| past(i, "done", "g", "/w", "fast.sh", 2 * GIB));
        let me = asks("g", "/w", "fast.sh", "6.5G");
        assert_eq!(reservation_why(&me, &hist, SizeRule::History, None).unwrap().line, "reserves 2.5 GB (1.25 x the largest of 2 past runs); limit 6.5 GB");
        let why = problem(&me, &reading_of(GIB, 0, 12 * GIB), &need(&me, &hist, SizeRule::History, None), Kept::default()).unwrap();
        assert!(why.contains("this job needs 2.5 GB (1.25 x the largest of 2 past runs)"), "{why}");
    }

    /// Not a check: prints, for the last 20 gate runs in a real state folder, `--mem` against what history would reserve.
    /// Old records hold no `held_peak`, so `mem_peak` (page cache included, so never below the held peak) stands in: an
    /// upper bound. `FITMEM_STATE=DIR cargo test --lib -- --ignored --nocapture gate_sample`
    #[test]
    #[ignore]
    fn gate_sample() {
        let dir = std::env::var("FITMEM_STATE").expect("FITMEM_STATE names a state folder");
        let mut all = all_jobs(&State::new(dir)).unwrap().jobs;
        all.retain(|j| j.str("on").is_none_or(str::is_empty));
        for j in &mut all {
            if let Some(p) = j.f64("mem_peak") {
                j.set(HELD_PEAK_KEY, p as u64);
            }
        }
        let is_gate = |j: &&JobRecord| j.str("cmd").is_some_and(|c| c.contains("fast.sh") || c.contains("gate.sh") || c.contains("gate_deploy.sh"));
        let mut gates: Vec<&JobRecord> = all.iter().filter(is_gate).filter(|j| j.f64("started").is_some()).collect();
        gates.sort_by(|a, b| a.f64("submitted").unwrap_or(0.0).total_cmp(&b.f64("submitted").unwrap_or(0.0)));
        let (mut declared, mut reserved) = (0, 0);
        println!("job               --mem    reserves at most   from");
        for g in &gates[gates.len().saturating_sub(20)..] {
            let at = g.f64("submitted").unwrap();
            let before: Vec<JobRecord> = all.iter().filter(|j| j.f64("ended").is_some_and(|e| e < at)).cloned().collect();
            let (Reservation(old), _) = need(g, &before, SizeRule::Today, None);
            let (Reservation(new), how) = need(g, &before, SizeRule::History, None);
            declared += old;
            reserved += new;
            println!("{}  {:>7}  {:>7}            {how}", g.id(), gb(old), gb(new));
        }
        println!("sum: --mem {}, reserves at most {}", gb(declared), gb(reserved));
    }

    #[test]
    fn the_reservation_fallback_sizes_by_the_held_peak() {
        // no --mem, no done run: the estimate from a failed run, whose cgroup peak is mostly page cache
        let mut run = past(1, "failed", "g", "/w", "fast.sh", 3 * GIB);
        run.set("mem_peak", 5 * GIB);
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        for rule in [SizeRule::Today, SizeRule::History] {
            assert_eq!(need(&bare, std::slice::from_ref(&run), rule, None).0, Reservation(15 * GIB / 4));
        }
    }

    #[test]
    fn a_record_without_a_held_peak_takes_the_counted_fallback() {
        let old = past(1, "failed", "g", "/w", "fast.sh", 0);
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        let before = crate::core::fallback::own::count();
        assert_eq!(need(&bare, std::slice::from_ref(&old), SizeRule::Today, None).0, Reservation(6 * GIB));
        assert_eq!(crate::core::fallback::own::count(), before + 1);
        // and never above what the machine admits
        assert_eq!(need(&bare, std::slice::from_ref(&old), SizeRule::Today, Some(MemCeiling(4 * GIB))).0, Reservation(4 * GIB));
    }

    /// `(uses counted, lines said)` by `f`.
    fn fallbacks_of(f: impl FnOnce()) -> (u64, Vec<String>) {
        use crate::core::fallback::own;
        let (count, said) = (own::count(), own::said().len());
        f();
        (own::count() - count, own::said().split_off(said))
    }

    #[test]
    fn a_run_without_a_held_peak_that_decides_nothing_is_counted_and_not_said() {
        // the estimate is 1.25 x the 3 GB a run held, with or without the short run that only has a 1 GB cgroup peak
        let mut short = past(2, "failed", "g", "/w", "fast.sh", 0);
        short.set("mem_peak", GIB);
        let hist = [past(1, "failed", "g", "/w", "fast.sh", 3 * GIB), short];
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        let (counted, said) = fallbacks_of(|| assert_eq!(need(&bare, &hist, SizeRule::Today, None).0, Reservation(15 * GIB / 4)));
        assert_eq!((counted, said), (1, vec![]));
    }

    #[test]
    fn a_floor_under_the_chosen_figure_says_no_fallback() {
        // one run with only a 1 GB cgroup peak: the floor is under the figure taken without it, so it decides nothing
        let mut short = past(1, "done", "g", "/w", "fast.sh", 0);
        short.set("mem_peak", GIB);
        let me = asks("g", "/w", "fast.sh", "6G");
        let (counted, said) = fallbacks_of(|| assert_eq!(need(&me, std::slice::from_ref(&short), SizeRule::History, None).0, Reservation(6 * GIB)));
        assert_eq!((counted, said), (1, vec![]), "under --mem");
        // two done runs of the command that held 2 GB reserve 1.25 x 2 GB, above the 1 GB peak
        let hist = [past(2, "done", "g", "/w", "fast.sh", 2 * GIB), past(3, "done", "g", "/w", "fast.sh", 2 * GIB), short];
        let (counted, said) = fallbacks_of(|| assert_eq!(need(&me, &hist, SizeRule::History, None).0, Reservation(5 * GIB / 2)));
        assert_eq!((counted, said), (1, vec![]), "under the history figure");
    }

    #[test]
    fn a_floor_that_raises_the_figure_says_its_fallback() {
        // 1.25 x 1 GB held, and a killed run whose only peak is the cgroup's 3 GB
        let mut killed = past(3, "failed", "g", "/w", "fast.sh", 0);
        killed.set("mem_peak", 3 * GIB);
        let hist = [past(1, "done", "g", "/w", "fast.sh", GIB), past(2, "done", "g", "/w", "fast.sh", GIB), killed];
        let (_, said) = fallbacks_of(|| assert_eq!(need(&asks("g", "/w", "fast.sh", "6G"), &hist, SizeRule::History, None).0, Reservation(3 * GIB)));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].ends_with("1 record has no held_peak; using mem_peak, which counts page cache"), "{said:?}");
    }

    #[test]
    fn a_history_of_runs_without_a_held_peak_says_one_line_with_their_number() {
        let hist = [past(1, "failed", "g", "/w", "fast.sh", 0), past(2, "failed", "g", "/w", "fast.sh", 0)];
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        // sized twice, as a runner does: the reservation and the guard's figure
        let (counted, said) = fallbacks_of(|| {
            need(&bare, &hist, SizeRule::Today, None);
            stated_need(&bare, &hist, None);
        });
        assert_eq!(counted, 4);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].ends_with("(memory need of a run): 2 records have no held_peak; using mem_peak, which counts page cache"), "{said:?}");
    }

    #[test]
    fn a_memory_killed_run_is_sized_by_its_cgroup_peak() {
        // 0.3 GB at the last 1 s sample, killed at 9 GB
        let mut killed = past(1, "failed", "g", "/w", "fast.sh", 3 * GIB / 10);
        killed.set("mem_peak", 9 * GIB);
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        for (key, words) in [("cause", "out of memory"), ("note", "killed: out of memory: the kernel killed 1 process(es)")] {
            let mut run = killed.clone();
            run.set(key, words);
            let (counted, said) = fallbacks_of(|| {
                assert_eq!(need(&bare, std::slice::from_ref(&run), SizeRule::Today, None).0, Reservation(9 * GIB), "{key}");
                assert_eq!(stated_need(&bare, std::slice::from_ref(&run), None).0, 9 * GIB, "the guard's figure, by {key}");
            });
            assert_eq!((counted, said), (0, vec![]), "no page-cache fallback");
        }
    }

    #[test]
    fn a_need_from_held_samples_has_the_history_margin_and_floor() {
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        // 1.25 x 4 GB; 1.25 x 1 MB is under the 256 MB floor
        for (held, want) in [(4 * GIB, 5 * GIB), (1 << 20, 256 << 20)] {
            let run = [past(1, "failed", "g", "/w", "fast.sh", held)];
            assert_eq!(need(&bare, &run, SizeRule::Today, None).0, Reservation(want));
            assert_eq!(stated_need(&bare, &run, None).0, want, "the guard's figure");
        }
    }

    #[test]
    fn a_held_need_above_the_cap_is_refused_with_the_true_figure() {
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        let run = [past(1, "failed", "g", "/w", "fast.sh", 14 * GIB)];
        let n = need(&bare, &run, SizeRule::Today, Some(MemCeiling(12 * GIB)));
        assert_eq!(n.0, Reservation(14 * GIB));
        let why = never(&reading_of(60 * GIB, 0, 12 * GIB), &bare, &n).expect("refused");
        assert!(why.starts_with("this job needs 14.0 GB (") && why.ends_with("so it can never fit under the 12.0 GB cap"), "{why}");
        // the margin alone never makes a run that fitted refused: 1.25 x 11 GB stops at the 12 GB cap
        let run = [past(1, "failed", "g", "/w", "fast.sh", 11 * GIB)];
        assert_eq!(need(&bare, &run, SizeRule::Today, Some(MemCeiling(12 * GIB))).0, Reservation(12 * GIB));
    }

    #[test]
    fn the_history_margin_alone_never_refuses_a_job_that_fits() {
        let bare = j(r#"{"id":"me","state":"starting","cmd":"g","cwd":"/w"}"#);
        let cap = Some(MemCeiling(12 * GIB));
        // 1.25 x the 10 GB a done run held is 12.5 GB, over the 12 GB cap
        let run = [past(1, "done", "g", "/w", "fast.sh", 10 * GIB)];
        let n = need(&bare, &run, SizeRule::History, cap);
        assert_eq!(n.0, Reservation(12 * GIB));
        assert_eq!(never(&reading_of(60 * GIB, 0, 12 * GIB), &bare, &n), None);
        assert_eq!(reservation_why(&bare, &run, SizeRule::History, cap).unwrap().line, "reserves 12.0 GB (1.25 x the largest of 1 past run, capped at what the machine admits); no --mem limit");
        // 14 GB held is above the cap without any margin: refused, with that figure
        let run = [past(1, "done", "g", "/w", "fast.sh", 14 * GIB)];
        let n = need(&bare, &run, SizeRule::History, cap);
        assert_eq!(n.0, Reservation(14 * GIB));
        assert!(never(&reading_of(60 * GIB, 0, 12 * GIB), &bare, &n).unwrap().starts_with("this job needs 14.0 GB ("));
    }
}
