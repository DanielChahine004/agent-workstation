//! Who may start among the jobs waiting for memory: first come first served, plus EASY backfill. A later job may pass the
//! first waiter that cannot start (the blocked head) when it fits now and its `--eta` ends before the head can start. The
//! head's start is reckoned from the etas of the jobs that hold memory; the earliest reckoning is kept on the head's record
//! (`backfill_start`), so it never moves later.
//!
//! Where the head's start cannot be estimated (a job holding memory is past its eta, has none, is paused or cannot be
//! read), any later job that fits now passes, in queue order. The head's record keeps since when
//! ([`UNKNOWN_SINCE_KEY`]) and how often it was passed ([`PASSED_BY_KEY`]); after [`PASS_LIMIT_S`] only a job with an
//! eta of [`SHORT_PASS_ETA_S`] or less passes.

use super::memcheck::{self, Kept, Reading, Reservation};
use crate::core::record::{lane_of, Lane};
use crate::core::record::JobRecord;
use crate::core::when::eta_seconds;

/// How long a head whose start cannot be estimated is passed by jobs of any length.
pub const PASS_LIMIT_S: f64 = 20.0 * 60.0;
/// After [`PASS_LIMIT_S`], the longest eta a job may still pass with.
pub const SHORT_PASS_ETA_S: f64 = 10.0 * 60.0;
/// Record key of a head: when its start was first found to have no estimate.
pub const UNKNOWN_SINCE_KEY: &str = "start_unknown_since";
/// Record key of a head: how many jobs were let past it while its start had no estimate.
pub const PASSED_BY_KEY: &str = "passed_unestimated";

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
    /// False: the head's start could not be estimated.
    pub start_known: bool,
}

/// The record says so of a job that passed a blocked head.
pub fn passed_note(p: &Passed) -> String {
    let head = &p.name;
    if p.start_known {
        format!("started ahead of {head}: ends before {head} can start")
    } else {
        format!("started ahead of {head}, whose start cannot be estimated")
    }
}

/// The verdict, the head's start to keep on its record (head id, time) where it is new or earlier, and the id of a head
/// whose record does not yet say since when its start has had no estimate.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub verdict: Verdict,
    pub reserve: Option<(String, f64)>,
    pub unestimated: Option<String>,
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

