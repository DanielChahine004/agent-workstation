//! One session's many-thread queued jobs do not start beside each other and starve the machine (2 Jan 2027: five 20-thread
//! runs of one session started together on 24 threads, got about 3 cores each and ran 2 h against an eta of 25 min).

use super::backend::Backend;
use super::jobscan::runner_jobs;
use super::memcheck::{paused_in_run, RESERVE_S};
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::{when, Error, Result};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

/// A `--queue` job that asks for more threads than this is held to the rule.
pub const ASK_OVER_THREADS: u32 = 10;
/// A running job's cores are the mean over this long.
pub const WINDOW: Duration = Duration::from_secs(60);
/// The waiting reason on the record.
pub const WAIT_KEY: &str = "cores_wait";
/// When the job began to wait here: its place in its session's line.
pub const QUEUED_KEY: &str = "cores_queued_at";
/// Set once the job is let past: its session's later jobs count it before its command starts.
pub const TURN_KEY: &str = "cores_turn";

/// CPUs kept busy, as a mean over time.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Cores(pub f64);

#[derive(Debug, Clone, Copy)]
pub struct Rule {
    /// Half of the threads jobs are sized from.
    pub half: Cores,
    pub window: Duration,
}

/// Half of `job_threads`, the threads jobs are sized from (`platform::thread_budget`, also a job's default `--threads`).
pub fn half_of(job_threads: u32) -> Cores {
    Cores(f64::from(job_threads) / 2.0)
}

/// Whether the rule holds for this job. A `--on` job's threads are another machine's.
pub fn applies(rec: &JobRecord) -> bool {
    rec.bool("queue") == Some(true) && rec.i64("threads").is_some_and(|t| t > i64::from(ASK_OVER_THREADS)) && here(rec) && session(rec).is_some()
}

fn here(j: &JobRecord) -> bool {
    j.str("on").is_none_or(str::is_empty)
}

/// The session that owns a job, as `job stop` judges it. A job submitted outside a session has none.
fn session(j: &JobRecord) -> Option<&str> {
    j.str("session").filter(|s| !s.is_empty())
}

/// The CPU readings `(time, cpu_usec)` a waiting runner has taken of its session's running jobs, by job id.
#[derive(Debug, Default)]
pub struct Readings(HashMap<String, VecDeque<(f64, u64)>>);

impl Readings {
    /// Add a reading. Returns the mean cores over the last `window` (over less while the readings span less, None from a
    /// single reading) and whether they span the window.
    fn add(&mut self, id: &str, now: f64, cpu_usec: u64, window: Duration) -> (Option<Cores>, bool) {
        let q = self.0.entry(id.to_string()).or_default();
        q.push_back((now, cpu_usec));
        // keep one reading at least `window` old
        while q.len() > 1 && q[1].0 <= now - window.as_secs_f64() {
            q.pop_front();
        }
        let (t0, c0) = q[0];
        let span = now - t0;
        let mean = (span > 0.0).then(|| Cores(cpu_usec.saturating_sub(c0) as f64 / 1e6 / span));
        (mean, span >= window.as_secs_f64())
    }
}

/// What one of the session's jobs takes.
struct User<'a> {
    id: &'a str,
    cores: Cores,
    /// Let past this wait, its command not started yet.
    pending: bool,
}

fn granted(j: &JobRecord) -> Result<Cores> {
    let t = j.f64("threads").ok_or_else(|| Error::Record(format!("job {}: its record has no thread count", j.id())))?;
    Ok(Cores(t))
}

fn cores_text(c: Cores) -> String {
    let n = c.0.round();
    format!("{n} core{}", if n == 1.0 { "" } else { "s" })
}

