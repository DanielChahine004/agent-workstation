//! Who may start among the jobs waiting for memory: first come first served, plus EASY backfill. A later job may pass the
//! first waiter that cannot start (the blocked head) when it fits now and its `--eta` ends before the head can start. The
//! head's start is reckoned from the etas of the jobs that hold memory; the earliest reckoning is kept on the head's record
//! (`backfill_start`), so it never moves later. While any job holding memory has no known end (no eta, past its eta,
//! paused, memory unreadable), nothing passes.

use super::memcheck::{self, Kept, Reading, Reservation};
use crate::core::record::{lane_of, Lane};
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

/// The verdict, and the head's start to keep on its record (head id, time) where it is new or earlier.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub verdict: Verdict,
    pub reserve: Option<(String, f64)>,
}

/// What the machine shows now.
pub struct View<'a> {
    pub r: &'a Reading,
    pub now: f64,
    /// The memory a cgroup holds, or why it cannot be read.
    pub held_of: &'a dyn Fn(&str) -> std::result::Result<u64, String>,
    /// Why the GPU may not be taken now (in use, or its use unknown); None: nothing has it open.
    pub gpu: Option<&'a str>,
    /// How the waiters ahead are sized.
    pub rule: memcheck::SizeRule,
}

/// What a job's end gives back: to the machine's free memory and to the room under the jobs cap.
#[derive(Clone, Copy)]
struct Freed {
    machine: u64,
    cap: u64,
}

impl Freed {
    fn both(n: u64) -> Freed {
        Freed { machine: n, cap: n }
    }
}

/// A job whose end frees memory.
struct Holder {
    name: String,
    /// None: it cannot be read.
    free: Option<Freed>,
    /// When it is expected to end, or why that is not known.
    end: std::result::Result<f64, String>,
}

/// In every waiting reason that gives no expected start; `longwait` looks for it.
pub const NO_ESTIMATE: &str = "start cannot be estimated";

/// The blocked head: its expected start and the jobs it waits on, or why that cannot be estimated.
struct Head {
    passed: Passed,
    start: Start,
}

/// When the head is expected to start and the jobs it waits on, or why that cannot be estimated.
type Start = std::result::Result<(f64, Vec<String>), String>;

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

fn holder(j: &JobRecord, v: &View) -> Option<Holder> {
    if !j.is_live() {
        return None;
    }
    let name = name_of(j);
    let mut unread = None;
    let (start, free) = if let Some((at, claim)) = memcheck::claim(j, v.now) {
        (at, Some(Freed::both(claim)))
    } else {
        let start = j.f64("started").filter(|t| *t != 0.0)?;
        // fallback: a job with no cgroup holds nothing yet
        match j.str("cgroup").map_or(Ok(0), v.held_of) {
            // held now, plus what is still kept for it if it just started
            Ok(held) => {
                let k = memcheck::kept(std::slice::from_ref(j), "", v.now, &|_| Some(held));
                (start, Some(Freed { machine: held + k.young.0, cap: held + k.of_cap().0 }))
            }
            Err(e) => {
                unread = Some(format!("cannot read the memory {name} holds: {e}"));
                (start, None)
            }
        }
    };
    let end = if let Some(why) = unread {
        Err(why)
    } else if j.state() == "paused" {
        Err(format!("{name} is paused"))
    } else {
        ends(&name, start + memcheck::paused_in_run(j), eta_of(j), v.now)
    };
    Some(Holder { name, free, end })
}

/// When a job that started (or starts) at `start` ends. Past its eta, nothing says when.
fn ends(name: &str, start: f64, eta: Option<f64>, now: f64) -> std::result::Result<f64, String> {
    match eta {
        None => Err(format!("{name} has no eta")),
        Some(e) if start + e <= now => Err(format!("{name} is past its eta")),
        Some(e) => Ok(start + e),
    }
}

