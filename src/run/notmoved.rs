//! Why a job that waits on this PC (for memory or the GPU) would not move to a cluster machine by itself (`[autoon]`).
//! Stage 0: nothing moves; the answer is decided from what this PC knows and stored on the job record (`not_moved`).
//!
//! Flow: the runner's wait loop calls [`Watch::tick`] -> after [`Watch::after`] of waiting, then at most every
//! [`Watch::every`], [`decide`] answers -> the record holds the typed answer and its one line.

use super::commit::git;
use crate::core::config::Config;
use crate::core::record::JobRecord;
use crate::core::state::State;
use crate::core::units::fmt_dur;
use crate::core::{when, Error, Result};
use crate::web::vpn;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

/// The record key: `{"t": unix seconds, "line": text for the views, "decision": [`Decision`]}`.
pub const KEY: &str = "not_moved";
/// The project's own config file, at the root of its repository.
pub const PROJECT_FILE: &str = "job.toml";

/// A cluster machine by its name in the machine list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineName(pub String);

/// A run that never moves.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    Check,
    Score,
    Review,
    Timing,
}

/// Why the job's commit is not known to be pushed.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "gap", rename_all = "snake_case")]
pub enum PushGap {
    NoRepository,
    /// No commit was read for the job, or git cannot say; the cause.
    Unreadable { why: String },
    NoUpstream { commit: String },
    /// The upstream ref of the last fetch does not hold the commit. `fetched_s`: that fetch's age; None: never fetched.
    Ahead { commit: String, upstream: String, fetched_s: Option<u64> },
}

/// Why the tree is not known to be clean.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "gap", rename_all = "snake_case")]
pub enum TreeGap {
    /// The first tracked file that differs from HEAD and is not in `ignore_dirty`, from the repository's root.
    Changed { file: String },
    Unreadable { why: String },
}

/// Why no machine is eligible for the project.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "gap", rename_all = "snake_case")]
pub enum EligibleGap {
    NoRecord,
    /// Every machine the record names is in `never_on`, or it names none.
    NoMachine,
    Unreadable { why: String },
}

/// The first reason that applies, in the order of the variants.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotMoved {
    Here,
    Run { run: RunKind },
    Sealed { path: String },
    NoFetch,
    NotPushed { push: PushGap },
    DirtyTree { tree: TreeGap },
    NotEligible { project: String, eligible: EligibleGap },
    // the next one is decided in stage 1, like the three after `VpnDown`
    EnvMissing { machine: MachineName },
    /// A shared install the project names differs (part of eligibility).
    VersionDiffers { tool: String, here: String, there: String, machine: MachineName },
    VpnDown { why: Option<String> },
    CardBusy { machine: MachineName, owners: u32, util: u8 },
    OneMoved { machine: MachineName, job: String },
    DiskFloor { machine: MachineName, free_gb: u64 },
}

