//! One session's queued many-thread jobs: every expected core count is CPU time divided by wall time, worked out beside it.
//! The machine of these tests has 22 job threads, so half is 11 cores.

use super::fake::Fake;
use super::memcheck;
use super::owncpu::*;
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::testutil::scratch;
use serde_json::{json, Value};

const NOW: f64 = 1_000_000.0;
const HALF: Cores = Cores(11.0);

struct Fx {
    st: State,
    be: Fake,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let st = State::new(scratch(name));
        st.ensure_dirs().unwrap();
        Fx { st, be: Fake::new() }
    }

    fn put(&self, id: &str, extra: Value) {
        let mut v = json!({"id": id, "name": id, "cmd": "x", "cwd": "/w", "session": "s", "queue": true, "threads": 20, "state": "starting", "submitted": 1.0});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        let mut r = JobRecord::from_value(v).unwrap();
        self.st.write_job(&self.st.lock_db().unwrap(), &mut r).unwrap();
    }

    /// A job of the session whose command started `ago` seconds before [`NOW`].
    fn running(&self, id: &str, ago: f64, threads: u32) {
        self.put(id, json!({"state": "running", "started": NOW - ago, "threads": threads, "queue": false}));
        self.cpu(id, 0);
    }

    /// The CPU time the job has used so far, in seconds.
    fn cpu(&self, id: &str, seconds: u64) {
        self.be.cg_cpu.lock().unwrap().insert(id.to_string(), seconds * 1_000_000);
    }

    fn rec(&self, id: &str) -> JobRecord {
        self.st.read_job(id).unwrap()
    }

    fn set(&self, id: &str, key: &str, v: Value) {
        let mut r = self.rec(id);
        r.set(key, v);
        self.st.write_job(&self.st.lock_db().unwrap(), &mut r).unwrap();
    }

    /// One look at `now`: None when `id` has its turn, else its waiting reason.
    fn look(&self, id: &str, at: f64, seen: &mut Readings) -> Option<String> {
        let rule = Rule { half: HALF, window: WINDOW };
        let go = look(&self.st, &self.be, id, rule, at, seen).unwrap();
        let why = self.rec(id).str(WAIT_KEY).map(str::to_string);
        assert_eq!(go, why.is_none(), "a reason exactly while it waits: {why:?}");
        why
    }

    fn once(&self, id: &str) -> Option<String> {
        self.look(id, NOW, &mut Readings::default())
    }
}

#[test]
fn half_of_22_job_threads_is_11_cores() {
    assert_eq!(half_of(22), Cores(11.0));
}

#[test]
fn only_a_queued_job_of_more_than_10_threads_on_this_machine_is_held_to_it() {
    let asks = |extra: Value| {
        let mut v = json!({"id": "a", "state": "starting", "session": "s", "queue": true, "threads": 20});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        applies(&JobRecord::from_value(v).unwrap())
    };
    assert!(asks(json!({})));
    assert!(asks(json!({"threads": 11})));
    assert!(!asks(json!({"threads": 10})));
    assert!(!asks(json!({"threads": 4})));
    assert!(!asks(json!({"queue": false})));
    assert!(!asks(json!({"on": "gpubox"})));
    assert!(!asks(json!({"session": null})));
}

#[test]
fn five_queued_20_thread_jobs_of_one_session_start_one_at_a_time() {
    let f = Fx::new("owncpu_five");
    let ids = ["j1", "j2", "j3", "j4", "j5"];
    for (i, id) in ids.iter().enumerate() {
        f.put(id, json!({"submitted": i as f64 + 1.0}));
    }
    assert_eq!(f.once("j1"), None);
    for id in &ids[1..] {
        assert_eq!(f.once(id).as_deref(), Some("your job j1 goes first and takes 20 cores"), "{id}");
    }
    f.set("j1", "state", json!("running"));
    f.set("j1", "started", json!(NOW - 10.0));
    for id in &ids[1..] {
        assert_eq!(f.once(id).as_deref(), Some("your job j1 is using 20 cores"), "{id}");
    }
    f.set("j1", "state", json!("done"));
    // the later ones wait for the one ahead of them in line, also when they look first
    assert_eq!(f.once("j3").as_deref(), Some("your job j2 came first and waits too"));
    assert_eq!(f.once("j2"), None);
    assert_eq!(f.once("j3").as_deref(), Some("your job j2 goes first and takes 20 cores"));
}

