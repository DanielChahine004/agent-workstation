//! The few things the agents part needs from the projects' `correspondence.md` files: which session owns which heading, and each
//! heading's `Now:` line (job.py `doc_lines`, `doc_sections`, `doc_session_ids`, `session_homes`, `who_headings`). The correspondence
//! viewer proper (Waiting, chat, project page) is stage 5.

use super::project::Places;
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const DOC_MAX: u64 = 200_000;

macro_rules! rx {
    ($p:expr) => {{
        static R: OnceLock<Regex> = OnceLock::new();
        R.get_or_init(|| Regex::new($p).expect("fixed pattern"))
    }};
}

/// The lines of a correspondence.md the way the page counts them (line endings matched, byte order mark dropped).
pub fn doc_lines(text: &str) -> Vec<String> {
    text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n").split('\n').map(String::from).collect()
}

/// `(session id)` of a `<!-- session: id -->` line.
fn session_marker(l: &str) -> Option<String> {
    rx!(r"^<!--\s*session:\s*([\w-]{1,64})\s*-->\s*$").captures(l).map(|c| c[1].to_string())
}

fn heading(l: &str) -> Option<(usize, String)> {
    rx!(r"^(#{1,6})\s+(.*)").captures(l).map(|c| (c[1].len(), c[2].trim().to_string()))
}

/// The session ids that own a heading of this correspondence.md (`<!-- session: id -->` directly under a heading).
pub fn session_ids(text: &str) -> BTreeSet<String> {
    let l = doc_lines(text);
    l.iter().enumerate().filter(|(i, _)| *i > 0 && heading(&l[i - 1]).is_some()).filter_map(|(_, x)| session_marker(x)).collect()
}

pub struct Section {
    pub key: String,
    pub title: String,
    pub line: usize,
    pub end: usize,
}

/// Every markdown heading outside a code fence starts a section that ends before the next heading of any level. `key` is the
/// breadcrumb of enclosing headings and the title (` › `; a repeat gets ` (2)`).
pub fn sections(text: &str) -> Vec<Section> {
    let l = doc_lines(text);
    let (mut heads, mut fence) = (vec![], false);
    for (i, x) in l.iter().enumerate() {
        if x.starts_with("```") {
            fence = !fence;
            continue;
        }
        if !fence {
            if let Some((lv, t)) = heading(x) {
                heads.push((i, lv, t));
            }
        }
    }
    let mut out: Vec<Section> = vec![];
    let mut chain: Vec<(usize, String)> = vec![];
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (n, (i, lv, title)) in heads.iter().enumerate() {
        while chain.last().is_some_and(|c| c.0 >= *lv) {
            chain.pop();
        }
        chain.push((*lv, title.clone()));
        let mut key = chain.iter().map(|c| c.1.as_str()).collect::<Vec<_>>().join(" › ");
        let c = seen.entry(key.clone()).or_insert(0);
        *c += 1;
        if *c > 1 {
            key = format!("{key} ({c})");
        }
        out.push(Section { key, title: title.clone(), line: *i, end: heads.get(n + 1).map_or(l.len(), |h| h.0) }); // fallback: the last section ends at the end of the text
    }
    out
}

/// One bullet's markdown cut down to plain text: links keep their label, emphasis, code ticks and HTML tags go, spaces collapse.
pub fn plain_md(x: &str) -> String {
    let x = rx!(r"!\[([^\]]*)\]\([^)]*\)").replace_all(x, "$1");
    let x = rx!(r"\[([^\]]*)\]\([^)]*\)").replace_all(&x, "$1");
    let x = rx!(r"<[^>]*>").replace_all(&x, "");
    let x = rx!(r"(\*\*|__|\*|`|~~)").replace_all(&x, "");
    rx!(r"\s+").replace_all(&x, " ").trim().to_string()
}

/// The project folders whose correspondence.md may be shown: every folder of the first project root, plus the folders of `opt` and
/// of the Windows project folder that hold a correspondence.md (a project root name wins a clash). A `.git` file marks a worktree,
/// whose plan belongs to the main folder: left out. `(name, folder, is an opt folder)`, sorted by name.
pub fn doc_dirs(places: &Places) -> Vec<(String, PathBuf, bool)> {
    let mut all: std::collections::BTreeMap<String, (PathBuf, bool)> = Default::default();
    let ok = |n: &str| !n.starts_with('.') && n.chars().all(|c| !c.is_control());
    if let Some(w) = &places.win_code {
        for e in std::fs::read_dir(w).into_iter().flatten().flatten() { // fallback: a missing Windows project folder has no projects
            let n = e.file_name().to_string_lossy().into_owned();
            if ok(&n) && e.path().join("correspondence.md").is_file() && !places.code.join(&n).exists() {
                all.insert(n, (e.path(), false));
            }
        }
    }
    for e in std::fs::read_dir(&places.opt).into_iter().flatten().flatten() { // fallback: a missing opt folder has no projects
        let n = e.file_name().to_string_lossy().into_owned();
        if ok(&n) && e.path().join("correspondence.md").is_file() && e.path().join(".git").is_dir() && !places.code.join(&n).exists() {
            all.insert(n, (e.path(), true));
        }
    }
    for e in std::fs::read_dir(&places.code).into_iter().flatten().flatten() { // fallback: a missing project root has no projects
        let n = e.file_name().to_string_lossy().into_owned();
        all.entry(n).or_insert((e.path(), false));
    }
    all.into_iter()
        .filter(|(_, (d, _))| {
            // a real folder, not a worktree (`.git` is a file there)
            std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()) && !std::fs::symlink_metadata(d.join(".git")).is_ok_and(|m| m.is_file())
        })
        .map(|(n, (d, o))| (n, d, o))
        .collect()
}

