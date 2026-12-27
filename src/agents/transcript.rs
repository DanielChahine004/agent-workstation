//! One session followed through its transcript (`<home>/projects/<slug>/<session id>.jsonl`) and its subagents' transcripts: what it
//! said, which tools it called, how much context it holds, which helpers it started (job.py `_File`, `_Sess` and the `_pump`,
//! `_user`, `_asst`, `_helper_*` methods of `Agents`).

use super::project::Places;
use super::text::{arg_of, ask_brief, first_prompt_line, keep_inputs, plain_summary, prompt_text, shot_tool, EDIT_TOOLS};
use crate::core::when;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("fixed pattern"))
}

macro_rules! rx {
    ($p:expr) => {{
        static R: OnceLock<Regex> = OnceLock::new();
        re(&R, $p)
    }};
}

pub const SHOTS_KEEP: usize = 8;
pub const TX_TAIL: u64 = 4 << 20;
pub const SUB_TAIL: u64 = 512 << 10;

/// A map that remembers insertion order and drops from the front (Python's `OrderedDict` and capped dicts).
#[derive(Clone)]
pub struct Ord<V>(pub Vec<(String, V)>);

impl<V> Default for Ord<V> {
    fn default() -> Self {
        Ord(Vec::new())
    }
}

impl<V> Ord<V> {
    pub fn get(&self, k: &str) -> Option<&V> {
        self.0.iter().find(|(x, _)| x == k).map(|(_, v)| v)
    }
    pub fn get_mut(&mut self, k: &str) -> Option<&mut V> {
        self.0.iter_mut().find(|(x, _)| x == k).map(|(_, v)| v)
    }
    pub fn contains(&self, k: &str) -> bool {
        self.get(k).is_some()
    }
    /// Python's `d[k] = v`: an existing key keeps its place.
    pub fn insert(&mut self, k: String, v: V) {
        match self.get_mut(&k) {
            Some(slot) => *slot = v,
            None => self.0.push((k, v)),
        }
    }
    pub fn remove(&mut self, k: &str) -> Option<V> {
        let i = self.0.iter().position(|(x, _)| x == k)?;
        Some(self.0.remove(i).1)
    }
    pub fn cap(&mut self, n: usize) {
        while self.0.len() > n {
            self.0.remove(0);
        }
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> impl Iterator<Item = &(String, V)> {
        self.0.iter()
    }
}

/// A transcript being followed: byte offset of the next unread complete line.
pub struct TxFile {
    pub path: PathBuf,
    pub off: u64,
    pub size: i64,
    pub mtime: f64,
    pub next_stat: f64,
    pub sub: bool,
}

impl TxFile {
    pub fn new(path: PathBuf, sub: bool) -> Self {
        TxFile { path, off: 0, size: -1, mtime: 0.0, next_stat: 0.0, sub }
    }
}

/// One tool call of the main chain or a subagent.
#[derive(Clone)]
pub struct Event {
    /// The tool_use id.
    pub id: String,
    pub t: f64,
    pub tool: String,
    pub arg: String,
    pub projects: Vec<String>,
    pub sub: bool,
    pub inp: Option<Value>,
    pub wait: Vec<String>,
    pub ask: Option<Value>,
}

pub struct Shot {
    pub id: String,
    pub t: f64,
    pub tool: String,
    pub mt: String,
    pub b64: String,
}

pub struct Shell {
    pub desc: Option<String>,
    pub tool: Option<String>,
    pub inp: Value,
    pub started: f64,
}

#[derive(Default)]
pub struct SubState {
    pub t: f64,
    pub ctx: Option<i64>,
    pub model: Option<String>,
    pub tool: Option<String>,
    pub inp: Value,
    pub ended: bool,
}

pub struct SubMeta {
    pub title: String,
    pub model: Option<String>,
    pub typ: String,
    pub tu: Option<String>,
    pub started: Option<f64>,
    /// Look again after this moment (a meta file not written yet).
    pub retry: Option<std::time::Instant>,
}

pub struct Sess {
    pub id: String,
    pub reg: Value,
    pub host: String,
    pub main: Option<TxFile>,
    pub next_find: f64,
    pub subs: Vec<TxFile>,
    pub sub_listed: f64,
    pub next_follow: f64,
    pub n_subs: usize,
    pub sub_active: usize,
    pub sc_ids: HashSet<String>,
    pub models: BTreeMap<String, usize>,
    pub sub_models: BTreeMap<String, usize>,
    pub seen: Ord<()>,
    pub hist: VecDeque<(f64, i64)>,
    pub compactions: Vec<f64>,
    pub model: Option<String>,
    pub ctx: Option<i64>,
    pub last_rid: Option<String>,
    pub last_text: Option<String>,
    pub summary: String,
    pub asked: Option<String>,
    /// The sender of `asked` when it is another agent's message: a session name, or the id it was sent under.
    pub asked_from: Option<String>,
    pub last_asst_t: Option<f64>,
    pub wrote_1h: bool,
    pub events: VecDeque<Event>,
    pub rel: HashMap<String, usize>,
    pub pending: Ord<Event>,
    pub shots: VecDeque<Shot>,
    pub seen_tools: Ord<()>,
    pub edits: HashMap<String, f64>,
    pub last_act_t: f64,
    pub user_t: f64,
    pub hl_tu: Ord<(f64, String)>,
    pub hl_end: Ord<(f64, &'static str)>,
    pub hl_shell: Ord<Shell>,
    pub hl_sub: HashMap<String, SubState>,
    pub hl_meta: HashMap<PathBuf, SubMeta>,
    /// Why the main transcript could not be read (path and cause), until it reads again.
    pub read_error: Option<String>,
    /// The same for each subagent transcript, by path.
    pub sub_errors: BTreeMap<PathBuf, String>,
}

impl Sess {
    pub fn new(id: &str) -> Self {
        Sess {
            id: id.to_string(),
            reg: Value::Null,
            host: String::new(),
            main: None,
            next_find: 0.0,
            subs: vec![],
            sub_listed: 0.0,
            next_follow: 0.0,
            n_subs: 0,
            sub_active: 0,
            sc_ids: HashSet::new(),
            models: BTreeMap::new(),
            sub_models: BTreeMap::new(),
            seen: Ord::default(),
            hist: VecDeque::new(),
            compactions: vec![],
            model: None,
            ctx: None,
            last_rid: None,
            last_text: None,
            summary: String::new(),
            asked: None,
            asked_from: None,
            last_asst_t: None,
            wrote_1h: false,
            events: VecDeque::new(),
            rel: HashMap::new(),
            pending: Ord::default(),
            shots: VecDeque::new(),
            seen_tools: Ord::default(),
            edits: HashMap::new(),
            last_act_t: 0.0,
            user_t: 0.0,
            hl_tu: Ord::default(),
            hl_end: Ord::default(),
            hl_shell: Ord::default(),
            hl_sub: HashMap::new(),
            hl_meta: HashMap::new(),
            read_error: None,
            sub_errors: BTreeMap::new(),
        }
    }

