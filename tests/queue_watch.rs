//! `job watch`: the verdict of the queue watch on hand-written records, printed and nothing written.

mod common;

use serde_json::json;

#[test]
fn job_watch_prints_the_four_conditions_and_writes_nothing() {
    let dir = common::tmp(format!("queue-watch/{}", std::process::id()));
    let state = dir.join("state");
    std::fs::create_dir_all(state.join("jobs")).unwrap();
    std::fs::write(dir.join("config.toml"), "mem_cap = \"12G\"\n").unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let put = |id: &str, mut v: serde_json::Value| {
        v["id"] = json!(id);
        v["name"] = json!("n");
        std::fs::write(state.join("jobs").join(format!("{id}.json")), v.to_string()).unwrap();
    };
    put("0102-000000-0001", json!({"state": "running", "eta": "10m", "submitted": now - 7200.0, "started": now - 7200.0, "session": "s-own", "threads": 20, "held_peak": 8589934592u64}));
    for i in 2..5 {
        put(&format!("0102-000000-000{i}"), json!({"state": "waiting", "eta": "5m", "submitted": now - 3600.0, "mem_wait": "held by running 0102-000000-0001"}));
    }
    let o = common::job(&dir).arg("watch").env("JOBS_STATE", &state).env("JOBRS_TEST_UNITS", "1").env("JOB_QUEUE_WATCH_TELL", "Coordinator").output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{out}{}", String::from_utf8_lossy(&o.stderr));
    for line in ["queue stalled: yes", "blocking overrun: yes", "idle machine with waiters: no", "slot held long: no", "to Coordinator: Queue stalled: 3 local jobs wait", "to session s-own: Your job n (0102-000000-0001)"] {
        assert!(out.contains(line), "{line} is not in:\n{out}");
    }
    assert!(!state.join("queue_watch_events.jsonl").exists() && !state.join("tell").exists());
}
