//! Who may start among the jobs waiting for memory: first come first served, plus EASY backfill. A later job may pass the
//! first waiter that cannot start (the blocked head) when it fits now and its `--eta` ends before the head can start. The
//! head's start is reckoned from the etas of the jobs that hold memory.

use super::memcheck::{self, Reading};
use crate::core::record::JobRecord;
use crate::core::when::eta_seconds;

/// What the job's runner does now.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Start; `passed` is set when the job starts ahead of a blocked head.
    Start { passed: Option<Passed> },
    /// Keep waiting, with this waiting line.
    Wait(String),
}

/// The blocked head a job was let past.
#[derive(Debug, Clone, PartialEq)]
pub struct Passed {
    pub id: String,
    pub name: String,
}

/// The record says so of a job that passed `head`.
pub fn passed_note(head: &str) -> String {
    format!("started ahead of {head}: ends before {head} can start")
}

/// A job whose end frees memory.
struct Holder {
    name: String,
    free: u64,
    /// When it is expected to end, or why that is not known.
    end: std::result::Result<f64, String>,
}

/// The blocked head: its expected start and the jobs it waits on, or why that cannot be estimated.
struct Head {
    passed: Passed,
    start: std::result::Result<(f64, Vec<String>), String>,
}

/// A job with no name is shown by its ID.
fn name_of(j: &JobRecord) -> String {
    // fallback: a job with no name is shown by its ID
    j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id()).to_string()
}

fn eta_of(j: &JobRecord) -> Option<f64> {
    j.str("eta").and_then(eta_seconds)
}

/// `in 40 min`, `in 1 h 5 min`; rounded up.
fn in_time(seconds: f64) -> String {
    let m = (seconds / 60.0).ceil().max(1.0) as u64;
    if m < 60 {
        format!("in {m} min")
    } else {
        format!("in {} h {} min", m / 60, m % 60)
    }
}

/// When a job that started (or starts) at `start` is expected to end. A job past its eta counts as ending its eta from now.
fn expected_end(start: f64, eta: f64, now: f64) -> f64 {
    let t = start + eta;
    if t > now {
        t
    } else {
        now + eta
    }
}

fn holder(j: &JobRecord, now: f64, held_of: &dyn Fn(&str) -> Option<u64>) -> Option<Holder> {
    if !j.is_live() {
        return None;
    }
    let (start, free) = if let Some((at, claim)) = memcheck::claim(j, now) {
        (at, claim)
    } else {
        let start = j.f64("started").filter(|t| *t != 0.0)?;
        // held now, plus what is still kept for it if it just started
        // fallback: a job with no cgroup reading holds 0
        let held = j.str("cgroup").and_then(held_of).unwrap_or(0);
        (start, held + memcheck::promised(std::slice::from_ref(j), "", now, held_of))
    };
    let name = name_of(j);
    let end = if j.state() == "paused" {
        Err(format!("{name} is paused"))
    } else {
        match eta_of(j) {
            // fallback: a job never paused has no paused seconds
            Some(e) => Ok(expected_end(start + j.f64("paused_sec").unwrap_or(0.0), e, now)),
            None => Err(format!("{name} has no eta")),
        }
    };
    Some(Holder { name, free, end })
}

/// When `need` bytes will be free, going by the holders' expected ends; `taken` is kept for other jobs.
fn start_of(need: u64, taken: u64, r: &Reading, holders: &[Holder], now: f64) -> std::result::Result<(f64, Vec<String>), String> {
    let mut room = r.avail as i128 - taken as i128;
    if r.jobs_cap > 0 {
        room = room.min(r.jobs_cap as i128 - r.jobs_used as i128 - taken as i128);
    }
    // fallback: a holder with no known end frees nothing in time; its reason is reported below if the room falls short
    let mut known: Vec<(f64, &Holder)> = holders.iter().filter_map(|h| h.end.as_ref().ok().map(|t| (*t, h))).collect();
    known.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut waits_on = Vec::new();
    let mut at = now;
    for (end, h) in known {
        if room >= need as i128 {
            break;
        }
        room += h.free as i128;
        at = end;
        if h.free > 0 {
            waits_on.push(h.name.clone());
        }
    }
    if room >= need as i128 {
        return Ok((at, waits_on));
    }
    match holders.iter().filter(|h| h.free > 0).find_map(|h| h.end.as_ref().err()) {
        Some(why) => Err(why.clone()),
        None => Err("it does not fit even when every running job has ended".into()),
    }
}