    pub fn status(&self) -> Option<&str> {
        self.reg.get("status").and_then(Value::as_str)
    }
}

/// `datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()`, or None.
pub fn ts(s: Option<&str>) -> Option<f64> {
    let s = s?;
    match s.parse::<jiff::Timestamp>() {
        Ok(t) => Some(t.as_nanosecond() as f64 / 1e9),
        Err(_) => None, // fallback: a time stamp that does not parse is no time
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round_ties_even() / 10.0
}

fn s_of<'a>(v: &'a Value, k: &str) -> &'a str {
    // fallback: Python's `d.get(k)` on a transcript line: a missing or non-text field reads as empty
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn obj_or_empty(v: Option<&Value>) -> Value {
    match v {
        Some(x) if x.is_object() => x.clone(),
        _ => json!({}),
    }
}

fn i_of(v: &Value, k: &str) -> i64 {
    // fallback: Python's `int(usage.get(k) or 0)`: a missing token count is 0
    v.get(k).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))).unwrap_or(0)
}

fn ctx_of(usage: &Value) -> i64 {
    ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().map(|k| i_of(usage, k)).sum()
}

impl Sess {
    fn compaction(&mut self, d: &Value) {
        let t = ts(d.get("timestamp").and_then(Value::as_str));
        if let Some(t) = t.filter(|t| *t != 0.0) {
            if d.get("type").and_then(Value::as_str) == Some("system") && d.get("subtype").and_then(Value::as_str) == Some("compact_boundary") && !self.compactions.contains(&t) {
                self.compactions.push(t);
            }
        }
    }

