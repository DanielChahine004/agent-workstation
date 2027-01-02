//! `job run`: check the request and write the job's record and environment file (job.py:13249 `register`).

use super::args::Parsed;
use super::ctx::{py_repr, who_am_i, Ctx, Fail, Res, test_prefix, TEST_PREFIX};
use super::text::{job_name, plain_problems, shlex_join, shlex_split};
use crate::agents::project::Places;
use crate::core::record::{JobRecord, JobState, is_job_id, EXPECT_FAIL_KEY};
use crate::core::tree::{self, TreeError};
use crate::core::units::{typed_size, JobMem};
use crate::core::when::{self, eta_seconds};
use crate::run::backend::stamp;
use crate::run::commit::CodeState;
use crate::run::diskfloor;
use crate::run::idlenode::{self, Ask, Threads, UnixSecs, WaitsFor};
use crate::run::env::{ensure_pyhook, job_path, make_env, scrub_env};
use crate::run::lockout;
use crate::run::memlog;
use crate::run::memcheck;
use crate::run::oom::{gb, suggest_within};
use crate::run::on;
use crate::run::platform;
use crate::run::progcheck;
use crate::run::review;
use crate::run::reason::{failure_reason, record_commands, tail_text};
use crate::run::sealstat::{self, SealedDir};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};

/// `--auto-ok` runs may start unattended: at most this long.
const AUTO_OK_MAX_ETA_S: f64 = 3600.0;
const SCRIPT_EXT: [&str; 6] = [".sh", ".py", ".jl", ".R", ".m", ".js"];
const RETRY_FAILS: usize = 3;
const RETRY_FAST_S: f64 = 60.0;
const RETRY_WINDOW_S: f64 = 3600.0;
/// `--step` for a run that serves no step of a tree.
const NO_STEP: &str = "none";
/// The most step ids an unknown `--step` is answered with.
const CLOSEST_STEPS: usize = 5;

/// The tree step a run serves, as stored in its record.
struct ServedStep {
    id: String,
    /// The step's `short` label at registration; None for `--step none`.
    short: Option<String>,
    /// The main checkout of the project whose tree holds the step; None for `--step none`.
    tree: Option<String>,
}

/// The job a `job run` is called from.
enum Caller {
    /// A live job: its command may leave out `--step` and `--eta`.
    Job(Box<JobRecord>),
    /// No job, so both flags are required. The text is what the refusal adds when `JOB_ID` names a job that does not count.
    Outside(String),
}

/// The job this process runs in: the runner sets `JOB_ID` for every job's command. A `JOB_ID` that is not one of our ids
/// (another scheduler's) is no job of ours.
fn caller(ctx: &Ctx) -> Res<Caller> {
    let Some(id) = crate::core::config::real_env("JOB_ID").filter(|i| is_job_id(i)) else { return Ok(Caller::Outside(String::new())) };
    Ok(match ctx.state.read_job_opt(&id)? {
        Some(r) if r.is_live() => Caller::Job(Box::new(r)),
        Some(_) => Caller::Outside(format!(" (job {id} has ended, so its step does not carry over)")),
        None => Caller::Outside(format!(" (JOB_ID names job {id}, which has no record in {})", ctx.state.jobs_dir().display())),
    })
}

fn die<T>(msg: impl Into<String>) -> Res<T> {
    Err(Fail::Msg(msg.into()))
}

/// Lexical `os.path.normpath`.
fn normpath(p: &str) -> String {
    let abs = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !abs {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    let j = out.join("/");
    if abs {
        format!("/{j}")
    } else if j.is_empty() {
        ".".into()
    } else {
        j
    }
}

/// The current folder; an error that names the cause when it cannot be read (the folder was deleted, say).
fn current_dir() -> Res<PathBuf> {
    std::env::current_dir().map_err(|e| Fail::Msg(format!("job run: cannot read the current directory: {e}")))
}

/// `Path(c).resolve()`: absolute, symlinks followed in the part of the path that exists, the rest kept as written.
fn resolve(p: &Path) -> Res<PathBuf> {
    let abs = if p.is_absolute() { p.to_path_buf() } else { current_dir()?.join(p) };
    let mut cur = PathBuf::from("/");
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(n) => {
                let next = cur.join(n);
                match std::fs::canonicalize(&next) {
                    Ok(r) => cur = r,
                    // fallback: a part that does not exist (or lies below a file) is kept as written, as Python Path.resolve does
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) => cur = next,
                    Err(e) => return Err(Fail::Msg(format!("job run: cannot resolve {}: {e}", next.display()))),
                }
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Ok(cur)
}

/// Map a checkout on a Windows drive mounted under `/mnt` (`<drive>/.../Code/X/...`) to the WSL one (`<project root>/X/...`) if that exists.
fn resolve_cwd(ctx: &Ctx, c: &Path) -> Res<PathBuf> {
    let c = resolve(c)?;
    let parts: Vec<String> = c.components().map(|x| x.as_os_str().to_string_lossy().into_owned()).collect();
    // parts[0] is "/"
    if parts.len() > 2 && parts[1] == "mnt" {
        if let (Some(i), Some(root)) = (parts.iter().position(|p| p == "Code"), ctx.cfg.project_roots.first()) {
            let cand = parts[i + 1..].iter().fold(root.clone(), |a, p| a.join(p));
            if cand.exists() {
                return Ok(cand);
            }
        }
    }
    Ok(c)
}

pub(crate) fn project_of_path(ctx: &Ctx, p: &Path) -> Option<String> {
    // fallback: a path outside every project root belongs to no project
    ctx.cfg.project_roots.iter().find_map(|r| p.strip_prefix(r).ok().and_then(|x| x.components().next()).map(|c| c.as_os_str().to_string_lossy().into_owned()))
}

/// The project of a folder: a git worktree below a project root (its `.git` is a file) counts for its main checkout's project, as
/// git's common folder names it; any other folder for the first folder below the root.
pub(crate) fn project_of_dir(ctx: &Ctx, dir: &Path) -> Res<Option<String>> {
    // only folders below the root are looked at: a root that itself lies in a worktree says nothing about the job
    let in_tree = ctx.cfg.project_roots.iter().find(|r| dir.starts_with(r)).is_some_and(|r| dir.ancestors().take_while(|a| a != r).any(|a| a.join(".git").is_file()));
    if in_tree {
        // None: a submodule, or a worktree whose main checkout is gone or outside every root
        if let Some(p) = main_checkout("job run", dir)?.and_then(|m| project_of_path(ctx, &m)) {
            return Ok(Some(p));
        }
    }
    Ok(project_of_path(ctx, dir))
}

/// Project a job belongs to, and how that was decided: a script named in the command wins over the folder it runs in.
fn infer_project(ctx: &Ctx, cmd: &str, cwd: &Path) -> Res<(String, Option<String>)> {
    let here = project_of_dir(ctx, cwd)?;
    // Python: an unbalanced quote falls back to splitting on whitespace.
    // fallback: Python does the same: a command shlex cannot split is split on white space
    let toks = shlex_split(cmd).unwrap_or_else(|_| cmd.split_whitespace().map(String::from).collect());
    for t in toks {
        // fallback: a token with no equals sign is the whole token
        let t = t.split_once('=').map_or(t.as_str(), |(_, b)| b).to_string();
        if !ctx.cfg.project_roots.iter().any(|r| t.starts_with(&format!("{}/", r.display()))) {
            continue;
        }
        let p = Path::new(&t);
        // fallback: Python Path.name is "" for a path with no last part
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let suffix = match name.rfind('.') {
            Some(i) if i > 0 && i < name.len() - 1 => &name[i..],
            _ => "",
        };
        let exec = rustix::fs::access(p, rustix::fs::Access::EXEC_OK).is_ok(); // fallback: a file that cannot be tested for execute permission counts as not executable
        let is_script = p.is_file() && (SCRIPT_EXT.contains(&suffix) || exec);
        if !is_script {
            continue;
        }
        if let Some(proj) = project_of_dir(ctx, p.parent().expect("a path below a root has a parent"))? {
            if Some(&proj) != here.as_ref() {
                return Ok((proj, Some(format!("from {name}"))));
            }
        }
    }
    // fallback: Python Path.name is "" for a path with no last part
    Ok((here.unwrap_or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()), None))
}

