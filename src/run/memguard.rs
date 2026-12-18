//! The memory guard (job.py:1441-1617, `MemGuard`): freezes the newest growing job before the jobs cap kills one, thaws it
//! when memory frees. Memory is anon + shmem (what the start check counts), not page cache.
//!
//! Flow of one poll ([`Guard::step`]): read cap and jobs memory -> read each running job's memory into a 10 s history ->
//! if the jobs hold 90 % of the cap and more than one job runs, freeze the newest growing job -> record frozen jobs the
//! kernel killed as failed -> if the jobs hold 80 % or less, thaw the oldest frozen job. Only jobs this back-end started
//! are looked at, frozen or thawed.

use super::backend::Backend;
use super::control::{pause_job, py_round, resume_job};
use super::oom::gb;
use crate::core::record::JobRecord;
use crate::core::state::{all_jobs, append, State};
use crate::core::{when, Error, Result};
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

pub struct Guard {
    /// Job id -> `(t, bytes)` of the last [`GAP_S`] seconds and one sample before.
    hist: HashMap<String, Vec<(f64, u64)>>,
    last_freeze: f64,
    last_thaw: f64,
    last_why: f64,
    /// Job ids whose cgroup was unreadable at the last poll (said once).
    bad: HashSet<String>,
}

impl Default for Guard {
    fn default() -> Self {
        Self::new()
    }
}

impl Guard {
    pub fn new() -> Guard {
        Guard { hist: HashMap::new(), last_freeze: -1e9, last_thaw: -1e9, last_why: -1e9, bad: HashSet::new() }
    }

    fn growing(&self, id: &str, now: f64) -> bool {
        // fallback: a job with no history has not been seen to grow
        let h = self.hist.get(id).map(Vec::as_slice).unwrap_or(&[]);
        h.len() >= 2 && h[h.len() - 1].1 >= h[0].1 + GROW_MIN && now - h[0].0 >= GAP_S - 1.0
    }

    /// One poll at time `now`. Returns the lines it logged (what it froze or thawed, or why it froze nothing). An unreadable
    /// jobs slice, cap or job list is an error.
    pub fn step(&mut self, state: &State, be: &dyn Backend, now: f64) -> Result<Vec<String>> {
        let (cap, used) = (be.jobs_cap()?, be.jobs_held_strict()?);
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
            running.push(j);
        }
        let ids: HashSet<&str> = running.iter().map(|j| j.id()).collect();
        self.hist.retain(|k, _| ids.contains(k.as_str()));

        if used as f64 >= FREEZE_FRAC * cap as f64 && running.len() > 1 && now - self.last_freeze >= GAP_S {
            let growing: Vec<&&JobRecord> = running.iter().filter(|j| self.growing(j.id(), now)).collect();
            if growing.is_empty() {
                // said at most once per gap
                if now - self.last_why >= GAP_S {
                    self.last_why = now;
                    out.push(format!("memory guard: jobs hold {} of {}, no job is growing: nothing frozen", gb(used), gb(cap)));
                }
            } else {
                // the newest started; on a tie the first, as Python's max
                // fallback: a job with no start time counts as 0, as Python (`or 0`)
                let j = growing.iter().fold(growing[0], |best, c| if c.f64("started").unwrap_or(0.0) > best.f64("started").unwrap_or(0.0) { c } else { best });
                let reason = format!("jobs memory at {:.1} of {:.0} GB", used as f64 / (1u64 << 30) as f64, cap as f64 / (1u64 << 30) as f64);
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
        if let Some(j) = frozen.first() {
            if now - self.last_thaw >= GAP_S && now - self.last_freeze >= GAP_S {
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
                } else if used as f64 <= THAW_FRAC * cap as f64 {
                    // `used` already includes the frozen job's memory
                    let after = py_round(now - auto_t(j).expect("filtered on auto_paused"));
                    let (ok, msg) = resume_job(state, be, j.id())?;
                    self.last_thaw = now;
                    if ok {
                        state.update_job(j.id(), |r| r.set("auto_resumed", json!({"t": now, "after": after})))?;
                        log_line(&mut out, j, &format!("resumed by the memory guard after {after}s"));
                        out.push(format!("thawed {} after {after}s", j.id()));
                    } else {
                        out.push(format!("memory guard: could not thaw {}: {msg}", j.id()));
                    }
                }
            }
        }
        Ok(out)
    }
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
        assert_eq!(out, vec![format!("thawed {B} after 12s")]);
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
        assert!(f.step(1010.0).is_empty());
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
        assert!(f.step(1021.0).is_empty());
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
        assert_eq!(f.step(1011.0), vec![format!("{B} was killed for memory while frozen: recorded as failed")]);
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
        assert_eq!(f.step(1000.0), vec![format!("thawed {B} after 100s")]);
        assert!(f.step(1005.0).is_empty(), "one thaw per 10 s");
        assert_eq!(f.step(1010.0), vec![format!("thawed {A} after 60s")]);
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

}
