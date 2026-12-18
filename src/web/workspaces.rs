//! The Workspaces view of the Machine tab: what lives in each code folder and in the shared builds folder (job.py
//! `_workspaces_facts`, `workspaces_build`, 2310-2700). Facts come from the file system (stat, a few small files, no git
//! process); sizes come from `du` (see `machine`). Nothing here runs a command or writes a file.

use crate::core::fallback;
use crate::core::{Error, Result};
use crate::web::labels::project_label;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

/// One folder of a root, as read from the file system.
#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    pub name: String,
    /// `main`, `worktree` or `other` for a folder holding `.git`.
    pub git: Option<String>,
    pub of: Option<String>,
    pub branch: Option<String>,
    pub remote: Option<String>,
    pub repo: Option<String>,
    pub build: Option<Value>,
    pub corr: bool,
    pub md: bool,
    pub pins: Vec<Value>,
    /// Why this folder could not be looked at (an unreadable folder, a link whose target is gone); its other facts are then unknown, not "none".
    pub error: Option<String>,
}

/// A root (`~/Code`, a Windows code folder, `~/opt`) and its folders.
#[derive(Debug, Clone, PartialEq)]
pub struct RootFacts {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    /// Where the root's folder sizes are kept (`machine::Sizes`).
    pub key: String,
    pub facts: Vec<Fact>,
    /// Why this root could not be listed (the folders it has are still shown); set only on a failure.
    pub error: Option<String>,
}

/// A root before it is scanned.
#[derive(Debug, Clone, PartialEq)]
pub struct RootSpec {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
}

// ---------------------------------------------------------------- reading files

thread_local! {
    /// `path: cause` of each read in this thread that failed for a reason other than "not there"; a root scan collects them per folder.
    static READ_ERRS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn note_read_error(p: &Path, e: &std::io::Error) {
    if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
        READ_ERRS.with(|v| v.borrow_mut().push(format!("{}: {e}", p.display())));
    }
}

/// Take the read errors noted in this thread since the last take.
fn take_read_errors() -> Vec<String> {
    READ_ERRS.with(|v| std::mem::take(&mut *v.borrow_mut()))
}

