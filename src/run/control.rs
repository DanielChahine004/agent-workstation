//! Acting on jobs: lost-job marking, `reconcile`, stop, pause, resume (job.py:269, 347, 984, and the pause/resume pair).

use super::exec::STOP_FAULT_KEY;
use super::backend::{Backend, DEFAULT_UNIT_PREFIX, UNIT_PREFIX_KEY};
use crate::core::record::JobRecord;
use crate::core::state::{remove_file, State};
use crate::core::{fallback, when, Error, Result};
use std::time::Duration;

/// A job's unit counts as missing only after this long since it was asked to exist.
pub const SETTLE_S: f64 = 15.0;
/// The runner SIGKILLs a stopped job's command after this long; the unit's own limit (30 s) is the backstop.
pub const STOP_GRACE: Duration = Duration::from_secs(20);

/// When the job's unit was asked to exist: a held job counts from its Start, not from when it was submitted.
pub fn clock_start(rec: &JobRecord) -> f64 {
    // fallback: a record with no launch or submit time counts as 0, as Python
    rec.f64("launched").filter(|x| *x != 0.0).or_else(|| rec.f64("submitted")).unwrap_or(0.0)
}

/// Mark a live job `lost`. `submitted`: only if the record is still the one launched (or, never launched, submitted) at that
/// time. `reconciling`: set by the checks that find a vanished unit: a job from an earlier boot is marked `reboot` and keeps
/// its environment file, so `job again` can run it again.
pub fn mark_lost(state: &State, id: &str, note: Option<&str>, submitted: Option<f64>, reconciling: bool) -> Result<JobRecord> {
    let g = state.lock_db()?;
    let mut rec = state.read_job(id)?;
    if rec.is_live() && submitted.is_none_or(|s| clock_start(&rec) == s) {
        let boot = rec.str("boot_id").map(str::to_string);
        let rebooted = match (reconciling, boot) {
            (true, Some(b)) => b != super::platform::boot_id()?,
            _ => false,
        };
        let text = match (note, rebooted) {
            (Some(n), _) => n.to_string(),
            (None, true) => "the machine restarted while the job was running (WSL shutdown or reboot)".to_string(),
            (None, false) => format!(
                "the job's runner ended without recording an exit (WSL restart, crash, or it failed to start: journalctl --user -u job-{id})"
            ),
        };
        rec.set("state", "lost");
        // fallback: a record with no end time ends now, as Python
        let ended = rec.f64("ended").filter(|x| *x != 0.0).unwrap_or_else(when::now);
        rec.set("ended", ended);
        rec.set("note", text);
        if rebooted {
            rec.set("reboot", true);
        }
        state.write_job(&g, &mut rec)?;
        if !rebooted {
            remove_file(&state.env_path(id))?;
        }
    }
    Ok(rec)
}

/// The error for acting on a job that another implementation started.
pub fn not_ours(be: &dyn Backend, rec: &JobRecord) -> String {
    format!(
        "{} was started by another implementation (unit prefix `{}`); this build controls only `{}` units and leaves it alone",
        rec.id(),
        // fallback: a record with no unit prefix uses the default prefix, as Python
        rec.str(UNIT_PREFIX_KEY).unwrap_or(DEFAULT_UNIT_PREFIX),
        be.unit_prefix()
    )
}

/// Mark the live jobs whose unit is gone as `lost`; `jobs` is replaced by the new records. Only jobs this back-end started
/// are looked at (another implementation's units go by other names, so their absence says nothing). If the back-end cannot
/// say which units exist, nothing is marked (an error never means "all gone"); each skipped round is logged and counted.
pub fn reconcile(state: &State, be: &dyn Backend, jobs: &mut [JobRecord]) -> Result<()> {
    let now = when::now();
    let stale: Vec<usize> = (0..jobs.len()).filter(|&i| jobs[i].is_live() && be.owns(&jobs[i]) && now - clock_start(&jobs[i]) > SETTLE_S).collect();
    if stale.is_empty() {
        return Ok(());
    }
    let live = match be.live() {
        Ok(l) => l,
        Err(e) => {
            fallback::used("lost-job check", e, "no change to any job this round");
            return Ok(());
        }
    };
    for i in stale {
        if !live.contains(jobs[i].id()) {
            jobs[i] = mark_lost(state, jobs[i].id(), None, None, true)?;
        }
    }
    Ok(())
}

