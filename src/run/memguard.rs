//! The memory guard (job.py:1441-1617, `MemGuard`): freezes the newest growing job before the jobs cap kills one, thaws it
//! when memory frees, and never leaves the machine with only paused jobs. Memory is anon + shmem (what the start check
//! counts), not page cache.
//!
//! The guard does not undo its own freeze without a reason that still holds after the thaw, and every freeze of one job is
//! bounded.
//!
//! Flow of one poll ([`Guard::step`]): read cap, jobs memory and the machine's free memory -> read each running job's memory
//! and CPU time into short histories. A job is *working* once its history shows CPU used, *idle* when a full minute shows
//! none, and unknown in between: unknown is no reason to freeze another job, and is not idle either ->
//! freeze: at 90 % of the cap (or at the hard floor) with more than one job working here, the newest growing one that has had
//! its fair run (at the floor: any) and that the guard has frozen fewer than [`MAX_FREEZES`] times; past that it says it
//! cannot help and leaves the job running -> at the floor with one working job, leave it to the kernel's limit and say so,
//! naming the largest holder -> record frozen jobs the kernel killed as failed ->
//! thaw, never within [`GAP_S`] of a freeze: when the queue is stalled (no job here, or every one idle), the one with the
//! smallest remaining need by admission's figure (so one that fits if any does), also when none fits (a numbered fallback
//! on the thaw's line) and under the floor; otherwise only a
//! job for which what admission keeps (beyond what it holds) fits under the cap beside what it keeps for the jobs that are
//! not paused (the 80 % or 15 minute conditions below bound this: above 80 % of the cap new jobs may start while a paused
//! one waits), with [`THAW_AVAIL`] free, and not while an earlier thaw's fair run could
//! still take the jobs over 80 %: at 80 % or less, the oldest; else one paused for [`MAX_PAUSE_S`] -> while jobs stay
//! paused with no thaw, say each minute what they wait for.
//!
//! A `job run --on` job holds only its ssh client here and does not count as running. Only jobs this back-end started are
//! looked at, frozen or thawed, and only those the guard froze are thawed.

use super::backend::Backend;
use super::control::{pause_job, py_round, resume_guard_paused};
use super::memlog;
use super::memcheck::{figure, grown_to, held_peak, kept, mem_limit, HeldBytes, StatedNeed, HELD_PEAK_KEY, MEM_NEED_KEY};
use super::oom::gb;
use crate::cli::status::log_progress;
use crate::core::exit_cause;
use crate::core::record::JobRecord;
use crate::core::state::{append, JobCache, State};
use crate::core::{fallback, when, Error, Result};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Freeze the newest growing job when the jobs hold this share of the cap or more.
pub const FREEZE_FRAC: f64 = 0.90;
/// Thaw the oldest frozen job when all jobs (the frozen one included) hold this share of the cap or less.
pub const THAW_FRAC: f64 = 0.80;
/// At most one freeze, and one thaw, per this many seconds; also the window that decides "growing".
pub const GAP_S: f64 = 10.0;
/// A job grew if it holds this much more than [`GAP_S`] seconds ago.
pub const GROW_MIN: u64 = 16 << 20;
/// Seconds between polls.
pub const POLL_S: u64 = 1;
/// A resumed job is not frozen again for this long, unless the hard floor is hit.
pub const FAIR_RUN_S: f64 = 60.0;
/// A running job that used less than [`IDLE_CPU_USEC`] of CPU in this long is making no progress.
pub const IDLE_S: f64 = 60.0;
/// 1 % of one core over [`IDLE_S`].
pub const IDLE_CPU_USEC: u64 = 600_000;
/// The hard floor: the machine has less than this free ...
pub const FLOOR_AVAIL: u64 = 1 << 30;
/// ... or the jobs have less than this left under their cap (a small cap: less than 1/20 of it). The cap is what the kernel
/// kills at, also while the machine has memory free.
pub const FLOOR_ROOM: u64 = 512 << 20;
/// The guard freezes one job at most this many times ...
pub const MAX_FREEZES: i64 = 3;
/// ... until this long has passed without a freeze of it.
pub const FREEZE_FORGET_S: f64 = 600.0;
/// A thaw needs this much free on the machine, above [`FLOOR_AVAIL`] so that a wobble does not freeze and thaw in turn.
/// Only the thaw of a stalled queue goes below it.
pub const THAW_AVAIL: u64 = 3 << 29;
/// After this long with jobs paused and no thaw, the guard says what they wait for ...
pub const WAIT_SAY_S: f64 = 300.0;
/// ... once per this long; also how often it repeats that a job cannot be thawed while no job runs.
pub const SAY_EVERY_S: f64 = 60.0;
/// A job paused this long is thawed once its remaining need fits, also above the 80 % line.
pub const MAX_PAUSE_S: f64 = 900.0;
/// A running job whose memory cannot be read keeps its last reading for this many polls.
pub const UNREAD_POLLS: u32 = 5;
/// A swap-out of a frozen job that moves less than this share of what it held counts as failed.
pub const RECLAIM_MIN_FRAC: f64 = 0.5;
/// Record key of the job's `paused_sec` when the guard last froze it: what it has been paused since does not age the freeze count.
pub const FROZE_PAUSED_KEY: &str = "guard_froze_paused_sec";
/// Record key of the [`HeldBytes`] moved to swap while the job is paused; it comes back after the thaw.
pub const MEM_SWAPPED_KEY: &str = "mem_swapped";

pub struct Guard {
    /// Job id -> `(t, bytes)` of the last [`GAP_S`] seconds and one sample before.
    hist: HashMap<String, Vec<(f64, u64)>>,
    last_freeze: f64,
    last_thaw: f64,
    last_why: f64,
    /// Running job id -> polls in a row its cgroup could not be read.
    unread: HashMap<String, u32>,
    /// Paused job id -> when the guard last said it cannot thaw it.
    bad: HashMap<String, f64>,
    last_wait_said: f64,
    /// Job id -> `(t, usec of CPU used)` of the last [`IDLE_S`] seconds and one sample before.
    cpu: HashMap<String, Vec<(f64, u64)>>,
    /// Job ids paused at the last poll, and when each job was last seen resumed (by the guard or by hand).
    was_paused: HashSet<String>,
    resumed: HashMap<String, f64>,
    /// The job left running at the floor, and when the floor last held.
    floor: Option<(String, f64)>,
    /// Running job id -> the series of its held memory, as on disk.
    series: HashMap<String, memlog::Series>,
    /// What the memory log keeps, for the line of a kill.
    pub log_limits: memlog::Limits,
    /// The job records as last read: a poll reads again only the files that changed. Reading all of them each poll (9,887
    /// files, 8,989 of ended jobs, on 2 Jan 2027) cost the guard 31% of a core.
    records: JobCache,
}

impl Default for Guard {
    fn default() -> Self {
        Self::new()
    }
}

impl Guard {
    pub fn new() -> Guard {
        Guard { hist: HashMap::new(), last_freeze: -1e9, last_thaw: -1e9, last_why: -1e9, unread: HashMap::new(), bad: HashMap::new(), last_wait_said: -1e9, cpu: HashMap::new(), was_paused: HashSet::new(), resumed: HashMap::new(), floor: None, series: HashMap::new(), log_limits: Default::default(), records: JobCache::new() } // record-scan: the memory guard, one process a machine, keeps the records between its polls
    }

    fn growing(&self, id: &str, now: f64) -> bool {
        // fallback: a job with no history has not been seen to grow
        let h = self.hist.get(id).map(Vec::as_slice).unwrap_or(&[]);
        h.len() >= 2 && h[h.len() - 1].1 >= h[0].1 + GROW_MIN && now - h[0].0 >= GAP_S - 1.0
    }

    /// Whether the job used no CPU to speak of for [`IDLE_S`]. Without that much history it is not idle.
    fn idle(&self, id: &str, now: f64) -> bool {
        // fallback: a job with no CPU history counts as working
        let h = self.cpu.get(id).map(Vec::as_slice).unwrap_or(&[]);
        h.len() >= 2 && now - h[0].0 >= IDLE_S && h[h.len() - 1].1.saturating_sub(h[0].1) < IDLE_CPU_USEC
    }

    /// Whether the job's history shows it working. A job with no CPU reading at all counts as working.
    fn busy(&self, id: &str) -> bool {
        match self.cpu.get(id) {
            Some(h) => h[h.len() - 1].1.saturating_sub(h[0].1) >= IDLE_CPU_USEC,
            None => true,
        }
    }

    /// Whether the job was resumed less than [`FAIR_RUN_S`] ago.
    fn in_fair_run(&self, j: &JobRecord, now: f64) -> bool {
        let auto = j.get("auto_resumed").and_then(|v| v.get("t")?.as_f64());
        // fallback: a job never seen resumed is not in a fair run
        [self.resumed.get(j.id()).copied(), auto].into_iter().flatten().any(|t| now - t < FAIR_RUN_S)
    }

