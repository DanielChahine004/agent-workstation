//! What a step must show before `job step` writes it (the rules of a write; steps already in a file are only marked by `list`):
//! an answered step (kept or dead) names evidence that exists, and a named run that did not finish carries a stated reason.

use super::ctx::{Fail, Res};
use super::facts::{Placed, Project, Records};
use crate::core::record::ENDED;
use crate::core::tree;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// A job id as a step names it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunId(pub String);

/// One thing that keeps a step from being written.
#[derive(Debug, PartialEq)]
pub enum Gap {
    NoEvidence,
    UnknownRun(RunId),
    UnreadableRun(RunId, String),
    /// Submitted for another step (or for none).
    OtherStep(RunId, String),
    OtherProject(RunId),
    UnplacedRun(RunId),
    BadFile { path: String, why: &'static str },
    UnknownCommit { commit: String, why: String },
    /// Ended in another state than done, with no `--run-note`.
    UnstatedEnd(RunId, String),
    /// Not ended yet, on an answered step.
    StillGoing(RunId, String),
    /// A reason for how a run ended, while it has not.
    ReasonWhileGoing(RunId, String),
    /// A reason stored before the run ended.
    StaleReason(RunId),
}

impl std::fmt::Display for Gap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Gap::NoEvidence => f.write_str("no evidence: give --run ID (a job record), --file or --fig PATH (a file of the project) or --commit ID; the step holds no answer of the user to a question of it"),
            Gap::UnknownRun(id) => write!(f, "run {}: no job record has this id", id.0),
            Gap::UnreadableRun(id, why) => write!(f, "run {}: its record cannot be read: {why}", id.0),
            Gap::OtherStep(id, step) => write!(f, "run {} is of step {step}, not of this step", id.0),
            Gap::OtherProject(id) => write!(f, "run {} is not a job of this project", id.0),
            Gap::UnplacedRun(id) => write!(f, "run {} cannot be placed in a project (its folder or tree is gone): it cannot be named here", id.0),
            Gap::BadFile { path, why } => write!(f, "file {path}: {why}"),
            Gap::ReasonWhileGoing(id, state) => write!(f, "run {} is still {state}: wait for it or stop it before giving a reason", id.0),
            Gap::StaleReason(id) => write!(f, "run {}: the reason was given before the run ended; give it again with --run-note {}=WHY", id.0, id.0),
            Gap::UnknownCommit { commit, why } => write!(f, "commit {commit}: git cat-file -e finds no such commit in the project ({why})"),
            Gap::UnstatedEnd(id, state) => write!(f, "run {} ended {state}, not done: say why with --run-note {}=WHY", id.0, id.0),
            Gap::StillGoing(id, state) => write!(f, "run {} is still {state}: an answered step cannot rest on it", id.0),
        }
    }
}

/// A reason says something: it holds a letter or a digit that shows.
pub fn says_something(why: &str) -> bool {
    const INVISIBLE_LETTERS: [char; 4] = ['\u{115F}', '\u{1160}', '\u{3164}', '\u{FFA0}'];
    why.chars().any(|c| c.is_alphanumeric() && !INVISIBLE_LETTERS.contains(&c))
}

/// The step's result is given: kept or dead. An open step's result says where it stands.
pub fn answered(step: &Map<String, Value>) -> bool {
    matches!(step.get("state").and_then(Value::as_str), Some("kept" | "dead"))
}

/// The strings of the list at `key`; none when the step has no such list.
fn strings<'a>(step: &'a Map<String, Value>, key: &str) -> impl Iterator<Item = &'a str> {
    step.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) // fallback: an absent list names nothing; `tree::parse` refuses a list of the wrong shape
}

/// Why `path` is no evidence file of the project in `dir`; None when it is one. Paths are compared resolved, so a link that
/// leads out of the project is seen.
fn bad_file(dir: &Path, path: &str) -> Res<Option<&'static str>> {
    const NONE: &str = "no such file in the project";
    let cannot = |e: std::io::Error| Fail::Msg(format!("job step: cannot look at {path} in {}: {e}", dir.display()));
    if !Path::new(path).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) || !dir.join(path).is_file() {
        return Ok(Some(NONE));
    }
    let real = dir.join(path).canonicalize().map_err(cannot)?;
    let root = dir.canonicalize().map_err(cannot)?;
    let Ok(inside) = real.strip_prefix(&root) else { return Ok(Some("resolves outside the project")) }; // fallback: none: the failed prefix is the refusal
    if inside.components().any(|c| c.as_os_str() == ".git") {
        return Ok(Some("is inside .git"));
    }
    match root.join(tree::FILE).canonicalize() {
        Ok(tree_file) if tree_file == real => return Ok(Some("is the tree file itself")),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // the first step of a tree: there is no file yet to name
        Err(e) => return Err(cannot(e)),
    }
    Ok((real.metadata().map_err(cannot)?.len() == 0).then_some("is empty"))
}

/// The commits already found, by project folder and name as written (lower case). The dashboard server checks every answered
/// step on each tree request, one `git` process per commit (38 of them, about 75 ms of a 190 ms request, on 2 Jan 2027); a
/// commit that exists stays in the repository, so it is looked for once per process. Only a found commit is remembered: a
/// missing one is looked for again, since it may arrive with the next fetch.
static FOUND_COMMITS: Mutex<BTreeSet<(PathBuf, String)>> = Mutex::new(BTreeSet::new());