/// When `need` bytes will be free, going by the holders' expected ends; `taken` is kept for other jobs. Unknown while any
/// holder of memory has no known end, also one whose memory would not be needed by the others' ends.
fn start_of(need: u64, taken: Kept, holders: &[Holder], v: &View) -> Start {
    if let Some(why) = holders.iter().filter(|h| h.free.is_none_or(|f| f.cap > 0)).find_map(|h| h.end.as_ref().err()) {
        return Err(why.clone());
    }
    let mut machine = v.r.avail as i128 - taken.young.0 as i128;
    // no cap: only the machine limits
    let mut cap = if v.r.jobs_cap > 0 { v.r.jobs_cap as i128 - v.r.jobs_used as i128 - taken.of_cap().0 as i128 } else { i128::MAX / 2 };
    // only holders of nothing lack an end or a reading here
    let mut known: Vec<(f64, Freed, &str)> = holders
        .iter()
        .filter_map(|h| match (&h.end, h.free) {
            (Ok(end), Some(free)) => Some((*end, free, h.name.as_str())),
            _ => None, // fallback: such a holder has no memory, or the check above returned
        })
        .collect();
    known.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut waits_on = Vec::new();
    let mut at = v.now;
    for (end, free, name) in known {
        if machine.min(cap) >= need as i128 {
            break;
        }
        machine += free.machine as i128;
        cap += free.cap as i128;
        at = end;
        if free.cap > 0 {
            waits_on.push(name.to_string());
        }
    }
    if machine.min(cap) >= need as i128 {
        Ok((at, waits_on))
    } else {
        Err("it does not fit even when every running job has ended".into())
    }
}

fn uses_gpu(j: &JobRecord) -> bool {
    j.bool("gpu") == Some(true)
}

/// Why `w`, which fits, may not pass `head`; None: it may.
fn bar(w: &JobRecord, head: &Head, gpu_taken: bool, v: &View) -> Option<String> {
    let now = v.now;
    let name = &head.passed.name;
    let start = match &head.start {
        Ok((start, _)) => *start,
        Err(why) => return Some(format!("{why}, so {name}'s {NO_ESTIMATE}")),
    };
    if w.state() == "paused" {
        return Some("it is paused".into());
    }
    let Some(eta) = eta_of(w) else { return Some("it has no eta".into()) };
    if now + eta >= start {
        // fallback: `eta_of` read the text, so it is there
        let text = w.str("eta").unwrap_or_default();
        let at = if start > now { format!("expected start {}", in_time(start - now)) } else { "expected start, which has passed".into() };
        return Some(format!("eta {text} ends after {name}'s {at}"));
    }
    // a GPU job could wait for the GPU and so start, and end, after the head's start
    if uses_gpu(w) {
        if gpu_taken {
            return Some("the GPU is taken or queued for".into());
        }
        return v.gpu.map(String::from);
    }
    None
}

