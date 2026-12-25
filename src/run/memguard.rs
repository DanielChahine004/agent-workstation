//! The memory guard (job.py:1441-1617, `MemGuard`): freezes the newest growing job before the jobs cap kills one, thaws it
//! when memory frees, and never leaves the machine with only paused jobs. Memory is anon + shmem (what the start check
//! counts), not page cache.
//!
//! Flow of one poll ([`Guard::step`]): read cap, jobs memory and the machine's free memory -> read each running job's memory
//! and CPU time into short histories -> at 90 % of the cap (or at the hard floor) with more than one job running here, freeze
//! the newest growing job that has had its fair run (at the floor: any growing job) -> at the floor with one job running,
//! leave it to the kernel's limit and say so -> record frozen jobs the kernel killed as failed -> if no job runs here, or none
//! used CPU for a minute, thaw the frozen job closest to done at once; else if the jobs hold 80 % or less, thaw the oldest
//! frozen job. A `job run --on` job holds only its ssh client here and does not count as running. Only jobs this back-end
//! started are looked at, frozen or thawed, and only those the guard froze are thawed.

use super::backend::Backend;
use super::control::{pause_job, py_round, resume_job};
use super::oom::gb;
use crate::cli::status::log_progress;
use crate::core::record::JobRecord;
use crate::core::state::{all_jobs, append, State};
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

pub struct Guard {
    /// Job id -> `(t, bytes)` of the last [`GAP_S`] seconds and one sample before.
    hist: HashMap<String, Vec<(f64, u64)>>,
    last_freeze: f64,
    last_thaw: f64,
    last_why: f64,
    /// Job ids whose cgroup was unreadable at the last poll (said once).
    bad: HashSet<String>,
    /// Job id -> `(t, usec of CPU used)` of the last [`IDLE_S`] seconds and one sample before.
    cpu: HashMap<String, Vec<(f64, u64)>>,
    /// Job ids paused at the last poll, and when each job was last seen resumed (by the guard or by hand).
    was_paused: HashSet<String>,
    resumed: HashMap<String, f64>,
    /// The job left running at the floor, and when the floor last held.
    floor: Option<(String, f64)>,
}

impl Default for Guard {
    fn default() -> Self {
        Self::new()
    }
}

