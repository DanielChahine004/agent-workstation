//! The queue watch: four conditions that mean the queue has stalled or slowed, judged from the job records alone
//! ([`judge`]). `web::queue_watch` raises each once per episode; `job watch` prints the verdict.

use super::backfill::NO_ESTIMATE;
use super::control::clock_start;
use super::memcheck::paused_in_run;
use super::slots::{asked, held, HELD_AT_KEY};
use crate::core::record::{lane_of, JobRecord, Lane};
use crate::core::units::{fmt_bytes, fmt_dur};
use crate::core::when::eta_seconds;
use crate::core::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// What the machine gives its jobs.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Bytes: the jobs' memory cap.
    pub mem_cap: u64,
    /// The job cores (the thread budget).
    pub cores: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    QueueStalled,
    BlockingOverrun,
    IdleWithWaiters,
    SlotHeldLong,
}

/// What was measured.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Figures {
    Stalled { waiting: usize, chained: usize, oldest_wait_s: f64, since_start_s: Option<f64> },
    /// Of the session's worst run; `more`: how many other runs of that session are over too.
    Overrun { eta_s: f64, ran_s: f64, blocked: usize, more: usize },
    Idle { waiting: usize, longest_wait_s: f64, held_bytes: u64, mem_cap: u64, threads: u64, cores: u32 },
    Slot { slot: String, held_s: f64, waiting: usize },
}

/// Who is to hear of a finding.
#[derive(Debug, Clone, PartialEq)]
pub enum To {
    /// The session that owns the blocking job; None: its record names none.
    Owner(Option<String>),
    /// The session of the config key `queue_watch_tell`.
    Watcher,
}

/// One thing a condition holds for now.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// Names the episode: the kind, and the blocking job where the condition has one.
    pub key: String,
    pub kind: Kind,
    pub jobs: Vec<String>,
    pub figures: Figures,
    pub to: To,
    /// The message.
    pub text: String,
}

/// One condition's verdict; it holds when `findings` is not empty.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub kind: Kind,
    /// The measured figures, also of a condition that does not hold.
    pub measured: String,
    pub findings: Vec<Finding>,
}

/// Queue stalled: this many local jobs wait (fewer is an ordinary queue), ...
pub const STALLED_WAITING: usize = 3;
/// ... the oldest for longer than most runs here take, ...
pub const STALLED_OLDEST: Duration = Duration::from_secs(30 * 60);
/// ... and nothing has moved for long enough that it is not a gap between two runs.
pub const STALLED_NO_START: Duration = Duration::from_secs(20 * 60);
/// A run this many times past its `--eta` is no longer a rough estimate, ...
pub const OVERRUN_FACTOR: f64 = 2.0;
/// ... and is told of only once it is also this long past it: short runs overrun by minutes many times a day.
pub const OVERRUN_PAST: Duration = Duration::from_secs(60 * 60);
/// Idle with waiters: a wait this long is not the time a job takes to start.
pub const IDLE_WAIT: Duration = Duration::from_secs(15 * 60);
/// The machine is idle while the jobs use under one part in this many of the memory cap and of the job cores.
pub const IDLE_PARTS: u64 = 4;
/// A slot held this long by a job that has not started blocks the others for longer than a start takes.
pub const SLOT_HELD: Duration = Duration::from_secs(15 * 60);

/// The four checks, in the order of [`Kind`].
pub fn judge(jobs: &[&JobRecord], limits: Limits, now: f64) -> Result<[Check; 4]> {
    let local: Vec<&JobRecord> = jobs.iter().copied().filter(|j| j.str("on").is_none_or(str::is_empty)).collect();
    let all: HashMap<&str, &JobRecord> = jobs.iter().map(|j| (j.id(), *j)).collect();
    let mut queued = vec![];
    for j in local.iter().copied().filter(|j| lane_of(j.state()) == Some(Lane::Queued)) {
        queued.push(Waiter::of(j, &all, now)?);
    }
    let running: Vec<&JobRecord> = local.iter().copied().filter(|j| lane_of(j.state()) == Some(Lane::Running)).collect();
    Ok([stalled(&local, &queued, now), overrun(&running, &queued, now), idle(&running, &queued, limits), slot_held(&queued, now)?])
}

