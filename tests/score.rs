//! `job run --score` through the command line on the `Posix` back-end: the command's `JOB_SCORE` and each way of starting a run.

mod common;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Fx {
    dir: PathBuf,
    work: PathBuf,
    ids: Vec<String>,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())).join("score").join(format!("{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("code/proj/plan")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        Fx { work: dir.join("code/proj"), dir, ids: vec![] }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job(&self.dir);
        c.args(args)
            .current_dir(&self.work)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_PROJECT_ROOTS", self.dir.join("code"))
            .env("JOB_BACKEND", "posix")
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "score-test")
            .env("TZ", "UTC");
        c
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    fn args<'a>(extra: &[&'a str], cmd: &[&'a str]) -> Vec<&'a str> {
        let mut a = vec!["run", "--why", "score test", "--step", "none", "--eta", "1m", "--mem", "100M"];
        a.extend_from_slice(extra);
        a.push("--");
        a.extend_from_slice(cmd);
        a
    }

    fn keep(&mut self, o: &Output) -> String {
        let id = text(&o.stdout).split_whitespace().next().unwrap_or("").to_string();
        if id.len() == 16 {
            self.ids.push(id.clone());
        }
        id
    }

    fn run(&mut self, extra: &[&str], cmd: &[&str]) -> (Output, String) {
        let o = self.job(&Self::args(extra, cmd));
        let id = self.keep(&o);
        (o, id)
    }

    /// A `--wait` run that must succeed; returns its id.
    fn done(&mut self, extra: &[&str], cmd: &[&str]) -> String {
        let mut a = vec!["--wait"];
        a.extend_from_slice(extra);
        let (o, id) = self.run(&a, cmd);
        assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
        id
    }

    fn show(&self, id: &str) -> Value {
        let o = self.job(&["show", id]);
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("job show {id}: {e}: {}{}", text(&o.stdout), text(&o.stderr)))
    }

    fn logs(&self, id: &str) -> String {
        text(&self.job(&["logs", id]).stdout)
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        for id in &self.ids {
            let _ = self.cmd(&["stop", "--force", id]).output();
        }
    }
}

const SAY: [&str; 3] = ["sh", "-c", "echo score=${JOB_SCORE-unset}"];

#[test]
fn only_a_score_run_gets_job_score() {
    let mut fx = Fx::new("env");
    let s = fx.done(&["--score"], &SAY);
    assert_eq!(fx.show(&s)["score"], Value::Bool(true));
    assert!(fx.logs(&s).contains("\nscore=1\n"), "{}", fx.logs(&s));
    // a plain run does not inherit the variable from whoever submits it
    let a = Fx::args(&["--wait"], &SAY);
    let o = fx.cmd(&a).env("JOB_SCORE", "1").output().unwrap();
    let p = fx.keep(&o);
    assert!(fx.logs(&p).contains("\nscore=unset\n"), "{}", fx.logs(&p));
}

#[test]
fn a_held_score_run_and_its_rerun_keep_the_mark() {
    let mut fx = Fx::new("held");
    let (o, held) = fx.run(&["--hold", "--score"], &SAY);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = fx.job(&["stop", &held]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = fx.job(&["again", &held]);
    let again = fx.keep(&o);
    assert_eq!(again.len(), 16, "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(fx.show(&again)["score"], Value::Bool(true));
    let o = fx.job(&["start", &again]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let o = fx.job(&["wait", &again]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(fx.logs(&again).contains("\nscore=1\n"), "{}", fx.logs(&again));
}

#[test]
fn a_chained_score_run_keeps_the_mark() {
    let mut fx = Fx::new("after");
    let (o, first) = fx.run(&[], &["sleep", "1"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let id = fx.done(&["--after", &first, "--score"], &SAY);
    assert!(fx.logs(&id).contains("\nscore=1\n"), "{}", fx.logs(&id));
}
