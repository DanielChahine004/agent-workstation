//! The queue watch: four conditions that mean the queue has stalled or slowed, judged from the job records alone
//! ([`judge`]). `web::queue_watch` raises each once per episode; `job watch` prints the verdict.

use super::memcheck::paused_in_run;
use crate::core::record::{lane_of, JobRecord, Lane};
use crate::core::Result;
use serde::Serialize;
use std::time::Duration;

/// What the machine gives its jobs.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Bytes: the jobs' memory cap.
    pub mem_cap: u64,
    /// The job cores (the thread budget).
    pub cores: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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
    Overrun { eta_s: f64, ran_s: f64, blocked: usize },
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

/// The four checks, in the order of [`Kind`].
pub fn judge(jobs: &[&JobRecord], limits: Limits, now: f64) -> Result<[Check; 4]> {
    // fallback: a stub of the tests-only commit, which only panics
    let _ = (jobs, limits, now, paused_in_run, lane_of, Duration::ZERO, Lane::Queued);
    todo!("queue watch: judge")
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
        assert_eq!(f.key, format!("blocking-overrun:{H11}"));
        assert_eq!(f.to, To::Owner(Some("s-pet".into())));
        assert_eq!(f.figures, Figures::Overrun { eta_s: 5400.0, ran_s: 10860.0, blocked: 12 });
        assert_eq!(
            f.text,
            format!("Your job h11_scores.sh head ({H11}) has run 3h01m, over twice its --eta 1h30m, and 12 waiting job(s) cannot start or pass because of it. Clear it: check `job logs {H11}`; if it is stuck or has given what you need, `job stop {H11}` and chain your runs with --after; else give an honest --eta next time.")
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

    #[test]
    fn overrun_needs_twice_the_eta_and_a_waiter_held_up() {
        let hold = with(wait("w", 60.0), "mem_wait", "too little memory; held by running r");
        let over = vec![run("r", 1201.0, "10m", 8 * G, 20), hold.clone()];
        assert!(holds(&over)[1]);
        assert!(!holds(&[run("r", 1199.0, "10m", 8 * G, 20), hold.clone()])[1], "not past twice");
        assert!(!holds(&[run("r", 1201.0, "10m", 8 * G, 20), with(wait("w", 60.0), "slot_wait", "build slot, used by z")])[1], "nobody waits on it");
        assert!(!holds(&[with(run("r", 1201.0, "10m", 8 * G, 20), "paused_sec", 100.0), hold])[1], "paused time does not count");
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
            "Machine idle with waiters: 1 jobs have waited up to 15m01s while running jobs hold 0B of the 12.0G memory cap and 0 of the 20 job cores. Waiting reasons: 1 --after chain. Clear it: find the slot, lock or --after job they wait on in `job ls`, then stop or resubmit it."
        );
        assert_eq!(c.findings[0].to, To::Watcher);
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
            "Your job b (b) has held the build slot for 16m00s while itself waiting, and 1 job(s) wait for that slot. Clear it: `job stop b` and submit it again once it can start, or lower its --mem so it can start now."
        );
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
        assert!(c.findings.is_empty() && c.measured.contains("1 holder(s) with no slot_held_at"), "{}", c.measured);
    }
}