/// The verdict for the live job `me`, one of `jobs`. The waiters before it are judged first, each as it would judge
/// itself, and keep the memory they are due.
pub fn decide(me: &JobRecord, need: &(memcheck::Reservation, String), jobs: &[JobRecord], v: &View) -> Decision {
    let (r, now) = (v.r, v.now);
    // fallback: an unreadable cgroup keeps its job's whole need reserved; `holder` refuses to pass on it
    let kept = memcheck::kept(jobs, me.id(), now, &|cg| (v.held_of)(cg).ok());
    let mut reserve: Option<(String, f64)> = None;
    // the head's start: the earliest ever reckoned, kept on its record
    let mut reserved = |head: &JobRecord, start: Start| -> Start {
        let (at, on) = start?;
        match head.f64("backfill_start") {
            Some(kept) if kept <= at => Ok((kept, on)),
            _ => {
                reserve = Some((head.id().to_string(), at));
                Ok((at, on))
            }
        }
    };
    let others = || jobs.iter().filter(|j| j.id() != me.id());
    let mut holders: Vec<Holder> = others().filter_map(|j| holder(j, v)).collect();
    let mut gpu_busy = others().any(|j| uses_gpu(j) && j.is_live() && ((matches!(lane_of(j.state()), Some(Lane::Running | Lane::Paused)) || j.state() == "queued") || memcheck::claim(j, now).is_some()));
    let ahead = memcheck::waiters_ahead(me, jobs);
    let first = ahead.first().map(|w| name_of(w));
    let next_in_line = |name: &str| format!("next in line after {name}, which waits for memory too");
    let mut head: Option<Head> = None;
    let mut taken = 0u64;
    for w in &ahead {
        let need_w = memcheck::need(w, jobs, v.rule, v.r.ceiling());
        let fits = memcheck::problem(w, r, &need_w, kept.plus(Reservation(taken))).is_none();
        match &head {
            None if fits => holders.push(Holder { name: name_of(w), free: Some(Freed::both(need_w.0 .0)), end: ends(&name_of(w), now, eta_of(w), now) }),
            None => head = Some(Head { passed: Passed { id: w.id().to_string(), name: name_of(w) }, start: reserved(w, start_of(need_w.0 .0, kept.plus(Reservation(taken)), &holders, v)) }),
            Some(h) if !fits || bar(w, h, gpu_busy, v).is_some() => continue,
            Some(_) => {}
        }
        if fits {
            taken += need_w.0 .0;
            gpu_busy |= uses_gpu(w);
        }
    }
    let alone = memcheck::problem(me, r, need, kept);
    let fits = memcheck::problem(me, r, need, kept.plus(Reservation(taken))).is_none();
    let verdict = match head {
        Some(h) => 'v: {
            if let Some(why) = alone {
                break 'v Verdict::Wait(why);
            }
            let why = if fits { bar(me, &h, gpu_busy, v) } else { Some("the free memory goes to jobs ahead in line".into()) };
            match why {
                Some(why) => Verdict::Wait(format!("{}; cannot pass it: {why}", next_in_line(&h.passed.name))),
                None => Verdict::Start { passed: Some(h.passed) },
            }
        }
        None => 'v: {
            if fits {
                break 'v match first {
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
            let when = match reserved(me, start_of(need.0 .0, kept.plus(Reservation(taken)), &holders, v)) {
                Ok((at, _)) if at <= now => "its expected start has passed".into(),
                Ok((at, on)) if on.is_empty() => format!("expected to start {}", in_time(at - now)),
                Ok((at, on)) => format!("expected to start {}, when {} {}", in_time(at - now), on.join(", "), if on.len() == 1 { "ends" } else { "end" }),
                Err(why) => format!("{NO_ESTIMATE}: {why}"),
            };
            Verdict::Wait(format!("{line}; {when}"))
        }
    };
    Decision { verdict, reserve }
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
        decision(me, jobs, held).verdict
    }

    fn decision(me: &str, jobs: &[JobRecord], held: &[(&str, u64)]) -> Decision {
        let used = held.iter().map(|h| h.1).sum();
        let r = Reading { avail: 64 * G, total: 64 * G, jobs_cap: 12 * G, jobs_used: used, running: vec![], paused: vec![], paused_held: memcheck::HeldBytes(0) };
        let me = jobs.iter().find(|j| j.id() == me).unwrap();
        // a cgroup the test did not list is gone: it holds nothing
        let held_of = |cg: &str| Ok(held.iter().find(|h| h.0 == cg).map_or(0, |h| h.1));
        decide(me, &memcheck::need(me, jobs, memcheck::SizeRule::Today, None), jobs, &View { r: &r, now: NOW, held_of: &held_of, gpu: None, rule: memcheck::SizeRule::Today })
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
    fn a_job_past_its_eta_leaves_no_estimate() {
        // `b` started 1000 s ago with eta 10m
        let jobs = [running("b", "10m"), waiting("h", 11, "1h", 1), waiting("j", 4, "1m", 2)];
        assert!(line(verdict("j", &jobs, &[("b", 2 * G)])).ends_with("cannot pass it: b is past its eta, so h's start cannot be estimated"));
    }

    #[test]
    fn every_holder_of_memory_must_have_a_known_end() {
        let mut jobs = case();
        jobs[1] = job(json!({"id": "b", "name": "b", "state": "running", "started": NOW - 1000.0, "cgroup": "b"}));
        jobs.push(waiting("j", 4, "1m", 2));
        assert_eq!(line(verdict("j", &jobs, HELD)), "next in line after h, which waits for memory too; cannot pass it: b has no eta, so h's start cannot be estimated");
        // also one whose memory `h` could do without
        assert!(line(verdict("j", &jobs, &[("a", 2 * G), ("b", G / 2)])).contains("b has no eta"));
        // one that holds nothing still keeps its reservation (2 GB, the default): `h` (11 of 12 GB) waits for it too
        assert!(line(verdict("j", &jobs, &[("a", 2 * G)])).contains("b has no eta"));
    }

    #[test]
    fn the_stored_start_stands_and_equality_does_not_pass() {
        // computed now: 6200 s from now
        let mut jobs = case();
        jobs.push(waiting("j", 4, "6200s", 2));
        assert_eq!(decision("j", &jobs, HELD).reserve, Some(("h".into(), NOW + 6200.0)));
        assert!(line(verdict("j", &jobs, HELD)).contains("eta 6200s ends after h's expected start"));
        jobs[3] = waiting("j", 4, "6199s", 2);
        assert_eq!(passed(verdict("j", &jobs, HELD)), "h");
        // an earlier one is on the record: it counts, and is not written again
        jobs[2].set("backfill_start", NOW + 600.0);
        jobs[3] = waiting("j", 4, "10m", 2);
        let d = decision("j", &jobs, HELD);
        assert_eq!(d.reserve, None);
        assert!(line(d.verdict).contains("eta 10m ends after h's expected start in 10 min"));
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
        let mut h = running("h", "1h");
        h.set("mem_reserve", 9 * G); // what it holds
        let jobs = [h, waiting("w", 12, "1h", 2), waiting("j", 1, "3h", 3)];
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
