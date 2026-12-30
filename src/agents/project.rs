//! Which projects a session works on: names found in paths and commands, the main project of a Git worktree, the project folder's
//! place for the Sessions map (job.py `projects_in`, `main_project`, `project_dir`, `project_label`, `work_projects`, `norm_path`).
//!
//! No machine path lives here: the folders come from `Config` (`project_roots`, `opt_root`, `win_code`, `claude_homes`).

use crate::core::config::Config;
use crate::core::fallback;
use crate::web::labels::label_of_main as label_of;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `(host, path)` of a project folder, for the Sessions map.
pub type ProjectDir = (Option<String>, Option<String>);

/// Whether a path is a note, not work: a correspondence.md, or under a plan/ .claude/ scratch/ tmp/ Temp/ folder.
pub fn is_note(path: &str) -> bool {
    static NOTE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    NOTE.get_or_init(|| Regex::new(r"(?i)correspondence\.md|(?:^|/)(?:plan|\.claude|scratch|scratchpad|tmp|temp)(?:/|$)").expect("fixed pattern")).is_match(path)
}

const PNAME: &str = r#"([^/\s"'`;|&)<>,*?]+)"#;

/// Folders and path patterns of one machine, built once from the config.
pub struct Places {
    pub home: PathBuf,
    /// The first project root (Python `CODE`).
    pub code: PathBuf,
    pub opt: PathBuf,
    pub win_code: Option<PathBuf>,
    /// `(host, home)` of each `.claude` folder: `windows` when it lies under `/mnt/`, else `wsl`.
    pub claude_homes: Vec<(String, PathBuf)>,
    /// `(host, home)` of each other provider's sessions folder, laid out as a `.claude` folder (`agents::provider`); kept apart from
    /// `claude_homes`, whose first and Windows entries also stand for Claude's settings and launcher.
    pub agent_homes: Vec<(String, PathBuf)>,
    pub desktop_sessions: Option<PathBuf>,
    pub roster: PathBuf,
    re_win: Option<Regex>,
    re_lnx: Regex,
    code_name: String,
    main_cache: Mutex<HashMap<String, (Instant, String)>>,
    path_cache: Mutex<HashMap<String, (Instant, Option<String>)>>,
    dir_cache: Mutex<HashMap<String, (Instant, ProjectDir)>>,
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).expect("a folder path has a last part")
}

/// The host label of a `.claude` folder: Windows folders are seen through `/mnt/<drive>/`.
pub fn host_of_home(p: &Path) -> &'static str {
    if p.starts_with("/mnt/") {
        "windows"
    } else {
        "wsl"
    }
}

impl Places {
    /// Every folder that holds agent sessions: Claude's, then the other providers'.
    pub fn session_homes(&self) -> impl Iterator<Item = &(String, PathBuf)> {
        self.claude_homes.iter().chain(self.agent_homes.iter())
    }