/// SIGTERM the job; the runner SIGKILLs after 20 s. Blocks until the unit is gone and returns the final record.
pub fn stop_job(state: &State, be: &dyn Backend, id: &str, by: Option<&str>) -> Result<JobRecord> {
    let seen = state.read_job(id)?;
    if !be.owns(&seen) {
        return Err(Error::Other(not_ours(be, &seen)));
    }
    let rec = match by {
        Some(b) => state.update_job(id, |r| r.set("stopped_by", b))?,
        None => state.read_job(id)?,
    };
    if rec.state() == "paused" {
        resume_job(state, be, id)?; // a frozen process cannot handle SIGTERM
    }
    be.stop(id, STOP_GRACE)?;
    let rec = state.read_job(id)?;
    if rec.is_live() {
        // unit gone but the job never recorded its exit
        // fallback: no session name means no "from" text
        let note = format!("stopped{}; the runner did not record an exit", by.map(|b| format!(" from {b}")).unwrap_or_default());
        return mark_lost(state, id, Some(&note), None, false);
    }
    if let Some(fault) = rec.str(STOP_FAULT_KEY) {
        return Err(Error::Other(format!("{id}: not stopped: {fault}")));
    }
    Ok(rec)
}

/// Freeze the job's whole cgroup (runner included). Returns `(ok, message)`. `auto`: set by the memory guard only; stored as
/// the record's `auto_paused` so the guard thaws this job later and never one paused by hand.
pub fn pause_job(state: &State, be: &dyn Backend, id: &str, auto: Option<&serde_json::Value>) -> Result<(bool, String)> {
    // Hold the record lock while freezing: a runner frozen while holding it would block every other command.
    let g = state.lock_db()?;
    let mut rec = state.read_job(id)?;
    // a job that has ended has no unit to act on, whoever started it: the answer is its state, as Python's
    if !rec.is_live() {
        return Ok((false, format!("{id} is {}", rec.state())));
    }
    if !be.owns(&rec) {
        return Ok((false, not_ours(be, &rec)));
    }
    if rec.state() == "paused" {
        if auto.is_none() && rec.remove("auto_paused").is_some_and(|v| !v.is_null() && v != serde_json::Value::Bool(false) && v != "") {
            state.write_job(&g, &mut rec)?;
            return Ok((true, format!("{id} was paused by the memory guard; now paused by hand (`job resume {id}` continues it)")));
        }
        return Ok((true, format!("{id} already paused")));
    }
    let mine = be.own_cgroup()?; // unreadable: the self-pause guard cannot be checked, so no freeze
    // fallback: a record with no cgroup has no cgroup to compare
    let theirs = rec.str("cgroup").unwrap_or("");
    if !theirs.is_empty() && (mine == theirs || mine.starts_with(&format!("{theirs}/"))) {
        return Ok((false, format!("{id}: a job cannot pause itself (it would freeze while holding the job database lock)")));
    }
    if let Err(e) = be.freeze(id) {
        // the kernel may finish freezing after the freeze command gave up, so thaw; a failed thaw is reported with the freeze error
        return Ok((false, match be.thaw(id) {
            Ok(()) => format!("freeze failed: {e}"),
            Err(t) => format!("freeze failed: {e}; thawing it again also failed, so it may be left frozen: {t}"),
        }));
    }
    let from = rec.state().to_string();
    rec.set("state", "paused");
    rec.set("paused_from", from);
    rec.set("paused_at", when::now());
    if let Some(a) = auto {
        rec.set("auto_paused", a.clone());
        rec.remove("auto_resumed");
    }
    state.write_job(&g, &mut rec)?;
    Ok((true, format!("{id} paused (CPU released, memory kept; `job resume {id}` continues it)")))
}

/// Thaw the job; clears `auto_paused` (a hand resume ends the guard's claim on the job).
pub fn resume_job(state: &State, be: &dyn Backend, id: &str) -> Result<(bool, String)> {
    resume(state, be, id, false)
}

/// The memory guard's resume: only a job that is still paused by the guard when its record is read under the lock.
pub fn resume_guard_paused(state: &State, be: &dyn Backend, id: &str) -> Result<(bool, String)> {
    resume(state, be, id, true)
}

