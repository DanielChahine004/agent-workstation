//! The history of each folder of held-out data, in a `SEALED_STATUS.json` beside it: which run generated it
//! (`job run --score --sealed-make DIR`, or `job sealed generated` after the fact) and which runs scored against it
//! (`--sealed DIR`), written when a run ends `done`. A folder's contents are never read or listed: only the folder itself is
//! looked at, and the file lies in its parent.

use crate::core::record::JobRecord;
use crate::core::state::{write_atomic, Mode, State};
use crate::core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The status file, in the parent of the folders it speaks of.
pub const FILE: &str = "SEALED_STATUS.json";
/// The record's list of the folders a run scores against.
pub const DIRS_KEY: &str = "sealed_dirs";
/// The record's list of the folders a run generates.
pub const MAKE_KEY: &str = "sealed_make_dirs";
/// A sealed folder's name is this word, or ends in it after one of the separators.
const WORD: &str = "sealed";
const SEPARATORS: [char; 3] = ['_', '-', '.'];

/// A folder of held-out data: an absolute path whose name passes the rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedDir(PathBuf);

impl SealedDir {
    /// `path` (absolute, links resolved) by its name alone.
    pub fn named(path: PathBuf) -> std::result::Result<SealedDir, String> {
        let fits = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(WORD)).is_some_and(|before| before.is_empty() || before.ends_with(SEPARATORS));
        if !fits {
            return Err(format!("{}: that is not a sealed folder's name: it must be `{WORD}` or end in `_{WORD}`, `-{WORD}` or `.{WORD}`", path.display()));
        }
        Ok(SealedDir(path))
    }

    /// A folder that is there now.
    pub fn existing(path: PathBuf) -> std::result::Result<SealedDir, String> {
        let dir = SealedDir::named(path)?;
        is_dir(&dir.0)?;
        Ok(dir)
    }

    /// A folder a run is to generate: it need not be there, but its parent (where the status goes) must, and nothing but a folder
    /// may be in its place.
    pub fn to_make(path: PathBuf) -> std::result::Result<SealedDir, String> {
        let dir = SealedDir::named(path)?;
        is_dir(dir.0.parent().expect("a named path has a parent"))?;
        match std::fs::metadata(&dir.0) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(dir),
            _ => is_dir(&dir.0).map(|()| dir),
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

fn is_dir(path: &Path) -> std::result::Result<(), String> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(format!("{}: not a directory", path.display())),
        Err(e) => Err(format!("{}: not a directory ({e})", path.display())),
    }
}

/// One run in a folder's history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub job: String,
    /// When the run was recorded as done.
    pub time: f64,
    /// The code the run ran; null outside git.
    pub commit: Option<String>,
    /// Tracked files differed from `commit`; null when unknown.
    pub dirty: Option<bool>,
    /// Written by `job sealed generated`, not by the run itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recorded_later: bool,
}

impl Run {
    fn of(rec: &JobRecord, time: f64, recorded_later: bool) -> Run {
        Run { job: rec.id().to_string(), time, commit: rec.str("commit").map(String::from), dirty: rec.bool("dirty"), recorded_later }
    }
}

/// What the file says of one folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<Run>,
    /// Oldest first.
    #[serde(default)]
    pub scored: Vec<Run>,
}

/// The whole file: folder name to entry, since sibling folders share it.
type Entries = BTreeMap<String, Entry>;

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// No file, or no entry in it.
    Unopened,
    Generated(Run),
    Scored { last: Run, earlier: usize, generation_recorded: bool },
}

impl From<Entry> for Status {
    fn from(mut e: Entry) -> Status {
        match (e.scored.pop(), e.generated) {
            (Some(last), generated) => Status::Scored { last, earlier: e.scored.len(), generation_recorded: generated.is_some() },
            (None, Some(made)) => Status::Generated(made),
            (None, None) => Status::Unopened,
        }
    }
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
    // fallback: a folder the file does not name has an empty history
    Ok(read(&dir.status_file())?.remove(dir.name()).unwrap_or_default().into())
}

/// The folders a run names.
#[derive(Debug, Default)]
pub struct Named {
    pub made: Vec<SealedDir>,
    pub scored: Vec<SealedDir>,
}

impl Named {
    /// As `rec` holds them; none of either for a record registered before `--sealed`.
    pub fn of(rec: &JobRecord) -> Result<Named> {
        let list = |key: &str| -> Result<Vec<SealedDir>> {
            let bad = |why: String| Error::Record(format!("{}: `{key}` {why}", rec.id()));
            match rec.get(key) {
                None => Ok(vec![]),
                Some(Value::Array(a)) => a
                    .iter()
                    .map(|v| v.as_str().ok_or_else(|| bad("holds a value that is not a path".into())).and_then(|p| SealedDir::named(p.into()).map_err(bad)))
                    .collect(),
                Some(_) => Err(bad("is not a list".into())),
            }
        };
        Ok(Named { made: list(MAKE_KEY)?, scored: list(DIRS_KEY)? })
    }
}

/// What to add to one folder's history.
enum Change {
    Generated(Run),
    /// Refused if the folder already has a generated entry.
    GeneratedLater(Run),
    Scored(Run),
}

/// Apply `changes`. Every file is read and every change checked before the first write, so a damaged file or a refusal leaves
/// all as they were. The state's lock keeps two runs from dropping each other's entry. Returns the entries as written.
fn update(state: &State, changes: Vec<(&SealedDir, Change)>) -> Result<Vec<Entry>> {
    let _g = state.lock_db()?;
    let mut files: BTreeMap<PathBuf, Entries> = BTreeMap::new();
    let mut after = Vec::new();
    for (dir, change) in changes {
        let file = dir.status_file();
        if !files.contains_key(&file) {
            files.insert(file.clone(), read(&file)?);
        }
        let entry = files.get_mut(&file).expect("inserted above").entry(dir.name().to_string()).or_default();
        match change {
            Change::Generated(run) => entry.generated = Some(run),
            Change::GeneratedLater(run) => {
                if let Some(made) = &entry.generated {
                    return Err(Error::Other(format!("{} already has a generated entry (job {}) in {}", dir.path().display(), made.job, file.display())));
                }
                entry.generated = Some(run);
            }
            Change::Scored(run) => entry.scored.push(run),
        }
        after.push(entry.clone());
    }
    for (file, entries) in files {
        let mut text = serde_json::to_string_pretty(&entries).map_err(|e| Error::Other(format!("cannot write {}: {e}", file.display())))?;
        text.push('\n');
        write_atomic(&file, text.as_bytes(), Mode::Default)?;
    }
    Ok(after)
}

/// Write what the job of `rec`, ending `done` at `time`, did to the folders it names. Returns the folders it scored that have
/// no generated entry.
pub fn mark<'a>(state: &State, rec: &JobRecord, named: &'a Named, time: f64) -> Result<Vec<&'a SealedDir>> {
    let run = || Run::of(rec, time, false);
    let made = named.made.iter().map(|d| (d, Change::Generated(run())));
    let scored = named.scored.iter().map(|d| (d, Change::Scored(run())));
    let after = update(state, made.chain(scored).collect())?;
    Ok(named.scored.iter().zip(&after[named.made.len()..]).filter(|(_, e)| e.generated.is_none()).map(|(d, _)| d).collect())
}

/// Record after the fact that the job of `rec`, which ended at `ended`, generated `dir`.
pub fn record_generated(state: &State, rec: &JobRecord, dir: &SealedDir, ended: f64) -> Result<()> {
    update(state, vec![(dir, Change::GeneratedLater(Run::of(rec, ended, true)))])?;
    Ok(())
}
