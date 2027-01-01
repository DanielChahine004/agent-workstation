//! What the job records say about each step of a project's tree: the jobs by state and the last activity. Code reads it from the
//! records; no session types it, so it cannot disagree with them.

use super::ctx::{Ctx, Res};
use super::out::state_word;
use super::register::{find_tree, main_checkout, project_of_path};
use crate::core::fallback;
use crate::core::record::JobRecord;
use crate::core::state::{all_jobs, Scan};
use crate::core::tree::Tree;
use crate::run::control::reconcile;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The order the counts are given in; a state not listed here follows, by name.
const ORDER: [&str; 16] = ["running", "link-lost", "paused", "starting", "queued", "waiting", "held", "done", "check said no", "check-no", "setup broken", "failed", "stopped", "lost", "skipped", "cancelled"];

/// Seconds since 1970.
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub struct Epoch(pub f64);

/// One step's facts.
#[derive(Default, Debug)]
pub struct StepFacts {
    /// `(state as `job ls` words it, how many)` in [`ORDER`]; empty when no job carries the step's id.
    pub jobs: Vec<(String, u32)>,
    /// The latest submit, start or end of those jobs (now, while one runs), or the step's own last write.
    pub last: Option<Epoch>,
    /// Jobs that carry the step's id and whose project cannot be told: in no count above.
    pub unplaced: u32,
}

impl StepFacts {
    fn seen(&mut self, t: f64) {
        if self.last.is_none_or(|l| t > l.0) {
            self.last = Some(Epoch(t));
        }
    }

    /// `3 done, 1 failed, 1 not placed`; empty without a job.
    pub fn counts(&self) -> String {
        let unplaced = (self.unplaced > 0).then(|| format!("{} not placed", self.unplaced));
        self.jobs.iter().map(|(s, n)| format!("{n} {s}")).chain(unplaced).collect::<Vec<_>>().join(", ")
    }

    /// `{"jobs": {state: n}, "last_t": seconds or null}` and `"unplaced": n` when some are, what `--json` and the tree's API carry.
    pub fn json(&self) -> Value {
        let jobs: Map<String, Value> = self.jobs.iter().map(|(s, n)| (s.clone(), json!(n))).collect();
        let mut o = json!({"jobs": jobs, "last_t": self.last.map(|t| t.0)});
        if self.unplaced > 0 {
            o["unplaced"] = json!(self.unplaced);
        }
        o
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

/// Where a job belongs, seen from one project.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Placed {
    Here,
    Elsewhere,
    /// Nothing says which project it is of.
    Unplaced,
}

/// Which jobs belong to one project: those whose `--step` was checked against its tree. A record names that tree's folder
/// (`step_tree`); an older one is placed by the tree of its folder.
pub(crate) struct Project {
    here: PathBuf,
    name: Option<String>,
    roots: Vec<PathBuf>,
    /// Answer per job folder that exists.
    known: HashMap<String, Placed>,
}

impl Project {
    pub(crate) fn of(ctx: &Ctx, dir: &Path) -> Res<Project> {
        let here = checkout(dir)?;
        let name = project_of_path(ctx, &here);
        Ok(Project { here, name, roots: ctx.cfg.project_roots.clone(), known: HashMap::new() })
    }

    pub(crate) fn place(&mut self, j: &JobRecord) -> Placed {
        if let Some(tree) = j.str("step_tree").map(Path::new) {
            return if tree == self.here {
                Placed::Here
            } else if tree.is_dir() {
                Placed::Elsewhere
            } else {
                Placed::Unplaced
            };
        }
        let Some(cwd) = j.str("cwd") else { return Placed::Unplaced };
        if let Some(&placed) = self.known.get(cwd) {
            return placed;
        }
        let path = Path::new(cwd);
        if !path.is_dir() {
            return self.place_gone(j, cwd);
        }
        let placed = match find_tree(path).and_then(|found| found.map(|(d, _)| checkout(&d)).transpose()) {
            Ok(Some(theirs)) if theirs == self.here => Placed::Here,
            Ok(Some(_)) => Placed::Elsewhere,
            Ok(None) => Placed::Unplaced,
            // fallback: a job whose project cannot be told is counted as not placed, its cause named on stderr
            Err(e) => {
                eprintln!("job step: cannot tell the project of job {} in {cwd}: {}", j.id(), super::ctx::describe(&e));
                Placed::Unplaced
            }
        };
        self.known.insert(cwd.to_string(), placed);
        placed
    }