impl NotMoved {
    pub fn words(&self) -> String {
        match self {
            NotMoved::Here => "--here".into(),
            NotMoved::Run { run } => match run {
                RunKind::Check => "a check run",
                RunKind::Score => "a scoring run",
                RunKind::Review => "a reviewed run",
                RunKind::Timing => "a timing run",
            }
            .into(),
            NotMoved::Sealed { path } => format!("names sealed data: {path}"),
            NotMoved::NoFetch => "no --fetch".into(),
            NotMoved::NotPushed { push } => match push {
                PushGap::NoRepository => "commit not pushed: not a git repository".into(),
                PushGap::Unreadable { why } => format!("commit not pushed: unknown ({why})"),
                PushGap::NoUpstream { commit } => format!("commit {} not pushed: the branch has no upstream", short(commit)),
                PushGap::Ahead { commit, upstream, fetched_s } => {
                    // fallback: no FETCH_HEAD means no fetch was ever made, which the line says
                    let age = fetched_s.map_or_else(|| "never fetched".into(), |s| format!("last fetch {} ago", fmt_dur(Some(s as f64))));
                    format!("commit {} not pushed: not in {upstream} ({age})", short(commit))
                }
            },
            NotMoved::DirtyTree { tree } => match tree {
                TreeGap::Changed { file } => format!("tree not clean: {file}"),
                TreeGap::Unreadable { why } => format!("tree not clean: unknown ({why})"),
            },
            NotMoved::NotEligible { project, eligible } => match eligible {
                EligibleGap::NoRecord => format!("{project} has no eligibility record for any machine"),
                EligibleGap::NoMachine => format!("{project}: no machine in its eligibility record may be used"),
                EligibleGap::Unreadable { why } => format!("{project}: eligibility record unreadable ({why})"),
            },
            NotMoved::EnvMissing { machine } => format!("environment not installed on {}", machine.0),
            NotMoved::VersionDiffers { tool, here, there, machine } => format!("{tool} is {here} here, {there} on {}", machine.0),
            // fallback: a VPN read as down has no further cause
            NotMoved::VpnDown { why } => why.as_ref().map_or_else(|| "VPN down".into(), |w| format!("VPN down: state unknown ({w})")),
            NotMoved::CardBusy { machine, owners, util } => format!("{} card busy: {owners} other owners, {util}%", machine.0),
            NotMoved::OneMoved { machine, job } => format!("one moved job already on {}: {job}", machine.0),
            NotMoved::DiskFloor { machine, free_gb } => format!("disk floor on {}: {free_gb} GB free", machine.0),
        }
    }
}

fn short(commit: &str) -> &str {
    // fallback: a hash shorter than seven characters is shown whole
    commit.get(..7).unwrap_or(commit)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Stays(NotMoved),
    WouldMove { machine: MachineName },
}

impl Decision {
    /// The one line the views show.
    pub fn line(&self) -> String {
        match self {
            Decision::Stays(why) => format!("stays here: {}", why.words()),
            Decision::WouldMove { machine } => format!("would move to {} (moving is not built yet)", machine.0),
        }
    }
}

/// The eligibility record of one project, `<state>/autoon/eligible/<project>.json` (a `/` in the project's name is written
/// `__`). Stage 1 writes it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Eligibility {
    pub machines: Vec<Eligible>,
}

/// One machine on which the project's test job gave the same answer as here.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Eligible {
    pub machine: MachineName,
    /// Hash of the environment's resolved package list at the test: the record lapses when it changes (stage 1).
    pub env: String,
    /// Unix seconds the test passed.
    pub passed: f64,
    /// The test job's id here and there.
    pub here: String,
    pub there: String,
}