/// `correspondence.md` of a folder as text: at most 200 000 bytes of UTF-8 without a NUL, else None.
pub fn read_doc(dir: &Path) -> Option<String> {
    let p = dir.join("correspondence.md");
    let m = std::fs::symlink_metadata(&p).ok()?; // fallback: Python does the same: a missing or unreadable plan shows nothing
    if !m.is_file() || m.len() > DOC_MAX {
        return None;
    }
    let raw = std::fs::read(&p).ok()?; // fallback: Python does the same: a plan that cannot be read shows nothing
    let t = String::from_utf8(raw).ok()?; // fallback: a plan that is not UTF-8 text shows nothing, as Python
    if t.contains('\0') { None } else { Some(t) }
}

/// `{session id: [project key]}`: the projects whose correspondence.md has a heading owned by that session.
pub fn session_homes(places: &Places) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (name, dir, opt) in doc_dirs(places) {
        let Some(text) = read_doc(&dir) else { continue };
        let pk = if opt { format!("opt/{name}") } else { name };
        for sid in session_ids(&text) {
            out.entry(sid).or_default().push(pk.clone());
        }
    }
    out
}

pub struct Heading {
    pub title: String,
    pub sid: Option<String>,
    pub now: Option<String>,
    pub t: f64,
    pub file: String,
    pub mtime: f64,
}

/// Every heading of every project's correspondence.md. `t` is when the section last changed as the dashboard's doc tracking
/// (`doc_track.json` in the state folder) has it, else the file's modification time.
pub fn headings(places: &Places, state_dir: &Path) -> Vec<Heading> {
    let track: Value = std::fs::read_to_string(state_dir.join("doc_track.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).filter(Value::is_object).unwrap_or_else(|| serde_json::json!({})); // fallback: Python does the same: no doc tracking falls back to the file's modification time
    let mut out = vec![];
    for (name, dir, _) in doc_dirs(places) {
        let Some(text) = read_doc(&dir) else { continue };
        let Some(mt) = std::fs::metadata(dir.join("correspondence.md")).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()) else { continue }; // fallback: a correspondence file whose change time cannot be read is left out of the headings
        let l = doc_lines(&text);
        let secs = track.get(&name).and_then(|t| t.get("secs")).filter(|s| s.is_object());
        for s in sections(&text) {
            let sid = l.get(s.line + 1).and_then(|x| session_marker(x));
            let now = l[(s.line + 1).min(l.len())..s.end.min(l.len())].iter().find(|x| rx!(r"(?i)^\s*Now:").is_match(x)).map(|x| plain_md(&x.trim()[4..])).filter(|x| !x.is_empty());
            let rec = secs.and_then(|m| m.get(&s.key));
            let t = rec.and_then(|r| r.get("tt").or_else(|| r.get("t"))).and_then(Value::as_f64).unwrap_or(mt); // fallback: Python does the same: a section the tracking does not know has the file's time
            out.push(Heading { title: plain_md(&s.title), sid, now, t, file: dir.join("correspondence.md").display().to_string(), mtime: mt });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_sit_directly_under_a_heading() {
        let t = "# P\n\n## Alpha\n<!-- session: abc-123 -->\nNow: x\n\n## Beta\n\n<!-- session: not-under-heading -->\n";
        assert_eq!(session_ids(t).into_iter().collect::<Vec<_>>(), ["abc-123"]);
    }

    #[test]
    fn sections_breadcrumb_and_repeat() {
        let s = sections("# A\n## B\ntext\n## B\n```\n# not a heading\n```\n# C\n");
        let keys: Vec<&str> = s.iter().map(|x| x.key.as_str()).collect();
        assert_eq!(keys, ["A", "A › B", "A › B (2)", "C"]);
        assert_eq!((s[1].line, s[1].end), (1, 3));
    }

    #[test]
    fn plain_md_cases() {
        assert_eq!(plain_md("see [the **doc**](http://x) and `code` <b>b</b>"), "see the doc and code b");
    }
}