    /// Compaction markers (and real prompts) in bytes `[a, b)` of the file, without parsing anything else.
    fn head_compactions(&mut self, path: &Path, a: u64, b: u64) -> std::io::Result<()> {
        let mut fh = std::fs::File::open(path)?;
        fh.seek(SeekFrom::Start(a))?;
        let (mut carry, mut pos): (Vec<u8>, u64) = (vec![], a);
        while pos < b {
            let mut chunk = vec![0u8; (4u64 << 20).min(b - pos) as usize];
            let n = fh.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            chunk.truncate(n);
            pos += n as u64;
            let mut buf = std::mem::take(&mut carry);
            buf.extend_from_slice(&chunk);
            let mut lines: Vec<&[u8]> = buf.split(|c| *c == b'\n').collect();
            let last = lines.pop().expect("split yields a piece").to_vec();
            for ln in lines {
                self.head_line(ln);
            }
            carry = last;
        }
        // the line that straddles `b`
        // buffered: a line can hold megabytes, and one read per byte takes minutes on a Windows drive under WSL
        std::io::BufReader::with_capacity(1 << 20, fh).read_until(b'\n', &mut carry)?;
        if carry.last() == Some(&b'\n') {
            carry.pop();
        }
        self.head_line(&carry);
        Ok(())
    }

    fn head_line(&mut self, ln: &[u8]) {
        let has = |p: &[u8]| ln.windows(p.len()).any(|w| w == p);
        if has(b"\"compact_boundary\"") {
            if let Ok(d) = serde_json::from_slice::<Value>(ln) { // fallback: a transcript line that is not JSON is skipped
                self.compaction(&d);
            }
        } else if ln.starts_with(b"{\"parentUuid\"") && has(b"\"type\":\"user\"") && !has(b"\"tool_result\"") && !has(b"\"isMeta\"") {
            if let Ok(d) = serde_json::from_slice::<Value>(ln) { // fallback: a transcript line that is not JSON is skipped
                self.user(&d, None);
            }
        } else if !self.pending.is_empty() && ln.starts_with(b"{\"parentUuid\"") && has(b"\"tool_result\"") {
            let drop: Vec<String> = self.pending.iter().filter(|(k, e)| e.ask.is_some() && ln.windows(k.len()).any(|w| w == k.as_bytes())).map(|(k, _)| k.clone()).collect();
            for k in drop {
                self.pending.remove(&k);
            }
        }
    }

