//! Which code a job ran: `commit` and `dirty` in its record, `JOB_COMMIT` and `JOB_DIRTY` in its command's environment.
//! Read at registration and again as the command starts, which may be much later (a held or queued job).

use super::proc;
use crate::core::record::JobRecord;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const NOT_A_REPOSITORY: &str = "not a git repository";
/// How git says that no folder up from here is a repository; a broken `.git` file or folder says something else.
const NONE_UP_FROM_HERE: &str = "not a git repository (or any";
/// The longest one git command may take, so that a hanging hook or disk does not keep a job from starting.
const GIT_LIMIT: Duration = Duration::from_secs(10);
/// `commit_read` of a record whose start read failed: `commit` and `dirty` are those of its registration.
const AT_REGISTRATION: &str = "registration";

/// A full commit hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitId(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeState {
    /// `dirty`: tracked files differ from the commit, staged or not (untracked files do not count); None when git could not
    /// say. `doubt`: what git said against its own answer.
    At { commit: CommitId, dirty: Option<bool>, doubt: Option<String> },
    /// The folder is in no git repository.
    NoRepository,
    /// git is missing or failed; the cause.
    Failed(String),
}

/// `git -C cwd args`, found on `path` (None: this process's PATH) and given up on after [`GIT_LIMIT`].
pub(crate) fn git(cwd: &Path, path: Option<&str>, args: &[&str]) -> Result<proc::Out, String> {
    let mut c = Command::new("git");
    // answer for `cwd`, not for a repository a caller's hook points at, and leave the index as it is
    c.arg("-C").arg(cwd).args(args).env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE").env_remove("GIT_COMMON_DIR");
    c.env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    if let Some(path) = path {
        c.env("PATH", path);
    }
    proc::run(&mut c, Some(GIT_LIMIT)).map_err(|e| format!("git {}: {e}", args.join(" ")))
}

fn said(args: &[&str], o: &proc::Out) -> String {
    // fallback: a git ended by a signal has no exit code
    let code = o.code.map_or_else(|| "killed".to_string(), |c| format!("exit {c}"));
    format!("git {} failed ({code}): {}", args.join(" "), o.stderr.trim())
}

/// Whether tracked files differ from HEAD, and what speaks against that answer.
fn read_dirty(cwd: &Path, path: Option<&str>) -> (Option<bool>, Option<String>) {
    let status = ["status", "--porcelain", "--untracked-files=no"];
    match git(cwd, path, &status) {
        Err(why) => (None, Some(why)),
        Ok(s) if !s.succeeded() => (None, Some(said(&status, &s))),
        Ok(s) => {
            let complaint = s.stderr.trim();
            let doubt = (!complaint.is_empty()).then(|| format!("git status warned: {complaint}"));
            // an empty list from a git that could not read everything is not "clean"
            let dirty = if !s.stdout.is_empty() { Some(true) } else { doubt.is_none().then_some(false) };
            (dirty, doubt)
        }
    }
}

fn read_repository(cwd: &Path, path: Option<&str>) -> Result<CodeState, String> {
    let head = ["rev-parse", "--verify", "HEAD^{commit}"];
    let o = git(cwd, path, &head)?;
    if !o.succeeded() {
        if o.stderr.contains(NONE_UP_FROM_HERE) {
            return Ok(CodeState::NoRepository);
        }
        return Err(said(&head, &o));
    }
    let commit = CommitId(o.stdout.trim().to_string());
    let (dirty, doubt) = read_dirty(cwd, path);
    Ok(CodeState::At { commit, dirty, doubt })
}

impl CodeState {
    /// The code of a job: `pinned` is the commit of an `--on` job, which its machine runs from a clean copy; any other job
    /// runs what is in `cwd`, read with the git on `path` (the job's PATH; None: this process's).
    pub fn of_job(pinned: Option<&str>, cwd: &Path, path: Option<&str>) -> CodeState {
        match pinned {
            Some(c) => CodeState::At { commit: CommitId(c.to_string()), dirty: Some(false), doubt: None },
            None => read_repository(cwd, path).unwrap_or_else(CodeState::Failed), // fallback: kept as `Failed`, recorded and warned about
        }
    }