pub fn eligibility_path(state_dir: &Path, project: &str) -> PathBuf {
    state_dir.join("autoon/eligible").join(format!("{}.json", project.replace('/', "__")))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectFile {
    #[serde(default)]
    autoon: ProjectAutoon,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectAutoon {
    /// Tracked files that do not matter to runs, from the repository's root.
    #[serde(default)]
    ignore_dirty: Vec<String>,
}

/// The first `path` among the job's words, folder, output and fetch globs that has a `sealed` component.
fn sealed_path(rec: &JobRecord) -> Option<String> {
    let sealed = |p: &str| Path::new(p).components().any(|c| c == Component::Normal("sealed".as_ref()));
    let words = ["cmd", "cwd", "out"].into_iter().filter_map(|k| rec.str(k));
    // fallback: a job with no --fetch names no glob
    let fetch = rec.get("fetch").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let found = words.chain(fetch).flat_map(|s| s.split(|c: char| c.is_whitespace() || "'\"=:;,|&()<>".contains(c))).find(|w| sealed(w));
    found.map(String::from)
}

fn pushed(rec: &JobRecord, cwd: &Path, path: Option<&str>) -> std::result::Result<(), PushGap> {
    let unreadable = |why: String| PushGap::Unreadable { why };
    let Some(commit) = rec.str("commit") else {
        return Err(match rec.str("commit_why") {
            Some("not a git repository") => PushGap::NoRepository,
            Some(w) => unreadable(w.to_string()),
            None => unreadable("the record holds no commit".into()),
        });
    };
    let commit = commit.to_string();
    let up = git(cwd, path, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"]).map_err(unreadable)?;
    if !up.succeeded() {
        // git's words for a branch without one, and for a detached HEAD
        return Err(if up.stderr.contains("no upstream") || up.stderr.contains("does not point to a branch") {
            PushGap::NoUpstream { commit }
        } else {
            unreadable(up.stderr.trim().to_string())
        });
    }
    let upstream = up.stdout.trim().to_string();
    let has = git(cwd, path, &["merge-base", "--is-ancestor", &commit, "@{upstream}"]).map_err(unreadable)?;
    match has.code {
        Some(0) => Ok(()),
        Some(1) => {
            let fetched_s = fetch_age(cwd, path).map_err(unreadable)?;
            Err(PushGap::Ahead { commit, upstream, fetched_s })
        }
        _ => Err(unreadable(has.stderr.trim().to_string())),
    }
}

/// Seconds since the last fetch (the age of `FETCH_HEAD`); None: never fetched.
fn fetch_age(cwd: &Path, path: Option<&str>) -> std::result::Result<Option<u64>, String> {
    let o = git(cwd, path, &["rev-parse", "--git-path", "FETCH_HEAD"])?;
    if !o.succeeded() {
        return Err(o.stderr.trim().to_string());
    }
    let file = cwd.join(o.stdout.trim()); // git answers from `cwd`, or with an absolute path
    match std::fs::metadata(&file) {
        // fallback: a FETCH_HEAD dated in the future (a clock set back) reads as age 0
        Ok(m) => Ok(Some(m.modified().map_err(|e| e.to_string())?.elapsed().map_or(0, |d| d.as_secs()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

fn clean(cwd: &Path, path: Option<&str>) -> std::result::Result<(), TreeGap> {
    let unreadable = |why: String| TreeGap::Unreadable { why };
    let ask = |args: &[&str]| {
        let o = git(cwd, path, args).map_err(unreadable)?;
        if !o.succeeded() {
            return Err(unreadable(o.stderr.trim().to_string()));
        }
        Ok(o)
    };
    let root = PathBuf::from(ask(&["rev-parse", "--show-toplevel"])?.stdout.trim());
    let file = root.join(PROJECT_FILE);
    let ignore = match std::fs::read_to_string(&file) {
        Ok(text) => toml::from_str::<ProjectFile>(&text).map_err(|e| unreadable(format!("{PROJECT_FILE}: {}", e.message())))?.autoon.ignore_dirty,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(unreadable(format!("{PROJECT_FILE}: {e}"))),
    };
    let status = ask(&["status", "--porcelain", "-z", "--untracked-files=no"])?;
    let mut entries = status.stdout.split('\0').filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        // `XY path`; a rename or copy is followed by the path it came from
        let (xy, name) = entry.split_at_checked(3).ok_or_else(|| unreadable(format!("git status printed {entry:?}")))?;
        let from = if xy.contains(['R', 'C']) { entries.next() } else { None };
        for name in std::iter::once(name).chain(from) {
            if !ignore.iter().any(|i| i == name) {
                return Err(TreeGap::Changed { file: name.to_string() });
            }
        }
    }
    // an empty list from a git that could not read everything is not "clean"
    let complaint = status.stderr.trim();
    if status.stdout.is_empty() && !complaint.is_empty() {
        return Err(unreadable(complaint.to_string()));
    }
    Ok(())
}

fn eligible(cfg: &Config, project: &str) -> std::result::Result<MachineName, EligibleGap> {
    let file = eligibility_path(&cfg.state_dir, project);
    let unreadable = |why: String| EligibleGap::Unreadable { why };
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(EligibleGap::NoRecord),
        Err(e) => return Err(unreadable(format!("{}: {e}", file.display()))),
    };
    let record: Eligibility = serde_json::from_str(&text).map_err(|e| unreadable(format!("{}: {e}", file.display())))?;
    record.machines.into_iter().map(|m| m.machine).find(|m| !cfg.never_on.contains(&m.0)).ok_or(EligibleGap::NoMachine)
}

/// The first reason that applies to the waiting job `rec`, or the machine it would move to. `path`: the job's PATH, on which
/// git is found. No network call: the upstream ref is that of the last fetch, the VPN is as the dashboard last saw it.
pub fn decide(cfg: &Config, rec: &JobRecord, path: Option<&str>, now: f64) -> Decision {
    match reason(cfg, rec, path, now) {
        Err(why) => Decision::Stays(why),
        Ok(machine) => Decision::WouldMove { machine },
    }
}

fn reason(cfg: &Config, rec: &JobRecord, path: Option<&str>, now: f64) -> std::result::Result<MachineName, NotMoved> {
    let yes = |k: &str| rec.bool(k) == Some(true);
    if yes("here") {
        return Err(NotMoved::Here);
    }
    let run = [(RunKind::Check, yes("check")), (RunKind::Score, yes("score")), (RunKind::Review, rec.get("review").is_some_and(|v| !v.is_null())), (RunKind::Timing, yes("timing"))];
    if let Some((run, _)) = run.into_iter().find(|(_, is)| *is) {
        return Err(NotMoved::Run { run });
    }
    if let Some(path) = sealed_path(rec) {
        return Err(NotMoved::Sealed { path });
    }
    if rec.get("fetch").and_then(Value::as_array).is_none_or(Vec::is_empty) {
        return Err(NotMoved::NoFetch);
    }
    let Some(cwd) = rec.str("cwd").map(Path::new) else {
        return Err(NotMoved::NotPushed { push: PushGap::Unreadable { why: "the record holds no folder".into() } });
    };
    pushed(rec, cwd, path).map_err(|push| NotMoved::NotPushed { push })?;
    clean(cwd, path).map_err(|tree| NotMoved::DirtyTree { tree })?;
    // fallback: a record with no project is named as such; no eligibility record can match it
    let project = rec.str("project").unwrap_or("(no project)");
    let machine = eligible(cfg, project).map_err(|eligible| NotMoved::NotEligible { project: project.to_string(), eligible })?;
    if cfg.vpn.is_some() {
        match vpn::link_at(&cfg.state_dir, now) {
            vpn::Link::Up => {}
            vpn::Link::Down => return Err(NotMoved::VpnDown { why: None }),
            vpn::Link::Unknown(why) => return Err(NotMoved::VpnDown { why: Some(why) }),
        }
    }
    Ok(machine)
}

/// Whether the job waits on this PC for memory or for the GPU.
fn waits_here(rec: &JobRecord) -> bool {
    match rec.state() {
        "waiting" => rec.str("mem_wait").is_some_and(|w| !w.is_empty()),
        "queued" => rec.bool("gpu") == Some(true),
        _ => false,
    }
}

/// One runner's clock for its job's reason.
pub struct Watch {
    pub after: Duration,
    pub every: Duration,
    since: Option<Instant>,
    looked: Option<Instant>,
}

impl Watch {
    pub fn new(after: Duration, every: Duration) -> Watch {
        Watch { after, every, since: None, looked: None }
    }

    /// Called on every turn of a wait loop: stores the reason when it is due. Nothing with `[autoon] reasons = false`.
    pub fn tick(&mut self, cfg: &Config, state: &State, id: &str, path: Option<&str>) -> Result<()> {
        if !cfg.autoon_reasons {
            return Ok(());
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() < self.after || self.looked.is_some_and(|l| l.elapsed() < self.every) {
            return Ok(());
        }
        let rec = state.read_job(id)?;
        if !waits_here(&rec) {
            return Ok(());
        }
        self.looked = Some(Instant::now());
        let now = when::now();
        let decision = decide(cfg, &rec, path, now);
        let value = serde_json::to_value(&decision).map_err(|e| Error::Other(format!("cannot store why the job stays: {e}")))?;
        state.update_job(id, |r| r.set(KEY, json!({"t": now, "line": decision.line(), "decision": value})))?;
        Ok(())
    }
}

/// The stored line of a job that still waits here; None for any other job.
pub fn line(rec: &JobRecord) -> Option<&str> {
    // fallback: a job whose reason was never computed has none to show
    rec.get(KEY).filter(|_| waits_here(rec)).and_then(|v| v["line"].as_str())
}

#[cfg(test)]
mod tests;