impl Guard {
    pub fn new() -> Guard {
        Guard { hist: HashMap::new(), last_freeze: -1e9, last_thaw: -1e9, last_why: -1e9, bad: HashSet::new(), cpu: HashMap::new(), was_paused: HashSet::new(), resumed: HashMap::new(), floor: None }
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
        let jobs: Vec<JobRecord> = all_jobs(state)?.jobs.into_iter().filter(|j| be.owns(j)).collect();
        let mut running: Vec<&JobRecord> = Vec::new();
        for j in jobs.iter().filter(|j| j.state() == "running" && j.str("cgroup").is_some_and(|c| !c.is_empty())) {
            let cg = j.str("cgroup").expect("filtered on a cgroup");
            let held = match be.cgroup_held(cg) {
                Ok(h) => h,
                Err(e) => {
                    // its cgroup is gone (job ending): skip this job, keep the guard running; say so once
                    if self.bad.insert(j.id().to_string()) {
                        out.push(format!("memory guard: skipping {}: {e}", j.id()));
                    }
                    continue;
                }
            };
            self.bad.remove(j.id());
            let h = self.hist.entry(j.id().to_string()).or_default();
            h.push((now, held));
            while h.len() > 2 && h[1].0 <= now - GAP_S {
                h.remove(0);
            }
            if self.was_paused.contains(j.id()) {
                self.resumed.insert(j.id().to_string(), now);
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
        self.was_paused = jobs.iter().filter(|j| j.state() == "paused").map(|j| j.id().to_string()).collect();
        self.resumed.retain(|k, _| jobs.iter().any(|j| j.is_live() && j.id() == k));
        let ids: HashSet<&str> = running.iter().map(|j| j.id()).collect();
        self.hist.retain(|k, _| ids.contains(k.as_str()));
        self.cpu.retain(|k, _| ids.contains(k.as_str()));
        // the jobs that work on this machine: a `job run --on` job holds only its ssh client here
        let local: Vec<&JobRecord> = running.iter().filter(|j| j.str("on").is_none_or(str::is_empty)).copied().collect();
        let holds = format!("jobs hold {} of {}", gb(used), gb(cap));

        if (used as f64 >= FREEZE_FRAC * cap as f64 || floor) && local.len() > 1 && now - self.last_freeze >= GAP_S {
            let grew: Vec<&&JobRecord> = local.iter().filter(|j| self.growing(j.id(), now)).collect();
            let growing: Vec<&&JobRecord> = grew.iter().filter(|j| floor || !self.in_fair_run(j, now)).copied().collect();
            if growing.is_empty() {
                // said at most once per gap
                if now - self.last_why >= GAP_S {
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
                    log_line(&mut out, j, &format!("paused by the memory guard: {reason}"));
                    out.push(format!("froze {}: {reason}", j.id()));
                } else {
                    out.push(format!("memory guard: could not freeze {}: {msg}", j.id()));
                }
            }
        }

        // at the floor the last job running here is not frozen: the kernel's limit on the jobs acts, and the guard says so
        match local.as_slice() {
            [j] if floor => {
                if self.floor.as_ref().is_none_or(|(id, _)| id != j.id()) {
                    // fallback: a job with no name is shown by its ID
                    let name = j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id());
                    let note = format!("memory guard: one job left running at the floor: {name} ({}); {holds}, {} free on the machine", j.id(), gb(avail));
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

        // The job list of the start of this poll, as Python reads it once: a job frozen just now is looked at in the next poll.
        let mut paused: Vec<&JobRecord> = jobs.iter().filter(|j| j.state() == "paused" && auto_t(j).is_some()).collect();
        paused.sort_by(|a, b| auto_t(a).expect("filtered on auto_paused").total_cmp(&auto_t(b).expect("filtered on auto_paused")));
        let mut frozen: Vec<&JobRecord> = Vec::new();
        for j in paused {
            // the kernel killed the frozen job at the cap: record it as the memory kill it was
            if let Some(note) = be.oom_killed(j) {
                if fail_oom(state, j.id(), &note)? {
                    out.push(format!("{} was killed for memory while frozen: recorded as failed", j.id()));
                }
                continue;
            }
            frozen.push(j);
        }
        // paused memory is not progress: with no job working here, one is thawed whatever the jobs hold
        let gap = now - self.last_thaw >= GAP_S;
        let stalled = if local.is_empty() {
            Some("no other job is running".to_string())
        } else if gap && local.iter().all(|j| self.idle(j.id(), now)) {
            Some(format!("no running job used CPU for {IDLE_S:.0} s"))
        } else {
            None
        };
        if stalled.is_some() {
            // closest to done first, else the oldest (the list is in pause order, and the sort is stable)
            frozen.sort_by(|a, b| {
                // fallback: a job with no estimate sorts after every job with one; one with no start time counts as 0
                let key = |j: &JobRecord| (seconds_left(j).unwrap_or(f64::INFINITY), j.f64("started").unwrap_or(0.0));
                let (ka, kb) = (key(a), key(b));
                ka.0.total_cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
            });
        } else if !(gap && now - self.last_freeze >= GAP_S) {
            frozen.clear();
        }
        for j in frozen {
            let check = match j.str("cgroup").filter(|c| !c.is_empty()) {
                Some(cg) => be.cgroup_held(cg).and_then(|_| be.is_active(j.id())),
                None => Err(Error::Record(format!("{} has no cgroup", j.id()))),
            };
            let not_active = match check {
                Ok(true) => None,
                Ok(false) => Some("its unit is not active".to_string()),
                Err(e) => Some(e.to_string()),
            };
            if let Some(why) = not_active {
                if self.bad.insert(j.id().to_string()) {
                    out.push(format!("memory guard: not thawing {}: {why}", j.id()));
                }
                continue;
            }
            // `used` already includes the frozen job's memory
            if stalled.is_none() && used as f64 > THAW_FRAC * cap as f64 {
                break;
            }
            let after = py_round(now - auto_t(j).expect("filtered on auto_paused"));
            let (ok, msg) = resume_job(state, be, j.id())?;
            if !ok {
                if self.bad.insert(j.id().to_string()) {
                    out.push(format!("memory guard: could not thaw {}: {msg}", j.id()));
                }
                continue;
            }
            self.last_thaw = now;
            self.bad.remove(j.id());
            self.resumed.insert(j.id().to_string(), now);
            state.update_job(j.id(), |r| r.set("auto_resumed", json!({"t": now, "after": after})))?;
            let on_job = stalled.as_ref().map(|w| format!(": {w}")).unwrap_or_default(); // fallback: freed memory needs no words on the job
            log_line(&mut out, j, &format!("resumed by the memory guard after {after}s{on_job}"));
            // fallback: not stalled means the jobs are under the thaw share
            let why = stalled.as_deref().unwrap_or("memory freed");
            out.push(format!("thawed {} after {after}s: {why}; {holds}", j.id()));
            break;
        }
        Ok(out)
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
pub fn main_loop(state: &State, be: &dyn Backend) -> Result<()> {
    println!("memory guard: polling every {POLL_S} s; freeze at {:.0}% of the cap", FREEZE_FRAC * 100.0);
    let mut g = begin(be)?;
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
        assert!(log.starts_with("\n### 20") && log.ends_with(" paused by the memory guard: jobs memory at 9.5 of 10 GB\n"), "{log:?}");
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
        let out = f.step(1000.0);
        assert_eq!(out, vec![format!("memory guard: skipping {A}: /cg/{A}: memory.stat is unreadable")]);
        assert!(f.step(1001.0).is_empty());
        f.be.unreadable.lock().unwrap().clear();
        f.step(1002.0);
        f.be.unreadable.lock().unwrap().insert(format!("/cg/{A}"));
        assert_eq!(f.step(1003.0).len(), 1, "said again after it read well once");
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
        f.be.set_used(95 * GB / 10);
        assert_eq!(f.step(1000.0), vec![format!("thawed {A} after 100s: no other job is running; jobs hold 9.5 GB of 10.0 GB")]);
        let mut f = fx("mg-lines-mem");
        f.job(R, "running", 100.0);
        f.paused(A, 100.0, 900.0);
        f.be.set_used(5 * GB);
        assert_eq!(f.step(1000.0), vec![format!("thawed {A} after 100s: memory freed; jobs hold 5.0 GB of 10.0 GB")]);
    }

}