/// A local job that waits to start.
struct Waiter<'a> {
    job: &'a JobRecord,
    /// It follows (`--after`) a job that is running or waiting itself, so it waits as it was told to.
    chained: bool,
    /// Since it could have started: from its submission (or Start), or the end of the last job it followed.
    waited_s: f64,
}

impl<'a> Waiter<'a> {
    fn of(job: &'a JobRecord, all: &HashMap<&str, &JobRecord>, now: f64) -> Result<Waiter<'a>> {
        let mut since = clock_start(job);
        let mut chained = false;
        for dep in job.after()? {
            // fallback: a dependency whose record was pruned ended long ago and moves no clock
            let Some(d) = all.get(dep.as_str()) else { continue };
            chained |= lane_of(d.state()).is_some();
            // fallback: a dependency that has not ended has no end to count from
            since = since.max(d.f64("ended").unwrap_or(since));
        }
        Ok(Waiter { job, chained, waited_s: now - since })
    }
}

/// The record keys that say why a job waits, the most particular first, with what each is called.
const REASONS: [(&str, &str); 6] = [(crate::run::owncpu::WAIT_KEY, "session cores"), ("slot_wait", "slot"), ("after_wait", "--after chain"), ("gpu_wait", "GPU"), ("disk_wait", "disk space"), ("mem_wait", "memory")];

/// A record holds a reason while the key is a non-empty string.
fn said<'a>(j: &'a JobRecord, key: &str) -> Option<&'a str> {
    j.str(key).filter(|r| !r.is_empty())
}

/// `12 memory, 2 --after chain`.
fn reasons<'a, 'j: 'a>(waiters: impl Iterator<Item = &'a Waiter<'j>>) -> String {
    let mut counts: Vec<(usize, &str)> = vec![];
    for w in waiters {
        // fallback: a waiter that gives no reason is counted as such, by name
        let what = REASONS.iter().find(|(key, _)| said(w.job, key).is_some()).map_or("no reason recorded", |(_, what)| what);
        match counts.iter_mut().find(|(_, w)| *w == what) {
            Some(c) => c.0 += 1,
            None => counts.push((1, what)),
        }
    }
    counts.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    counts.iter().map(|(n, what)| format!("{n} {what}")).collect::<Vec<_>>().join(", ")
}

/// `name (id)`, as the messages call a job.
fn named(j: &JobRecord) -> String {
    // fallback: a job with no name is called by its ID
    format!("{} ({})", j.str("name").filter(|n| !n.is_empty()).unwrap_or(j.id()), j.id())
}

fn owner(j: &JobRecord) -> To {
    To::Owner(j.str("session").filter(|s| !s.is_empty()).map(String::from))
}

fn dur(s: f64) -> String {
    fmt_dur(Some(s))
}

fn bytes(b: u64) -> String {
    fmt_bytes(Some(b as f64))
}

