//! The sealed-folder lockout through the command line: scratch state and scratch projects under the crate's target folder.
//! The real-unit test uses `jobrs-test-<id>` units (`JOBRS_TEST_UNITS`) and skips where no user systemd answers.
//!
//! Folder names the rule matches are built at run time.

mod common;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

const WORD: &str = "sealed";

fn named(prefix: &str) -> String {
    format!("{prefix}_{WORD}")
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Fx {
    dir: PathBuf,
    /// The project: it holds `plan/`, so the search does not climb into this checkout.
    work: PathBuf,
    rule: PathBuf,
    /// `posix` or empty (the machine's own choice).
    backend: &'static str,
    with_rule: bool,
    ids: Vec<String>,
}

impl Fx {
    fn new(name: &str, backend: &'static str) -> Fx {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("lockout").join(format!("{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("code/proj");
        std::fs::create_dir_all(work.join("plan")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let rule = dir.join("rule.json");
        std::fs::write(&rule, r#"{"folder_regex": "(?i)(?:^|[_.-])sealed$"}"#).unwrap();
        Fx { work: dir.join("code/proj"), rule, dir, backend, with_rule: true, ids: vec![] }
    }

    /// A folder of the project that holds `truth.txt`.
    fn truth(&self, rel: &str) -> PathBuf {
        let d = self.work.join(rel);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("truth.txt"), "the-held-out-truth\n").unwrap();
        d
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_job"));
        for (k, _) in std::env::vars() {
            if k.starts_with("JOB_") || k.starts_with("JOBS_") || k == "CLAUDE_CODE_SESSION_ID" {
                c.env_remove(k);
            }
        }
        c.args(args)
            .current_dir(&self.work)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_PROJECT_ROOTS", self.dir.join("code"))
            .env("XDG_CONFIG_HOME", self.dir.join("xdg"))
            .env("JOBRS_TEST_UNITS", "1")
            .env("JOB_BY", "lockout-test")
            .env("TZ", "UTC");
        if !self.backend.is_empty() {
            c.env("JOB_BACKEND", self.backend);
        }
        if self.with_rule {
            c.env("JOB_SEALED_RULE", &self.rule);
        }
        c
    }

    fn job(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run job")
    }

    fn run_args<'a>(extra: &[&'a str], cmd: &[&'a str]) -> Vec<&'a str> {
        let mut a = vec!["run", "--why", "lockout test", "--step", "none", "--eta", "1m", "--mem", "1G"];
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
        let o = self.job(&Self::run_args(extra, cmd));
        let id = self.keep(&o);
        (o, id)
    }

    fn show(&self, id: &str) -> Value {
        let o = self.job(&["show", id]);
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("job show {id}: {e}: {}{}", text(&o.stdout), text(&o.stderr)))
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

fn paths(dirs: &[&Path]) -> Value {
    Value::from(dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>())
}

#[test]
fn an_unset_rule_warns_on_one_line_and_hides_nothing() {
    let mut fx = Fx::new("unset", "posix");
    fx.with_rule = false;
    fx.truth(&named("data"));
    let (o, id) = fx.run(&["--wait"], &["echo", "ran"]);
    let err = text(&o.stderr);
    assert!(o.status.success(), "{err}");
    let lines: Vec<&str> = err.lines().filter(|l| l.contains("sealed_rule")).collect();
    assert_eq!(lines.len(), 1, "{err}");
    assert!(lines[0].starts_with("job run: warning: "), "{err}");
    assert_eq!(fx.show(&id).get("sealed_hidden"), None);
}

#[test]
fn a_missing_or_broken_rule_file_stops_job_run_naming_it() {
    let mut fx = Fx::new("badrule", "posix");
    for (text_of_file, name) in [(None, "gone.json"), (Some("{oops"), "broken.json")] {
        fx.rule = fx.dir.join(name);
        if let Some(t) = text_of_file {
            std::fs::write(&fx.rule, t).unwrap();
        }
        for extra in [&[][..], &["--score"][..]] {
            let (o, _) = fx.run(extra, &["echo", "x"]);
            assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
            assert!(text(&o.stderr).contains(name), "{}", text(&o.stderr));
        }
    }
    assert_eq!(fx.records(), 0, "nothing is registered");
}

#[test]
fn the_rule_path_is_read_from_the_config_file() {
    let mut fx = Fx::new("config", "posix");
    fx.with_rule = false;
    std::fs::create_dir_all(fx.dir.join("xdg/job")).unwrap();
    std::fs::write(fx.dir.join("xdg/job/config.toml"), format!("sealed_rule = \"{}\"\n", fx.rule.display())).unwrap();
    let data = fx.truth(&named("data"));
    let (o, _) = fx.run(&[], &["echo", "x"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains(&data.display().to_string()), "{}", text(&o.stderr));
}

#[test]
fn posix_refuses_lets_through_with_the_override_and_leaves_score_alone() {
    let mut fx = Fx::new("posix", "posix");
    let data = fx.truth(&named("data"));
    let (o, _) = fx.run(&[], &["echo", "x"]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains("job run: refused:") && err.contains(&data.display().to_string()) && err.contains("--allow-sealed-readable"), "{err}");
    assert_eq!(fx.records(), 0);
    let (o, id) = fx.run(&["--wait", "--allow-sealed-readable"], &["echo", "x"]);
    let err = text(&o.stderr);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("job run: warning: ") && err.contains(&data.display().to_string()), "{err}");
    let r = fx.show(&id);
    assert_eq!((&r["allow_sealed_readable"], &r["sealed_hidden"]), (&Value::Bool(true), &paths(&[&data])));
    let (o, id) = fx.run(&["--wait", "--score"], &["echo", "x"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(fx.show(&id).get("sealed_hidden"), None);
}

#[test]
fn a_score_run_may_not_start_inside_another_job() {
    let mut fx = Fx::new("nested", "posix");
    let outer = "1217-120000-aa01";
    let o = fx.cmd(&Fx::run_args(&["--score"], &["echo", "x"])).env("JOB_ID", outer).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(text(&o.stderr), format!("job run: a scoring run may not start inside another job (JOB_ID {outer}): start it at top level\n"));
    assert_eq!(fx.records(), 0);
    // nor by way of a held scoring job, registered at top level
    let (o, id) = fx.run(&["--hold", "--score"], &["echo", "x"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o = fx.cmd(&["start", &id]).env("JOB_ID", outer).output().unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stdout).contains("a scoring run may not start inside another job"), "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(fx.show(&id)["state"], "held");
}

#[test]
fn a_held_job_and_its_rerun_search_again_when_they_start() {
    let mut fx = Fx::new("held", "posix");
    let (o, id) = fx.run(&["--hold"], &["echo", "x"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    // made after the job was registered: the start must see it
    let data = fx.truth(&named("later"));
    let o = fx.job(&["start", &id]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(text(&o.stdout).contains(&data.display().to_string()), "{}{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(fx.show(&id)["state"], "held");
}

#[test]
fn a_job_in_a_worktree_also_searches_the_main_checkout() {
    let mut fx = Fx::new("worktree", "posix");
    let main = fx.work.clone();
    let data = fx.truth(&named("data"));
    let tree = fx.dir.join("code/proj-wt");
    for args in [&["init", "-q"][..], &["-c", "user.name=t", "-c", "user.email=t@example.org", "commit", "-q", "--allow-empty", "-m", "x"], &["worktree", "add", "-q", tree.to_str().unwrap()]] {
        let o = Command::new("git").arg("-C").arg(&main).args(args).env_remove("GIT_DIR").output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", text(&o.stderr));
    }
    fx.work = tree;
    let (o, _) = fx.run(&[], &["echo", "x"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains(&data.display().to_string()), "{}", text(&o.stderr));
}

#[test]
fn a_real_unit_cannot_read_the_folder_unless_it_scores() {
    if common::skip_without_systemd("a_real_unit_cannot_read_the_folder_unless_it_scores") {
        return;
    }
    let mut fx = Fx::new("unit", "");
    // a space and a percent sign in the path: the unit property must carry them as written
    let data = fx.truth(&format!("a b %h/{}", named("data")));
    let file = data.join("truth.txt").display().to_string();
    let (o, id) = fx.run(&["--wait"], &["cat", &file]);
    let log = text(&fx.job(&["logs", &id]).stdout);
    println!("without --score: exit {:?}\n{log}", o.status.code());
    assert_eq!(o.status.code(), Some(1), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(log.contains("Permission denied") && !log.contains("the-held-out-truth"), "{log}");
    assert_eq!(fx.show(&id)["sealed_hidden"], paths(&[&data]));
    // a job's own `job run` still works from inside the locked unit, and its job is locked too
    let inner = format!("'{}' run --why 'inner lockout test' --mem 1G --wait -- cat '{file}'", env!("CARGO_BIN_EXE_job"));
    let (_, id) = fx.run(&["--wait"], &["sh", "-c", &inner]);
    let log = text(&fx.job(&["logs", &id]).stdout);
    println!("a job inside a locked job:\n{log}");
    assert!(log.contains("failed exit=1\nfailed: cat: ") && log.contains("Permission denied"), "{log}");
    assert!(!log.contains("the-held-out-truth"), "{log}");
    let (o, id) = fx.run(&["--wait", "--score"], &["cat", &file]);
    let log = text(&fx.job(&["logs", &id]).stdout);
    println!("with --score: exit {:?}\n{log}", o.status.code());
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(log.contains("\nthe-held-out-truth\n"), "{log}");
}