    pub fn from_config(cfg: &Config, home: &Path) -> Places {
        let code = cfg.project_roots.first().cloned().expect("config has at least one project root");
        let code_name = file_name(&code);
        let opt_name = file_name(&cfg.opt_root);
        let h = regex::escape(&home.to_string_lossy());
        // compiles-each-call: built from the configured folders, once per process
        let re_lnx = Regex::new(&format!(r"(?:{h}|~|\$HOME|\$\{{HOME\}})/({}|{})/{PNAME}", regex::escape(&code_name), regex::escape(&opt_name))).expect("pattern built from escaped names");
        // the Windows user comes from the `Users/<user>` part of the Windows project folder
        let re_win = cfg.win_code.as_ref().and_then(|w| {
            let s = w.to_string_lossy().into_owned();
            let user = s.split("/Users/").nth(1).and_then(|r| r.split('/').next()).map(String::from)?;
            let name = file_name(w);
            // compiles-each-call: built from the Windows user, once per process
            Some(Regex::new(&format!(r"(?i)(?:[a-z]:|/mnt/[a-z]|/[a-z])/Users/{}/({}|Desktop)/{PNAME}", regex::escape(&user), regex::escape(&name))).expect("pattern built from escaped names"))
        });
        let claude_homes = cfg.claude_homes.iter().map(|p| (host_of_home(p).to_string(), p.clone())).collect();
        Places {
            home: home.to_path_buf(),
            code,
            opt: cfg.opt_root.clone(),
            win_code: cfg.win_code.clone(),
            claude_homes,
            agent_homes: vec![("wsl".to_string(), super::provider::local_home(&cfg.state_dir))],
            desktop_sessions: cfg.desktop_sessions.clone(),
            roster: cfg.roster.clone(),
            re_win,
            re_lnx,
            code_name,
            main_cache: Mutex::new(HashMap::new()),
            path_cache: Mutex::new(HashMap::new()),
            dir_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Project names found in a path or shell command (`Code/<p>`, `Desktop/<p>`, `opt/<p>`), in order of appearance.
    pub fn projects_in(&self, text: &str) -> Vec<String> {
        let s = text.replace('\\', "/");
        let mut found: Vec<(usize, String)> = vec![];
        if let Some(re) = &self.re_win {
            for m in re.captures_iter(&s) {
                let p = m[2].trim_end_matches('.');
                if !p.is_empty() {
                    let at = m.get(0).expect("whole match").start();
                    found.push((at, if m[1].eq_ignore_ascii_case(&file_name_of_win(&self.win_code)) { p.to_string() } else { format!("Desktop/{p}") }));
                }
            }
        }
        for m in self.re_lnx.captures_iter(&s) {
            let p = m[2].trim_end_matches('.');
            if !p.is_empty() {
                found.push((m.get(0).expect("whole match").start(), if m[1] == self.code_name { p.to_string() } else { format!("opt/{p}") }));
            }
        }
        found.sort();
        found.into_iter().map(|(_, p)| p).collect()
    }

    /// `projects_in(text)` without the notes: a word naming a correspondence.md, a plan/ .claude/ scratch/ tmp/ Temp/ folder is not work.
    pub fn work_projects(&self, text: &str) -> Vec<String> {
        if !text.contains(['/', '\\', '~', '$']) {
            return vec![];
        }
        let t = text.replace('\\', "/");
        let kept: Vec<&str> = t.split_whitespace().filter(|w| !is_note(w)).collect();
        self.projects_in(&kept.join(" ")).into_iter().filter(|p| !p.starts_with('$') && !p.contains('*')).collect()
    }

    /// Windows, `\\wsl` and `~` paths to the WSL form.
    pub fn norm_path(&self, p: &str) -> String {
        let mut p = p.replace('\\', "/");
        static DRIVE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        if let Some(c) = DRIVE.get_or_init(|| Regex::new(r"^([A-Za-z]):/").expect("fixed pattern")).captures(&p) {
            p = format!("/mnt/{}/{}", c[1].to_lowercase(), &p[3..]);
        }
        static WSL_SHARE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let p2 = WSL_SHARE.get_or_init(|| Regex::new(r"(?i)^//wsl[.$a-z]*/Ubuntu/").expect("fixed pattern")).replace(&p, "/").into_owned();
        if let Some(rest) = p2.strip_prefix("~/") {
            return format!("{}/{rest}", self.home.display());
        }
        p2
    }

    /// A Git worktree's project name -> the main checkout's project name, in the same form. A folder whose `.git` is a regular file
    /// with a `gitdir: <main>/.git/worktrees/<x>` line is a worktree; anything else comes back unchanged. Cached for 120 s.
    pub fn main_project(&self, name: &str) -> String {
        if name.is_empty() {
            return String::new();
        }
        if let Some((t, v)) = self.main_cache.lock().expect("cache lock").get(name) {
            if t.elapsed() < Duration::from_secs(120) {
                return v.clone();
            }
        }
        let out = self.main_project_uncached(name);
        let mut c = self.main_cache.lock().expect("cache lock");
        if c.len() > 500 {
            c.clear();
        }
        c.insert(name.to_string(), (Instant::now(), out.clone()));
        out
    }

    fn main_project_uncached(&self, name: &str) -> String {
        let mut n = name.replace('\\', "/");
        n = n.trim_end_matches('/').to_string();
        for (base, pre) in [(&self.code, ""), (&self.opt, "opt/")] {
            let b = format!("{}/", base.display());
            if let Some(rest) = n.strip_prefix(&b) {
                n = format!("{pre}{rest}");
                break;
            }
        }
        let parts: Vec<&str> = n.trim_matches('/').split('/').collect();
        let folder = if parts.len() == 1 {
            let c = self.code.join(parts[0]);
            Some(if c.exists() { c } else { self.opt.join(parts[0]) })
        } else if parts.len() == 2 && parts[0] == "opt" {
            Some(self.opt.join(parts[1]))
        } else {
            None
        };
        // fallback: no main checkout found: not a worktree, so the name stands
        folder.and_then(|f| self.main_of_worktree(&f)).unwrap_or_else(|| name.to_string())
    }

    /// The main project of the worktree checked out in `folder` (its `.git` is a file naming `<main>/.git/worktrees/<x>`), else None.
    fn main_of_worktree(&self, folder: &Path) -> Option<String> {
        let gitfile = folder.join(".git");
        if !gitfile.is_file() {
            return None;
        }
        let text = match std::fs::read_to_string(&gitfile) {
            Ok(t) => t,
            Err(e) => {
                // fallback: Python does the same: a `.git` file that cannot be read leaves the name as it was
                fallback::used_once(&gitfile.display().to_string(), "worktree name", e, "the folder's own name");
                return None;
            }
        };
        let head: String = text.chars().take(2000).collect();
        static GITDIR: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let c = GITDIR.get_or_init(|| Regex::new(r"^gitdir:\s*(.+?)\s*$").expect("fixed pattern")).captures(head.trim())?;
        let gd = c[1].to_string();
        let i = gd.find("/.git/worktrees/").filter(|i| *i > 0)?;
        let main = Path::new(&gd[..i]);
        if main.parent() == Some(self.code.as_path()) {
            return Some(file_name(main));
        }
        (main.parent() == Some(self.opt.as_path())).then(|| format!("opt/{}", file_name(main)))
    }

    /// The folders that hold projects, with the prefix of their project names.
    fn project_bases(&self) -> impl Iterator<Item = (&Path, &'static str)> {
        [(Some(&self.code), ""), (Some(&self.opt), "opt/"), (self.win_code.as_ref(), "")].into_iter().filter_map(|(b, pre)| b.map(|b| (b.as_path(), pre)))
    }

    /// Whether `path` is a project folder's parent or lies below one.
    pub fn under_project_bases(&self, path: &str) -> bool {
        let p = self.norm_path(path);
        self.project_bases().any(|(b, _)| Path::new(&p).starts_with(b))
    }

    /// The project a file or folder lies in: the main project of the worktree around it, else the project folder below a base.
    /// None outside them, at a base itself and in a dot folder. Cached for 120 s.
    pub fn project_of(&self, path: &str) -> Option<String> {
        if let Some((t, v)) = self.path_cache.lock().expect("cache lock").get(path) {
            if t.elapsed() < Duration::from_secs(120) {
                return v.clone();
            }
        }
        let p = self.norm_path(path);
        let out = self.project_bases().find_map(|(base, pre)| {
            let rest = Path::new(&p).strip_prefix(base).ok()?; // fallback: a path outside this base is tried against the next one
            let mut dir = base.to_path_buf();
            for part in rest.components() {
                dir.push(part);
                if let Some(main) = self.main_of_worktree(&dir) {
                    return Some(main);
                }
            }
            let first = rest.components().next()?.as_os_str().to_string_lossy().into_owned();
            (!first.starts_with('.') && base.join(&first).is_dir()).then(|| format!("{pre}{first}"))
        });
        let mut c = self.path_cache.lock().expect("cache lock");
        if c.len() > 5000 {
            c.clear();
        }
        c.insert(path.to_string(), (Instant::now(), out.clone()));
        out
    }

    /// `alpha_beta_gamma` -> `Alpha beta gamma`; a worktree shows under its main project.
    pub fn project_label(&self, name: Option<&str>) -> Option<String> {
        let n = name?.trim();
        if n.is_empty() {
            return None;
        }
        let n = n.replace('\\', "/");
        label_of(Some(&self.main_project(n.trim_end_matches('/'))))
    }

    /// Where a project folder lives, for the Sessions map: `("wsl", "~/Code/x")`, `("wsl", "~/opt/x")`, `("win", "C:\\...")`, else `(None, None)`.
    pub fn project_dir(&self, name: &str) -> ProjectDir {
        if let Some((t, v)) = self.dir_cache.lock().expect("cache lock").get(name) {
            if t.elapsed() < Duration::from_secs(60) {
                return v.clone();
            }
        }
        let mut out = (None, None);
        if let Some(rest) = name.strip_prefix("opt/") {
            if self.opt.join(rest).is_dir() {
                out = (Some("wsl".into()), Some(format!("~/{}/{rest}", file_name(&self.opt))));
            }
        } else if !name.is_empty() && !name.contains('/') {
            if self.code.join(name).is_dir() {
                out = (Some("wsl".into()), Some(format!("~/{}/{name}", self.code_name)));
            } else if let Some(w) = self.win_code.as_ref().filter(|w| w.join(name).is_dir()) {
                let full = w.join(name).to_string_lossy().into_owned();
                static MNT: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
                let win = MNT.get_or_init(|| Regex::new(r"^/mnt/([a-z])/(.*)$").expect("fixed pattern")).captures(&full).map(|c| format!("{}:\\{}", c[1].to_uppercase(), c[2].replace('/', "\\")));
                out = (Some("win".into()), Some(win.unwrap_or(full))); // fallback: a Windows path with no drive letter is shown as it is
            }
        }
        self.dir_cache.lock().expect("cache lock").insert(name.to_string(), (Instant::now(), out.clone()));
        out
    }

    /// `{name, label, dir, path, note}` of one project, plus extra keys.
    pub fn proj_entry(&self, p: &str, extra: &[(&str, Value)]) -> Value {
        let (d, path) = self.project_dir(p);
        let mut v = json!({"name": p, "label": self.project_label(Some(p)), "dir": d, "path": path, "note": null});
        for (k, x) in extra {
            v[*k] = x.clone();
        }
        v
    }
}

fn file_name_of_win(w: &Option<PathBuf>) -> String {
    w.as_ref().map(|p| file_name(p)).expect("a Windows pattern exists only with a Windows folder")
}

/// `""` below 10 compactions, `"soon"` from 10, `"now"` from 12.
pub fn compact_flag(n: usize) -> &'static str {
    if n >= 12 {
        "now"
    } else if n >= 10 {
        "soon"
    } else {
        ""
    }
}
