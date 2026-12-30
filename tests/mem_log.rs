//! `job mem-log` on a real refusal: `job run` of a size over the jobs cap writes one line, with no command in it.

mod common;

use serde_json::{json, Value};

#[test]
fn a_refused_job_run_is_one_line_that_mem_log_prints() {
    let dir = common::tmp(format!("mem_log/refused-{}", std::process::id()));
    let (state, work) = (dir.join("state"), dir.join("work"));
    for d in [&state, &work] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(dir.join("config.toml"), "mem_cap = \"12G\"\n").unwrap();
    let job = |args: &[&str]| {
        let mut c = common::job(&dir);
        c.args(args).current_dir(&work).env("JOBS_STATE", &state).env("JOBRS_TEST_UNITS", "1").env("JOB_BACKEND", "posix").env("JOB_BY", "mem-log-test").env("TZ", "UTC");
        c.output().expect("run job")
    };
    let empty = job(&["mem-log"]);
    assert!(empty.status.success() && String::from_utf8_lossy(&empty.stdout).contains("no decision or kill"), "{}", String::from_utf8_lossy(&empty.stderr));
    let o = job(&["run", "--why", "mem log test", "--step", "none", "--eta", "1m", "--mem", "999G", "--", "echo", "unlogged-word"]);
    assert!(!o.status.success(), "999G fits nowhere");
    let o = job(&["mem-log", "--days", "1", "--json"]);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.stderr)));
    let lines = v["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 1, "{v}");
    let l = &lines[0];
    assert_eq!((&l["kind"], &l["decision"], &l["via"], &l["id"]), (&json!("decision"), &json!("refused"), &json!("run"), &Value::Null), "{v}");
    assert_eq!(l["newcomer"], json!({"mem_request": 999u64 << 30, "reserve": 999u64 << 30, "reserve_source": "mem_limit", "queued": false}));
    assert_eq!(l["totals"]["cap"], json!(12u64 << 30));
    let file = std::fs::read_to_string(state.join("mem_log.jsonl")).unwrap();
    assert!(!file.contains("unlogged-word") && !file.contains("mem log test"), "{file}");
    let text = String::from_utf8_lossy(&job(&["mem-log"]).stdout).into_owned();
    assert!(text.contains("refused - by run: asks --mem 999.0 GB"), "{text}");
}
