//! `job testproof COMMIT`: do the commit's new tests fail on the old code and pass on the new?
//!
//! In a scratch worktree of COMMIT the changed test targets run; then every file outside `tests/` is put back to the parent's
//! and they run again. v1 covers test targets under the repository's top `tests/` folder only: tests inside `#[cfg(test)]`
//! in a source file cannot be split from the code they test.

use super::args::Parsed;
use super::ctx::{Ctx, Res};
use crate::core::exit_cause::{cannot_run, shell_signal};
use serde::Serialize;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CARGO_CMD: &str = "cargo test --test {name}";
const TAIL_LINES: usize = 40;

#[derive(Serialize)]
struct Report {
    commit: Option<String>,
    parent: Option<String>,
    targets: Vec<Target>,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    /// Every target passed on the commit and failed on the parent's code.
    Proven,
    NotProven { passed_on_old_code: Vec<String> },
    NoTests,
    CannotRun { why: Why },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Why {
    Git { error: String },
    NoParent,
    MergeCommit { parents: usize },
    NoCommand,
    CommandNamesNoTest { command: String },
    CommandDidNotRun { target: String, exit: i32 },
    CommandKilled { target: String, signal: i32 },
    FailsOnCommit { targets: Vec<String> },
    Stopped { signal: usize },
    Scratch { error: String },
    CleanupFailed { error: String },
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Why::Git { error } => write!(f, "{error}"),
            Why::NoParent => write!(f, "the commit has no parent, so there is no old code"),
            Why::MergeCommit { parents } => write!(f, "a merge commit ({parents} parents): name one of the commits it merged"),
            Why::NoCommand => write!(f, "no test command: give --cmd or set testproof_cmd in the config (the commit has no Cargo.toml for the default)"),
            Why::CommandNamesNoTest { command } => write!(f, "the test command `{command}` holds neither {{name}} nor {{file}}, so it cannot run one target"),
            Why::CommandDidNotRun { target, exit } => write!(f, "the test command for {target} did not run (exit {exit}: not found or not executable)"),
            Why::CommandKilled { target, signal } => write!(f, "the test command for {target} was killed by signal {signal}"),
            Why::FailsOnCommit { targets } => write!(f, "fails on the commit itself: {}", targets.join(", ")),
            Why::Stopped { signal } => write!(f, "stopped by signal {signal}"),
            Why::Scratch { error } => write!(f, "{error}"),
            Why::CleanupFailed { error } => write!(f, "the scratch worktree was not removed: {error}"),
        }
    }
}

#[derive(Serialize)]
struct Target {
    name: String,
    file: String,
    on_commit: Option<Run>,
    on_parent: Option<Run>,
}

#[derive(Serialize)]
struct Run {
    exit: i32,
    /// The last lines of the run's output: tells a failed assertion from a failed build.
    tail: String,
}

pub fn cmd_testproof(ctx: &Ctx, p: &Parsed) -> Res<i32> {
    // fallback: without --repo the repository is that of the current folder, as the help says
    let repo = PathBuf::from(p.val("repo").unwrap_or("."));
    let command = p.val("cmd").map(str::to_string).or_else(|| ctx.cfg.testproof_cmd.clone());
    let mut report = Report { commit: None, parent: None, targets: vec![], outcome: Outcome::NoTests };
    report.outcome = match prove(&repo, p.id(), command, &mut report) {
        Ok(o) => o,
        Err(why) => Outcome::CannotRun { why },
    };
    if p.flag("json") {
        println!("{}", serde_json::to_string(&report).map_err(|e| super::ctx::Fail::Msg(format!("job testproof: {e}")))?);
    } else {
        print_text(&report);
    }
    Ok(if matches!(report.outcome, Outcome::Proven) { 0 } else { 1 })
}

