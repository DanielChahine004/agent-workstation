//! Which code a job ran: `commit` and `dirty` in its record, `JOB_COMMIT` and `JOB_DIRTY` in its command's environment.
//! Read at registration and again as the command starts, which may be much later (a held or queued job).

use crate::core::record::JobRecord;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Output};

const NOT_A_REPOSITORY: &str = "not a git repository";

/// A full commit hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitId(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeState {
    /// `dirty`: tracked files differ from the commit, staged or not. Untracked files do not count.
    At { commit: CommitId, dirty: bool },
    /// The folder is in no git repository.
    NoRepository,
    /// git is missing or failed; the cause.
    Failed(String),
}

fn git(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    let mut c = Command::new("git");
    // answer for `cwd`, not for a repository a caller's hook points at, and leave the index as it is
    c.arg("-C").arg(cwd).args(args).env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE").env_remove("GIT_COMMON_DIR");
    c.env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    c.output().map_err(|e| format!("cannot run git: {e}"))
}

fn said(args: &[&str], o: &Output) -> String {
    format!("git {} failed ({}): {}", args.join(" "), o.status, String::from_utf8_lossy(&o.stderr).trim())
}

fn read_repository(cwd: &Path) -> Result<CodeState, String> {
    let head = ["rev-parse", "--verify", "HEAD^{commit}"];
    let o = git(cwd, &head)?;
    if !o.status.success() {
        if String::from_utf8_lossy(&o.stderr).contains(NOT_A_REPOSITORY) {
            return Ok(CodeState::NoRepository);
        }
        return Err(said(&head, &o));
    }
    let commit = CommitId(String::from_utf8_lossy(&o.stdout).trim().to_string());
    let status = ["status", "--porcelain", "--untracked-files=no"];
    let s = git(cwd, &status)?;
    if !s.status.success() {
        return Err(said(&status, &s));
    }
    Ok(CodeState::At { commit, dirty: !s.stdout.is_empty() })
}

impl CodeState {
    /// The code of a job: `pinned` is the commit of an `--on` job, which its machine runs from a clean copy; any other job
    /// runs what is in `cwd`.
    pub fn of_job(pinned: Option<&str>, cwd: &Path) -> CodeState {
        match pinned {
            Some(c) => CodeState::At { commit: CommitId(c.to_string()), dirty: false },
            None => read_repository(cwd).unwrap_or_else(|why| CodeState::Failed(why)), // fallback: kept as `Failed`, recorded and warned about
        }
    }

    /// The line to warn with when git could not say.
    pub fn warning(&self) -> Option<String> {
        match self {
            CodeState::Failed(why) => Some(format!("warning: job: no commit recorded: {why}")),
            CodeState::At { .. } | CodeState::NoRepository => None,
        }
    }

    pub fn write(&self, rec: &mut JobRecord) {
        let why = match self {
            CodeState::At { commit, dirty } => {
                rec.set("commit", commit.0.clone());
                rec.set("dirty", *dirty);
                rec.remove("commit_why");
                return;
            }
            CodeState::NoRepository => NOT_A_REPOSITORY,
            CodeState::Failed(why) => why,
        };
        rec.set("commit", Value::Null);
        rec.set("commit_why", why);
        rec.remove("dirty");
    }

    /// As [`CodeState::write`] when the command starts: the start value wins, and if HEAD moved since registration the
    /// record keeps the registered one too.
    pub fn write_at_start(&self, rec: &mut JobRecord) {
        let was = rec.get("commit").cloned();
        let was_dirty = rec.get("dirty").cloned();
        self.write(rec);
        if let Some(was) = was.filter(|w| Some(w) != rec.get("commit")) {
            rec.set("commit_submitted", was);
            // fallback: a registration without a commit had no `dirty`, stored as null
            rec.set("dirty_submitted", was_dirty.unwrap_or(Value::Null));
        }
    }

    /// Set `JOB_COMMIT` and `JOB_DIRTY`; without a commit neither is set, and one inherited from a calling job is removed.
    pub fn set_env(&self, env: &mut HashMap<String, String>) {
        match self {
            CodeState::At { commit, dirty } => {
                env.insert("JOB_COMMIT".into(), commit.0.clone());
                env.insert("JOB_DIRTY".into(), u8::from(*dirty).to_string());
            }
            CodeState::NoRepository | CodeState::Failed(_) => {
                env.remove("JOB_COMMIT");
                env.remove("JOB_DIRTY");
            }
        }
    }
}

/// The record's commit as `job show` prints it: seven characters, and `+ changes` when dirty. None without a commit.
pub fn short(rec: &JobRecord) -> Option<String> {
    let commit = rec.str("commit")?;
    // fallback: a hash shorter than seven characters is shown whole
    let head = commit.get(..7).unwrap_or(commit);
    Some(if rec.bool("dirty") == Some(true) { format!("{head} + changes") } else { head.to_string() })
}
