//! `GET /api/claude-files`: where the CLAUDE.md files are on each side (job.py `claude_scan`, `claude_files`, `code_folders`), for the
//! phone connector's `claude_files` tool. Nothing here writes a file. The sides come from the config, not from a table in code:
//! the WSL side is the home folder with every project root and the shared builds folder under it; the Windows side exists when
//! `win_code` is set and is that folder's parent with the folder under it.

use super::machine::SizeMap;
use super::App;
use crate::core::when;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const NAMES: [&str; 2] = ["CLAUDE.md", "CLAUDE.local.md"];
const PRUNE: [&str; 9] = ["node_modules", ".git", ".pixi", "build", "install", "install-float", ".venv", "venv", "__pycache__"];
/// Directories below a top folder that are looked into.
const DEPTH: usize = 4;
const TTL_S: f64 = 300.0;

/// One side of the machine: a root folder, how it is shown, and the folders under it that are walked.
struct Side {
    name: &'static str,
    shown: String,
    root: PathBuf,
    /// Folder names relative to `root`; the first is the code folder (its project folders are listed, and its own CLAUDE.md is `code`).
    tops: Vec<String>,
    /// The id of this side's code folder in the folder sizes (`machine::Storage`).
    size_id: &'static str,
}

/// A Windows path as the Windows side shows it: `/mnt/c/Users/user` as `C:\Users\user`; any other path as it is.
fn win_shown(p: &Path) -> String {
    let t = p.display().to_string();
    match t.strip_prefix("/mnt/").and_then(|r| r.split_once('/')) {
        Some((d, rest)) if d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic() => format!("{}:\\{}", d.to_uppercase(), rest.replace('/', "\\")),
        _ => t,
    }
}

fn sides(app: &App) -> Vec<Side> {
    let cfg = &app.ctx.cfg;
    let home = &app.ctx.home;
    let mut out = vec![];
    if let Some(w) = &cfg.win_code {
        if let (Some(root), Some(top)) = (w.parent(), w.file_name()) {
            out.push(Side { name: "Windows", shown: win_shown(root), root: root.to_path_buf(), tops: vec![top.to_string_lossy().into_owned()], size_id: "win-code" });
        }
    }
    // fallback: a project root outside the home folder has no place in the home-relative map and is left out
    let mut tops: Vec<String> = cfg.project_roots.iter().chain([&cfg.opt_root]).filter_map(|p| p.strip_prefix(home).ok().map(|r| r.display().to_string())).filter(|r| !r.is_empty()).collect();
    tops.dedup();
    out.push(Side { name: "WSL", shown: home.display().to_string(), root: home.clone(), tops, size_id: "wsl-code" });
    out.sort_by_key(|s| s.name != "Windows"); // Windows first, as Python
    out
}

/// The line count of a file's bytes: newlines, plus one for a last line with none.
fn lines_of(b: &[u8]) -> usize {
    b.iter().filter(|c| **c == b'\n').count() + usize::from(!b.is_empty() && !b.ends_with(b"\n"))
}

/// One file's record, or None if it cannot be read; a failure other than "not there" goes to `errs`.
fn entry(root: &Path, rel: &str, scope: &str, errs: &mut Vec<String>) -> Option<Value> {
    let full = root.join(rel);
    let link = match std::fs::symlink_metadata(&full) {
        // fallback: a path that is not a link has no link target
        Ok(m) if m.file_type().is_symlink() => std::fs::read_link(&full).ok().map(|l| l.display().to_string()),
        // fallback: a path that cannot be inspected has no link target; reading it fails next with the cause
        _ => None,
    };
    let b = match std::fs::read(&full) {
        Ok(b) => b,
        Err(e) => {
            if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
                errs.push(format!("{rel}: {e}"));
            }
            return None;
        }
    };
    // a file that only imports another (one "@AGENTS.md" line) is shown with that file's size
    let imp = {
        let t = String::from_utf8_lossy(&b);
        let t = t.trim();
        t.strip_prefix('@').filter(|n| !n.is_empty() && !n.contains(char::is_whitespace) && !n.contains('/')).and_then(|n| {
            // fallback: an imported file that cannot be read is left out of the record, as Python
            std::fs::read(full.parent().expect("a file has a folder").join(n)).ok().map(|ib| json!({"name": n, "lines": lines_of(&ib)}))
        })
    };
    Some(json!({"path": rel.replace(std::path::MAIN_SEPARATOR, "/"), "scope": scope, "lines": lines_of(&b), "link": link, "imp": imp}))
}

fn walk(root: &Path, rel: &str, depth: usize, code_top: &str, out: &mut Vec<Value>, errs: &mut Vec<String>) {
    let dir = root.join(rel);
    let mut ents: Vec<std::fs::DirEntry> = match std::fs::read_dir(&dir) {
        Ok(rd) => rd.filter_map(|e| match e {
            Ok(e) => Some(e),
            Err(err) => {
                errs.push(format!("{rel}: {err}"));
                None
            }
        }).collect(),
        Err(e) => {
            if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
                errs.push(format!("{rel}: {e}"));
            }
            return;
        }
    };
    ents.sort_by_key(std::fs::DirEntry::file_name);
    for e in ents {
        let name = e.file_name().to_string_lossy().into_owned();
        // fallback: an entry whose type cannot be read is named in the side's errors and skipped
        let Ok(ft) = e.file_type() else {
            errs.push(format!("{rel}/{name}: its type cannot be read"));
            continue;
        };
        if ft.is_dir() {
            if depth < DEPTH && !PRUNE.contains(&name.as_str()) && !name.starts_with('.') {
                walk(root, &format!("{rel}/{name}"), depth + 1, code_top, out, errs);
            }
        } else if NAMES.contains(&name.as_str()) && (ft.is_file() || ft.is_symlink()) {
            let scope = if rel == code_top && name == "CLAUDE.md" { "code" } else { "project" };
            if let Some(v) = entry(root, &format!("{rel}/{name}"), scope, errs) {
                out.push(v);
            }
        }
    }
}