    /// Read the new complete lines of one transcript. `is_sub`: a subagent's file. Returns `Err` when the file cannot be read.
    pub fn pump(&mut self, places: &Places, which: Which, size: u64, tail: u64) -> std::io::Result<()> {
        let (path, off, fsize, sub) = {
            let f = self.file(which);
            (f.path.clone(), f.off, f.size, f.sub)
        };
        let mut start = if fsize >= 0 && size >= off { off } else { 0 };
        let mut jumped = false;
        if size - start > tail {
            if !sub {
                self.head_compactions(&path, start, size - tail)?;
            }
            start = size - tail;
            jumped = true;
        }
        let mut fh = std::fs::File::open(&path)?;
        fh.seek(SeekFrom::Start(start))?;
        let mut data = vec![0u8; (size - start) as usize];
        let n = read_full(&mut fh, &mut data)?;
        data.truncate(n);
        let mut base = start;
        if jumped {
            // landed mid-line: drop the partial first line
            match data.iter().position(|c| *c == b'\n') {
                None => {
                    let f = self.file_mut(which);
                    f.off = size;
                    f.size = size as i64;
                    return Ok(());
                }
                Some(i) => {
                    data = data[i + 1..].to_vec();
                    base = start + i as u64 + 1;
                }
            }
        }
        let end = data.iter().rposition(|c| *c == b'\n');
        self.file_mut(which).size = size as i64;
        let Some(end) = end else {
            self.file_mut(which).off = base;
            return Ok(());
        };
        self.file_mut(which).off = base + end as u64 + 1;
        for ln in data[..end].split(|c| *c == b'\n') {
            if ln.is_empty() {
                continue;
            }
            let has = |p: &[u8]| ln.windows(p.len()).any(|w| w == p);
            if ln.starts_with(b"{\"type\":") {
                // a background task that ends mid-turn is announced only as a queued message: read the enqueue itself
                if !sub && ln.starts_with(b"{\"type\":\"queue-operation\",\"operation\":\"enqueue\"") && has(b"<task-notification>") {
                    let Ok(d) = serde_json::from_slice::<Value>(ln) else { continue }; // fallback: a transcript line that is not JSON is skipped
                    if let Some(c) = d.get("content").and_then(Value::as_str) {
                        let t = ts(d.get("timestamp").and_then(Value::as_str)).filter(|t| *t != 0.0).unwrap_or_else(when::now); // fallback: a line with no valid time is dated now, as Python's `t or time.time()`
                        self.helper_user(&d, &Value::String(c.to_string()), t);
                    }
                }
                continue;
            }
            if !(has(b"\"type\":\"assistant\"") || has(b"\"type\":\"user\"") || (has(b"\"compact_boundary\"") && !sub)) {
                continue;
            }
            let Ok(d) = serde_json::from_slice::<Value>(ln) else { continue }; // fallback: a transcript line that is not JSON is skipped
            match d.get("type").and_then(Value::as_str) {
                Some("assistant") => self.asst(places, &d, Some(which)),
                Some("user") => self.user(&d, Some(which)),
                _ => self.compaction(&d),
            }
        }
        Ok(())
    }

    fn file(&self, w: Which) -> &TxFile {
        match w {
            Which::Main => self.main.as_ref().expect("a main transcript is followed"),
            Which::Sub(i) => &self.subs[i],
        }
    }

    fn file_mut(&mut self, w: Which) -> &mut TxFile {
        match w {
            Which::Main => self.main.as_mut().expect("a main transcript is followed"),
            Which::Sub(i) => &mut self.subs[i],
        }
    }

    fn is_sub_file(&self, w: Option<Which>) -> bool {
        matches!(w, Some(Which::Sub(_)))
    }

