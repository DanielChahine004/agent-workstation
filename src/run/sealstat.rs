//! What a scoring run leaves behind: a `SEALED_STATUS.json` beside each folder its `--sealed` named, written when the run ends
//! `done`, saying the held-out data there has been scored against. A folder's contents are never read or listed: only the folder
//! itself is looked at, and the file lies in its parent.

use crate::core::record::JobRecord;
use crate::core::state::{write_atomic, Mode, State};
use crate::core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The status file, in the parent of the folders it speaks of.
pub const FILE: &str = "SEALED_STATUS.json";
/// The record's list of the folders a scoring run scores against.
pub const DIRS_KEY: &str = "sealed_dirs";
/// What the name of such a folder ends in.
const SUFFIX: &str = "sealed";

/// A folder of held-out data: an absolute path whose name ends in `sealed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedDir(PathBuf);

impl SealedDir {
    /// `path` (absolute, links resolved) as a folder a record names.
    fn named(path: PathBuf) -> std::result::Result<SealedDir, String> {
        if !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(SUFFIX)) {
            return Err(format!("{}: a sealed folder's name must end in `{SUFFIX}`", path.display()));
        }
        Ok(SealedDir(path))
    }

    /// `path` as a folder that is there now.
    pub fn existing(path: PathBuf) -> std::result::Result<SealedDir, String> {
        let dir = SealedDir::named(path)?;
        match std::fs::metadata(&dir.0) {
            Ok(m) if m.is_dir() => Ok(dir),
            Ok(_) => Err(format!("{}: not a directory", dir.0.display())),
            Err(e) => Err(format!("{}: not a directory ({e})", dir.0.display())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    fn name(&self) -> &str {
        self.0.file_name().and_then(|n| n.to_str()).expect("checked in named")
    }

    fn status_file(&self) -> PathBuf {
        self.0.parent().expect("a named path has a parent").join(FILE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scoring {
    Scored,
}

/// What the file says of one folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub state: Scoring,
    pub job: String,
    pub time: f64,
    /// The code the run ran; null outside git.
    pub commit: Option<String>,
    /// Tracked files differed from `commit`; null when unknown.
    pub dirty: Option<bool>,
}

/// The whole file: folder name to entry, since sibling folders share it.
type Entries = BTreeMap<String, Entry>;

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Unopened,
    Scored(Entry),
}

/// The file's entries; a missing file has none, an unreadable or malformed one is an error.
fn read(file: &Path) -> Result<Entries> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Entries::new()),
        Err(e) => return Err(Error::io("read", file, e)),
    };
    serde_json::from_str(&text).map_err(|e| Error::Other(format!("{} is not a sealed status file: {e}", file.display())))
}

pub fn status(dir: &SealedDir) -> Result<Status> {
    Ok(read(&dir.status_file())?.remove(dir.name()).map_or(Status::Unopened, Status::Scored)) // fallback: a folder the file does not name has not been scored against
}

/// The folders `rec` names; none for a record that has no list (registered before `--sealed`).
pub fn dirs_of(rec: &JobRecord) -> Result<Vec<SealedDir>> {
    let bad = |why: String| Error::Record(format!("{}: `{DIRS_KEY}` {why}", rec.id()));
    match rec.get(DIRS_KEY) {
        None => Ok(vec![]),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().ok_or_else(|| bad("holds a value that is not a path".into())).and_then(|p| SealedDir::named(p.into()).map_err(bad)))
            .collect(),
        Some(_) => Err(bad("is not a list".into())),
    }
}

/// Write that the job of `rec`, ending `done` at `time`, scored against each of `dirs`. Every file is read before the first is
/// written, so a damaged one leaves all as they were. The state's lock keeps two runs from dropping each other's entry.
pub fn mark(state: &State, rec: &JobRecord, dirs: &[SealedDir], time: f64) -> Result<()> {
    let _g = state.lock_db()?;
    let entry = Entry { state: Scoring::Scored, job: rec.id().to_string(), time, commit: rec.str("commit").map(String::from), dirty: rec.bool("dirty") };
    let mut files: BTreeMap<PathBuf, Entries> = BTreeMap::new();
    for dir in dirs {
        let file = dir.status_file();
        if !files.contains_key(&file) {
            files.insert(file.clone(), read(&file)?);
        }
        files.get_mut(&file).expect("inserted above").insert(dir.name().to_string(), entry.clone());
    }
    for (file, entries) in files {
        let mut text = serde_json::to_string_pretty(&entries).map_err(|e| Error::Other(format!("cannot write {}: {e}", file.display())))?;
        text.push('\n');
        write_atomic(&file, text.as_bytes(), Mode::Default)?;
    }
    Ok(())
}
