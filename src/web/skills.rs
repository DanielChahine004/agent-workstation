//! `GET /api/skills`, the Skills panel of the Machine tab: what each skill costs and how often it was loaded.
//!
//! Flow: a request finds the last count and, when it is older than [`MAX_AGE_S`] and none runs, starts one on its own thread;
//! it answers at once with what there is (`{"ready": false}` before the first). A count reads the skill folders and agent files
//! of the configured Claude folders, then the transcripts written in the last [`DAYS`] days. [`Counter`] keeps what it found
//! in each transcript and how far it read, so a later count reads only what was added.
//!
//! Tokens are characters / 4. A skill's full size is SKILL.md plus the .md files of its folder that SKILL.md names. A load is a
//! `Skill` tool call (a preload through an agent's front matter is not one; the starts of those agent types are given).

use super::http::Out;
use super::App;
use crate::core::when;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DAYS: f64 = 7.0;
/// A count older than this is made again when the panel asks.
pub const MAX_AGE_S: f64 = 60.0;

/// Where a count reads.
#[derive(Clone)]
pub struct Sources {
    /// Claude folders holding `skills/` and `agents/`; where two hold a skill of one name, the earlier one is counted.
    pub claude_homes: Vec<PathBuf>,
    /// Folders holding `projects/**/*.jsonl` transcripts.
    pub session_homes: Vec<PathBuf>,
    /// Shown as `~` in messages.
    pub user_home: PathBuf,
}

#[derive(Serialize, Clone, Debug)]
pub struct Preload {
    pub agent: String,
    pub starts: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Skill {
    pub name: String,
    /// The owner's own skill; false for one of the synced, built-in ones.
    pub owned: bool,
    pub desc_tokens: u64,
    pub skillmd_tokens: u64,
    pub full_tokens: u64,
    pub loads: u64,
    pub preloaded_by: Vec<Preload>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Report {
    pub days: u64,
    /// Loaded skills first, by full size x loads; then the others by full size.
    pub skills: Vec<Skill>,
    /// Transcripts written in the window.
    pub transcripts: usize,
    /// Loads of skills that have no folder here (the program's own), so no size.
    pub not_sized: BTreeMap<String, u64>,
    /// Everything that could not be read, each with its cause.
    pub problems: Vec<String>,
    /// Bytes of transcripts this count read.
    pub bytes_read: u64,
    pub scan_s: f64,
}

#[derive(Clone)]
enum What {
    Load(String),
    Start(String),
}

#[derive(Default)]
struct FileState {
    offset: u64,
    events: Vec<(f64, String, What)>,
    bad_lines: u64,
}

/// What was found in each transcript so far.
#[derive(Default)]
pub struct Counter {
    files: HashMap<PathBuf, FileState>,
}

fn tokens(chars: usize) -> u64 {
    (chars as f64 / 4.0).round_ties_even() as u64
}

fn shown(p: &Path, home: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(r) => format!("~/{}", r.display()),
        // fallback: a path outside the home folder is shown whole
        Err(_) => p.display().to_string(),
    }
}

/// The entries of a folder, sorted; a folder that is not there has none, any other failure is named in `problems`.
fn entries(dir: &Path, home: &Path, problems: &mut Vec<String>) -> Vec<PathBuf> {
    let listed = std::fs::read_dir(dir).and_then(|rd| rd.map(|e| e.map(|e| e.path())).collect::<std::io::Result<Vec<_>>>());
    match listed {
        Ok(mut v) => {
            v.sort();
            v
        }
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                problems.push(format!("{}: {e}", shown(dir, home)));
            }
            vec![]
        }
    }
}

/// Every file with extension `ext` under `dir`. Only a folder reached by a link (or `dir` itself) has its real path looked up,
/// so a link loop ends and a folder shared by two roots is walked once: a lookup per folder is slow on a Windows drive.
fn walk(dir: &Path, ext: &str, home: &Path, seen: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>, problems: &mut Vec<String>) {
    // fallback: a folder whose real path cannot be found is listed under its own name, which reports why
    if seen.insert(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())) {
        walk_in(dir, ext, home, seen, out, problems);
    }
}

