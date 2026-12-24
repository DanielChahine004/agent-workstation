//! `plan/waiting.jsonl`: what waits on the user outside the decision tree (a review to read, a reply owed, a paper to fetch), one
//! JSON object a line. The project's session writes it with `job wait-item`; the page's Done removes a line. Every write holds a
//! lock on `plan/`, checks the whole file as it would be, and replaces it by rename.

use super::state::{create_dir_all, write_atomic, FileLock, Mode};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const FILE: &str = "plan/waiting.jsonl";
pub const TITLE_MAX: usize = 160;
const FILE_MAX: u64 = 200_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Review,
    Reply,
    Fetch,
    Answer,
}

impl Kind {
    pub fn parse(s: &str) -> Result<Kind, String> {
        match s {
            "review" => Ok(Kind::Review),
            "reply" => Ok(Kind::Reply),
            "fetch" => Ok(Kind::Fetch),
            "answer" => Ok(Kind::Answer),
            _ => Err(format!("kind must be review, reply, fetch or answer, not \"{s}\"")),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// A path relative to the project folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub reaches_others: bool,
    /// When it was added, seconds since 1970.
    pub t: f64,
}

pub fn check(i: &Item) -> Result<(), String> {
    if i.id.is_empty() || i.id.len() > 64 || !i.id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) || i.id.starts_with('.') {
        return Err(format!("id \"{}\" must be 1 to 64 letters, digits, \".\", \"_\" or \"-\", not starting with \".\"", i.id));
    }
    let n = i.title.chars().count();
    if i.title.trim().is_empty() || n > TITLE_MAX {
        return Err(format!("title must be 1 to {TITLE_MAX} characters, got {n}"));
    }
    if i.url.as_deref().is_some_and(|u| !u.starts_with("https://") || u.len() > 2000 || u.chars().any(|c| c.is_whitespace() || c.is_control())) {
        return Err("url must be an https:// address".into());
    }
    if i.file.as_deref().is_some_and(|f| f.is_empty() || f.starts_with(['/', '~']) || f.split('/').any(|p| p == "..") || f.chars().any(char::is_control)) {
        return Err("file must be a path relative to the project folder, without \"..\"".into());
    }
    if !i.t.is_finite() {
        return Err("t must be a time in seconds".into());
    }
    Ok(())
}

pub fn parse(text: &str) -> Result<Vec<Item>, String> {
    let mut out: Vec<Item> = vec![];
    for (n, raw) in text.split('\n').enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let bad = |m: String| format!("{FILE} line {}: {m}", n + 1);
        let item: Item = serde_json::from_str(raw).map_err(|e| bad(e.to_string()))?;
        check(&item).map_err(bad)?;
        if out.iter().any(|o| o.id == item.id) {
            return Err(bad(format!("id \"{}\" is used twice", item.id)));
        }
        out.push(item);
    }
    Ok(out)
}

/// The items of the project folder `dir`; none when there is no file.
pub fn load(dir: &Path) -> Result<Vec<Item>, String> {
    let path = dir.join(FILE);
    let md = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("{FILE} can't be read ({e})")),
    };
    if !md.file_type().is_file() || md.len() > FILE_MAX {
        return Err(format!("{FILE} must be a plain file of at most {FILE_MAX} bytes"));
    }
    parse(&std::fs::read_to_string(&path).map_err(|e| format!("{FILE} can't be read ({e})"))?)
}

#[derive(Debug)]
pub enum ItemError {
    NoItem(String),
    /// The item, or the file, breaks a rule; nothing is written.
    Invalid(String),
    Io(super::Error),
}

impl std::fmt::Display for ItemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ItemError::NoItem(id) => write!(f, "no item \"{id}\" in {FILE}"),
            ItemError::Invalid(m) => f.write_str(m),
            ItemError::Io(e) => e.fmt(f),
        }
    }
}

fn write(dir: &Path, change: impl FnOnce(&mut Vec<Item>) -> Result<(), ItemError>) -> Result<(), ItemError> {
    let path = dir.join(FILE);
    let plan = path.parent().expect("the file is in plan/");
    create_dir_all(plan).map_err(ItemError::Io)?;
    let _lock = FileLock::acquire_dir(plan).map_err(ItemError::Io)?;
    let mut items = load(dir).map_err(ItemError::Invalid)?;
    change(&mut items)?;
    let out: String = items.iter().map(|i| format!("{}\n", serde_json::to_string(i).expect("an item is JSON"))).collect();
    parse(&out).map_err(ItemError::Invalid)?;
    write_atomic(&path, out.as_bytes(), Mode::Default).map_err(ItemError::Io)
}

pub fn add(dir: &Path, item: Item) -> Result<(), ItemError> {
    check(&item).map_err(ItemError::Invalid)?;
    write(dir, |items| {
        if items.iter().any(|i| i.id == item.id) {
            return Err(ItemError::Invalid(format!("id \"{}\" is already in {FILE}", item.id)));
        }
        items.push(item);
        Ok(())
    })
}

pub fn done(dir: &Path, id: &str) -> Result<(), ItemError> {
    if !dir.join(FILE).exists() {
        return Err(ItemError::NoItem(id.to_string())); // a Done makes no file
    }
    write(dir, |items| {
        let n = items.len();
        items.retain(|i| i.id != id);
        if items.len() == n {
            return Err(ItemError::NoItem(id.to_string()));
        }
        Ok(())
    })
}