/// The blocked head: its expected start and the jobs it waits on, or why that cannot be estimated.
struct Head {
    id: String,
    name: String,
    start: Start,
    /// Since when its start has had no estimate; read only where `start` is an error.
    unknown_since: f64,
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

fn minutes(seconds: f64) -> u64 {
    (seconds / 60.0) as u64
}

/// What the waiting line of a head with no estimate says of the jobs let past it.
fn passes_of(head: &JobRecord, now: f64) -> String {
    let mut text = String::new();
    if let Some(n) = head.i64(PASSED_BY_KEY).filter(|n| *n > 0) {
        text = format!("; passed by {n} later job{} while it cannot be estimated", if n == 1 { "" } else { "s" });
    }
    if head.f64(UNKNOWN_SINCE_KEY).is_some_and(|since| now - since > PASS_LIMIT_S) {
        text.push_str(&format!("; now only jobs with an eta of {} min or less may pass", minutes(SHORT_PASS_ETA_S)));
    }
    text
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
    let name = &head.name;
    if w.state() == "paused" {
        return Some("it is paused".into());
    }
    match &head.start {
        Ok((start, _)) => {
            let start = *start;
            let Some(eta) = eta_of(w) else { return Some("it has no eta".into()) };
            if now + eta >= start {
                // fallback: `eta_of` read the text, so it is there
                let text = w.str("eta").unwrap_or_default();
                let at = if start > now { format!("expected start {}", in_time(start - now)) } else { "expected start, which has passed".into() };
                return Some(format!("eta {text} ends after {name}'s {at}"));
            }
        }
        Err(why) => {
            if now - head.unknown_since > PASS_LIMIT_S && eta_of(w).is_none_or(|eta| eta > SHORT_PASS_ETA_S) {
                return Some(format!("{why}, so {name}'s start cannot be estimated; for over {} min, so only a job with an eta of {} min or less may pass", minutes(PASS_LIMIT_S), minutes(SHORT_PASS_ETA_S)));
            }
        }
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
    let mut unestimated: Option<String> = None;
    let mut note_unestimated = |head: &JobRecord, start: &Start| {
        // fallback: none taken; the error is the finding that is recorded here
        if start.is_err() && !head.contains(UNKNOWN_SINCE_KEY) {
            unestimated = Some(head.id().to_string());
        }
    };
    let next_in_line = |name: &str| format!("next in line after {name}, which waits for memory too");
    let mut head: Option<Head> = None;
    let mut taken = 0u64;
    for w in &ahead {
        let need_w = memcheck::need(w, jobs, v.rule, v.r.ceiling());
        let fits = memcheck::problem(w, r, &need_w, kept.plus(Reservation(taken))).is_none();
        match &head {
            None if fits => holders.push(Holder { name: name_of(w), free: Some(Freed::both(need_w.0 .0)), end: ends(&name_of(w), now, eta_of(w), now) }),
            None => {
                let start = reserved(w, start_of(need_w.0 .0, kept.plus(Reservation(taken)), &holders, v));
                note_unestimated(w, &start);
                // fallback: a head not stamped yet has had no estimate from this look on
                head = Some(Head { id: w.id().to_string(), name: name_of(w), start, unknown_since: w.f64(UNKNOWN_SINCE_KEY).unwrap_or(now) });
            }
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
                Some(why) => Verdict::Wait(format!("{}; cannot pass it: {why}", next_in_line(&h.name))),
                // fallback: none taken; whether there was an estimate goes on the record and in the memory log
                None => Verdict::Start { passed: Some(Passed { start_known: h.start.is_ok(), id: h.id, name: h.name }) },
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
            let start = reserved(me, start_of(need.0 .0, kept.plus(Reservation(taken)), &holders, v));
            note_unestimated(me, &start);
            let when = match start {
                Ok((at, _)) if at <= now => "its expected start has passed".into(),
                Ok((at, on)) if on.is_empty() => format!("expected to start {}", in_time(at - now)),
                Ok((at, on)) => format!("expected to start {}, when {} {}", in_time(at - now), on.join(", "), if on.len() == 1 { "ends" } else { "end" }),
                Err(why) => format!("start cannot be estimated: {why}{}", passes_of(me, now)),
            };
            Verdict::Wait(format!("{line}; {when}"))
        }
    };
    Decision { verdict, reserve, unestimated }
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
    fn a_job_past_its_eta_leaves_no_estimate_and_the_head_can_be_passed() {
        // `b` started 1000 s ago with eta 10m
        let jobs = [running("b", "10m"), waiting("h", 11, "1h", 1), waiting("j", 4, "1m", 2)];
        assert!(line(verdict("h", &jobs, &[("b", 2 * G)])).ends_with("; start cannot be estimated: b is past its eta"));
        assert_eq!(passed(verdict("j", &jobs, &[("b", 2 * G)])), "h");
    }

    #[test]
    fn every_holder_of_memory_must_have_a_known_end() {
        let mut jobs = case();
        jobs[1] = job(json!({"id": "b", "name": "b", "state": "running", "started": NOW - 1000.0, "cgroup": "b"}));
        let ends = "; start cannot be estimated: b has no eta";
        assert!(line(verdict("h", &jobs, HELD)).ends_with(ends));
        // also one whose memory `h` could do without
        assert!(line(verdict("h", &jobs, &[("a", 2 * G), ("b", G / 2)])).ends_with(ends));
        // one that holds nothing still keeps its reservation (2 GB, the default): `h` (11 of 12 GB) waits for it too
        assert!(line(verdict("h", &jobs, &[("a", 2 * G)])).ends_with(ends));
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

    /// The stall of 2 Jan 2027 with made-up ids: `a` asked 7 GB, holds 0.77, peaked at 4.62, and runs past its eta of 1h20m.
    /// Aged, it is kept at 1.5 x 4.62 = 6.93 GB, so 12 - 6.93 = 5.07 GB are free and the head (6.5 GB) does not fit.
    fn stall() -> Vec<JobRecord> {
        let blocker = json!({"id": "a", "name": "a", "state": "running", "started": NOW - 4860.0, "eta": "1h20m", "cgroup": "a",
                             "mem_limit": "7G", "mem_reserve": 7 * G, "held_peak": G * 462 / 100});
        let mut head = waiting("h", 1, "7m", 1);
        head.set("mem_limit", "6656M"); // 6.5 GB
        vec![job(blocker), head]
    }

    const STALL_HELD: &[(&str, u64)] = &[("a", G * 77 / 100)];

    /// `stall`, the head passed over since `ago` seconds.
    fn stalled_for(ago: f64) -> Vec<JobRecord> {
        let mut jobs = stall();
        jobs[1].set("start_unknown_since", NOW - ago);
        jobs
    }

    #[test]
    fn a_head_with_no_estimate_lets_the_jobs_that_fit_start_in_queue_order() {
        let mut jobs = stall();
        jobs.push(waiting("two", 2, "30m", 2));
        jobs.push(waiting("four", 4, "10m", 3));
        jobs.push(waiting("three", 3, "3h", 4));
        assert_eq!(passed(verdict("two", &jobs, STALL_HELD)), "h");
        // 5.07 - 2 leaves 3.07: not 4, but 3
        assert_eq!(line(verdict("four", &jobs, STALL_HELD)), "next in line after h, which waits for memory too; cannot pass it: the free memory goes to jobs ahead in line");
        assert_eq!(passed(verdict("three", &jobs, STALL_HELD)), "h");
        assert!(line(verdict("h", &jobs, STALL_HELD)).ends_with("; start cannot be estimated: a is past its eta"));
    }

    #[test]
    fn after_20_minutes_only_jobs_of_10_minutes_or_less_pass() {
        for (ago, eta, ok) in [(1199.0, "3h", true), (1201.0, "3h", false), (1201.0, "11m", false), (1201.0, "10m", true), (1201.0, "", false)] {
            let mut jobs = stalled_for(ago);
            let mut j = waiting("j", 2, eta, 2);
            if eta.is_empty() {
                j.remove("eta");
            }
            jobs.push(j);
            let v = verdict("j", &jobs, STALL_HELD);
            if ok {
                assert_eq!(passed(v), "h", "{ago} {eta}");
            } else {
                assert_eq!(line(v), "next in line after h, which waits for memory too; cannot pass it: a is past its eta, so h's start cannot be estimated; for over 20 min, so only a job with an eta of 10 min or less may pass", "{ago} {eta}");
            }
        }
    }

    #[test]
    fn the_head_says_how_often_it_was_passed_and_when_passing_narrows() {
        let mut jobs = stalled_for(600.0);
        assert!(line(verdict("h", &jobs, STALL_HELD)).ends_with("a is past its eta"));
        jobs[1].set("passed_unestimated", 2);
        assert!(line(verdict("h", &jobs, STALL_HELD)).ends_with("a is past its eta; passed by 2 later jobs while it cannot be estimated"));
        jobs[1].set("start_unknown_since", NOW - 1201.0);
        jobs[1].set("passed_unestimated", 1);
        assert!(line(verdict("h", &jobs, STALL_HELD)).ends_with("; passed by 1 later job while it cannot be estimated; now only jobs with an eta of 10 min or less may pass"));
    }

    #[test]
    fn a_head_that_fits_goes_before_every_later_job() {
        let mut jobs = stalled_for(5000.0);
        jobs[0].set("state", "done");
        jobs.push(waiting("j", 2, "1m", 2));
        assert_eq!(verdict("h", &jobs, &[]), Verdict::Start { passed: None });
        assert_eq!(line(verdict("j", &jobs, &[])), "next in line after h, which waits for memory too; cannot pass it: it can start now");
    }

    /// Made states: whenever a job is let start, it fits beside every earlier waiter that may start, and past the limit it is
    /// short where it passed a head with no estimate.
    #[test]
    fn a_job_let_start_never_takes_the_room_of_an_earlier_waiter_that_may_start() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut pick = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let etas = ["1m", "10m", "11m", "3h", ""];
        let (mut starts, mut passes) = (0, 0);
        for round in 0..4000 {
            let mut jobs = Vec::new();
            let mut held = Vec::new();
            let ids = ["r0", "r1", "r2"];
            for id in ids.iter().take(pick(4) as usize) {
                let mut j = running(id, ["1m", "1h", "3h"][pick(3) as usize]);
                j.set("mem_reserve", (1 + pick(7)) * G);
                j.set("held_peak", (1 + pick(5)) * G);
                held.push((*id, pick(4) * G));
                jobs.push(j);
            }
            for (i, id) in ["w0", "w1", "w2", "w3", "w4"].iter().enumerate() {
                let eta = etas[pick(5) as usize];
                let mut w = waiting(id, 1 + pick(7), eta, i as u32 + 1);
                if eta.is_empty() {
                    w.remove("eta");
                }
                if pick(2) == 0 {
                    w.set("start_unknown_since", NOW - pick(2500) as f64);
                }
                jobs.push(w);
            }
            let r = Reading { avail: 64 * G, total: 64 * G, jobs_cap: 12 * G, jobs_used: held.iter().map(|h| h.1).sum(), running: vec![], paused: vec![], paused_held: memcheck::HeldBytes(0) };
            let held_of = |cg: &str| Ok(held.iter().find(|h| h.0 == cg).map_or(0, |h| h.1));
            let v = View { r: &r, now: NOW, held_of: &held_of, gpu: None, rule: memcheck::SizeRule::Today };
            let need = |w: &JobRecord| memcheck::need(w, &jobs, v.rule, None);
            let kept = |skip: &str| memcheck::kept(&jobs, skip, NOW, &|cg| held_of(cg).ok());
            for me in jobs.iter().filter(|j| j.state() == "waiting") {
                let Verdict::Start { passed } = decide(me, &need(me), &jobs, &v).verdict else { continue };
                starts += 1;
                // it fits beside every earlier waiter that may start now
                let earlier: u64 = memcheck::waiters_ahead(me, &jobs).into_iter().filter(|w| matches!(decide(w, &need(w), &jobs, &v).verdict, Verdict::Start { .. })).map(|w| need(w).0 .0).sum();
                assert!(memcheck::problem(me, &r, &need(me), kept(me.id()).plus(Reservation(earlier))).is_none(), "round {round}: {} takes the room of an earlier waiter", me.id());
                if let Some(p) = passed {
                    passes += 1;
                    let head = jobs.iter().find(|j| j.id() == p.id).unwrap();
                    let over = head.f64("start_unknown_since").is_some_and(|t| NOW - t > 1200.0);
                    let unknown = jobs.iter().any(|j| j.state() == "running" && ends(j.id(), NOW - 1000.0, eta_of(j), NOW).is_err());
                    if over && unknown {
                        assert!(eta_of(me).is_some_and(|e| e <= 600.0), "round {round}: {} passes {} past the limit", me.id(), p.id);
                    }
                }
            }
        }
        assert!(starts > 1000 && passes > 100, "{starts} starts, {passes} passes");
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