fn walk_in(dir: &Path, ext: &str, home: &Path, seen: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>, problems: &mut Vec<String>) {
    let listed = std::fs::read_dir(dir).and_then(|rd| rd.map(|e| e.and_then(|e| Ok((e.path(), e.file_type()?)))).collect::<std::io::Result<Vec<_>>>());
    let mut listed = match listed {
        Ok(v) => v,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                problems.push(format!("{}: {e}", shown(dir, home)));
            }
            return;
        }
    };
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    for (p, kind) in listed {
        if kind.is_symlink() && p.is_dir() {
            walk(&p, ext, home, seen, out, problems);
        } else if kind.is_dir() {
            walk_in(&p, ext, home, seen, out, problems);
        } else if p.extension().is_some_and(|e| e == ext) {
            out.push(p);
        }
    }
}

/// The front matter lines between the two `---` lines.
fn front_matter(text: &str) -> Result<Vec<&str>, String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Err("no front matter".into());
    }
    let mut out = vec![];
    for l in lines {
        if l.trim_end() == "---" {
            return Ok(out);
        }
        out.push(l);
    }
    Err("the front matter has no end".into())
}

/// The text after `key:` and the indented or blank lines that belong to it.
fn field<'a>(fm: &[&'a str], key: &str) -> Option<(&'a str, Vec<&'a str>)> {
    let at = fm.iter().position(|l| l.strip_prefix(key).is_some_and(|r| r.starts_with(':')))?;
    let first = fm[at][key.len() + 1..].trim();
    let more = fm[at + 1..].iter().take_while(|l| l.is_empty() || l.starts_with([' ', '\t'])).copied().collect();
    Some((first, more))
}

/// YAML line folding: a line break becomes a space, each blank line a newline.
fn fold<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    let mut blank = false;
    for (i, l) in lines.map(str::trim).enumerate() {
        if l.is_empty() {
            out.push('\n');
            blank = true;
            continue;
        }
        if i > 0 && !blank && !out.is_empty() {
            out.push(' ');
        }
        blank = false;
        out.push_str(l);
    }
    out
}

/// The value of a string field, in the YAML forms skill files use: plain, quoted, or a `|` / `>` block.
fn string_field(fm: &[&str], key: &str) -> Result<String, String> {
    let (first, more) = field(fm, key).ok_or_else(|| format!("no `{key}` in the front matter"))?;
    let value = if first.starts_with(['|', '>']) {
        let indent = more.iter().filter(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len()).min().ok_or_else(|| format!("`{key}` is an empty block"))?;
        // fallback: a blank line shorter than the block's indent is an empty line of the block
        let body = more.iter().map(|l| l.get(indent..).unwrap_or(""));
        if first.starts_with('|') {
            body.collect::<Vec<_>>().join("\n")
        } else {
            fold(body)
        }
    } else {
        let whole = fold(std::iter::once(first).chain(more.iter().copied()));
        let whole = whole.trim();
        match whole.chars().next() {
            Some('"') => {
                let inner = whole.strip_prefix('"').and_then(|w| w.strip_suffix('"')).ok_or_else(|| format!("`{key}` has no closing quote"))?;
                // a double-quoted YAML string with the escapes JSON has
                serde_json::from_str::<String>(&format!("\"{}\"", inner.replace('\n', "\\n").replace('\t', "\\t"))).map_err(|e| format!("`{key}` cannot be read: {e}"))?
            }
            Some('\'') => whole.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')).ok_or_else(|| format!("`{key}` has no closing quote"))?.replace("''", "'"),
            _ => whole.to_string(),
        }
    };
    Ok(value.trim().to_string())
}

/// The `skills:` of an agent file: a block list, `[a, b]` or `a, b`; none without the key.
fn preloads(fm: &[&str]) -> Vec<String> {
    // fallback: an agent file without the key preloads no skill
    let Some((first, more)) = field(fm, "skills") else { return vec![] };
    let clean = |s: &str| s.trim().trim_matches(['"', '\'']).to_string();
    let inline = first.trim_start_matches('[').trim_end_matches(']').split(',');
    let block = more.iter().filter_map(|l| l.trim().strip_prefix("- "));
    inline.chain(block).map(clean).filter(|s| !s.is_empty()).collect()
}