fn resume(state: &State, be: &dyn Backend, id: &str, guard_only: bool) -> Result<(bool, String)> {
    let g = state.lock_db()?;
    let mut rec = state.read_job(id)?;
    // a job that has ended has nothing to thaw, whoever started it: the answer is its state, as Python's
    if !rec.is_live() {
        return Ok((false, format!("{id} is {}, not paused", rec.state())));
    }
    if !be.owns(&rec) {
        return Ok((false, not_ours(be, &rec)));
    }
    if rec.state() != "paused" {
        return Ok((false, format!("{id} is {}, not paused", rec.state())));
    }
    if guard_only && rec.get("auto_paused").is_none() {
        return Ok((false, format!("{id} is now paused by hand; the guard leaves it")));
    }
    let before = rec.clone();
    rec.remove("auto_paused");
    rec.remove(super::memguard::MEM_SWAPPED_KEY); // its pages come back as it runs
    // fallback: a record with no pause fields counts as running with 0 s paused, as Python
    let from = rec.remove("paused_from").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "running".into());
    // fallback: a record with no pause fields counts as running with 0 s paused, as Python
    let at = rec.remove("paused_at").and_then(|v| v.as_f64()).unwrap_or_else(when::now);
    // fallback: a record with no pause fields counts as running with 0 s paused, as Python
    let prev = rec.f64("paused_sec").unwrap_or(0.0);
    rec.set("state", from);
    rec.set("paused_sec", py_round(prev + when::now() - at));
    state.write_job(&g, &mut rec)?; // before thawing, so the runner never sees a stale "paused"
    // Thaw inside the lock (it never waits on the job), so a pause cannot slip in between.
    if let Err(e) = be.thaw(id) {
        // the thaw did not happen (unit gone?): the record keeps saying paused, never a false "running"
        let mut b = before;
        state.write_job(&g, &mut b)?;
        return Ok((false, format!("thaw failed: {e}")));
    }
    Ok((true, format!("{id} resumed")))
}

