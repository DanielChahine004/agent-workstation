//! `job mem`: change the memory cap of a live job. The unit changes first and is read back; only then is the record written.

use super::backend::Backend;
use super::cgroup;
use super::exec::append_log;
use super::memcheck::{self, Reservation, SizeRule, MEM_NEED_KEY, MEM_RESERVE_KEY, MEM_RESERVE_WHY_KEY};
use super::oom::gb;
use crate::core::record::JobRecord;
use crate::core::state::{all_jobs, State}; // record-scan: for `job set-mem` below
use crate::core::units::JobMem;
use crate::core::{when, Error, Result};
use serde_json::json;

/// The id of one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobId(pub String);

/// A new cap: the size `--mem` takes, with its text as the record stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemCap {
    mem: JobMem,
    text: String,
}

impl MemCap {
    pub fn parse(s: &str) -> Result<MemCap> {
        Ok(MemCap { mem: JobMem::parse(s)?, text: s.to_string() })
    }

    pub fn bytes(&self) -> u64 {
        self.mem.bytes()
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Whether a raise must pass the start check (`--force-mem`: it need not).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Checked,
    Forced,
}

/// Why nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Above the jobs cap or the machine: `--force-mem` does not help.
    Never(String),
    /// Under what the job holds now.
    UnderUse(String),
    /// The start check: too little room for the raise.
    NoRoom(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The line written to the job's log.
    Changed(String),
    Refused(Refusal),
}

fn shown(max: Option<u64>) -> String {
    max.map_or_else(|| "unlimited".to_string(), gb) // fallback: none means no limit, and is said so
}

/// The change failed for `cause`: see that the unit has the limit `before` again, and say how that went.
fn put_back(be: &dyn Backend, id: &str, before: Option<u64>, cause: String) -> Error {
    let undone = be.unit_mem_max(id).and_then(|now| {
        if now == before {
            return Ok(format!("the unit keeps {}", shown(before)));
        }
        be.set_unit_mem_max(id, before)?;
        let after = be.unit_mem_max(id)?;
        if after != before {
            return Err(Error::Other(format!("it reads {}", shown(after))));
        }
        Ok(format!("the unit was set back to {}", shown(before)))
    });
    Error::Other(match undone {
        Ok(how) => format!("{cause}; {how}; the record is unchanged"),
        Err(e) => format!("{cause}; the unit could NOT be set back to {} ({e}), so its limit may differ from the record, which is unchanged", shown(before)),
    })
}

/// Change the memory cap of the running or paused job `id`: the unit first, read back, then the record and one log line.
/// A raise passes the start check of `job run` for the increase; a cap under what the job holds now is refused.
pub fn set_cap(state: &State, be: &dyn Backend, id: &JobId, cap: &MemCap, admission: Admission, rule: SizeRule, by: &str) -> Result<Outcome> {
    let id = id.0.as_str();
    // held to the end: no other job is admitted, and nothing else writes the record, between the check and the write
    let g = state.lock_db()?;
    let mut rec = state.read_job(id)?;
    if !matches!(rec.state(), "running" | "paused") {
        return Err(Error::Other(format!("{id} is {}, not running or paused", rec.state())));
    }
    if !be.owns(&rec) {
        return Err(Error::Other(format!("{id} was started by another implementation of `job`: use that one")));
    }
    if rec.str("on").is_some_and(|o| !o.is_empty()) {
        return Err(Error::Other(format!("{id} runs on another machine (--on): its unit here holds only the ssh client")));
    }
    if rec.f64("started").is_none_or(|t| t == 0.0) {
        return Err(Error::Other(format!("{id} was paused before its command started: resume it, and change its cap once it runs")));
    }
    let cg = rec.str("cgroup").filter(|c| !c.is_empty()).ok_or_else(|| Error::Record(format!("{id}: record has no `cgroup`, so its memory use cannot be read")))?.to_string();
    let new = cap.mem.bytes();
    let old = memcheck::mem_limit(&rec);
    let old_text = rec.str("mem_limit").filter(|m| !m.is_empty()).unwrap_or("none").to_string(); // fallback: a job with no --mem is logged as `none`
    let jobs = all_jobs(state)?.jobs; // record-scan: `job set-mem`, a command that ends at once
    let reading = memcheck::reading(be, &jobs)?;
    let mut changed = rec.clone();
    changed.set("mem_limit", cap.text.as_str());
    if let Some(why) = memcheck::never(&reading, &changed, &(Reservation(new), "--mem".into())) {
        return Ok(Outcome::Refused(Refusal::Never(why)));
    }
    let held = be.cgroup_held(&cg)?;
    if new < held {
        return Ok(Outcome::Refused(Refusal::UnderUse(format!("--mem {} is under the {} MB the job holds now", cap.text, held.div_ceil(1 << 20)))));
    }
    // a job with no cap could already take anything: a first cap raises nothing
    if let Some(old) = old.filter(|old| admission == Admission::Checked && new > *old) {
        let probe = JobRecord::from_value(json!({"id": id, "state": "running"}))?;
        let kept = memcheck::kept(&jobs, "", when::now(), &|c| cgroup::held_or_gone(c, be.cgroup_held(c)));
        let need = (Reservation(new - old), format!("the raise of --mem from {old_text} to {}", cap.text));
        if let Some(why) = memcheck::problem(&probe, &reading, &need, kept) {
            return Ok(Outcome::Refused(Refusal::NoRoom(why)));
        }
    }
    let before = be.unit_mem_max(id).map_err(|e| Error::Other(format!("{e}; nothing was changed")))?;
    if let Err(e) = be.set_unit_mem_max(id, Some(new)) {
        return Err(put_back(be, id, before, e.to_string()));
    }
    match be.unit_mem_max(id) {
        Ok(Some(n)) if n == new => {}
        Ok(other) => return Err(put_back(be, id, before, format!("the unit's MemoryMax reads back {other:?} bytes after setting {new}"))),
        Err(e) => return Err(put_back(be, id, before, format!("the unit's MemoryMax cannot be read back: {e}"))),
    }
    rec.set("mem_limit", cap.text.as_str());
    if admission == Admission::Forced {
        rec.set("force_mem", true);
    }
    // the figures the start wrote from the old cap: the guard reads the first, admission the second
    if rec.contains(MEM_NEED_KEY) {
        let n = memcheck::stated_need(&rec, &jobs, reading.ceiling()).0;
        rec.set(MEM_NEED_KEY, n);
    }
    if rec.contains(MEM_RESERVE_KEY) {
        let n = memcheck::need(&rec, &jobs, rule, reading.ceiling()).0 .0;
        rec.set(MEM_RESERVE_KEY, n);
        match memcheck::reservation_line(&rec, &jobs, rule, reading.ceiling()) {
            Some(l) => rec.set(MEM_RESERVE_WHY_KEY, l),
            None => {
                rec.remove(MEM_RESERVE_WHY_KEY);
            }
        }
    }
    if let Err(e) = state.write_job(&g, &mut rec) {
        return Err(put_back(be, id, before, format!("the job record cannot be written: {e}")));
    }
    let line = format!("{} job mem: memory cap {old_text} -> {} by {by}", when::format_in(when::now(), &when::local_zone(), "%Y-%m-%d %H:%M:%S")?, cap.text);
    append_log(state, id, &line).map_err(|e| Error::Other(format!("the cap of {id} is now {} (unit and record), but its log line could not be written: {e}", cap.text)))?;
    Ok(Outcome::Changed(line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::fake::Fake;
    use std::sync::atomic::Ordering;

    const ID: &str = "1230-100000-ab01";
    const CG: &str = "/fake.slice/a.service";
    const G: u64 = 1 << 30;
    const M: u64 = 1 << 20;

    struct Fx {
        state: State,
        be: Fake,
    }

    /// A job with `--mem 1G` that holds 200 MB, started long ago.
    fn fx(name: &str, extra: serde_json::Value) -> Fx {
        let dir = crate::core::testutil::scratch(name);
        let state = State::new(dir);
        state.ensure_dirs().unwrap();
        let mut rec = json!({"id": ID, "state": "running", "name": "a", "project": "p", "mem_limit": "1G", "mem_need": G, "mem_reserve": G,
            "started": 1.0, "cgroup": CG, "log": state.log_path(ID).display().to_string()});
        for (k, v) in extra.as_object().unwrap() {
            rec[k] = v.clone();
        }
        let mut r = JobRecord::from_value(rec).unwrap();
        let g = state.lock_db().unwrap();
        state.write_job(&g, &mut r).unwrap();
        drop(g);
        let be = Fake::new();
        be.cg_held.lock().unwrap().insert(CG.into(), 200 * M);
        be.mem_max.lock().unwrap().insert(ID.into(), G);
        Fx { state, be }
    }

    impl Fx {
        fn set(&self, size: &str, admission: Admission) -> Result<Outcome> {
            set_cap(&self.state, &self.be, &JobId(ID.into()), &MemCap::parse(size).unwrap(), admission, SizeRule::Today, "tester")
        }
        fn text(&self) -> String {
            std::fs::read_to_string(self.state.job_path(ID)).unwrap()
        }
        fn rec(&self) -> JobRecord {
            self.state.read_job(ID).unwrap()
        }
        fn unit(&self) -> Option<u64> {
            self.be.mem_max.lock().unwrap().get(ID).copied()
        }
        fn log(&self) -> String {
            // fallback: no log file yet means no line was written
            std::fs::read_to_string(self.state.log_path(ID)).unwrap_or_default()
        }
    }

    fn refusal(o: Result<Outcome>) -> Refusal {
        match o.unwrap() {
            Outcome::Refused(r) => r,
            o => panic!("not refused: {o:?}"),
        }
    }

    #[test]
    fn a_raise_within_free_memory_changes_unit_record_and_log() {
        let f = fx("memcap-raise", json!({}));
        assert!(matches!(f.set("2G", Admission::Checked).unwrap(), Outcome::Changed(_)));
        assert_eq!(f.unit(), Some(2 * G));
        let r = f.rec();
        assert_eq!(r.str("mem_limit"), Some("2G"));
        // the guard reads `mem_need`, admission `mem_reserve`: with --mem and no history both are the cap
        assert_eq!((r.i64("mem_need"), r.i64("mem_reserve")), (Some(2 << 30), Some(2 << 30)));
        assert!(!r.contains("force_mem"));
        assert!(f.log().contains("memory cap 1G -> 2G by tester"), "{}", f.log());
    }

    #[test]
    fn admission_of_a_job_just_started_counts_the_new_cap() {
        let f = fx("memcap-promised", json!({"started": crate::core::when::now()}));
        f.set("2G", Admission::Checked).unwrap();
        let kept = memcheck::kept(&[f.rec()], "", crate::core::when::now(), &|_| Some(200 * M));
        assert_eq!(kept.young.0, 2 * G - 200 * M);
    }

    #[test]
    fn a_raise_with_no_room_is_refused_unless_forced() {
        let f = fx("memcap-room", json!({}));
        f.be.set_used(f.be.cap - 512 * M); // 0.5 GB free under the jobs cap, the raise asks 1 GB
        let before = f.text();
        let Refusal::NoRoom(why) = refusal(f.set("2G", Admission::Checked)) else { panic!("not the room check") };
        assert!(why.starts_with("too little memory:") && why.contains("this job needs 1.0 GB"), "{why}");
        assert_eq!((f.text(), f.unit()), (before, Some(G)));
        assert!(matches!(f.set("2G", Admission::Forced).unwrap(), Outcome::Changed(_)));
        assert_eq!((f.rec().bool("force_mem"), f.unit()), (Some(true), Some(2 * G)));
    }

    #[test]
    fn a_cap_above_the_jobs_cap_is_refused_even_when_forced() {
        let f = fx("memcap-never", json!({}));
        assert!(matches!(refusal(f.set("13G", Admission::Forced)), Refusal::Never(_))); // the fake cap is 12 GB
        assert_eq!(f.unit(), Some(G));
    }

    #[test]
    fn lowering_under_the_memory_in_use_is_refused_naming_both() {
        let f = fx("memcap-lower", json!({}));
        f.be.cg_held.lock().unwrap().insert(CG.into(), 800 * M);
        let before = f.text();
        let Refusal::UnderUse(why) = refusal(f.set("512M", Admission::Forced)) else { panic!("not the use check") };
        assert!(why.contains("512M") && why.contains("800 MB"), "{why}");
        assert_eq!((f.text(), f.unit()), (before, Some(G)));
        f.set("900M", Admission::Checked).unwrap();
        assert_eq!((f.unit(), f.rec().i64("mem_need")), (Some(900 * M), Some(900 << 20)));
    }

    #[test]
    fn a_job_that_is_not_running_or_paused_is_refused_naming_its_state() {
        for s in ["held", "waiting", "done", "failed"] {
            let f = fx(&format!("memcap-state-{s}"), json!({"state": s}));
            let e = f.set("2G", Admission::Checked).unwrap_err().to_string();
            assert!(e.contains(&format!("is {s}, not running or paused")), "{e}");
            assert_eq!(f.unit(), Some(G));
        }
        let f = fx("memcap-unstarted", json!({"state": "paused", "started": null}));
        let e = f.set("2G", Admission::Checked).unwrap_err().to_string();
        assert!(e.contains("before its command started"), "{e}");
    }

    #[test]
    fn a_failed_set_property_leaves_the_record_as_it_was() {
        let f = fx("memcap-setfail", json!({}));
        f.be.set_mem_fails.store(true, Ordering::SeqCst);
        let before = f.text();
        let e = f.set("2G", Admission::Checked).unwrap_err().to_string();
        assert!(e.contains("access denied") && e.contains("record is unchanged"), "{e}");
        assert_eq!((f.text(), f.unit(), f.log()), (before, Some(G), String::new()));
    }

    #[test]
    fn a_read_back_that_differs_is_an_error_and_the_unit_is_put_back() {
        let f = fx("memcap-readback", json!({}));
        *f.be.mem_readback.lock().unwrap() = Some(3 * G);
        let before = f.text();
        let e = f.set("2G", Admission::Checked).unwrap_err().to_string();
        assert!(e.contains("reads back") && e.contains("record is unchanged"), "{e}");
        assert_eq!((f.text(), f.unit()), (before, Some(G)));
    }

    #[cfg(unix)]
    #[test]
    fn a_record_that_cannot_be_written_puts_the_unit_back() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx("memcap-write", json!({}));
        let dir = f.state.jobs_dir();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = f.set("2G", Admission::Checked);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = r.unwrap_err().to_string();
        assert!(e.contains("set back to 1.0 GB"), "{e}");
        assert_eq!((f.unit(), f.rec().str("mem_limit").map(String::from)), (Some(G), Some("1G".into())));
    }
}
