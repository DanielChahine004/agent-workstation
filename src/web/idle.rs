//! The idle runner's decision and the `auto_held` block of the status (job.py `IdleRunner.step`, 713-880): what the page shows
//! about held jobs that start when the PC has been idle for an hour, and this PC's GPU jobs chained after another run, which
//! start when that run is done. This module only decides and describes; starting the chosen job belongs to the server loop
//! (`Decision::start`).

use super::labels::nice_job;
use crate::cli::held::{chained_gpu, dead_dep, held_blocked, needs_ok, AutoHeld};
use crate::core::record::JobRecord;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// A longer gap between two samples (the PC slept, the clock jumped) restarts the idle hour.
pub const GAP_S: f64 = 60.0;
/// How long the PC must have been idle before a held job starts by itself.
pub const IDLE_S: f64 = 3600.0;
/// Machine CPU or GPU use above this (with no job live) counts as busy.
pub const BUSY_PCT: f64 = 20.0;
/// After an auto-started job was last seen, the CPU/GPU check is skipped so its leftover load settles.
pub const SETTLE_S: f64 = 60.0;

pub struct IdleRunner {
    last_busy: f64,
    last_t: Option<f64>,
    /// Whether the idle hour was already met when the running auto jobs started.
    idle_ok: bool,
    auto_seen: f64,
    /// Ids a start was attempted for in this process: never tried again (a blocked job is left alone).
    tried: HashSet<String>,
    /// A start is under way (it runs off the sampling thread).
    starting: bool,
    /// When the last start attempt ended: a sample taken before that still shows the old state.
    fin: f64,
}

/// What one sample decided.
pub struct Decision {
    /// The `auto_held` status block.
    pub block: Value,
    /// A held job to start now, and whether the user asked for it ("start now").
    pub start: Option<(String, bool)>,
    /// A "start now" window with nothing left to start: the switch file should drop `rush_until`.
    pub end_rush: bool,
}

/// What the runner reads of the machine.
pub struct Load {
    pub cpu_busy: f64,
    pub gpu_util: Option<f64>,
    /// The machine has a GPU whose use is unknown: no held job starts on a guess.
    pub gpu_unreadable: bool,
}

fn min_words(s: f64) -> String {
    let m = ((s / 60.0).round_ties_even() as i64).max(1);
    if m < 120 {
        format!("{m} min")
    } else {
        format!("{} h", (m as f64 / 60.0).round_ties_even() as i64)
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(_) => true,
    }
}

type ById<'a> = HashMap<&'a str, &'a JobRecord>;

/// Whether a held job's chain (it and the held jobs it waits for) uses the GPU.
fn gpu_chain(j: &JobRecord, by: &ById, seen: &[&str]) -> bool {
    j.bool("gpu") == Some(true)
        // fallback: a job with no dependencies or no rush time has none
        || j.after().unwrap_or_default().iter().any(|d| {
            by.get(d.as_str()).is_some_and(|x| x.state() == "held" && !seen.contains(&d.as_str()) && gpu_chain(x, by, &[seen, &[j.id()]].concat()))
        })
}

fn eligible(j: &JobRecord, by: &ById, get: &dyn Fn(&str) -> Option<JobRecord>, tried: &HashSet<String>, seen: &[&str]) -> bool {
    if needs_ok(j) || truthy(j.get("blocked")) || tried.contains(j.id()) || dead_dep(j, get).is_some() {
        return false;
    }
    // fallback: a job with no dependencies or no rush time has none
    for d in j.after().unwrap_or_default() {
        let Some(dep) = by.get(d.as_str()) else { continue }; // not shown: dead_dep read its record on disk
        if dep.state() == "done" || dep.is_live() {
            continue;
        }
        if dep.state() != "held" || seen.contains(&d.as_str()) || !eligible(dep, by, get, tried, &[seen, &[j.id()]].concat()) {
            return false;
        }
    }
    true
}