fn print_text(r: &Report) {
    let names = || r.targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ");
    match &r.outcome {
        Outcome::Proven => println!("Proven: failed on the parent's code, passed on the commit: {}", names()),
        Outcome::NotProven { passed_on_old_code } => println!("NotProven: passed on the old code: {}", passed_on_old_code.join(", ")),
        Outcome::NoTests => println!("NoTests: the commit adds or changes no test under tests/ (tests inside #[cfg(test)] are not covered)"),
        Outcome::CannotRun { why } => println!("CannotRun: {why}"),
    }
    // the output that explains a refusal
    for t in &r.targets {
        for (side, run) in [("commit", &t.on_commit), ("parent", &t.on_parent)] {
            let Some(run) = run else { continue };
            println!("  {} on the {side}: exit {}", t.name, run.exit);
            if side == "commit" && run.exit != 0 {
                println!("{}", run.tail);
            }
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Why> {
    let mut c = Command::new("git");
    // no hook of the repository runs for a scratch checkout
    c.arg("-C").arg(dir).args(["-c", "core.hooksPath=/dev/null"]).args(args);
    without_git_env(&mut c);
    let o = c.output().map_err(|e| Why::Git { error: format!("cannot run git: {e}") })?;
    if !o.status.success() {
        return Err(Why::Git { error: format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()) });
    }
    Ok(o.stdout)
}

/// A caller's hook must not point git (ours or a test's) at another repository.
fn without_git_env(c: &mut Command) {
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE"] {
        c.env_remove(v);
    }
}

fn utf8(b: Vec<u8>) -> Result<String, Why> {
    String::from_utf8(b).map_err(|e| Why::Git { error: format!("git printed a name that is not UTF-8: {e}") })
}

/// The name of a test target if `path` is one: a file directly under `tests/`, a `.rs` file in a Cargo repository.
fn target_name(path: &str, cargo: bool) -> Option<String> {
    let file = path.strip_prefix("tests/").filter(|f| !f.contains('/'))?;
    let p = Path::new(file);
    if cargo && p.extension().is_none_or(|e| e != "rs") {
        return None;
    }
    p.file_stem()?.to_str().map(str::to_string)
}

/// The targets the commit adds or changes. When it changes only other files under `tests/` (a shared helper or a fixture),
/// every target of the commit uses them, so all of them run.
fn targets(repo: &Path, parent: &str, commit: &str, cargo: bool) -> Result<Vec<Target>, Why> {
    let target = |file: &str| target_name(file, cargo).map(|name| Target { name, file: file.to_string(), on_commit: None, on_parent: None });
    let diff = utf8(git(repo, &["diff", "--no-renames", "--name-status", "-z", parent, commit, "--", ":(top)tests"])?)?;
    let fields: Vec<&str> = diff.split_terminator('\0').collect();
    let (mut changed, mut helper) = (vec![], false);
    for pair in fields.chunks(2) {
        let [status, path] = pair else { return Err(Why::Git { error: format!("git diff --name-status printed {pair:?}") }) };
        match target(path) {
            Some(t) if *status != "D" => changed.push(t),
            Some(_) => {}
            None => helper = true,
        }
    }
    if changed.is_empty() && helper {
        let all = utf8(git(repo, &["ls-tree", "-r", "--full-tree", "--name-only", "-z", commit, "tests/"])?)?;
        changed = all.split_terminator('\0').filter_map(target).collect();
    }
    Ok(changed)
}

fn prove(repo: &Path, commit: &str, command: Option<String>, report: &mut Report) -> Result<Outcome, Why> {
    let spec = format!("{commit}^{{commit}}");
    let commit = utf8(git(repo, &["rev-parse", "--verify", "--end-of-options", &spec])?)?.trim().to_string();
    report.commit = Some(commit.clone());
    let line = utf8(git(repo, &["rev-list", "--parents", "-n", "1", &commit])?)?;
    let parents: Vec<&str> = line.split_whitespace().skip(1).collect();
    let parent = match parents.as_slice() {
        [p] => p.to_string(),
        [] => return Err(Why::NoParent),
        more => return Err(Why::MergeCommit { parents: more.len() }),
    };
    report.parent = Some(parent.clone());
    let cargo = !git(repo, &["ls-tree", "--full-tree", "--name-only", &commit, "Cargo.toml"])?.is_empty();
    report.targets = targets(repo, &parent, &commit, cargo)?;
    if report.targets.is_empty() {
        return Ok(Outcome::NoTests);
    }
    let command = match command {
        Some(c) => c,
        None if cargo => CARGO_CMD.to_string(),
        None => return Err(Why::NoCommand),
    };
    if !command.contains("{name}") && !command.contains("{file}") {
        return Err(Why::CommandNamesNoTest { command });
    }
    // the names reach the shell as arguments, never as script text
    let script = command.replace("{name}", "\"$1\"").replace("{file}", "\"$2\"");

    let stop = Arc::new(AtomicUsize::new(0));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP] {
        signal_hook::flag::register_usize(sig, stop.clone(), sig as usize).map_err(|e| Why::Scratch { error: format!("cannot watch for signal {sig}: {e}") })?;
    }
    let scratch = Scratch::make()?;
    let result = run_both(repo, &scratch, &parent, &commit, &script, &stop, &mut report.targets);
    // removed whatever happened; a leftover outranks the result
    scratch.remove(repo)?;
    result
}