/// The text of a file; a file that is absent, or a path that is not a folder, is `None`. Any other failure is logged and counted
/// (one folder with a damaged or unreadable file does not take the whole view down), noted for the folder's `error`
/// ([`take_read_errors`]), and also gives `None`.
fn rd(p: &Path) -> Option<String> {
    let r = std::fs::read(p);
    if let Err(e) = &r {
        note_read_error(p, e);
    }
    fallback::gone(r, "workspace file", p).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// A folder's entry names; an absent folder or a file is `None`, as with [`rd`].
fn ls(p: &Path) -> Option<Vec<String>> {
    let r = std::fs::read_dir(p);
    if let Err(e) = &r {
        note_read_error(p, e);
    }
    let rd = fallback::gone(r, "workspace folder", p)?;
    let mut v = Vec::new();
    for e in rd {
        // fallback: an entry that cannot be read is logged and left out like an unreadable folder
        if let Some(e) = fallback::gone(e, "workspace folder entry", p) {
            v.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    Some(v)
}

// ---------------------------------------------------------------- git facts

/// `owner/name` for a github.com remote (https or ssh forms, with or without `.git`), else None (job.py `normalize_github_remote`).
pub fn normalize_github_remote(url: Option<&str>) -> Option<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = re(&R, r"^\s*(?:(?:https?|ssh|git)://(?:[^@/]+@)?|[\w.-]+@)github\.com[:/]+([\w.-]+)/([\w.-]+?)(?:\.git)?/?\s*$");
    r.captures(url?).map(|m| format!("{}/{}", &m[1], &m[2]))
}

/// The url of `[remote "origin"]` in a git config text (job.py `origin_url`).
pub fn origin_url(config: &str) -> Option<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let head = re(&R, r#"^\[remote\s+"origin"\]$"#);
    let mut inside = false;
    for line in config.lines() {
        let s = line.trim();
        if s.starts_with('[') {
            inside = head.is_match(s);
        } else if inside {
            // fallback: a config line without an equals sign has no key
            let (k, v) = s.split_once('=').unwrap_or((s, ""));
            if k.trim() == "url" {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// The remote without credentials (`//user:token@host` becomes `//host`).
pub fn clean_remote(url: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"//[^@/]+@").replace_all(url, "//").into_owned()
}

/// A path written in a `.git` file, as this server can open it (a Windows drive path maps to `/mnt/<drive>`).
fn git_path(p: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    match re(&R, r"^([A-Za-z]):[\\/](.*)$").captures(p) {
        Some(m) => format!("/mnt/{}/{}", m[1].to_lowercase(), m[2].replace('\\', "/")),
        None => p.to_string(),
    }
}

/// For a folder holding `.git`: (kind, main folder). `main`: `.git` is a folder; `worktree`: `.git` is a file leading to another
/// clone's `.git` through its `commondir` file; None: a submodule or something unreadable (job.py `checkout_main`).
pub fn checkout_main(d: &Path) -> Option<(&'static str, PathBuf)> {
    let g = d.join(".git");
    if g.is_dir() {
        return Some(("main", d.to_path_buf()));
    }
    if !g.is_file() {
        return None;
    }
    let text = rd(&g)?;
    let first = text.trim();
    let gitdir = git_path(first.strip_prefix("gitdir:")?.trim());
    let mut gitdir = PathBuf::from(gitdir);
    if !gitdir.is_absolute() {
        gitdir = d.join(gitdir);
    }
    let common_rel = rd(&gitdir.join("commondir"))?;
    // fallback: a commondir that does not resolve (the main clone was moved) is no worktree of a known clone
    let common = std::fs::canonicalize(gitdir.join(common_rel.trim())).ok()?;
    (common.file_name().is_some_and(|n| n == ".git")).then(|| ("worktree", common.parent().expect("a .git folder has a parent").to_path_buf()))
}

/// (git dir, common git dir) of a checkout.
fn git_dirs(d: &Path) -> Option<(PathBuf, PathBuf)> {
    let g = d.join(".git");
    if g.is_dir() {
        return Some((g.clone(), g));
    }
    let text = rd(&g)?;
    let rest = text.trim().strip_prefix("gitdir:")?;
    let mut gd = PathBuf::from(git_path(rest.trim()));
    if !gd.is_absolute() {
        gd = d.join(gd);
    }
    // fallback: no commondir file or one that does not resolve means this git dir is its own common dir
    let common = rd(&gd.join("commondir")).and_then(|c| std::fs::canonicalize(gd.join(c.trim())).ok()).unwrap_or_else(|| gd.clone());
    Some((gd, common))
}

/// (branch, commit hash) of a checkout's HEAD, read from files (job.py `_git_head`).
pub fn git_head(d: &Path) -> (Option<String>, Option<String>) {
    let Some((gd, common)) = git_dirs(d) else { return (None, None) };
    let Some(head) = rd(&gd.join("HEAD")) else { return (None, None) };
    let head = head.trim();
    let Some(r) = head.strip_prefix("ref:") else { return (None, (!head.is_empty()).then(|| head.to_string())) };
    let r = r.trim();
    // fallback: a ref outside refs/heads keeps its full name
    let branch = r.strip_prefix("refs/heads/").unwrap_or(r).to_string();
    for base in [&gd, &common] {
        if let Some(t) = rd(&base.join(r)) {
            let t = t.trim();
            return (Some(branch), (!t.is_empty()).then(|| t.to_string()));
        }
    }
    if let Some(packed) = rd(&common.join("packed-refs")) {
        for line in packed.lines() {
            // fallback: a packed-refs line without a space names no ref
            let (h, rest) = line.split_once(' ').unwrap_or((line, ""));
            if rest == r {
                return (Some(branch), Some(h.to_string()));
            }
        }
    }
    (Some(branch), None)
}

// ---------------------------------------------------------------- pins and builds

/// A TOML file as a table. Absent: empty. Unreadable, invalid or over 256 KB: empty, logged and counted (job.py `_read_toml`).
fn read_toml(p: &Path) -> toml::Table {
    let Some(text) = rd(p) else { return toml::Table::new() };
    if text.len() > 262_144 {
        fallback::used_once(&p.display().to_string(), "workspace pixi.toml", format!("{}: over 256 KB", p.display()), "no pins from this file");
        return toml::Table::new();
    }
    match text.parse::<toml::Table>() {
        Ok(t) => t,
        Err(e) => {
            fallback::used_once(&p.display().to_string(), "workspace pixi.toml", format!("{}: {e}", p.display()), "no pins from this file");
            toml::Table::new()
        }
    }
}

fn dep_version(v: &toml::Value) -> String {
    static LEAD: OnceLock<Regex> = OnceLock::new();
    static STAR: OnceLock<Regex> = OnceLock::new();
    let spec = match v {
        toml::Value::Table(t) => t.get("version"),
        other => Some(other),
    };
    let text = match spec {
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Integer(i)) => i.to_string(),
        Some(toml::Value::Float(f)) => f.to_string(),
        // fallback: a dependency with no version text has no version, as Python
        _ => String::new(),
    };
    let first = text.split(',').next().expect("split yields one piece");
    let ver = re(&LEAD, r"^[=<>!~\s]+").replace(first, "").trim().to_string();
    let ver = re(&STAR, r"(?:\.\*)+$").replace(&ver, "").into_owned();
    if ver == "*" {
        String::new()
    } else {
        ver
    }
}

fn pkg_key(n: &str) -> String {
    n.to_lowercase().replace('_', "-")
}

#[derive(Debug, Clone, PartialEq)]
struct Pin {
    version: String,
    env: String,
    envs: Vec<String>,
}

/// Every distinct version of package `pkg` pinned in a parsed `pixi.toml`: the default environment's version first (job.py `_pixi_pins`).
fn pixi_pins(data: &toml::Table, pkg: &str) -> Vec<Pin> {
    let find = |deps: Option<&toml::Value>| -> String {
        if let Some(toml::Value::Table(t)) = deps {
            for (k, v) in t {
                if pkg_key(k) == pkg_key(pkg) {
                    return dep_version(v);
                }
            }
        }
        String::new()
    };
    let mut feats: Vec<(String, String)> = vec![("default".into(), find(data.get("dependencies")))];
    if let Some(toml::Value::Table(fs)) = data.get("feature") {
        for (name, fv) in fs {
            let v = match fv {
                toml::Value::Table(t) => find(t.get("dependencies")),
                _ => String::new(),
            };
            match feats.iter_mut().find(|(n, _)| n == name) {
                Some(slot) => slot.1 = v,
                None => feats.push((name.clone(), v)),
            }
        }
    }
    let feat = |n: &str| feats.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    let mut envs: Vec<(String, Vec<String>)> = vec![("default".into(), vec!["default".into()])];
    if let Some(toml::Value::Table(es)) = data.get("environments") {
        for (name, ev) in es {
            let list = match ev {
                toml::Value::Table(t) => t.get("features"),
                other => Some(other),
            };
            let mut seq: Vec<String> = match list {
                // fallback: a feature name that is not a string shows as its TOML text, as Python str
                Some(toml::Value::Array(a)) => a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.to_string())).collect(),
                // fallback: a dependency with no feature list has no features, as Python
                _ => vec![],
            };
            let nodef = matches!(ev, toml::Value::Table(t) if t.get("no-default-feature") == Some(&toml::Value::Boolean(true)));
            if !nodef {
                seq.push("default".into());
            }
            match envs.iter_mut().find(|(n, _)| n == name) {
                Some(slot) => slot.1 = seq,
                None => envs.push((name.clone(), seq)),
            }
        }
    }
    let mut out: Vec<Pin> = Vec::new();
    for (en, seq) in &envs {
        // fallback: an environment with no pinned feature has no version
        let ver = seq.iter().find_map(|f| feat(f)).unwrap_or("").to_string();
        if ver.is_empty() {
            continue;
        }
        match out.iter_mut().find(|o| o.version == ver) {
            Some(hit) => hit.envs.push(en.clone()),
            None => out.push(Pin { version: ver, env: en.clone(), envs: vec![en.clone()] }),
        }
    }
    let mut seen: Vec<&str> = Vec::new();
    for (_, v) in &feats {
        if !v.is_empty() && !seen.contains(&v.as_str()) {
            seen.push(v);
            if !out.iter().any(|o| &o.version == v) {
                out.push(Pin { version: v.clone(), env: String::new(), envs: vec![] });
            }
        }
    }
    out
}

/// The version in `inst_dir/lib*/cmake/<Pkg>/<Pkg>ConfigVersion.cmake` for package `pkg` (any letter case), else empty.
fn cmake_install_version(inst_dir: &Path, pkg: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    // fallback: an install folder that cannot be listed has no version, as Python
    let Some(mut libs) = ls(inst_dir) else { return String::new() };
    libs.sort();
    for lib in libs {
        if !lib.starts_with("lib") {
            continue;
        }
        let cm = inst_dir.join(&lib).join("cmake");
        let Some(mut names) = ls(&cm) else { continue };
        names.sort();
        for n in names {
            if pkg_key(&n) != pkg_key(pkg) {
                continue;
            }
            let Some(text) = rd(&cm.join(&n).join(format!("{n}ConfigVersion.cmake"))) else { continue };
            let head: String = text.chars().take(65_536).collect();
            if let Some(m) = re(&R, r#"set\(\s*PACKAGE_VERSION\s+"?([^"\s)]+)"#).captures(&head) {
                return m[1].to_string();
            }
        }
    }
    String::new()
}

fn cmake_versions(d: &Path, installs: &[String], pkg: &str) -> Vec<Pin> {
    let mut out: Vec<Pin> = Vec::new();
    for inst in installs {
        let ver = cmake_install_version(&d.join(inst), pkg);
        match out.iter_mut().find(|o| o.version == ver) {
            Some(hit) => hit.envs.push(inst.clone()),
            None if !ver.is_empty() => out.push(Pin { version: ver, env: inst.clone(), envs: vec![inst.clone()] }),
            None => {}
        }
    }
    out
}

fn install_dirs(d: &Path, names: &[String]) -> Vec<String> {
    let mut v: Vec<String> = names.iter().filter(|n| n.starts_with("install") && d.join(n).is_dir()).cloned().collect();
    v.sort();
    v
}

/// What the folder `d` pins of each package in `pkgs`, from its `pixi.toml` or its install folders (job.py `_item_pins`).
fn item_pins(d: &Path, pkgs: &BTreeSet<String>) -> Vec<Value> {
    let data = read_toml(&d.join("pixi.toml"));
    // fallback: a folder that cannot be listed has no install folders
    let installs = install_dirs(d, &ls(d).unwrap_or_default());
    let mut out: Vec<Value> = Vec::new();
    for pkg in pkgs {
        for v in pixi_pins(&data, pkg).into_iter().chain(cmake_versions(d, &installs, pkg)) {
            if !out.iter().any(|o| o["package"] == json!(pkg) && o["version"] == json!(v.version)) {
                out.push(json!({"package": pkg, "version": v.version, "env": v.env}));
            }
        }
    }
    out
}

/// The version pinned for the dependency whose name starts with `first_word` in a `pixi.toml`, else empty (job.py `_pixi_pin`).
fn pixi_pin(toml_path: &Path, first_word: &str) -> String {
    fn walk<'a>(v: &'a toml::Value, found: &mut Vec<&'a toml::Table>) {
        if let toml::Value::Table(t) = v {
            for (k, x) in t {
                match x {
                    toml::Value::Table(deps) if k == "dependencies" || k == "pypi-dependencies" => found.push(deps),
                    other => walk(other, found),
                }
            }
        }
    }
    let data = read_toml(toml_path);
    if data.is_empty() {
        return String::new();
    }
    let root = toml::Value::Table(data);
    let mut found = Vec::new();
    walk(&root, &mut found);
    for deps in found {
        for (k, v) in deps {
            if k.to_lowercase().starts_with(&first_word.to_lowercase()) {
                let ver = dep_version(v);
                if !ver.is_empty() {
                    return ver;
                }
            }
        }
    }
    String::new()
}

fn pins_json(p: &[Pin]) -> Value {
    Value::Array(p.iter().map(|p| json!({"version": p.version, "env": p.env, "envs": p.envs})).collect())
}

/// For a folder of `~/opt` that is not a git checkout: None if it holds no build, else {version, how, variants, package, versions}.
fn build_facts(d: &Path, name: &str) -> Option<Value> {
    static SEP: OnceLock<Regex> = OnceLock::new();
    static SHA: OnceLock<Regex> = OnceLock::new();
    let names = ls(d)?;
    let installs = install_dirs(d, &names);
    let has_pixi = d.join("pixi.toml").is_file();
    if !(has_pixi || !installs.is_empty() || names.iter().any(|n| n.starts_with("build") && d.join(n).is_dir())) {
        return None;
    }
    let pkg = re(&SEP, r"[-_\s.]+").split(name).next().expect("split yields one piece").to_string();
    let mut versions = if has_pixi { pixi_pins(&read_toml(&d.join("pixi.toml")), &pkg) } else { vec![] };
    if versions.is_empty() {
        versions = cmake_versions(d, &installs, &pkg);
    }
    let mut version = match versions.first() {
        Some(v) => v.version.clone(),
        None if has_pixi => pixi_pin(&d.join("pixi.toml"), &pkg),
        // fallback: a folder with no version source has no version, as Python
        None => String::new(),
    };
    let subs: Vec<&str> = std::iter::once("").chain(installs.iter().map(String::as_str)).collect();
    'find: for sub in subs {
        for f in ["SOURCE_COMMIT", "VERSION"] {
            if !version.is_empty() {
                break 'find;
            }
            let Some(text) = rd(&d.join(sub).join(f)) else { continue };
            // fallback: an empty version file gives no version
            version = text.trim().lines().next().map(|l| l.trim().to_string()).unwrap_or_default();
            if re(&SHA, r"^[0-9a-f]{40}$").is_match(&version) {
                version.truncate(7);
            }
        }
    }
    // fallback: a source folder that cannot be looked at has no git version, as Python
    if version.is_empty() && d.join("src/.git").symlink_metadata().is_ok() {
        // fallback: a source folder with no HEAD hash gives no version
        version = git_head(&d.join("src")).1.unwrap_or_default().chars().take(7).collect();
    }
    let how = if !installs.is_empty() {
        "cmake install"
    } else if has_pixi {
        "pixi env"
    } else {
        ""
    };
    Some(json!({"version": version, "how": how, "variants": installs, "package": pkg, "versions": pins_json(&versions)}))
}