fn stalled(local: &[&JobRecord], queued: &[Waiter], now: f64) -> Check {
    let chained = queued.iter().filter(|w| w.chained).count();
    let free = queued.iter().filter(|w| !w.chained);
    let oldest = free.clone().max_by(|a, b| a.waited_s.total_cmp(&b.waited_s));
    let since_start_s = local.iter().filter_map(|j| j.f64("started")).max_by(f64::total_cmp).map(|t| now - t);
    // fallback: with no local start on record the figures say so
    let started = since_start_s.map_or_else(|| "never".to_string(), |s| format!("{} ago", dur(s)));
    let n = queued.len();
    let mut measured = format!("{n} local {} ({chained} behind a live --after job); last local start {started}", plural(n, "job waits", "jobs wait"));
    let mut findings = vec![];
    if let Some(o) = oldest {
        measured.push_str(&format!("; oldest of the others has waited {}", dur(o.waited_s)));
        if free.count() >= STALLED_WAITING && o.waited_s > STALLED_OLDEST.as_secs_f64() && since_start_s.is_none_or(|s| s > STALLED_NO_START.as_secs_f64()) {
            // fallback: with no local start on record the message says so
            let quiet = since_start_s.map_or_else(|| "no local job has ever started".to_string(), |s| format!("no local job has started for {}", dur(s)));
            let text = format!(
                "Queue stalled: {} local jobs wait, {chained} of them behind a live --after job; the oldest of the others, {}, has waited {}, and {quiet}. Waiting reasons: {}. Clear it: read the head's line in `job ls`, stop runs you no longer need, chain your own with --after, or resubmit with an honest --eta and --mem.",
                queued.len(),
                named(o.job),
                dur(o.waited_s),
                reasons(queued.iter()),
            );
            let figures = Figures::Stalled { waiting: queued.len(), chained, oldest_wait_s: o.waited_s, since_start_s };
            findings.push(Finding { key: "queue-stalled".into(), kind: Kind::QueueStalled, jobs: queued.iter().map(|w| w.job.id().to_string()).collect(), figures, to: To::Watcher, text });
        }
    }
    Check { kind: Kind::QueueStalled, measured, findings }
}

/// Whether `w`'s waiting line says it cannot start or pass because of `r`, or that the head's start cannot be estimated.
fn held_up_by(w: &JobRecord, r: &JobRecord) -> bool {
    // fallback: a job with no name is shown by its ID in the waiting lines
    let past = format!("{} is past its eta", r.str("name").filter(|n| !n.is_empty()).unwrap_or(r.id()));
    REASONS.iter().filter_map(|(key, _)| said(w, key)).any(|why| why.contains(r.id()) || why.contains(&past) || why.contains(NO_ESTIMATE))
}

/// A run past its `--eta` by both thresholds, and the waiters it holds up.
struct Late<'a> {
    job: &'a JobRecord,
    eta_s: f64,
    ran_s: f64,
    blocked: Vec<String>,
}

/// `1 job`, `2 jobs`: the word that goes with a count.
fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 {
        one
    } else {
        many
    }
}

fn overrun(running: &[&JobRecord], queued: &[Waiter], now: f64) -> Check {
    // by the owning session; a run whose record names none stands alone
    let mut sessions: BTreeMap<String, Vec<Late>> = BTreeMap::new();
    let mut count = 0;
    for r in running {
        // a run with no clear eta or no start cannot be past it
        let (Some(eta_s), Some(started)) = (r.str("eta").and_then(eta_seconds), r.f64("started")) else { continue };
        let ran_s = now - started - paused_in_run(r);
        if ran_s <= OVERRUN_FACTOR * eta_s || ran_s - eta_s < OVERRUN_PAST.as_secs_f64() {
            continue;
        }
        count += 1;
        let blocked = queued.iter().filter(|w| held_up_by(w.job, r)).map(|w| w.job.id().to_string()).collect();
        let key = match r.str("session").filter(|s| !s.is_empty()) {
            Some(session) => format!("session:{session}"),
            None => format!("job:{}", r.id()),
        };
        sessions.entry(key).or_default().push(Late { job: r, eta_s, ran_s, blocked });
    }
    let mut findings = vec![];
    for (key, late) in sessions {
        // the worst: of those that hold waiters up, the one furthest past its eta
        let Some(worst) = late.iter().filter(|l| !l.blocked.is_empty()).max_by(|a, b| (a.ran_s - a.eta_s).total_cmp(&(b.ran_s - b.eta_s))) else { continue };
        let (r, id, blocked, more) = (worst.job, worst.job.id(), worst.blocked.len(), late.len() - 1);
        // fallback: `eta_seconds` read the text, so it is there
        let text_eta = r.str("eta").unwrap_or_default();
        let also = match more {
            0 => String::new(),
            n => format!(" {n} more of your jobs {} also over.", plural(n, "is", "are")),
        };
        let text = format!(
            "Your job {} has run {}, over twice its --eta {text_eta} and {} min past it, and {blocked} waiting {} cannot start or pass because of it.{also} Clear it: check `job logs {id}`; if it is stuck or has given what you need, `job stop {id}` and chain your runs with --after; else give an honest --eta next time.",
            named(r),
            dur(worst.ran_s),
            OVERRUN_PAST.as_secs() / 60,
            plural(blocked, "job", "jobs"),
        );
        let figures = Figures::Overrun { eta_s: worst.eta_s, ran_s: worst.ran_s, blocked, more };
        let jobs = late.iter().map(|l| l.job.id().to_string()).chain(worst.blocked.iter().cloned()).collect();
        findings.push(Finding { key: format!("blocking-overrun:{key}"), kind: Kind::BlockingOverrun, jobs, figures, to: owner(r), text });
    }
    let measured = format!(
        "{count} running {} past twice the --eta and {} min past it, {} {} holding waiters up",
        plural(count, "job", "jobs"),
        OVERRUN_PAST.as_secs() / 60,
        findings.len(),
        plural(findings.len(), "session", "sessions"),
    );
    Check { kind: Kind::BlockingOverrun, measured, findings }
}