/// Python's `round(x)` (half to even) as an integer value.
pub fn py_round(x: f64) -> i64 {
    let r = x.round();
    if (x - x.trunc()).abs() == 0.5 && r % 2.0 != 0.0 {
        (r - x.signum()) as i64
    } else {
        r as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    #[test]
    fn python_round_is_half_even() {
        assert_eq!((py_round(0.5), py_round(1.5), py_round(2.5), py_round(2.4), py_round(2.6)), (0, 2, 2, 2, 3));
        assert_eq!(py_round(-0.5), 0);
    }

    #[test]
    fn clock_start_prefers_launched() {
        let r = JobRecord::parse(r#"{"id":"a","state":"held","submitted":5.0,"launched":9.0}"#).unwrap();
        assert_eq!(clock_start(&r), 9.0);
        let r = JobRecord::parse(r#"{"id":"a","state":"held","submitted":5.0,"launched":null}"#).unwrap();
        assert_eq!(clock_start(&r), 5.0);
    }

    fn put(st: &State, json: &str) {
        let mut r = JobRecord::parse(json).unwrap();
        let g = st.lock_db().unwrap();
        st.write_job(&g, &mut r).unwrap();
    }

    #[test]
    fn mark_lost_words_and_env_file() {
        let st = State::new(scratch("lost"));
        st.ensure_dirs().unwrap();
        let id = "1217-110000-ab05";
        put(&st, &format!(r#"{{"id":"{id}","state":"running","submitted":1.0}}"#));
        let mut env = serde_json::Map::new();
        env.insert("A".into(), "1".into());
        st.write_env(id, &env).unwrap();
        let r = mark_lost(&st, id, None, None, true).unwrap();
        assert_eq!(r.state(), "lost");
        assert!(r.str("note").unwrap().starts_with("the job's runner ended without recording an exit"));
        assert!(!st.env_path(id).exists());
        assert!(r.f64("ended").unwrap() > 1.0);
        // an ended job is left alone
        let again = mark_lost(&st, id, Some("x"), None, false).unwrap();
        assert_eq!(again.str("note"), r.str("note"));
    }

    fn old_running(st: &State, id: &str, prefix: Option<&str>) {
        let key = prefix.map(|p| format!(r#","unit_prefix":"{p}""#)).unwrap_or_default();
        put(st, &format!(r#"{{"id":"{id}","state":"running","submitted":1.0{key}}}"#));
    }

    #[test]
    fn reconcile_marks_only_jobs_this_build_started() {
        // Review finding: in test mode a live Python job (unit `job-<id>`) was marked lost because no `jobrs-test-<id>` unit
        // existed. Python's records carry no `unit_prefix`; a test-mode build owns only `jobrs-test-` records.
        let st = State::new(scratch("reconcile_own"));
        st.ensure_dirs().unwrap();
        let (py, mine, other) = ("1217-110000-aa01", "1217-110000-aa02", "1217-110000-aa03");
        old_running(&st, py, None);
        old_running(&st, mine, Some("jobrs-test-"));
        old_running(&st, other, Some("job-"));
        let mut be = crate::run::fake::Fake::new();
        be.prefix = "jobrs-test-".into(); // no unit of any prefix is live
        let mut jobs = crate::core::state::all_jobs(&st).unwrap().jobs;
        reconcile(&st, &be, &mut jobs).unwrap();
        let state_of = |id: &str| st.read_job(id).unwrap().state().to_string();
        assert_eq!((state_of(py).as_str(), state_of(other).as_str()), ("running", "running"));
        assert_eq!(state_of(mine), "lost");
        // the production build owns Python's records, and not the test ones
        let be = crate::run::fake::Fake::new();
        let mut jobs = crate::core::state::all_jobs(&st).unwrap().jobs;
        reconcile(&st, &be, &mut jobs).unwrap();
        assert_eq!((state_of(py).as_str(), state_of(other).as_str()), ("lost", "lost"));
    }

    #[test]
    fn reconcile_logs_and_counts_a_round_it_cannot_judge() {
        let st = State::new(scratch("reconcile_err"));
        st.ensure_dirs().unwrap();
        let id = "1217-110000-aa05";
        old_running(&st, id, None);
        let be = crate::run::fake::Fake::new();
        *be.live.lock().unwrap() = None; // listing units fails
        let before = fallback::count();
        let mut jobs = crate::core::state::all_jobs(&st).unwrap().jobs;
        reconcile(&st, &be, &mut jobs).unwrap();
        assert_eq!(st.read_job(id).unwrap().state(), "running");
        assert!(fallback::count() > before);
    }

    #[test]
    fn stop_pause_and_resume_leave_another_implementations_job_alone() {
        let st = State::new(scratch("stop_other"));
        st.ensure_dirs().unwrap();
        let id = "1217-110000-aa04";
        old_running(&st, id, None); // Python's job
        let mut be = crate::run::fake::Fake::new();
        be.prefix = "jobrs-test-".into();
        let e = stop_job(&st, &be, id, Some("tester")).unwrap_err().to_string();
        assert!(e.contains("another implementation") && e.contains("`job-`"), "{e}");
        let r = st.read_job(id).unwrap();
        assert_eq!(r.state(), "running");
        assert!(!r.contains("stopped_by"), "the record is untouched: {}", r.to_text());
        let (ok, msg) = pause_job(&st, &be, id, None).unwrap();
        assert!(!ok && msg.contains("another implementation"), "{msg}");
        let (ok, msg) = resume_job(&st, &be, id).unwrap();
        assert!(!ok && msg.contains("another implementation"), "{msg}");
        assert_eq!(st.read_job(id).unwrap().state(), "running");
    }

    #[test]
    fn mark_lost_after_reboot_keeps_the_env_file() {
        let st = State::new(scratch("lost_boot"));
        st.ensure_dirs().unwrap();
        let id = "1217-110000-ab06";
        put(&st, &format!(r#"{{"id":"{id}","state":"running","submitted":1.0,"boot_id":"some-earlier-boot"}}"#));
        st.write_env(id, &serde_json::Map::new()).unwrap();
        let r = mark_lost(&st, id, None, None, true).unwrap();
        assert_eq!(r.bool("reboot"), Some(true));
        assert!(r.str("note").unwrap().starts_with("the machine restarted"));
        assert!(st.env_path(id).exists());
    }

    #[test]
    fn mark_lost_respects_the_submitted_guard() {
        let st = State::new(scratch("lost_guard"));
        st.ensure_dirs().unwrap();
        let id = "1217-110000-ab07";
        put(&st, &format!(r#"{{"id":"{id}","state":"starting","submitted":7.0,"launched":9.0}}"#));
        assert_eq!(mark_lost(&st, id, None, Some(7.0), false).unwrap().state(), "starting"); // launched later than that
        assert_eq!(mark_lost(&st, id, None, Some(9.0), false).unwrap().state(), "lost");
    }
}
