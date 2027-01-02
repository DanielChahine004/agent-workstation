//! `job wait` and a job that is probably stuck: `--through-stall` only after the job was reported, and one report when a job
//! passes twice its `--eta`. The records are written by hand under another unit prefix, so no test needs a unit: `job wait`
//! leaves such a record as it is, and the test ends the job by rewriting it.
#![cfg(unix)]

mod common;
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const A: &str = "0102-030405-000a";
const B: &str = "0102-030405-000b";
const C: &str = "0102-030405-000c";
/// How long a wait that has nothing to report is watched before it counts as still waiting (`job wait` looks each second).
const STILL_WAITING: Duration = Duration::from_millis(3500);
/// A wait that must return and does not fails the test after this.
const DEADLINE: Duration = Duration::from_secs(30);

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

struct Fx {
    dir: common::Tmp,
}

struct Waiting(Child);

impl Drop for Waiting {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Waiting {
    fn still_waiting(&mut self) -> bool {
        let end = Instant::now() + STILL_WAITING;
        while Instant::now() < end {
            if self.0.try_wait().unwrap().is_some() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }

    /// (exit code, stdout, stderr) of a wait that has to end.
    fn end(mut self) -> (Option<i32>, String, String) {
        let end = Instant::now() + DEADLINE;
        let status = loop {
            if let Some(s) = self.0.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < end, "`job wait` did not return within {DEADLINE:?}");
            std::thread::sleep(Duration::from_millis(100));
        };
        let (mut out, mut err) = (String::new(), String::new());
        self.0.stdout.take().unwrap().read_to_string(&mut out).unwrap();
        self.0.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        (status.code(), out, err)
    }
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = common::tmp(format!("wait_stall/{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
        Fx { dir }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join("state/jobs").join(format!("{id}.json"))
    }

    /// A job that has run for `ran` seconds, with a log of PROGRESS lines; `extra` adds or replaces keys.
    fn running(&self, id: &str, ran: f64, extra: Value) {
        let log = self.dir.join(format!("{id}.log"));
        std::fs::write(&log, "PROGRESS 1/10 fit\n").unwrap();
        let mut r = json!({"id": id, "name": id, "state": "running", "unit_prefix": "other-", "cmd": "fit", "submitted": now() - ran, "started": now() - ran, "log": log.to_str().unwrap()});
        r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.put(id, &r);
    }

    /// Written whole: a `job wait` may be reading the record.
    fn put(&self, id: &str, r: &Value) {
        let tmp = self.path(id).with_extension("tmp");
        std::fs::write(&tmp, r.to_string()).unwrap();
        std::fs::rename(tmp, self.path(id)).unwrap();
    }

    fn record(&self, id: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.path(id)).unwrap()).unwrap()
    }

    fn done(&self, id: &str) {
        let mut r = self.record(id);
        r["state"] = json!("done");
        r["exit"] = json!(0);
        self.put(id, &r);
    }

    fn wait(&self, args: &[&str]) -> Waiting {
        let mut c: Command = common::job(&self.dir);
        c.arg("wait").args(args).env("HOME", self.dir.as_os_str()).env("JOBS_STATE", self.dir.join("state")).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        Waiting(c.spawn().expect("run job"))
    }
}

/// The mark the dashboard server leaves on a job that has been quiet past its `--eta`: set after the log's last write.
fn quiet() -> Value {
    json!({"eta": "1h", "stalled": now() + 5.0})
}

#[test]
fn through_stall_on_a_job_never_reported_is_refused() {
    let fx = Fx::new("fresh");
    fx.running(A, 30.0, json!({"eta": "15m"}));
    let (code, out, err) = fx.wait(&["--through-stall", A]).end();
    let want = format!(
        "job wait: --through-stall refused for {A}: no `job wait` has yet returned 97 (maybe stuck) for it, so there is nothing to wait through. Read the log (job logs {A}), then repeat the command without --through-stall.\n"
    );
    assert_eq!((code, out.as_str(), err), (Some(1), "", want));
}

#[test]
fn through_stall_with_several_ids_names_each_job_never_reported() {
    let fx = Fx::new("several");
    fx.running(A, 30.0, json!({"eta": "1h", "stall_reported_at": now()}));
    fx.running(B, 30.0, json!({"eta": "1h"}));
    fx.running(C, 30.0, json!({}));
    let (code, _, err) = fx.wait(&["--through-stall", A, B, C]).end();
    let want = format!(
        "job wait: --through-stall refused for {B}, {C}: no `job wait` has yet returned 97 (maybe stuck) for them, so there is nothing to wait through. Read the logs (job logs {B}; job logs {C}), then repeat the command without --through-stall.\n"
    );
    assert_eq!((code, err), (Some(1), want));
}

