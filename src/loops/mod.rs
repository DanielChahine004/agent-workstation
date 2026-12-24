//! `job loop`: chosen projects keep working while the user is away (spec of the loop core). The loops are in
//! `<state_dir>/loops.json`, the decisions in `<state_dir>/loop_decisions/<project>.jsonl`; nothing of it is written into a project.

pub mod approve;
pub mod ask;
pub mod judge;
pub mod stop;
pub mod web;

use crate::core::config::Config;
use crate::core::state::{create_dir_all, write_atomic, FileLock, Mode};
use crate::web::plan::projects::{doc_session_ids, Projects};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Why a session is allowed to stop until the user writes or one of its jobs ends.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rest {
    pub at: f64,
    pub why: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionLoop {
    pub passes: u32,
    /// When the last pass began; none after the session was let stop.
    pub last_block: Option<f64>,
    /// Passes in a row that took under 60 s.
    pub quick: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Loop {
    pub dir: PathBuf,
    pub on: bool,
    pub since: f64,
    pub until: f64,
    pub passes: u32,
    pub used: u32,
    #[serde(default)]
    pub sessions: BTreeMap<String, SessionLoop>,
}

impl Loop {
    /// Switched on and before its end.
    pub fn active(&self, now: f64) -> bool {
        self.on && now < self.until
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

/// The project of the loop this session belongs to, if that loop is on. A project whose correspondence.md names the session
/// wins; else the project holding `cwd`.
pub fn project_of(cfg: &Config, home: &Path, loops: &Loops, session: &str, cwd: &Path, now: f64) -> Result<Option<String>, String> {
    let active: Vec<(&String, &Loop)> = loops.projects.iter().filter(|(_, l)| l.active(now)).collect();
    if active.is_empty() {
        return Ok(None);
    }
    for (name, l) in &active {
        let md = l.dir.join("correspondence.md");
        match std::fs::read_to_string(&md) {
            Ok(t) if doc_session_ids(&t).iter().any(|s| s == session) => return Ok(Some((*name).clone())),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot read {}: {e}", md.display())),
        }
    }
    // a project with no loop may claim the session
    let (homes, skipped) = Projects::new(cfg.project_roots.clone(), cfg.opt_root.clone(), None, home).session_homes(now);
    for (path, cause) in skipped {
        eprintln!("job loop: {path} is skipped: {cause}");
    }
    if homes.contains_key(session) {
        return Ok(None);
    }
    let holding = |d: &Path| active.iter().find(|(_, l)| d.starts_with(&l.dir)).map(|(n, _)| (*n).clone());
    match holding(cwd) {
        Some(n) => Ok(Some(n)),
        // a Git worktree counts as its main checkout
        None => Ok(holding(&main_checkout(cwd)?)),
    }
}

/// A folder inside a Git worktree -> the main checkout; any other folder unchanged.
fn main_checkout(cwd: &Path) -> Result<PathBuf, String> {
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
    let path = decisions_file(cfg, project);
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