/// `(reason, hint)` of a failed record: the stored ones, else read from its log (not stored).
pub fn failure_of(ctx: &Ctx, rec: &JobRecord) -> Res<(String, Option<String>)> {
    if let Some(r) = rec.str("reason").filter(|r| !r.is_empty()) {
        return Ok((r.to_string(), rec.str("hint").map(String::from)));
    }
    match rec.str("log").filter(|l| !l.is_empty()) {
        Some(log) => Ok(failure_reason(&tail_text(Path::new(log), 200), 160, &ctx.be()?.jobs_cap_text()?, &record_commands(rec))),
        None => Ok((String::new(), None)),
    }
}

/// Edit (Levenshtein) distance between two ids.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let best = (diag + usize::from(x != *y)).min(row[j] + 1).min(row[j + 1] + 1);
            diag = row[j + 1];
            row[j + 1] = best;
        }
    }
    row[b.len()]
}

/// The main checkout of the git repository `cwd` is in: the parent of its common `.git` folder. None when `cwd` is in no
/// repository, or the common folder is not a `.git` (a bare repository, a submodule), which has no main checkout beside it.
pub(crate) fn main_checkout(who: &str, cwd: &Path) -> Res<Option<PathBuf>> {
    let mut git = std::process::Command::new("git");
    // `git -C` must answer for `cwd`, not for a repository a caller's hook points at; LC_ALL=C keeps the message readable below
    git.arg("-C").arg(cwd).args(["rev-parse", "--git-common-dir"]).env_remove("GIT_DIR").env_remove("GIT_COMMON_DIR").env("LC_ALL", "C");
    let o = git.output().map_err(|e| Fail::Msg(format!("{who}: cannot run git to find the main checkout of {}: {e}", cwd.display())))?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        if err.contains("not a git repository") {
            return Ok(None);
        }
        return die(format!("{who}: git cannot tell the main checkout of {}: {}", cwd.display(), err.trim()));
    }
    let out = String::from_utf8(o.stdout).map_err(|e| Fail::Msg(format!("{who}: the git folder of {} is not UTF-8: {e}", cwd.display())))?;
    // git answers relative to `cwd` or with an absolute path; `join` takes either
    let common = resolve(&cwd.join(out.trim_end_matches('\n')))?;
    Ok(if common.file_name().is_some_and(|n| n == ".git") { common.parent().map(Path::to_path_buf) } else { None })
}

/// The first folder, from `cwd` upwards, that holds `plan/tree.jsonl`, and its tree; else that of the main git checkout (a
/// worktree does not have an ignored `plan/`).
pub(crate) fn find_tree(cwd: &Path) -> Res<Option<(PathBuf, tree::Tree)>> {
    let load = |dir: &Path| match tree::load(dir) {
        Ok(t) => Ok(Some((dir.to_path_buf(), t))),
        Err(TreeError::NoFile) => Ok(None),
        Err(e) => die(format!("job run: {}: {e}", dir.display())),
    };
    for dir in cwd.ancestors() {
        if let Some(found) = load(dir)? {
            return Ok(Some(found));
        }
    }
    match main_checkout("job run", cwd)? {
        Some(main) => load(&main),
        None => Ok(None),
    }
}

/// The unit prefixes that make a process part of a job. A debug build under `JOBRS_TEST_UNITS` counts test units only, so the
/// test suite can itself run as a job; a release build ignores the variable.
fn job_unit_prefixes(ctx: &Ctx) -> Res<Vec<String>> {
    if cfg!(debug_assertions) && ctx.test_units {
        let own = test_prefix()?;
        Ok(if own == TEST_PREFIX { vec![own] } else { vec![own, TEST_PREFIX.to_string()] })
    } else {
        Ok(vec!["job-".to_string(), TEST_PREFIX.to_string()])
    }
}

/// The job unit named in the text of `/proc/<pid>/cgroup`, if any.
fn job_unit_in<'a>(cgroup: &'a str, prefixes: &[impl AsRef<str>]) -> Option<&'a str> {
    cgroup.lines().flat_map(|l| l.split('/')).find(|part| {
        part.strip_suffix(".service").is_some_and(|unit| prefixes.iter().any(|p| unit.strip_prefix(p.as_ref()).is_some_and(is_job_id)))
    })
}

/// Why a scoring run may not start here, or None: inside a job, the fit that runs could start one and read what the lockout
/// hides from it. A job is known by `JOB_ID` and, on Linux, by the unit its processes are in, which unsetting `JOB_ID` does not change.
pub fn scoring_inside_job(ctx: &Ctx) -> Res<Option<String>> {
    let refusal = |how: String| Ok(Some(format!("a scoring run may not start inside another job ({how}): start it at top level")));
    if let Some(id) = crate::core::config::real_env("JOB_ID").filter(|i| is_job_id(i)) {
        return refusal(format!("JOB_ID {id}"));
    }
    if cfg!(target_os = "linux") {
        let path = Path::new("/proc/self/cgroup");
        let text = std::fs::read_to_string(path).map_err(|e| crate::core::Error::io("read", path, e))?;
        if let Some(unit) = job_unit_in(&text, &job_unit_prefixes(ctx)?) {
            return refusal(format!("in the unit {unit}"));
        }
    }
    Ok(None)
}

/// The lockout of a job in `cwd`. `Ok(None)`: none (no rule configured, or a `--score` job). `Err(text)`: the job may not run,
/// because this back-end cannot hide the folders or git would give out what they hold. A rule that is set but cannot be read
/// is an error for every job.
pub fn lockout_of(ctx: &Ctx, cwd: &Path, score: bool, allowed: bool) -> Res<Result<Option<lockout::Found>, String>> {
    let Some(file) = &ctx.cfg.sealed_rule else { return Ok(Ok(None)) };
    let rule = lockout::Rule::load(file)?;
    if score {
        return Ok(Ok(None));
    }
    let found = match lockout::search(&rule, &ctx.cfg.project_roots, &ctx.home, cwd)? {
        Ok(found) => found,
        Err(refused) => return Ok(Err(refused)),
    };
    // outside any project nothing is hidden: the record's sealed_note says so; no line on stderr, which every such job would print
    if !found.folders.is_empty() && ctx.be()?.kind() == "posix" {
        let list = found.folders.join(", ");
        if !allowed {
            return Ok(Err(format!("this machine runs jobs without systemd, so it cannot hide sealed folders from a job: {list}. Pass --score for a scoring run, or --allow-sealed-readable to let the job read them.")));
        }
        eprintln!("job run: warning: --allow-sealed-readable: this job can read the sealed folders {list}");
    } else if allowed && !found.folders.is_empty() {
        eprintln!("job run: --allow-sealed-readable has no effect here: the sealed folders are hidden from the job");
    }
    Ok(Ok(Some(found)))
}