    /// One poll at time `now`. Returns the lines it logged (what it froze or thawed, or why it froze nothing). An unreadable
    /// jobs slice, cap or job list is an error.
    pub fn step(&mut self, state: &State, be: &dyn Backend, now: f64) -> Result<Vec<String>> {
        let (cap, used, avail) = (be.jobs_cap()?, be.jobs_held_strict()?, be.mem_avail()?);
        let floor = avail < FLOOR_AVAIL || cap.saturating_sub(used) < FLOOR_ROOM.min(cap / 20);
        let mut out = Vec::new();
        // only a record a poll acts on is copied: a live job, or an ended one that still carries a note of the guard's to clear
        let acted_on = |j: &JobRecord| j.is_live() || ["floor_note", "stuck_note", "wait_note"].iter().any(|k| j.get(k).is_some());
        let jobs: Vec<JobRecord> = self.records.scan_current(state)?.jobs.iter().map(|j| -> &JobRecord { j }).filter(|j| be.owns(j) && acted_on(j)).cloned().collect();
        let mut running: Vec<&JobRecord> = Vec::new();
        for j in jobs.iter().filter(|j| j.state() == "running" && j.str("cgroup").is_some_and(|c| !c.is_empty())) {
            let cg = j.str("cgroup").expect("filtered on a cgroup");
            let held = match be.cgroup_held(cg) {
                Ok(h) => {
                    self.unread.remove(j.id());
                    // kept on the record as it rises, so it is there however the job ends
                    if held_peak(j).is_none_or(|p| HeldBytes(h) > p) && h > 0 {
                        state.update_job(j.id(), |r| r.set(HELD_PEAK_KEY, h))?;
                    }
                    self.keep_series(state, j.id(), now, HeldBytes(h));
                    Some(h)
                }
                Err(e) => {
                    let n = self.unread.entry(j.id().to_string()).or_default();
                    *n += 1;
                    if *n > UNREAD_POLLS {
                        // its cgroup is gone or stays unreadable: keep the guard running without this job; say so once
                        if *n == UNREAD_POLLS + 1 {
                            out.push(format!("memory guard: cannot read {} for {UNREAD_POLLS} polls, so it is not counted as running: {e}", j.id()));
                        }
                        continue;
                    }
                    // fallback: one failed reading is not a job that stopped, so the last one stands
                    fallback::used("memory reading of a running job", &e, "its last reading");
                    self.hist.get(j.id()).and_then(|h| h.last()).map(|x| x.1)
                }
            };
            if let Some(held) = held {
                let h = self.hist.entry(j.id().to_string()).or_default();
                h.push((now, held));
                while h.len() > 2 && h[1].0 <= now - GAP_S {
                    h.remove(0);
                }
            }
            if self.was_paused.contains(j.id()) {
                self.resumed.insert(j.id().to_string(), now);
            }
            if self.unread.contains_key(j.id()) {
                running.push(j);
                continue;
            }
            match be.stats(j) {
                Some(st) => {
                    let h = self.cpu.entry(j.id().to_string()).or_default();
                    h.push((now, st.cpu_usec));
                    while h.len() > 2 && h[1].0 <= now - IDLE_S {
                        h.remove(0);
                    }
                }
                None => {
                    // fallback: no CPU reading, so the job is not called idle
                    fallback::used_once(j.id(), "CPU reading of a running job", "no cgroup reading", "counted as working");
                    self.cpu.remove(j.id());
                }
            }
            running.push(j);
        }
        self.series.retain(|k, _| jobs.iter().any(|j| j.is_live() && j.id() == k));
        self.was_paused = jobs.iter().filter(|j| j.state() == "paused").map(|j| j.id().to_string()).collect();
        self.resumed.retain(|k, _| jobs.iter().any(|j| j.is_live() && j.id() == k));
        let ids: HashSet<&str> = running.iter().map(|j| j.id()).collect();
        self.hist.retain(|k, _| ids.contains(k.as_str()));
        self.cpu.retain(|k, _| ids.contains(k.as_str()));
        self.unread.retain(|k, _| jobs.iter().any(|j| j.state() == "running" && j.id() == k));
        // the jobs that work on this machine: a `job run --on` job holds only its ssh client here
        let local: Vec<&JobRecord> = running.iter().filter(|j| j.str("on").is_none_or(str::is_empty)).copied().collect();
        let holds = format!("jobs hold {} of {}", gb(used), gb(cap));
        let working: Vec<&JobRecord> = local.iter().filter(|j| self.busy(j.id())).copied().collect();

        if (used as f64 >= FREEZE_FRAC * cap as f64 || floor) && local.len() > 1 && !working.is_empty() && now - self.last_freeze >= GAP_S {
            let another_works = |j: &JobRecord| working.iter().any(|w| w.id() != j.id());
            let mut grew: Vec<&&JobRecord> = local.iter().filter(|j| self.growing(j.id(), now) && !self.idle(j.id(), now) && another_works(j)).collect();
            let all = grew.len();
            for j in grew.iter().filter(|j| freezes(j, now) >= MAX_FREEZES && j.get("stuck_note").is_none()) {
                // fallback: a job with no name is shown by its ID
                let name = j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id());
                let note = format!("memory guard: the guard cannot help: {name} keeps growing ({}, frozen {MAX_FREEZES} times); left running; {holds}", j.id());
                state.update_job(j.id(), |r| r.set("stuck_note", note.clone()))?;
                log_line(&mut out, j, &note);
                out.push(note);
            }
            grew.retain(|j| freezes(j, now) < MAX_FREEZES);
            let growing: Vec<&&JobRecord> = grew.iter().filter(|j| floor || !self.in_fair_run(j, now)).copied().collect();
            if growing.is_empty() {
                // said at most once per gap
                if now - self.last_why >= GAP_S && working.len() > 1 && !(grew.is_empty() && all > 0) {
                    self.last_why = now;
                    let what = if grew.is_empty() { "no job is growing".to_string() } else { format!("every growing job was resumed under {FAIR_RUN_S:.0} s ago") };
                    out.push(format!("memory guard: {holds}, {what}: nothing frozen"));
                }
            } else {
                // the newest started; on a tie the first, as Python's max
                // fallback: a job with no start time counts as 0, as Python (`or 0`)
                let j = growing.iter().fold(growing[0], |best, c| if c.f64("started").unwrap_or(0.0) > best.f64("started").unwrap_or(0.0) { c } else { best });
                let mut reason = format!("jobs memory at {:.1} of {:.0} GB", used as f64 / (1u64 << 30) as f64, cap as f64 / (1u64 << 30) as f64);
                if self.in_fair_run(j, now) {
                    reason.push_str(&format!("; hard floor, so its fair run ends early ({} left under the cap, {} free on the machine)", gb(cap.saturating_sub(used)), gb(avail)));
                }
                let auto = json!({"t": now, "reason": reason, "slice_bytes": used});
                let (ok, msg) = pause_job(state, be, j.id(), Some(&auto))?;
                self.last_freeze = now;
                if ok {
                    state.update_job(j.id(), |r| {
                        r.set("guard_freezes", freezes(j, now) + 1);
                        r.set("guard_froze_at", now);
                        // fallback: a job never paused has no paused seconds
                        r.set(FROZE_PAUSED_KEY, j.f64("paused_sec").unwrap_or(0.0));
                    })?;
                    log_line(&mut out, j, &format!("paused by the memory guard: {reason}"));
                    out.push(format!("froze {}: {reason}", j.id()));
                    swap_out(state, be, j, &mut out)?;
                } else {
                    out.push(format!("memory guard: could not freeze {}: {msg}", j.id()));
                }
            }
        }

        // at the floor the last working job here is not frozen: the kernel's limit on the jobs acts, and the guard says so
        let last = match (working.as_slice(), local.as_slice()) {
            ([j], _) | (_, [j]) => Some(*j),
            _ => None,
        };
        match last {
            Some(j) if floor => {
                if self.floor.as_ref().is_none_or(|(id, _)| id != j.id()) {
                    // fallback: a job with no name is shown by its ID
                    let name = j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id());
                    let note = format!("memory guard: one job left running at the floor: {name} ({}); {holds}, {} free on the machine{}", j.id(), gb(avail), largest(be, &jobs));
                    let rec = state.update_job(j.id(), |r| {
                        // fallback: a record with no count has had no floor event yet
                        let n = r.i64("floor_events").unwrap_or(0) + 1;
                        r.set("floor_events", n);
                        r.set("floor_note", note.clone());
                    })?;
                    // fallback: the count was set just above
                    let line = format!("{note} (event {})", rec.i64("floor_events").unwrap_or(0));
                    log_line(&mut out, j, &line);
                    out.push(line);
                }
                self.floor = Some((j.id().to_string(), now));
            }
            _ => {
                if self.floor.as_ref().is_some_and(|(_, t)| now - t >= GAP_S) {
                    self.floor = None;
                }
            }
        }
        for j in jobs.iter().filter(|j| j.get("floor_note").is_some() && self.floor.as_ref().is_none_or(|(id, _)| id != j.id())) {
            // a note whose floor state has ended, or one an earlier guard left (the one written above is not in `jobs` yet)
            state.update_job(j.id(), |r| {
                r.remove("floor_note");
            })?;
        }

        // nothing is kept for an ended job; a "cannot help" note also goes once the job's freeze count has started again
        self.bad.retain(|k, _| jobs.iter().any(|j| j.is_live() && j.id() == k));
        for j in jobs.iter().filter(|j| j.get("stuck_note").is_some() && (!j.is_live() || freezes(j, now) == 0)) {
            state.update_job(j.id(), |r| {
                r.remove("stuck_note");
            })?;
        }

        // The job list of the start of this poll, as Python reads it once: a job frozen just now is looked at in the next poll.
        let mut paused: Vec<&JobRecord> = jobs.iter().filter(|j| j.state() == "paused" && auto_t(j).is_some()).collect();
        paused.sort_by(|a, b| auto_t(a).expect("filtered on auto_paused").total_cmp(&auto_t(b).expect("filtered on auto_paused")));
        let mut frozen: Vec<&JobRecord> = Vec::new();
        for j in paused {
            // the kernel killed the frozen job at the cap: record it as the memory kill it was
            if let Some(note) = be.oom_killed(j) {
                if fail_oom(state, j.id(), &note)? {
                    memlog::kill(state, self.log_limits, be, j.id(), &note);
                    out.push(format!("{} was killed for memory while frozen: recorded as failed", j.id()));
                }
                continue;
            }
            frozen.push(j);
        }
        // thawing, and saying why not
        let gap = now - self.last_thaw >= GAP_S;
        let none_here = local.is_empty();
        let stalled = if none_here {
            Some("no other job is running".to_string())
        } else if gap && local.iter().all(|j| self.idle(j.id(), now)) {
            Some(format!("no running job used CPU for {IDLE_S:.0} s"))
        } else {
            None
        };
        // fallback: a paused job whose memory cannot be read counts as holding none, so its whole need must fit
        let held_of = |j: &JobRecord| j.str("cgroup").and_then(|c| be.cgroup_held(c).ok()).unwrap_or(0);
        let limit = cap - FLOOR_ROOM.min(cap / 20);
        // What a thaw may add: what admission keeps for the paused job beyond what it holds (swapped memory included). One
        // figure on both sides, so a job admission has room beside is never left paused for want of that room.
        // fallback: a paused job that never started keeps nothing, so its thaw adds nothing
        let takes = |j: &JobRecord| figure(j, now).map_or(0, |f| f.counted(Some(held_of(j))));
        // what admission keeps for the jobs that are not paused (claims too) beyond what they hold: a thaw leaves it to them
        let promised = if frozen.is_empty() {
            0
        } else {
            // fallback: a cgroup that cannot be read keeps its job's whole figure
            kept(jobs.iter().filter(|j| j.is_live() && j.state() != "paused"), "", now, &|cg| be.cgroup_held(cg).ok()).of_cap().0
        };
        // what comes back at once stays clear of the floor; with all that is kept, the cap is admission's own test
        let fits = |j: &JobRecord| used + swapped(j).0 <= limit && used + promised + takes(j) <= cap;
        // A stalled queue's thaw goes by the figure admission has (history's where there is one), not by `--mem`.
        let stalled_takes = |j: &JobRecord| {
            let reserved = figure(j, now).expect("a paused job has a figure").reserved;
            swapped(j).0 + may_take_of(reserved.0, mem_limit(j), held_of(j) + swapped(j).0)
        };
        // what jobs just thawed may still take
        let coming: u64 = local.iter().filter(|j| self.in_fair_run(j, now)).map(|j| may_take(j, held_of(j))).sum();
        let exempt = local.iter().any(|j| self.in_fair_run(j, now));
        let crowded = exempt && (used + coming) as f64 > THAW_FRAC * cap as f64;
        // too near the floor for any thaw but that of a stalled queue
        let tight = floor || avail < THAW_AVAIL;
        let mut order = frozen.clone();
        if stalled.is_some() {
            // smallest remaining need first (so one that fits, if any does); then closest to done, else the oldest (stable sort)
            order.sort_by(|a, b| {
                // fallback: a job with no estimate sorts after every job with one; one with no start time counts as 0
                let key = |j: &JobRecord| (stalled_takes(j), seconds_left(j).unwrap_or(f64::INFINITY), j.f64("started").unwrap_or(0.0));
                let (ka, kb) = (key(a), key(b));
                ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1)).then(ka.2.total_cmp(&kb.2))
            });
        } else if !gap {
            order.clear();
        }
        if now - self.last_freeze < GAP_S {
            order.clear();
        }
        let mut thawed = None;
        for j in order {
            let paused_for = now - auto_t(j).expect("filtered on auto_paused");
            // `used` includes the frozen job's memory, less what was swapped out
            let why = if let Some(why) = &stalled {
                // a stalled queue is worse than a tight one, and the job's memory is in the total already
                let mut why = why.clone();
                if floor {
                    why.push_str(&format!("; thawed under the hard floor ({} free on the machine)", gb(avail)));
                }
                why
            } else if tight || crowded || !fits(j) {
                continue;
            } else if (used + swapped(j).0) as f64 <= THAW_FRAC * cap as f64 {
                "memory freed".to_string()
            } else if paused_for >= MAX_PAUSE_S {
                format!("paused {:.0} min, and it fits under the cap", paused_for / 60.0)
            } else {
                continue;
            };
            let check = match j.str("cgroup").filter(|c| !c.is_empty()) {
                Some(cg) => be.cgroup_held(cg).and_then(|_| be.is_active(j.id())),
                None => Err(Error::Record(format!("{} has no cgroup", j.id()))),
            };
            let not_active = match check {
                Ok(true) => None,
                Ok(false) => Some(format!("memory guard: not thawing {}: its unit is not active", j.id())),
                Err(e) => Some(format!("memory guard: not thawing {}: {e}", j.id())),
            };
            if let Some(line) = not_active {
                self.cannot(&mut out, j.id(), line, none_here, now);
                continue;
            }
            let after = py_round(paused_for);
            let (ok, msg) = resume_guard_paused(state, be, j.id())?;
            if !ok {
                self.cannot(&mut out, j.id(), format!("memory guard: could not thaw {}: {msg}", j.id()), none_here, now);
                continue;
            }
            let mut why = why;
            if stalled.is_some() && used + promised + stalled_takes(j) > cap {
                // the method's substitute when no paused job fits: named and numbered on the thaw's own line
                fallback::counted(1);
                why.push_str(&format!("; fallback #{} (stalled-queue thaw): it does not fit under the cap (may take {} more, the least of the paused)", fallback::count(), gb(stalled_takes(j))));
            }
            self.last_thaw = now;
            self.bad.remove(j.id());
            self.resumed.insert(j.id().to_string(), now);
            self.was_paused.remove(j.id()); // its fair run counts from now, not from the next poll
            state.update_job(j.id(), |r| r.set("auto_resumed", json!({"t": now, "after": after})))?;
            let on_job = if why == "memory freed" { String::new() } else { format!(": {why}") };
            log_line(&mut out, j, &format!("resumed by the memory guard after {after}s{on_job}"));
            out.push(format!("thawed {} after {after}s: {why}; {holds}", j.id()));
            thawed = Some(j.id().to_string());
            break;
        }

        // jobs paused and none thawed for long: say each minute what they wait for, here and on each of them
        let oldest = frozen.first().and_then(|j| auto_t(j));
        if thawed.is_none() && oldest.is_some_and(|t| now - t.max(self.last_thaw) >= WAIT_SAY_S) && now - self.last_wait_said >= SAY_EVERY_S {
            self.last_wait_said = now;
            // the largest holder among the jobs running here, else among the paused ones
            let holder = local.iter().chain(frozen.iter()).map(|j| (!local.iter().any(|l| l.id() == j.id()), held_of(j), *j)).min_by_key(|x| (x.0, u64::MAX - x.1));
            if let Some((_, bytes, on)) = holder {
                // fallback: a job with no name is shown by its ID
                let name = on.str("name").filter(|n| !n.is_empty()).unwrap_or(on.id());
                let waiting_on = format!("waiting on {name} (holds {})", gb(bytes));
                for j in &frozen {
                    let paused_for = now - auto_t(j).expect("filtered on auto_paused");
                    let mut note = format!("paused {:.0} min, {waiting_on}", (paused_for / 60.0).floor());
                    if paused_for >= MAX_PAUSE_S {
                        let more = takes(j);
                        let why = if tight {
                            format!("too near the hard floor ({holds}, {} free on the machine)", gb(avail))
                        } else if !fits(j) {
                            format!("{holds}, running jobs keep {} more and it may still take {}", gb(promised), gb(more))
                        } else {
                            "another job's thaw or freeze comes first".to_string()
                        };
                        note.push_str(&format!("; cannot resume: {why}"));
                    }
                    let g = state.lock_db()?;
                    let mut r = state.read_job(j.id())?;
                    if r.get("auto_paused").is_some() {
                        r.set("wait_note", note);
                        state.write_job(&g, &mut r)?;
                    }
                }
                out.push(format!("memory guard: {} paused, none thawed for {:.0} min; {waiting_on}; {holds}", frozen.len(), ((now - oldest.expect("checked above").max(self.last_thaw)) / 60.0).floor()));
            }
        }
        for j in jobs.iter().filter(|j| j.get("wait_note").is_some() && (auto_t(j).is_none() || thawed.as_deref() == Some(j.id()))) {
            state.update_job(j.id(), |r| {
                r.remove("wait_note");
            })?;
        }
        Ok(out)
    }

    /// The poll's own reading of a job's memory, kept at a lower rate (`memlog::Series`).
    fn keep_series(&mut self, state: &State, id: &str, now: f64, held: HeldBytes) {
        // nothing is built on a poll whose reading is not due: this runs for every job every second
        if !self.series.contains_key(id) {
            self.series.insert(id.to_string(), memlog::load_series(state.dir(), id));
        }
        let Some(series) = self.series.get_mut(id) else { return };
        let pushed = series.push(now, held);
        if pushed == memlog::Pushed::No {
            return;
        }
        if let Err(e) = memlog::save_series(state.dir(), id, series, pushed) {
            fallback::used_once(id, "held-memory series", e, "a series with points missing");
        }
    }

    /// Say that a paused job cannot be thawed: once, and again each minute while no job runs here.
    fn cannot(&mut self, out: &mut Vec<String>, id: &str, line: String, none_here: bool, now: f64) {
        if self.bad.get(id).is_none_or(|t| none_here && now - t >= SAY_EVERY_S) {
            self.bad.insert(id.to_string(), now);
            out.push(line);
        }
    }
}