// ---------------------------------------------------------------- the scan

/// One record per folder of each root, read from the file system (job.py `_workspaces_facts`). A root that does not exist has no
/// folders; any other failure to list a root is an error.
pub fn scan_facts(specs: &[RootSpec]) -> Result<Vec<RootFacts>> {
    let mut roots = Vec::new();
    for s in specs {
        // A root that cannot be listed (a permission, a 9p mount that stalls) is shown with its cause and no folders, and the other roots
        // are served (job.py `_workspaces_facts` listed such a root with no folders, silently).
        let mut error: Option<String> = None;
        let mut names: Vec<String> = match std::fs::read_dir(&s.path) {
            Ok(rd) => {
                let mut v = Vec::new();
                for e in rd {
                    match e {
                        Ok(e) => {
                            let n = e.file_name().to_string_lossy().into_owned();
                            // a link whose target is gone (an unplugged drive) is listed, with its error below; a link to a file is not a folder
                            let dangling = e.path().symlink_metadata().is_ok_and(|m| m.is_symlink()) && matches!(std::fs::metadata(e.path()), Err(x) if x.kind() == std::io::ErrorKind::NotFound);
                            if !n.starts_with('.') && (e.path().is_dir() || dangling) {
                                v.push(n);
                            }
                        }
                        Err(e) => error = Some(Error::io("read_dir", &s.path, e).to_string()),
                    }
                }
                v
            }
            // fallback: a root that does not exist has no folders, which is not a failure
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => vec![],
            Err(e) => {
                error = Some(Error::io("read_dir", &s.path, e).to_string());
                vec![]
            }
        };
        if let Some(e) = &error {
            fallback::used_once(&s.path.display().to_string(), "workspace root", e, "that root listed with its error and no folders");
        }
        names.sort_by_key(|n| n.to_lowercase());
        let mut facts = Vec::new();
        for n in names {
            let d = s.path.join(&n);
            take_read_errors(); // those of an earlier folder
            let mut f = Fact { name: n.clone(), git: None, of: None, branch: None, remote: None, repo: None, build: None, corr: d.join("correspondence.md").is_file(), md: d.join("CLAUDE.md").is_file(), pins: vec![], error: None };
            if d.is_symlink() {
                // a link to a folder elsewhere (another drive): listed, never looked into
                f.corr = false;
                f.md = false;
                if let Err(e) = std::fs::metadata(&d) {
                    // fallback: a link whose target text cannot be read says so in the error text instead
                    let target = std::fs::read_link(&d).map_or_else(|x| format!("(unreadable link: {x})"), |t| t.display().to_string());
                    f.error = Some(format!("{}: the link points to {target}, which cannot be reached ({e})", d.display()));
                }
            } else if let Err(e) = std::fs::read_dir(&d) {
                // a folder that cannot be listed: what it holds is unknown (correspondence.md and .git read as absent above), not absent
                f.corr = false;
                f.md = false;
                f.error = Some(Error::io("read_dir", &d, e).to_string());
            // fallback: a folder with no .git entry is not a checkout, as Python
            } else if d.join(".git").symlink_metadata().is_ok() {
                let main = checkout_main(&d);
                // fallback: a .git that is not a checkout counts as other
                f.git = Some(main.as_ref().map_or("other", |m| m.0).to_string());
                if let Some((kind, main)) = &main {
                    if *kind == "worktree" {
                        f.of = main.file_name().map(|n| n.to_string_lossy().into_owned());
                        f.branch = git_head(&d).0;
                    }
                    f.remote = rd(&main.join(".git/config")).and_then(|c| origin_url(&c)).map(|u| clean_remote(&u));
                    f.repo = normalize_github_remote(f.remote.as_deref());
                }
            } else if s.id == "opt" {
                f.build = build_facts(&d, &n);
            }
            let read_errs = take_read_errors();
            if !read_errs.is_empty() {
                // what could not be read is unknown, not absent: say which file and why
                let all = read_errs.join("; ");
                f.error = Some(match f.error.take() {
                    Some(e) => format!("{e}; {all}"),
                    None => all,
                });
            }
            facts.push(f);
        }
        roots.push(RootFacts { id: s.id.clone(), name: s.name.clone(), path: s.path.clone(), key: s.id.clone(), facts, error });
    }
    // what each folder pins of the packages the shared builds provide
    let pkgs: BTreeSet<String> = roots
        .iter()
        .filter(|r| r.id == "opt")
        .flat_map(|r| r.facts.iter())
        .filter_map(|f| f.build.as_ref().and_then(|b| b["package"].as_str()).filter(|p| !p.is_empty()).map(String::from))
        .collect();
    for r in roots.iter_mut() {
        for f in r.facts.iter_mut() {
            let d = r.path.join(&f.name);
            f.pins = if d.is_symlink() { vec![] } else { item_pins(&d, &pkgs) };
        }
    }
    Ok(roots)
}