    fn user(&mut self, d: &Value, w: Option<Which>) {
        let t = ts(d.get("timestamp").and_then(Value::as_str)).filter(|t| *t != 0.0);
        if let Some(t) = t {
            self.last_act_t = self.last_act_t.max(t);
        }
        let msg = d.get("message").filter(|m| !m.is_null());
        let c = msg.and_then(|m| m.get("content")).cloned().unwrap_or(Value::Null); // fallback: a user line with no content has none
        let sub_file = self.is_sub_file(w);
        let flag = |k: &str| super::text::truthy(d.get(k));
        if !(sub_file || flag("isSidechain") || flag("isMeta") || flag("isCompactSummary")) {
            // the card shows the message itself: not the line a sender or the dashboard put above it
            let prompt = prompt_text(&c);
            let (from, line) = match prompt.as_deref().and_then(super::provider::from_peer) {
                Some((from, body)) => (Some(from.to_string()), first_prompt_line(&Value::String(body.to_string()))),
                None => (None, prompt.as_deref().and_then(|p| first_prompt_line(&Value::String(super::provider::unmarked(p).to_string())))),
            };
            if let Some(a) = line {
                // a short reply says nothing about the task: keep the last substantive prompt
                if a.split_whitespace().count() >= 6 || self.asked.is_none() {
                    self.asked = Some(a);
                    self.asked_from = from;
                }
            }
            if let Some(pt) = prompt_text(&c) {
                if let Some(t) = t {
                    if !pt.starts_with("Nudge from the user") {
                        self.user_t = self.user_t.max(t);
                    }
                }
                if d.get("uuid").is_some_and(|u| super::text::truthy(Some(u))) {
                    // a new message from the user closes every question still open
                    let ks: Vec<String> = self.pending.iter().filter(|(_, e)| e.ask.is_some()).map(|(k, _)| k.clone()).collect();
                    for k in ks {
                        self.pending.remove(&k);
                    }
                }
            }
        }
        if !(sub_file || flag("isSidechain")) {
            self.helper_user(d, &c, t.unwrap_or_else(when::now)); // fallback: a line with no valid time is dated now, as Python
        }
        if let Value::Array(a) = &c {
            for b in a {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let ev = b.get("tool_use_id").and_then(Value::as_str).and_then(|k| self.pending.remove(k));
                    if let Some(items) = b.get("content").and_then(Value::as_array) {
                        self.shots(items, ev.as_ref().map(|e| e.tool.as_str()), t.unwrap_or_else(when::now)); // fallback: a line with no valid time is dated now, as Python
                    }
                }
            }
        }
    }

    /// Images a tool handed back: the session's latest few, for its detail.
    fn shots(&mut self, content: &[Value], tool: Option<&str>, t: f64) {
        for x in content {
            if x.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let Some(src) = x.get("source").filter(|s| s.is_object()) else { continue };
            if src.get("type").and_then(Value::as_str) != Some("base64") {
                continue;
            }
            let Some(data) = src.get("data").and_then(Value::as_str) else { continue };
            let mt = src.get("media_type").and_then(Value::as_str).filter(|m| ["image/png", "image/jpeg", "image/webp", "image/gif"].contains(m));
            let Some(mt) = mt else { continue };
            if data.len() > 8 << 20 {
                continue;
            }
            let id = sha1_16(data.as_bytes());
            if self.shots.iter().any(|o| o.id == id) {
                continue;
            }
            self.shots.push_back(Shot { id, t: round1(t), tool: shot_tool(tool).to_string(), mt: mt.to_string(), b64: data.to_string() });
            while self.shots.len() > SHOTS_KEEP {
                self.shots.pop_front();
            }
        }
    }

    /// Main-chain user lines that start or end a helper: a background shell's start (its tool_result), a sync subagent's result, and
    /// the `<task-notification>` that ends a background shell or async agent.
    fn helper_user(&mut self, _d: &Value, c: &Value, t: f64) {
        if let Value::String(s) = c {
            if s.contains("<task-notification>") {
                if let Some(m) = rx!(r"<task-id>([\w-]+)</task-id>").captures(s) {
                    let st = rx!(r"<status>(\w+)</status>").captures(s).map(|x| x[1].to_string()).unwrap_or_default(); // fallback: Python does the same: no status reads as empty
                    let ex = rx!(r"exit code (-?\d+)").captures(s);
                    let ok = st == "completed" && !ex.is_some_and(|e| &e[1] != "0");
                    let end = (t, if ok { "done" } else { "failed" });
                    self.hl_end.insert(m[1].to_string(), end);
                    if let Some(tu) = rx!(r"<tool-use-id>([\w-]+)</tool-use-id>").captures(s) {
                        self.hl_end.insert(tu[1].to_string(), end);
                    }
                    self.hl_end.cap(400);
                }
            }
            return;
        }
        let Value::Array(items) = c else { return };
        for b in items {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let tuid = s_of(b, "tool_use_id").to_string();
            let text: String = match b.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(a)) => a.iter().filter(|x| x.is_object()).map(|x| s_of(x, "text")).collect(),
                _ => String::new(), // fallback: a content that is neither text nor a list has no text
            };
            let text: String = text.chars().take(600).collect();
            if let Some(m) = rx!(r"^Command (?:running in background with ID: |did not complete.{0,80}?moved to the background \(ID: )(\w+)").captures(&text) {
                let ev = self.pending.get(&tuid).cloned();
                let inp = ev.as_ref().and_then(|e| e.inp.clone()).unwrap_or(json!({})); // fallback: a shell started by a call that is no longer pending has no input, as Python's `ev.get('inp') or {}`
                let started = ev.as_ref().map(|e| e.t).unwrap_or_else(|| round1(t)); // fallback: a shell started by a call that is no longer pending starts when its result arrived
                self.hl_shell.insert(m[1].to_string(), Shell { desc: inp.get("description").and_then(Value::as_str).map(String::from), tool: ev.map(|e| e.tool), inp, started });
                self.hl_shell.cap(40);
            } else if self.hl_tu.contains(&tuid) && !text.starts_with("Async agent launched") {
                self.hl_end.insert(tuid, (t, if super::text::truthy(b.get("is_error")) { "failed" } else { "done" }));
            }
        }
    }

    fn asst(&mut self, places: &Places, d: &Value, w: Option<Which>) {
        let msg = obj_or_empty(d.get("message"));
        let t = ts(d.get("timestamp").and_then(Value::as_str)).filter(|t| *t != 0.0).unwrap_or_else(when::now); // fallback: a line with no valid time is dated now, as Python
        let sub_file = self.is_sub_file(w);
        let sub = sub_file || super::text::truthy(d.get("isSidechain"));
        self.last_act_t = self.last_act_t.max(t);
        let model = msg.get("model").and_then(Value::as_str);
        let usage = obj_or_empty(msg.get("usage"));
        let rid = [d.get("requestId"), msg.get("id"), d.get("uuid")].into_iter().flatten().find_map(|v| v.as_str().filter(|s| !s.is_empty())).unwrap_or("").to_string(); // fallback: Python does the same: a line with no id is keyed by the empty text
        let real = model.is_some_and(|m| !m.is_empty() && !m.starts_with('<'));
        if real && !self.seen.contains(&rid) {
            self.seen.insert(rid.clone(), ());
            self.seen.cap(4000);
            let m = model.expect("real implies a model").to_string();
            *self.models.entry(m.clone()).or_insert(0) += 1;
            if sub {
                *self.sub_models.entry(m).or_insert(0) += 1;
            }
        }
        if sub && !sub_file {
            self.sc_ids.insert(d.get("agentId").and_then(Value::as_str).unwrap_or("?").to_string()); // fallback: a sidechain line with no agent id counts under `?`, as Python
        }
        let content: Vec<Value> = msg.get("content").and_then(Value::as_array).cloned().unwrap_or_default(); // fallback: Python does the same: a message with no content list has no blocks
        if sub_file {
            let path = self.file(w.expect("a sub file has a handle")).path.clone();
            self.helper_asst(d, &path, &msg, &content, t, if real { model } else { None }, &usage);
        } else if !sub {
            for b in &content {
                let name = s_of(b, "name");
                if b.get("type").and_then(Value::as_str) == Some("tool_use") && (name == "Agent" || name == "Task") {
                    let inp = obj_or_empty(b.get("input"));
                    self.hl_tu.insert(s_of(b, "id").to_string(), (round1(t), inp.get("subagent_type").map(|v| v.as_str().map_or_else(|| v.to_string(), String::from)).unwrap_or_default())); // fallback: Python does the same: no subagent type reads as empty
                    self.hl_tu.cap(300);
                } else if b.get("type").and_then(Value::as_str) == Some("tool_use") && (name == "TaskStop" || name == "KillShell") {
                    let inp = obj_or_empty(b.get("input"));
                    let k = inp.get("task_id").filter(|v| super::text::truthy(Some(v))).or_else(|| inp.get("shell_id")).and_then(Value::as_str);
                    if let Some(k) = k {
                        if !self.hl_end.contains(k) {
                            self.hl_end.insert(k.to_string(), (t, "done")); // stopped on purpose: over, not failed
                        }
                    }
                }
            }
        }
        if !sub && real {
            let ctx = ctx_of(&usage);
            self.model = model.map(String::from);
            self.ctx = Some(ctx);
            self.last_asst_t = Some(t);
            if self.last_rid.as_deref() == Some(rid.as_str()) && !self.hist.is_empty() {
                // several lines of one request carry the same usage
                *self.hist.back_mut().expect("checked") = (round1(t), ctx);
            } else {
                self.hist.push_back((round1(t), ctx));
                while self.hist.len() > 300 {
                    self.hist.pop_front();
                }
            }
            self.last_rid = Some(rid);
            if usage.get("cache_creation").map_or(0, |c| i_of(c, "ephemeral_1h_input_tokens")) > 0 { // fallback: a usage with no cache creation counts zero tokens
                self.wrote_1h = true;
            }
        }
        for b in &content {
            if !b.is_object() {
                continue;
            }
            let ty = s_of(b, "type");
            if ty == "text" && !sub && !s_of(b, "text").trim().is_empty() {
                let text = s_of(b, "text");
                self.last_text = Some(text.trim().chars().take(4000).collect());
                let head: String = text.chars().take(1500).collect();
                self.summary = plain_summary(&head, 140);
            } else if ty == "tool_use" {
                let tid = s_of(b, "id").to_string();
                if self.seen_tools.contains(&tid) {
                    continue;
                }
                self.seen_tools.insert(tid.clone(), ());
                self.seen_tools.cap(3000);
                let inp = obj_or_empty(b.get("input"));
                let mut texts: Vec<String> = ["file_path", "path", "notebook_path", "command"].iter().filter_map(|k| inp.get(*k).and_then(Value::as_str).map(String::from)).collect();
                if let Some(c) = d.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) {
                    texts.push(c.to_string());
                }
                let mut projs: Vec<String> = vec![];
                for x in &texts {
                    for p in places.projects_in(x) {
                        if !projs.contains(&p) {
                            projs.push(p);
                        }
                    }
                }
                for x in &texts {
                    let set: HashSet<String> = places.work_projects(x).into_iter().collect();
                    for p in set {
                        *self.rel.entry(p).or_insert(0) += 1;
                    }
                }
                let tool = { let n = s_of(b, "name"); if n.is_empty() { "?".to_string() } else { n.to_string() } };
                let mut ev = Event { id: tid.clone(), t: round1(t), tool: tool.clone(), arg: arg_of(&inp), projects: projs, sub, inp: None, wait: vec![], ask: None };
                if !sub {
                    ev.inp = Some(keep_inputs(&inp));
                    let cmd = inp.get("command").and_then(Value::as_str).unwrap_or(""); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
                    if cmd.contains("job") {
                        ev.wait = super::waits::shell_waits_job_wait(cmd);
                    }
                    if tool == "AskUserQuestion" {
                        ev.ask = Some(ask_brief(&inp));
                    }
                    self.pending.insert(tid, ev.clone());
                    self.pending.cap(200);
                }
                self.events.push_back(ev.clone());
                while self.events.len() > 800 {
                    self.events.pop_front();
                }
                if EDIT_TOOLS.contains(&tool.as_str()) {
                    if let Some(p) = inp.get("file_path").filter(|v| super::text::truthy(Some(v))).or_else(|| inp.get("notebook_path")).and_then(Value::as_str) {
                        self.edits.insert(places.norm_path(p), round1(t));
                        if self.edits.len() > 300 {
                            let mut ks: Vec<(String, f64)> = self.edits.iter().map(|(k, v)| (k.clone(), *v)).collect();
                            ks.sort_by(|a, b| a.1.total_cmp(&b.1));
                            for (k, _) in ks.into_iter().take(100) {
                                self.edits.remove(&k);
                            }
                        }
                    }
                }
            }
        }
    }

    /// A subagent transcript line: its last tool call, context size, and whether it has handed back.
    #[allow(clippy::too_many_arguments)]
    fn helper_asst(&mut self, d: &Value, path: &Path, msg: &Value, content: &[Value], t: f64, model: Option<&str>, usage: &Value) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).expect("a transcript has a name");
        let aid = d.get("agentId").and_then(Value::as_str).filter(|a| !a.is_empty()).map(String::from).unwrap_or_else(|| name.trim_start_matches("agent-").trim_end_matches(".jsonl").to_string()); // fallback: Python does the same: no agentId in the line, the file name gives it
        let h = self.hl_sub.entry(aid).or_default();
        h.t = h.t.max(t);
        if let Some(m) = model {
            h.model = Some(m.to_string());
            h.ctx = Some(ctx_of(usage));
        }
        for b in content {
            if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                let inp = obj_or_empty(b.get("input"));
                let tool = { let n = s_of(b, "name"); if n.is_empty() { "?".to_string() } else { n.to_string() } };
                h.inp = keep_inputs(&inp);
                h.ended = tool == "SubagentHandback";
                h.tool = Some(tool);
            }
        }
        if msg.get("stop_reason").and_then(Value::as_str) == Some("end_turn") {
            h.ended = true;
        }
    }
}

