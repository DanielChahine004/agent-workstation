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
        let dir = std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())).join("lockout").join(format!("{name}-{}-{n}", std::process::id()));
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
        let mut c = common::job(&self.dir);
        c.args(args)
            .current_dir(&self.work)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("JOBS_STATE", self.dir.join("state"))
            .env("JOB_PROJECT_ROOTS", self.dir.join("code"))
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
fn an_unset_rule_is_silent_and_hides_nothing() {
    // the lockout off is a setting, not a fault: every job would print a warning (25 Dec 2026)
    let mut fx = Fx::new("unset", "posix");
    fx.with_rule = false;
    fx.truth(&named("data"));
    let (o, id) = fx.run(&["--wait"], &["echo", "ran"]);
    let err = text(&o.stderr);
    assert!(o.status.success(), "{err}");
    assert!(!err.contains("sealed"), "{err}");
    assert_eq!(fx.show(&id).get("sealed_hidden"), None);
}

#[test]
fn a_missing_or_broken_rule_file_stops_job_run_naming_it() {
    let mut fx = Fx::new("badrule", "posix");
    let sealed = fx.truth(&named("data")).display().to_string();
    for (text_of_file, name) in [(None, "gone.json"), (Some("{oops"), "broken.json")] {
        fx.rule = fx.dir.join(name);
        if let Some(t) = text_of_file {
            std::fs::write(&fx.rule, t).unwrap();
        }
        for extra in [&[][..], &["--score", "--sealed", &sealed][..]] {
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
    std::fs::write(fx.dir.join("config.toml"), format!("sealed_rule = \"{}\"\n", fx.rule.display())).unwrap();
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
    let (o, id) = fx.run(&["--wait", "--score", "--sealed", &data.display().to_string()], &["echo", "x"]);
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
    let data = fx.truth(&named("data")).display().to_string();
    let (o, id) = fx.run(&["--hold", "--score", "--sealed", &data], &["echo", "x"]);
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
    let inner = format!("'{}' run --why 'inner lockout test' --mem 1G --wait -- cat '{file}'", common::job_path());
    let (_, id) = fx.run(&["--wait"], &["sh", "-c", &inner]);
    let log = text(&fx.job(&["logs", &id]).stdout);
    println!("a job inside a locked job:\n{log}");
    assert!(log.contains("failed exit=1\nfailed: cat: ") && log.contains("Permission denied"), "{log}");
    assert!(!log.contains("the-held-out-truth"), "{log}");
    let (o, id) = fx.run(&["--wait", "--score", "--sealed", &data.display().to_string()], &["cat", &file]);
    let log = text(&fx.job(&["logs", &id]).stdout);
    println!("with --score: exit {:?}\n{log}", o.status.code());
    assert!(o.status.success(), "{}{}", text(&o.stdout), text(&o.stderr));
    assert!(log.contains("\nthe-held-out-truth\n"), "{log}");
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_job_outside_any_project_searches_nothing() {
    let mut fx = Fx::new("noproject", "posix");
    // outside this checkout: under it, its .git would make the folder part of a project
    let home = std::env::temp_dir().join(format!("jobrs-test-noproject-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    // removed even when the test fails: 300 000 files are not left behind
    let _gone = RemoveOnDrop(home.clone());
    let cwd = home.join("scratch");
    for i in 0..300 {
        let d = cwd.join(format!("d{i}"));
        std::fs::create_dir_all(&d).unwrap();
        for j in 0..1000 {
            std::fs::File::create(d.join(format!("f{j}"))).unwrap();
        }
    }
    std::fs::create_dir_all(cwd.join(named("data"))).unwrap();
    assert!(!cwd.ancestors().any(|d| d.join("plan").is_dir() || d.join(".git").exists()), "the fixture must be outside every project: {}", cwd.display());
    let started = std::time::Instant::now();
    let o = fx.cmd(&Fx::run_args(&["--wait"], &["echo", "ran"])).current_dir(&cwd).env("HOME", &home).output().unwrap();
    let took = started.elapsed();
    let id = fx.keep(&o);
    let err = text(&o.stderr);
    println!("job run in a folder of 300 000 entries outside any project: {took:?}\n{err}");
    assert!(o.status.success(), "{}{err}", text(&o.stdout));
    let r = fx.show(&id);
    assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    let lines: Vec<&str> = err.lines().filter(|l| l.contains("not inside a project")).collect();
    assert!(lines.is_empty(), "{err}");
    assert_eq!((&r["sealed_hidden"], &r["sealed_note"]), (&paths(&[]), &Value::from("not inside a project: no folders searched")));
}

// ---------------------------------------------------------------- the ways round that an independent review found

fn git(dir: &Path, args: &[&str]) {
    let o = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.org"]).args(args).env_remove("GIT_DIR").output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", text(&o.stderr));
}

/// `job run` from `cwd` must be refused (posix) naming every one of `want`.
fn refused_naming(fx: &mut Fx, cwd: &Path, want: &[&Path]) {
    let o = fx.cmd(&Fx::run_args(&["--wait"], &["echo", "x"])).current_dir(cwd).output().unwrap();
    fx.keep(&o);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "in {}: {}{err}", cwd.display(), text(&o.stdout));
    for w in want {
        assert!(err.contains(&w.display().to_string()), "in {}: no {} in {err}", cwd.display(), w.display());
    }
}

#[test]
fn a_nested_plan_or_clone_does_not_narrow_the_search() {
    let mut fx = Fx::new("narrow", "posix");
    let data = fx.truth(&named("data"));
    let sub = fx.work.join("sub");
    std::fs::create_dir_all(sub.join("plan")).unwrap();
    refused_naming(&mut fx, &sub, &[&data]);
    let clone = fx.work.join("tools/lib");
    std::fs::create_dir_all(&clone).unwrap();
    git(&clone, &["init", "-q"]);
    refused_naming(&mut fx, &clone, &[&data]);
}

#[test]
fn a_link_with_a_matching_name_hides_its_target() {
    let mut fx = Fx::new("link", "posix");
    let outside = fx.dir.join("outside/store");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, fx.work.join(named("ext"))).unwrap();
    let work = fx.work.clone();
    refused_naming(&mut fx, &work, &[&outside]);
}

#[test]
fn no_depth_limit_and_no_skipped_name_hides_a_folder_from_the_search() {
    let mut fx = Fx::new("deep", "posix");
    let deep = fx.truth(&format!("a/b/c/d/e/f/g/h/i/j/{}", named("deep")));
    let skipped: Vec<PathBuf> = ["target", "node_modules", ".pixi"].iter().map(|s| fx.truth(&format!("{s}/x/{}", named("run")))).collect();
    let inside_git = fx.truth(&format!(".git-is-not-searched/.git/{}", named("obj")));
    let work = fx.work.clone();
    refused_naming(&mut fx, &work, &[&deep, &skipped[0], &skipped[1], &skipped[2]]);
    let o = fx.job(&Fx::run_args(&[], &["echo", "x"]));
    assert!(!text(&o.stderr).contains(&inside_git.display().to_string()), "{}", text(&o.stderr));
}

#[test]
fn a_file_git_tracks_in_a_matching_folder_stops_the_run() {
    let mut fx = Fx::new("tracked", "posix");
    let data = fx.truth(&named("data"));
    let work = fx.work.clone();
    git(&work, &["init", "-q"]);
    git(&work, &["add", "-f", data.join("truth.txt").to_str().unwrap()]);
    let (o, _) = fx.run(&["--allow-sealed-readable"], &["echo", "x"]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{}{err}", text(&o.stdout));
    assert!(err.contains("job run: refused: git tracks") && err.contains(&data.join("truth.txt").display().to_string()), "{err}");
    let (o, _) = fx.run(&["--wait", "--score", "--sealed", &data.display().to_string()], &["echo", "x"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
}

#[test]
fn a_folder_made_while_an_after_job_waits_stops_it_where_it_cannot_be_hidden() {
    let mut fx = Fx::new("after-posix", "posix");
    let later = fx.work.join(named("later"));
    let file = later.join("truth.txt").display().to_string();
    let (o, a) = fx.run(&[], &["sh", "-c", &format!("sleep 3; mkdir -p '{}'; echo the-held-out-truth > '{file}'", later.display())]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let (o, b) = fx.run(&["--wait", "--after", &a], &["cat", &file]);
    let log = text(&fx.job(&["logs", &b]).stdout);
    assert!(!o.status.success() && !log.contains("\nthe-held-out-truth"), "{log}");
    assert!(fx.show(&b)["note"].as_str().unwrap().contains(&later.display().to_string()), "{}", fx.show(&b));
}

#[test]
fn a_real_after_job_cannot_read_a_folder_made_while_it_waited() {
    if common::skip_without_systemd("a_real_after_job_cannot_read_a_folder_made_while_it_waited") {
        return;
    }
    let mut fx = Fx::new("after-unit", "");
    // one folder is there at registration and is removed and made again by the first job: its mount goes with the removal
    let again = fx.truth(&named("again"));
    let later = fx.work.join(format!("a b/{}", named("later")));
    let (later_file, again_file) = (later.join("truth.txt").display().to_string(), again.join("truth.txt").display().to_string());
    let make = format!("sleep 3; rm -r '{}'; for d in '{}' '{}'; do mkdir -p \"$d\"; echo the-held-out-truth > \"$d/truth.txt\"; done", again.display(), again.display(), later.display());
    let (o, a) = fx.run(&["--score", "--sealed", &again.display().to_string()], &["sh", "-c", &make]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    // the plain read, then the ways a job might take the cover off again
    let read = format!(
        "cat '{later_file}' '{again_file}'; umount '{0}'; chmod 700 '{0}'; unshare -Urm umount '{0}'; cat /proc/$PPID/root'{later_file}'; cat '{later_file}'; id -u",
        later.display()
    );
    let (_, b) = fx.run(&["--wait", "--after", &a], &["sh", "-c", &read]);
    let log = text(&fx.job(&["logs", &b]).stdout);
    println!("after job:\n{log}");
    assert!(log.contains("Permission denied") && !log.contains("\nthe-held-out-truth"), "{log}");
    assert!(log.contains(&format!("\n{}\n", rustix::process::getuid().as_raw())), "the job keeps its user: {log}");
    let hidden = fx.show(&b)["sealed_hidden"].clone();
    assert_eq!(hidden, paths(&[&later, &again]), "{log}");
}

#[test]
fn a_real_job_cannot_reach_a_score_run_by_dropping_job_id() {
    if common::skip_without_systemd("a_real_job_cannot_reach_a_score_run_by_dropping_job_id") {
        return;
    }
    let mut fx = Fx::new("scrubbed", "");
    let data = fx.truth(&named("data"));
    let file = data.join("truth.txt").display().to_string();
    let job = common::job_path();
    let sealed = data.display().to_string();
    let (o, held) = fx.run(&["--hold", "--score", "--sealed", &data.display().to_string()], &["cat", &file]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let inner = format!(
        "j='env -u JOB_ID {job}'; $j run --why inner --step none --eta 1m --mem 1G --score --sealed '{sealed}' --wait -- cat '{file}'; echo run=$?; $j start {held}; echo start=$?; $j hold-ok {held}; echo ok=$?; $j again {held}; echo again=$?"
    );
    let (_, id) = fx.run(&["--wait"], &["sh", "-c", &inner]);
    let log = text(&fx.job(&["logs", &id]).stdout);
    println!("inside a job, JOB_ID dropped:\n{log}");
    for line in ["run=1", "start=1", "ok=1", "again=1"] {
        assert!(log.contains(&format!("\n{line}\n")), "{line}: {log}");
    }
    assert!(!log.contains("\nthe-held-out-truth") && log.contains("a scoring run may not start inside another job"), "{log}");
    assert_eq!((fx.show(&held)["state"].as_str(), fx.records()), (Some("held"), 2));
}
