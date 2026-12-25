//! What the job records say about each step of a project's tree: the jobs by state and the last activity. Code reads it from the
//! records; no session types it, so it cannot disagree with them.

use super::ctx::{Ctx, Res};
use super::out::state_word;
use super::register::{find_tree, main_checkout, project_of_path};
use crate::core::fallback;
use crate::core::record::JobRecord;
use crate::core::tree::Tree;
use crate::run::control::reconcile;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The order the counts are given in; a state not listed here follows, by name.
const ORDER: [&str; 13] = ["running", "paused", "starting", "queued", "waiting", "held", "done", "check-no", "failed", "stopped", "lost", "skipped", "cancelled"];

/// Seconds since 1970.
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub struct Epoch(pub f64);

/// One step's facts.
#[derive(Default, Debug)]
pub struct StepFacts {
    /// `(state as `job ls` words it, how many)` in [`ORDER`]; empty when no job carries the step's id.
    pub jobs: Vec<(String, u32)>,
    /// The latest submit, start or end of those jobs, or the step's own last write.
    pub last: Option<Epoch>,
}

impl StepFacts {
    fn seen(&mut self, t: f64) {
        if self.last.is_none_or(|l| t > l.0) {
            self.last = Some(Epoch(t));
        }
    }

    /// `3 done, 1 failed`; empty without a job.
    pub fn counts(&self) -> String {
        self.jobs.iter().map(|(s, n)| format!("{n} {s}")).collect::<Vec<_>>().join(", ")
    }

    /// `{"jobs": {state: n}, "last_t": seconds or null}`, what `--json` and the tree's API carry.
    pub fn json(&self) -> Value {
        let jobs: Map<String, Value> = self.jobs.iter().map(|(s, n)| (s.clone(), json!(n))).collect();
        json!({"jobs": jobs, "last_t": self.last.map(|t| t.0)})
    }
}

/// The folder that names a project: a git worktree stands for its main checkout.
pub(crate) fn checkout(dir: &Path) -> Res<PathBuf> {
    if dir.join(".git").is_file() {
        if let Some(main) = main_checkout("job step", dir)? {
            return Ok(main);
        }
    }
    dir.canonicalize().map_err(|e| super::ctx::Fail::Msg(format!("job step: cannot resolve {}: {e}", dir.display())))
}

/// Which jobs belong to one project: those whose `--step` was checked against its tree, the tree of their folder.
pub(crate) struct Project {
    here: PathBuf,
    name: Option<String>,
    /// Answer per job folder.
    known: HashMap<String, bool>,
}

impl Project {
    pub(crate) fn of(ctx: &Ctx, dir: &Path) -> Res<Project> {
        let here = checkout(dir)?;
        let name = project_of_path(ctx, &here);
        Ok(Project { here, name, known: HashMap::new() })
    }

    pub(crate) fn owns(&mut self, j: &JobRecord) -> bool {
        let Some(cwd) = j.str("cwd") else {
            eprintln!("job step: job {} records no folder: not counted", j.id());
            return false;
        };
        if let Some(&own) = self.known.get(cwd) {
            return own;
        }
        let path = Path::new(cwd);
        let own = if path.is_dir() {
            match find_tree(path).and_then(|found| found.map(|(d, _)| checkout(&d)).transpose()) {
                Ok(theirs) => theirs.is_some_and(|t| t == self.here),
                // fallback: a job whose project cannot be told is named on stderr and not counted
                Err(e) => {
                    eprintln!("job step: cannot tell the project of job {} in {cwd}: not counted: {}", j.id(), super::ctx::describe(&e));
                    false
                }
            }
        } else {
            // fallback: the job's folder is gone (a removed worktree): the project its record was given when it was submitted decides
            fallback::used_once(cwd, "a job's folder is gone", cwd, "the project named in its record");
            self.name.is_some() && j.str("project") == self.name.as_deref()
        };
        self.known.insert(cwd.to_string(), own);
        own
    }
}

/// Every job record, a job that died unseen marked first.
pub(crate) fn records(ctx: &Ctx) -> Res<Vec<JobRecord>> {
    let mut jobs = ctx.jobs()?;
    if jobs.iter().any(JobRecord::is_live) {
        reconcile(&ctx.state, ctx.be()?, &mut jobs)?;
    }
    Ok(jobs)
}

/// Step id -> facts, for each step of `tree` (the project in `dir`) that has a job or a stamped write.
pub(crate) fn step_facts(ctx: &Ctx, dir: &Path, tree: &Tree, jobs: &[JobRecord]) -> Res<HashMap<String, StepFacts>> {
    let mut project = Project::of(ctx, dir)?;
    let mut all: HashMap<String, StepFacts> = HashMap::new();
    for s in &tree.steps {
        if let Some(t) = s.text("written") {
            let t: jiff::Timestamp = t.parse().expect("a parsed step's written is an ISO time");
            all.entry(s.id().to_string()).or_default().seen(t.as_millisecond() as f64 / 1000.0);
        }
    }
    let mut counts: HashMap<&str, HashMap<String, u32>> = HashMap::new();
    for j in jobs {
        let Some(step) = j.str("step").and_then(|id| tree.step(id)) else { continue };
        if !project.owns(j) {
            continue;
        }
        *counts.entry(step.id()).or_default().entry(state_word(j)).or_default() += 1;
        let facts = all.entry(step.id().to_string()).or_default();
        ["submitted", "started", "ended"].iter().filter_map(|k| j.f64(k)).for_each(|t| facts.seen(t));
    }
    for (id, n) in counts {
        let mut n: Vec<(String, u32)> = n.into_iter().collect();
        n.sort_by_key(|(s, _)| (ORDER.iter().position(|o| o == s).unwrap_or(ORDER.len()), s.clone())); // fallback: a state not in ORDER sorts after it
        all.get_mut(id).expect("a counted step has facts").jobs = n;
    }
    Ok(all)
}
