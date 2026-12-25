//! What a step must show before `job step` writes it (the rules of a write; steps already in a file are only marked by `list`):
//! an answered step (kept or dead) names evidence that exists, and a named run that did not finish carries a stated reason.

use super::ctx::{Fail, Res};
use crate::core::record::{JobRecord, ENDED};
use regex::Regex;
use serde_json::{Map, Value};
use std::path::{Component, Path};

/// A job id as a step names it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunId(pub String);

/// One thing that keeps a step from being written.
#[derive(Debug, PartialEq)]
pub enum Gap {
    NoEvidence,
    UnknownRun(RunId),
    MissingFile(String),
    UnknownCommit { commit: String, why: String },
    /// Ended in another state than done, with no `--run-note`.
    UnstatedEnd(RunId, String),
    /// Not ended yet, on an answered step.
    StillGoing(RunId, String),
}

impl std::fmt::Display for Gap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Gap::NoEvidence => f.write_str("no evidence: give --run ID (a job record), --file or --fig PATH (a file of the project) or --commit ID; the step holds no reply or OK of the user"),
            Gap::UnknownRun(id) => write!(f, "run {}: no job record has this id", id.0),
            Gap::MissingFile(p) => write!(f, "file {p}: no such file in the project"),
            Gap::UnknownCommit { commit, why } => write!(f, "commit {commit}: git cat-file -e finds no such commit in the project ({why})"),
            Gap::UnstatedEnd(id, state) => write!(f, "run {} ended {state}, not done: say why with --run-note {}=WHY", id.0, id.0),
            Gap::StillGoing(id, state) => write!(f, "run {} is still {state}: an answered step cannot rest on it", id.0),
        }
    }
}

/// The step's result is given: kept or dead. An open step's result says where it stands.
pub fn answered(step: &Map<String, Value>) -> bool {
    matches!(step.get("state").and_then(Value::as_str), Some("kept" | "dead"))
}

/// The strings of the list at `key`; none when the step has no such list.
fn strings<'a>(step: &'a Map<String, Value>, key: &str) -> impl Iterator<Item = &'a str> {
    step.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) // fallback: an absent list names nothing; `tree::parse` refuses a list of the wrong shape
}

fn in_project(dir: &Path, path: &str) -> bool {
    let inside = Path::new(path).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    inside && dir.join(path).is_file()
}

/// None when the commit exists, else why not.
fn commit_missing(dir: &Path, commit: &str) -> Res<Option<String>> {
    if !Regex::new("^[0-9a-fA-F]{7,40}$").expect("fixed pattern").is_match(commit) {
        return Ok(Some("a commit is named by 7 to 40 hex digits".into()));
    }
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(["cat-file", "-e", &format!("{commit}^{{commit}}")]).env_remove("GIT_DIR").env_remove("GIT_COMMON_DIR").env("LC_ALL", "C").output()
        .map_err(|e| Fail::Msg(format!("job step: cannot run git to look for commit {commit}: {e}")))?;
    Ok((!o.status.success()).then(|| String::from_utf8_lossy(&o.stderr).trim().to_string()))
}

/// Everything that keeps `step`, of the project in `dir`, from being written; empty when it may be.
pub(crate) fn gaps(dir: &Path, step: &Map<String, Value>, jobs: &[JobRecord]) -> Res<Vec<Gap>> {
    let done = answered(step);
    let mut gaps = vec![];
    let mut named = 0;
    for id in strings(step, "runs") {
        named += 1;
        let run = RunId(id.to_string());
        let stated = step.get("run_notes").and_then(|n| n.get(id)).is_some();
        match jobs.iter().find(|j| j.id() == id).map(JobRecord::state) {
            None if done => gaps.push(Gap::UnknownRun(run)),
            None | Some("done") => {}
            Some(s) if !ENDED.contains(&s) => {
                if done {
                    gaps.push(Gap::StillGoing(run, s.to_string()));
                }
            }
            Some(s) if !stated => gaps.push(Gap::UnstatedEnd(run, s.to_string())),
            Some(_) => {}
        }
    }
    if !done {
        return Ok(gaps);
    }
    let figs = step.get("figs").and_then(Value::as_array).into_iter().flatten().filter_map(|f| f.get("path")?.as_str()); // fallback: a step with no figs names no picture
    for path in figs.chain(strings(step, "files")) {
        named += 1;
        if !in_project(dir, path) {
            gaps.push(Gap::MissingFile(path.to_string()));
        }
    }
    for commit in strings(step, "commits") {
        named += 1;
        if let Some(why) = commit_missing(dir, commit)? {
            gaps.push(Gap::UnknownCommit { commit: commit.to_string(), why });
        }
    }
    // the user's own reply, or their OK (the loop's stand-in marks its own `by`)
    let users = step.contains_key("reply") || step.get("ok").is_some_and(|ok| ok.get("by").is_none());
    if named == 0 && !users {
        gaps.push(Gap::NoEvidence);
    }
    Ok(gaps)
}

/// Put the reasons `given` by this write on the step, beside those it held; a reason for a run the step does not name is
/// refused, and one held for a run no longer named is dropped.
pub(crate) fn settle_notes(step: &mut Map<String, Value>, given: Map<String, Value>) -> Result<(), String> {
    let runs: Vec<String> = strings(step, "runs").map(String::from).collect();
    if let Some(id) = given.keys().find(|id| !runs.contains(id)) {
        return Err(format!("--run-note {id}: the step does not name this run (--run {id})"));
    }
    let mut notes = step.get("run_notes").and_then(Value::as_object).cloned().unwrap_or_default(); // fallback: a step with no notes holds none
    notes.extend(given);
    notes.retain(|id, _| runs.contains(id));
    if notes.is_empty() {
        step.shift_remove("run_notes");
    } else {
        step.insert("run_notes".into(), Value::Object(notes));
    }
    Ok(())
}
