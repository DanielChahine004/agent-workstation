//! The review a run over 2 hours needs: a reviewing agent's own final report, checked against this run by code
//! (`agents::review` reads the transcript) and copied into the job record; and the mark of a job that ran that long with none.

use crate::agents::project::Places;
use crate::agents::review::{find, searched, AgentId};
use crate::core::record::JobRecord;
use crate::run::progcheck::Script;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A run expected to take, or running, over this long needs a review.
pub const LONG: Duration = Duration::from_secs(2 * 3600);
/// The report text a record keeps, in characters.
pub const REPORT_MAX: usize = 20_000;
/// The record's key: when the job was found over [`LONG`] with no review.
pub const UNREVIEWED: &str = "long_unreviewed";
/// What the card and `job ls` say of it.
pub const UNREVIEWED_TEXT: &str = "over 2 h, no review";

/// The record's `review`: what the gate checked.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Review {
    pub agent: String,
    /// When the report was given (Unix seconds).
    pub ended: f64,
    pub script: PathBuf,
    /// The script's time as checked: its modification time, or for `--on` the time of its last commit.
    pub script_time: f64,
    pub report: String,
    /// The report was longer than [`REPORT_MAX`] characters and is cut there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// What the review must be of.
pub struct Run<'a> {
    pub step: &'a str,
    pub script: Script,
    /// `--on`: the commit the machine runs, so the script's time is that of its last change there.
    pub commit: Option<(&'a Path, &'a str)>,
    /// The submitting session.
    pub session: Option<String>,
}

/// `needle` in `text` as a word of its own: not part of a longer name.
fn names(text: &str, needle: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(needle).any(|(i, _)| {
        let mut after = text[i + needle.len()..].chars();
        let next = after.next();
        !text[..i].chars().next_back().is_some_and(part) && !next.is_some_and(part) && !(next == Some('.') && after.next().is_some_and(part))
    })
}

fn modified(path: &Path) -> Result<f64, String> {
    let t = std::fs::metadata(path).and_then(|m| m.modified()).map_err(|e| format!("cannot read the time of {}: {e}", path.display()))?;
    Ok(t.duration_since(std::time::UNIX_EPOCH).map_err(|e| format!("{} is dated before 1970: {e}", path.display()))?.as_secs_f64())
}

fn committed(repo: &Path, commit: &str, script: &Path) -> Result<f64, String> {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["log", "-1", "--format=%ct", commit, "--"])
        .arg(script)
        .env_remove("GIT_DIR")
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !o.status.success() {
        return Err(format!("git cannot date {}: {}", script.display(), String::from_utf8_lossy(&o.stderr).trim()));
    }
    let out = String::from_utf8_lossy(&o.stdout);
    out.trim().parse().map_err(|_| format!("{} is not in the commit {commit} that the machine runs: commit it", script.display()))
}

/// The review by agent `given` of `run`, or why it is not one.
pub fn gate(places: &Places, given: &str, run: &Run) -> Result<Review, String> {
    const NEW: &str = "start a fresh reviewing agent whose first prompt names the step and the script, and pass its id once it has reported";
    let Some(id) = AgentId::parse(given) else { return Err(format!("--review takes the id of the reviewing agent, not `{given}`: {NEW}")) };
    if run.session.as_deref() == Some(id.as_str()) {
        return Err(format!("--review {given} is your own session: {NEW}"));
    }
    let Some(t) = find(places, &id)? else { return Err(format!("no transcript of agent {given} under {}: {NEW} (a reviewer on another machine leaves none here)", searched(places))) };
    let script = run.script.path.canonicalize().map_err(|e| format!("cannot resolve {}: {e}", run.script.path.display()))?;
    if t.agent_type.as_deref() == Some("fork") {
        return Err(format!("agent {given} is a fork, your own context: {NEW}"));
    }
    // a relative path in a transcript has no folder to start from: it is compared by the file's name, against the reviewer
    let wrote = t.wrote.iter().any(|w| {
        let p = PathBuf::from(places.norm_path(w));
        match p.canonicalize() {
            Ok(p) => p == script,
            Err(_) => p == script || (p.is_relative() && script.ends_with(&p)), // fallback: a file that is gone is compared as written
        }
    });
    if wrote {
        return Err(format!("agent {given} wrote or edited {}, so its review is not independent: {NEW}", run.script.given));
    }
    let Some(brief) = t.brief else { return Err(format!("{} holds no prompt: {NEW}", t.path.display())) };
    if run.step != "none" && !names(&brief, run.step) {
        return Err(format!("the brief of agent {given} does not name step {}, so it is a review of something else: {NEW}", run.step));
    }
    let name = run.script.path.file_name().expect("a file has a name").to_string_lossy();
    if !names(&brief, &run.script.given) && !names(&brief, &name) {
        return Err(format!("the brief of agent {given} does not name the script {}, so it is a review of something else: {NEW}", run.script.given));
    }
    let Some((mut report, ended)) = t.report else { return Err(format!("the review by agent {given} has not ended (no final report): pass its id once it has reported")) };
    let script_time = match run.commit {
        Some((repo, commit)) => committed(repo, commit, &script)?,
        None => modified(&script)?,
    };
    if script_time > ended {
        return Err(format!("{} changed after the review by agent {given} ended: have it reviewed again", run.script.given));
    }
    let truncated = match report.char_indices().nth(REPORT_MAX) {
        Some((at, _)) => {
            report.truncate(at);
            true
        }
        None => false,
    };
    Ok(Review { agent: id.as_str().to_string(), ended, script, script_time, report, truncated })
}

/// Why a job registered with a review may not start now: its script changed since. None for a job with none, and for an `--on`
/// job, whose commit is pinned in the record.
pub fn stale(rec: &JobRecord) -> Result<Option<String>, String> {
    let Some(v) = rec.get("review").filter(|v| v.is_object()) else { return Ok(None) };
    if rec.str("on").is_some_and(|o| !o.is_empty()) {
        return Ok(None);
    }
    let r: Review = serde_json::from_value(v.clone()).map_err(|e| format!("{}: its `review` cannot be read: {e}", rec.id()))?;
    let now = match std::fs::metadata(&r.script) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some(format!("{} is gone since its review", r.script.display()))), // fallback: gone is the answer looked for
        _ => modified(&r.script)?,
    };
    Ok((now > r.ended).then(|| format!("{} changed after its review: have it reviewed again and submit it with job run --review AGENT_ID", r.script.display())))
}

/// [`stale`], and for a job about to be started from `held`: a run over 2 hours must hold a checked review (a record from
/// an older version holds a file's path, which ties it to no run).
pub fn blocks_start(rec: &JobRecord) -> Result<Option<String>, String> {
    let long = rec.str("eta").and_then(crate::core::when::eta_seconds).is_some_and(|s| s > LONG.as_secs_f64());
    if long && !rec.get("review").is_some_and(serde_json::Value::is_object) {
        return Ok(Some("a run over 2 hours whose review was not checked against it: submit it again with job run --review AGENT_ID".into()));
    }
    stale(rec)
}