/// A text file with Windows line ends made plain, so both sides of a machine size alike.
fn read_text(p: &Path) -> Result<String, String> {
    std::fs::read_to_string(p).map(|t| t.replace("\r\n", "\n")).map_err(|e| e.to_string())
}

/// One skill folder: (the skill, its description, its full size in characters).
fn read_skill(dir: &Path, owned: bool, home: &Path, problems: &mut Vec<String>) -> Result<(Skill, String, usize), String> {
    let text = read_text(&dir.join("SKILL.md"))?;
    let fm = front_matter(&text)?;
    let name = string_field(&fm, "name")?;
    let desc = string_field(&fm, "description")?;
    let chars = text.chars().count();
    let mut full = chars;
    let mut mds = vec![];
    walk(dir, "md", home, &mut HashSet::new(), &mut mds, problems);
    for f in mds.iter().filter(|f| **f != dir.join("SKILL.md")) {
        // fallback: every file walked is under `dir` and has a name
        let (Ok(rel), Some(file)) = (f.strip_prefix(dir), f.file_name()) else { continue };
        let word = Regex::new(&format!(r"(^|[^\w-]){}($|[^\w-])", regex::escape(&file.to_string_lossy()))).map_err(|e| e.to_string())?;
        if text.contains(rel.to_string_lossy().as_ref()) || word.is_match(&text) {
            full += read_text(f).map_err(|e| format!("{}: {e}", shown(f, home)))?.chars().count();
        }
    }
    let s = Skill { name, owned, desc_tokens: tokens(desc.chars().count()), skillmd_tokens: tokens(chars), full_tokens: tokens(full), loads: 0, preloaded_by: vec![] };
    Ok((s, desc, full))
}

/// The skills of the Claude folders by name, with each agent type's preloads put on them.
fn skills_of(src: &Sources, problems: &mut Vec<String>) -> BTreeMap<String, Skill> {
    let home = &src.user_home;
    let mut found: BTreeMap<String, (Skill, String, usize, PathBuf)> = BTreeMap::new();
    let mut agents: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    for h in &src.claude_homes {
        if !h.is_dir() {
            problems.push(format!("{}: the configured Claude folder is not there", shown(h, home)));
            continue;
        }
        let own = entries(&h.join("skills"), home, problems).into_iter().filter(|d| d.file_name().is_some_and(|n| n != "synced")).map(|d| (d, true));
        let mut dirs: Vec<(PathBuf, bool)> = own.collect();
        for set in entries(&h.join("skills/synced"), home, problems) {
            if set.is_dir() {
                dirs.extend(entries(&set, home, problems).into_iter().map(|d| (d, false)));
            }
        }
        for (dir, owned) in dirs.into_iter().filter(|(d, _)| d.join("SKILL.md").is_file()) {
            let md = dir.join("SKILL.md");
            match read_skill(&dir, owned, home, problems) {
                Err(e) => problems.push(format!("{}: {e}", shown(&md, home))),
                Ok((s, desc, full)) => match found.get(&s.name) {
                    None => {
                        found.insert(s.name.clone(), (s, desc, full, md));
                    }
                    Some((k, kd, kf, kept)) => {
                        if (k.skillmd_tokens, kd, *kf) != (s.skillmd_tokens, &desc, full) {
                            problems.push(format!("skill {}: {} differs from {}, which is counted", s.name, shown(&md, home), shown(kept, home)));
                        }
                    }
                },
            }
        }
        for f in entries(&h.join("agents"), home, problems).into_iter().filter(|f| f.extension().is_some_and(|e| e == "md")) {
            match read_text(&f).and_then(|t| front_matter(&t).and_then(|fm| Ok((string_field(&fm, "name")?, preloads(&fm))))) {
                Ok((name, skills)) => agents.entry(name).or_default().extend(skills),
                Err(e) => problems.push(format!("{}: {e}", shown(&f, home))),
            }
        }
    }
    let mut out: BTreeMap<String, Skill> = found.into_iter().map(|(n, v)| (n, v.0)).collect();
    for (agent, skills) in &agents {
        for s in skills {
            // a preload of a skill with no folder here (the program's own) has no row to stand on
            if let Some(row) = out.get_mut(s) {
                row.preloaded_by.push(Preload { agent: agent.clone(), starts: 0 });
            }
        }
    }
    out
}