fn idle(running: &[&JobRecord], queued: &[Waiter], limits: Limits) -> Check {
    // a job behind a live one waits as told, and one that waits for the GPU waits for a resource
    let long: Vec<&Waiter> = queued.iter().filter(|w| !w.chained && said(w.job, "gpu_wait").is_none() && w.waited_s > IDLE_WAIT.as_secs_f64()).collect();
    // a job that just started has no measured peak yet: it holds nothing that was measured
    let held: u64 = running.iter().filter_map(|j| j.f64("held_peak")).map(|b| b as u64).sum();
    let threads: u64 = running.iter().filter_map(|j| j.i64("threads")).map(|t| t.max(0) as u64).sum();
    let use_now = format!("running jobs hold {} of the {} memory cap and {threads} of the {} job cores", bytes(held), bytes(limits.mem_cap), limits.cores);
    let waiting = long.len();
    let measured = format!("{waiting} {} waiting over {}; {use_now}", plural(waiting, "job", "jobs"), dur(IDLE_WAIT.as_secs_f64()));
    let mut findings = vec![];
    let longest = long.iter().map(|w| w.waited_s).max_by(f64::total_cmp);
    if let Some(longest_wait_s) = longest.filter(|_| held * IDLE_PARTS < limits.mem_cap && threads * IDLE_PARTS < u64::from(limits.cores)) {
        let text = format!(
            "Machine idle with waiters: {waiting} {} waited up to {} while {use_now}. Waiting reasons: {}. Clear it: find the slot, lock or --after job they wait on in `job ls`, then stop or resubmit it.",
            plural(waiting, "job has", "jobs have"),
            dur(longest_wait_s),
            reasons(long.iter().copied()),
        );
        let figures = Figures::Idle { waiting: long.len(), longest_wait_s, held_bytes: held, mem_cap: limits.mem_cap, threads, cores: limits.cores };
        findings.push(Finding { key: "idle-with-waiters".into(), kind: Kind::IdleWithWaiters, jobs: long.iter().map(|w| w.job.id().to_string()).collect(), figures, to: To::Watcher, text });
    }
    Check { kind: Kind::IdleWithWaiters, measured, findings }
}