#[derive(Clone, Copy)]
pub enum Which {
    Main,
    Sub(usize),
}

fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

fn sha1_16(b: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let d = Sha1::digest(b);
    d.iter().map(|x| format!("{x:02x}")).collect::<String>()[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_times() {
        // Python: datetime.fromisoformat("2026-12-17T10:00:00.500+00:00").timestamp() = 1797501600.5 (computed by job.py `_ts`)
        assert_eq!(ts(Some("2026-12-17T10:00:00.500Z")), Some(1797501600.5));
        assert_eq!(ts(Some("nonsense")), None);
        assert_eq!(ts(None), None);
    }

    #[test]
    fn ordered_map_keeps_place_and_drops_the_oldest() {
        let mut m: Ord<i32> = Ord::default();
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("a".into(), 3);
        assert_eq!(m.0.iter().map(|(k, v)| (k.as_str(), *v)).collect::<Vec<_>>(), [("a", 3), ("b", 2)]);
        m.insert("c".into(), 4);
        m.cap(2);
        assert!(!m.contains("a") && m.contains("c"));
    }

    /// 25 Dec 2026: the line at the cut held megabytes, was read a byte at a time, and kept the dashboard from answering for ten minutes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_huge_line_at_the_cut_is_read_in_few_reads_and_whole() {
        let p = std::env::temp_dir().join(format!("job_cut_{}.jsonl", std::process::id()));
        let mark = |fill: usize, at: &str| format!("{{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"x\":\"{}\",\"timestamp\":\"{at}\"}}\n", "y".repeat(fill));
        std::fs::write(&p, mark(1, "2026-12-17T10:00:00Z") + &mark(3 << 20, "2026-12-17T11:00:00Z") + &mark(1, "2026-12-17T12:00:00Z")).unwrap();
        let reads = || -> u64 { std::fs::read_to_string("/proc/thread-self/io").unwrap().lines().find_map(|l| l.strip_prefix("syscr: ")).unwrap().parse().unwrap() };
        let (mut s, n) = (Sess::new("x"), reads());
        s.head_compactions(&p, 0, 1000).unwrap();
        let n = reads() - n;
        std::fs::remove_file(&p).unwrap();
        assert_eq!(s.compactions, [1797501600.0, 1797505200.0], "the line at the cut counts, the one after it does not");
        assert!(n < 50, "{n} reads");
    }
}