#[test]
fn through_stall_on_an_ended_job_reports_its_end() {
    let fx = Fx::new("ended");
    fx.running(A, 30.0, json!({}));
    fx.done(A);
    let (code, out, _) = fx.wait(&["--through-stall", A]).end();
    assert_eq!((code, out), (Some(0), format!("{A} done exit=0\n")));
}

#[test]
fn a_reported_stall_is_recorded_and_then_waited_through() {
    let fx = Fx::new("reported");
    fx.running(A, 30.0, quiet());
    let before = now();
    let (code, out, _) = fx.wait(&[A]).end();
    assert_eq!(code, Some(97), "{out}");
    assert!(out.contains("May be stuck") && out.contains(&format!("job wait {A} --through-stall")), "{out}");
    let at = fx.record(A)["stall_reported_at"].as_f64().expect("the report is on the record");
    assert!(at >= before && at <= now(), "{at}");
    let mut w = fx.wait(&["--through-stall", A]);
    assert!(w.still_waiting());
    fx.done(A);
    assert_eq!(w.end().0, Some(0));
}

#[test]
fn a_stall_among_several_offers_the_flag_only_for_reported_jobs() {
    let fx = Fx::new("hint");
    fx.running(A, 30.0, quiet());
    fx.running(B, 30.0, json!({"eta": "1h"}));
    let (code, out, _) = fx.wait(&[A, B]).end();
    assert_eq!(code, Some(97), "{out}");
    assert!(out.contains(&format!("Keep waiting: job wait {A} --through-stall, and for the jobs not yet reported: job wait {B} (exit 97)")), "{out}");
    assert!(fx.record(B).get("stall_reported_at").is_none(), "only the job reported is marked");
}

#[test]
fn twice_the_eta_is_reported_once_though_progress_flows() {
    let fx = Fx::new("overrun");
    fx.running(A, 200.0, json!({"eta": "1m"}));
    let (code, out, _) = fx.wait(&[A]).end();
    assert_eq!(code, Some(97), "{out}");
    // 200 s run, plus what the test takes
    assert!(out.starts_with(&format!("{A} still running, past twice its --eta: 1m, ran 3m2")), "{out}");
    assert!(out.ends_with(&format!("Not stopped. Check: job logs {A}. Keep waiting: job wait {A} (exit 97)\n")), "{out}");
    assert!(fx.record(A)["overrun_reported_at"].is_f64());
    let mut plain = fx.wait(&[A]);
    let mut through = fx.wait(&["--through-stall", A]);
    assert!(plain.still_waiting() && through.still_waiting());
    fx.done(A);
    assert_eq!((plain.end().0, through.end().0), (Some(0), Some(0)));
}

#[test]
fn twice_the_eta_is_reported_through_stall_if_never_told() {
    let fx = Fx::new("overrun-through");
    fx.running(A, 200.0, json!({"eta": "1m", "stall_reported_at": now() - 100.0}));
    let (code, out, _) = fx.wait(&["--through-stall", "--fail-fast", A]).end();
    assert_eq!(code, Some(97), "{out}");
    assert!(out.contains("past twice its --eta: 1m, ran 3m2"), "{out}");
}

#[test]
fn a_quiet_job_past_twice_its_eta_is_reported_once_for_both() {
    let fx = Fx::new("both");
    let mut both = quiet();
    both["eta"] = json!("1m");
    fx.running(A, 200.0, both);
    let (code, out, _) = fx.wait(&[A]).end();
    assert_eq!(code, Some(97), "{out}");
    assert!(out.contains("May be stuck") && out.contains("past twice its --eta: 1m, ran 3m2"), "{out}");
    let r = fx.record(A);
    assert!(r["stall_reported_at"].is_f64() && r["overrun_reported_at"].is_f64(), "{r}");
    let mut w = fx.wait(&["--through-stall", A]);
    assert!(w.still_waiting());
    fx.done(A);
    assert_eq!(w.end().0, Some(0));
}

#[test]
fn no_eta_and_paused_time_make_no_overrun() {
    let fx = Fx::new("noeta");
    fx.running(A, 100_000.0, json!({}));
    // 200 s since the start, 100 s of them paused: 100 s run, under twice 1m
    fx.running(B, 200.0, json!({"eta": "1m", "paused_sec": 100.0}));
    let mut w = fx.wait(&[A, B]);
    assert!(w.still_waiting());
    fx.done(A);
    fx.done(B);
    assert_eq!(w.end().0, Some(0));
}

/// A job not started yet: submitted `waited` seconds ago, showing `reason` as its wait for memory.
fn waiting(fx: &Fx, id: &str, waited: f64, reason: &str, extra: Value) {
    let mut r = json!({"id": id, "name": id, "state": "waiting", "unit_prefix": "other-", "cmd": "fit", "submitted": now() - waited, "mem_wait": reason});
    r.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    fx.put(id, &r);
}