fn slot_held(queued: &[Waiter], now: f64) -> Result<Check> {
    let (mut unknown, mut findings) = (0, vec![]);
    for h in queued {
        for claim in held(h.job)? {
            // a record written before the slot's time was kept cannot be judged; the verdict says how many
            let Some(at) = h.job.f64(HELD_AT_KEY) else {
                unknown += 1;
                continue;
            };
            let held_s = now - at;
            if held_s <= SLOT_HELD.as_secs_f64() {
                continue;
            }
            let mut others = vec![];
            for o in queued.iter().filter(|o| o.job.id() != h.job.id()) {
                if asked(o.job)?.contains(&claim.name) && !held(o.job)?.iter().any(|c| c.name == claim.name) {
                    others.push(o.job.id().to_string());
                }
            }
            if others.is_empty() {
                continue;
            }
            let (id, slot) = (h.job.id(), claim.name.as_str());
            let text = format!(
                "Your job {} has held the {slot} slot for {} while itself waiting, and {} {} for that slot. Clear it: `job stop {id}` and submit it again once it can start, or lower its --mem so it can start now.",
                named(h.job),
                dur(held_s),
                others.len(),
                plural(others.len(), "job waits", "jobs wait"),
            );
            let figures = Figures::Slot { slot: slot.to_string(), held_s, waiting: others.len() };
            let jobs = std::iter::once(id.to_string()).chain(others).collect();
            findings.push(Finding { key: format!("slot-held-long:{slot}:{id}"), kind: Kind::SlotHeldLong, jobs, figures, to: owner(h.job), text });
        }
    }
    let mut measured = format!("{} {} held over {} by a waiting job with others waiting", findings.len(), plural(findings.len(), "slot", "slots"), dur(SLOT_HELD.as_secs_f64()));
    if unknown > 0 {
        measured.push_str(&format!("; {unknown} {} with no {HELD_AT_KEY}, not judged", plural(unknown, "holder", "holders")));
    }
    Ok(Check { kind: Kind::SlotHeldLong, measured, findings })
}