/// None when the commit exists, else why not.
fn commit_missing(dir: &Path, commit: &str) -> Res<Option<String>> {
    // compiles-each-call: one evidence check of one CLI command
    if !Regex::new("^[0-9a-fA-F]{7,40}$").expect("fixed pattern").is_match(commit) {
        return Ok(Some("a commit is named by 7 to 40 hex digits".into()));
    }
    let key = (dir.to_path_buf(), commit.to_ascii_lowercase());
    if FOUND_COMMITS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&key) { // fallback: none: the set is whole after a panic, each entry being one finished insert
        return Ok(None);
    }
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(["cat-file", "-e", &format!("{commit}^{{commit}}")]).env_remove("GIT_DIR").env_remove("GIT_COMMON_DIR").env("LC_ALL", "C").output()
        .map_err(|e| Fail::Msg(format!("job step: cannot run git to look for commit {commit}: {e}")))?;
    if o.status.success() {
        FOUND_COMMITS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key); // fallback: none: the set is whole after a panic, each entry being one finished insert
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&o.stderr).trim().to_string()))
}

/// What is wrong with the run `id` as `step` names it.
fn run_gap(step: &Map<String, Value>, id: &str, records: &Records, project: &mut Project) -> Option<Gap> {
    let run = RunId(id.to_string());
    let done = answered(step);
    let Some(job) = records.jobs.iter().find(|j| j.id() == id) else {
        if let Some((_, why)) = records.unreadable.iter().find(|(name, _)| name.strip_suffix(".json") == Some(id)) {
            return Some(Gap::UnreadableRun(run, why.clone()));
        }
        return done.then_some(Gap::UnknownRun(run));
    };
    let theirs = job.str("step").unwrap_or("none"); // fallback: a record from before steps serves none
    if Some(theirs) != step.get("id").and_then(Value::as_str) {
        return Some(Gap::OtherStep(run, theirs.to_string()));
    }
    match project.place(job) {
        Placed::Here => {}
        Placed::Elsewhere => return Some(Gap::OtherProject(run)),
        Placed::Unplaced => return Some(Gap::UnplacedRun(run)),
    }
    let note = step.get("run_notes").and_then(|n| n.get(id));
    let state = job.state();
    if state == "done" {
        None
    } else if !ENDED.contains(&state) {
        match note {
            Some(_) => Some(Gap::ReasonWhileGoing(run, state.to_string())),
            None => done.then(|| Gap::StillGoing(run, state.to_string())),
        }
    } else {
        let Some(note) = note else { return Some(Gap::UnstatedEnd(run, state.to_string())) };
        if note.is_string() {
            return None; // written before reasons carried their time: there is none to compare
        }
        let at = note.get("at").and_then(Value::as_str).and_then(|at| at.parse::<jiff::Timestamp>().ok()); // fallback: a reason with no readable time counts as given too early, and the refusal says so
        // a record with no end time cannot date the reason
        let early = job.f64("ended").is_some_and(|ended| at.is_none_or(|at| at.as_second() < ended.floor() as i64));
        early.then_some(Gap::StaleReason(run))
    }
}

/// Everything that keeps `step`, of the project in `dir`, from being written; empty when it may be.
pub(crate) fn gaps(dir: &Path, step: &Map<String, Value>, records: &Records, project: &mut Project) -> Res<Vec<Gap>> {
    let done = answered(step);
    let mut gaps = vec![];
    let mut named = 0;
    for id in strings(step, "runs") {
        named += 1;
        gaps.extend(run_gap(step, id, records, project));
    }
    if !done {
        return Ok(gaps);
    }
    let figs = step.get("figs").and_then(Value::as_array).into_iter().flatten().filter_map(|f| f.get("path")?.as_str()); // fallback: a step with no figs names no picture
    for path in figs.chain(strings(step, "files")) {
        named += 1;
        if let Some(why) = bad_file(dir, path)? {
            gaps.push(Gap::BadFile { path: path.to_string(), why });
        }
    }
    for commit in strings(step, "commits") {
        named += 1;
        if let Some(why) = commit_missing(dir, commit)? {
            gaps.push(Gap::UnknownCommit { commit: commit.to_string(), why });
        }
    }
    // the user's answer to a question of the step counts, as the `reply` or as kept in `asked` (so clearing the reply takes no
    // evidence away); a comment on its plan (no question) and their OK show nothing about its answer
    let replied = step.get("reply").is_some_and(|r| r.get("to").is_some() || step.contains_key("wait"));
    let asked = step.get("asked").and_then(Value::as_array).into_iter().flatten().any(|a| a.get("question").is_some()); // fallback: a step with no `asked` holds no past answer
    let answer = replied || asked;
    if named == 0 && !answer {
        gaps.push(Gap::NoEvidence);
    }
    Ok(gaps)
}

/// The runs of `before` (the step `id` as it was) that a new list of runs may not leave out: those of this step that ended
/// otherwise than done, and those with a stated reason whose record is gone. Each is returned with how it ended.
pub(crate) fn must_keep(before: &Map<String, Value>, id: &str, records: &Records) -> Vec<(RunId, String)> {
    let noted = |run: &str| before.get("run_notes").and_then(|n| n.get(run)).is_some();
    strings(before, "runs")
        .filter_map(|run| {
            let ended = match records.jobs.iter().find(|j| j.id() == run) {
                Some(j) => (j.str("step") == Some(id) && j.state() != "done" && ENDED.contains(&j.state())).then(|| j.state().to_string()),
                None => noted(run).then(|| "unfinished".to_string()),
            };
            ended.map(|how| (RunId(run.to_string()), how))
        })
        .collect()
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