/// The folder `given` names, seen from `cwd`, as `check` accepts it (`SealedDir::existing`, `to_make` or `named`).
pub fn sealed_dir(cwd: &Path, given: &str, check: fn(PathBuf) -> Result<SealedDir, String>) -> Result<SealedDir, String> {
    if given.is_empty() {
        return Err("an empty name is no folder".into());
    }
    let path = resolve(&cwd.join(given)).map_err(|e| match e {
        Fail::Msg(m) => m,
        other => format!("{other:?}"),
    })?;
    check(path)
}

/// Check `--step id` against the tree [`find_tree`] gives for `cwd`.
fn served_step(id: &str, cwd: &Path) -> Res<ServedStep> {
    if id == NO_STEP {
        return Ok(ServedStep { id: id.into(), short: None, tree: None });
    }
    let Some((dir, found)) = find_tree(cwd)? else {
        return die(format!("job run: no {} in {} or any folder above it, so only --step {NO_STEP} works here", tree::FILE, cwd.display()));
    };
    let Some(step) = found.step(id) else {
        let mut ids: Vec<&str> = found.steps.iter().map(|s| s.id()).collect();
        ids.sort_by_key(|s| (edit_distance(id, s), *s));
        ids.truncate(CLOSEST_STEPS);
        return die(format!("job run: no step {id:?} in {}; closest: {} (job step list shows all), or --step {NO_STEP}", dir.join(tree::FILE).display(), ids.join(", ")));
    };
    if step.text("state") == Some("dead") {
        return die(format!("job run: step {id} is dead; name a live step or {NO_STEP}"));
    }
    let tree = super::facts::checkout(&dir)?.display().to_string();
    Ok(ServedStep { id: id.into(), short: Some(step.text("short").expect("a parsed step has a short label").into()), tree: Some(tree) })
}

/// The folder a run's files are its own in: the git checkout `cwd` is in, else the first folder below a project root, else `cwd`.
fn project_folder(ctx: &Ctx, cwd: &Path) -> Res<PathBuf> {
    let mut git = std::process::Command::new("git");
    git.arg("-C").arg(cwd).args(["rev-parse", "--show-toplevel"]).env_remove("GIT_DIR").env_remove("GIT_WORK_TREE");
    let o = git.output().map_err(|e| Fail::Msg(format!("job run: cannot run git: {e}")))?;
    if o.status.success() {
        return resolve(Path::new(String::from_utf8_lossy(&o.stdout).trim_end_matches('\n')));
    }
    // fallback: a folder under no project root has no folder below one
    let below = ctx.cfg.project_roots.iter().find_map(|r| cwd.strip_prefix(r).ok().and_then(|x| x.components().next()).map(|c| r.join(c)));
    // fallback: a folder outside every project root is a project of its own
    resolve(&below.unwrap_or_else(|| cwd.to_path_buf()))
}

/// The review `--review given` names, checked against this run (`run::review`).
fn checked_review(ctx: &Ctx, p: &Parsed, given: &str, cmd: &str, cwd: &Path, step: &str, on: bool) -> Res<review::Review> {
    let file = match given.strip_prefix("~/") {
        Some(rest) => ctx.home.join(rest),
        None => current_dir()?.join(given),
    };
    if file.is_file() {
        return die(format!("job run: --review takes the id of the reviewing agent, not a file ({given}): start a fresh reviewing agent whose first prompt names this step and the script, and pass --review AGENT_ID once it has reported."));
    }
    // of an --on run, `cmd` is still the command as given: the ssh call is made from it later
    let commit = if on { Some(on::resolve_code(cwd, p.val("code").filter(|c| !c.is_empty()))?) } else { None };
    let session = crate::core::config::real_env("CLAUDE_CODE_SESSION_ID");
    gated_review(ctx, given, &Submitted { cmd, cwd, step, commit: commit.as_deref(), session }).map_err(|e| Fail::Msg(format!("job run: {e}")))
}

/// The run a review is asked of, as it is registered.
pub struct Submitted<'a> {
    /// The command as given, not the ssh call of an `--on` run.
    pub cmd: &'a str,
    pub cwd: &'a Path,
    pub step: &'a str,
    /// `--on`: the commit the machine runs.
    pub commit: Option<&'a str>,
    pub session: Option<String>,
}

/// The review by agent `given` of the run `s`: the gate of `job run` and of `job again`.
pub fn gated_review(ctx: &Ctx, given: &str, s: &Submitted) -> Result<review::Review, String> {
    let folder = project_folder(ctx, s.cwd).map_err(|e| match e {
        Fail::Msg(m) => m,
        other => format!("{other:?}"),
    })?;
    let Some(files) = progcheck::tied(s.cmd, s.cwd, &folder) else {
        return Err("this command runs no script file a review can be tied to: name the script as a file of the project (not text given to -c)".into());
    };
    let run = review::Run { step: s.step, files, folder: &folder, commit: s.commit.map(|c| (s.cwd, c)), session: s.session.clone() };
    review::gate(&Places::from_config(&ctx.cfg, &ctx.home), given, &run)
}

/// `(n, last reason)` when this same command in this folder ended `failed` within a minute of starting at least 3 times in the
/// last hour; only records written in the window are read.
fn retry_guard(ctx: &Ctx, cmd: &str, cwd: &Path, on: Option<&str>) -> Res<Option<(usize, String)>> {
    let now = when::now();
    let rd = match std::fs::read_dir(ctx.state.jobs_dir()) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crate::core::Error::io("list", &ctx.state.jobs_dir(), e).into()),
    };
    let mut hits: Vec<(f64, JobRecord)> = Vec::new();
    for e in rd {
        let e = e.map_err(|e| crate::core::Error::io("list", &ctx.state.jobs_dir(), e))?;
        if !e.file_name().to_string_lossy().ends_with(".json") {
            continue;
        }
        let Some(md) = crate::core::fallback::gone(e.metadata(), "retry guard", &e.path()) else { continue };
        // fallback: a file whose age cannot be read counts as infinitely old, as Python os.stat failing in its caller
        let age = md.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| now - d.as_secs_f64()).unwrap_or(f64::MAX);
        if age > RETRY_WINDOW_S + 60.0 {
            continue; // a record is last written when the job ends
        }
        let Some(text) = crate::core::fallback::gone(std::fs::read_to_string(e.path()), "retry guard", &e.path()) else { continue };
        let r = match JobRecord::parse(&text) {
            Ok(r) => r,
            Err(err) => {
                // the guard is advice only: a damaged record cannot count as a failed run, and is named once
                crate::core::fallback::used_once(&e.path().display().to_string(), "retry guard", format!("{}: {err}", e.path().display()), "skipping the record");
                continue;
            }
        };
        // an --on job's `cmd` is the ssh call; the command the user gave is `run_cmd`
        let theirs = if on.is_some() { r.str("run_cmd") } else { r.str("cmd") };
        if !JobState::ended_nonzero(r.state()) || theirs != Some(cmd) || r.str("on") != on || r.str("cwd") != Some(&cwd.display().to_string()) {
            continue;
        }
        if let (Some(st), Some(en)) = (r.f64("started").filter(|x| *x != 0.0), r.f64("ended").filter(|x| *x != 0.0)) {
            if now - en < RETRY_WINDOW_S && en - st < RETRY_FAST_S {
                hits.push((en, r));
            }
        }
    }
    if hits.len() < RETRY_FAILS {
        return Ok(None);
    }
    let last = hits.iter().max_by(|a, b| a.0.total_cmp(&b.0)).expect("not empty");
    let reason = failure_of(ctx, &last.1)?.0;
    Ok(Some((hits.len(), if reason.is_empty() { "see its log".into() } else { reason })))
}