/// Why the session's jobs leave `me` no cores now, or None.
fn busy(be: &dyn Backend, me: &JobRecord, jobs: &[JobRecord], rule: Rule, now: f64, seen: &mut Readings) -> Result<Option<String>> {
    let mut users: Vec<User> = vec![];
    // a job whose readings do not span the window yet, or cannot be taken
    let mut unknown: Option<String> = None;
    for j in jobs.iter().filter(|j| j.id() != me.id() && j.is_live() && here(j) && session(j) == session(me)) {
        // a paused job is frozen; its readings begin again when it goes on
        if j.state() == "paused" {
            seen.0.remove(j.id());
            continue;
        }
        let Some(started) = j.f64("started").filter(|t| *t > 0.0) else {
            if j.contains(TURN_KEY) {
                users.push(User { id: j.id(), cores: granted(j)?, pending: true });
            }
            continue;
        };
        if j.state() != "running" {
            continue;
        }
        // a young job may not have reached its threads yet
        if now - started - paused_in_run(j) < RESERVE_S {
            users.push(User { id: j.id(), cores: granted(j)?, pending: false });
            continue;
        }
        let Some(stats) = be.stats(j) else {
            unknown = Some(format!("cannot read the CPU time of your job {}", j.id()));
            continue;
        };
        let (mean, full) = seen.add(j.id(), now, stats.cpu_usec, rule.window);
        if let Some(cores) = mean {
            users.push(User { id: j.id(), cores, pending: false });
        }
        if !full {
            unknown.get_or_insert_with(|| format!("measuring the cores your job {} uses", j.id()));
        }
    }
    if users.iter().map(|u| u.cores.0).sum::<f64>() >= rule.half.0 {
        let u = users.iter().max_by(|a, b| a.cores.0.total_cmp(&b.cores.0)).expect("a sum of at least half a core has a user");
        return Ok(Some(if u.pending {
            format!("your job {} goes first and takes {}", u.id, cores_text(u.cores))
        } else {
            format!("your job {} is using {}", u.id, cores_text(u.cores))
        }));
    }
    Ok(unknown)
}

/// The session's job that has waited here longer than `me`, if any: they start in the order they came.
fn ahead<'a>(me: &JobRecord, jobs: &'a [JobRecord]) -> Option<&'a str> {
    // fallback: a job not yet in the line is behind every job in it
    let place = |j: &JobRecord| (j.f64(QUEUED_KEY).unwrap_or(f64::INFINITY), j.id().to_string());
    let mine = place(me);
    jobs.iter()
        .filter(|j| j.id() != me.id() && j.is_live() && j.state() != "paused" && j.contains(QUEUED_KEY) && !j.contains(TURN_KEY) && session(j) == session(me))
        .map(|j| (place(j), j.id()))
        .filter(|(p, _)| p.0.total_cmp(&mine.0).then(p.1.cmp(&mine.1)).is_lt())
        .min_by(|a, b| a.0 .0.total_cmp(&b.0 .0).then(a.0 .1.cmp(&b.0 .1)))
        .map(|(_, id)| id)
}

/// One look: true once `id` has its turn; else its record says why not. Under `db.lock`, so two jobs of a session cannot both
/// take the same cores.
pub fn look(state: &State, be: &dyn Backend, id: &str, rule: Rule, now: f64, seen: &mut Readings) -> Result<bool> {
    let g = state.lock_db()?;
    let jobs = runner_jobs(state, None)?.jobs;
    let mut me = state.read_job(id)?;
    let before = me.to_text();
    if !me.contains(QUEUED_KEY) {
        me.set(QUEUED_KEY, now);
    }
    let mut go = false;
    if me.state() != "paused" {
        let why = match busy(be, &me, &jobs, rule, now, seen)? {
            Some(why) => Some(why),
            None => ahead(&me, &jobs).map(|a| format!("your job {a} came first and waits too")),
        };
        match why {
            Some(why) => {
                me.set("state", "waiting");
                me.set(WAIT_KEY, why);
            }
            None => {
                me.remove(WAIT_KEY);
                me.set(TURN_KEY, now);
                go = true;
            }
        }
    }
    if me.to_text() != before {
        state.write_job(&g, &mut me)?;
    }
    Ok(go)
}

/// Wait (state `waiting`, the reason in `cores_wait`) until the job has its turn. False: a stop arrived. It reserves no memory
/// and is no waiter of the memory line, as with a slot wait.
pub fn wait_for_cores(state: &State, be: &dyn Backend, id: &str, rule: Rule, stopped: &dyn Fn() -> bool, pause: Duration) -> Result<bool> {
    let mut seen = Readings::default();
    loop {
        if stopped() {
            return Ok(false);
        }
        let mut jobs = runner_jobs(state, None)?.jobs;
        super::control::reconcile(state, be, &mut jobs)?;
        if look(state, be, id, rule, when::now(), &mut seen)? {
            return Ok(true);
        }
        std::thread::sleep(pause);
    }
}