const NO_MEM: &str = "too little memory: this job needs 4.0 GB";

#[test]
fn a_long_wait_to_start_is_reported_once_with_its_reason_and_ways_out() {
    let fx = Fx::new("longwait");
    // 2 h 04 min and what the test takes, under a minute
    waiting(&fx, A, 7440.0, NO_MEM, json!({"eta": "10m"}));
    let (code, out, _) = fx.wait(&[A]).end();
    let want = format!(
        "{A} still waiting after 2h04m, not started. Reason: waiting [Waiting for memory: {NO_MEM}]. Ways out: wait on with `job wait {A} --through-stall`; or, if the job can run on a cluster machine, stop it (job stop {A}) and submit it again with job run --on MACHINE. (exit 97)\n"
    );
    assert_eq!((code, out), (Some(97), want));
    assert!(fx.record(A)["long_wait_reported_at"].is_f64());
    let mut plain = fx.wait(&[A]);
    let mut through = fx.wait(&["--through-stall", A]);
    assert!(plain.still_waiting() && through.still_waiting());
    fx.done(A);
    assert_eq!((plain.end().0, through.end().0), (Some(0), Some(0)));
}

#[test]
fn a_wait_with_no_estimate_is_reported_after_fifteen_minutes_whatever_the_eta() {
    let fx = Fx::new("noestimate");
    let unknown = "too little memory; start cannot be estimated: b has no eta";
    // under its eta of 1h, and the start can be estimated: not told
    waiting(&fx, A, 1200.0, NO_MEM, json!({"eta": "1h"}));
    // no estimate, but under 15 min: not told
    waiting(&fx, B, 800.0, unknown, json!({"eta": "1h"}));
    let mut w = fx.wait(&[A, B]);
    assert!(w.still_waiting());
    waiting(&fx, C, 1200.0, unknown, json!({"eta": "1h"}));
    let (code, out, _) = fx.wait(&[C]).end();
    assert_eq!(code, Some(97), "{out}");
    assert!(out.starts_with(&format!("{C} still waiting after 20m0")) && out.contains(unknown), "{out}");
}

#[test]
fn a_job_with_no_eta_is_told_after_fifteen_minutes_and_a_cluster_job_is_offered_no_machine() {
    let fx = Fx::new("onwait");
    waiting(&fx, A, 1000.0, NO_MEM, json!({"on": "m1"}));
    let (code, out, _) = fx.wait(&[A]).end();
    assert_eq!(code, Some(97), "{out}");
    assert!(out.contains("still waiting after 16m4") && !out.contains("--on MACHINE"), "{out}");
}

#[test]
fn a_reported_long_wait_does_not_hide_the_first_stall() {
    let fx = Fx::new("wait-then-stall");
    let mut r = quiet();
    r["long_wait_reported_at"] = json!(now() - 100.0);
    fx.running(A, 30.0, r);
    let (code, out, _) = fx.wait(&["--through-stall", A]).end();
    assert_eq!(code, Some(97), "{out}");
    assert!(out.contains("May be stuck"), "{out}");
}

/// A job waiting by design behind job `dep`, submitted `waited` seconds ago.
fn behind(fx: &Fx, id: &str, waited: f64, dep: &str) {
    waiting(fx, id, waited, "", json!({"eta": "10m", "after": [dep], "after_wait": format!("waits for {dep}")}));
}

#[test]
fn a_job_behind_a_live_after_job_is_not_reported() {
    let fx = Fx::new("livedep");
    fx.running(B, 30.0, json!({"eta": "1h"}));
    waiting(&fx, C, 30.0, NO_MEM, json!({}));
    behind(&fx, A, 7440.0, B);
    let mut running = fx.wait(&[A]);
    assert!(running.still_waiting(), "the job it waits for is running");
    // the same behind a job that still waits itself
    behind(&fx, A, 7440.0, C);
    assert!(running.still_waiting(), "the job it waits for is waiting");
}

#[test]
fn the_long_wait_clock_starts_when_the_after_job_ends() {
    let fx = Fx::new("enddep");
    let ended = |ago: f64| json!({"state": "done", "exit": 0, "ended": now() - ago});
    fx.running(B, 8000.0, ended(100.0));
    behind(&fx, A, 7440.0, B);
    let mut w = fx.wait(&[A]);
    assert!(w.still_waiting(), "the dependency ended 100 s ago");
    fx.running(B, 8000.0, ended(1000.0));
    let (code, out, _) = w.end();
    assert_eq!(code, Some(97), "{out}");
    // 1000 s since the dependency ended, and what the test takes: not the 2 h since the submit
    assert!(out.starts_with(&format!("{A} still waiting after 16m")), "{out}");
}