/// The CLAUDE.md map, without sizes (job.py `claude_scan`).
fn scan(app: &App, now: f64) -> Value {
    let mut res = vec![];
    for s in sides(app) {
        let mut errs = vec![];
        let mut files = vec![];
        if let Some(e) = entry(&s.root, ".claude/CLAUDE.md", "all", &mut errs) {
            files.push(e);
        }
        // fallback: a side with no folder to walk has an empty code folder name and lists nothing
        let code_top = s.tops.first().cloned().unwrap_or_default();
        for top in &s.tops {
            walk(&s.root, top, 0, &code_top, &mut files, &mut errs);
        }
        let have: BTreeSet<String> = files
            .iter()
            .filter_map(|f| f["path"].as_str())
            .filter_map(|p| p.strip_prefix(&format!("{code_top}/")))
            .filter(|r| r.contains('/'))
            .map(|r| r.split('/').next().expect("a split has a piece").to_string())
            .collect();
        let mut dirs: Vec<String> = vec![];
        match std::fs::read_dir(s.root.join(&code_top)) {
            Ok(rd) => {
                for e in rd {
                    match e {
                        Ok(e) => {
                            let n = e.file_name().to_string_lossy().into_owned();
                            if e.file_type().is_ok_and(|t| t.is_dir()) && !n.starts_with('.') && !PRUNE.contains(&n.as_str()) {
                                dirs.push(n);
                            }
                        }
                        Err(err) => errs.push(format!("{code_top}: {err}")),
                    }
                }
            }
            Err(e) => {
                if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
                    errs.push(format!("{code_top}: {e}"));
                }
            }
        }
        dirs.sort();
        let bare = dirs.iter().filter(|n| !have.contains(*n)).count();
        let mut side = json!({"name": s.name, "root": s.shown, "files": files, "bare": bare, "dirs": dirs, "have": have.into_iter().collect::<Vec<_>>()});
        if !errs.is_empty() {
            side["errors"] = json!(errs); // extra key while a path cannot be read: the view says it is incomplete
        }
        res.push(side);
    }
    json!({"t": now, "sides": res})
}

/// The scan plus each code folder's size and whether it has its own CLAUDE.md (job.py `code_folders`).
fn with_sizes(app: &App, mut v: Value, sizes: &SizeMap, sized_t: Option<f64>) -> Value {
    let by_name: Vec<(&'static str, &'static str)> = sides(app).iter().map(|s| (s.name, s.size_id)).collect();
    for sd in v["sides"].as_array_mut().expect("the scan has sides") {
        let id = by_name.iter().find(|(n, _)| Some(*n) == sd["name"].as_str()).map(|(_, i)| *i).expect("a side of the scan is a configured side");
        // fallback: a side without a have list has no folders with their own file
        let have: Vec<String> = sd["have"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        let folders: Vec<Value> = sd["dirs"]
            .as_array()
            .into_iter()
            // fallback: a folder list entry that is not text is not a folder name
            .flatten()
            .filter_map(Value::as_str)
            .map(|n| json!({"name": n, "size": sizes.get(id).and_then(|m| m.get(n)), "md": have.iter().any(|h| h == n)}))
            .collect();
        sd["folders"] = json!(folders);
    }
    v["sized_t"] = json!(sized_t);
    v
}

/// The cached map: a scan is kept 5 minutes; the first request waits for the first scan.
#[derive(Default)]
pub struct ClaudeFiles {
    cache: Mutex<Option<(f64, Value)>>,
    /// One scan at a time (a walk over the Windows mount is slow).
    busy: Mutex<()>,
}

impl ClaudeFiles {
    pub fn get(&self, app: &Arc<App>) -> Result<Value, String> {
        let now = when::now();
        let fresh = |c: &Option<(f64, Value)>| c.as_ref().filter(|(t, _)| now - t < TTL_S).map(|(_, v)| v.clone());
        let cached = fresh(&self.cache.lock().expect("claude files lock"));
        let v = match cached {
            Some(v) => v,
            None => {
                let _one = self.busy.lock().expect("claude files busy lock");
                // another request may have finished the scan while this one waited
                let again = fresh(&self.cache.lock().expect("claude files lock"));
                match again {
                    Some(v) => v,
                    None => {
                        let v = scan(app, now);
                        *self.cache.lock().expect("claude files lock") = Some((now, v.clone()));
                        v
                    }
                }
            }
        };
        let (sizes, t) = app.storage.sizes_now().map_err(|e| e.to_string())?;
        Ok(with_sizes(app, v, &sizes, t))
    }
}
