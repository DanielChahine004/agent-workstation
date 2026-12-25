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
/// The record's key: why the owning session could not be told of [`UNREVIEWED`].
pub const UNTOLD: &str = "long_unreviewed_untold";
/// What the card and `job ls` say of it.
pub const UNREVIEWED_TEXT: &str = "over 2 h, no review";

/// Set on every record registered by a binary that has this gate; [`blocks_start`] leaves all others be.
pub const GATED: &str = "review_gate";

/// The record's `review`: what the gate checked.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Review {
    pub agent: String,
    /// The first entry of the reviewer's transcript (Unix seconds): the files must be unchanged since.
    pub began: f64,
    /// When the report was given (Unix seconds).
    pub ended: f64,
    /// The first of `files`.
    pub script: PathBuf,
    /// The script's path from the project folder: what the brief and the verdict name.
    pub name: String,
    /// Every file of the project that the command names.
    pub files: Vec<PathBuf>,
    pub report: String,
    /// The report was longer than [`REPORT_MAX`] characters and is cut there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// What the review must be of.
pub struct Run<'a> {
    pub step: &'a str,
    /// The files the command names, the script first.
    pub files: Vec<Script>,
    /// The project's folder.
    pub folder: &'a Path,
    /// `--on`: the repository and the commit the machine runs.
    pub commit: Option<(&'a Path, &'a str)>,
    /// The submitting session.
    pub session: Option<String>,
}

fn part(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Whether a name that starts after `before` and is followed by `after` is all of itself, not part of a longer one.
fn ends_whole(after: &str) -> bool {
    let mut after = after.chars();
    let next = after.next();
    !next.is_some_and(part) && !(next == Some('.') && after.next().is_some_and(part))
}

/// `needle` in `text` as a word of its own.
fn names(text: &str, needle: &str) -> bool {
    text.match_indices(needle).any(|(i, _)| !text[..i].chars().next_back().is_some_and(part) && ends_whole(&text[i + needle.len()..]))
}

/// `text` names the file `rel` of the project folder `folder`: by that path, with `./`, or in full; a file of the same name in
/// another folder is not it.
fn names_file(text: &str, rel: &str, folder: &str) -> bool {
    let starts = |before: &str| !before.chars().next_back().is_some_and(|c| part(c) || c == '/' || c == '.');
    text.match_indices(rel).any(|(i, _)| {
        let before = &text[..i];
        let before = before.strip_suffix("./").unwrap_or(before); // fallback: most briefs write the name with no leading dot and slash
        let full = before.strip_suffix('/').and_then(|b| b.strip_suffix(folder));
        ends_whole(&text[i + rel.len()..]) && (starts(before) || full.is_some_and(starts))
    })
}

fn file_name(p: &Path) -> String {
    p.file_name().expect("a file has a name").to_string_lossy().into_owned()
}

/// The line a report must hold to let the run of `script` for `step` start.
fn verdict(step: &str, script: &str) -> String {
    format!("Run verdict ({step}, {script}): go")
}

/// The report's last line that is not empty.
fn last_line(report: &str) -> Option<&str> {
    report.lines().map(str::trim_end).rfind(|l| !l.is_empty())
}

/// What the next review must hold, for a refusal.
fn wanted(step: &str, script: &str) -> String {
    let named = if step == "none" { String::new() } else { format!("step {step} and ") };
    format!("the reviewer's brief must name {named}the script {script}, and its report must end with the line `{}` as its last line (a StructuredOutput call: the last line of its `summary`)", verdict(step, script))
}

fn modified(path: &Path) -> Result<f64, String> {
    let t = std::fs::metadata(path).and_then(|m| m.modified()).map_err(|e| format!("cannot read the time of {}: {e}", path.display()))?;
    Ok(t.duration_since(std::time::UNIX_EPOCH).map_err(|e| format!("{} is dated before 1970: {e}", path.display()))?.as_secs_f64())
}

/// What git answers, or None when it says no.
fn git(repo: &Path, args: &[&str]) -> Result<Option<String>, String> {
    let o = std::process::Command::new("git").arg("-C").arg(repo).args(args).env_remove("GIT_DIR").output().map_err(|e| format!("cannot run git: {e}"))?;
    Ok(o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()))
}

