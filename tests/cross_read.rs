//! Cross-read against the Python workstation, on a scratch state folder (never the live one).
//!
//! Ignored by default because it needs Python's `job.py`: run with
//! `JOB_PY=<path to job.py> cargo test --test cross_read -- --ignored`.

use job::core::record::JobRecord;
use job::core::state::{self, State};
use job::core::when;
use std::path::PathBuf;
use std::process::Command;

fn job_py() -> String {
    std::env::var("JOB_PY").expect("set JOB_PY to the path of Python's job.py to run the cross-read tests")
}

fn scratch(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn python(state: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("python3")
        .arg(job_py())
        .args(args)
        .env("JOBS_STATE", state)
        .output()
        .expect("run python3");
    assert!(out.status.success(), "python {args:?}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
#[ignore = "needs JOB_PY"]
fn python_reads_records_written_by_rust() {
    let dir = scratch("rs_to_py");
    let st = State::new(&dir);
    st.ensure_dirs().unwrap();
    let g = st.lock_db().unwrap();
    let rows = [("0101-000001-aaaa", 100.0, "done"), ("0101-000002-bbbb", 200.0, "failed"), ("0101-000003-cccc", 300.0, "held")];
    for (id, t, state) in rows {
        let mut r = JobRecord::parse(&format!(
            r#"{{"id":"{id}","name":"n{id}","project":"p","by":"rust","why":"cross","cmd":"echo","cwd":"/tmp","gpu":false,
                "threads":2,"nice":0,"state":"{state}","submitted":{t},"log":"/tmp/x.log","slice":"jobs-p.slice","ended":{t},
                "exit":0,"future_key":[1,null]}}"#
        ))
        .unwrap();
        st.write_job(&g, &mut r).unwrap();
    }
    drop(g);
    let text = python(&dir, &["ls", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let got: Vec<(String, String)> =
        v.as_array().unwrap().iter().map(|r| (r["id"].as_str().unwrap().into(), r["state"].as_str().unwrap().into())).collect();
    let want: Vec<(String, String)> = rows.iter().map(|(i, _, s)| (i.to_string(), s.to_string())).collect();
    assert_eq!(got, want, "python ls --json rows");
    // Python's own read of the same files: the extra key is untouched by a Python rewrite.
    let back = st.read_job("0101-000001-aaaa").unwrap();
    assert_eq!(back.get("future_key").unwrap().to_string(), "[1,null]");
}

#[test]
#[ignore = "needs JOB_PY"]
fn rust_reads_records_written_by_python() {
    let dir = scratch("py_to_rs");
    python(&dir, &["run", "--hold", "--why", "cross read", "--by", "xr", "--name", "xr1", "--eta", "5m", "--", "echo", "hi"]);
    python(&dir, &["run", "--hold", "--why", "second", "--by", "xr", "--auto-ok", "--eta", "1m", "--", "echo", "two"]);
    let st = State::new(&dir);
    let scan = state::all_jobs(&st).unwrap();
    assert_eq!(scan.bad_records, 0);
    assert_eq!(scan.jobs.len(), 2);
    let a = &scan.jobs[0];
    assert_eq!((a.state(), a.str("why"), a.str("by"), a.str("name"), a.str("eta")), ("held", Some("cross read"), Some("xr"), Some("xr1"), Some("5m")));
    assert_eq!(a.bool("needs_ok"), Some(true));
    assert_eq!(a.str("cmd"), Some("echo hi"));
    assert!(a.f64("submitted").unwrap() > 0.0);
    assert_eq!(scan.jobs[1].bool("needs_ok"), Some(false));
    // A Rust rewrite keeps every key Python wrote, and Python still lists both.
    let keys_before: Vec<String> = a.keys().cloned().collect();
    let new = st.update_job(a.id(), |r| r.set("note", "from rust")).unwrap();
    let mut keys_after: Vec<String> = new.keys().cloned().collect();
    assert_eq!(keys_after.pop().as_deref(), Some("note"));
    assert_eq!(keys_after, keys_before);
    let listed: serde_json::Value = serde_json::from_str(&python(&dir, &["ls", "--json"])).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    // The env file Python wrote is 0600 and readable here.
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(st.env_path(a.id())).unwrap().mode() & 0o777, 0o600);
    assert!(!st.read_env(a.id()).unwrap().is_empty());
}

#[test]
#[ignore = "needs JOB_PY"]
fn eta_and_since_agree_with_python() {
    let dir = scratch("parse");
    let etas = ["10m", "1h45m", "1h 45m", "40s", "1.5h", ".5h", "2D", " 3m ", "", "90", "about 10m", "0m", "0.0s", "1.h", "h", "1h x", "1.5.5h", "3d4h5m6s"];
    let sinces = ["2h", "30m", "1d", "1.5h", "2 w", "45s", "1797465600", "1797465600.5", "2026-12-17", "2026-12-17T08:00", "2026-12-17 08:00:30", "2026-12-17T08:00:00Z", "2026-12-17T08:00:00+02:00", "2026-03-29T02:30"];
    let now = 1_797_465_600.0_f64;
    let script = format!(
        "import json,sys\nsys.argv=['job']\nimport importlib.util\nsp=importlib.util.spec_from_file_location('jobmod','{}')\nm=importlib.util.module_from_spec(sp);sp.loader.exec_module(m)\n\
         print(json.dumps({{'eta':[m.eta_seconds(s) for s in {}],'since':[m.parse_since(s,{now}) for s in {}]}}))",
        job_py(),
        serde_json::to_string(&etas).unwrap(),
        serde_json::to_string(&sinces).unwrap()
    );
    let out = Command::new("python3")
        .args(["-c", &script])
        .env("JOBS_STATE", &dir)
        .env("TZ", "America/New_York")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for (i, s) in etas.iter().enumerate() {
        let want = v["eta"][i].as_f64();
        assert_eq!(when::eta_seconds(s), want, "eta {s:?}");
    }
    let tz = jiff::tz::TimeZone::get("America/New_York").unwrap();
    for (i, s) in sinces.iter().enumerate() {
        let want = v["since"][i].as_f64().unwrap();
        let got = when::parse_since(s, now, &tz).unwrap();
        assert!((got - want).abs() < 1e-6, "since {s:?}: rust {got} python {want}");
    }
}