/// One warning line for `job run`, or None: `--mem` below the largest held peak of the same command and directory, or no `--mem`
/// and no earlier run. Advice only.
pub fn mem_submit_hint(rec: &JobRecord, jobs: &[JobRecord], rule: memcheck::SizeRule, ceiling: Option<memcheck::MemCeiling>) -> Option<String> {
    let limit = memcheck::mem_limit(rec);
    let runs = memcheck::runs(rec, jobs);
    if let (Some(limit), false) = (limit, runs.is_empty()) {
        if let (Some(peak), winner) = memcheck::sized_by(memcheck::FallbackUse::Hint, &runs, ceiling, |n| n.bytes, |n| n.filter(|n| limit < *n)) {
            let advised = suggest_within(peak, ceiling);
            // a cap just above --mem rounds down to no more than it: then there is no size to advise
            let had = if winner.is_some_and(|w| w.source == memcheck::NeedSource::HeldPeak) { "held" } else { "peaked at" };
            let consider = match ceiling {
                Some(memcheck::MemCeiling(c)) if peak > c => format!("; this job {had} {}, so it can never fit under the {} cap", gb(peak), gb(c)),
                _ if advised.bytes() > limit => format!("; consider --mem {}", advised.text()),
                // fallback: a cap just above --mem leaves no size to advise
                _ => String::new(),
            };
            return Some(format!(
                "warning: --mem {} is below the largest peak of this command in this directory ({}, last {} run{}); the job may be killed{consider}",
                // fallback: a past run without a memory limit has none to show
                rec.str("mem_limit").unwrap_or(""),
                gb(peak),
                runs.len(),
                if runs.len() > 1 { "s" } else { "" },
            ));
        }
    }
    if limit.is_none() && runs.is_empty() && memcheck::reservation_why(rec, jobs, rule, ceiling).is_none() {
        let (guess, kind) = if rec.bool("gpu") == Some(true) { (memcheck::NEED_GPU_DEFAULT, " for a GPU job") } else { (memcheck::NEED_DEFAULT, "") };
        return Some(format!(
            "warning: no --mem and no earlier run of this command in this directory, so memory is only the {} default guess{kind}; if the job needs more, pass --mem (e.g. --mem {})",
            gb(guess),
            suggest_within(guess, ceiling).text()
        ));
    }
    None
}

/// A new job id that has no record file and no env file yet. Call with `db.lock` held.
fn fresh_id(state: &crate::core::state::State) -> Res<String> {
    fresh_id_from(state, when::new_job_id)
}

fn fresh_id_from(state: &crate::core::state::State, mut next: impl FnMut() -> crate::core::Result<String>) -> Res<String> {
    for _ in 0..50 {
        let id = next()?;
        if !state.job_path(&id).exists() && !state.env_path(&id).exists() {
            return Ok(id);
        }
    }
    die("job run: cannot find an unused job id after 50 tries")
}

