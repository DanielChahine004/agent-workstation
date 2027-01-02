//! What the user asked each session and what it answered, over the last [`WINDOW_DAYS`] days (`GET /api/asked`,
//! `POST /api/asked/seen`; `asked_ver` and `asked_unread` (the unread entries, below) of the status). Read from the sessions' main transcripts
//! (`<claude home>/projects/*/<session id>.jsonl`), each one once and then only the bytes added (an offset per file). Only small
//! rows are kept: the question cut to [`QUESTION_CAP`] characters, the answer to [`ANSWER_CAP`].
//!
//! A user message (one row) is a main-chain line, not meta and not a compaction summary, that is one of:
//! 1. typed: `origin.kind` "human" (a user line, or a `queued_command` attachment for one typed while the session worked), or, in a
//!    terminal session that marks no origin, a user line with no `origin`, `entrypoint` "cli" and `promptSource` "typed" or "queued";
//! 2. box or voice: `origin.kind` "peer" whose `origin.body` starts with one of the dashboard's own marks (`web::nudge`,
//!    `web::connector`). Every other peer message is another agent's, and is counted (`agent_messages_excluded`).
//!    The dashboard cannot prove who sent a marked message (see the marks' own words).
//!
//! Left out: slash commands, harness tags (`<command-`, `<local-command-`, `<bash-`, `<task-notification`, `<system-reminder`),
//! interrupt and continuation notes, tool results, side chains (subagents), and a message that asks a session nothing: lines that
//! all start with `!` (shell commands) or a lone link.
//!
//! Entries and unread, the one number of the pill, the sheet's title and its Unread heading: a row is an entry of its own, but the
//! copies of one message to every session (same words, within [`TO_ALL_S`] s) are one entry. An entry is unread while any of its
//! rows is: answered within the last [`UNREAD_S`] s, not seen, and not a passing remark (no question mark and under
//! [`REMARK_WORDS`] words: "back", "ok restarting now").
//!
//! Also left out, and counted (`start_prompts_excluded`): the prompt a session was launched with, which is how a program (a
//! session manager, a start card) hands a helper session its brief. The transcript has no field for who wrote it, so this is a
//! rule: the first message of a `cli` session that had remote control from its start, marked `promptSource` "typed" (given at
//! the command line). The person's own messages to such a session arrive through remote control, marked "queued". A person who
//! types the first message of such a session at its terminal loses that one row.
//!
//! Its answer is the last text block of the first main-chain assistant line after it whose `stop_reason` is `end_turn` (as
//! `connector::transcript_reply`). A turn that stops at a selector question shows the question until that reply comes. An
//! interrupt before any reply, or a session that no longer works, leaves it with none.
//!
//! Seen: an answer counts as seen when it was marked at or after the answer's time, when the user answered its selector, or
//! (derived, not stored) when the user later typed a message in the same session after the answer arrived.

use super::http::{Out, Req};
use super::routes::read_body;
use super::App;
use crate::agents::project::Places;
use crate::agents::transcript::ts;
use crate::core::state::{write_atomic, FileLock, Mode};
use crate::core::when;
use regex::bytes::Regex as Bytes;
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const WINDOW_DAYS: f64 = 7.0;
/// The page shows an opened question whole, so the cap only guards against a pasted log.
pub const QUESTION_CAP: usize = 8000;
pub const ANSWER_CAP: usize = 2000;
/// A new pass over the transcripts starts when the last one is this old and something asks.
const REFRESH_S: f64 = 10.0;
/// An answer older than this is no longer unread.
const UNREAD_S: f64 = 86400.0;
const TO_ALL_S: f64 = 300.0;
const REMARK_WORDS: usize = 4;
/// Threads that ask each transcript's size and time: a Claude folder on the Windows drive answers one such call in
/// milliseconds, and 16 at once take a fifteenth of the time of one after another (1299 transcripts, 2 Jan 2027).
const STAT_THREADS: usize = 16;
/// A question younger than this counts as being worked on, whatever the session's last reading says.
const JUST_ASKED_S: f64 = 120.0;
const SEEN_FILE: &str = "asked_seen.json";
const SEEN_LOCK: &str = "asked_seen.lock";
const SEEN_KEEP_S: f64 = (WINDOW_DAYS + 1.0) * 86400.0;
const LIMIT_DEFAULT: usize = 50;
const LIMIT_MAX: usize = 500;
const BODY_MAX: usize = 64 * 1024;
const INTERRUPT: &str = "[Request interrupted by user";

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    Typed,
    Box,
    /// The voice connector. Its words are written by the voice chat's model, which may quote the user or reword; the route
    /// cannot tell the two apart, so the page says "passed on" of all of them.
    Voice,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Working,
    Answered,
    /// The turn was interrupted, or the session no longer works and wrote no reply.
    NoAnswer,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum AnswerKind {
    Reply,
    /// The turn stands at a selector question: the answer is the question asked back.
    Selector,
}