/// Whether this held job's turn has come: a chained GPU job of this PC that needs no OK, every `--after` job of which is done.
/// It starts without the idle hour; the GPU lock and the CPU memory limit (`run::gpuauto`) still hold it in the runner.
fn turn_come(j: &JobRecord, get: &dyn Fn(&str) -> Option<JobRecord>, tried: &HashSet<String>) -> bool {
    chained_gpu(j)
        && !needs_ok(j)
        && !truthy(j.get("blocked"))
        && !tried.contains(j.id())
        // fallback: a job with no dependencies or no rush time has none
        && j.after().unwrap_or_default().iter().all(|d| get(d).is_some_and(|x| x.state() == "done"))
}

impl IdleRunner {
    pub fn new(now: f64) -> Self {
        IdleRunner { last_busy: now, last_t: None, idle_ok: false, auto_seen: -1e18, tried: HashSet::new(), starting: false, fin: 0.0 }
    }

    /// The start the last decision asked for has ended (whether it worked or not) at `at`.
    pub fn finished(&mut self, at: f64) {
        self.starting = false;
        self.fin = at;
    }

    /// One sample. `jobs` are the jobs the status shows; `get` finds any record by id (shown or on disk).
    pub fn step(&mut self, now: f64, ah: &AutoHeld, jobs: &[JobRecord], load: &Load, get: &dyn Fn(&str) -> Option<JobRecord>) -> Decision {
        if let Some(prev) = self.last_t {
            let gap = now - prev;
            if gap > GAP_S || gap < 0.0 {
                self.last_busy = now;
                self.idle_ok = false;
            }
        }
        self.last_t = Some(now);
        let on = ah.on;
        // fallback: a job with no dependencies or no rush time has none
        let mut rush = on && ah.rush_until.unwrap_or(0.0) > now;
        let by: ById = jobs.iter().map(|j| (j.id(), j)).collect();
        let live: Vec<&JobRecord> = jobs.iter().filter(|j| j.is_live()).collect();
        // a chained GPU job started on its turn, not because the PC was idle: it counts as any other running job
        let mine: Vec<&JobRecord> = live.iter().copied().filter(|j| truthy(j.get("auto_started")) && !chained_gpu(j)).collect();
        if !mine.is_empty() {
            self.auto_seen = now;
        }
        let busy_why = if live.len() > mine.len() {
            Some("another job is running")
        } else if live.is_empty() && now - self.auto_seen >= SETTLE_S {
            if load.cpu_busy > BUSY_PCT {
                Some("the CPU is busy")
            } else if load.gpu_util.is_some_and(|u| u > BUSY_PCT) {
                Some("the GPU is busy")
            } else if load.gpu_unreadable {
                Some("the GPU cannot be read")
            } else {
                None
            }
        } else {
            None
        };
        if busy_why.is_some() {
            self.last_busy = now;
        }
        let idle_for = now - self.last_busy;
        if mine.is_empty() {
            self.idle_ok = busy_why.is_none() && idle_for >= IDLE_S;
        }
        let mut held: Vec<&JobRecord> = jobs.iter().filter(|j| j.state() == "held").collect();
        held.sort_by(|a, b| a.submitted().total_cmp(&b.submitted()));
        let lanes: Vec<bool> = mine.iter().map(|x| x.bool("gpu") == Some(true)).collect();
        let cand = held.iter().copied().find(|j| eligible(j, &by, get, &self.tried, &[]) && !lanes.contains(&gpu_chain(j, &by, &[])));
        let turn = held.iter().copied().find(|j| on && turn_come(j, get, &self.tried));
        let n_ok = held.iter().filter(|j| needs_ok(j)).count();
        let blocked: Vec<&str> = held.iter().filter(|j| held_blocked(j, get).is_some()).map(|j| j.id()).collect();
        let n_bl = blocked.len();
        let n_ok_only = held.iter().filter(|j| needs_ok(j) && !blocked.contains(&j.id())).count();
        let n_wait = held.len() - n_bl - n_ok_only;
        let nm = |j: &JobRecord| nice_job(j.str("name"));
        let mut end_rush = false;
        if rush && !self.starting && !held.iter().any(|j| eligible(j, &by, get, &self.tried, &[])) {
            end_rush = true; // nothing left to start: the "start now" window ends
            rush = false;
        }
        let wait = !rush && (busy_why.is_some() || idle_for < IDLE_S || (!mine.is_empty() && !self.idle_ok));
        let reason = if !on {
            "Off: held jobs only start when you press Start.".to_string()
        } else if self.starting {
            "Starting a held job.".to_string()
        } else if let Some(t) = turn {
            format!("Starting {}: the run it waits for is done.", nm(t))
        } else if !mine.is_empty() && (cand.is_none() || wait) {
            format!("Running {}, started because the PC was idle. The next held job waits until it ends.", nm(mine[0]))
        } else if !mine.is_empty() {
            let c = cand.expect("checked");
            format!(
                "Running {}, started because the PC was idle. Next: run {} alongside it ({}).",
                nm(mine[0]),
                nm(c),
                if gpu_chain(c, &by, &[]) { "it uses the GPU" } else { "it needs no GPU" }
            )
        } else if held.is_empty() {
            "No held jobs.".to_string()
        } else if let Some(c) = cand {
            if rush {
                format!("Starting {} now, as you asked.", nm(c))
            } else if let Some(why) = busy_why {
                format!("Waiting: the PC is busy now ({why}). Next: run {} after an idle hour.", nm(c))
            } else if idle_for < IDLE_S {
                format!("Waiting: PC busy {} ago. Next: run {} in {}.", min_words(idle_for), nm(c), min_words(IDLE_S - idle_for))
            } else {
                format!("Next: run {} now.", nm(c))
            }
        } else {
            let parts: Vec<String> = [(n_ok_only, "need your OK"), (n_bl, "blocked"), (n_wait, "waiting for another job")]
                .iter()
                .filter(|(n, _)| *n > 0)
                .map(|(n, w)| format!("{n} {w}"))
                .collect();
            if n_ok_only == held.len() {
                "Nothing eligible: all held jobs need your OK.".to_string()
            } else {
                format!("Nothing eligible: {}.", parts.join(", "))
            }
        };
        let block = json!({
            "on": on,
            "idle_since": if busy_why.is_some() { Value::Null } else { json!(self.last_busy) },
            "idle_for_s": idle_for.round_ties_even() as i64,
            "next": turn.or(cand).map(|c| c.id()),
            "next_name": turn.or(cand).map(nm),
            "reason": reason,
            "rush": rush,
            "n_needs_ok": n_ok,
            "n_blocked": n_bl,
            "n_waiting": n_wait,
            "starts_at": if on && turn.is_none() && cand.is_some() && busy_why.is_none() && !rush { json!(self.last_busy + IDLE_S) } else { Value::Null },
        });
        let after_idle = cand.filter(|_| on && !wait).map(|c| (c.id().to_string(), rush));
        let start = turn.map(|t| (t.id().to_string(), false)).or(after_idle).filter(|_| !self.starting && now >= self.fin);
        if let Some((id, _)) = &start {
            self.tried.insert(id.clone());
            self.starting = true;
        }
        Decision { block, start, end_rush }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(s: &str) -> JobRecord {
        JobRecord::parse(s).unwrap()
    }

    fn ah(on: bool, rush_until: Option<f64>) -> AutoHeld {
        AutoHeld { on, by: None, t: None, rush_until }
    }

    fn run(r: &mut IdleRunner, now: f64, a: &AutoHeld, jobs: &[JobRecord], cpu: f64) -> Decision {
        let by: HashMap<String, JobRecord> = jobs.iter().map(|j| (j.id().to_string(), j.clone())).collect();
        r.step(now, a, jobs, &Load { cpu_busy: cpu, gpu_util: None, gpu_unreadable: false }, &|id| by.get(id).cloned())
    }

    #[test]
    fn off_and_no_jobs() {
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 10.0, &ah(false, None), &[], 0.0);
        assert_eq!(d.block["reason"], "Off: held jobs only start when you press Start.");
        assert_eq!(d.block["idle_for_s"], 10);
        assert!(d.start.is_none());
        let d = run(&mut r, 20.0, &ah(true, None), &[], 0.0);
        assert_eq!(d.block["reason"], "No held jobs.");
    }