// ---------------------------------------------------------------- objectives

const OBJ_KEYS: [&str; 5] = ["objective", "constraints", "measures", "done", "non_goals"];

/// The `## Objective` section of `folder/CLAUDE.md` as {objective, constraints, measures, done, non_goals} (a missing line is
/// empty), or None when there is no file, no section or no non-empty Objective line (job.py `_read_objective`).
fn read_objective(folder: &Path) -> Option<Map<String, Value>> {
    static LINE: OnceLock<Regex> = OnceLock::new();
    static HEAD: OnceLock<Regex> = OnceLock::new();
    static ANY: OnceLock<Regex> = OnceLock::new();
    static TAIL: OnceLock<Regex> = OnceLock::new();
    let bytes = fallback::gone(std::fs::read(folder.join("CLAUDE.md")), "project objective", &folder.join("CLAUDE.md"))?;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(65_536)]).into_owned();
    let line_re = re(&LINE, r"(?i)^(?:[-*]\s+)?(?:\*\*|__)?(objective|constraints|measures|done|non[- ]?goals)(?:\*\*|__)?\s*:\s*(?:\*\*|__)?\s*(.*?)\s*$");
    let mut res: Vec<(&str, String)> = OBJ_KEYS.iter().map(|k| (*k, String::new())).collect();
    let mut inside = false;
    for line in text.lines() {
        if re(&ANY, r"^##\s").is_match(line) {
            if inside {
                break;
            }
            inside = re(&HEAD, r"(?i)^##\s+objective\s*$").is_match(line);
            continue;
        }
        if !inside {
            continue;
        }
        let Some(m) = line_re.captures(line.trim()) else { continue };
        let word = m[1].to_lowercase().replace(' ', "-").replace("nongoals", "non-goals");
        let key = if word == "non-goals" { "non_goals" } else { word.as_str() };
        let slot = res.iter_mut().find(|(k, _)| *k == key).expect("the pattern admits only the five labels");
        if slot.1.is_empty() {
            slot.1 = re(&TAIL, r"(\*\*|__)$").replace(&m[2], "").trim().to_string();
        }
    }
    if res[0].1.is_empty() {
        return None;
    }
    Some(res.into_iter().map(|(k, v)| (k.to_string(), Value::String(v))).collect())
}