/// Check a `job run` request and write the job's record and environment file (state `held` with `--hold`, else `starting`).
/// Returns the record and how the project was inferred. Starts nothing.
pub fn register(ctx: &Ctx, p: &Parsed) -> Res<(JobRecord, Option<String>)> {
    let words = p.pos.clone();
    if words.is_empty() {
        return die("job run: no command (put it after --)");
    }
    if p.flag("expect_fail") && !p.flag("check") {
        return die("job run: --expect-fail needs --check (only a check can say no)");
    }
    if p.flag("score") {
        if let Some(why) = scoring_inside_job(ctx)? {
            return die(format!("job run: {why}"));
        }
    }
    let (score_given, make_given) = (p.all("sealed"), p.all("sealed_make"));
    let names_folder = !score_given.is_empty() || !make_given.is_empty();
    if p.flag("score") && !names_folder {
        return die("job run: --score needs --sealed DIR or --sealed-make DIR (both repeatable): the held-out folder it scores against or generates");
    }
    if !p.flag("score") && names_folder {
        return die("job run: --sealed and --sealed-make only go with --score");
    }
    let why = p.val("why").map(str::trim).filter(|w| !w.is_empty()).map(String::from);
    let Some(why) = why else { return die("job run: --why \"what this run is for\" is required") };
    let bad = plain_problems(&why);
    if !bad.is_empty() {
        eprintln!("job: --why should say in plain words what the run is for (it shows on the dashboard); found: {}", bad.join(", "));
    }
    let (step_flag, eta) = (p.val("step").filter(|s| !s.is_empty()), p.val("eta").filter(|e| !e.is_empty()));
    // a script of a running job was registered with that job's step and time: its own `job run` calls need not repeat them
    let parent = match (step_flag, eta) {
        (Some(_), Some(_)) => None,
        _ => match caller(ctx)? {
            Caller::Job(r) => Some(r),
            Caller::Outside(note) => {
                let missing = if step_flag.is_none() {
                    "--step ID is required: the id of the step in this project's plan/tree.jsonl this run serves (job step list), or --step none"
                } else {
                    "--eta is required, like 40m or 1h30m"
                };
                return die(format!("job run: {missing}{note}"));
            }
        },
    };
    let mut slots: Vec<String> = vec![];
    for name in p.all("slot") {
        if !ctx.cfg.slots.keys().any(|k| k.as_str() == name) {
            return die(format!("job run: --slot: {}", crate::run::slots::unknown(&name, &ctx.cfg.slots)));
        }
        if slots.contains(&name) {
            return die(format!("job run: --slot {name} is given twice; a job holds one slot of a name"));
        }
        slots.push(name);
    }
    let mem = p.val("mem").map(String::from);
    if let Some(m) = mem.as_deref().filter(|m| !m.is_empty()) {
        if let Err(e) = JobMem::parse(m) {
            return die(format!("job run: {e}"));
        }
    }
    let disk = match p.val("disk").filter(|d| !d.is_empty()) {
        Some(d) => match typed_size("--disk", d) {
            Ok(n) if n > 0 => Some(n),
            // fallback: none taken: both arms stop the run, a forgotten unit with its own advice
            Err(e) if crate::core::units::parse_size(d).is_ok() => return die(format!("job run: {e}")),
            _ => return die("job run: --disk like 20G (K, M, G or T)"),
        },
        None => None,
    };
    let eta_s = eta.and_then(eta_seconds);
    if let (Some(e), None) = (eta, eta_s) {
        // an eta the tool cannot read would switch off the 2-hour review gate and the late and stuck checks
        return die(format!("job run: --eta like 40m, 1h45m or 1.5h, not {}", py_repr(e)));
    }
    // fallback: --nice is optional; 10 is its documented default
    let nice = p.int("nice").unwrap_or(10);
    if !(0..=19).contains(&nice) {
        return die("job run: --nice must be 0..19 (user services cannot raise priority)");
    }
    let (hold, gpu) = (p.flag("hold"), p.flag("gpu"));
    let on_name = p.val("on").filter(|o| !o.is_empty()).map(String::from);
    if on_name.is_none() && (p.val("code").is_some() || p.val("fetch_to").is_some() || p.flag("share") || p.val("gpu_mem").is_some()) {
        return die("job run: --code, --fetch-to, --share and --gpu-mem only go with --on MACHINE");
    }
    if on_name.is_some() && p.flag("here") {
        return die("job run: --here and --on contradict: one keeps the job on this PC, the other runs it on a machine");
    }
    if p.flag("auto_ok") && gpu && on_name.is_some() {
        return die("job run: --auto-ok does not go with --gpu and --on: a GPU run on a shared machine starts only with your OK");
    }
    // the machine's limits refuse the job here, before the retry guard and any ssh call
    let machine = match &on_name {
        Some(name) => {
            let m = on::machine_for(&ctx.cfg.machines_file, &ctx.cfg.never_on, name)?;
            let pick = on::check_asks(&m, gpu, p.val("gpu_mem"), p.int("threads").filter(|t| *t != 0))?;
            Some((m, pick))
        }
        None => None,
    };
    let desk = p.flag("desk");
    if (desk || p.val("does").is_some() || p.val("risk").is_some()) && !(desk && hold) {
        return die("job run: --desk, --does and --risk go together, with --hold: a desk command waits for the user's tap");
    }
    if desk && (p.flag("auto_ok") || !p.all("after").is_empty() || on_name.is_some()) {
        return die("job run: a desk command starts only by the user's tap, alone and on this PC: no --auto-ok, --after or --on");
    }
    if (p.flag("needs_ok") || p.flag("auto_ok")) && !hold {
        return die("job run: --auto-ok and --needs-ok only go with --hold");
    }
    if p.flag("auto_ok") {
        let Some(s) = eta_s else { return die("job run: --auto-ok needs an --eta (a run that may start by itself must say how long it takes)") };
        if s > AUTO_OK_MAX_ETA_S {
            return die("job run: --auto-ok is only for runs of 1 hour or less; this --eta is longer");
        }
    }
    let queue = p.flag("queue");
    if queue && p.flag("force_mem") {
        return die("job run: --queue and --force-mem contradict: one waits for memory, the other starts without it");
    }
    let (out_given, disk_given) = (p.val("out").filter(|o| !o.is_empty()), p.val("disk").filter(|d| !d.is_empty()));
    if hold && !(out_given.is_some() && disk_given.is_some()) {
        let missing: Vec<&str> = [("--out PATH", out_given), ("--disk 20G", disk_given)].iter().filter(|(_, v)| v.is_none()).map(|(f, _)| *f).collect();
        eprintln!("job: a held job should say where its output goes and how much disk it needs: add {}. Registered anyway.", missing.join(" and "));
    }
    let cmd = if words.len() == 1 { words[0].clone() } else { shlex_join(&words) };
    let cwd_arg = match p.val("cwd").filter(|c| !c.is_empty()) {
        Some(c) => c.to_string(),
        None => current_dir()?.display().to_string(),
    };
    let cwd = resolve_cwd(ctx, Path::new(&cwd_arg))?;
    if !cwd.is_dir() {
        return die(format!("job run: no such directory {}", cwd.display()));
    }
    let folders = |option: &str, given: &[String], check: fn(PathBuf) -> Result<SealedDir, String>| -> Res<Vec<String>> {
        let mut dirs: Vec<String> = Vec::new();
        for g in given {
            let dir = sealed_dir(&cwd, g, check).map_err(|e| Fail::Msg(format!("job run: {option} {e}")))?;
            let dir = dir.path().display().to_string();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        Ok(dirs)
    };
    let sealed_dirs = folders("--sealed", &score_given, SealedDir::existing)?;
    let make_dirs = folders("--sealed-make", &make_given, SealedDir::to_make)?;
    if let Some(dir) = sealed_dirs.iter().find(|d| make_dirs.contains(d)) {
        return die(format!("job run: {dir} cannot be both scored and generated by one run: name it in --sealed or --sealed-make"));
    }
    let force_disk = p.flag("force_disk");
    if !force_disk && on_name.is_none() {
        if let Some(low) = diskfloor::low(&ctx.cfg, &cwd)? {
            ctx.state.log_refusal("run", None, None, &low.why());
            return die(format!("job run: refused: {}.", low.why()));
        }
    }
    // `step_from` is set when the step is the calling job's, which its record holds already checked
    let (step, step_from) = match (step_flag, &parent) {
        (Some(id), _) => (served_step(id, &cwd)?, None),
        (None, Some(job)) => {
            // fallback: a job registered before steps has none, and its scripts' runs must not break: they serve none
            let id = job.str("step").unwrap_or(NO_STEP).to_string();
            (ServedStep { id, short: job.str("step_short").map(String::from), tree: job.str("step_tree").map(String::from) }, Some(format!("parent {}", job.id())))
        }
        (None, None) => unreachable!("a run with no --step and no parent job was refused above"),
    };
    if !p.flag("retry") {
        if let Some((n, last)) = retry_guard(ctx, &cmd, &cwd, on_name.as_deref())? {
            eprintln!("job: this command failed within a minute {n} times in the last hour (last: {last}). Fix the cause first, or add --retry to run it anyway.");
            return Err(Fail::Code(2));
        }
    }
    let given = p.val("review").filter(|r| !r.is_empty());
    let long = eta_s.is_some_and(|s| s > review::LONG.as_secs_f64());
    // before any ssh call, like every other refusal
    let reviewed = match given {
        Some(given) => match checked_review(ctx, p, given, &cmd, &cwd, &step.id, on_name.is_some()) {
            Ok(r) => Some(serde_json::to_value(r).map_err(|e| Fail::Msg(format!("job run: cannot store the review: {e}")))?),
            // a run of 2 hours or less needs no review: one that fails the checks is kept as unchecked
            Err(Fail::Msg(why)) if !long => {
                eprintln!("job run: warning: the review is not checked (this run needs none): {}", why.trim_start_matches("job run: "));
                Some(Value::String(format!("unchecked: {given}")))
            }
            Err(e) => return Err(e),
        },
        None if long => return die(format!("job run: a run over 2 hours needs an independent review of it: start a fresh reviewing agent whose first prompt names step {} and the script, and whose report has `Run verdict ({0}, SCRIPT): go` as its last line (SCRIPT: its path from the project folder); pass --review AGENT_ID once it has reported (the `delegation` skill).", step.id)),
        None => None,
    };
    let (project, how) = match p.val("project").filter(|x| !x.is_empty()) {
        Some(x) => (x.to_string(), None),
        None => infer_project(ctx, &cmd, &cwd)?,
    };
    let by = who_am_i(p.val("by"));
    let out = p.val("out").filter(|o| !o.is_empty()).map(|o| {
        let ex = if let Some(rest) = o.strip_prefix("~/") { ctx.home.join(rest).display().to_string() } else { o.to_string() };
        if ex.starts_with('/') {
            normpath(&ex)
        } else {
            normpath(&format!("{}/{ex}", cwd.display()))
        }
    });
    // Every job may use the whole machine (less the reserve); the kernel's per-project fair share decides who gets the cores.
    if p.int("threads").is_some_and(|t| t < 0 || t > i64::from(u32::MAX)) {
        // fallback: message text only; the value was just checked below 1
        return die(format!("job run: --threads must be 1 or more (0 means the default), not {}", p.int("threads").unwrap_or(0)));
    }
    let threads = match p.int("threads").filter(|t| *t != 0) {
        Some(t) => t,
        None => i64::from(platform::budget_here(ctx.cfg.reserve_threads, ctx.cfg.host_reserve)?),
    };
    let mut on_rec: Vec<(&str, Value)> = Vec::new();
    let mut cmd = cmd;
    let mut threads = threads;
    // this machine's reserve: a job on another machine takes that machine's threads (below)
    if on_name.is_none() {
        // checked above: 0 or more
        if let Some(max) = platform::lowered_for_host(threads.unsigned_abs(), ctx.cfg.host_reserve)? {
            threads = i64::from(max);
        }
    }
    if let (Some(name), Some((m, pick))) = (&on_name, machine) {
        let commit = on::resolve_code(&cwd, p.val("code").filter(|c| !c.is_empty()))?;
        on::check_words(&cwd, &commit, &words)?;
        let program = progcheck::remote_program(&words);
        let on::Prepared { code: code_dir, env: env_dir, threads: m_threads, note } = on::prepare_code(&["ssh"], &m, &cwd, &commit, &words, program.as_ref())?;
        eprintln!("job run --on: {note}");
        // the machine's threads, not the PC's: half of them unless --threads or the machine's max_threads says
        let asked = p.int("threads").filter(|t| *t != 0).map(u32::try_from).transpose().map_err(|e| Fail::from(crate::core::Error::Other(format!("job run: --threads: {e}"))))?;
        threads = i64::from(on::threads_for(&m, m_threads, asked));
        let fetch_to = match p.val("fetch_to").filter(|d| !d.is_empty()) {
            Some(d) => {
                let ex = if let Some(rest) = d.strip_prefix("~/") { ctx.home.join(rest).display().to_string() } else { d.to_string() };
                Value::String(if ex.starts_with('/') { normpath(&ex) } else { normpath(&format!("{}/{ex}", current_dir()?.display())) })
            }
            None => Value::Null,
        };
        on_rec = vec![
            ("on", json!(name)),
            ("code", json!(commit)),
            ("code_dir", json!(code_dir)),
            ("share", json!(p.flag("share"))),
            ("fetch", json!(p.all("fetch"))),
            ("fetch_to", fetch_to),
            ("run_cmd", json!(cmd)),
        ];
        if gpu {
            // the machine's GPU, not the PC's: the record's `gpu` (the PC's GPU queue) stays false
            on_rec.push(("on_gpu", json!(true)));
        }
        cmd = on::remote_command(&m, &code_dir, &project, threads as u32, &words, 5, &on::Asks { env: Some(&env_dir), commit: Some(&commit), pick, disk, score: p.flag("score"), alive: ctx.cfg.ssh_alive });
    }
    let mut after: Vec<String> = Vec::new();
    for key in p.all("after") {
        let dep = ctx.find(&key)?;
        if after.iter().any(|a| a == dep.id()) {
            continue;
        }
        if hold && dep.state() == "done" {
            continue; // already satisfied; pruning it later must not break the chain
        }
        after.push(dep.id().to_string());
    }
    if on_name.is_none() {
        // a program given by path may be what a job this one waits for builds
        let mut built_later = false;
        for dep in &after {
            built_later |= ctx.find(dep)?.state() != "done";
        }
        let path = job_path(crate::core::config::real_env("PATH").as_deref(), &ctx.home);
        if let Some(why) = progcheck::refusal(&cmd, &path, &cwd, &ctx.home, built_later)? {
            return die(format!("job run: refused: {why}"));
        }
    }
    // fallback: --name is optional; the name derives from the command
    let name = p.val("name").filter(|n| !n.is_empty()).map(String::from).unwrap_or_else(|| match on_rec.iter().find(|(k, _)| *k == "run_cmd") {
        Some((_, Value::String(c))) => job_name(c),
        _ => job_name(&cmd),
    });
    let force_mem = p.flag("force_mem");
    let be = ctx.be()?;
    let probe = JobRecord::from_value(json!({"id": "probe", "state": "starting", "name": name, "project": project, "mem_limit": mem, "cmd": cmd, "cwd": cwd.display().to_string(), "on": on_name, "queue": queue}))?;
    let jobs = ctx.jobs()?;
    let reading = memcheck::reading(be, &jobs)?;
    let (bytes, sized, source) = memcheck::need_from(&probe, &jobs, memcheck::SizeRule::of(&ctx.cfg), reading.ceiling());
    let need = (bytes, sized);
    let log_refused = || memlog::decision(&ctx.state, memlog::Limits::of(&ctx.cfg), be, &jobs, &reading, &probe, (bytes, source), None, memlog::Outcome::Refused, memlog::Via::Run, None, None);
    if let Some(never) = memcheck::never(&reading, &probe, &need) {
        log_refused();
        ctx.state.log_refusal("run", Some(project.as_str()), None, &never);
        return die(format!("job run: refused: {never}."));
    }
    if !hold && after.is_empty() && !(gpu && on_name.is_none()) && !force_mem && !queue {
        // a queued job (--after, --gpu, --queue) waits for memory instead
        let kept = memcheck::kept(&jobs, "", when::now(), &|cg| crate::run::cgroup::held_or_gone(cg, be.cgroup_held(cg)));
        if let Some(why) = memcheck::problem(&probe, &reading, &need, kept) {
            log_refused();
            ctx.state.log_refusal("run", Some(project.as_str()), None, &why);
            return die(format!("job run: refused: {why}. Retry later, or add --queue to start it when there is room, --hold or --after ID to register it, or --force-mem to start anyway."));
        }
    }
    if let Some(over) = memcheck::over_ask(&probe, &jobs) {
        eprintln!("{}", over.line());
        // one line a time it is said, so how often it fires can be counted; a log that cannot be written stops no job
        let line = json!({"t": when::now(), "project": project, "name": name, "asked": over.asked, "peak": over.peak.0, "runs": over.runs, "enough": over.enough});
        if let Err(e) = crate::core::state::append(&ctx.state.dir().join("mem_over_ask.jsonl"), format!("{line}\n").as_bytes()) {
            crate::core::fallback::used("count of --mem asks over twice the past peak", e, "the line on stderr alone");
        }
    }
    let allow_readable = p.flag("allow_sealed_readable");
    // No `sealed_rule` is a setting (the lockout is off), not a fault: no warning, which every job would print.
    let sealed = match lockout_of(ctx, &cwd, p.flag("score"), allow_readable)? {
        Ok(found) => found,
        Err(refused) => {
            ctx.state.log_refusal("run", Some(project.as_str()), None, &refused);
            return die(format!("job run: refused: {refused}"));
        }
    };
    let code = CodeState::of_job(on_rec.iter().find(|(k, _)| *k == "code").and_then(|(_, v)| v.as_str()), &cwd, None);
    if let Some(warning) = code.warning() {
        eprintln!("{warning}");
    }
    // every refusal is behind: the job is made, so a reserve that left it only the clamped 1 thread is reported now
    if on_name.is_none() && p.int("threads").is_none_or(|t| t == 0) {
        platform::default_threads(ctx.cfg.reserve_threads, ctx.cfg.host_reserve)?;
    }
    ctx.state.ensure_dirs()?;
    let hook = ensure_pyhook(&ctx.state)?;
    // Ids are minute-and-second plus 16 random bits, so they repeat over a year: take one no record or env file holds, under
    // the lock that guards the write, so a repeat never overwrites another job.
    let g = ctx.state.lock_db()?;
    let id = fresh_id(&ctx.state)?;
    let base = std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()));
    let env = make_env(base, &id, &project, threads as u32, &ctx.home, &hook, Path::new("/run/WSL/1_interop").exists());
    ctx.state.write_env(&id, &if hold { scrub_env(&env) } else { env })?;
    let mut rec = JobRecord::from_value(json!({
        "id": id, "name": name, "name_set": p.val("name").is_some_and(|n| !n.is_empty()) || on_name.is_some(),
        "project": project, "by": by, "session": crate::core::config::real_env("CLAUDE_CODE_SESSION_ID"),
        "why": why, "eta": eta, "cmd": cmd, "cwd": cwd.display().to_string(), "gpu": gpu && on_name.is_none(), "threads": threads,
        "mem_limit": mem, "nice": nice, "after": after, "state": if hold { "held" } else { "starting" },
        "submitted": when::now(), "log": ctx.state.log_path(&id).display().to_string(), "slice": ctx.slice_for(&project),
    }))?;
    stamp(&mut rec, be); // which implementation's units run this job; only that one may mark or stop it
    rec.set("step", step.id);
    if !slots.is_empty() {
        rec.set(crate::run::slots::ASK_KEY, slots);
    }
    code.write(&mut rec);
    if let Some(tree) = step.tree {
        rec.set("step_tree", tree);
    }
    if let Some(short) = step.short {
        rec.set("step_short", short);
    }
    if let Some(from) = step_from {
        rec.set("step_from", from);
    }
    if let Some(o) = out {
        rec.set("out", o);
    }
    for (k, v) in on_rec {
        rec.set(k, v);
    }
    if force_mem {
        rec.set("force_mem", true);
    }
    if queue {
        rec.set("queue", true);
    }
    if force_disk {
        rec.set(diskfloor::FORCE_KEY, true);
    }
    if p.flag("check") {
        rec.set("check", true);
    }
    if p.flag("expect_fail") {
        rec.set(EXPECT_FAIL_KEY, true);
    }
    if p.flag("score") {
        rec.set("score", true);
        for (key, dirs) in [(sealstat::DIRS_KEY, &sealed_dirs), (sealstat::MAKE_KEY, &make_dirs)] {
            if !dirs.is_empty() {
                rec.set(key, json!(dirs));
            }
        }
    }
    for k in ["here", "timing"] {
        if p.flag(k) {
            rec.set(k, true);
        }
    }
    // what a job here would bring back if it moved (`notmoved`); an --on job's `fetch` is among `on_rec`
    if on_name.is_none() && !p.all("fetch").is_empty() {
        rec.set("fetch", json!(p.all("fetch")));
    }
    if let Some(found) = sealed {
        rec.set(lockout::HIDDEN, json!(found.folders));
        if let Some(note) = found.note {
            rec.set(lockout::NOTE_KEY, note);
        }
    }
    if allow_readable {
        rec.set(lockout::ALLOWED, true);
    }
    rec.set(review::GATED, true);
    if let Some(r) = reviewed {
        rec.set("review", r);
    }
    if let Some(d) = disk {
        rec.set("disk", d);
    }
    if desk {
        // fallback: a text left out is empty, which the check refuses
        let made = crate::cmdcard::desk::texts(p.val("does").unwrap_or(""), p.val("risk").unwrap_or("")).and_then(|d| {
            rec.set(crate::cmdcard::desk::KEY, d);
            // the card this job would show: a command the card cannot show whole, or one for the user's own hands, is not filed
            crate::cmdcard::desk::card(&rec, &ctx.state)
        });
        if let Err(e) = made {
            // fallback: the refusal is what the filer reads; an environment file left behind is found by the job manager's own sweep
            if let Err(e2) = std::fs::remove_file(ctx.state.env_path(&id)) {
                eprintln!("job run --desk: the saved environment of the refused job could not be removed: {e2}");
            }
            return Err(Fail::Msg(format!("job run --desk: {e}")));
        }
    }
    if hold {
        rec.set("needs_ok", Value::Bool(!p.flag("auto_ok"))); // fails safe: a held job needs your OK unless --auto-ok
    } else {
        rec.set("boot_id", platform::boot_id()?);
    }
    ctx.state.write_job(&g, &mut rec)?;
    drop(g);
    // a held job or one with --after waits for its turn, not for this PC
    if !hold && after.is_empty() && on_name.is_none() {
        say_idle_cluster(ctx, p, &rec, &jobs);
    }
    if let Some(job) = &parent {
        let taken = match (step_flag, eta) {
            (None, None) => "--step and --eta taken from",
            (None, Some(_)) => "--step taken from",
            _ => "no --eta needed inside",
        };
        eprintln!("job run: {taken} job {}", job.id());
    }
    Ok((rec, how))
}

