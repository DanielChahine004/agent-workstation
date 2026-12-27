//! `job loop`: chosen projects keep working while the user is away (spec of the loop core). The loops are in
//! `<state_dir>/loops.json`, the decisions in `<state_dir>/loop_decisions/<project>.jsonl`; nothing of it is written into a project.

pub mod approve;
pub mod ask;
pub mod away;
pub mod judge;
pub mod stop;
pub mod web;

use crate::core::config::Config;
use crate::core::state::{create_dir_all, write_atomic, FileLock, Mode};
use crate::web::plan::projects::{doc_session_ids, Projects};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Why a session is allowed to stop until the user writes or one of its jobs ends.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rest {
    pub at: f64,
    pub why: String,
    /// Written by the hook when the passes did nothing; a background task's end also ends it.
    #[serde(default)]
    pub spinning: bool,
    /// The user told the session to stop or wait: the away wake leaves it.
    #[serde(default)]
    pub user: bool,
}

/// One thing a stopped session waits for, and since when the loop has seen it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Wait {
    pub what: String,
    pub since: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionLoop {
    pub passes: u32,
    /// When the last pass began; none after the session was let stop.
    pub last_block: Option<f64>,
    /// Passes in a row that took under 60 s.
    pub quick: u32,
    /// What the session waited for when it last stopped: jobs, background tasks, crons.
    #[serde(default)]
    pub waits: Vec<Wait>,
    /// Ids of background tasks seen running, and of those seen ended.
    #[serde(default)]
    pub running: BTreeSet<String>,
    #[serde(default)]
    pub ended: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Loop {
    pub dir: PathBuf,
    pub on: bool,
    pub since: f64,
    pub until: f64,
    pub passes: u32,
    pub used: u32,
    /// The session that switched it on; none when the user did.
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionLoop>,
    /// Set by `job away on` only: the local day `used` counts, so that `passes` is per day.
    #[serde(default)]
    pub day: Option<String>,
}

impl Loop {
    /// Switched on and before its end.
    pub fn active(&self, now: f64) -> bool {
        self.on && now < self.until
    }

    /// The passes used that count against `passes`: a loop that renews daily counts today's only.
    pub fn used_now(&self, now: f64) -> Result<u32, String> {
        Ok(match &self.day {
            Some(d) if *d != away::day_of(now)? => 0,
            _ => self.used,
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Loops {
    /// By project folder name.
    #[serde(default)]
    pub projects: BTreeMap<String, Loop>,
    /// By session id.
    #[serde(default)]
    pub rests: BTreeMap<String, Rest>,
    /// The last `job away on` span.
    #[serde(default)]
    pub away: Option<away::Span>,
}

fn file(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("loops.json")
}

/// The loops; no file means none were ever switched on.
pub fn load(cfg: &Config) -> Result<Loops, String> {
    let path = file(cfg);
    match std::fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{} is damaged: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Loops::default()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Move a damaged loops.json out of the way; the new name.
pub fn set_aside(cfg: &Config) -> Result<PathBuf, String> {
    let _lock = FileLock::acquire(&cfg.state_dir.join("loops.lock")).map_err(|e| e.to_string())?;
    let to = cfg.state_dir.join(format!("loops.json.damaged-{:.0}", crate::core::when::now()));
    crate::core::state::rename(&file(cfg), &to).map_err(|e| e.to_string())?;
    Ok(to)
}

/// Read, change and write under the lock.
pub fn change<T>(cfg: &Config, f: impl FnOnce(&mut Loops) -> Result<T, String>) -> Result<T, String> {
    create_dir_all(&cfg.state_dir).map_err(|e| e.to_string())?;
    let _lock = FileLock::acquire(&cfg.state_dir.join("loops.lock")).map_err(|e| e.to_string())?;
    let mut loops = load(cfg)?;
    let out = f(&mut loops)?;
    let text = serde_json::to_string_pretty(&loops).map_err(|e| format!("cannot write the loops: {e}"))?;
    write_atomic(&file(cfg), text.as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The `## Objective` section of the project's CLAUDE.md, whole; an error when it or one of its three required lines is missing.
pub fn objective(dir: &Path) -> Result<String, String> {
    let path = dir.join("CLAUDE.md");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut lines = text.lines().skip_while(|l| l.trim_end() != "## Objective");
    if lines.next().is_none() {
        return Err(format!("{} has no `## Objective` section", path.display()));
    }
    let body: Vec<&str> = lines.take_while(|l| !l.starts_with("## ") && !l.starts_with("# ")).collect();
    for key in ["Objective:", "Constraints:", "Measures:"] {
        if !body.iter().any(|l| l.trim_start_matches([' ', '-', '*']).starts_with(key)) {
            return Err(format!("the `## Objective` section of {} has no `{key}` line", path.display()));
        }
    }
    Ok(body.join("\n").trim().to_string())
}

/// The session ids this looped folder's correspondence.md names. A file that cannot be read is warned about and names none.
/// `only` names the one session asked about: a file without its text is not parsed (compiling the patterns is the slow part).
fn named_in(dir: &Path, only: Option<&str>) -> Vec<String> {
    let md = dir.join("correspondence.md");
    match std::fs::read_to_string(&md) {
        Ok(t) if only.is_some_and(|s| !t.contains(s)) => vec![],
        Ok(t) => doc_session_ids(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => {
            // fallback: named on stderr; the session is then placed by its folder
            eprintln!("job loop: cannot read {}: {e}; its sessions are placed by their folder", md.display());
            vec![]
        }
    }
}

/// Which projects' correspondence.md names which session, by folder name: the looped folders (`dirs`) and every project.
pub fn claims(cfg: &Config, home: &Path, dirs: &[(&str, &Path)], now: f64) -> BTreeMap<String, BTreeSet<String>> {
    let (homes, skipped) = Projects::new(cfg.project_roots.clone(), cfg.opt_root.clone(), None, home).session_homes(now);
    for (path, cause) in skipped {
        eprintln!("job loop: {path} is skipped: {cause}");
    }
    let last = |p: &String| p.rsplit('/').next().expect("a split has a last piece").to_string();
    let mut out: BTreeMap<String, BTreeSet<String>> = homes.iter().map(|(s, p)| (s.clone(), p.iter().map(last).collect())).collect();
    for (name, dir) in dirs {
        for sid in named_in(dir, None) {
            out.entry(sid).or_default().insert(name.to_string());
        }
    }
    out
}

/// True when `cwd` lies in `dir`, itself or as a Git worktree of it.
pub fn inside(cwd: &Path, dir: &Path) -> Result<bool, String> {
    Ok(cwd.starts_with(dir) || main_checkout(cwd)?.starts_with(dir))
}

/// The project of the loop this session belongs to, if that loop is on. The one project whose correspondence.md names the
/// session wins; else the project holding `cwd`. A session that several projects name belongs to none (`loop status` says so).
/// Only the looped projects are read unless one of them may be the session's, so a session with no loop pays nothing.
pub fn project_of(cfg: &Config, home: &Path, loops: &Loops, session: &str, cwd: &Path, now: f64) -> Result<Option<String>, String> {
    let active: Vec<(&str, &Path)> = loops.projects.iter().filter(|(_, l)| l.active(now)).map(|(n, l)| (n.as_str(), l.dir.as_path())).collect();
    let mut hit = None;
    for (name, dir) in &active {
        if named_in(dir, Some(session)).iter().any(|s| s == session) {
            hit = Some(*name);
            break;
        }
    }
    if hit.is_none() {
        for (name, dir) in &active {
            if inside(cwd, dir)? {
                hit = Some(*name);
                break;
            }
        }
    }
    let Some(hit) = hit else { return Ok(None) };
    // another project may claim the session: the one that names it wins, and several are a clash
    match claims(cfg, home, &active, now).get(session) {
        None => Ok(Some(hit.to_string())),
        Some(named) => {
            let only = named.iter().next().filter(|_| named.len() == 1);
            Ok(only.filter(|n| active.iter().any(|(a, _)| a == n)).cloned())
        }
    }
}

/// A folder inside a Git worktree -> the main checkout; any other folder unchanged.
pub fn main_checkout(cwd: &Path) -> Result<PathBuf, String> {
    for top in cwd.ancestors() {
        let git = top.join(".git");
        if git.is_dir() {
            break;
        }
        if git.is_file() {
            let text = std::fs::read_to_string(&git).map_err(|e| format!("cannot read {}: {e}", git.display()))?;
            if let Some((main, _)) = text.trim().strip_prefix("gitdir:").and_then(|g| g.trim().split_once("/.git/worktrees/")) {
                return Ok(PathBuf::from(main));
            }
            break;
        }
    }
    Ok(cwd.to_path_buf())
}

fn decisions_file(cfg: &Config, project: &str) -> PathBuf {
    cfg.state_dir.join("loop_decisions").join(format!("{project}.jsonl"))
}

/// Append one decision record.
pub fn record(cfg: &Config, project: &str, rec: &Value) -> Result<(), String> {
    record_in(&cfg.state_dir, project, rec)
}

/// [`record`] when only the state folder is known.
pub fn record_in(state_dir: &Path, project: &str, rec: &Value) -> Result<(), String> {
    let path = state_dir.join("loop_decisions").join(format!("{project}.jsonl"));
    create_dir_all(path.parent().expect("the file is in a folder")).map_err(|e| e.to_string())?;
    crate::core::state::append(&path, format!("{rec}\n").as_bytes()).map_err(|e| e.to_string())
}

/// The project's records, oldest first.
pub fn records(cfg: &Config, project: &str) -> Result<Vec<Value>, String> {
    let path = decisions_file(cfg, project);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()).map(|(i, l)| serde_json::from_str(l).map_err(|e| format!("{} line {}: {e}", path.display(), i + 1))).collect()
}