#[derive(Clone, Debug)]
struct Answer {
    t: f64,
    text: String,
    cut: bool,
    kind: AnswerKind,
    /// The assistant message's id: its later text blocks replace the text.
    msg: Option<String>,
}

#[derive(Clone, Debug)]
struct Row {
    uuid: String,
    t: f64,
    question: String,
    question_cut: bool,
    via: Via,
    to_all: bool,
    answer: Option<Answer>,
    /// When the user answered the selector the turn stopped at.
    read_t: Option<f64>,
    interrupted: bool,
}

impl Row {
    /// Does a later reply of the session still belong to this row?
    fn open(&self) -> bool {
        !self.interrupted && self.answer.as_ref().is_none_or(|a| a.kind == AnswerKind::Selector)
    }
}

#[derive(Default)]
struct FileState {
    ino: u64,
    len: u64,
    mtime_ns: i128,
    /// Bytes taken: all complete lines before it.
    offset: u64,
    rows: Vec<Row>,
    /// Tool call ids of selector questions with no result yet.
    selectors: HashSet<String>,
    custom_title: Option<String>,
    agent_name: Option<String>,
    ai_title: Option<String>,
    cwd: Option<String>,
    agent_messages: u64,
    bad_lines: u64,
    /// A message to the session has been met.
    prompted: bool,
    /// Remote control was on before the first message.
    remote_start: bool,
    start_prompts: u64,
}

