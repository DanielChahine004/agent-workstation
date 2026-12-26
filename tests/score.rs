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

    /// A path of the project that is not there yet, named like a held-out folder.
    fn unmade(&self, prefix: &str) -> String {
        self.work.join(format!("{prefix}_{}", "sealed")).display().to_string()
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

/// The unix time `t` as `job sealed status` prints it under `TZ=UTC`.
fn at(t: &Value) -> String {
    jiff::Timestamp::from_second(t.as_f64().unwrap().floor() as i64).unwrap().strftime("%Y-%m-%d %H:%M").to_string()
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// `run` is what the file says of one run: its job, a time within `from..=now`, the commit and a clean tree.
fn assert_run(run: &Value, job: &str, from: f64, commit: &str) {
    assert_eq!((run["job"].as_str(), run["commit"].as_str(), run["dirty"].as_bool()), (Some(job), Some(commit), Some(false)), "{run}");
    let t = run["time"].as_f64().unwrap();
    assert!(t >= from && t <= now(), "{t} not after {from}");
}

#[test]
fn a_set_is_generated_by_one_run_and_scored_by_later_ones() {
    let mut fx = Fx::new("life");
    let head = fx.commit();
    let dir = fx.unmade("set");
    let from = now();
    let made = fx.done(&["--score", "--sealed-make", &dir], &["mkdir", &dir]);
    let r = fx.show(&made);
    assert_eq!((&r["score"], &r["sealed_make_dirs"]), (&Value::Bool(true), &Value::from(vec![dir.clone()])));
    let e = entry(&fx.status_file().unwrap(), &dir);
    assert_run(&e["generated"], &made, from, &head);
    assert_eq!(e["scored"], Value::from(Vec::<Value>::new()), "generating is not scoring: {e}");
    assert_eq!(fx.status(&dir), format!("generated by {made} at {}, not scored\n", at(&e["generated"]["time"])));

    let from = now();
    let first = fx.done(&["--score", "--sealed", &dir], &["echo", "scored"]);
    assert_eq!(fx.show(&first)["sealed_dirs"], Value::from(vec![dir.clone()]));
    let e = entry(&fx.status_file().unwrap(), &dir);
    assert_eq!(e["generated"]["job"], made.as_str());
    assert_run(&e["scored"][0], &first, from, &head);
    assert_eq!(fx.status(&dir), format!("scored by {first} at {}\n", at(&e["scored"][0]["time"])));

    let second = fx.done(&["--score", "--sealed", &dir], &["echo", "again"]);
    let e = entry(&fx.status_file().unwrap(), &dir);
    let jobs: Vec<&str> = e["scored"].as_array().unwrap().iter().map(|r| r["job"].as_str().unwrap()).collect();
    assert_eq!(jobs, [first.as_str(), second.as_str()]);
    assert_eq!(fx.status(&dir), format!("scored by {second} at {} and 1 earlier\n", at(&e["scored"][1]["time"])));
}

#[test]
fn a_set_scored_with_no_generated_entry_says_so() {
    let mut fx = Fx::new("older");
    let (test, val) = (fx.folder("test"), fx.folder("val"));
    assert_eq!(fx.status(&test), "unopened (no record)\n");
    let id = fx.done(&["--score", "--sealed", &test], &["echo", "scored"]);
    let e = entry(&fx.status_file().unwrap(), &test);
    assert_eq!(e.get("generated"), None, "{e}");
    assert_eq!(fx.status(&test), format!("scored by {id} at {}, generation not recorded\n", at(&e["scored"][0]["time"])));
    assert!(fx.logs(&id).contains("generation not recorded"), "{}", fx.logs(&id));
    // a sibling the file does not name
    assert_eq!(fx.status(&val), "unopened (no record)\n");
    // a folder that is neither there nor recorded is a mistake, not an unopened set
    let o = fx.job(&["sealed", "status", &fx.unmade("tset")]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
}

#[test]
fn one_run_may_score_one_set_and_generate_another() {
    let mut fx = Fx::new("both");
    let (old, new) = (fx.folder("old"), fx.unmade("new"));
    let id = fx.done(&["--score", "--sealed", &old, "--sealed-make", &new], &["mkdir", &new]);
    let file = fx.status_file().unwrap();
    assert_eq!(entry(&file, &old)["scored"][0]["job"], id.as_str());
    assert_eq!(entry(&file, &new)["generated"]["job"], id.as_str());
    assert_eq!(entry(&file, &new)["scored"], Value::from(Vec::<Value>::new()));
}

#[test]
fn only_a_name_that_is_or_ends_in_the_word_after_a_separator_is_sealed() {
    let mut fx = Fx::new("names");
    let word = "sealed";
    for good in [word.to_string(), format!("a_{word}"), format!("a-{word}"), format!("a.{word}")] {
        let d = fx.work.join(&good);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(fx.status(&d.display().to_string()), "unopened (no record)\n", "{good}");
    }
    for bad in [format!("un{word}"), format!("data{word}"), format!("{word}_data"), format!("a {word}")] {
        let d = fx.work.join(&bad);
        std::fs::create_dir_all(&d).unwrap();
        let d = d.display().to_string();
        for extra in [["--score", "--sealed", &d], ["--score", "--sealed-make", &d]] {
            let (o, _) = fx.run(&extra, &["echo", "x"]);
            assert_eq!(o.status.code(), Some(1), "{extra:?}: {}", text(&o.stdout));
            assert!(text(&o.stderr).contains("is not a sealed folder's name"), "{extra:?}: {}", text(&o.stderr));
        }
        let o = fx.job(&["sealed", "status", &d]);
        assert_eq!(o.status.code(), Some(1), "{bad}");
        assert!(text(&o.stderr).contains("is not a sealed folder's name"), "{}", text(&o.stderr));
    }
    assert_eq!(fx.records(), 0);
}

#[test]
fn a_failed_generating_run_writes_nothing() {
    let mut fx = Fx::new("makefail");
    let dir = fx.unmade("set");
    let (o, id) = fx.run(&["--wait", "--score", "--sealed-make", &dir], &["sh", "-c", "exit 3"]);
    assert_ne!(o.status.code(), Some(0));
    assert_eq!(fx.show(&id)["state"], "failed");
    assert_eq!(fx.status_file(), None);
}

#[test]
fn a_held_or_chained_generating_run_keeps_its_folder() {
    let mut fx = Fx::new("makeheld");
    let dir = fx.unmade("set");
    let (o, held) = fx.run(&["--hold", "--score", "--sealed-make", &dir], &["mkdir", "-p", &dir]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = fx.job(&["stop", &held]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = fx.job(&["again", &held]);
    let again = fx.keep(&o);
    assert_eq!(fx.show(&again)["sealed_make_dirs"], Value::from(vec![dir.clone()]), "{}", text(&o.stderr));
    let o = fx.job(&["start", &again]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let o = fx.job(&["wait", &again]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(entry(&fx.status_file().unwrap(), &dir)["generated"]["job"], again.as_str());
    let other = fx.unmade("later");
    let id = fx.done(&["--after", &again, "--score", "--sealed-make", &other], &["mkdir", &other]);
    assert_eq!(entry(&fx.status_file().unwrap(), &other)["generated"]["job"], id.as_str());
}

#[test]
fn a_failed_score_run_writes_nothing() {
    let mut fx = Fx::new("fail");
    let dir = fx.folder("data");
    let (o, id) = fx.run(&["--wait", "--score", "--sealed", &dir], &["sh", "-c", "exit 3"]);
    assert_ne!(o.status.code(), Some(0));
    assert_eq!(fx.show(&id)["state"], "failed");
    assert_eq!(fx.status_file(), None);
    assert_eq!(fx.status(&dir), "unopened (no record)\n");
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
fn score_and_the_folder_options_go_together() {
    let mut fx = Fx::new("refuse");
    let dir = fx.folder("data");
    let missing = fx.unmade("no");
    let deep = fx.work.join("nowhere").join(format!("a_{}", "sealed")).display().to_string();
    let file = fx.unmade("file");
    std::fs::write(&file, "x").unwrap();
    for (extra, say) in [
        (&["--score"][..], "--score needs --sealed DIR or --sealed-make DIR"),
        (&["--sealed", &dir][..], "--sealed and --sealed-make only go with --score"),
        (&["--sealed-make", &missing][..], "--sealed and --sealed-make only go with --score"),
        (&["--score", "--sealed", &missing][..], "not a directory"),
        (&["--score", "--sealed", &dir, "--sealed-make", &dir][..], "both scored and generated"),
        (&["--score", "--sealed-make", &deep][..], "not a directory"),
        (&["--score", "--sealed-make", &file][..], "not a directory"),
    ] {
        let (o, _) = fx.run(extra, &["echo", "x"]);
        assert_eq!(o.status.code(), Some(1), "{extra:?}: {}", text(&o.stdout));
        assert!(text(&o.stderr).contains(say), "{extra:?}: {}", text(&o.stderr));
    }
    assert_eq!(fx.records(), 0);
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
    assert_eq!(entry(&fx.status_file().unwrap(), &dir)["scored"][0]["job"], again.as_str());
}

#[test]
fn a_chained_score_run_keeps_the_mark() {
    let mut fx = Fx::new("after");
    let dir = fx.folder("data");
    let (o, first) = fx.run(&[], &["sleep", "1"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let id = fx.done(&["--after", &first, "--score", "--sealed", &dir], &SAY);
    assert!(fx.logs(&id).contains("\nscore=1\n"), "{}", fx.logs(&id));
    assert_eq!(entry(&fx.status_file().unwrap(), &dir)["scored"][0]["job"], id.as_str());
}

#[test]
fn a_generation_can_be_recorded_after_the_fact() {
    let mut fx = Fx::new("later");
    let head = fx.commit();
    let (set, other) = (fx.folder("set"), fx.folder("other"));
    // the run that made the set was registered without naming it
    let id = fx.done(&["--score", "--sealed", &other], &["echo", "generated"]);
    let ended = fx.show(&id)["ended"].clone();
    let o = fx.job(&["sealed", "generated", &set, "--job", &id]);
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    let e = entry(&fx.status_file().unwrap(), &set);
    let g = &e["generated"];
    assert_eq!((g["job"].as_str(), g["time"].as_f64(), g["commit"].as_str(), g["dirty"].as_bool(), g["recorded_later"].as_bool()), (Some(id.as_str()), ended.as_f64(), Some(head.as_str()), Some(false), Some(true)), "{e}");
    assert_eq!(e["scored"], Value::from(Vec::<Value>::new()));
    assert_eq!(fx.status(&set), format!("generated by {id} at {}, not scored\n", at(&g["time"])));
    // the other folder's entry is untouched
    assert_eq!(entry(&fx.status_file().unwrap(), &other)["scored"][0]["job"], id.as_str());
    // a second record is refused and changes nothing
    let before = fx.status_file();
    let o = fx.job(&["sealed", "generated", &set, "--job", &id]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stderr).contains("already has a generated entry"), "{}", text(&o.stderr));
    assert_eq!(fx.status_file(), before);
}

#[test]
fn a_generation_is_not_recorded_for_a_job_or_folder_that_cannot_have_made_the_set() {
    let mut fx = Fx::new("norecord");
    let (set, other) = (fx.folder("set"), fx.folder("other"));
    let plain = fx.done(&[], &["echo", "x"]);
    let (_, failed) = fx.run(&["--wait", "--score", "--sealed", &other], &["sh", "-c", "exit 3"]);
    let (o, held) = fx.run(&["--hold", "--score", "--sealed", &other], &["echo", "x"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let good = fx.done(&["--score", "--sealed", &other], &["echo", "x"]);
    let before = fx.status_file();
    let unsealed = fx.work.join(format!("un{}", "sealed"));
    std::fs::create_dir_all(&unsealed).unwrap();
    let unsealed = unsealed.display().to_string();
    let missing = fx.unmade("no");
    let gone = "0101-000000-0000";
    for (dir, job, say) in [
        (&set, gone, "no such job"),
        (&set, plain.as_str(), "is not a --score run"),
        (&set, failed.as_str(), "is failed, not done"),
        (&set, held.as_str(), "is held, not done"),
        (&unsealed, good.as_str(), "is not a sealed folder's name"),
        (&missing, good.as_str(), "not a directory"),
    ] {
        let o = fx.job(&["sealed", "generated", dir, "--job", job]);
        assert_eq!(o.status.code(), Some(1), "{say}: {}", text(&o.stdout));
        assert!(text(&o.stderr).contains(say), "{say}: {}", text(&o.stderr));
        assert_eq!(fx.status_file(), before, "{say}");
    }
    let o = fx.job(&["sealed", "generated", &set]);
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o.stderr).contains("--job"), "{}", text(&o.stderr));
    let help = text(&fx.job(&["sealed", "--help"]).stdout);
    assert!(help.contains("job sealed generated DIR --job ID"), "{help}");
}
