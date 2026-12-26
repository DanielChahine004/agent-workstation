//! `job testproof COMMIT`: do the commit's new tests fail on the old code and pass on the new? Each fixture repository is
//! built so that the right outcome is known from its content alone.

mod common;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// A shell "test file" is run by the shell.
const SH: &str = "sh {file}";

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let o = Command::new("git").arg("-C").arg(cwd).args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", text(&o.stderr));
    text(&o.stdout).trim().to_string()
}

struct Fx {
    root: PathBuf,
    repo: PathBuf,
    /// TMPDIR of the tool: its scratch worktrees are made here, so anything it leaves behind shows.
    tmp: PathBuf,
}

impl Fx {
    fn new(name: &str) -> Fx {
        let root = std::env::temp_dir().join(format!("jobrs-test-proof-{name}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        let (repo, tmp) = (root.join("repo"), root.join("tmp"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&tmp).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        Fx { root, repo, tmp }
    }

    /// Write (Some) or delete (None) each file, then commit; returns the commit.
    fn commit(&self, files: &[(&str, Option<&str>)]) -> String {
        for (name, body) in files {
            let p = self.repo.join(name);
            match body {
                Some(b) => {
                    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                    std::fs::write(p, b).unwrap();
                }
                None => std::fs::remove_file(p).unwrap(),
            }
        }
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-qm", "c"]);
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = common::job(&self.root);
        c.arg("testproof")
            .args(args)
            .current_dir(&self.repo)
            .env("HOME", std::env::var("HOME").unwrap())
            .env("TMPDIR", &self.tmp)
            .env("CARGO_TARGET_DIR", self.root.join("target"));
        c
    }

    /// Run with `--json`; the exit code and the report.
    fn proof(&self, args: &[&str]) -> (i32, Value) {
        let o = self.cmd(args).arg("--json").output().unwrap();
        self.report(o)
    }

    fn report(&self, o: Output) -> (i32, Value) {
        let v = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("no JSON report ({e}); stdout: {}; stderr: {}", text(&o.stdout), text(&o.stderr)));
        (o.status.code().unwrap(), v)
    }

    /// No worktree, no scratch folder, and the caller's tree as it was.
    fn untouched(&self, head: &str, status: &str) {
        assert_eq!(git(&self.repo, &["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1, "a worktree was left");
        assert_eq!(std::fs::read_dir(&self.tmp).unwrap().count(), 0, "a scratch folder was left");
        assert_eq!(git(&self.repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&self.repo, &["status", "--porcelain"]), status);
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn proven_with_the_cargo_default_and_the_callers_tree_is_left_alone() {
    let fx = Fx::new("cargo");
    let toml = "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";
    let lib = |body: &str| format!("pub fn double(x: i32) -> i32 {{\n    {body}\n}}\n");
    fx.commit(&[("Cargo.toml", Some(toml)), ("src/lib.rs", Some(&lib("x"))), (".gitignore", Some("Cargo.lock\n"))]);
    let test = "#[test]\nfn doubles() {\n    assert_eq!(fx::double(3), 6);\n}\n";
    let c = fx.commit(&[("src/lib.rs", Some(&lib("x * 2"))), ("tests/double.rs", Some(test))]);
    std::fs::write(fx.repo.join("src/lib.rs"), "the caller's unfinished edit\n").unwrap();
    std::fs::write(fx.repo.join("notes.txt"), "untracked\n").unwrap();
    let status = git(&fx.repo, &["status", "--porcelain"]);
    let (code, v) = fx.proof(&[&c]);
    assert_eq!((code, v["outcome"].as_str()), (0, Some("proven")), "{v:#}");
    assert_eq!(v["targets"][0]["name"], "double");
    assert_eq!(v["targets"][0]["on_commit"]["exit"], 0);
    // cargo's exit code for a failed test
    assert_eq!(v["targets"][0]["on_parent"]["exit"], 101);
    assert!(v["targets"][0]["on_parent"]["tail"].as_str().unwrap().contains("doubles"), "{v:#}");
    assert_eq!(std::fs::read_to_string(fx.repo.join("src/lib.rs")).unwrap(), "the caller's unfinished edit\n");
    fx.untouched(&c, &status);
}

#[test]
fn not_proven_names_only_the_targets_that_passed_on_the_old_code() {
    let fx = Fx::new("notproven");
    fx.commit(&[("value", Some("old\n"))]);
    let c = fx.commit(&[("value", Some("new\n")), ("tests/real.sh", Some("grep -q new value\n")), ("tests/empty.sh", Some("true\n"))]);
    let (code, v) = fx.proof(&[&c, "--cmd", SH]);
    assert_eq!((code, v["outcome"].as_str()), (1, Some("not_proven")), "{v:#}");
    assert_eq!(v["passed_on_old_code"], json!(["empty"]));
    assert_eq!(v["targets"].as_array().unwrap().len(), 2);
    let o = fx.cmd(&[&c, "--cmd", SH]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stdout).starts_with("NotProven: passed on the old code: empty"), "{}", text(&o.stdout));
    fx.untouched(&c, "");
}

/// The old code is the parent's in every file outside `tests/`: an added file is gone, a deleted one is back.
#[test]
fn the_old_code_has_the_parents_files_and_none_added_since() {
    let fx = Fx::new("oldfiles");
    fx.commit(&[("gone", Some("1\n"))]);
    let c = fx.commit(&[("gone", None), ("added", Some("1\n")), ("tests/added.sh", Some("test -e added\n")), ("tests/gone.sh", Some("test ! -e gone\n"))]);
    let (code, v) = fx.proof(&[&c, "--cmd", SH]);
    assert_eq!((code, v["outcome"].as_str()), (0, Some("proven")), "{v:#}");
    fx.untouched(&c, "");
}

#[test]
fn a_changed_helper_alone_runs_every_target() {
    let fx = Fx::new("helper");
    fx.commit(&[("value", Some("old\n")), ("tests/data/want", Some("old\n")), ("tests/a.sh", Some("cmp -s value tests/data/want\n"))]);
    let c = fx.commit(&[("value", Some("new\n")), ("tests/data/want", Some("new\n"))]);
    let (code, v) = fx.proof(&[&c, "--cmd", SH]);
    assert_eq!((code, v["outcome"].as_str()), (0, Some("proven")), "{v:#}");
    assert_eq!(v["targets"][0]["name"], "a");
}

#[test]
fn no_tests_when_nothing_under_tests_changed() {
    let fx = Fx::new("notests");
    fx.commit(&[("value", Some("old\n")), ("tests/a.sh", Some("true\n"))]);
    let c = fx.commit(&[("value", Some("new\n"))]);
    let (code, v) = fx.proof(&[&c, "--cmd", SH]);
    assert_eq!((code, v["outcome"].as_str()), (1, Some("no_tests")), "{v:#}");
    // a deleted test is no new test
    let d = fx.commit(&[("tests/a.sh", None)]);
    let (code, v) = fx.proof(&[&d, "--cmd", SH]);
    assert_eq!((code, v["outcome"].as_str()), (1, Some("no_tests")), "{v:#}");
    fx.untouched(&d, "");
}

#[test]
fn cannot_run_says_why() {
    let fx = Fx::new("cannot");
    let root = fx.commit(&[("value", Some("old\n"))]);
    let red = fx.commit(&[("value", Some("new\n")), ("tests/red.sh", Some("false\n"))]);
    let why = |args: &[&str]| {
        let (code, v) = fx.proof(args);
        assert_eq!((code, v["outcome"].as_str()), (1, Some("cannot_run")), "{v:#}");
        v["why"].clone()
    };
    assert_eq!(why(&[&red, "--cmd", SH])["kind"], "fails_on_commit");
    assert_eq!(why(&[&red, "--cmd", SH])["targets"], json!(["red"]));
    assert_eq!(why(&[&red])["kind"], "no_command");
    assert_eq!(why(&[&red, "--cmd", "no-such-program-here {name}"])["kind"], "command_did_not_run");
    assert_eq!(why(&[&red, "--cmd", "true"])["kind"], "command_names_no_test");
    assert_eq!(why(&[&root, "--cmd", SH])["kind"], "no_parent");
    assert_eq!(why(&["0123456789abcdef", "--cmd", SH])["kind"], "git");
    git(&fx.repo, &["checkout", "-qb", "side", &root]);
    fx.commit(&[("other", Some("1\n"))]);
    git(&fx.repo, &["merge", "-q", "--no-ff", "main", "-m", "m"]);
    let merge = git(&fx.repo, &["rev-parse", "HEAD"]);
    assert_eq!(why(&[&merge, "--cmd", SH])["kind"], "merge_commit");
    fx.untouched(&merge, "");
}

#[test]
fn the_command_comes_from_the_config_and_repo_names_the_repository() {
    let fx = Fx::new("config");
    fx.commit(&[("value", Some("old\n"))]);
    let c = fx.commit(&[("value", Some("new\n")), ("tests/v.sh", Some("grep -q new value\n"))]);
    let o = fx.cmd(&[&c, "--repo", fx.repo.to_str().unwrap(), "--json"]).current_dir(&fx.tmp.parent().unwrap()).env("JOB_TESTPROOF_CMD", SH).output().unwrap();
    let (code, v) = fx.report(o);
    assert_eq!((code, v["outcome"].as_str()), (0, Some("proven")), "{v:#}");
    fx.untouched(&c, "");
}

/// Stopped while a test runs: the test's processes end and the scratch worktree goes.
#[test]
fn a_stopped_run_leaves_no_worktree() {
    let fx = Fx::new("stopped");
    fx.commit(&[("value", Some("old\n"))]);
    let mark = fx.root.join("started");
    let body = format!("echo $$ > {}\nsleep 60\n", mark.display());
    let c = fx.commit(&[("tests/slow.sh", Some(&body))]);
    let mut child = fx.cmd(&[&c, "--cmd", SH]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let t = Instant::now();
    while std::fs::read_to_string(&mark).map_or(true, |s| !s.ends_with('\n')) {
        assert!(t.elapsed() < Duration::from_secs(30), "the test never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let shell = std::fs::read_to_string(&mark).unwrap().trim().to_string();
    assert!(Command::new("kill").args(["-TERM", &child.id().to_string()]).status().unwrap().success());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(1));
    assert!(t.elapsed() < Duration::from_secs(40), "it waited for the test to end");
    let alive = std::fs::read_to_string(format!("/proc/{shell}/stat")).is_ok_and(|s| !s.contains(") Z "));
    assert!(!alive, "the test's shell outlived the tool");
    fx.untouched(&c, "");
}