/// For `--on`: the brief names a commit that holds each file as the pinned one does.
fn same_content(repo: &Path, pinned: &str, brief: &str, files: &[PathBuf]) -> Result<(), String> {
    let Some(top) = git(repo, &["rev-parse", "--show-toplevel"])? else { return Err(format!("{} is in no git repository", repo.display())) };
    let mut named = Vec::new();
    for word in brief.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| (7..=40).contains(&w.len()) && w.chars().all(|c| c.is_ascii_hexdigit())) {
        if git(repo, &["rev-parse", "--verify", "-q", &format!("{word}^{{commit}}")])?.is_some() {
            named.push(word);
        }
    }
    if named.is_empty() {
        return Err("with --on the reviewer's brief must name a commit it reviewed (7 or more hex characters) that holds the script as the run's commit does".into());
    }
    for f in files {
        let rel = f.strip_prefix(&top).map_err(|_| format!("{} is outside the repository {top}", f.display()))?.display().to_string();
        let blob = |commit: &str| git(repo, &["rev-parse", "--verify", "-q", &format!("{commit}:{rel}")]);
        let Some(runs) = blob(pinned)? else { return Err(format!("{rel} is not in the commit {pinned} that the machine runs: commit it")) };
        let mut same = false;
        for c in &named {
            same |= blob(c)?.as_ref() == Some(&runs);
        }
        if !same {
            return Err(format!("{rel} in the commit the machine runs differs from it in {}, which the brief names: have the run's commit reviewed", named.join(", ")));
        }
    }
    Ok(())
}

/// The review by agent `given` of `run`, or why it is not one.
pub fn gate(places: &Places, given: &str, run: &Run) -> Result<Review, String> {
    let files = run.files.iter().map(|f| f.path.canonicalize().map_err(|e| format!("cannot resolve {}: {e}", f.path.display()))).collect::<Result<Vec<_>, _>>()?;
    let script = files.first().expect("the caller found a script").clone();
    let folder = run.folder.canonicalize().map_err(|e| format!("cannot resolve {}: {e}", run.folder.display()))?;
    let name = script.strip_prefix(&folder).map_err(|_| format!("{} is outside the project {}", script.display(), folder.display()))?.display().to_string();
    let new = format!("start a fresh reviewing agent ({}), and pass its id once it has reported", wanted(run.step, &name));
    let Some(id) = AgentId::parse(given) else { return Err(format!("--review takes the id of the reviewing agent, not `{given}`: {new}")) };
    if run.session.as_deref() == Some(id.as_str()) {
        return Err(format!("--review {given} is your own session: {new}"));
    }
    let Some(t) = find(places, &id)? else { return Err(format!("no transcript of agent {given} under {}: {new} (a reviewer on another machine leaves none here)", searched(places))) };
    if t.agent_type.as_deref() == Some("fork") {
        return Err(format!("agent {given} is a fork, your own context: {new}"));
    }
    // a relative path in a transcript has no folder to start from: it is compared by the file's name, against the reviewer
    let wrote = t.wrote.iter().any(|w| {
        let p = PathBuf::from(places.norm_path(w));
        match p.canonicalize() {
            Ok(p) => files.contains(&p),
            Err(_) => files.iter().any(|f| *f == p || (p.is_relative() && f.ends_with(&p))), // fallback: a file that is gone is compared as written
        }
    });
    if wrote {
        return Err(format!("agent {given} wrote or edited a file this run uses, so its review is not independent: {new}"));
    }
    let Some(brief) = t.brief else { return Err(format!("{} holds no prompt: {new}", t.path.display())) };
    if run.step != "none" && !names(&brief, run.step) {
        return Err(format!("the brief of agent {given} does not name step {}, so it is a review of something else: {new}", run.step));
    }
    if !names_file(&brief, &name, &folder.display().to_string()) {
        return Err(format!("the brief of agent {given} does not name the script {name}, so it is a review of something else: {new}"));
    }
    if t.reopened && t.report.is_none() {
        return Err(format!("agent {given} was sent more after its report and has not reported since: the review was reopened and has not ended"));
    }
    let Some((mut report, ended)) = t.report else { return Err(format!("the review by agent {given} has not ended (no report handed back): pass its id once it has reported")) };
    let line = verdict(run.step, &name);
    if last_line(&report) != Some(line.as_str()) {
        // fallback: an empty report has no last line to show
        let found = last_line(&report).map_or("is empty".to_string(), |l| format!("ends with `{}`", l.chars().take(120).collect::<String>()));
        return Err(format!("the report of agent {given} {found}: the run starts only on a report that holds `{line}` as its last line (a StructuredOutput call: the last line of its `summary`)"));
    }
    let began = t.began.ok_or_else(|| format!("{} holds no time", t.path.display()))?;
    match run.commit {
        Some((repo, commit)) => same_content(repo, commit, &brief, &files)?,
        None => {
            for f in &files {
                if modified(f)? > began {
                    return Err(format!("{} changed since the review by agent {given} began: have it reviewed again ({})", file_name(f), wanted(run.step, &name)));
                }
            }
        }
    }
    let truncated = match report.char_indices().nth(REPORT_MAX) {
        Some((at, _)) => {
            report.truncate(at);
            true
        }
        None => false,
    };
    Ok(Review { agent: id.as_str().to_string(), began, ended, script, name, files, report, truncated })
}