/// One row as merged from every copy of a session's transcript, before the live sessions and the seen marks are applied.
#[derive(Clone, Debug)]
pub struct Merged {
    id: String,
    session: String,
    row: Row,
    title: Option<String>,
    cwd: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Unreadable {
    pub file: String,
    pub cause: String,
}

/// What one pass over the transcripts came to.
#[derive(Default, Debug)]
pub struct Snapshot {
    rows: Vec<Merged>,
    pub agent_messages_excluded: u64,
    pub unreadable: Vec<Unreadable>,
    pub bad_lines: u64,
    pub start_prompts_excluded: u64,
    /// What the pass cost: its wall time and the bytes of transcripts it read.
    pub pass_ms: u64,
    pub pass_bytes: u64,
}

impl Snapshot {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// The incremental reader.
pub struct Index {
    homes: Vec<PathBuf>,
    files: HashMap<PathBuf, FileState>,
    /// Bytes of transcripts read since it was made.
    pub bytes_read: u64,
}

// ---------------------------------------------------------------- lines

/// The text of a message content (a string, or the text blocks of a list) and whether it holds a picture.
fn content(c: Option<&Value>) -> (String, bool) {
    match c {
        Some(Value::String(s)) => (s.clone(), false),
        Some(Value::Array(a)) => {
            let text = a.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
            (text, a.iter().any(|b| b["type"] == "image"))
        }
        _ => (String::new(), false),
    }
}

fn cap(s: &str, n: usize) -> (String, bool) {
    match s.char_indices().nth(n) {
        Some((i, _)) => (s[..i].to_string(), true),
        None => (s.to_string(), false),
    }
}

/// Is this typed text the harness's or a slash command, not something asked?
fn not_asked(text: &str) -> bool {
    const STARTS: [&str; 8] = ["<command-", "<local-command-", "<bash-", "<task-notification", "<system-reminder", INTERRUPT, "This session is being continued", "Caveat:"];
    static SLASH: OnceLock<Regex> = OnceLock::new();
    STARTS.iter().any(|p| text.starts_with(p)) || SLASH.get_or_init(|| Regex::new(r"^/[A-Za-z][\w:.-]*(\s|$)").expect("fixed pattern")).is_match(text)
}

/// A dashboard message without its mark: how it arrived, whether it went to every session, and the words.
fn marked(body: &str) -> Option<(Via, bool, &str)> {
    use super::nudge::{ALL_PREFIX, PREFIX_USER, SAY_PREFIX};
    [(SAY_PREFIX, Via::Box, false), (PREFIX_USER, Via::Box, false), (ALL_PREFIX, Via::Box, true), (super::connector::VOICE_PREFIX, Via::Voice, false)]
        .into_iter()
        .find_map(|(mark, via, all)| body.strip_prefix(mark).map(|rest| (via, all, rest)))
}

/// Shell command lines or a lone link: sent, but nothing a session is asked to answer.
fn command_or_link(text: &str) -> bool {
    let lone_link = !text.contains(char::is_whitespace) && (text.starts_with("http://") || text.starts_with("https://"));
    lone_link || (!text.is_empty() && text.lines().filter(|l| !l.trim().is_empty()).all(|l| l.trim_start().starts_with('!')))
}

/// A passing remark ("back", "sure", "ok restarting now"): listed, never unread.
fn remark(question: &str) -> bool {
    !question.contains('?') && question.split_whitespace().count() < REMARK_WORDS
}

struct Finds {
    user: Bytes,
    tool_result: Bytes,
    queued: Bytes,
    assistant: Bytes,
    ends: Bytes,
}

fn finds() -> &'static Finds {
    static F: OnceLock<Finds> = OnceLock::new();
    let lit = |p: &str| Bytes::new(&regex::escape(p)).expect("an escaped literal");
    F.get_or_init(|| Finds {
        user: lit(r#""type":"user""#),
        tool_result: lit(r#""type":"tool_result""#),
        queued: lit(r#""queued_command""#),
        assistant: lit(r#""type":"assistant""#),
        ends: Bytes::new(r#""end_turn"|"AskUserQuestion""#).expect("fixed pattern"),
    })
}

impl FileState {
    /// Take one complete line. `since`: rows older than this are not kept.
    fn line(&mut self, ln: &[u8], since: f64) {
        let f = finds();
        // lines that carry the session itself, not a message: told apart by their first field
        let of_session = [&br#"{"type":"custom-title""#[..], br#"{"type":"agent-name""#, br#"{"type":"ai-title""#, br#"{"type":"bridge-session""#].iter().any(|p| ln.starts_with(p));
        if !of_session {
            if f.assistant.is_match(ln) {
                if !(self.rows.iter().any(Row::open) && f.ends.is_match(ln)) {
                    return;
                }
            } else if f.tool_result.is_match(ln) {
                if !self.selectors.iter().any(|id| ln.windows(id.len()).any(|w| w == id.as_bytes())) {
                    return;
                }
            } else if !(f.user.is_match(ln) || f.queued.is_match(ln)) {
                return;
            }
        }
        let d: Value = match serde_json::from_slice(ln) {
            Ok(d) => d,
            Err(_) => { // fallback: not silent: counted and named in the response
                self.bad_lines += 1; // counted, and named in the response
                return;
            }
        };
        if d["isSidechain"] == true {
            return;
        }
        match d["type"].as_str() {
            Some("custom-title") => self.custom_title = d["customTitle"].as_str().map(String::from),
            Some("agent-name") => self.agent_name = d["agentName"].as_str().map(String::from),
            Some("ai-title") => self.ai_title = d["aiTitle"].as_str().map(String::from),
            Some("bridge-session") => self.remote_start |= !self.prompted,
            Some("assistant") => self.reply(&d),
            Some("user") => self.user(&d, since),
            Some("attachment") if d["attachment"]["type"] == "queued_command" => {
                let a = &d["attachment"];
                self.message(&d, &a["origin"], content(a.get("prompt")), false, since);
            }
            _ => {}
        }
    }

    fn user(&mut self, d: &Value, since: f64) {
        if let Some(cwd) = d["cwd"].as_str() {
            self.cwd = Some(cwd.to_string());
        }
        let c = &d["message"]["content"];
        if let Some(results) = c.as_array().filter(|a| a.iter().any(|b| b["type"] == "tool_result")) {
            let Some(t) = ts(d["timestamp"].as_str()) else { return }; // fallback: a line with no time marks nothing read
            for id in results.iter().filter_map(|b| b["tool_use_id"].as_str()) {
                if self.selectors.remove(id) {
                    for r in self.rows.iter_mut().filter(|r| r.answer.as_ref().is_some_and(|a| a.kind == AnswerKind::Selector)) {
                        r.read_t = Some(t);
                    }
                }
            }
            return;
        }
        let (text, picture) = content(Some(c));
        if text.starts_with(INTERRUPT) {
            for r in self.rows.iter_mut().filter(|r| r.open()) {
                r.interrupted = true;
            }
            return;
        }
        if d["isCompactSummary"] == true {
            return;
        }
        let terminal = d["entrypoint"] == "cli" && matches!(d["promptSource"].as_str(), Some("typed" | "queued"));
        let unmarked_typed = d["origin"].is_null() && d["isMeta"] != true && terminal;
        self.message(d, &d["origin"], (text, picture), unmarked_typed, since);
    }

    /// A prompt line (a user line or a queued one): add its row when the user sent it.
    fn message(&mut self, d: &Value, origin: &Value, (text, picture): (String, bool), unmarked_typed: bool, since: f64) {
        let kind = origin["kind"].as_str();
        let (via, to_all, words) = if kind == Some("human") && d["isMeta"] != true || unmarked_typed {
            let t = text.trim();
            if not_asked(t) || (t.is_empty() && !picture) {
                return;
            }
            (Via::Typed, false, if t.is_empty() { "[picture]" } else { t })
        } else if kind == Some("peer") {
            self.prompted = true;
            let Some(m) = origin["body"].as_str().and_then(marked) else {
                self.agent_messages += u64::from(ts(d["timestamp"].as_str()).is_some_and(|t| t >= since));
                return;
            };
            (m.0, m.1, m.2.trim())
        } else {
            return;
        };
        if command_or_link(words) {
            return;
        }
        let (Some(t), Some(uuid)) = (ts(d["timestamp"].as_str()), d["uuid"].as_str()) else {
            self.bad_lines += 1; // a user message with no time or id cannot be a row: counted
            return;
        };
        let first = !std::mem::replace(&mut self.prompted, true);
        let launch = first && via == Via::Typed && self.remote_start && d["entrypoint"] == "cli" && d["promptSource"] == "typed";
        if t < since {
            return;
        }
        if launch { // fallback: the rule for a launch brief in the module's doc, counted and named in the response
            self.start_prompts += 1;
            return;
        }
        let (question, question_cut) = cap(words, QUESTION_CAP);
        self.rows.push(Row { uuid: uuid.to_string(), t, question, question_cut, via, to_all, answer: None, read_t: None, interrupted: false });
    }

    fn reply(&mut self, d: &Value) {
        let m = &d["message"];
        let Some(blocks) = m["content"].as_array() else { return };
        let Some(t) = ts(d["timestamp"].as_str()) else { return }; // fallback: a reply with no time is no reply: the row stays open
        let msg = m["id"].as_str();
        let asked: Vec<&str> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_use" && b["name"] == "AskUserQuestion")
            .flat_map(|b| {
                if let Some(id) = b["id"].as_str() {
                    self.selectors.insert(id.to_string());
                }
                b["input"]["questions"].as_array().into_iter().flatten().filter_map(|q| q["question"].as_str()) // fallback: a selector with no questions list has no question text
            })
            .collect();
        let (text, kind) = if !asked.is_empty() {
            (asked.join("\n"), AnswerKind::Selector)
        } else if m["stop_reason"] == "end_turn" {
            let last = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).map(str::trim).rfind(|x| !x.is_empty());
            let Some(last) = last else { return };
            (last.to_string(), AnswerKind::Reply)
        } else {
            return;
        };
        let (text, cut) = cap(&text, ANSWER_CAP);
        for r in &mut self.rows {
            let more_of_it = r.answer.as_ref().is_some_and(|a| a.msg.is_some() && a.msg.as_deref() == msg);
            if (r.open() || more_of_it) && r.t <= t {
                r.answer = Some(Answer { t, text: text.clone(), cut, kind, msg: msg.map(String::from) });
            }
        }
    }
}

// ---------------------------------------------------------------- the pass

/// `(path, metadata)` of every main transcript under `homes` changed at or after `since`.
fn transcripts(homes: &[PathBuf], since: f64, unreadable: &mut Vec<Unreadable>) -> Vec<(PathBuf, std::fs::Metadata)> {
    let mut found = vec![];
    let mut cannot = |p: &Path, e: std::io::Error| unreadable.push(Unreadable { file: p.display().to_string(), cause: e.to_string() });
    for home in homes {
        let projects = home.join("projects");
        let dirs = match std::fs::read_dir(&projects) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // a Claude folder with no session yet
            Err(e) => {
                cannot(&projects, e);
                continue;
            }
        };
        for dir in dirs {
            let dir = match dir {
                Ok(d) => d.path(),
                Err(e) => {
                    cannot(&projects, e);
                    continue;
                }
            };
            let files = match std::fs::read_dir(&dir) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => continue,
                Err(e) => {
                    cannot(&dir, e);
                    continue;
                }
            };
            for f in files {
                let p = match f {
                    Ok(f) => f.path(),
                    Err(e) => {
                        cannot(&dir, e);
                        continue;
                    }
                };
                if p.extension().is_some_and(|x| x == "jsonl") {
                    found.push(p);
                }
            }
        }
    }
    let share = found.len().div_ceil(STAT_THREADS).max(1);
    let stats: Vec<std::io::Result<std::fs::Metadata>> = std::thread::scope(|s| {
        let asked: Vec<_> = found.chunks(share).map(|c| s.spawn(move || c.iter().map(std::fs::metadata).collect::<Vec<_>>())).collect();
        asked.into_iter().flat_map(|h| h.join().expect("a thread that only asks file times does not panic")).collect()
    });
    let mut out = vec![];
    for (p, m) in found.into_iter().zip(stats) {
        match m {
            Ok(m) if m.mtime() as f64 >= since => out.push((p, m)),
            Ok(_) => {}
            Err(e) => unreadable.push(Unreadable { file: p.display().to_string(), cause: e.to_string() }),
        }
    }
    out
}

/// Read the complete lines after `st.offset`; the bytes taken.
fn read_new(path: &Path, st: &mut FileState, since: f64) -> std::io::Result<u64> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(st.offset))?;
    let mut r = BufReader::with_capacity(1 << 16, f);
    let (mut line, mut taken) = (Vec::new(), 0u64);
    loop {
        line.clear();
        let n = r.read_until(b'\n', &mut line)?;
        if n == 0 || line.last() != Some(&b'\n') {
            return Ok(taken); // a line still being written is read next time
        }
        st.line(&line[..n - 1], since);
        st.offset += n as u64;
        taken += n as u64;
        if line.capacity() > 1 << 20 {
            line = Vec::new(); // one huge line does not stay allocated
        }
    }
}

impl Index {
    /// `homes`: the Claude folders (`~/.claude` and its Windows twin).
    pub fn new(homes: Vec<PathBuf>) -> Index {
        Index { homes, files: HashMap::new(), bytes_read: 0 }
    }