#[test]
fn another_sessions_job_starts_at_once() {
    let f = Fx::new("owncpu_other");
    f.running("r", 10.0, 20);
    f.put("theirs", json!({"session": "t"}));
    f.put("mine", json!({}));
    assert_eq!(f.once("theirs"), None);
    assert!(f.once("mine").is_some());
}

#[test]
fn an_older_running_job_counts_at_its_mean_over_the_last_60_s() {
    // 3 cores: 180 CPU seconds in 60 s; 20 cores: 1200
    for (name, used, waits) in [("owncpu_idle", 180, None), ("owncpu_busy", 1200, Some("your job r is using 20 cores"))] {
        let f = Fx::new(name);
        f.running("r", 1000.0, 20);
        f.put("me", json!({}));
        let mut seen = Readings::default();
        assert_eq!(f.look("me", NOW, &mut seen).as_deref(), Some("measuring the cores your job r uses"));
        f.cpu("r", used);
        assert_eq!(f.look("me", NOW + 60.0, &mut seen).as_deref(), waits, "{name}");
    }
}

#[test]
fn a_job_that_stops_working_no_longer_holds_the_next() {
    let f = Fx::new("owncpu_stops");
    f.running("r", 1000.0, 20);
    f.put("me", json!({}));
    let mut seen = Readings::default();
    f.look("me", NOW, &mut seen);
    f.cpu("r", 1200);
    assert!(f.look("me", NOW + 60.0, &mut seen).is_some());
    // 60 more CPU seconds in the next 60 s: 1 core, not the 10.5 of the 120 s since the first reading
    f.cpu("r", 1260);
    assert_eq!(f.look("me", NOW + 120.0, &mut seen), None);
}

#[test]
fn the_cores_add_up_and_the_biggest_user_is_named() {
    let f = Fx::new("owncpu_sum");
    f.running("small", 1000.0, 20);
    f.running("big", 1000.0, 20);
    f.put("me", json!({}));
    let mut seen = Readings::default();
    f.look("me", NOW, &mut seen);
    f.cpu("small", 300); // 5 cores
    f.cpu("big", 480); // 8 cores; 13 in all, over 11
    assert_eq!(f.look("me", NOW + 60.0, &mut seen).as_deref(), Some("your job big is using 8 cores"));
}

#[test]
fn a_job_under_2_minutes_old_counts_at_its_granted_threads() {
    let f = Fx::new("owncpu_young");
    // it has used no CPU at all
    f.running("r", 119.0, 12);
    f.put("me", json!({}));
    assert_eq!(f.once("me").as_deref(), Some("your job r is using 12 cores"));
    f.set("r", "started", json!(NOW - 121.0));
    assert_eq!(f.once("me").as_deref(), Some("measuring the cores your job r uses"));
    // under half: does not hold
    f.set("r", "started", json!(NOW - 10.0));
    f.set("r", "threads", json!(10));
    assert_eq!(f.once("me"), None);
}

#[test]
fn a_paused_job_uses_no_cores() {
    let f = Fx::new("owncpu_paused");
    f.running("r", 10.0, 20);
    f.set("r", "state", json!("paused"));
    f.put("me", json!({}));
    assert_eq!(f.once("me"), None);
}

#[test]
fn the_wait_reserves_no_memory_and_is_no_head_of_the_memory_line() {
    let f = Fx::new("owncpu_mem");
    f.running("r", 10.0, 20);
    f.put("me", json!({"mem_limit": "8G"}));
    assert!(f.once("me").is_some());
    let r = f.rec("me");
    assert_eq!(r.state(), "waiting");
    for k in ["mem_wait", "mem_admitted", "mem_claim", TURN_KEY] {
        assert!(!r.contains(k), "{k}: {}", r.to_text());
    }
    assert_eq!(memcheck::kept(std::slice::from_ref(&r), "", NOW, &|_| None).young.0, 0);
    let later = JobRecord::from_value(json!({"id": "other", "state": "starting", "submitted": 9.0})).unwrap();
    assert!(memcheck::waiters_ahead(&later, std::slice::from_ref(&r)).is_empty());
}