/// Name an idle cluster machine when the job just registered will wait for memory or the GPU here. `jobs` are the others.
/// The job is already registered, so nothing here stops it.
fn say_idle_cluster(ctx: &Ctx, p: &Parsed, rec: &JobRecord, jobs: &[JobRecord]) {
    let gpu = rec.bool("gpu") == Some(true);
    let ask = Ask {
        mem: memcheck::mem_limit(rec).map_or(idlenode::UNSTATED_ASK, memlog::Bytes), // fallback: no --mem is taken as the documented 4 GB ask
        gpu,
        // fallback: no --threads, or 0, asks no particular count of the machine
        threads: p.int("threads").and_then(|t| u32::try_from(t).ok()).filter(|t| *t > 0).map(Threads),
    };
    let now = UnixSecs(when::now());
    let nodes = idlenode::idle_now(&ctx.state, &ctx.cfg.machines_file, &ctx.cfg.never_on, now, &ask);
    if nodes.is_empty() {
        return;
    }
    match ctx.be().and_then(|be| Ok(memcheck::waits_at_start(be, rec, jobs, ctx.cfg.backfill, memcheck::SizeRule::of(&ctx.cfg))?)) {
        Ok(true) => idlenode::say(&ctx.state, rec.id(), WaitsFor::Memory, now, &nodes),
        // the PC's GPU runs one job at a time: any other live GPU job is ahead of this one
        Ok(false) if gpu && jobs.iter().any(|j| j.bool("gpu") == Some(true) && j.is_live()) => idlenode::say(&ctx.state, rec.id(), WaitsFor::Gpu, now, &nodes),
        Ok(false) => {}
        Err(e) => {
            crate::core::fallback::used("whether the job will wait here", format!("{e:?}"), "no cluster machine named");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_already_in_use_is_never_taken() {
        // Review finding: a repeated id overwrote another job's record.
        let st = crate::core::state::State::new(crate::core::testutil::scratch("fresh_id"));
        st.ensure_dirs().unwrap();
        let g = st.lock_db().unwrap();
        st.write_job(&g, &mut JobRecord::parse(r#"{"id":"1217-120000-aa01","state":"done"}"#).unwrap()).unwrap();
        st.write_env("1217-120000-aa02", &serde_json::Map::new()).unwrap();
        let mut ids = ["1217-120000-aa01", "1217-120000-aa02", "1217-120000-aa03"].into_iter();
        assert_eq!(fresh_id_from(&st, || Ok(ids.next().unwrap().to_string())).unwrap(), "1217-120000-aa03");
        let all_taken = fresh_id_from(&st, || Ok("1217-120000-aa01".to_string()));
        assert!(matches!(all_taken, Err(Fail::Msg(m)) if m.contains("unused job id")));
    }

    #[test]
    fn resolve_follows_links_in_the_part_that_exists() {
        // Python: Path('<d>/lnk/nope').resolve() == '<d>/real/nope' (lnk is a link to real); '<d>/lnk/../x' is '<d>/x' once lnk is followed
        let d = crate::core::testutil::scratch("resolve_links");
        let d = std::fs::canonicalize(&d).unwrap();
        std::fs::create_dir_all(d.join("real/sub")).unwrap();
        std::os::unix::fs::symlink(d.join("real/sub"), d.join("lnk")).unwrap();
        assert_eq!(resolve(&d.join("lnk/nope")).unwrap(), d.join("real/sub/nope"));
        assert_eq!(resolve(&d.join("lnk/../x")).unwrap(), d.join("real/x"));
        assert_eq!(resolve(&d.join("a/../b/./c")).unwrap(), d.join("b/c"));
        std::fs::write(d.join("file"), "x").unwrap();
        assert_eq!(resolve(&d.join("file/below")).unwrap(), d.join("file/below"), "below a file: kept as written");
        // an error other than "not there" is an error: a link loop
        std::os::unix::fs::symlink(d.join("loop"), d.join("loop")).unwrap();
        assert!(matches!(resolve(&d.join("loop/x")), Err(Fail::Msg(m)) if m.contains("cannot resolve")));
    }

    #[test]
    fn a_job_unit_is_told_from_the_cgroup() {
        // cgroup v2 lines as the kernel writes them (cgroups(7)): `0::<path>`
        let at = |unit: &str| format!("0::/user.slice/user-1000.slice/user@1000.service/jobs.slice/{unit}\n");
        let real = at("job-1217-120000-aa01.service");
        assert_eq!(job_unit_in(&real, &["job-", "jobrs-test-"]), Some("job-1217-120000-aa01.service"));
        assert_eq!(job_unit_in(&real, &["jobrs-test-"]), None);
        for other in ["job-serve.service", "jobapp-ab12-voice.service", "claude-go-1217.scope", "app.service"] {
            assert_eq!(job_unit_in(&at(other), &["job-", "jobrs-test-"]), None, "{other}");
        }
    }

    #[test]
    fn normpath_as_python() {
        assert_eq!(normpath("/a/b/../c//d/./e"), "/a/c/d/e");
        assert_eq!(normpath("/.."), "/");
        assert_eq!(normpath("a/../.."), "..");
        assert_eq!(normpath(""), ".");
    }

    #[test]
    fn mem_hint_words() {
        let j = |s: &str| JobRecord::parse(s).unwrap();
        let rec = j(r#"{"id":"n","state":"starting","cmd":"c","cwd":"/w","mem_limit":null}"#);
        let hint = mem_submit_hint(&rec, &[], memcheck::SizeRule::History, None).unwrap();
        assert_eq!(hint, "warning: no --mem and no earlier run of this command in this directory, so memory is only the 2.0 GB default guess; if the job needs more, pass --mem (e.g. --mem 3G)");
        let past = j(r#"{"id":"o","state":"done","cmd":"c","cwd":"/w","mem_peak":4294967296,"ended":5.0}"#);
        let small = j(r#"{"id":"n","state":"starting","cmd":"c","cwd":"/w","mem_limit":"1G"}"#);
        assert_eq!(
            mem_submit_hint(&small, std::slice::from_ref(&past), memcheck::SizeRule::History, None).unwrap(),
            "warning: --mem 1G is below the largest peak of this command in this directory (4.0 GB, last 1 run); the job may be killed; consider --mem 6G"
        );
        let fine = j(r#"{"id":"n","state":"starting","cmd":"c","cwd":"/w","mem_limit":"8G"}"#);
        assert_eq!(mem_submit_hint(&fine, &[past], memcheck::SizeRule::History, None), None);
        // history under the same name sizes the job, so it is not said to rest on the default guess
        let named = j(r#"{"id":"o","state":"done","cmd":"old","cwd":"/w","name":"gate","project":"p","held_peak":1000,"ended":5.0}"#);
        let new = j(r#"{"id":"n","state":"starting","cmd":"new","cwd":"/w","name":"gate","project":"p"}"#);
        assert_eq!(mem_submit_hint(&new, std::slice::from_ref(&named), memcheck::SizeRule::History, None), None);
        assert!(mem_submit_hint(&new, &[named], memcheck::SizeRule::Today, None).expect("a warning").contains("default guess"));
    }

    const G: u64 = 1 << 30;

    /// An ended run of the command of `asks` that held `held` at most and whose cgroup peaked at `peak`.
    fn ran(held: u64, peak: u64) -> JobRecord {
        JobRecord::from_value(serde_json::json!({"id": "o", "state": "done", "cmd": "c", "cwd": "/w", "held_peak": held, "mem_peak": peak, "ended": 5.0})).unwrap()
    }

    fn asks(mem: &str) -> JobRecord {
        JobRecord::from_value(serde_json::json!({"id": "n", "state": "starting", "cmd": "c", "cwd": "/w", "mem_limit": mem})).unwrap()
    }

    #[test]
    fn page_cache_does_not_raise_a_mem_warning() {
        // the daily audit's case: --mem 5G, mem_peak 5.37e9 (page cache at the limit), held_peak 3.07e9
        assert_eq!(mem_submit_hint(&asks("5G"), &[ran(3_070_000_000, 5_370_000_000)], memcheck::SizeRule::History, None), None);
    }

    #[test]
    fn a_hint_never_advises_above_the_cap() {
        let ceiling = Some(memcheck::MemCeiling(12 * G));
        let hint = mem_submit_hint(&asks("1G"), &[ran(10 * G, 10 * G)], memcheck::SizeRule::History, ceiling).unwrap();
        // 1.5 x 10 GB is 15G, above the 12 GB the machine admits
        assert!(hint.ends_with("; consider --mem 12G"), "{hint}");
        // the default guess: 1.5 x 2 GB is 3G, above a 2.5 GB cap
        let none = JobRecord::parse(r#"{"id":"n","state":"starting","cmd":"c","cwd":"/w"}"#).unwrap();
        let hint = mem_submit_hint(&none, &[], memcheck::SizeRule::History, Some(memcheck::MemCeiling(5 * G / 2))).unwrap();
        assert!(hint.ends_with("(e.g. --mem 2.5G)"), "{hint}");
    }

    #[test]
    fn the_hint_says_the_fallback_only_when_it_changes_the_hint() {
        use crate::core::fallback::own;
        let old = JobRecord::parse(r#"{"id":"s","state":"done","cmd":"c","cwd":"/w","mem_peak":2147483648,"ended":6.0}"#).unwrap();
        let said = own::said().len();
        // --mem 4G is above both the 1 GB held and the old record's 2 GB: no warning either way
        assert_eq!(mem_submit_hint(&asks("4G"), &[ran(G, G), old.clone()], memcheck::SizeRule::History, None), None);
        assert_eq!(own::said().len(), said);
        // --mem 1.5G: only the old record makes the warning
        assert!(mem_submit_hint(&asks("1.5G"), &[ran(G, G), old], memcheck::SizeRule::History, None).is_some());
        assert_eq!(own::said().len(), said + 1);
    }

    #[test]
    fn the_hint_says_a_held_need_above_the_cap_cannot_fit() {
        let hint = mem_submit_hint(&asks("1G"), &[ran(14 * G, 14 * G)], memcheck::SizeRule::History, Some(memcheck::MemCeiling(12 * G))).unwrap();
        assert!(hint.contains("(14.0 GB, last 1 run)") && hint.ends_with("; this job held 14.0 GB, so it can never fit under the 12.0 GB cap"), "{hint}");
        assert!(!hint.contains("consider --mem"), "{hint}");
    }

    #[test]
    fn the_hint_says_peaked_at_for_a_cgroup_peak() {
        // killed for memory, so sized by its cgroup peak, under a cap that is now smaller than that
        let run = JobRecord::parse(r#"{"id":"o","state":"failed","cmd":"c","cwd":"/w","cause":"out of memory","held_peak":1073741824,"mem_peak":15032385536,"ended":5.0}"#).unwrap();
        let hint = mem_submit_hint(&asks("1G"), &[run], memcheck::SizeRule::History, Some(memcheck::MemCeiling(12 * G))).unwrap();
        assert!(hint.ends_with("; this job peaked at 14.0 GB, so it can never fit under the 12.0 GB cap"), "{hint}");
    }
}