/// What of a paused job's memory is in swap.
fn swapped(j: &JobRecord) -> HeldBytes {
    // fallback: a record with no figure had nothing swapped out
    HeldBytes(j.f64(MEM_SWAPPED_KEY).map_or(0, |n| n as u64))
}

/// A freeze keeps the job's memory resident, so it frees nothing: move that to swap. Where the kernel cannot, or moves too
/// little, the job stays frozen. It is not stopped and queued again: nothing says its command is safe to run twice.
fn swap_out(state: &State, be: &dyn Backend, j: &JobRecord, out: &mut Vec<String>) -> Result<()> {
    let cg = j.str("cgroup").expect("only jobs with a cgroup are frozen");
    let failed = |out: &mut Vec<String>, why: String| {
        fallback::used("memory reclaim of a frozen job", format!("{}: {why}", j.id()), "the job left frozen, holding its memory");
        log_line(out, j, &format!("memory not freed by the pause ({why}); the job stays frozen and holds it"));
    };
    let before = match be.cgroup_held(cg) {
        Ok(n) => n,
        Err(e) => {
            failed(out, e.to_string());
            return Ok(());
        }
    };
    let started = std::time::Instant::now();
    let asked = be.reclaim(cg, HeldBytes(before));
    let seconds = started.elapsed().as_secs_f64();
    let freed = match be.cgroup_held(cg) {
        Ok(after) => before.saturating_sub(after),
        Err(e) => {
            failed(out, e.to_string());
            return Ok(());
        }
    };
    if freed > 0 {
        state.update_job(j.id(), |r| {
            if r.state() == "paused" {
                r.set(MEM_SWAPPED_KEY, freed);
            }
        })?;
    }
    let moved = format!("{} of {} moved to swap", gb(freed), gb(before));
    match asked {
        Err(e) => failed(out, format!("{moved}: {e}")),
        Ok(()) if (freed as f64) < RECLAIM_MIN_FRAC * before as f64 => failed(out, format!("only {moved}")),
        Ok(()) => log_line(out, j, &format!("{moved} in {seconds:.1} s")),
    }
    Ok(())
}

/// How often the guard has frozen this job, counted again from 0 after [`FREEZE_FORGET_S`] of running without a freeze. Time
/// paused does not count: a pause longer than that would forget every freeze, and the job would cycle without end.
fn freezes(j: &JobRecord, now: f64) -> i64 {
    if let Some(at) = j.f64("guard_froze_at") {
        // fallback: an older guard wrote no total, and 0 forgets the freeze later, never sooner
        let before = j.f64(FROZE_PAUSED_KEY).unwrap_or_else(|| {
            fallback::used_once(j.id(), "paused seconds at the last freeze", "an older guard froze it", "0, so all its pauses are left out");
            0.0
        });
        // fallback: a running job has no current pause
        let now_paused = if j.state() == "paused" { j.f64("paused_at").map_or(0.0, |p| now - p) } else { 0.0 };
        // fallback: a job never resumed has no paused seconds
        let paused_since = j.f64("paused_sec").unwrap_or(0.0) - before + now_paused;
        if now - at - paused_since >= FREEZE_FORGET_S {
            return 0;
        }
    }
    // fallback: a record with no count has not been frozen by the guard
    j.i64("guard_freezes").unwrap_or(0)
}

/// What the job may come to hold: the stated need its start recorded, else its `--mem`. Never the reservation admission uses
/// (a thaw goes by that, see [`Guard::step`]).
fn need(j: &JobRecord) -> StatedNeed {
    // fallback: a job with neither is not expected to take more than it holds
    StatedNeed(j.f64(MEM_NEED_KEY).map(|n| n as u64).or_else(|| mem_limit(j)).unwrap_or(0))
}

/// What the job may still take beyond the `held` it has now. One that has outgrown its stated need is judged by what it
/// holds, as a new run is sized: up to [`HISTORY_MARGIN`] x that, at most its `--mem`.
fn may_take(j: &JobRecord, held: u64) -> u64 {
    let StatedNeed(stated) = need(j);
    may_take_of(stated, mem_limit(j), held)
}

/// [`may_take`] of a job expected to come to `expected`, whose `--mem` is `limit`.
fn may_take_of(expected: u64, limit: Option<u64>, held: u64) -> u64 {
    if expected == 0 || held < expected {
        return expected.saturating_sub(held);
    }
    grown_to(held, limit) - held
}

/// The end of the floor note: the job the kernel would most likely kill, the largest holder, running or paused.
fn largest(be: &dyn Backend, jobs: &[JobRecord]) -> String {
    let held = jobs.iter().filter(|j| matches!(j.state(), "running" | "paused")).filter_map(|j| {
        // fallback: a job whose memory cannot be read is not named
        Some((be.cgroup_held(j.str("cgroup")?).ok()?, j))
    });
    match held.max_by_key(|x| x.0) {
        Some((bytes, j)) => {
            // fallback: a job with no name is shown by its ID
            let name = j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id());
            let paused = if j.state() == "paused" { ", paused" } else { "" };
            format!("; the kernel would most likely kill {name} ({}), holding {}{paused}", j.id(), gb(bytes))
        }
        None => "; no job's memory can be read".to_string(),
    }
}

/// Seconds a paused job still needs, from its PROGRESS line, else from its `--eta`; None when neither says.
fn seconds_left(j: &JobRecord) -> Option<f64> {
    // fallback: a record with no pause time or paused total counts as 0 run, 0 paused
    let ran = (j.f64("paused_at")? - j.f64("started")? - j.f64("paused_sec").unwrap_or(0.0)).max(0.0);
    if let Some(p) = j.str("log").and_then(log_progress).filter(|p| p.frac > 0.0) {
        return Some(ran * (1.0 - p.frac) / p.frac);
    }
    // an eta already passed says nothing about what is left
    j.str("eta").and_then(when::eta_seconds).filter(|e| *e > ran).map(|e| e - ran)
}

/// `auto_paused.t` of a record the guard froze. A record whose `auto_paused` is not an object with a number `t` is not
/// the guard's (Python would raise on it; this build leaves it alone and says nothing).
fn auto_t(j: &JobRecord) -> Option<f64> {
    j.get("auto_paused")?.get("t")?.as_f64()
}

/// Append `\n### <time> <text>\n` to the job's log; a failure is reported in `out`, the guard goes on (as Python).
fn log_line(out: &mut Vec<String>, rec: &JobRecord, text: &str) {
    let r = (|| -> Result<()> {
        let path = rec.str("log").ok_or_else(|| Error::Record(format!("{} has no log path", rec.id())))?;
        let stamp = when::format_in(when::now(), &when::local_zone(), "%Y-%m-%d %H:%M:%S")?;
        append(std::path::Path::new(path), format!("\n### {stamp} {text}\n").as_bytes())
    })();
    if let Err(e) = r {
        out.push(format!("memory guard: could not write to the log of {}: {e}", rec.id()));
    }
}

/// Record a live job as failed by a memory kill (what its runner would have written). Returns whether it did.
pub fn fail_oom(state: &State, id: &str, note: &str) -> Result<bool> {
    let g = state.lock_db()?;
    let mut rec = state.read_job(id)?;
    if !rec.is_live() {
        return Ok(false);
    }
    rec.remove("auto_paused");
    rec.set("state", "failed");
    rec.set("exit", -9);
    rec.set(exit_cause::KEY, exit_cause::classify(-9, exit_cause::Facts { manager: exit_cause::Manager::OomKilled, ..exit_cause::Facts::ran(false, false) }).words());
    rec.set("ended", when::now());
    rec.set("note", note);
    rec.set("reason", note.chars().take(160).collect::<String>());
    state.write_job(&g, &mut rec)?;
    drop(g);
    let mut lines = Vec::new();
    log_line(&mut lines, &rec, &format!("failed (exit -9) {note}"));
    for l in lines {
        eprintln!("{l}");
    }
    Ok(true)
}

