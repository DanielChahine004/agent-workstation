//! The second pinned repos of a `job run --on` run (plan/specs/on_externals.md). The commit's `job_externals.toml` names each by a
//! full commit id and a build command; this PC ships that commit of its local copy, so the machine needs no access to any remote. Each
//! lands in `<root>/ext/<name>/x_<key>/`, outside every code and environment folder, and is built there once per key.

use super::on::{git_hash, git_out, git_raw, object_id, Machine};
use crate::core::{Error, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The file at the top of the commit that pins the externals.
pub const FILE: &str = "job_externals.toml";
/// The option that names where an external's repo is on this PC.
const OPTION: &str = "--external";

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Other(msg.into()))
}

/// An external's name: `[a-z0-9_]+`, so it is a folder name, a shell word and (upper case) part of a variable's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtName(String);

impl ExtName {
    fn parse(s: &str) -> Result<ExtName> {
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
            return err(format!("job run --on: external name {s:?} must be [a-z0-9_]+"));
        }
        Ok(ExtName(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The run's variable that names the external's folder.
    pub fn folder_var(&self) -> String {
        format!("JOB_EXT_{}", self.0.to_ascii_uppercase())
    }

    /// The variable of this PC that says where the repo is.
    fn repo_var(&self) -> String {
        format!("JOB_EXTERNAL_{}", self.0.to_ascii_uppercase())
    }
}

/// A full 40-character commit id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitId(String);

impl CommitId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The shell text that builds an external, in its folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildText(String);

impl BuildText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One table of [`FILE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    name: ExtName,
    commit: CommitId,
    build: BuildText,
}

/// The pins of [`FILE`]'s text, in name order.
fn parse_pins(text: &str) -> Result<Vec<Pin>> {
    let raw: toml::Table = text.parse().map_err(|e| Error::Other(format!("job run --on: {FILE} is not valid TOML: {e}")))?;
    let mut pins = Vec::new();
    for (name, v) in &raw {
        let name = ExtName::parse(name)?;
        let wrong = |why: String| Error::Other(format!("job run --on: {FILE}: external {:?}: {why}", name.as_str()));
        let t = v.as_table().ok_or_else(|| wrong("must be a table with `commit` and `build`".into()))?;
        if let Some(k) = t.keys().find(|k| !["commit", "build"].contains(&k.as_str())) {
            return Err(wrong(format!("unknown key {k:?} (only `commit` and `build`)")));
        }
        let text_of = |k: &str| match t.get(k).and_then(toml::Value::as_str) {
            Some(s) if !s.trim().is_empty() => Ok(s),
            _ => Err(wrong(format!("needs `{k}`, a string that is not empty"))),
        };
        let commit = text_of("commit")?;
        if commit.len() != 40 || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(wrong(format!("`commit` must be the full 40-character commit id, not {commit:?} (no short id, no branch name)")));
        }
        pins.push(Pin { commit: CommitId(commit.to_ascii_lowercase()), build: BuildText(text_of("build")?.to_string()), name });
    }
    Ok(pins)
}

/// One `--external NAME=PATH`.
#[derive(Debug, Clone)]
pub struct RepoFlag {
    name: ExtName,
    path: PathBuf,
}

/// The `--external` values; a relative path is from `here`.
pub fn parse_flags(given: &[String], here: &Path) -> Result<Vec<RepoFlag>> {
    let mut out: Vec<RepoFlag> = Vec::new();
    for g in given {
        let Some((name, path)) = g.split_once('=').filter(|(_, p)| !p.is_empty()) else {
            return err(format!("job run: {OPTION} takes NAME=PATH, not {g:?}"));
        };
        let name = ExtName::parse(name)?;
        if out.iter().any(|f| f.name == name) {
            return err(format!("job run: {OPTION} names {:?} twice", name.as_str()));
        }
        out.push(RepoFlag { name, path: here.join(path) });
    }
    Ok(out)
}

/// An external found on this PC and where it goes on the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct External {
    pub name: ExtName,
    pub commit: CommitId,
    pub build: BuildText,
    /// Names the folder: a hash of the commit, the build text, the job's environment, the machine and its `env_build`.
    pub key: String,
    /// The git folder on this PC the commit is shipped from (the git folder, so that the whole tree is archived).
    pub repo: PathBuf,
    /// The places passed over before `repo`, for the start message.
    pub passed: Vec<String>,
}

impl External {
    /// The folder under the machine's `root` (for `root` as written in shell text).
    pub fn folder_under_root(&self) -> String {
        format!("ext/{}/x_{}", self.name.as_str(), self.key)
    }

    /// The entry of the job record.
    pub fn record(&self) -> Value {
        json!({"name": self.name.as_str(), "commit": self.commit.as_str(), "key": self.key})
    }
}

/// The git folder of `path` when it is a repo that holds `commit`; the reason why not.
fn git_folder_with(path: &Path, commit: &CommitId) -> Result<std::result::Result<PathBuf, &'static str>> {
    if !path.is_dir() {
        return Ok(Err("no such folder"));
    }
    let r = git_raw(path, &["rev-parse", "--absolute-git-dir"])?;
    if !r.status.success() {
        return Ok(Err("not a git repo"));
    }
    let git_dir = PathBuf::from(String::from_utf8_lossy(&r.stdout).trim_end_matches('\n'));
    if !git_raw(&git_dir, &["cat-file", "-e", &format!("{}^{{commit}}", commit.as_str())])?.status.success() {
        return Ok(Err("lacks the commit"));
    }
    Ok(Ok(git_dir))
}

/// The repo of one pin: `--external`, else `JOB_EXTERNAL_<NAME>`, else the folder beside the project. The first that holds the commit
/// is taken and the ones before it are named in the start message; none: refused, naming all three.
fn locate(pin: &Pin, flags: &[RepoFlag], beside: &Path) -> Result<(PathBuf, Vec<String>)> {
    let name = pin.name.as_str();
    let var = pin.name.repo_var();
    let places = [
        (format!("{OPTION} {name}=PATH"), flags.iter().find(|f| f.name == pin.name).map(|f| f.path.clone())),
        (var.clone(), crate::core::config::real_env(&var).filter(|v| !v.is_empty()).map(PathBuf::from)), // a variable set to nothing says nothing
        ("the folder beside the project".to_string(), Some(beside.join(name))),
    ];
    let mut tried = Vec::new();
    for (place, path) in places {
        let Some(path) = path else {
            tried.push(format!("{place} (not given)"));
            continue;
        };
        match git_folder_with(&path, &pin.commit)? {
            Ok(git_dir) => {
                // a place that was not given is no news; one that was given and does not serve is
                tried.retain(|t| !t.ends_with("(not given)"));
                return Ok((git_dir, tried));
            }
            Err(why) => tried.push(format!("{place} ({}: {why})", path.display())),
        }
    }
    err(format!("job run --on: external {name:?}: no git repo on this PC holds commit {}: tried {}", pin.commit.as_str(), tried.join(", ")))
}

/// The externals of `commit`, each found on this PC; `env_key` is the job's environment's. Refused, naming the cause: a bad [`FILE`],
/// a `--external` that names none of them, a repo not found or without the commit.
pub fn externals_of(m: &Machine, cwd: &Path, commit: &str, env_key: &str, flags: &[RepoFlag]) -> Result<Vec<External>> {
    let pins = match object_id(cwd, commit, FILE)? {
        Some(_) => parse_pins(&git_out(cwd, &["show", &format!("{commit}:{FILE}")])?)?,
        // fallback: a commit without the file pins no externals
        None => Vec::new(),
    };
    if let Some(f) = flags.iter().find(|f| !pins.iter().any(|p| p.name == f.name)) {
        return err(format!("job run --on: {OPTION} names {:?}, which {FILE} of commit {} does not", f.name.as_str(), &commit[..7]));
    }
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    let project = PathBuf::from(git_out(cwd, &["rev-parse", "--show-toplevel"])?);
    let beside = project.parent().ok_or_else(|| Error::Other(format!("job run --on: {} has no folder beside it", project.display())))?;
    pins.into_iter()
        .map(|pin| {
            let (repo, passed) = locate(&pin, flags, beside)?;
            let named = format!(
                "commit {}\nbuild {:?}\nenv {env_key}\nmachine {}\nenv_build {:?}\n",
                pin.commit.as_str(),
                pin.build.as_str(),
                m.name,
                m.env_build
            );
            let key = git_hash(cwd, &named)?;
            Ok(External { name: pin.name, commit: pin.commit, build: pin.build, key, repo, passed })
        })
        .collect()
}