    // Expected: an unknown GPU load must not count as idle, however long it lasts (the wait is an hour, 3600 s).
    #[test]
    fn no_held_job_starts_while_the_gpu_cannot_be_read() {
        let jobs = [rec(r#"{"id":"a","state":"held","submitted":1,"needs_ok":false,"name":"fit_a.py"}"#)];
        let by: HashMap<String, JobRecord> = jobs.iter().map(|j| (j.id().to_string(), j.clone())).collect();
        let mut r = IdleRunner::new(0.0);
        for k in 1..=200 {
            let d = r.step(50.0 * f64::from(k), &ah(true, None), &jobs, &Load { cpu_busy: 0.0, gpu_util: None, gpu_unreadable: true }, &|id| by.get(id).cloned());
            assert!(d.start.is_none(), "started at {}", 50 * k);
            assert!(d.block["idle_since"].is_null(), "{}", d.block);
        }
    }

    #[test]
    fn needs_ok_counts_and_blocked_reads_blocked() {
        let jobs = [
            rec(r#"{"id":"a","state":"held","submitted":1,"needs_ok":true}"#),
            rec(r#"{"id":"b","state":"held","submitted":2,"needs_ok":false,"blocked":"no disk"}"#),
        ];
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 5.0, &ah(true, None), &jobs, 0.0);
        assert_eq!(d.block["n_needs_ok"], 1);
        assert_eq!(d.block["n_blocked"], 1);
        assert_eq!(d.block["n_waiting"], 0);
        assert_eq!(d.block["reason"], "Nothing eligible: 1 need your OK, 1 blocked.");
        assert_eq!(d.block["next"], Value::Null);
    }

    #[test]
    fn waits_an_idle_hour_then_starts_the_oldest_eligible() {
        let jobs = [rec(r#"{"id":"b","state":"held","submitted":2,"needs_ok":false,"name":"fit_b.py"}"#), rec(r#"{"id":"a","state":"held","submitted":1,"needs_ok":false,"name":"fit_a.py"}"#)];
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 30.0, &ah(true, None), &jobs, 0.0);
        assert_eq!(d.block["next"], "a");
        assert_eq!(d.block["reason"], "Waiting: PC busy 1 min ago. Next: run fit a in 60 min.");
        assert_eq!(d.block["starts_at"], 3600.0);
        assert!(d.start.is_none());
        let mut t = 30.0;
        let d = loop {
            t += 50.0;
            assert!(t < 4000.0, "no start after an idle hour");
            let d = run(&mut r, t, &ah(true, None), &jobs, 0.0);
            if d.start.is_some() {
                break d;
            }
        };
        assert!(t >= 3600.0, "started at {t}, before the idle hour was over");
        assert_eq!(d.start, Some(("a".to_string(), false)));
        assert_eq!(d.block["reason"], "Next: run fit a now.");
    }

    #[test]
    fn a_busy_cpu_restarts_the_hour_and_a_gap_does() {
        let jobs = [rec(r#"{"id":"a","state":"held","submitted":1,"needs_ok":false}"#)];
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 50.0, &ah(true, None), &jobs, 90.0);
        assert_eq!(d.block["idle_since"], Value::Null);
        assert_eq!(d.block["reason"], "Waiting: the PC is busy now (the CPU is busy). Next: run job after an idle hour.");
        run(&mut r, 100.0, &ah(true, None), &jobs, 0.0);
        let d = run(&mut r, 100.0 + 61.0, &ah(true, None), &jobs, 0.0); // a gap over a minute: that time was not shown idle
        assert_eq!(d.block["idle_for_s"], 0);
    }

    #[test]
    fn rush_skips_the_wait_and_ends_when_nothing_is_left() {
        let jobs = [rec(r#"{"id":"a","state":"held","submitted":1,"needs_ok":false}"#)];
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 5.0, &ah(true, Some(100.0)), &jobs, 0.0);
        assert_eq!(d.start, Some(("a".to_string(), true)));
        assert_eq!(d.block["reason"], "Starting job now, as you asked.");
        assert_eq!(d.block["starts_at"], Value::Null);
        let none = [rec(r#"{"id":"a","state":"held","submitted":1,"needs_ok":true}"#)];
        let d = run(&mut r, 6.0, &ah(true, Some(100.0)), &none, 0.0);
        assert!(!d.end_rush, "the window stays while a start is under way");
        assert_eq!(d.block["reason"], "Starting a held job.");
        r.finished(6.5);
        let d = run(&mut r, 7.0, &ah(true, Some(100.0)), &none, 0.0);
        assert!(d.end_rush && d.block["rush"] == false);
    }

    #[test]
    fn a_start_is_asked_once_per_job_and_never_while_another_is_under_way() {
        let jobs = [rec(r#"{"id":"a","state":"held","submitted":1,"needs_ok":false}"#), rec(r#"{"id":"b","state":"held","submitted":2,"needs_ok":false}"#)];
        let mut r = IdleRunner::new(0.0);
        let rush = ah(true, Some(1000.0));
        assert_eq!(run(&mut r, 5.0, &rush, &jobs, 0.0).start, Some(("a".to_string(), true)));
        assert!(run(&mut r, 6.0, &rush, &jobs, 0.0).start.is_none(), "one start at a time");
        r.finished(7.0);
        assert!(run(&mut r, 6.5, &rush, &jobs, 0.0).start.is_none(), "a sample older than the end of the start shows the old state");
        // the record of `a` is still held (the start failed): it is not asked again, `b` is
        let d = run(&mut r, 8.0, &rush, &jobs, 0.0);
        assert_eq!(d.start, Some(("b".to_string(), true)));
        assert_eq!(d.block["next"], "b");
    }

    #[test]
    fn a_dead_dependency_blocks_and_the_next_plain_job_is_chosen() {
        let jobs = [
            rec(r#"{"id":"x","state":"held","submitted":1,"needs_ok":false,"after":["d"]}"#),
            rec(r#"{"id":"d","state":"failed","why":"fit"}"#),
            rec(r#"{"id":"h","state":"held","submitted":2,"needs_ok":false}"#),
            rec(r#"{"id":"g","state":"held","submitted":3,"needs_ok":false,"gpu":true,"on":"m"}"#), // a shared machine's GPU needs the user's OK
        ];
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 5.0, &ah(true, None), &jobs, 0.0);
        assert_eq!(d.block["next"], "h");
        assert_eq!(d.block["n_blocked"], 1);
        assert_eq!(d.block["n_needs_ok"], 1);
        assert_eq!(d.block["n_waiting"], 1); // h: not blocked, no OK needed
    }

    #[test]
    fn a_local_gpu_job_marked_auto_ok_is_chosen() {
        let jobs = [rec(r#"{"id":"g","state":"held","submitted":1,"needs_ok":false,"gpu":true}"#)];
        let mut r = IdleRunner::new(0.0);
        assert_eq!(run(&mut r, 5.0, &ah(true, None), &jobs, 0.0).block["next"], "g");
    }

    fn chained(dep_state: &str, job: &str) -> Vec<JobRecord> {
        vec![rec(&format!(r#"{{"id":"d","state":"{dep_state}","name":"prep.py","submitted":0}}"#)), rec(job)]
    }

    const GPU_AFTER: &str = r#"{"id":"g","state":"held","submitted":1,"needs_ok":false,"gpu":true,"after":["d"],"name":"train.py"}"#;

    // Expected from the user's answer: "start when its turn comes" = the predecessor is done, whatever else runs.
    #[test]
    fn a_chained_local_gpu_job_starts_at_its_predecessors_end_with_the_pc_busy() {
        let mut jobs = chained("done", GPU_AFTER);
        jobs.push(rec(r#"{"id":"u","state":"running","name":"other.py","submitted":0}"#));
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 5.0, &ah(true, None), &jobs, 90.0);
        assert_eq!(d.start, Some(("g".to_string(), false)));
        assert_eq!(d.block["next"], "g");
        assert_eq!(d.block["reason"], "Starting train: the run it waits for is done.");
        assert_eq!(d.block["starts_at"], Value::Null);
    }

    #[test]
    fn a_chained_local_gpu_job_does_not_start_before_its_predecessor_ends_or_with_the_switch_off() {
        let mut r = IdleRunner::new(0.0);
        assert!(run(&mut r, 5.0, &ah(true, None), &chained("running", GPU_AFTER), 90.0).start.is_none());
        assert!(run(&mut r, 6.0, &ah(false, None), &chained("done", GPU_AFTER), 90.0).start.is_none());
    }

    #[test]
    fn unchained_non_gpu_and_shared_jobs_still_wait_for_the_idle_hour_or_the_ok() {
        for job in [
            r#"{"id":"g","state":"held","submitted":1,"needs_ok":false,"gpu":true}"#,
            r#"{"id":"g","state":"held","submitted":1,"needs_ok":false,"after":["d"]}"#,
            r#"{"id":"g","state":"held","submitted":1,"needs_ok":false,"gpu":true,"after":["d"],"on":"m"}"#,
            r#"{"id":"g","state":"held","submitted":1,"needs_ok":true,"gpu":true,"after":["d"]}"#,
        ] {
            let mut r = IdleRunner::new(0.0);
            assert!(run(&mut r, 5.0, &ah(true, None), &chained("done", job), 90.0).start.is_none(), "{job}");
        }
    }

    #[test]
    fn a_chained_gpu_job_whose_predecessor_failed_or_was_stopped_is_blocked() {
        for dep in ["failed", "stopped"] {
            let mut r = IdleRunner::new(0.0);
            let d = run(&mut r, 5.0, &ah(true, None), &chained(dep, GPU_AFTER), 0.0);
            assert!(d.start.is_none(), "{dep}");
            assert_eq!(d.block["n_blocked"], 1, "{dep}");
        }
    }

    // Its load is a real run's, not the idle runner's: an unchained held job does not count that time as idle.
    #[test]
    fn a_running_chained_gpu_job_counts_as_the_pc_being_busy() {
        let jobs = [
            rec(r#"{"id":"g","state":"running","submitted":1,"gpu":true,"after":["d"],"auto_started":true}"#),
            rec(r#"{"id":"h","state":"held","submitted":2,"needs_ok":false}"#),
        ];
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 5.0, &ah(true, None), &jobs, 0.0);
        assert_eq!(d.block["idle_since"], Value::Null);
        assert!(d.start.is_none());
    }

    #[test]
    fn a_running_auto_job_holds_the_cpu_lane() {
        let jobs = [rec(r#"{"id":"m","state":"running","auto_started":true,"name":"mine.py","submitted":0}"#), rec(r#"{"id":"h","state":"held","submitted":2,"needs_ok":false}"#)];
        let mut r = IdleRunner::new(0.0);
        let d = run(&mut r, 5.0, &ah(true, None), &jobs, 0.0);
        assert_eq!(d.block["next"], Value::Null); // the one lane for jobs without a GPU is taken
        assert_eq!(d.block["reason"], "Running mine, started because the PC was idle. The next held job waits until it ends.");
        assert!(d.start.is_none());
    }
}