    /// An older record whose folder is gone (a removed worktree): the project it was given when it was submitted decides,
    /// if it names this one or another folder of a project root.
    fn place_gone(&self, j: &JobRecord, cwd: &str) -> Placed {
        let project = j.str("project");
        if self.name.is_some() && project == self.name.as_deref() {
            // fallback: the folder is gone, so the record's project name stands for it
            fallback::used_once(cwd, "a job's folder is gone", cwd, "the project named in its record");
            return Placed::Here;
        }
        match project {
            Some(p) if !p.starts_with('.') && self.roots.iter().any(|r| r.join(p).is_dir()) => Placed::Elsewhere,
            _ => Placed::Unplaced,
        }
    }
}

/// The job records, and those that could not be used.
#[derive(Default)]
pub(crate) struct Records {
    pub jobs: Vec<Arc<JobRecord>>,
    /// `(file name, cause)` of each file that is not a readable job record.
    pub unreadable: Vec<(String, String)>,
    /// `(job id, field)` of each time that is no time.
    pub undated: Vec<(String, &'static str)>,
}

/// Seconds since 1970 that a date can be made of.
fn is_time(t: f64) -> bool {
    t >= 0.0 && jiff::Timestamp::from_second(t as i64).is_ok() // fallback: none: a time out of range is reported by job id
}

impl Records {
    /// One sentence for each kind of fault: how many records, and which.
    pub(crate) fn warnings(&self) -> Vec<String> {
        let mut out = vec![];
        if let Some((name, cause)) = self.unreadable.first() {
            let n = self.unreadable.len();
            out.push(format!("{n} job record{} could not be read (first: {name}: {cause})", if n == 1 { "" } else { "s" }));
        }
        out.extend(self.undated.iter().map(|(id, field)| format!("job record {id}: {field} is not a time")));
        out
    }

    /// `{"count": n, "first": text}`, what the tree's API carries; None when every record was used.
    pub(crate) fn json(&self) -> Option<Value> {
        let count = self.unreadable.len() + self.undated.len();
        self.warnings().into_iter().next().map(|first| json!({"count": count, "first": first}))
    }
}

/// `(job id, field)` of each time that is no time.
fn undated<'a>(jobs: impl Iterator<Item = &'a JobRecord>) -> Vec<(String, &'static str)> {
    jobs.flat_map(|j| {
        ["submitted", "started", "ended"].into_iter().filter(|k| j.f64(k).is_some_and(|t| !is_time(t))).map(|k| (j.id().to_string(), k))
    })
    .collect()
}

impl Records {
    /// The records of a scan, as written: nothing is changed or copied.
    pub(crate) fn of(scan: Scan<Arc<JobRecord>>) -> Records {
        let undated = undated(scan.jobs.iter().map(|j| &**j));
        Records { jobs: scan.jobs, unreadable: scan.bad_files, undated }
    }
}

/// Every job record, a job that died unseen marked first.
pub(crate) fn records(ctx: &Ctx) -> Res<Records> {
    let mut scan = all_jobs(&ctx.state)?;
    let undated = undated(scan.jobs.iter());
    if scan.jobs.iter().any(JobRecord::is_live) {
        reconcile(&ctx.state, ctx.be()?, &mut scan.jobs)?;
    }
    Ok(Records { jobs: scan.jobs.into_iter().map(Arc::new).collect(), unreadable: scan.bad_files, undated })
}

/// Step id -> facts, for each step of `tree` (the project in `dir`) that has a job or a stamped write.
pub(crate) fn step_facts(ctx: &Ctx, dir: &Path, tree: &Tree, jobs: &[Arc<JobRecord>]) -> Res<HashMap<String, StepFacts>> {
    let mut project = Project::of(ctx, dir)?;
    let mut all: HashMap<String, StepFacts> = HashMap::new();
    for s in &tree.steps {
        if let Some(t) = s.text("written") {
            let t: jiff::Timestamp = t.parse().expect("a parsed step's written is an ISO time");
            all.entry(s.id().to_string()).or_default().seen(t.as_millisecond() as f64 / 1000.0);
        }
    }
    let now = crate::core::when::now();
    let mut counts: HashMap<&str, HashMap<String, u32>> = HashMap::new();
    for j in jobs {
        let Some(step) = j.str("step").and_then(|id| tree.step(id)) else { continue };
        match project.place(j) {
            Placed::Here => {}
            Placed::Elsewhere => continue,
            Placed::Unplaced => {
                all.entry(step.id().to_string()).or_default().unplaced += 1;
                continue;
            }
        }
        *counts.entry(step.id()).or_default().entry(state_word(j)).or_default() += 1;
        let facts = all.entry(step.id().to_string()).or_default();
        ["submitted", "started", "ended"].iter().filter_map(|k| j.f64(k)).filter(|t| is_time(*t)).for_each(|t| facts.seen(t));
        if j.state() == "running" {
            facts.seen(now);
        }
    }
    for (id, n) in counts {
        let mut n: Vec<(String, u32)> = n.into_iter().collect();
        n.sort_by_key(|(s, _)| (ORDER.iter().position(|o| o == s).unwrap_or(ORDER.len()), s.clone())); // fallback: a state not in ORDER sorts after it
        all.get_mut(id).expect("a counted step has facts").jobs = n;
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_order_of_the_counts_names_every_state() {
        for s in crate::core::record::JobState::ALL {
            // `job ls` words `badsetup` as "setup broken"
            let word = if s == crate::core::record::JobState::BadSetup { "setup broken" } else { s.as_str() };
            assert!(super::ORDER.contains(&word), "{s:?}");
        }
    }
}