/// The objective of a project folder. An Objective line that begins with "see" and names, in backticks, a sibling folder with its
/// own Objective takes that folder's five lines plus `objective_from`; one hop only (job.py `objective_resolve`). A pointer that
/// cannot be followed gives no objective.
pub fn project_objective(folder: &Path) -> Option<Map<String, Value>> {
    static SEE: OnceLock<Regex> = OnceLock::new();
    static TICKS: OnceLock<Regex> = OnceLock::new();
    static NAME: OnceLock<Regex> = OnceLock::new();
    let see = re(&SEE, r"(?i)^see\b");
    let own = read_objective(folder)?;
    if !see.is_match(own["objective"].as_str().expect("a string")) {
        return Some(own);
    }
    let text = own["objective"].as_str().expect("a string");
    let name = re(&TICKS, r"`([^`]+)`")
        .captures_iter(text)
        .map(|m| m[1].trim().to_string())
        .find(|n| re(&NAME, r"^[\w][\w.-]*$").is_match(n) && !n.to_lowercase().ends_with(".md"))?;
    let abs = std::path::absolute(folder).ok()?; // fallback: a folder that cannot be made absolute has no pointer target
    if name == "." || name == ".." || abs.file_name().is_some_and(|b| b.to_string_lossy() == name) {
        return None;
    }
    let mut tgt = read_objective(&abs.parent()?.join(&name))?;
    if see.is_match(tgt["objective"].as_str().expect("a string")) {
        return None;
    }
    tgt.insert("objective_from".into(), Value::String(name));
    Some(tgt)
}

// ---------------------------------------------------------------- the view