/// The `Skill`, `Agent` and `Task` calls of one complete transcript line.
fn events_of(line: &str, out: &mut FileState) {
    if !(line.contains("\"Skill\"") || line.contains("\"Agent\"") || line.contains("\"Task\"")) {
        return;
    }
    let e: Value = match serde_json::from_str(line) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("skills: a transcript line cannot be read: {e}");
            out.bad_lines += 1;
            return;
        }
    };
    if e["type"] != "assistant" {
        return;
    }
    let Some(content) = e["message"]["content"].as_array() else { return };
    for c in content.iter().filter(|c| c["type"] == "tool_use") {
        let what = match c["name"].as_str() {
            Some("Skill") => c["input"]["skill"].as_str().map(|s| What::Load(s.strip_prefix("anthropic-skills:").unwrap_or(s).trim_start_matches('/').to_string())), // fallback: a name with no prefix is the name
            Some("Agent" | "Task") => c["input"]["subagent_type"].as_str().map(|s| What::Start(s.to_string())),
            _ => continue,
        };
        // an agent start with no type named is a general one, which preloads nothing
        let Some(what) = what else { continue };
        match (e["timestamp"].as_str().and_then(|t| t.parse::<jiff::Timestamp>().ok()), c["id"].as_str()) { // fallback: an unreadable time is counted as a bad line below
            (Some(t), Some(id)) => out.events.push((t.as_millisecond() as f64 / 1000.0, id.to_string(), what)),
            _ => out.bad_lines += 1,
        }
    }
}

/// Read the complete lines added since `st.offset`; returns the bytes taken.
fn read_new(path: &Path, len: u64, st: &mut FileState) -> std::io::Result<u64> {
    if len < st.offset {
        *st = FileState::default(); // the file was rewritten
    }
    if len == st.offset {
        return Ok(0);
    }
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(st.offset))?;
    let mut r = BufReader::with_capacity(1 << 20, f);
    let mut line = Vec::new();
    let mut taken = 0;
    loop {
        line.clear();
        let n = r.read_until(b'\n', &mut line)?;
        // a line still being written is left for the next count
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        taken += n as u64;
        st.offset += n as u64;
        events_of(&String::from_utf8_lossy(&line), st);
    }
    Ok(taken)
}

impl Counter {
    pub fn count(&mut self, src: &Sources, now: f64) -> Report {
        let began = std::time::Instant::now();
        let since = now - DAYS * 86400.0;
        let home = &src.user_home;
        let mut problems = vec![];
        let mut skills = skills_of(src, &mut problems);
        let mut paths = vec![];
        let mut seen_dirs = HashSet::new();
        for h in &src.session_homes {
            walk(&h.join("projects"), "jsonl", home, &mut seen_dirs, &mut paths, &mut problems);
        }
        let mut bytes_read = 0;
        let mut live = HashSet::new();
        for p in paths {
            let meta = std::fs::metadata(&p).and_then(|m| Ok((m.len(), m.modified()?)));
            let (len, modified) = match meta {
                Ok(m) => m,
                Err(e) => {
                    problems.push(format!("{}: {e}", shown(&p, home)));
                    continue;
                }
            };
            // fallback: a file time before 1970 is older than any window
            if modified.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()) < since {
                continue;
            }
            let st = self.files.entry(p.clone()).or_default();
            match read_new(&p, len, st) {
                Ok(n) => bytes_read += n,
                Err(e) => problems.push(format!("{}: {e}", shown(&p, home))),
            }
            st.events.retain(|(t, ..)| *t >= since);
            live.insert(p);
        }
        self.files.retain(|p, _| live.contains(p));