impl Kind {
    /// The condition's name, as `job watch` prints it.
    pub fn title(self) -> &'static str {
        match self {
            Kind::QueueStalled => "queue stalled",
            Kind::BlockingOverrun => "blocking overrun",
            Kind::IdleWithWaiters => "idle machine with waiters",
            Kind::SlotHeldLong => "slot held long",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const NOW: f64 = 1_798_880_421.0;
    const G: u64 = 1 << 30;
    const LIMITS: Limits = Limits { mem_cap: 12 * G, cores: 20 };
    const H11: &str = "0102-150051-a90f";
    const HEAD: &str = "0102-161617-e65c";

    fn job(v: Value) -> JobRecord {
        JobRecord::from_value(v).unwrap()
    }

    fn run(id: &str, ago: f64, eta: &str, held: u64, threads: u64) -> Value {
        json!({"id": id, "name": id, "state": "running", "eta": eta, "submitted": NOW - ago, "started": NOW - ago, "held_peak": held, "threads": threads, "session": format!("s-{id}")})
    }

    fn wait(id: &str, ago: f64) -> Value {
        json!({"id": id, "name": id, "state": "waiting", "eta": "10m", "submitted": NOW - ago, "session": format!("s-{id}")})
    }

    fn with(mut v: Value, key: &str, val: impl Into<Value>) -> Value {
        v[key] = val.into();
        v
    }

    fn checks(jobs: &[Value]) -> [Check; 4] {
        let recs: Vec<JobRecord> = jobs.iter().cloned().map(job).collect();
        judge(&recs.iter().collect::<Vec<_>>(), LIMITS, NOW).unwrap()
    }

    fn holds(jobs: &[Value]) -> [bool; 4] {
        checks(jobs).map(|c| !c.findings.is_empty())
    }

    /// 2 Jan 2027: the head (6 GB) has waited 3 h 16 min, a run with --eta 1h30m has run 3 h 01 min, nothing passes, 14 wait.
    fn today() -> Vec<Value> {
        let mut jobs = vec![with(with(run(H11, 10860.0, "1h30m", 5 * G, 20), "name", "h11_scores.sh head"), "session", "s-pet")];
        jobs.push(with(with(wait(HEAD, 11760.0), "name", "run.sh"), "mem_wait", format!("too little memory: this job needs 6.0 GB (--mem); held by running {H11}; start cannot be estimated: h11_scores.sh head is past its eta")));
        for i in 0..11 {
            jobs.push(with(wait(&format!("w{i}"), 9000.0), "mem_wait", "next in line after run.sh, which waits for memory too; cannot pass it: h11_scores.sh head is past its eta, so run.sh's start cannot be estimated"));
        }
        for i in 0..2 {
            jobs.push(with(with(wait(&format!("c{i}"), 8000.0), "after", json!([HEAD])), "after_wait", format!("waits for {HEAD} to end; that job is queued itself")));
        }
        jobs
    }

    #[test]
    fn todays_queue_is_stalled_behind_an_overrun() {
        let [stalled, over, idle, slot] = checks(&today());
        assert_eq!(
            stalled.findings[0].text,
            format!("Queue stalled: 14 local jobs wait, 2 of them behind a live --after job; the oldest of the others, run.sh ({HEAD}), has waited 3h16m, and no local job has started for 3h01m. Waiting reasons: 12 memory, 2 --after chain. Clear it: read the head's line in `job ls`, stop runs you no longer need, chain your own with --after, or resubmit with an honest --eta and --mem.")
        );
        assert_eq!(stalled.findings[0].to, To::Watcher);
        assert_eq!(stalled.findings[0].figures, Figures::Stalled { waiting: 14, chained: 2, oldest_wait_s: 11760.0, since_start_s: Some(10860.0) });
        assert_eq!(over.findings.len(), 1);
        let f = &over.findings[0];
        assert_eq!(f.key, "blocking-overrun:session:s-pet");
        assert_eq!(f.to, To::Owner(Some("s-pet".into())));
        assert_eq!(f.figures, Figures::Overrun { eta_s: 5400.0, ran_s: 10860.0, blocked: 12, more: 0 });
        assert_eq!(
            f.text,
            format!("Your job h11_scores.sh head ({H11}) has run 3h01m, over twice its --eta 1h30m and 60 min past it, and 12 waiting jobs cannot start or pass because of it. Clear it: check `job logs {H11}`; if it is stuck or has given what you need, `job stop {H11}` and chain your runs with --after; else give an honest --eta next time.")
        );
        // 5 GB held is over a quarter of the 12 GB cap, and no slot is asked for
        assert!(idle.findings.is_empty() && slot.findings.is_empty());
    }

    #[test]
    fn stalled_needs_three_jobs_a_half_hour_and_no_recent_start() {
        let three = vec![wait("a", 1801.0), wait("b", 60.0), wait("c", 60.0), run("r", 1300.0, "5h", 8 * G, 20)];
        assert!(holds(&three)[0]);
        assert!(!holds(&three[1..])[0], "two waiting");
        let mut young = three.clone();
        young[0] = wait("a", 1799.0);
        assert!(!holds(&young)[0], "the oldest waits under 30 min");
        let mut moved = three.clone();
        moved.push(run("new", 1199.0, "5h", G, 1));
        assert!(!holds(&moved)[0], "a local job started under 20 min ago");
        let mut far = three.clone();
        far.push(with(run("cl", 60.0, "5h", 0, 48), "on", "node"));
        assert!(holds(&far)[0], "a cluster start is no local start");
        let mut cluster = three.clone();
        cluster[2] = with(wait("c", 60.0), "on", "node");
        assert!(!holds(&cluster)[0], "a cluster waiter is not in this queue");
        let mut chain = three.clone();
        chain[2] = with(wait("c", 60.0), "after", json!(["r"]));
        assert!(!holds(&chain)[0], "a job behind a running one waits as it was told to");
    }

    #[test]
    fn a_wait_counts_from_the_end_of_what_it_followed() {
        let done = with(with(run("d", 7200.0, "1h", 0, 1), "state", "done"), "ended", NOW - 300.0);
        let jobs = vec![done, with(wait("a", 3600.0), "after", json!(["d"])), wait("b", 60.0), wait("c", 60.0)];
        assert!(!holds(&jobs)[0]);
    }

    /// A waiter whose line names `ids`.
    fn held_by(id: &str, ids: &str) -> Value {
        with(wait(id, 60.0), "mem_wait", format!("too little memory; held by running {ids}"))
    }

    #[test]
    fn overrun_needs_twice_the_eta_an_hour_past_it_and_a_waiter_held_up() {
        let r = |ran: f64, eta: &str| run("r", ran, eta, 8 * G, 20);
        let w = || held_by("w", "r");
        // eta 10 min: an hour past it is 4200 s
        assert!(holds(&[r(4201.0, "10m"), w()])[1]);
        assert!(!holds(&[r(4199.0, "10m"), w()])[1], "under 60 min past its eta");
        // eta 2 h: twice it is 14400 s
        assert!(holds(&[r(14401.0, "2h"), w()])[1]);
        assert!(!holds(&[r(14399.0, "2h"), w()])[1], "an hour past, not twice");
        assert!(!holds(&[r(4201.0, "10m"), with(wait("w", 60.0), "slot_wait", "build slot, used by z")])[1], "nobody waits on it");
        assert!(!holds(&[with(r(4201.0, "10m"), "paused_sec", 100.0), w()])[1], "paused time does not count");
        assert!(!holds(&[with(r(4201.0, "10m"), "on", "node"), w()])[1], "a cluster job frees no local memory");
    }

    /// A job that waits for its session's cores (`owncpu`) is held up by the run its line names, like any other waiter.
    #[test]
    fn a_waiter_for_its_sessions_cores_is_counted_and_held_up() {
        let waiter = with(wait("w", 901.0), crate::run::owncpu::WAIT_KEY, "your job r is using 20 cores");
        let [_, over, _, _] = checks(&[run("r", 4201.0, "10m", 8 * G, 20), waiter.clone()]);
        assert_eq!(over.findings.len(), 1, "{}", over.measured);
        let [_, _, idle, _] = checks(&[run("r", 60.0, "5h", G, 4), waiter]);
        assert!(idle.findings[0].text.contains("Waiting reasons: 1 session cores. "), "{}", idle.findings[0].text);
    }

    #[test]
    fn one_overrun_finding_per_owner_session_names_the_worst() {
        let over = |id: &str, ran: f64, session: &str| with(run(id, ran, "10m", G, 1), "session", session);
        let two = [over("r1", 4300.0, "s-o"), over("r2", 9000.0, "s-o"), held_by("w", "r1, r2")];
        let [_, c, _, _] = checks(&two);
        assert_eq!(c.findings.len(), 1);
        let f = &c.findings[0];
        assert_eq!((f.key.as_str(), &f.to), ("blocking-overrun:session:s-o", &To::Owner(Some("s-o".into()))));
        assert_eq!(f.figures, Figures::Overrun { eta_s: 600.0, ran_s: 9000.0, blocked: 1, more: 1 });
        assert_eq!(
            f.text,
            "Your job r2 (r2) has run 2h30m, over twice its --eta 10m and 60 min past it, and 1 waiting job cannot start or pass because of it. 1 more of your jobs is also over. Clear it: check `job logs r2`; if it is stuck or has given what you need, `job stop r2` and chain your runs with --after; else give an honest --eta next time."
        );
        let mut three = two.to_vec();
        three.push(over("r3", 5000.0, "s-o"));
        let [_, c, _, _] = checks(&three);
        assert!(c.findings[0].text.contains(" 2 more of your jobs are also over. "), "{}", c.findings[0].text);
        let [_, c, _, _] = checks(&[over("r1", 4300.0, "s-o"), over("r2", 9000.0, "s-p"), held_by("w", "r1, r2")]);
        assert_eq!(c.findings.len(), 2);
    }

    #[test]
    fn idle_needs_a_quarter_hour_and_little_held() {
        let waiter = with(wait("w", 901.0), "slot_wait", "build slot, used by z");
        let idle = vec![run("r", 60.0, "5h", G, 4), waiter.clone()];
        assert!(holds(&idle)[2]);
        assert!(!holds(&[run("r", 60.0, "5h", G, 4), wait("w", 899.0)])[2], "a young wait");
        assert!(!holds(&[run("r", 60.0, "5h", 3 * G, 4), waiter.clone()])[2], "a quarter of the memory is held");
        assert!(!holds(&[run("r", 60.0, "5h", G, 5), waiter.clone()])[2], "a quarter of the cores are taken");
        assert!(!holds(&[run("r", 60.0, "5h", G, 4), with(wait("w", 901.0), "gpu_wait", "GPU busy")])[2], "the GPU is a resource");
        assert!(!holds(&[run("r", 960.0, "5h", G, 4), with(wait("w", 901.0), "after", json!(["r"]))])[2], "behind a live job");
        let held = with(wait("h", 2000.0), "state", "held");
        let dead = [held, with(with(wait("w", 901.0), "after", json!(["h"])), "after_wait", "waits for h to end; that job is held")];
        let [_, _, c, _] = checks(&dead);
        assert_eq!(
            c.findings[0].text,
            "Machine idle with waiters: 1 job has waited up to 15m01s while running jobs hold 0B of the 12.0G memory cap and 0 of the 20 job cores. Waiting reasons: 1 --after chain. Clear it: find the slot, lock or --after job they wait on in `job ls`, then stop or resubmit it."
        );
        assert_eq!(c.findings[0].to, To::Watcher);
        let [_, _, c, _] = checks(&[wait("a", 901.0), wait("b", 901.0)]);
        assert!(c.findings[0].text.contains(": 2 jobs have waited up to "), "{}", c.findings[0].text);
    }

    fn slot_case(held_ago: f64) -> Vec<Value> {
        let holder = with(with(with(with(wait("b", 2000.0), "slot_ask", json!(["build"])), "slot_held", json!([{"name": "build", "index": 0}])), "slot_held_at", NOW - held_ago), "mem_wait", "too little memory");
        let other = with(with(wait("o", 60.0), "slot_ask", json!(["build"])), "slot_wait", "build slot, used by b");
        vec![holder, other, run("r", 60.0, "5h", 8 * G, 20)]
    }

    #[test]
    fn a_slot_held_by_a_waiting_job() {
        let [_, _, _, slot] = checks(&slot_case(960.0));
        let f = &slot.findings[0];
        assert_eq!(f.key, "slot-held-long:build:b");
        assert_eq!(f.to, To::Owner(Some("s-b".into())));
        assert_eq!(f.figures, Figures::Slot { slot: "build".into(), held_s: 960.0, waiting: 1 });
        assert_eq!(
            f.text,
            "Your job b (b) has held the build slot for 16m00s while itself waiting, and 1 job waits for that slot. Clear it: `job stop b` and submit it again once it can start, or lower its --mem so it can start now."
        );
        let mut two = slot_case(960.0);
        two.push(with(with(wait("p", 60.0), "slot_ask", json!(["build"])), "slot_wait", "build slot, used by b"));
        let [_, _, _, c] = checks(&two);
        assert!(c.findings[0].text.contains("and 2 jobs wait for that slot."), "{}", c.findings[0].text);
        assert!(!holds(&slot_case(899.0))[3], "held under 15 min");
        let mut alone = slot_case(960.0);
        alone.remove(1);
        assert!(!holds(&alone)[3], "nobody else waits for it");
        let mut running = slot_case(960.0);
        running[0] = with(running[0].clone(), "state", "running");
        assert!(!holds(&running)[3], "a running holder uses its slot");
        let mut old = slot_case(960.0);
        old[0].as_object_mut().unwrap().remove("slot_held_at");
        let [_, _, _, c] = checks(&old);
        assert!(c.findings.is_empty() && c.measured.contains("1 holder with no slot_held_at"), "{}", c.measured);
    }
}