/// Why a job may not be started now: a run over 2 hours registered with this gate must hold a checked review of files that
/// are unchanged. Never a job an older binary registered, nor a follower of a run on a machine (`job reattach`), which starts
/// no new work. An `--on` job's commit is pinned, so its files are not looked at again.
pub fn blocks_start(rec: &JobRecord) -> Result<Option<String>, String> {
    let long = rec.str("eta").and_then(crate::core::when::eta_seconds).is_some_and(|s| s > LONG.as_secs_f64());
    if !long || rec.bool(GATED) != Some(true) || rec.str("reattach_of").is_some() {
        return Ok(None);
    }
    // fallback: a record with no step serves none
    let step = rec.str("step").unwrap_or("none");
    let again = "submit it again with job run --review AGENT_ID";
    let Some(v) = rec.get("review").filter(|v| v.is_object()) else {
        return Ok(Some(format!("a run over 2 hours with no checked review: {again}; {}", wanted(step, "SCRIPT"))));
    };
    if rec.str("on").is_some_and(|o| !o.is_empty()) {
        return Ok(None);
    }
    let r: Review = serde_json::from_value(v.clone()).map_err(|e| format!("{}: its `review` cannot be read: {e}", rec.id()))?;
    for f in &r.files {
        let changed = match std::fs::metadata(f) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true, // fallback: gone is the answer looked for
            _ => modified(f)? > r.began,
        };
        if changed {
            return Ok(Some(format!("{} changed since its review began: {again}; {}", file_name(f), wanted(step, &r.name))));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_is_blocked_only_for_a_job_this_gate_registered() {
        let why = |extra: &str| blocks_start(&JobRecord::parse(&format!(r#"{{"id":"a","state":"held","eta":"3h"{extra}}}"#)).unwrap()).unwrap();
        // registered by an older binary: never
        assert_eq!(why(r#","review":"/w/review.md""#), None);
        assert_eq!(why(""), None);
        // a follower of a run on a machine (`job reattach`) starts no new work
        assert_eq!(why(r#","review_gate":true,"reattach_of":"b","review":"/w/review.md""#), None);
        assert!(why(r#","review_gate":true,"step":"arms","review":"unchecked: x""#).unwrap().contains("--review AGENT_ID"));
    }
}
