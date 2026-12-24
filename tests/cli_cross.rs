//! The command line against Python's `job.py` on one scratch state folder: what one writes the other lists, row for row.
//!
//! Ignored by default because it needs Python's `job.py`: run with
//! `JOB_PY=<path to job.py> cargo test --test cli_cross -- --ignored`.
//! Only held jobs are made through Python's `run --hold` (no unit is started by Python), so no live unit is touched.

use std::path::PathBuf;
use std::process::Command;

fn job_py() -> String {
    std::env::var("JOB_PY").expect("set JOB_PY to the path of Python's job.py")
}

struct Fx {
    state: PathBuf,
    work: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli_cross").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (state, work) = (dir.join("state"), dir.join("work"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        Fx { state, work }
    }

    fn env(&self, c: &mut Command) {
        for (k, _) in std::env::vars() {
            if k.starts_with("JOB_") || k.starts_with("JOBS_") || k == "CLAUDE_CODE_SESSION_ID" {
                c.env_remove(k);
            }
        }
        c.current_dir(&self.work)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", &self.state)
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "cross")
            .env("TZ", "UTC")
            .env("JOB_PORT", "9") // nothing listens there: `auto-held status` must not reach the live dashboard
            .env("PYTHONWARNINGS", "ignore");
    }

    fn rust(&self, args: &[&str]) -> (i32, String, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_job"));
        c.args(args);
        self.env(&mut c);
        out(c)
    }

    fn python(&self, args: &[&str]) -> (i32, String, String) {
        let mut c = Command::new("python3");
        c.arg(job_py()).args(args);
        self.env(&mut c);
        out(c)
    }
}

fn out(mut c: Command) -> (i32, String, String) {
    let o = c.output().expect("run");
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

const HOLD: [&str; 11] = ["run", "--hold", "--why", "cross read", "--eta", "1m", "--mem", "1G", "--out", "o.txt", "--disk"];

fn hold(fx: &Fx, who: &str, extra: &[&str], cmd: &[&str]) -> String {
    let mut a: Vec<&str> = HOLD.to_vec();
    a.push("1G");
    if who == "rust" {
        a.extend_from_slice(&["--step", "none"]); // Python's `job run` has no --step
    }
    a.extend_from_slice(extra);
    a.push("--");
    a.extend_from_slice(cmd);
    let (code, so, se) = if who == "rust" { fx.rust(&a) } else { fx.python(&a) };
    assert_eq!(code, 0, "{who} {a:?}: {so}{se}");
    so.split_whitespace().next().unwrap().to_string()
}

fn rows(s: &str) -> serde_json::Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("not JSON ({e}): {s}"))
}

/// Rows of the Rust `ls --json` without `step`, which Python's rows do not have.
fn without_step(mut v: serde_json::Value) -> serde_json::Value {
    for row in v.as_array_mut().expect("rows") {
        row.as_object_mut().expect("a row").remove("step");
    }
    v
}

#[test]
#[ignore = "needs JOB_PY"]
fn both_list_the_same_rows_of_records_each_wrote() {
    let fx = Fx::new("rows");
    let a = hold(&fx, "rust", &[], &["echo", "from rust"]);
    let b = hold(&fx, "python", &["--after", &a], &["echo", "from python"]);
    let c = hold(&fx, "rust", &["--after", &b, "--gpu"], &["echo", "gpu one"]);
    assert_eq!(fx.rust(&["repoint", &c, "--after", &a]).0, 0);
    assert_eq!(fx.python(&["hold-ok", &b]).0, 0);
    assert_eq!(fx.rust(&["needs-ok", &b]).0, 0);
    let again = fx.python(&["again", &a]).1;
    let d = again.split_whitespace().next().unwrap().to_string();
    assert_eq!(fx.rust(&["stop", &d]).1, format!("{d} cancelled\n"));
    let (rj, pj) = (fx.rust(&["ls", "--json"]).1, fx.python(&["ls", "--json"]).1);
    let (r, p) = (without_step(rows(&rj)), rows(&pj));
    assert_eq!(r.as_array().unwrap().len(), 4, "{rj}");
    assert_eq!(r, p, "ls --json differs\nrust: {rj}\npython: {pj}");
    // the text rows of the filtered listing too
    let (rt, pt) = (fx.rust(&["ls", "--by", "cross"]).1, fx.python(&["ls", "--by", "cross"]).1);
    assert_eq!(rt, pt);
    // `show` prints the record the same way (json.dumps, indent 1)
    for id in [&a, &b, &c, &d] {
        let (rs, ps) = (fx.rust(&["show", id]).1, fx.python(&["show", id]).1);
        assert_eq!(rs, ps, "show {id}");
    }
}

#[test]
#[ignore = "needs JOB_PY"]
fn a_job_run_by_rust_in_a_real_unit_is_listed_by_python() {
    let fx = Fx::new("unit");
    let (code, so, se) = fx.rust(&["run", "--wait", "--why", "cross read", "--step", "none", "--eta", "1m", "--mem", "1G", "--", "echo", "hi"]);
    assert_eq!(code, 0, "{so}{se}");
    let id = so.split_whitespace().next().unwrap().to_string();
    let (rj, pj) = (fx.rust(&["ls", "--json"]).1, fx.python(&["ls", "--json"]).1);
    assert_eq!(without_step(rows(&rj)), rows(&pj), "rust: {rj}\npython: {pj}");
    assert_eq!(rows(&pj)[0]["state"], "done");
    assert_eq!(fx.python(&["show", &id]).1, fx.rust(&["show", &id]).1);
    // Python's `wait` on the Rust-written record answers as Rust's does
    assert_eq!(fx.python(&["wait", &id]).1, fx.rust(&["wait", &id]).1);
}

#[test]
#[ignore = "needs JOB_PY"]
fn the_idle_start_switch_is_one_file_for_both() {
    let fx = Fx::new("switch");
    assert_eq!(fx.rust(&["auto-held"]).1, fx.python(&["auto-held"]).1); // off, never set; both ask the dashboard (nothing listens)
    let set = fx.rust(&["auto-held", "on"]).1; // Rust sets, Python reads
    let on = fx.python(&["auto-held", "status"]).1;
    assert_eq!(on, format!("{set}(the dashboard is not answering, so no idle clock to show)\n"));
    assert!(on.starts_with("run held jobs when the PC is idle for an hour: on (set by cross, "), "{on}");
    assert!(on.ends_with("(the dashboard is not answering, so no idle clock to show)\n"), "{on}");
    let set = fx.python(&["auto-held", "off"]).1; // Python sets, Rust reads
    assert_eq!(fx.rust(&["auto-held"]).1, format!("{set}(the dashboard is not answering, so no idle clock to show)\n"));
}