        let mut ids = HashSet::new();
        let mut starts: HashMap<&str, u64> = HashMap::new();
        let mut not_sized: BTreeMap<String, u64> = BTreeMap::new();
        for (_, id, what) in self.files.values().flat_map(|f| &f.events) {
            // a resumed session repeats its history: one call counts once
            if !ids.insert(id.as_str()) {
                continue;
            }
            match what {
                What::Load(n) => match skills.get_mut(n) {
                    Some(s) => s.loads += 1,
                    None => *not_sized.entry(n.clone()).or_default() += 1,
                },
                What::Start(t) => *starts.entry(t.as_str()).or_default() += 1,
            }
        }
        let bad: u64 = self.files.values().map(|f| f.bad_lines).sum();
        if bad > 0 {
            problems.push(format!("{bad} transcript line{} could not be read, so loads may be missing", if bad == 1 { "" } else { "s" }));
        }
        let mut skills: Vec<Skill> = skills.into_values().collect();
        for p in skills.iter_mut().flat_map(|s| &mut s.preloaded_by) {
            // fallback: an agent type with no start in the window has started 0 times
            p.starts = starts.get(p.agent.as_str()).copied().unwrap_or(0);
        }
        skills.sort_by_key(|s| (std::cmp::Reverse((s.full_tokens * s.loads, s.loads > 0, s.full_tokens)), s.name.clone()));
        Report { days: DAYS as u64, skills, transcripts: live.len(), not_sized, problems, bytes_read, scan_s: began.elapsed().as_secs_f64() }
    }
}

#[derive(Default)]
struct State {
    last: Option<Result<(f64, Report), String>>,
    running: bool,
}

/// The cached count of the running server.
#[derive(Default)]
pub struct Skills {
    state: Arc<Mutex<State>>,
    counter: Arc<Mutex<Counter>>,
}

impl Skills {
    /// The last count, at once; a new one is started behind it when it is old.
    pub fn get(&self, src: impl FnOnce() -> Sources) -> Result<Value, String> {
        let mut st = self.state.lock().expect("skills state lock");
        let now = when::now();
        let old = match &st.last {
            Some(Ok((t, _))) => now - t >= MAX_AGE_S,
            _ => true,
        };
        if old && !st.running {
            st.running = true;
            let (state, counter, src) = (self.state.clone(), self.counter.clone(), src());
            std::thread::Builder::new()
                .name("skills".into())
                .spawn(move || {
                    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| counter.lock().expect("skills counter lock").count(&src, when::now())));
                    let mut st = state.lock().expect("skills state lock");
                    st.running = false;
                    st.last = Some(match done {
                        Ok(r) => {
                            eprintln!("skills: counted {} transcripts, {} new bytes, in {:.2} s", r.transcripts, r.bytes_read, r.scan_s);
                            Ok((when::now(), r))
                        }
                        // fallback: the panic is printed by Rust; the route answers this error
                        Err(_) => Err("the skills count crashed; the server log names the cause".to_string()),
                    });
                })
                .map_err(|e| format!("cannot start the skills count: {e}"))?;
        }
        match &st.last {
            None => Ok(json!({"ready": false})),
            Some(Err(e)) => Err(e.clone()),
            Some(Ok((t, r))) => {
                let mut v = serde_json::to_value(r).map_err(|e| e.to_string())?;
                v["ready"] = json!(true);
                v["t"] = json!(t);
                Ok(v)
            }
        }
    }
}

/// `GET /api/skills`.
pub fn get(app: &App) -> Out {
    let src = || {
        let places = &app.agents.places;
        let mut claude: Vec<&(String, PathBuf)> = places.claude_homes.iter().collect();
        claude.sort_by_key(|(host, _)| host != "wsl"); // this side's files first
        Sources {
            claude_homes: claude.into_iter().map(|(_, p)| p.clone()).collect(),
            session_homes: places.session_homes().map(|(_, p)| p.clone()).collect(),
            user_home: places.home.clone(),
        }
    };
    match app.skills.get(src) {
        Ok(v) => Out::json(200, &v).header("Cache-Control", "no-cache").gz(),
        Err(e) => Out::text(500, &format!("skills: {e}")),
    }
}
