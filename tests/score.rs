//! `job run --score --sealed DIR` through the command line on the `Posix` back-end: the command's `JOB_SCORE`, the record, each
//! way of starting a run, and the `SEALED_STATUS.json` a run that ends `done` leaves beside each named folder.
//!
//! The fixtures live under the temp folder, never under `target/`: a folder named like these is hidden from later jobs by a
//! machine's `sealed_rule`. The names are built at run time.

mod common;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);
const STATUS: &str = "SEALED_STATUS.json";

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

    /// An empty folder of the project whose name ends like a held-out folder's.
    fn folder(&self, prefix: &str) -> String {
        let d = self.work.join(format!("{prefix}_{}", "sealed"));
        std::fs::create_dir_all(&d).unwrap();
        d.display().to_string()
    }

    /// Make the project a git repository with one commit; returns the commit.
    fn commit(&self) -> String {
        let git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&self.work).args(["-c", "user.name=t", "-c", "user.email=t@example.org"]).args(args).env_remove("GIT_DIR").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", text(&o.stderr));
            text(&o.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["rev-parse", "HEAD"])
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

    fn status_file(&self) -> Option<Value> {
        let p = self.work.join(STATUS);
        p.exists().then(|| serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap())
    }

    fn status(&self, dir: &str) -> String {
        let o = self.job(&["sealed", "status", dir]);
        assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
        text(&o.stdout)
    }

    fn records(&self) -> usize {
        match std::fs::read_dir(self.dir.join("state/jobs")) {
            Ok(r) => r.count(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => panic!("{e}"),
        }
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

fn entry(file: &Value, dir: &str) -> Value {
    let name = Path::new(dir).file_name().unwrap().to_str().unwrap();
    file.get(name).unwrap_or_else(|| panic!("no {name} in {file}")).clone()
}

#[test]
fn only_a_score_run_gets_job_score() {
    let mut fx = Fx::new("env");
    let dir = fx.folder("data");
    let s = fx.done(&["--score", "--sealed", &dir], &SAY);
    assert!(fx.logs(&s).contains("\nscore=1\n"), "{}", fx.logs(&s));
    // a plain run does not inherit the variable from whoever submits it
    let a = Fx::args(&["--wait"], &SAY);
    let o = fx.cmd(&a).env("JOB_SCORE", "1").output().unwrap();
    let p = fx.keep(&o);
    assert!(fx.logs(&p).contains("\nscore=unset\n"), "{}", fx.logs(&p));
}

#[test]
fn a_done_score_run_leaves_the_status_beside_each_named_folder() {
    let mut fx = Fx::new("status");
    let head = fx.commit();
    let (test, val) = (fx.folder("test"), fx.folder("val"));
    assert_eq!(fx.status(&test), "unopened\n");
    let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let id = fx.done(&["--score", "--sealed", &test, "--sealed", &val], &["echo", "scored"]);
    let after = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let r = fx.show(&id);
    assert_eq!((&r["score"], &r["sealed_dirs"]), (&Value::Bool(true), &Value::from(vec![test.clone(), val.clone()])));
    let file = fx.status_file().expect("a status file beside the folders");
    for dir in [&test, &val] {
        let e = entry(&file, dir);
        assert_eq!((e["state"].as_str(), e["job"].as_str(), e["commit"].as_str()), (Some("scored"), Some(id.as_str()), Some(head.as_str())), "{e}");
        let t = e["time"].as_f64().unwrap();
        assert!(t >= before && t <= after, "{t} not in {before}..{after}");
        let said = fx.status(dir);
        assert!(said.starts_with(&format!("scored by {id} at ")) && said.ends_with(&format!(", commit {}\n", &head[..7])), "{said}");
    }
}

#[test]
fn a_failed_score_run_writes_nothing() {
    let mut fx = Fx::new("fail");
    let dir = fx.folder("data");
    let (o, id) = fx.run(&["--wait", "--score", "--sealed", &dir], &["sh", "-c", "exit 3"]);
    assert_ne!(o.status.code(), Some(0));
    assert_eq!(fx.show(&id)["state"], "failed");
    assert_eq!(fx.status_file(), None);
    assert_eq!(fx.status(&dir), "unopened\n");
}

#[test]
fn a_status_file_that_cannot_be_read_fails_the_run_and_the_status_command() {
    let mut fx = Fx::new("broken");
    let dir = fx.folder("data");
    std::fs::write(fx.work.join(STATUS), "not json").unwrap();
    let (o, id) = fx.run(&["--wait", "--score", "--sealed", &dir], &["echo", "x"]);
    assert_ne!(o.status.code(), Some(0), "{}", text(&o.stdout));
    let r = fx.show(&id);
    assert_eq!(r["state"], "failed", "{r}");
    assert!(r["note"].as_str().unwrap().contains(STATUS), "{r}");
    assert_eq!(std::fs::read_to_string(fx.work.join(STATUS)).unwrap(), "not json");
    let o = fx.job(&["sealed", "status", &dir]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains(STATUS), "{}", text(&o.stderr));
}

#[test]
fn score_and_sealed_go_together_and_name_a_sealed_folder() {
    let mut fx = Fx::new("refuse");
    let dir = fx.folder("data");
    let plain = fx.work.join("plan").display().to_string();
    let missing = fx.work.join(format!("no_{}", "sealed")).display().to_string();
    for (extra, say) in [
        (&["--score"][..], "--score needs --sealed DIR"),
        (&["--sealed", &dir][..], "--sealed only goes with --score"),
        (&["--score", "--sealed", &plain][..], "must end in `sealed`"),
        (&["--score", "--sealed", &missing][..], "not a directory"),
    ] {
        let (o, _) = fx.run(extra, &["echo", "x"]);
        assert_eq!(o.status.code(), Some(1), "{extra:?}: {}", text(&o.stdout));
        assert!(text(&o.stderr).contains(say), "{extra:?}: {}", text(&o.stderr));
    }
    assert_eq!(fx.records(), 0);
    for bad in [&plain, &missing] {
        assert_eq!(fx.job(&["sealed", "status", bad]).status.code(), Some(1), "{bad}");
    }
}

#[test]
fn a_held_score_run_and_its_rerun_keep_the_mark() {
    let mut fx = Fx::new("held");
    let dir = fx.folder("data");
    let (o, held) = fx.run(&["--hold", "--score", "--sealed", &dir], &SAY);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = fx.job(&["stop", &held]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = fx.job(&["again", &held]);
    let again = fx.keep(&o);
    assert_eq!(again.len(), 16, "{}{}", text(&o.stdout), text(&o.stderr));
    let r = fx.show(&again);
    assert_eq!((&r["score"], &r["sealed_dirs"]), (&Value::Bool(true), &Value::from(vec![dir.clone()])));
    let o = fx.job(&["start", &again]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let o = fx.job(&["wait", &again]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(fx.logs(&again).contains("\nscore=1\n"), "{}", fx.logs(&again));
    assert_eq!(entry(&fx.status_file().unwrap(), &dir)["job"], again.as_str());
}

#[test]
fn a_chained_score_run_keeps_the_mark() {
    let mut fx = Fx::new("after");
    let dir = fx.folder("data");
    let (o, first) = fx.run(&[], &["sleep", "1"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let id = fx.done(&["--after", &first, "--score", "--sealed", &dir], &SAY);
    assert!(fx.logs(&id).contains("\nscore=1\n"), "{}", fx.logs(&id));
    assert_eq!(entry(&fx.status_file().unwrap(), &dir)["job"], id.as_str());
}