fn uses_gpu(j: &JobRecord) -> bool {
    j.bool("gpu") == Some(true)
}

/// Why `w`, which fits, may not pass `head`; None: it may.
fn bar(w: &JobRecord, head: &Head, gpu_busy: bool, now: f64) -> Option<String> {
    let name = &head.passed.name;
    let start = match &head.start {
        Ok((start, _)) => *start,
        Err(why) => return Some(format!("{why}, so {name}'s start cannot be estimated")),
    };
    if w.state() == "paused" {
        return Some("it is paused".into());
    }
    let Some(eta) = eta_of(w) else { return Some("it has no eta".into()) };
    if now + eta > start {
        // fallback: `eta_of` read the text, so it is there
        let text = w.str("eta").unwrap_or_default();
        return Some(format!("eta {text} ends after {name}'s expected start {}", in_time(start - now)));
    }
    if uses_gpu(w) && gpu_busy {
        // it could wait for the GPU and so start, and end, after the head's start
        return Some("the GPU is taken or queued for".into());
    }
    None
}

/// The verdict for the live job `me`, one of `jobs`. The waiters before it are judged first, each as it would judge
/// itself, and keep the memory they are due.
pub fn decide(me: &JobRecord, need: &(u64, String), jobs: &[JobRecord], r: &Reading, now: f64, held_of: &dyn Fn(&str) -> Option<u64>) -> Verdict {
    let kept = memcheck::promised(jobs, me.id(), now, held_of);
    let others = || jobs.iter().filter(|j| j.id() != me.id());
    let mut holders: Vec<Holder> = others().filter_map(|j| holder(j, now, held_of)).collect();
    let mut gpu_busy = others().any(|j| uses_gpu(j) && j.is_live() && (matches!(j.state(), "running" | "paused" | "queued") || memcheck::claim(j, now).is_some()));
    let ahead = memcheck::waiters_ahead(me, jobs);
    let first = ahead.first().map(|w| name_of(w));
    let next_in_line = |name: &str| format!("next in line after {name}, which waits for memory too");
    let mut head: Option<Head> = None;
    let mut taken = 0u64;
    for w in &ahead {
        let need_w = memcheck::need(w, jobs);
        let fits = memcheck::problem(w, r, &need_w, kept + taken).is_none();
        match &head {
            None if fits => holders.push(Holder {
                name: name_of(w),
                free: need_w.0,
                end: eta_of(w).map(|e| now + e).ok_or_else(|| format!("{} has no eta", name_of(w))),
            }),
            None => head = Some(Head { passed: Passed { id: w.id().to_string(), name: name_of(w) }, start: start_of(need_w.0, kept + taken, r, &holders, now) }),
            Some(h) if !fits || bar(w, h, gpu_busy, now).is_some() => continue,
            Some(_) => {}
        }
        if fits {
            taken += need_w.0;
            gpu_busy |= uses_gpu(w);
        }
    }
    let alone = memcheck::problem(me, r, need, kept);
    let fits = memcheck::problem(me, r, need, kept + taken).is_none();
    match head {
        Some(h) => {
            if let Some(why) = alone {
                return Verdict::Wait(why);
            }
            let why = if fits { bar(me, &h, gpu_busy, now) } else { Some("the free memory goes to jobs ahead in line".into()) };
            match why {
                Some(why) => Verdict::Wait(format!("{}; cannot pass it: {why}", next_in_line(&h.passed.name))),
                None => Verdict::Start { passed: Some(h.passed) },
            }
        }
        None => {
            if fits {
                return match first {
                    None => Verdict::Start { passed: None },
                    Some(first) => Verdict::Wait(format!("{}; cannot pass it: it can start now", next_in_line(&first))),
                };
            }
            // `me` is the blocked head
            // not alone: it does not fit only because of what the jobs ahead take, so it waits its turn
            let line = match (alone, &first) {
                (Some(why), _) => why,
                (None, Some(first)) => next_in_line(first),
                (None, None) => unreachable!("with no one ahead nothing is taken, so a job that does not fit has its reason"),
            };
            let when = match start_of(need.0, kept + taken, r, &holders, now) {
                Ok((at, on)) if on.is_empty() => format!("expected to start {}", in_time(at - now)),
                Ok((at, on)) => format!("expected to start {}, when {} {}", in_time(at - now), on.join(", "), if on.len() == 1 { "ends" } else { "end" }),
                Err(why) => format!("start cannot be estimated: {why}"),
            };
            Verdict::Wait(format!("{line}; {when}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const NOW: f64 = 1_000_000.0;
    const G: u64 = 1 << 30;

    fn job(v: Value) -> JobRecord {
        JobRecord::from_value(v).unwrap()
    }

    /// A running job of `gb` GB, started 1000 s ago.
    fn running(id: &str, eta: &str) -> JobRecord {
        job(json!({"id": id, "name": id, "state": "running", "started": NOW - 1000.0, "eta": eta, "cgroup": id}))
    }

    fn waiting(id: &str, gb: u64, eta: &str, submitted: u32) -> JobRecord {
        job(json!({"id": id, "name": id, "state": "waiting", "mem_wait": "w", "mem_limit": format!("{gb}G"), "eta": eta, "submitted": submitted}))
    }

    /// Cap 12 GB; `held` lists what each running job holds.
    fn verdict(me: &str, jobs: &[JobRecord], held: &[(&str, u64)]) -> Verdict {
        let used = held.iter().map(|h| h.1).sum();
        let r = Reading { avail: 64 * G, total: 64 * G, jobs_cap: 12 * G, jobs_used: used, running: vec![] };
        let me = jobs.iter().find(|j| j.id() == me).unwrap();
        decide(me, &memcheck::need(me, jobs), jobs, &r, NOW, &|cg| held.iter().find(|h| h.0 == cg).map(|h| h.1))
    }

    fn line(v: Verdict) -> String {
        match v {
            Verdict::Wait(w) => w,
            s => panic!("{s:?}"),
        }
    }

    fn passed(v: Verdict) -> String {
        match v {
            Verdict::Start { passed: Some(p) } => p.id,
            s => panic!("{s:?}"),
        }
    }

    const HELD: &[(&str, u64)] = &[("a", G), ("b", G + G / 8)];

    /// `a` ends in 1 h - 1000 s, `b` in 2 h - 1000 s (103.3 min); `h` needs both.
    fn case() -> Vec<JobRecord> {
        vec![running("a", "1h"), running("b", "2h"), waiting("h", 11, "1h", 1)]
    }

    #[test]
    fn the_head_is_told_when_it_starts_and_on_what_it_waits() {
        let w = line(verdict("h", &case(), HELD));
        assert!(w.starts_with("too little memory: ") && w.ends_with("; expected to start in 1 h 44 min, when a, b end"), "{w}");
    }

    #[test]
    fn a_job_passes_exactly_when_its_eta_ends_before_the_heads_start() {
        for (eta, ok) in [("10m", true), ("103m", true), ("104m", false), ("3h", false)] {
            let mut jobs = case();
            jobs.push(waiting("j", 4, eta, 2));
            let v = verdict("j", &jobs, HELD);
            if ok {
                assert_eq!(passed(v), "h", "{eta}");
            } else {
                assert_eq!(line(v), format!("next in line after h, which waits for memory too; cannot pass it: eta {eta} ends after h's expected start in 1 h 44 min"));
            }
        }
    }

    #[test]
    fn a_job_past_its_eta_counts_as_ending_its_eta_from_now() {
        // `b` started 1000 s ago with eta 10m: it now counts as ending in 600 s
        let mut jobs = vec![running("b", "10m"), waiting("h", 11, "1h", 1), waiting("j", 4, "9m", 2)];
        assert_eq!(passed(verdict("j", &jobs, &[("b", 2 * G)])), "h");
        jobs[2] = waiting("j", 4, "11m", 2);
        assert!(line(verdict("j", &jobs, &[("b", 2 * G)])).ends_with("expected start in 10 min"));
    }

    #[test]
    fn what_the_head_waits_on_must_have_an_eta_and_nothing_else_needs_one() {
        let mut jobs = case();
        jobs[1] = job(json!({"id": "b", "name": "b", "state": "running", "started": NOW - 1000.0, "cgroup": "b"}));
        jobs.push(waiting("j", 4, "1m", 2));
        assert_eq!(line(verdict("j", &jobs, HELD)), "next in line after h, which waits for memory too; cannot pass it: b has no eta, so h's start cannot be estimated");
        // `b` holds so little that `h` fits once `a` ends
        assert_eq!(passed(verdict("j", &jobs, &[("a", 2 * G), ("b", G / 2)])), "h");
    }

    #[test]
    fn a_paused_holder_and_memory_no_job_holds_leave_no_estimate() {
        let mut jobs = case();
        jobs[1].set("state", "paused");
        assert!(line(verdict("h", &jobs, HELD)).ends_with("; start cannot be estimated: b is paused"));
        let jobs = [waiting("h", 11, "1h", 1)];
        assert!(line(verdict("h", &jobs, &[("gone", 2 * G)])).ends_with("; start cannot be estimated: it does not fit even when every running job has ended"));
    }

    #[test]
    fn two_waiters_ahead_the_first_blocked_one_counts_and_an_earlier_backfiller_goes_first() {
        // `w` (also blocked) does not hide `h`; `j` ends before `h` starts and passes both
        let mut jobs = case();
        jobs.push(waiting("w", 12, "1h", 2));
        jobs.push(waiting("j", 4, "10m", 3));
        assert_eq!(passed(verdict("j", &jobs, HELD)), "h");
        // `w` could pass `h` itself: the room is its, not `j`'s
        jobs[3] = waiting("w", 7, "10m", 2);
        assert_eq!(passed(verdict("w", &jobs, HELD)), "h");
        assert_eq!(line(verdict("j", &jobs, HELD)), "next in line after h, which waits for memory too; cannot pass it: the free memory goes to jobs ahead in line");
        // once `h` runs, `w` is the head and has the same protection
        let jobs = [running("h", "1h"), waiting("w", 12, "1h", 2), waiting("j", 1, "3h", 3)];
        assert!(line(verdict("j", &jobs, &[("h", 9 * G)])).contains("eta 3h ends after w's expected start"));
    }

    #[test]
    fn a_job_that_only_waits_its_turn_is_told_the_head_can_start() {
        let jobs = [waiting("h", 2, "1h", 1), waiting("j", 2, "1m", 2)];
        assert_eq!(line(verdict("j", &jobs, &[])), "next in line after h, which waits for memory too; cannot pass it: it can start now");
        assert_eq!(verdict("h", &jobs, &[]), Verdict::Start { passed: None });
    }

    #[test]
    fn a_job_admitted_and_not_yet_started_keeps_its_memory() {
        let mut jobs = case();
        jobs.push(job(json!({"id": "c", "name": "c", "state": "waiting", "mem_admitted": NOW - 1.0, "mem_claim": 7 * G, "eta": "10m"})));
        jobs.push(waiting("j", 4, "10m", 2));
        let w = line(verdict("j", &jobs, HELD));
        assert!(w.starts_with("too little memory: ") && w.contains("7.0 GB kept for jobs that just started"), "{w}");
    }

    #[test]
    fn a_gpu_job_does_not_pass_while_the_gpu_is_taken() {
        let mut jobs = case();
        let mut j = waiting("j", 4, "10m", 2);
        j.set("gpu", true);
        jobs.push(j);
        assert_eq!(passed(verdict("j", &jobs, HELD)), "h");
        jobs[0].set("gpu", true);
        assert!(line(verdict("j", &jobs, HELD)).ends_with("; cannot pass it: the GPU is taken or queued for"));
    }
}