fn run_both(repo: &Path, scratch: &Scratch, parent: &str, commit: &str, script: &str, stop: &AtomicUsize, targets: &mut [Target]) -> Result<Outcome, Why> {
    let tree = scratch.tree();
    let Some(tree_arg) = tree.to_str() else { return Err(Why::Scratch { error: format!("the scratch path {} is not UTF-8", tree.display()) }) };
    git(repo, &["worktree", "add", "--quiet", "--detach", tree_arg, commit])?;
    for t in targets.iter_mut() {
        t.on_commit = Some(run_one(&tree, &scratch.log(), script, t, "the commit", stop)?);
    }
    let red: Vec<String> = targets.iter().filter(|t| t.on_commit.as_ref().is_some_and(|r| r.exit != 0)).map(|t| t.name.clone()).collect();
    if !red.is_empty() {
        return Err(Why::FailsOnCommit { targets: red });
    }
    // what the first run wrote goes (the build cache stays), then every file outside tests/ becomes the parent's
    git(&tree, &["reset", "--quiet", "--hard"])?;
    git(&tree, &["clean", "--quiet", "-ffdx", "-e", "/target"])?;
    let source = format!("--source={parent}");
    git(&tree, &["restore", &source, "--staged", "--worktree", "--", ":/", ":(top,exclude)tests"])?;
    for t in targets.iter_mut() {
        t.on_parent = Some(run_one(&tree, &scratch.log(), script, t, "the parent's code", stop)?);
    }
    let passed: Vec<String> = targets.iter().filter(|t| t.on_parent.as_ref().is_some_and(|r| r.exit == 0)).map(|t| t.name.clone()).collect();
    Ok(if passed.is_empty() { Outcome::Proven } else { Outcome::NotProven { passed_on_old_code: passed } })
}

/// Signal `group`; false when it holds no process any more.
fn signal_group(group: i32, sig: i32) -> bool {
    // SAFETY: killpg only sends a signal to the process group made below for one test command.
    unsafe { libc::killpg(group, sig) == 0 }
}

fn run_one(tree: &Path, log: &Path, script: &str, t: &Target, on: &str, stop: &AtomicUsize) -> Result<Run, Why> {
    let stopped = || match stop.load(Ordering::SeqCst) {
        0 => Ok(()),
        signal => Err(Why::Stopped { signal }),
    };
    stopped()?;
    eprintln!("job testproof: running {} on {on}", t.name);
    let fail = |what: &str, e: std::io::Error| Why::Scratch { error: format!("{what}: {e}") };
    let out = std::fs::File::create(log).map_err(|e| fail("cannot make the log", e))?;
    let err = out.try_clone().map_err(|e| fail("cannot make the log", e))?;
    let mut c = Command::new("sh");
    c.args(["-c", script, "sh", &t.name, &t.file]).current_dir(tree).stdin(Stdio::null()).stdout(out).stderr(err).process_group(0);
    without_git_env(&mut c);
    let mut child = c.spawn().map_err(|e| fail("cannot run sh", e))?;
    let group = child.id() as i32;
    let mut term_at: Option<Instant> = None;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| fail("cannot wait for the test", e))? {
            break s;
        }
        if stop.load(Ordering::SeqCst) != 0 {
            match term_at {
                None => {
                    signal_group(group, libc::SIGTERM);
                    term_at = Some(Instant::now());
                }
                Some(at) if at.elapsed() > Duration::from_secs(5) => {
                    signal_group(group, libc::SIGKILL);
                }
                Some(_) => {}
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // what the command left running would hold the worktree: end it
    let end = Instant::now();
    while signal_group(group, libc::SIGKILL) && end.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(10));
    }
    stopped()?;
    let text = std::fs::read(log).map_err(|e| fail("cannot read the log", e))?;
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    match status.code() {
        Some(exit) if cannot_run(exit.into()) => {
            eprintln!("{tail}");
            Err(Why::CommandDidNotRun { target: t.name.clone(), exit })
        }
        Some(exit) => match shell_signal(exit.into()) {
            Some(signal) => Err(Why::CommandKilled { target: t.name.clone(), signal: signal.into() }),
            None => Ok(Run { exit, tail }),
        },
        None => match status.signal() {
            Some(signal) => Err(Why::CommandKilled { target: t.name.clone(), signal }),
            None => Err(Why::Scratch { error: format!("the test command for {} ended with neither code nor signal", t.name) }),
        },
    }
}

/// The folder the run makes for itself: the worktree and the log of the running test.
struct Scratch(PathBuf);

impl Scratch {
    fn make() -> Result<Scratch, Why> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| Why::Scratch { error: format!("the clock is before 1970: {e}") })?.as_nanos();
        let dir = std::env::temp_dir().join(format!("job-testproof-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|e| Why::Scratch { error: format!("cannot make {}: {e}", dir.display()) })?;
        Ok(Scratch(dir))
    }
    fn tree(&self) -> PathBuf {
        self.0.join("tree")
    }
    fn log(&self) -> PathBuf {
        self.0.join("test.log")
    }
    fn remove(self, repo: &Path) -> Result<(), Why> {
        let tree = self.tree();
        if tree.exists() {
            let Some(t) = tree.to_str() else { return Err(Why::CleanupFailed { error: format!("{} is not UTF-8", tree.display()) }) };
            git(repo, &["worktree", "remove", "--force", t]).map_err(|e| Why::CleanupFailed { error: format!("{t}: {e}") })?;
        }
        std::fs::remove_dir_all(&self.0).map_err(|e| Why::CleanupFailed { error: format!("{}: {e}", self.0.display()) })
    }
}