    /// Read what was added since the last pass and return the rows of the window that ends at `now`.
    pub fn refresh(&mut self, now: f64) -> Snapshot {
        let (start, before) = (std::time::Instant::now(), self.bytes_read);
        let since = now - WINDOW_DAYS * 86400.0;
        let mut snap = Snapshot::default();
        let found = transcripts(&self.homes, since, &mut snap.unreadable);
        // a transcript gone or left unchanged for the whole window takes its rows with it
        let present: HashSet<&PathBuf> = found.iter().map(|(p, _)| p).collect();
        self.files.retain(|p, _| present.contains(p));
        for (path, m) in &found {
            let st = self.files.entry(path.clone()).or_default();
            let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
            if st.ino != m.ino() || m.len() < st.offset {
                *st = FileState { ino: m.ino(), ..FileState::default() };
            } else if st.len == m.len() && st.mtime_ns == mtime_ns {
                continue;
            }
            match read_new(path, st, since) {
                Ok(n) => {
                    self.bytes_read += n;
                    (st.len, st.mtime_ns) = (m.len(), mtime_ns);
                }
                Err(e) => snap.unreadable.push(Unreadable { file: path.display().to_string(), cause: e.to_string() }),
            }
        }
        // one row per (session, line): a session's transcript can be copied (both sides of the machine), and the copy that got
        // furthest wins
        let mut rows: BTreeMap<String, Merged> = BTreeMap::new();
        // by session: (agents' messages, launch prompts), the most any copy of its transcript holds
        let mut excluded: HashMap<&str, (u64, u64)> = HashMap::new();
        for (path, st) in &mut self.files {
            st.rows.retain(|r| r.t >= since);
            snap.bad_lines += st.bad_lines;
            let Some(sid) = path.file_stem().and_then(|s| s.to_str()) else {
                snap.unreadable.push(Unreadable { file: path.display().to_string(), cause: "its name is not text".into() });
                continue;
            };
            let n = excluded.entry(sid).or_default();
            *n = (n.0.max(st.agent_messages), n.1.max(st.start_prompts));
            let title = st.custom_title.as_ref().or(st.agent_name.as_ref()).or(st.ai_title.as_ref());
            for r in &st.rows {
                let id = format!("{sid}:{}", r.uuid);
                let rank = |r: &Row| (r.answer.as_ref().map_or(u8::from(r.interrupted), |a| if a.kind == AnswerKind::Reply { 3 } else { 2 }), r.read_t.is_some()); // fallback: an unanswered row ranks by whether it was interrupted
                if rows.get(&id).is_none_or(|old| rank(r) > rank(&old.row)) {
                    rows.insert(id.clone(), Merged { id, session: sid.to_string(), row: r.clone(), title: title.cloned(), cwd: st.cwd.clone() });
                }
            }
        }
        snap.agent_messages_excluded = excluded.values().map(|n| n.0).sum();
        snap.start_prompts_excluded = excluded.values().map(|n| n.1).sum();
        snap.rows = rows.into_values().collect();
        snap.rows.sort_by(|a, b| b.row.t.total_cmp(&a.row.t).then_with(|| b.id.cmp(&a.id)));
        snap.pass_ms = start.elapsed().as_millis() as u64;
        snap.pass_bytes = self.bytes_read - before;
        snap
    }
}

// ---------------------------------------------------------------- the view

/// What the latest sample says of a listed session.
#[derive(Debug, Clone, Default)]
pub struct LiveSession {
    pub name: Option<String>,
    pub project: Option<String>,
    pub open_url: Option<String>,
    pub busy: bool,
}

/// The sessions of the latest sample by id; `None` before there is one.
pub type Live = Option<HashMap<String, LiveSession>>;

/// The sample's `agents` records as [`Live`].
pub fn live_of(agents: &[Value]) -> HashMap<String, LiveSession> {
    let text = |a: &Value, k: &str| a[k].as_str().filter(|s| !s.is_empty()).map(String::from);
    agents
        .iter()
        .filter_map(|a| {
            let busy = a["closed"] != true && matches!(a["status"].as_str(), Some(s) if s != "idle" && s != "error");
            Some((a["id"].as_str()?.to_string(), LiveSession { name: text(a, "name"), project: text(a, "project_label"), open_url: text(a, "open_url"), busy }))
        })
        .collect()
}

#[derive(Serialize, Clone, Debug)]
pub struct ViewRow {
    pub id: String,
    pub session: String,
    /// The list entry the row belongs to: its own id, or the oldest copy's id of a message to every session.
    pub entry: String,
    pub name: String,
    pub project: Option<String>,
    pub t: f64,
    pub question: String,
    pub question_cut: bool,
    pub via: Via,
    pub to_all: bool,
    pub state: State,
    pub answer: Option<String>,
    pub answer_cut: bool,
    pub answer_kind: Option<AnswerKind>,
    pub answer_t: Option<f64>,
    pub seen: bool,
    pub unread: bool,
    pub open_url: Option<String>,
}

/// The rows with the live sessions and the seen marks applied, newest first. `places`: names the project of a session not listed.
pub fn view(snap: &Snapshot, live: &Live, seen: &HashMap<String, f64>, places: Option<&Places>, now: f64) -> Vec<ViewRow> {
    let mut typed: HashMap<&str, f64> = HashMap::new();
    for m in snap.rows.iter().filter(|m| m.row.via == Via::Typed) {
        let t = typed.entry(&m.session).or_insert(m.row.t);
        *t = t.max(m.row.t);
    }
    let mut rows: Vec<ViewRow> = snap.rows
        .iter()
        .map(|m| {
            let r = &m.row;
            let session = live.as_ref().and_then(|l| l.get(&m.session));
            let state = if r.answer.is_some() {
                State::Answered
            } else if !r.interrupted && (live.is_none() || session.is_some_and(|s| s.busy) || now - r.t < JUST_ASKED_S) {
                State::Working
            } else {
                State::NoAnswer
            };
            let seen = r.answer.as_ref().is_some_and(|a| {
                seen.get(&m.id).is_some_and(|t| *t >= a.t) || r.read_t.is_some_and(|t| t >= a.t) || typed.get(m.session.as_str()).is_some_and(|t| *t > a.t)
            });
            let folder = m.cwd.as_deref().and_then(|c| c.rsplit(['/', '\\']).find(|p| !p.is_empty()));
            // the session's name: the listed one, else its transcript's title, else its folder, else the start of its id
            let name = session.and_then(|s| s.name.clone()).or_else(|| m.title.clone()).or_else(|| folder.map(String::from)).unwrap_or_else(|| m.session.chars().take(8).collect()); // fallback: a rule, as the Map names a session
            let project = session.and_then(|s| s.project.clone()).or_else(|| places.and_then(|p| p.project_label(m.cwd.as_deref().and_then(|c| p.project_of(c)).as_deref())));
            ViewRow {
                id: m.id.clone(),
                session: m.session.clone(),
                entry: m.id.clone(),
                name,
                project,
                t: r.t,
                question: r.question.clone(),
                question_cut: r.question_cut,
                via: r.via,
                to_all: r.to_all,
                state,
                answer: r.answer.as_ref().map(|a| a.text.clone()),
                answer_cut: r.answer.as_ref().is_some_and(|a| a.cut),
                answer_kind: r.answer.as_ref().map(|a| a.kind),
                answer_t: r.answer.as_ref().map(|a| a.t),
                unread: !seen && !remark(&r.question) && r.answer.as_ref().is_some_and(|a| now - a.t <= UNREAD_S),
                seen,
                open_url: session.and_then(|s| s.open_url.clone()),
            }
        })
        .collect();
    // newest first: a copy joins the entry whose newest copy is near it; the entry takes the oldest copy's id, which a later
    // copy does not change
    let mut to_all: Vec<Vec<usize>> = vec![];
    for i in (0..rows.len()).filter(|&i| rows[i].to_all) {
        let near = |copies: &&mut Vec<usize>| rows[copies[0]].question == rows[i].question && (rows[copies[0]].t - rows[i].t).abs() < TO_ALL_S;
        match to_all.iter_mut().find(near) {
            Some(copies) => copies.push(i),
            None => to_all.push(vec![i]),
        }
    }
    for copies in to_all {
        let oldest = rows[copies[copies.len() - 1]].id.clone();
        for i in copies {
            rows[i].entry.clone_from(&oldest);
        }
    }
    rows
}

/// The entries among `rows` that are unread: the one number every place shows.
fn unread_entries(rows: &[ViewRow]) -> usize {
    rows.iter().filter(|r| r.unread).map(|r| r.entry.as_str()).collect::<HashSet<_>>().len()
}

// ---------------------------------------------------------------- the server's part

/// The server's index: one pass at a time on a thread of its own, each publishing a [`Snapshot`].
pub struct Asked {
    index: Mutex<Index>,
    snap: Mutex<Option<Arc<Snapshot>>>,
    running: AtomicBool,
    last: Mutex<f64>,
}

/// Clears `running` however the pass ends.
struct Running(Arc<App>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.asked.running.store(false, Ordering::SeqCst);
    }
}

impl Asked {
    pub fn new(homes: Vec<PathBuf>) -> Asked {
        Asked { index: Mutex::new(Index::new(homes)), snap: Mutex::new(None), running: AtomicBool::new(false), last: Mutex::new(0.0) }
    }