/// The `/api/workspaces` roots from the scanned facts and the folder sizes ({root key: {folder: bytes}}) (job.py `workspaces_build`).
/// `size_errors`: why the folder sizes of a root could not be measured (by root id); shown in the root's `error` with any listing error.
pub fn build(roots: &[RootFacts], sizes: &HashMap<String, HashMap<String, u64>>, size_errors: &HashMap<String, String>) -> Vec<Value> {
    struct Item {
        name: String,
        kind: &'static str,
        size: Option<u64>,
        repo: Option<String>,
        of: Option<String>,
        remote: Option<String>,
        fact: Fact,
    }
    let mut out = Vec::new();
    for r in roots {
        let empty = HashMap::new();
        let sz = sizes.get(&r.key).unwrap_or(&empty); // fallback: a root with no size scan yet has no sizes
        let mut items: Vec<Item> = r
            .facts
            .iter()
            .map(|f| {
                let kind = match f.git.as_deref() {
                    Some("worktree") => "worktree",
                    Some(_) => "project",
                    None if f.build.is_some() => "build",
                    None => "folder",
                };
                Item { name: f.name.clone(), kind, size: sz.get(&f.name).copied(), repo: f.repo.clone(), of: f.of.clone(), remote: if kind == "project" { f.remote.clone() } else { None }, fact: f.clone() }
            })
            .collect();
        // checkouts of one repository: the one named like the repository is the main one, the others are clones of it
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, it) in items.iter().enumerate() {
            let Some(remote) = &it.remote else { continue };
            static TAIL: OnceLock<Regex> = OnceLock::new();
            // fallback: a repo without a github remote is keyed by its remote text
            let key = it.repo.clone().unwrap_or_else(|| re(&TAIL, r"(?:\.git)?/*$").replace(remote, "").into_owned()).to_lowercase();
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some(g) => g.1.push(i),
                None => groups.push((key, vec![i])),
            }
        }
        for (key, g) in groups.iter().filter(|(_, g)| g.len() > 1) {
            let want = key.rsplit('/').next().expect("rsplit yields one piece");
            // fallback: with no folder named like the repo the biggest is the main one
            let main = g.iter().copied().find(|&i| items[i].name.to_lowercase() == want).unwrap_or_else(|| {
                let mut s = g.clone();
                s.sort_by(|&a, &b| {
                    // fallback: an unmeasured size sorts after every measured one
                    let sz = |i: usize| items[i].size.map_or(-1, |x| x as i128);
                    sz(b).cmp(&sz(a)).then_with(|| items[a].name.cmp(&items[b].name))
                });
                s[0]
            });
            let main_name = items[main].name.clone();
            for &i in g.iter().filter(|&&i| i != main) {
                items[i].kind = "clone";
                items[i].of = Some(main_name.clone());
            }
        }
        items.sort_by(|a, b| {
            // fallback: an unmeasured size counts as zero in the order, as Python
            (a.size.is_none(), std::cmp::Reverse(a.size.unwrap_or(0)), a.name.to_lowercase()).cmp(&(b.size.is_none(), std::cmp::Reverse(b.size.unwrap_or(0)), b.name.to_lowercase()))
        });
        let items: Vec<Value> = items
            .iter()
            .map(|it| {
                let f = &it.fact;
                // a worktree shows under its main project's name
                // fallback: a worktree with no known main shows its own name
                let label_of = if it.kind == "worktree" { it.of.as_deref().unwrap_or(&it.name) } else { &it.name };
                // fallback: a name with no label shows the folder name
                let label = project_label(Some(label_of)).unwrap_or_else(|| it.name.clone());
                let objective = if it.kind == "project" { project_objective(&r.path.join(&it.name)).map(Value::Object) } else { None };
                let mut row = json!({"name": it.name, "kind": it.kind, "label": label, "note": "", "size": it.size, "repo": it.repo, "of": it.of, "branch": f.branch,
                       "corr": f.corr, "md": f.md, "build": f.build, "pins": f.pins, "objective": objective});
                if let Some(e) = &f.error {
                    row["error"] = json!(e); // not in Python's view: present only for a folder that could not be looked at
                }
                row
            })
            .collect();
        let base = r.path.to_string_lossy().trim_end_matches('/').rsplit('/').next().expect("rsplit yields one piece").to_string();
        let mut root = json!({"id": r.id, "name": r.name, "path": r.path.display().to_string(), "size": sz.get(&base), "items": items});
        let why: Vec<&str> = r.error.iter().chain(size_errors.get(&r.key)).map(String::as_str).collect();
        if !why.is_empty() {
            root["error"] = json!(why.join("; ")); // not in Python's view: present only for a root that failed
        }
        out.push(root);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    fn put(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn github_remotes_in_every_form() {
        // expected values from running job.py normalize_github_remote (36e2476)
        for (url, want) in [
            ("https://github.com/Owner/Repo.git", Some("Owner/Repo")),
            ("git@github.com:Owner/Repo", Some("Owner/Repo")),
            ("ssh://git@github.com/o/r.name/", Some("o/r.name")),
            ("https://user:tok@github.com/o/r", Some("o/r")),
            ("https://example.com/o/r", None),
        ] {
            assert_eq!(normalize_github_remote(Some(url)).as_deref(), want, "{url}");
        }
        assert_eq!(normalize_github_remote(None), None);
        assert_eq!(clean_remote("https://u:t@github.com/o/r"), "https://github.com/o/r");
    }

    #[test]
    fn origin_url_is_read_from_the_origin_section_only() {
        let cfg = "[core]\n\turl = nope\n[remote \"upstream\"]\n\turl = u1\n[remote \"origin\"]\n\tfetch = x\n\turl = https://github.com/o/r\n[branch \"m\"]\n\turl = n2\n";
        assert_eq!(origin_url(cfg).as_deref(), Some("https://github.com/o/r"));
        assert_eq!(origin_url("[core]\n"), None);
    }

    #[test]
    fn a_main_checkout_and_its_worktree() {
        let d = scratch("ws-git");
        put(&d, "main/.git/config", "[remote \"origin\"]\n\turl = https://tok@github.com/o/main.git\n");
        put(&d, "main/.git/HEAD", "ref: refs/heads/dev\n");
        put(&d, "main/.git/refs/heads/dev", "abcdef0123456789\n");
        put(&d, "main/.git/worktrees/wt/commondir", "../..\n");
        put(&d, "main/.git/worktrees/wt/HEAD", "ref: refs/heads/feat\n");
        put(&d, "wt/.git", &format!("gitdir: {}/main/.git/worktrees/wt\n", d.display()));
        assert_eq!(checkout_main(&d.join("main")), Some(("main", d.join("main"))));
        let (kind, main) = checkout_main(&d.join("wt")).unwrap();
        assert_eq!((kind, main), ("worktree", std::fs::canonicalize(d.join("main")).unwrap()));
        assert_eq!(git_head(&d.join("main")), (Some("dev".into()), Some("abcdef0123456789".into())));
        assert_eq!(git_head(&d.join("wt")).0, Some("feat".into())); // its own HEAD; no ref file, so no hash
        assert_eq!(git_head(&d.join("wt")).1, None);
        assert_eq!(checkout_main(&d), None); // no .git here
    }

    #[test]
    fn pins_from_a_pixi_manifest_default_first_then_features() {
        let t: toml::Table = r#"
[dependencies]
geant4 = "==11.4.3"
[feature.new.dependencies]
geant4 = { version = ">=11.5.0,<12" }
[feature.unused.dependencies]
geant4 = "9.1.*"
[environments]
g4-11-5-0 = ["new"]
plain = { features = [], no-default-feature = true }
"#
        .parse()
        .unwrap();
        let p = pixi_pins(&t, "Geant4");
        // default env -> 11.4.3 ("default" feature); g4-11-5-0 -> feature "new" 11.5.0; plain has no feature and no default; the
        // feature "unused" is in no environment: listed last with no env
        assert_eq!(p.iter().map(|x| (x.version.as_str(), x.env.as_str())).collect::<Vec<_>>(), [("11.4.3", "default"), ("11.5.0", "g4-11-5-0"), ("9.1", "")]);
        assert_eq!(p[0].envs, ["default"]);
        assert_eq!(dep_version(&toml::Value::String("*".into())), "");
    }

    #[test]
    fn the_cmake_version_of_an_install() {
        let d = scratch("ws-cmake");
        put(&d, "install/lib/cmake/Geant4/Geant4ConfigVersion.cmake", "set(PACKAGE_VERSION \"11.4.3\")\n");
        put(&d, "install-float/lib64/cmake/geant4/geant4ConfigVersion.cmake", "set(PACKAGE_VERSION 11.4.3)\n");
        put(&d, "pixi.toml", "[dependencies]\n");
        let b = build_facts(&d, "geant4-alt").unwrap();
        assert_eq!(b["version"], "11.4.3");
        assert_eq!(b["how"], "cmake install");
        assert_eq!(b["variants"], json!(["install", "install-float"]));
        assert_eq!(b["package"], "geant4");
        assert_eq!(b["versions"], json!([{"version": "11.4.3", "env": "install", "envs": ["install", "install-float"]}]));
        assert_eq!(build_facts(&scratch("ws-empty"), "x"), None); // no pixi.toml, no install, no build folder
    }

    #[test]
    fn a_build_with_only_a_version_file() {
        let d = scratch("ws-ver");
        std::fs::create_dir_all(d.join("build")).unwrap();
        put(&d, "SOURCE_COMMIT", "0123456789abcdef0123456789abcdef01234567\n");
        let b = build_facts(&d, "celeritas").unwrap();
        assert_eq!((b["version"].as_str(), b["how"].as_str()), (Some("0123456"), Some("")));
    }

    #[test]
    fn objectives_are_read_from_the_section_and_followed_one_hop() {
        let d = scratch("ws-obj");
        put(&d, "a/CLAUDE.md", "# T\n## Other\nObjective: no\n## Objective\n- **Objective:** Fit it.\nConstraints: none\n**Non-goals:** speed\nObjective: second is ignored\n## Next\nDone: x\n");
        let o = project_objective(&d.join("a")).unwrap();
        assert_eq!(Value::Object(o), json!({"objective": "Fit it.", "constraints": "none", "measures": "", "done": "", "non_goals": "speed"}));
        put(&d, "b/CLAUDE.md", "## Objective\nObjective: see `a`, the shared one\n");
        let o = project_objective(&d.join("b")).unwrap();
        assert_eq!(o["objective"], "Fit it.");
        assert_eq!(o["objective_from"], "a");
        put(&d, "c/CLAUDE.md", "## Objective\nObjective: see `c`\n"); // points to itself
        assert_eq!(project_objective(&d.join("c")), None);
        put(&d, "e/CLAUDE.md", "## Objective\nObjective: see `b`\n"); // target is itself a pointer
        assert_eq!(project_objective(&d.join("e")), None);
        assert_eq!(project_objective(&d.join("none")), None);
    }

    fn fact(name: &str, git: Option<&str>, repo: Option<&str>) -> Fact {
        Fact { name: name.into(), git: git.map(String::from), of: None, branch: None, remote: repo.map(|r| format!("https://github.com/{r}")), repo: repo.map(String::from), build: None, corr: false, md: false, pins: vec![], error: None }
    }

    #[test]
    fn clones_of_one_repo_point_at_the_main_one_and_items_sort_by_size() {
        let root = RootFacts {
            id: "wsl-code".into(),
            name: "WSL ~/Code".into(),
            path: "/x/Code".into(),
            key: "wsl-code".into(),
            error: None,
            facts: vec![fact("zeta", None, None), fact("Tool-copy", Some("main"), Some("o/tool")), fact("tool", Some("main"), Some("o/tool")), fact("wt", Some("worktree"), None), fact("big", None, None)],
        };
        let sizes = HashMap::from([("wsl-code".to_string(), HashMap::from([("zeta".to_string(), 5u64), ("tool".into(), 50), ("Tool-copy".into(), 90), ("big".into(), 7), ("Code".into(), 999)]))]);
        let v = build(&[root], &sizes, &HashMap::new());
        let items = v[0]["items"].as_array().unwrap();
        let row = |n: &str| items.iter().find(|i| i["name"] == n).unwrap();
        // "tool" is named like the repo, so it is the main one although "Tool-copy" is bigger
        assert_eq!((row("tool")["kind"].as_str(), row("tool")["of"].clone()), (Some("project"), Value::Null));
        assert_eq!((row("Tool-copy")["kind"].as_str(), row("Tool-copy")["of"].as_str()), (Some("clone"), Some("tool")));
        assert_eq!((row("wt")["kind"].as_str(), row("wt")["size"].clone()), (Some("worktree"), Value::Null));
        assert_eq!(items.iter().map(|i| i["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Tool-copy", "tool", "big", "zeta", "wt"]);
        assert_eq!(v[0]["size"], 999); // the root's own size is the line for its folder name
        assert_eq!(row("big")["label"], "Big");
    }

    #[test]
    fn one_root_that_cannot_be_listed_is_shown_with_its_error_and_the_others_stand() {
        // the review's fixture: the Windows root chmod 000 (a 9p mount can fail the same way); job.py listed it with no folders and went on
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("ws-denied");
        put(&d, "good/alpha/correspondence.md", "x");
        std::fs::create_dir_all(d.join("denied/beta")).unwrap();
        std::fs::set_permissions(d.join("denied"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let specs = vec![
            RootSpec { id: "a".into(), name: "Good".into(), path: d.join("good") },
            RootSpec { id: "b".into(), name: "Denied".into(), path: d.join("denied") },
            RootSpec { id: "c".into(), name: "Good too".into(), path: d.join("good") },
        ];
        let roots = scan_facts(&specs).unwrap();
        std::fs::set_permissions(d.join("denied"), std::fs::Permissions::from_mode(0o755)).unwrap();
        if std::fs::read_dir(d.join("denied")).is_ok() && roots[1].error.is_none() {
            return; // this process may read any folder (root): nothing to show
        }
        let v = build(&roots, &HashMap::new(), &HashMap::from([("a".to_string(), "folder sizes: du failed".to_string())]));
        assert_eq!(v.len(), 3);
        assert_eq!(v[0]["items"].as_array().unwrap().len(), 1, "the other roots are served");
        assert_eq!(v[0]["error"], "folder sizes: du failed", "a size failure shows on its root only");
        assert!(v[1]["error"].as_str().unwrap().contains("Permission denied"), "{}", v[1]);
        assert_eq!(v[1]["items"], json!([]));
        assert!(v[2].get("error").is_none());
    }

    #[test]
    fn the_scan_reads_folders_links_and_a_missing_root() {
        let d = scratch("ws-scan");
        put(&d, "code/alpha/correspondence.md", "x");
        put(&d, "code/Beta/CLAUDE.md", "x");
        std::fs::create_dir_all(d.join("code/.hidden")).unwrap();
        std::fs::create_dir_all(d.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("code/link")).unwrap();
        put(&d, "code/file.txt", "not a folder");
        let specs = [
            RootSpec { id: "wsl-code".into(), name: "WSL".into(), path: d.join("code") },
            RootSpec { id: "win-code".into(), name: "W".into(), path: d.join("absent") },
        ];
        let roots = scan_facts(&specs).unwrap();
        let names: Vec<&str> = roots[0].facts.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["alpha", "Beta", "link"]); // case-folded order; hidden folders and files left out
        assert!(roots[0].facts[0].corr && !roots[0].facts[0].md && roots[0].facts[1].md);
        assert!(roots[1].facts.is_empty()); // a root that does not exist
    }

    #[test]
    fn a_repo_whose_git_config_cannot_be_read_has_an_error_not_a_missing_remote() {
        // stage 6 fix 4 (review item 9): `repo` was null with no error while a readable repo showed its remote
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("ws-git-config");
        put(&d, "code/alpha/.git/config", "[remote \"origin\"]\n\turl = git@github.com:x/alpha.git\n");
        put(&d, "code/alpha/.git/HEAD", "ref: refs/heads/main\n");
        put(&d, "code/delta/.git/config", "[remote \"origin\"]\n\turl = git@github.com:x/delta.git\n");
        put(&d, "code/delta/.git/HEAD", "ref: refs/heads/main\n");
        std::fs::set_permissions(d.join("code/delta/.git/config"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = std::fs::read(d.join("code/delta/.git/config")).is_ok(); // root may read any file
        let roots = scan_facts(&[RootSpec { id: "wsl-code".into(), name: "WSL".into(), path: d.join("code") }]).unwrap();
        std::fs::set_permissions(d.join("code/delta/.git/config"), std::fs::Permissions::from_mode(0o644)).unwrap();
        let by = |n: &str| roots[0].facts.iter().find(|f| f.name == n).unwrap();
        assert_eq!(by("alpha").repo.as_deref(), Some("x/alpha"));
        assert!(by("alpha").error.is_none(), "an error on a repo that reads fine leaks from another folder");
        if !readable_anyway {
            let e = by("delta").error.as_deref().expect("the unreadable config gives the folder an error");
            assert!(e.contains("delta/.git/config") && e.contains("Permission denied"), "{e}");
        }
    }

    #[test]
    fn a_dangling_link_and_an_unreadable_folder_are_items_with_their_error() {
        // stage 5 merge review 2: the link vanished from the list, and the unreadable folder showed as a plain folder with nothing in it
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("ws-bad-entries");
        put(&d, "code/good/correspondence.md", "x");
        put(&d, "code/denied/correspondence.md", "x");
        std::os::unix::fs::symlink(d.join("no-such-drive"), d.join("code/zz_dangling")).unwrap();
        std::fs::set_permissions(d.join("code/denied"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = std::fs::read_dir(d.join("code/denied")).is_ok(); // root may read any folder
        let roots = scan_facts(&[RootSpec { id: "wsl-code".into(), name: "WSL".into(), path: d.join("code") }]).unwrap();
        std::fs::set_permissions(d.join("code/denied"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let by = |n: &str| roots[0].facts.iter().find(|f| f.name == n).unwrap_or_else(|| panic!("no {n}: {:?}", roots[0].facts));
        let link = by("zz_dangling").error.as_deref().expect("the dangling link has an error");
        assert!(link.contains("no-such-drive") && link.contains("the link points to"), "{link}");
        assert!(by("good").corr && by("good").error.is_none());
        if readable_anyway {
            return; // this process may read any folder (root): nothing to show
        }
        assert!(by("denied").error.as_deref().unwrap().contains("Permission denied"));
        let v = build(&roots, &HashMap::new(), &HashMap::new());
        let items = v[0]["items"].as_array().unwrap();
        let row = |n: &str| items.iter().find(|i| i["name"] == n).unwrap().clone();
        assert!(row("denied")["error"].as_str().unwrap().contains("Permission denied"), "{}", row("denied"));
        assert!(row("zz_dangling")["error"].is_string());
        assert!(row("good").get("error").is_none());
    }
}