/// Start of `job memguard`: after a reboot the jobs slice has no cgroup until a job starts, so start the slice first and
/// its memory can be read from the first poll (18 Dec: the guard failed in a restart loop until the first job ran).
fn begin(be: &dyn Backend) -> Result<Guard> {
    be.ensure_jobs_slice()?;
    Ok(Guard::new())
}

/// `job memguard`: poll until an error. Prints one line per action; an unreadable jobs slice ends the process with the
/// cause (the service restarts it), it is not skipped.
pub fn main_loop(state: &State, be: &dyn Backend, log_limits: memlog::Limits) -> Result<()> {
    println!("memory guard: polling every {POLL_S} s; freeze at {:.0}% of the cap", FREEZE_FRAC * 100.0);
    let mut g = begin(be)?;
    g.log_limits = log_limits;
    loop {
        for line in g.step(state, be, when::now())? {
            println!("{line}");
        }
        std::thread::sleep(Duration::from_secs(POLL_S));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use crate::run::fake::Fake;

    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;

    struct Fx {
        st: State,
        be: Fake,
        g: Guard,
    }

    fn fx(name: &str) -> Fx {
        let st = State::new(scratch(name));
        st.ensure_dirs().unwrap();
        let mut be = Fake::new();
        be.cap = 10 * GB;
        Fx { st, be, g: Guard::new() }
    }

    impl Fx {
        fn job(&self, id: &str, state: &str, started: f64) {
            let rec = json!({"id": id, "state": state, "submitted": started, "started": started, "cgroup": format!("/cg/{id}"),
                "log": self.st.log_path(id).display().to_string()});
            let mut r = JobRecord::from_value(rec).unwrap();
            let g = self.st.lock_db().unwrap();
            self.st.write_job(&g, &mut r).unwrap();
        }
        fn held(&self, id: &str, b: u64) {
            self.be.cg_held.lock().unwrap().insert(format!("/cg/{id}"), b);
        }
        fn step(&mut self, now: f64) -> Vec<String> {
            self.g.step(&self.st, &self.be, now).unwrap()
        }
        fn acts(&self) -> Vec<String> {
            self.be.acts.lock().unwrap().clone()
        }
        fn rec(&self, id: &str) -> JobRecord {
            self.st.read_job(id).unwrap()
        }
    }

    /// Not a check: prints the time of one poll of the guard over 1,000 polls of 8 running jobs whose memory changes, one
    /// simulated second apart. `cargo test --release --lib guard_step_time -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn guard_step_time() {
        let mut f = fx("mg-time");
        let ids: Vec<String> = (0..8).map(|i| format!("1217-10000{i}-aa0{i}")).collect();
        for (i, id) in ids.iter().enumerate() {
            f.job(id, "running", 100.0 + i as f64);
        }
        let mut times = Vec::new();
        for n in 0..1000u64 {
            for (i, id) in ids.iter().enumerate() {
                f.held(id, (100 + (n * 7 + i as u64) % 50) * MB);
            }
            f.be.set_used(GB);
            let t = std::time::Instant::now();
            f.step(1000.0 + n as f64);
            times.push(t.elapsed().as_secs_f64() * 1e6);
        }
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        times.sort_by(f64::total_cmp);
        println!("guard_step_time median {:.1} us, mean {mean:.1} us", (times[499] + times[500]) / 2.0);
    }

    const A: &str = "1217-100000-aa01";
    const B: &str = "1217-100001-bb02";
    const C: &str = "1217-100002-cc03";

    #[test]
    fn freezes_the_newest_growing_job_at_90_percent_and_thaws_at_80() {
        let mut f = fx("mg-basic");
        f.job(A, "running", 100.0);
        f.job(B, "running", 200.0);
        f.held(A, 4 * GB);
        f.held(B, GB);
        f.be.set_used(5 * GB);
        assert!(f.step(1000.0).is_empty());
        f.be.set_used(95 * GB / 10); // 9.5 of 10: over 90 %
        f.held(B, GB + 100 * MB);
        // history is 10 s old only from 1010: at 1005 nothing is old enough to call growth
        let out = f.step(1005.0);
        assert!(out.len() == 1 && out[0].contains("no job is growing"), "history spans only 5 s: {out:?}");
        assert!(f.acts().is_empty());
        f.held(B, GB + 200 * MB);
        let out = f.step(1010.0);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0], format!("froze {B}: jobs memory at 9.5 of 10 GB"));
        assert_eq!(f.acts(), vec![format!("freeze:{B}")]);
        let r = f.rec(B);
        assert_eq!(r.state(), "paused");
        assert_eq!(r.get("auto_paused").unwrap()["t"], 1010.0);
        assert_eq!(r.get("auto_paused").unwrap()["reason"], "jobs memory at 9.5 of 10 GB");
        assert_eq!(r.get("auto_paused").unwrap()["slice_bytes"], 95 * GB / 10);
        let log = std::fs::read_to_string(f.st.log_path(B)).unwrap();
        assert!(log.starts_with("\n### 20") && log.contains(" paused by the memory guard: jobs memory at 9.5 of 10 GB\n"), "{log:?}");
        // still full: no thaw; at 79 %: thaw after the gap
        f.be.active.lock().unwrap().insert(B.into());
        f.be.set_used(81 * GB / 10);
        assert!(f.step(1021.0).is_empty(), "81 % is above 80 %");
        f.be.set_used(79 * GB / 10);
        let out = f.step(1022.0);
        assert_eq!(out, vec![format!("thawed {B} after 12s: memory freed; jobs hold 7.9 GB of 10.0 GB")]);
        let r = f.rec(B);
        assert_eq!(r.state(), "running");
        assert!(r.get("auto_paused").is_none());
        assert_eq!(r.get("auto_resumed").unwrap()["after"], 12);
        assert_eq!(f.acts(), vec![format!("freeze:{B}"), format!("thaw:{B}")]);
        assert!(std::fs::read_to_string(f.st.log_path(B)).unwrap().ends_with(" resumed by the memory guard after 12s\n"));
    }

    /// B, growing, holds 3 GB and is frozen at 9.5 of 10 GB.
    fn freeze_b(name: &str, leaves: Option<u64>) -> Fx {
        let mut f = fx(name);
        f.job(A, "running", 100.0);
        f.job(B, "running", 200.0);
        f.held(A, 4 * GB);
        f.held(B, 2 * GB);
        f.be.set_used(95 * GB / 10);
        *f.be.reclaim_leaves.lock().unwrap() = leaves;
        f.step(1000.0);
        f.held(B, 3 * GB);
        f.step(1010.0);
        assert_eq!(f.rec(B).state(), "paused");
        f
    }

    #[test]
    fn a_freeze_is_followed_by_a_swap_out_of_what_the_job_holds() {
        let mut f = freeze_b("mg-reclaim", Some(0));
        let asked = f.be.reclaims.lock().unwrap().clone();
        assert_eq!(asked, [(format!("/cg/{B}"), HeldBytes(3 * GB), vec![format!("freeze:{B}")])]);
        assert_eq!(f.rec(B).f64(MEM_SWAPPED_KEY), Some((3 * GB) as f64));
        assert!(std::fs::read_to_string(f.st.log_path(B)).unwrap().contains(" 3.0 GB of 3.0 GB moved to swap in "));
        // 6.5 GB stay resident; the 3 GB come back at the thaw, and 9.5 is above 80 %
        f.be.active.lock().unwrap().insert(B.into());
        f.be.set_used(65 * GB / 10);
        assert!(f.step(1021.0).is_empty(), "the swapped memory counts");
        // 4.9 + 3 = 7.9 of 10
        f.be.set_used(49 * GB / 10);
        assert!(f.step(1022.0)[0].starts_with(&format!("thawed {B}")));
        assert_eq!(f.rec(B).f64(MEM_SWAPPED_KEY), None);
    }

    #[test]
    fn a_swap_out_that_is_refused_or_frees_little_is_counted_and_logged_and_the_job_stays_frozen() {
        // refused; and one that leaves 2 of the 3 GB (a third moved, under half)
        for (name, leaves, says) in [("mg-refused", None, "0.0 GB of 3.0 GB moved to swap: memory.swap.max is 0"), ("mg-little", Some(2 * GB), "only 1.0 GB of 3.0 GB moved to swap")] {
            let before = crate::core::fallback::count();
            let mut f = freeze_b(name, leaves);
            assert!(crate::core::fallback::count() > before, "{name}");
            let log = std::fs::read_to_string(f.st.log_path(B)).unwrap();
            assert!(log.contains(&format!("memory not freed by the pause ({says}")), "{log}");
            f.step(1011.0);
            assert_eq!(f.rec(B).state(), "paused");
            assert_eq!(f.acts(), [format!("freeze:{B}")], "never stopped or started again");
        }
    }

    #[test]
    fn freezes_nothing_without_growth_or_with_one_job_and_says_why_once_per_gap() {
        let mut f = fx("mg-nogrow");
        f.job(A, "running", 100.0);
        f.job(B, "running", 200.0);
        f.held(A, 5 * GB);
        f.held(B, 5 * GB);
        f.be.set_used(95 * GB / 10);
        f.step(1000.0);
        let out = f.step(1010.0);
        assert_eq!(out, vec!["memory guard: jobs hold 9.5 GB of 10.0 GB, no job is growing: nothing frozen".to_string()]);
        assert!(f.step(1011.0).is_empty(), "the reason is said once per 10 s");
        assert!(!f.step(1021.0).is_empty());
        assert!(f.acts().is_empty());
        // a single running job is never frozen, however full
        let mut f = fx("mg-one");
        f.job(A, "running", 100.0);
        f.held(A, GB);
        f.be.set_used(10 * GB);
        f.step(1000.0);
        f.held(A, 2 * GB);
        let out = f.step(1010.0);
        assert!(out.is_empty(), "the floor was named at the first poll: {out:?}");
        assert!(f.acts().is_empty());
    }

    #[test]
    fn picks_the_newest_started_of_the_growing_jobs() {
        let mut f = fx("mg-newest");
        f.job(A, "running", 100.0);
        f.job(B, "running", 300.0);
        f.job(C, "running", 200.0);
        for (i, g) in [(A, GB), (B, GB), (C, GB)] {
            f.held(i, g);
        }
        f.be.set_used(10 * GB);
        f.step(1000.0);
        f.held(A, 2 * GB);
        f.held(C, 2 * GB); // B (newest) does not grow
        let out = f.step(1010.0);
        assert!(out[0].starts_with(&format!("froze {C}")), "{out:?}");
    }

    #[test]
    fn at_most_one_freeze_per_gap_and_a_job_below_the_growth_threshold_is_not_growing() {
        let mut f = fx("mg-gap");
        f.job(A, "running", 100.0);
        f.job(B, "running", 200.0);
        f.held(A, GB);
        f.held(B, GB);
        f.be.set_used(10 * GB);
        f.step(1000.0);
        f.held(B, GB + 15 * MB); // 15 MB < 16 MB
        assert_eq!(f.step(1010.0).len(), 1, "says no job is growing");
        assert!(f.acts().is_empty());
        f.held(B, GB + 31 * MB); // 16 MB above the sample 10 s ago
        let out = f.step(1020.0);
        assert!(out[0].starts_with(&format!("froze {B}")), "{out:?}");
        // the other job grows next: a second freeze waits for the gap
        f.held(A, 3 * GB);
        let out = f.step(1021.0);
        // A is now the one job left at the cap: named, not frozen
        assert!(out.len() == 1 && out[0].starts_with("memory guard: one job left running at the floor"), "{out:?}");
        assert_eq!(f.acts(), [format!("freeze:{B}")]);
    }

    #[test]
    fn acts_only_on_jobs_the_back_end_started() {
        let mut f = fx("mg-owns");
        f.job(A, "running", 100.0);
        f.job(B, "running", 200.0);
        let g = f.st.lock_db().unwrap();
        let mut r = f.rec(B);
        r.set("unit_prefix", "other-");
        f.st.write_job(&g, &mut r).unwrap();
        drop(g);
        f.held(A, GB);
        f.held(B, GB);
        f.be.set_used(10 * GB);
        f.step(1000.0);
        f.held(A, 2 * GB);
        f.held(B, 2 * GB);
        // only A is ours: one running job, so nothing is frozen even though B grew
        assert!(f.step(1010.0).is_empty());
        assert!(f.acts().is_empty());
    }

    #[test]
    fn an_unreadable_cgroup_is_skipped_and_said_once() {
        let mut f = fx("mg-bad");
        f.job(A, "running", 100.0);
        f.be.unreadable.lock().unwrap().insert(format!("/cg/{A}"));
        for t in 0..5 {
            assert!(f.step(1000.0 + t as f64).is_empty());
        }
        let out = f.step(1005.0);
        assert_eq!(out, vec![format!("memory guard: cannot read {A} for 5 polls, so it is not counted as running: /cg/{A}: memory.stat is unreadable")]);
        assert!(f.step(1006.0).is_empty());
        f.be.unreadable.lock().unwrap().clear();
        f.step(1007.0);
        f.be.unreadable.lock().unwrap().insert(format!("/cg/{A}"));
        assert_eq!((8..14).map(|t| f.step(1000.0 + t as f64).len()).sum::<usize>(), 1, "said again after it read well once");
    }

    #[test]
    fn a_frozen_job_killed_for_memory_is_recorded_failed_and_never_thawed() {
        let mut f = fx("mg-oom");
        f.job(A, "running", 100.0);
        let g = f.st.lock_db().unwrap();
        let mut r = f.rec(A);
        r.set("state", "paused");
        r.set("auto_paused", json!({"t": 900.0, "reason": "x", "slice_bytes": 1}));
        f.st.write_job(&g, &mut r).unwrap();
        drop(g);
        f.be.oom.lock().unwrap().insert(A.into(), "killed: out of memory: test note".into());
        f.be.set_used(GB);
        let out = f.step(1000.0);
        assert_eq!(out, vec![format!("{A} was killed for memory while frozen: recorded as failed")]);
        let r = f.rec(A);
        assert_eq!((r.state(), r.i64("exit"), r.str("note"), r.str("reason")), ("failed", Some(-9), Some("killed: out of memory: test note"), Some("killed: out of memory: test note")));
        assert!(r.get("auto_paused").is_none());
        assert_eq!(r.get(memlog::KILL_KEY).map(|k| (k["kind"].clone(), k["id"].clone())), Some((json!("kill"), json!(A))), "the kill's picture");
        assert!(f.acts().is_empty());
        assert!(std::fs::read_to_string(f.st.log_path(A)).unwrap().ends_with(" failed (exit -9) killed: out of memory: test note\n"));
    }

    #[test]
    fn a_job_frozen_now_is_looked_at_in_the_next_poll_as_pythons_guard_reads_its_job_list_once() {
        // Python MemGuard with fakes (reviewer's run, scenario oom_on_freeze): 1010 ['froze B: jobs memory at 10.0 of 10 GB'], then
        // state paused, then 1011 ['B was killed for memory while frozen: recorded as failed']
        let mut f = fx("mg-oom-on-freeze");
        f.job(A, "running", 100.0);
        f.job(B, "running", 200.0);
        f.held(A, GB);
        f.held(B, GB);
        f.be.set_used(10 * GB);
        f.step(1000.0);
        f.held(B, 2 * GB);
        f.be.oom.lock().unwrap().insert(B.into(), "killed: out of memory: test note".into());
        let out = f.step(1010.0);
        assert_eq!(out, vec![format!("froze {B}: jobs memory at 10.0 of 10 GB")]);
        assert_eq!(f.rec(B).state(), "paused");
        // A is now the one job left, with the jobs at their cap: named, then the dead frozen one is recorded
        let out = f.step(1011.0);
        assert!(out[0].starts_with("memory guard: one job left running at the floor"), "{out:?}");
        assert_eq!(out[1..], [format!("{B} was killed for memory while frozen: recorded as failed")]);
        assert_eq!(f.rec(B).state(), "failed");
    }

    #[test]
    fn a_jobs_slice_with_no_cgroup_is_an_error_not_zero_memory_held() {
        // Python `MemGuard.poll`: `jobs.slice memory.stat is unreadable` raises, the guard exits and the service restarts it
        let mut f = fx("mg-no-slice");
        f.be.no_slice.store(true, std::sync::atomic::Ordering::SeqCst);
        let e = f.g.step(&f.st, &f.be, 1000.0).unwrap_err();
        assert!(e.to_string().contains("jobs.slice has no cgroup"), "{e}");
    }

    #[test]
    fn a_job_paused_by_hand_is_never_thawed() {
        let mut f = fx("mg-hand");
        f.job(A, "paused", 100.0); // no auto_paused
        f.be.active.lock().unwrap().insert(A.into());
        f.be.set_used(GB);
        assert!(f.step(1000.0).is_empty());
        assert!(f.acts().is_empty());
    }

    #[test]
    fn a_frozen_job_whose_unit_is_gone_is_not_thawed_and_said_once() {
        let mut f = fx("mg-gone");
        f.job(A, "running", 100.0);
        let g = f.st.lock_db().unwrap();
        let mut r = f.rec(A);
        r.set("state", "paused");
        r.set("auto_paused", json!({"t": 900.0, "reason": "x", "slice_bytes": 1}));
        f.st.write_job(&g, &mut r).unwrap();
        drop(g);
        f.be.set_used(GB);
        assert_eq!(f.step(1000.0), vec![format!("memory guard: not thawing {A}: its unit is not active")]);
        assert!(f.step(1011.0).is_empty());
        assert!(f.acts().is_empty());
    }

    #[test]
    fn thaws_the_oldest_frozen_job_first_one_per_gap() {
        let mut f = fx("mg-order");
        for (id, t) in [(A, 950.0), (B, 900.0)] {
            f.job(id, "running", 100.0);
            let g = f.st.lock_db().unwrap();
            let mut r = f.rec(id);
            r.set("state", "paused");
            r.set("auto_paused", json!({"t": t, "reason": "x", "slice_bytes": 1}));
            f.st.write_job(&g, &mut r).unwrap();
            f.be.active.lock().unwrap().insert(id.into());
        }
        f.be.set_used(GB);
        assert_eq!(f.step(1000.0), vec![format!("thawed {B} after 100s: no other job is running; jobs hold 1.0 GB of 10.0 GB")]);
        assert!(f.step(1005.0).is_empty(), "one thaw per 10 s");
        assert_eq!(f.step(1010.0), vec![format!("thawed {A} after 60s: memory freed; jobs hold 1.0 GB of 10.0 GB")]);
    }

    #[test]
    fn the_guard_starts_the_jobs_slice_so_a_fresh_boot_is_read() {
        let mut f = fx("mg_fresh_boot");
        f.be.no_slice.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(f.g.step(&f.st, &f.be, 1000.0).is_err(), "without the start, a slice with no cgroup is an error");
        let mut g = begin(&f.be).unwrap();
        assert!(g.step(&f.st, &f.be, 1000.0).is_ok());
        assert_eq!(f.be.acts.lock().unwrap().as_slice(), ["start-slice"]);
    }

    // ---- the guard can never leave every job paused (incident of 25 Dec 2026)

    const D: &str = "1217-100003-dd04";
    const E: &str = "1217-100004-ee05";
    const R: &str = "1217-100005-ff06";

    impl Fx {
        fn set(&self, id: &str, key: &str, v: serde_json::Value) {
            self.st.update_job(id, |r| r.set(key, v)).unwrap();
        }
        /// A job the guard paused at `at`, started at `started`.
        fn paused(&self, id: &str, started: f64, at: f64) {
            self.job(id, "paused", started);
            self.set(id, "auto_paused", json!({"t": at, "reason": "x", "slice_bytes": 1}));
            self.set(id, "paused_at", json!(at));
            self.set(id, "paused_from", json!("running"));
            self.be.active.lock().unwrap().insert(id.into());
        }
        fn cpu(&self, id: &str, seconds: f64) {
            self.be.cg_cpu.lock().unwrap().insert(id.into(), (seconds * 1e6) as u64);
        }
        fn log_of(&self, id: &str, text: &str) {
            std::fs::write(self.st.log_path(id), text).unwrap();
        }
    }

    fn thawed(out: &[String]) -> Vec<String> {
        out.iter().filter_map(|l| l.strip_prefix("thawed ")).map(|l| l.split(' ').next().unwrap().to_string()).collect()
    }

    #[test]
    fn five_paused_jobs_and_one_idle_on_job_near_the_cap_are_not_left_paused() {
        let mut f = fx("mg-incident");
        f.be.cap = 12 * GB;
        for (i, (id, held)) in [(A, 4300), (B, 1400), (C, 1800), (D, 500), (E, 1600)].into_iter().enumerate() {
            f.paused(id, 100.0 + i as f64, 900.0 + i as f64);
            f.held(id, held * MB);
        }
        f.log_of(C, "PROGRESS 5/6 nearly there\n");
        f.job(R, "running", 950.0); // `job run --on`: only its ssh client is here
        f.set(R, "on", json!("node1"));
        f.held(R, 60 * MB);
        f.job("1217-100006-aa07", "waiting", 0.0);
        f.be.set_used(11 * GB); // 9.4 GB paused, 1.3 GB of waiting runners: over 80 %
        let out = f.step(1000.0);
        assert_eq!(thawed(&out), [C], "{out:?}");
        assert_eq!(f.rec(C).state(), "running");
        // one at once: the others wait for memory or the next stall
        assert!(thawed(&f.step(1001.0)).is_empty());
        assert!(thawed(&f.step(1030.0)).is_empty());
    }

    #[test]
    fn with_no_running_job_the_one_closest_to_done_resumes_at_once_else_the_oldest() {
        // ran 300 s of an eta of 310 s: 10 s left; ran 300 s of 1000 s: 700 s left; B is older but has neither
        let mut f = fx("mg-eta");
        f.paused(A, 600.0, 900.0);
        f.set(A, "eta", json!("1000s"));
        f.paused(B, 100.0, 910.0);
        f.paused(C, 600.0, 900.0);
        f.set(C, "eta", json!("310s"));
        f.be.set_used(95 * GB / 10);
        assert_eq!(thawed(&f.step(1000.0)), [C]);
        // no progress and no eta anywhere: the oldest started, not the longest paused
        let mut f = fx("mg-oldest");
        f.paused(A, 200.0, 800.0);
        f.paused(B, 100.0, 900.0);
        f.be.set_used(95 * GB / 10);
        assert_eq!(thawed(&f.step(1000.0)), [B]);
    }

    #[test]
    fn a_running_job_without_cpu_for_a_minute_gets_a_paused_one_resumed_and_a_busy_one_does_not() {
        for (used_cpu, want) in [(0.01, vec![A.to_string()]), (30.0, vec![])] {
            let mut f = fx(if want.is_empty() { "mg-busy" } else { "mg-idle" });
            f.paused(A, 100.0, 900.0);
            f.job(R, "running", 200.0);
            f.held(R, GB);
            f.be.set_used(9 * GB); // 90 %: the 80 % rule does not thaw
            f.cpu(R, 5.0);
            assert!(thawed(&f.step(1000.0)).is_empty());
            assert!(thawed(&f.step(1030.0)).is_empty(), "half a minute is not a minute");
            f.cpu(R, 5.0 + used_cpu);
            assert_eq!(thawed(&f.step(1061.0)), want);
        }
    }

    #[test]
    fn a_resumed_job_has_a_fair_run_before_it_is_paused_for_growing() {
        let mut f = fx("mg-fair");
        f.be.cap = 100 * GB;
        f.job(R, "running", 100.0);
        f.paused(A, 200.0, 900.0);
        f.held(R, GB);
        f.be.set_used(10 * GB);
        assert_eq!(thawed(&f.step(1000.0)), [A]); // under 80 %
        f.be.set_used(95 * GB);
        for t in [1001.0, 1011.0, 1021.0, 1041.0, 1059.0] {
            f.held(A, (t as u64 - 900) * 20 * MB);
            let out = f.step(t);
            assert!(!out.iter().any(|l| l.starts_with("froze")), "{t}: {out:?}");
        }
        assert!(f.acts().iter().all(|a| !a.starts_with("freeze")));
        f.held(A, 8 * GB);
        let out = f.step(1061.0);
        assert!(out.iter().any(|l| l.starts_with(&format!("froze {A}: "))), "{out:?}");
    }

    #[test]
    fn a_job_resumed_by_hand_has_a_fair_run_too() {
        let mut f = fx("mg-fair-hand");
        f.be.cap = 100 * GB;
        f.job(R, "running", 100.0);
        f.paused(A, 200.0, 900.0);
        f.held(R, GB);
        f.be.set_used(95 * GB);
        f.cpu(R, 1.0);
        f.step(1000.0);
        assert!(crate::run::control::resume_job(&f.st, &f.be, A).unwrap().0);
        for t in [1001.0, 1011.0, 1021.0] {
            f.held(A, (t as u64 - 900) * 20 * MB);
            f.cpu(R, t);
            assert!(!f.step(t).iter().any(|l| l.starts_with("froze")), "{t}");
        }
    }

    #[test]
    fn at_the_hard_floor_a_resumed_job_is_paused_and_the_numbers_are_named() {
        for (name, avail, used) in [("mg-floor-machine", GB / 2, 95 * GB), ("mg-floor-cap", 64 * GB, 100 * GB - 100 * MB)] {
            let mut f = fx(name);
            f.be.cap = 100 * GB;
            f.job(R, "running", 100.0);
            f.paused(A, 200.0, 900.0);
            f.held(R, GB);
            f.be.set_used(10 * GB);
            f.step(1000.0);
            f.be.set_used(used);
            f.be.avail.store(avail, std::sync::atomic::Ordering::SeqCst);
            f.held(A, GB);
            f.step(1001.0);
            f.held(A, 2 * GB);
            let out = f.step(1011.0);
            let line = out.iter().find(|l| l.starts_with(&format!("froze {A}: "))).unwrap_or_else(|| panic!("{name}: {out:?}"));
            assert!(line.contains("hard floor") && line.contains("free on the machine") && line.contains("of 100 GB"), "{line}");
            let why = f.rec(A).get("auto_paused").unwrap()["reason"].as_str().unwrap().to_string();
            assert!(why.contains("hard floor"), "{why}");
            assert!(std::fs::read_to_string(f.st.log_path(A)).unwrap().contains("hard floor"));
        }
    }

    #[test]
    fn the_last_running_job_is_never_paused_at_the_floor_and_the_state_is_named_and_counted() {
        let mut f = fx("mg-last");
        f.job(A, "running", 100.0);
        f.job(R, "running", 200.0); // an --on job is not a runnable job here
        f.set(R, "on", json!("node1"));
        f.log_of(A, "");
        f.held(A, 9 * GB);
        f.held(R, GB / 2);
        f.be.set_used(10 * GB);
        let out = f.step(1000.0);
        let said: Vec<&String> = out.iter().filter(|l| l.starts_with("memory guard: one job left running at the floor")).collect();
        assert_eq!(said.len(), 1, "{out:?}");
        assert!(said[0].contains(A) && said[0].contains("10.0 GB of 10.0 GB") && said[0].contains("(event 1)"), "{}", said[0]);
        f.held(A, 10 * GB);
        assert!(f.step(1010.0).is_empty(), "one line per event, not per poll");
        assert!(f.acts().is_empty());
        let r = f.rec(A);
        assert_eq!(r.i64("floor_events"), Some(1));
        let note = crate::cli::status::warn_note(&r, 1010.0).expect("on the dashboard's warning line");
        assert!(note.starts_with("memory guard: one job left running at the floor"), "{note}");
        // the floor is left: the warning goes; hit again: a second event
        f.be.set_used(GB);
        f.step(1020.0);
        f.step(1031.0);
        assert_eq!(crate::cli::status::warn_note(&f.rec(A), 1031.0), None);
        f.be.set_used(10 * GB);
        let out = f.step(1040.0);
        assert!(out.iter().any(|l| l.contains("(event 2)")), "{out:?}");
        assert_eq!(f.rec(A).i64("floor_events"), Some(2));
    }

    #[test]
    fn a_pause_and_a_resume_each_name_the_job_the_reason_and_the_numbers() {
        let mut f = fx("mg-lines");
        f.paused(A, 100.0, 900.0);
        // it holds all it may (its --mem), so the thaw takes nothing more
        f.set(A, "mem_limit", json!("1G"));
        f.set(A, "mem_reserve", json!(GB));
        f.held(A, GB);
        f.be.set_used(95 * GB / 10);
        assert_eq!(f.step(1000.0), vec![format!("thawed {A} after 100s: no other job is running; jobs hold 9.5 GB of 10.0 GB")]);
        let mut f = fx("mg-lines-mem");
        f.job(R, "running", 100.0);
        f.paused(A, 100.0, 900.0);
        f.be.set_used(5 * GB);
        assert_eq!(f.step(1000.0), vec![format!("thawed {A} after 100s: memory freed; jobs hold 5.0 GB of 10.0 GB")]);
    }

    // ---- the guard never undoes its own freeze without a reason that still holds, and every freeze of a job is bounded

    const A1: &str = "1217-100000-aa01";

    impl Fx {
        fn running(&self, id: &str) -> bool {
            self.rec(id).state() == "running"
        }
        fn freezes(&self, id: &str) -> usize {
            self.acts().iter().filter(|a| **a == format!("freeze:{id}")).count()
        }
    }

    #[test]
    fn the_only_working_job_beside_an_idle_one_is_not_frozen_and_thawed_in_a_loop() {
        let mut f = fx("mg-flap-idle");
        f.job(A1, "running", 200.0);
        f.job(B, "running", 100.0);
        f.cpu(B, 5.0); // never moves again: idle from 1060
        let (mut a, mut said) = (6 * GB, vec![]);
        for t in 0..180u64 {
            if t >= 70 && f.running(A1) {
                a += 20 * MB;
            }
            f.cpu(A1, t as f64);
            f.held(A1, a);
            f.held(B, 2 * GB);
            f.be.set_used(a + 2 * GB);
            said.extend(f.step(1000.0 + t as f64));
        }
        assert_eq!(f.freezes(A1), 0, "{said:?}");
        let floor: Vec<&String> = said.iter().filter(|l| l.starts_with("memory guard: one job left running at the floor")).collect();
        assert!(floor.len() == 1 && floor[0].contains(A1) && floor[0].contains("(event 1)"), "{said:?}");
    }

    #[test]
    fn a_stall_thaw_waits_a_gap_after_the_freeze() {
        let mut f = fx("mg-gap-stall");
        f.job(A, "running", 200.0);
        f.job(B, "running", 100.0);
        f.held(B, GB);
        f.held(A, 8 * GB);
        f.be.set_used(9 * GB);
        f.step(1000.0);
        f.held(A, 85 * GB / 10);
        f.be.set_used(95 * GB / 10);
        assert!(f.step(1010.0).iter().any(|l| l.starts_with(&format!("froze {A}"))));
        f.be.active.lock().unwrap().insert(A.into());
        f.set(B, "state", json!("done"));
        for t in [1011.0, 1015.0, 1019.0] {
            assert!(thawed(&f.step(t)).is_empty(), "{t}");
        }
        assert_eq!(thawed(&f.step(1020.0)), [A]);
    }

    #[test]
    fn one_job_is_frozen_three_times_at_most_and_then_the_guard_says_it_cannot_help() {
        let mut f = fx("mg-bounded");
        f.job(A, "running", 300.0);
        f.job(B, "running", 200.0);
        f.set(A, "name", json!("grower"));
        f.be.active.lock().unwrap().insert(A.into());
        let (mut a, mut said, mut running_since) = (49 * GB / 10, vec![], 0u64);
        for t in 0..600u64 {
            f.cpu(A, t as f64);
            f.cpu(B, t as f64);
            // B gives memory back while A is frozen and takes it again 70 s after A runs again
            if f.running(A) {
                a += 2 * MB;
            } else {
                running_since = t + 1;
            }
            let b = if f.running(A) && t >= running_since + 70 { 4 * GB } else { GB };
            f.held(A, a);
            f.held(B, b);
            f.be.set_used(a + b);
            said.extend(f.step(1000.0 + t as f64));
        }
        assert_eq!(f.freezes(A), 3, "{said:?}");
        assert!(f.running(A));
        let cannot = "the guard cannot help: grower keeps growing";
        assert_eq!(said.iter().filter(|l| l.contains(cannot)).count(), 1, "{said:?}");
        assert!(std::fs::read_to_string(f.st.log_path(A)).unwrap().contains(cannot));
        assert!(crate::cli::status::warn_note(&f.rec(A), 2000.0).expect("on the job's warning line").contains(cannot));
    }

    #[test]
    fn a_job_frozen_for_the_machine_floor_stays_frozen_while_the_floor_holds() {
        let mut f = fx("mg-flap-floor");
        f.be.cap = 100 * GB;
        f.job(A, "running", 200.0);
        f.job(B, "running", 100.0);
        f.be.active.lock().unwrap().insert(A.into());
        f.be.avail.store(GB / 2, std::sync::atomic::Ordering::SeqCst);
        let mut a = 20 * GB;
        for t in 0..120u64 {
            f.cpu(A, t as f64);
            f.cpu(B, t as f64);
            if f.running(A) {
                a += 100 * MB;
            }
            f.held(A, a);
            f.held(B, 10 * GB);
            f.be.set_used(a + 10 * GB);
            f.step(1000.0 + t as f64);
        }
        assert_eq!(f.acts(), [format!("freeze:{A}")]);
        f.be.avail.store(8 * GB, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(thawed(&f.step(1120.0)), [A]);
    }

    /// A is paused at 900 holding 2 GB, R runs at 2 % of a core holding 6.5 GB; polls every 10 s until 2000.
    fn polling_job(name: &str, need: u64) -> (Fx, Vec<(f64, String)>) {
        let mut f = fx(name);
        f.paused(A, 100.0, 900.0);
        f.set(A, "mem_need", json!(need));
        f.held(A, 2 * GB);
        f.job(R, "running", 200.0);
        f.set(R, "name", json!("poller"));
        f.set(R, "mem_reserve", json!(65 * GB / 10)); // what it holds
        f.held(R, 65 * GB / 10);
        f.be.set_used(85 * GB / 10);
        let mut said = vec![];
        for t in (900..=2000).step_by(10) {
            f.cpu(R, t as f64 * 0.02);
            said.extend(f.step(t as f64).into_iter().map(|l| (t as f64, l)));
        }
        (f, said)
    }

    #[test]
    fn a_long_pause_beside_a_polling_job_is_said_each_minute_and_ends_after_15_minutes() {
        let (f, said) = polling_job("mg-poll-fits", 2 * GB);
        let waits: Vec<f64> = said.iter().filter(|(_, l)| l.contains("none thawed")).map(|(t, _)| *t).collect();
        assert_eq!(waits, (0..10).map(|i| 1200.0 + 60.0 * i as f64).collect::<Vec<_>>(), "{said:?}");
        assert!(said.iter().any(|(t, l)| *t == 1200.0 && l.contains("waiting on poller (holds 6.5 GB)")), "{said:?}");
        let thaws: Vec<f64> = said.iter().filter(|(_, l)| l.starts_with(&format!("thawed {A} "))).map(|(t, _)| *t).collect();
        assert_eq!(thaws, [1800.0], "{said:?}");
        assert!(f.rec(A).get("wait_note").is_none(), "the note goes with the pause");
    }

    #[test]
    fn a_long_pause_that_does_not_fit_under_the_cap_says_why_and_stays() {
        // 8.5 held + the 3 GB more that A may take is over the 10 GB cap
        let (f, said) = polling_job("mg-poll-big", 5 * GB);
        assert!(f.acts().is_empty(), "{said:?}");
        let note = f.rec(A).str("wait_note").expect("a note on the paused job").to_string();
        assert!(note.starts_with("paused 18 min, waiting on poller (holds 6.5 GB)") && note.contains("cannot resume") && note.contains("3.0 GB"), "{note}");
        assert!(crate::cli::out::paused_note(&f.rec(A)).unwrap().contains(&note));
    }

    #[test]
    fn a_second_thaw_waits_for_the_first_ones_fair_run_unless_the_total_stays_under_80_percent() {
        let mut f = fx("mg-two-thaws");
        f.paused(A, 100.0, 900.0);
        f.paused(B, 200.0, 910.0);
        f.set(A, "mem_need", json!(3 * GB));
        f.set(B, "mem_need", json!(2 * GB));
        for id in [A, B] {
            f.held(id, GB);
        }
        f.job(R, "running", 50.0);
        f.set(R, "mem_reserve", json!(5 * GB)); // what it holds
        f.held(R, 5 * GB);
        f.be.set_used(7 * GB);
        assert_eq!(thawed(&f.step(1000.0)), [A]);
        // 7 GB and the 2 GB more that A may take is over 8 GB
        for t in [1010.0, 1030.0, 1059.0] {
            assert!(thawed(&f.step(t)).is_empty(), "{t}");
        }
        assert_eq!(thawed(&f.step(1062.0)), [B]);
    }

    #[test]
    fn the_floor_note_names_the_largest_holder_even_when_it_is_paused() {
        let mut f = fx("mg-largest");
        f.paused(A, 100.0, 990.0);
        f.set(A, "name", json!("big-one"));
        f.held(A, 7 * GB);
        f.job(R, "running", 200.0);
        f.held(R, 25 * GB / 10);
        f.be.set_used(10 * GB);
        let out = f.step(1000.0);
        assert!(out.iter().any(|l| l.contains("one job left running at the floor") && l.contains("would most likely kill big-one") && l.contains("7.0 GB, paused")), "{out:?}");
    }

    #[test]
    fn a_job_paused_by_hand_after_the_list_was_read_is_not_resumed() {
        let mut f = fx("mg-race");
        f.paused(A, 100.0, 900.0);
        let dir = f.st.dir().to_path_buf();
        *f.be.meanwhile.lock().unwrap() = Some(Box::new(move || {
            State::new(dir).update_job(A, |r| {
                r.remove("auto_paused");
            })
            .unwrap();
        }));
        f.be.set_used(GB);
        assert!(thawed(&f.step(1000.0)).is_empty());
        assert!(f.acts().is_empty());
        assert_eq!(f.rec(A).state(), "paused");
    }

    #[test]
    fn a_failed_reading_of_the_only_running_job_is_not_no_job_running() {
        let mut f = fx("mg-one-bad-read");
        f.paused(A, 100.0, 900.0);
        f.job(R, "running", 200.0);
        f.held(R, 9 * GB);
        f.be.set_used(9 * GB);
        f.step(1000.0);
        f.be.unreadable.lock().unwrap().insert(format!("/cg/{R}"));
        for t in 1001..=1005 {
            assert!(f.step(t as f64).is_empty(), "{t}: the last good reading stands");
        }
        let out = f.step(1006.0);
        assert!(out.iter().any(|l| l.contains("cannot read") && l.contains(R)), "{out:?}");
        assert_eq!(thawed(&out), [A]);
    }

    #[test]
    fn a_job_that_cannot_be_thawed_is_said_again_while_every_job_is_paused() {
        let mut f = fx("mg-say-again");
        f.paused(A, 100.0, 900.0);
        f.be.active.lock().unwrap().clear();
        f.be.set_used(GB);
        let said = |o: Vec<String>| o.iter().filter(|l| l.starts_with(&format!("memory guard: not thawing {A}"))).count();
        assert_eq!(said(f.step(1000.0)), 1);
        assert_eq!(said(f.step(1030.0)), 0);
        assert_eq!(said(f.step(1060.0)), 1);
        assert_eq!(said(f.step(1120.0)), 1);
    }

    // ---- second review: unknown CPU history, the stall thaw, the machine floor's margin, the freeze count

    #[test]
    fn a_new_idle_job_does_not_get_the_only_worker_frozen_before_it_has_a_minute_of_history() {
        let mut f = fx("mg-unknown");
        f.job(A, "running", 200.0);
        f.job(B, "running", 100.0);
        f.cpu(B, 5.0); // never moves
        for t in 0..120u64 {
            f.cpu(A, t as f64);
            f.held(A, 4 * GB + t * 5 * MB);
            f.held(B, 5 * GB);
            f.be.set_used(9 * GB + t * 5 * MB);
            f.step(1000.0 + t as f64);
        }
        assert_eq!(f.freezes(A), 0, "{:?}", f.acts());
    }

    /// The paused jobs at 03:02:44 on 2 Jan 2027, when no running job used CPU and the guard thawed 2314, which did not
    /// fit. Cap, held bytes and reservations are the records' and `mem_log.jsonl`'s; 2314's reservation is what admission
    /// now gives it (its `--mem`).
    fn stalled_2_jan(name: &str, ids: &[&str]) -> Vec<String> {
        const T: f64 = 1000.0;
        // (id, started, paused at, held, mem_reserve, mem_need, progress line)
        let jobs: [(&str, f64, f64, u64, u64, u64, &str); 4] = [
            ("0102-025643-5603", T - 269.0, T - 167.0, 2837155840, 3964958720, 6979321856, ""),
            ("0102-025644-2314", T - 162.0, T - 107.0, 508239872, 6442450944, 6442450944, "PROGRESS 8/9 head_clivus_gross_bic"),
            ("0102-025619-3682", T - 288.0, T - 96.0, 3534118912, 5270481920, 6442450944, ""),
            ("0102-025549-1c93", T - 413.0, T - 69.0, 1614020608, 3407569920, 4294967296, "PROGRESS 4/6 new incl"),
        ];
        let mut f = fx(name);
        f.be.cap = 12884901888;
        for (id, started, at, held, reserve, stated, progress) in jobs.into_iter().filter(|j| ids.contains(&j.0)) {
            f.paused(id, started, at);
            f.set(id, "mem_reserve", json!(reserve));
            f.set(id, "mem_need", json!(stated));
            f.held(id, held);
            f.log_of(id, progress);
        }
        f.job(B, "running", T - 300.0);
        f.set(B, "mem_reserve", json!(3131796480u64));
        f.set(B, "held_peak", json!(179638272u64));
        f.held(B, 179638272);
        f.cpu(B, 5.0);
        // "jobs hold 9.6 GB of 12.0 GB"
        f.be.set_used(96 * GB / 10);
        let mut said = vec![];
        for t in 0..=60u32 {
            said.extend(f.step(T - 60.0 + f64::from(t)));
        }
        said.retain(|l| l.starts_with("thawed "));
        said
    }

    #[test]
    fn a_stalled_queue_thaws_the_job_that_fits_not_the_one_closest_to_done() {
        // 1c93 needs 1.67 GiB more and 1.9 GiB are left; 2314 (8/9 done) needs 5.5 GiB
        let got = stalled_2_jan("mg-2jan-pair", &["0102-025644-2314", "0102-025549-1c93"]);
        assert!(got.len() == 1 && got[0].starts_with("thawed 0102-025549-1c93 "), "{got:?}");
    }

    #[test]
    fn a_stalled_queue_thaws_the_smallest_remaining_need_first() {
        // still to take: 5603 1.05 GiB (1127802880 B), 3682 1.62, 1c93 1.67, 2314 5.53
        let got = stalled_2_jan("mg-2jan-all", &["0102-025643-5603", "0102-025644-2314", "0102-025619-3682", "0102-025549-1c93"]);
        assert!(got[0].starts_with("thawed 0102-025643-5603 "), "{got:?}");
        assert!(!got[0].contains("does not fit"), "{got:?}");
        // 60 s on, 5603 has a recorded peak, so it is kept at PEAK_KEEP_FACTOR x the 2.64 GiB it holds, not at its
        // reservation: 9.6 held + about 0.28 kept for it and B + 1.62 for 3682 is under 12, so 3682 thaws too
        assert!(got.len() == 2 && got[1].starts_with("thawed 0102-025619-3682 "), "{got:?}");
    }

    /// R running (reserved 8, holds 2, peak `r_peak`), P paused (reserved and stated 6, holds 3) under a 12 GB cap: the
    /// thaws of one poll. `others` holds beside them.
    fn thaw_beside(name: &str, r_peak: u64, n_reserves: Option<u64>) -> Vec<String> {
        let mut f = fx(name);
        f.be.cap = 12 * GB;
        f.job(R, "running", 100.0);
        f.set(R, "mem_reserve", json!(10 * GB));
        f.set(R, "held_peak", json!(r_peak));
        f.held(R, 2 * GB);
        f.paused(A, 100.0, 900.0);
        f.set(A, "mem_reserve", json!(6 * GB));
        f.set(A, "mem_need", json!(6 * GB));
        f.set(A, "held_peak", json!(3 * GB));
        f.held(A, 3 * GB);
        if let Some(n) = n_reserves {
            f.job(B, "running", 990.0);
            f.set(B, "mem_reserve", json!(n));
        }
        f.be.set_used(5 * GB);
        thawed(&f.step(1000.0))
    }

    #[test]
    fn with_r_kept_at_3_and_n_at_1_the_paused_job_may_thaw() {
        // used 5 + R about 0.2 more + N 1 more + P about 0.3 more = 6.5 <= 12
        assert_eq!(thaw_beside("mg-reviewer", 2 * GB, Some(GB)), [A]);
    }

    #[test]
    fn a_thaw_counts_what_running_jobs_are_kept_beyond_what_they_hold() {
        // R has held 10 of its 10: kept at 10, so 8 more than now; 5 + 8 + about 0.3 for P (holds 3) = 13.3 > 12
        assert_eq!(thaw_beside("mg-kept", 10 * GB, None), Vec::<String>::new());
    }

    fn tenth_gb(n: u64) -> u64 {
        n * GB / 10
    }

    /// (`--mem`, reservation, held, peak) of a job, in tenths of a GB.
    type Sizes = (u64, u64, u64, u64);

    /// A 12 GB cap, R running (busy) and P paused 950 s: the thaws of one poll, and what admission then has left for a new job.
    fn thaw_by_sizes(name: &str, p: Sizes, r: Sizes) -> (Vec<String>, i128) {
        thaw_after(name, 950.0, p, r)
    }

    /// [`thaw_by_sizes`] with P paused `paused_s` seconds.
    fn thaw_after(name: &str, paused_s: f64, p: Sizes, r: Sizes) -> (Vec<String>, i128) {
        let mut f = fx(name);
        f.be.cap = 12 * GB;
        f.job(R, "running", 100.0);
        f.paused(A, 100.0, 1000.0 - paused_s);
        for (id, (mem, reserve, held, peak)) in [(R, r), (A, p)] {
            f.set(id, "mem_limit", json!(format!("{}M", mem * 1024 / 10)));
            f.set(id, "mem_need", json!(tenth_gb(mem)));
            f.set(id, "mem_reserve", json!(tenth_gb(reserve)));
            f.set(id, "held_peak", json!(tenth_gb(peak)));
            f.held(id, tenth_gb(held));
        }
        let used = tenth_gb(r.2) + tenth_gb(p.2);
        f.be.set_used(used);
        let jobs = crate::core::state::all_jobs(&f.st).unwrap().jobs;
        let held = |cg: &str| f.be.cgroup_held(cg).ok();
        let room = f.be.cap as i128 - used as i128 - crate::run::memcheck::kept(&jobs, "", 1000.0, &held).of_cap().0 as i128;
        (thawed(&f.step(1000.0)), room)
    }

    #[test]
    fn a_job_reserved_below_its_mem_thaws_once_what_admission_keeps_for_it_fits() {
        // P: --mem 8, reserved 2.7, holds 2.6. R holds 6 and is kept at 9.3: 8.6 used + 3.3 promised + 0.1 = 12
        assert_eq!(thaw_by_sizes("mg-kept-p", (80, 27, 26, 26), (100, 93, 60, 100)).0, [A]);
        // kept at 9.4: 12.1 does not fit
        assert_eq!(thaw_by_sizes("mg-kept-p-no", (80, 27, 26, 26), (100, 94, 60, 100)).0, Vec::<String>::new());
    }

    #[test]
    fn whenever_admission_has_room_for_a_new_job_beside_a_paused_one_its_thaw_fits_too() {
        let mut states = 0;
        for (i, p_held) in [10, 30].into_iter().enumerate() {
            for p_reserve in [20, 40, 80] {
                for p_peak in [p_held, 2 * p_held] {
                    for (r_held, r_reserve) in [(20, 40), (50, 80), (50, 40)] {
                        for r_peak in [r_held, r_held * 2] {
                            let name = format!("mg-inv-{i}-{p_reserve}-{p_peak}-{r_held}-{r_reserve}-{r_peak}");
                            let (got, room) = thaw_by_sizes(&name, (80, p_reserve, p_held, p_peak), (100, r_reserve, r_held, r_peak));
                            if room > 0 {
                                states += 1;
                                assert_eq!(got, [A], "{name}: admission has {room} bytes left");
                            }
                        }
                    }
                }
            }
        }
        assert!(states > 20, "{states}");
    }

    #[test]
    fn an_outgrown_paused_job_thaws_only_with_room_to_grow_by_a_quarter() {
        // P reserved 2 and holds 3: 0.75 more. R holds all it is kept at. 11.4 used + 0.75 = 12.15 > 12
        assert_eq!(thaw_by_sizes("mg-grow-no", (80, 20, 30, 30), (100, 84, 84, 84)).0, Vec::<String>::new());
        // 11.0 used + 0.75 = 11.75
        assert_eq!(thaw_by_sizes("mg-grow", (80, 20, 30, 30), (100, 80, 80, 80)).0, [A]);
    }

    /// The bound on the invariant above: an ordinary thaw also waits for the jobs to hold 80 % of the cap or less, or for
    /// the pause to reach 15 minutes. Between 80 % and the cap, new jobs may start while a paused job waits that long.
    #[test]
    fn above_80_percent_a_paused_job_waits_15_minutes_though_admission_has_room() {
        let (p, r) = ((80, 40, 30, 30), (100, 70, 70, 70));
        // 10 of 12 GB held, 0.3 kept for P: room for a new job, yet no thaw after 2 minutes
        let (got, room) = thaw_after("mg-short", 120.0, p, r);
        assert!(got.is_empty() && room > 0, "{got:?} {room}");
        assert_eq!(thaw_after("mg-long", 950.0, p, r).0, [A]);
        // at 80 % or less, at once
        assert_eq!(thaw_after("mg-low", 120.0, p, (100, 60, 60, 60)).0, [A]);
    }

    /// A job frozen three times stays counted while it is paused: only 600 s of running forget a freeze.
    #[test]
    fn pauses_do_not_age_the_freeze_count_so_a_fourth_freeze_is_refused() {
        let mut f = fx("mg-cycle");
        f.job(A, "running", 200.0);
        f.job(B, "running", 100.0);
        f.be.active.lock().unwrap().insert(A.into());
        let (mut t, mut a, mut said) = (1000.0, 4 * GB, vec![]);
        for _ in 0..4 {
            // just over a minute of running, growing, with the jobs at 95 % of the cap
            for _ in 0..80 {
                t += 1.0;
                if f.running(A) {
                    a += 2 * MB;
                }
                f.cpu(A, t);
                f.cpu(B, t);
                f.held(A, a);
                f.held(B, 2 * GB);
                f.be.set_used(95 * GB / 10);
                said.extend(f.step(t));
            }
            // 15 minutes paused, then a thaw
            if !f.running(A) {
                t += 900.0;
                let paused = f.rec(A).f64("paused_sec").unwrap_or(0.0);
                f.set(A, "paused_sec", json!(paused + 900.0));
                f.set(A, "state", json!("running"));
                f.st.update_job(A, |r| {
                    r.remove("auto_paused");
                    r.remove("paused_at");
                })
                .unwrap();
            }
        }
        assert_eq!(f.freezes(A), 3, "{said:?}");
        assert!(said.iter().any(|l| l.contains("the guard cannot help")), "{said:?}");
    }

    #[test]
    fn a_stalled_thaw_that_does_not_fit_beside_the_kept_room_says_so() {
        let mut f = fx("mg-stall-kept");
        f.job(R, "running", 100.0);
        f.set(R, "mem_reserve", json!(8 * GB));
        f.set(R, "held_peak", json!(8 * GB));
        f.held(R, 2 * GB);
        f.cpu(R, 5.0); // never moves: idle after 60 s
        f.paused(A, 100.0, 990.0);
        f.set(A, "mem_reserve", json!(4 * GB));
        f.held(A, 2 * GB);
        // 4 used + 6 kept for R + 2 for A = 12 of 10; without R's kept room, 6
        f.be.set_used(4 * GB);
        let said: Vec<String> = (0..90u32).flat_map(|t| f.step(1000.0 + f64::from(t))).filter(|l| l.starts_with("thawed ")).collect();
        assert!(said.len() == 1 && said[0].contains("no running job used CPU") && said[0].contains("(stalled-queue thaw): it does not fit"), "{said:?}");
    }

    /// Nothing paused: nothing is reckoned for a thaw (a job with no recorded peak would be named as a fallback).
    #[test]
    fn with_nothing_paused_the_poll_reckons_no_kept_room() {
        let mut f = fx("mg-nothing-paused");
        let id = "1217-100077-aa77";
        f.job(id, "running", 100.0);
        f.held(id, GB);
        f.cpu(id, 1.0);
        f.be.set_used(GB);
        let before = crate::core::fallback::own::count();
        f.step(1000.0);
        assert_eq!(crate::core::fallback::own::count(), before);
    }

    #[test]
    fn a_stalled_queue_thaws_the_frozen_job_even_if_it_does_not_fit() {
        let mut f = fx("mg-stall-nofit");
        f.paused(A, 100.0, 990.0);
        f.set(A, "mem_need", json!(8 * GB));
        f.held(A, 4 * GB);
        f.job(B, "running", 50.0);
        f.held(B, 5 * GB);
        f.cpu(B, 5.0);
        f.be.set_used(9 * GB);
        let mut said = vec![];
        for t in 0..90u64 {
            said.extend(f.step(1000.0 + t as f64).into_iter().map(|l| (t, l)));
        }
        let thaws: Vec<&(u64, String)> = said.iter().filter(|(_, l)| l.starts_with(&format!("thawed {A} "))).collect();
        assert!(thaws.len() == 1 && thaws[0].0 == 60 && thaws[0].1.contains("does not fit"), "{said:?}");
        // a substitute, so named and numbered
        assert!(thaws[0].1.contains("(stalled-queue thaw): it does not fit"), "{said:?}");
    }

    #[test]
    fn a_job_frozen_for_the_machine_floor_waits_for_a_margin_above_it() {
        let mut f = fx("mg-wobble");
        f.be.cap = 100 * GB;
        f.job(A, "running", 200.0);
        f.job(B, "running", 100.0);
        f.be.active.lock().unwrap().insert(A.into());
        let mut a = 20 * GB;
        for t in 0..200u64 {
            // free memory wobbles around the 1 GB floor, never reaching 1.5 GB
            let avail = if (t / 15) % 2 == 0 { 9 * GB / 10 } else { 14 * GB / 10 };
            f.be.avail.store(avail, std::sync::atomic::Ordering::SeqCst);
            f.cpu(A, t as f64);
            f.cpu(B, t as f64);
            if f.running(A) {
                a += 100 * MB;
            }
            f.held(A, a);
            f.held(B, 10 * GB);
            f.be.set_used(a + 10 * GB);
            f.step(1000.0 + t as f64);
        }
        assert_eq!(f.acts(), [format!("freeze:{A}")]);
        f.be.avail.store(16 * GB / 10, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(thawed(&f.step(1200.0)), [A]);
        // with no job running it is thawed under the floor too, and says so
        let mut f = fx("mg-wobble-stall");
        f.paused(A, 100.0, 900.0);
        f.be.avail.store(GB / 2, std::sync::atomic::Ordering::SeqCst);
        f.be.set_used(GB);
        let out = f.step(1000.0);
        assert!(out.iter().any(|l| l.starts_with(&format!("thawed {A} ")) && l.contains("under the hard floor")), "{out:?}");
    }

    #[test]
    fn the_freeze_count_starts_again_after_ten_minutes_without_a_freeze() {
        let mut f = fx("mg-forget");
        f.job(A, "running", 300.0);
        f.job(B, "running", 200.0);
        // B is never a candidate, so every freeze the guard makes is A's
        f.set(B, "guard_freezes", json!(3));
        f.set(B, "guard_froze_at", json!(1e9));
        f.be.active.lock().unwrap().insert(A.into());
        let (mut a, mut frozen_at, mut running_since, mut was) = (49 * GB / 10, vec![], 0u64, true);
        for t in 0..1500u64 {
            f.cpu(A, t as f64);
            f.cpu(B, t as f64);
            // each time A runs again it starts from 4.9 GB and grows; B gives memory back while A is frozen
            let runs = f.running(A);
            if runs {
                a = if was { a + 2 * MB } else { 49 * GB / 10 };
            } else {
                running_since = t + 1;
            }
            was = runs;
            let b = if runs && t >= running_since + 70 { 4 * GB } else { GB };
            f.held(A, a);
            f.held(B, b);
            f.be.set_used(a + b);
            if f.step(1000.0 + t as f64).iter().any(|l| l.starts_with(&format!("froze {A}:"))) {
                frozen_at.push(t);
            }
        }
        assert!(frozen_at.len() >= 4, "{frozen_at:?}");
        assert!(frozen_at[3] - frozen_at[2] >= 600, "{frozen_at:?}");
    }

    #[test]
    fn an_ended_job_loses_the_guards_cannot_help_note() {
        let mut f = fx("mg-ended");
        f.job(A, "done", 100.0);
        f.set(A, "stuck_note", json!("memory guard: the guard cannot help: x keeps growing"));
        f.step(1000.0);
        assert!(f.rec(A).get("stuck_note").is_none());
    }

    #[test]
    fn the_held_peak_is_recorded_and_stays_on_done_failed_stopped_and_killed_jobs() {
        use crate::run::memcheck::HELD_PEAK_KEY;
        let mut f = fx("mg-held-peak");
        for id in [A, B, C, D] {
            f.job(id, "running", 100.0);
        }
        for (t, gb) in [(1000.0, 2), (1001.0, 3), (1002.0, 1)] {
            for id in [A, B, C, D] {
                f.held(id, gb * GB);
            }
            f.step(t);
        }
        for (id, state) in [(A, "done"), (B, "failed"), (C, "stopped")] {
            f.set(id, "state", json!(state));
        }
        assert!(fail_oom(&f.st, D, "killed for memory").unwrap());
        for id in [A, B, C, D] {
            assert_eq!(f.rec(id).i64(HELD_PEAK_KEY), Some(3 * GB as i64), "{}", f.rec(id).to_text());
        }
    }

    /// A is frozen holding 4 GB though its stated need was 2 GB; the jobs hold 8.8 of the 10 GB cap (the room ends at 9.5).
    fn outgrown(name: &str, limit: Option<&str>) -> (Fx, Vec<String>) {
        let mut f = fx(name);
        f.paused(A, 100.0, 900.0);
        f.set(A, "mem_need", json!(2 * GB));
        if let Some(limit) = limit {
            f.set(A, "mem_limit", json!(limit));
        }
        f.held(A, 4 * GB);
        f.job(R, "running", 200.0);
        f.cpu(R, 1.0);
        f.held(R, 48 * GB / 10);
        f.be.set_used(88 * GB / 10);
        f.step(1795.0);
        f.cpu(R, 30.0);
        let out = f.step(1860.0);
        (f, out)
    }

    #[test]
    fn a_job_that_outgrew_its_need_is_not_taken_to_need_nothing_more() {
        // it may grow to 1.25 x the 4 GB it holds: 1 GB more, and that does not fit
        let (f, out) = outgrown("mg-outgrown", None);
        assert!(thawed(&out).is_empty(), "{out:?}");
        assert!(f.rec(A).str("wait_note").expect("a note").contains("may still take 1.0 GB"), "{}", f.rec(A).to_text());
        // at its --mem it can take no more, so it fits
        let (_, out) = outgrown("mg-outgrown-capped", Some("4G"));
        assert_eq!(thawed(&out), [A], "{out:?}");
    }
}