    /// One pass on this thread.
    pub fn refresh_now(&self, now: f64) {
        *self.last.lock().expect("asked time lock") = now;
        let snap = Arc::new(self.index.lock().expect("asked index lock").refresh(now));
        *self.snap.lock().expect("asked snapshot lock") = Some(snap);
    }

    /// Start a pass in the background when the last one is old.
    fn kick(app: &Arc<App>) {
        let now = when::now();
        if now - *app.asked.last.lock().expect("asked time lock") < REFRESH_S || app.asked.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let held = Running(app.clone());
        if let Err(e) = std::thread::Builder::new().name("asked".into()).spawn(move || held.0.asked.refresh_now(now)) {
            eprintln!("job serve: asked: cannot start the reading thread: {e}");
        }
    }

    fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.snap.lock().expect("asked snapshot lock").clone()
    }
}

/// The seen marks: row id → when it was seen. An absent file is no mark; one that cannot be read is an error naming it.
fn read_seen(dir: &Path) -> Result<HashMap<String, f64>, String> {
    let p = dir.join(SEEN_FILE);
    match std::fs::read(&p) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{} is not the expected JSON: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

fn mark_seen(dir: &Path, ids: &[String], now: f64) -> Result<(), String> {
    let _lock = FileLock::acquire(&dir.join(SEEN_LOCK)).map_err(|e| e.to_string())?;
    let mut seen = read_seen(dir)?;
    seen.retain(|_, t| now - *t < SEEN_KEEP_S);
    seen.extend(ids.iter().map(|i| (i.clone(), now)));
    let text = serde_json::to_vec(&seen).expect("a map of numbers serialises");
    write_atomic(&dir.join(SEEN_FILE), &text, Mode::Secret).map_err(|e| e.to_string())
}

/// The view of the server's latest snapshot; `None` before the first pass ends.
fn app_view(app: &Arc<App>, snap: &Snapshot, now: f64) -> Result<Vec<ViewRow>, String> {
    let live: Live = match app.latest() {
        Some(Ok(s)) => s.v.get("agents").and_then(Value::as_array).map(|a| live_of(a)),
        _ => None, // fallback: no sample yet means liveness is unknown, and such a row reads as working
    };
    let seen = read_seen(app.ctx.state.dir())?;
    Ok(view(snap, &live, &seen, Some(app.agents.places.as_ref()), now))
}

/// `asked_ver` and `asked_unread` of the status: null until the first pass ends, or when the marks cannot be read.
pub fn status_keys(app: &Arc<App>, v: &mut Map<String, Value>) {
    Asked::kick(app);
    let (mut ver, mut unread) = (Value::Null, Value::Null);
    if let Some(snap) = app.asked.snapshot() {
        let now = when::now();
        match app_view(app, &snap, now) {
            Ok(rows) => {
                let recent = unread_entries(&rows);
                let key: Vec<_> = rows.iter().map(|r| (&r.id, &r.name, &r.project, r.state, r.answer_t, r.seen, r.unread)).collect();
                ver = json!(super::assets::sha1_hex(&[&serde_json::to_vec(&(key, snap.unreadable.len(), recent)).expect("JSON serialises")])[..12]);
                unread = json!(recent);
            }
            // fallback: not silent: the page's call to the route shows the same cause
            Err(e) => eprintln!("job serve: status: asked_ver: {e}"),
        }
    }
    v.insert("asked_ver".into(), ver);
    v.insert("asked_unread".into(), unread);
}

/// A query number in `1..=max`, `default` when absent.
fn number(req: &Req, key: &str, default: usize, max: usize) -> Result<usize, Out> {
    let Some(s) = req.param(key) else { return Ok(default) };
    s.parse().ok().filter(|n| (1..=max).contains(n)).ok_or_else(|| Out::text(400, &format!("{key} must be a whole number from 1 to {max}"))) // fallback: refused with its range
}

/// `GET /api/asked?days=7&limit=50&before=ROWID`: rows newest first; `before` gives the rows after that one.
pub fn get(app: &Arc<App>, req: &Req) -> Out {
    Asked::kick(app);
    let (days, limit) = match (number(req, "days", WINDOW_DAYS as usize, WINDOW_DAYS as usize), number(req, "limit", LIMIT_DEFAULT, LIMIT_MAX)) {
        (Ok(d), Ok(l)) => (d, l),
        (Err(o), _) | (_, Err(o)) => return o,
    };
    let Some(snap) = app.asked.snapshot() else { return Out::json(200, &json!({"ready": false})).header("Cache-Control", "no-cache") };
    let now = when::now();
    let mut rows = match app_view(app, &snap, now) {
        Ok(r) => r,
        Err(e) => return Out::text(500, &e),
    };
    rows.retain(|r| r.t >= now - days as f64 * 86400.0);
    let counts = json!({"total": rows.len(), "unread": unread_entries(&rows), "working": rows.iter().filter(|r| r.state == State::Working).count()});
    let from = match req.param("before") {
        None => 0,
        Some(id) => match rows.iter().position(|r| r.id == id) {
            Some(i) => i + 1,
            None => return Out::text(400, "before names no row of this window"),
        },
    };
    let more = rows.len() > from + limit;
    let page: Vec<&ViewRow> = rows.iter().skip(from).take(limit).collect();
    let v = json!({"ready": true, "t": now, "days": days, "rows": page, "more": more, "counts": counts,
        "unreadable": snap.unreadable, "bad_lines": snap.bad_lines, "agent_messages_excluded": snap.agent_messages_excluded, "start_prompts_excluded": snap.start_prompts_excluded, "pass_ms": snap.pass_ms, "pass_bytes": snap.pass_bytes});
    Out::json(200, &v).header("Cache-Control", "no-cache")
}

pub fn body_limit(path: &str) -> Option<usize> {
    (path == "/api/asked/seen").then_some(BODY_MAX)
}

/// `POST /api/asked/seen` with `{"id": ROWID}` or `{"ids": [ROWID, ...]}`. The page's Host and CSRF rules are already checked.
pub fn post(app: &Arc<App>, req: &Req) -> Out {
    let body = match read_body(req, BODY_MAX) {
        Ok(b) => b,
        Err((code, why)) => return Out::text(code, why),
    };
    let ids: Option<Vec<String>> = match (body.get("id"), body.get("ids")) {
        (Some(id), None) => id.as_str().map(|s| vec![s.to_string()]),
        (None, Some(Value::Array(a))) => a.iter().map(|x| x.as_str().map(String::from)).collect(),
        _ => None, // fallback: a body of neither shape is refused with 400 below
    };
    let Some(ids) = ids.filter(|i| !i.is_empty()) else { return Out::text(400, "send id (a row id) or ids (a list of them)") };
    let Some(snap) = app.asked.snapshot() else { return Out::text(503, "the transcripts are not read yet") };
    let known: HashSet<&str> = snap.rows.iter().map(|m| m.id.as_str()).collect();
    if let Some(id) = ids.iter().find(|i| !known.contains(i.as_str())) {
        return Out::text(404, &format!("no row {id}"));
    }
    match mark_seen(app.ctx.state.dir(), &ids, when::now()) {
        Ok(()) => Out::json(200, &json!({"ok": true, "marked": ids.len()})),
        Err(e) => Out::text(500, &e),
    }
}