    /// The line to warn with when git could not say.
    pub fn warning(&self) -> Option<String> {
        match self {
            CodeState::Failed(why) => Some(format!("warning: job: no commit recorded: {why}")),
            CodeState::At { doubt: Some(why), .. } => Some(format!("warning: job: commit recorded, with a doubt about its changes: {why}")),
            CodeState::At { doubt: None, .. } | CodeState::NoRepository => None,
        }
    }

    /// [`CodeState::warning`] for the start read, `rec` being the record [`CodeState::write_at_start`] wrote.
    pub fn warning_at_start(&self, rec: &JobRecord) -> Option<String> {
        match self {
            CodeState::Failed(why) if rec.str("commit_read") == Some(AT_REGISTRATION) => {
                Some(format!("warning: job: git failed as the job started, the commit read at registration is kept: {why}"))
            }
            _ => self.warning(),
        }
    }

    pub fn write(&self, rec: &mut JobRecord) {
        rec.remove("commit_read");
        let why = match self {
            CodeState::At { commit, dirty, doubt } => {
                rec.set("commit", commit.0.clone());
                // fallback: an unknown `dirty` is stored as null, its cause in `commit_why`
                rec.set("dirty", dirty.map_or(Value::Null, Value::Bool));
                match doubt {
                    Some(why) => rec.set("commit_why", why.clone()),
                    None => {
                        rec.remove("commit_why");
                    }
                }
                return;
            }
            CodeState::NoRepository => NOT_A_REPOSITORY,
            CodeState::Failed(why) => why,
        };
        rec.set("commit", Value::Null);
        rec.set("commit_why", why);
        rec.remove("dirty");
    }

    /// As [`CodeState::write`] when the command starts: the start value wins, and if the commit or `dirty` changed since
    /// registration the record keeps the registered ones too. A failed read erases nothing: the registered values stay,
    /// marked as such.
    pub fn write_at_start(&self, rec: &mut JobRecord) {
        if let CodeState::Failed(why) = self {
            if rec.str("commit").is_some() {
                rec.set("commit_why", why.clone());
                rec.set("commit_read", AT_REGISTRATION);
                return;
            }
        }
        let was = rec.get("commit").cloned();
        let was_dirty = rec.get("dirty").cloned();
        self.write(rec);
        if let Some(was) = was {
            if Some(&was) != rec.get("commit") || was_dirty.as_ref() != rec.get("dirty") {
                rec.set("commit_submitted", was);
                // fallback: a registration without a commit had no `dirty`, stored as null
                rec.set("dirty_submitted", was_dirty.unwrap_or(Value::Null));
            }
        }
    }
}

/// Set `JOB_COMMIT` and `JOB_DIRTY` from the stamped record; what the record does not know is not set, and one inherited from
/// a calling job is removed.
pub fn set_env(rec: &JobRecord, env: &mut HashMap<String, String>) {
    match rec.str("commit") {
        Some(c) => env.insert("JOB_COMMIT".into(), c.to_string()),
        None => env.remove("JOB_COMMIT"),
    };
    match rec.str("commit").and(rec.bool("dirty")) {
        Some(d) => env.insert("JOB_DIRTY".into(), u8::from(d).to_string()),
        None => env.remove("JOB_DIRTY"),
    };
}

/// The record's commit as `job show` prints it: seven characters, then what qualifies it. None without a commit.
pub fn short(rec: &JobRecord) -> Option<String> {
    let commit = rec.str("commit")?;
    // fallback: a hash shorter than seven characters is shown whole
    let mut text = commit.get(..7).unwrap_or(commit).to_string();
    match rec.bool("dirty") {
        Some(true) => text += " + changes",
        Some(false) => {}
        None => text += " (changes unknown)",
    }
    if rec.str("commit_read") == Some(AT_REGISTRATION) {
        text += " (read at registration)";
    }
    Some(text)
}
