//! The token ledger (job.py `TokenLedger`): every assistant message of the last eight days from Claude Code's session files (main
//! transcripts and subagent transcripts), plus the dashboard's own background calls. Read once, then only the bytes added since (an
//! offset per file), deduplicated by message id (a message's content blocks are separate lines; a resumed or forked session repeats old
//! messages: each counts once, for the session where it was first read). Kept in `token_ledger.json` in the format Python writes, so a
//! restart reads only what came after the last save. Only `refresh` changes it.

use super::projects::Projects;
use super::util::{parse_iso_ts, truthy};
use super::Clock;
use crate::core::fallback;
use crate::core::state::{append, is_shadow, write_atomic, Mode};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Messages (and session files) older than this are dropped or not read.
pub const TOKEN_KEEP_S: f64 = 8.0 * 86400.0;
/// New transcript lines are read at most this often, and only while the sheet asks.
pub const TOKEN_REFRESH_S: f64 = 60.0;
/// The ledger is saved at most this often (a restart then re-reads only what came after).
pub const TOKEN_SAVE_S: f64 = 300.0;
/// The background-call file is cut back to `TOKEN_KEEP_S` when it grows past this.
pub const BG_USAGE_MAX: u64 = 1 << 20;
/// The session id of the dashboard's own `claude -p` calls.
pub const BG_SID: &str = "workstation-background";
const CHUNK: u64 = 8 << 20;
const SAVE_BYTES: u64 = 64 << 20;

/// One message: `[t, session, model, input, output, cache write 5 min, cache write 1 h, cache read, fast]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Msg {
    pub t: f64,
    pub sid: String,
    pub model: String,
    pub v: [i64; 5],
    pub fast: i64,
}

impl Msg {
    pub fn to_json(&self) -> Value {
        json!([self.t, self.sid, self.model, self.v[0], self.v[1], self.v[2], self.v[3], self.v[4], self.fast])
    }

    pub fn from_json(v: &Value) -> Result<Msg, String> {
        let a = v.as_array().filter(|a| a.len() == 9).ok_or("a message is not a list of 9")?;
        let int = |i: usize| a[i].as_i64().ok_or_else(|| format!("field {i} is not an integer"));
        Ok(Msg {
            t: a[0].as_f64().ok_or("no time")?,
            sid: a[1].as_str().ok_or("no session")?.into(),
            model: a[2].as_str().ok_or("no model")?.into(),
            v: [int(3)?, int(4)?, int(5)?, int(6)?, int(7)?],
            fast: int(8)?,
        })
    }
}

/// What the ledger knows of one session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sess {
    /// Custom title.
    pub ct: Option<String>,
    /// Agent name.
    pub an: Option<String>,
    pub cwd: Option<String>,
    /// Tool calls per project, in the order the projects first appeared.
    pub p: Vec<(String, i64)>,
    /// Time of the last message.
    pub t: Option<f64>,
}

impl Sess {
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        for (k, v) in [("ct", &self.ct), ("an", &self.an), ("cwd", &self.cwd)] {
            if let Some(v) = v {
                m.insert(k.into(), json!(v));
            }
        }
        if !self.p.is_empty() {
            m.insert("p".into(), Value::Object(self.p.iter().map(|(k, n)| (k.clone(), json!(n))).collect()));
        }
        if let Some(t) = self.t {
            m.insert("t".into(), json!(t));
        }
        Value::Object(m)
    }

    pub fn from_json(v: &Value) -> Result<Sess, String> {
        let o = v.as_object().ok_or("a session is not an object")?;
        let text = |k: &str| -> Result<Option<String>, String> {
            match o.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(format!("`{k}` is not text")),
            }
        };
        let p = match o.get("p") {
            None => vec![],
            Some(Value::Object(p)) => p.iter().map(|(k, n)| n.as_i64().map(|n| (k.clone(), n)).ok_or_else(|| format!("tool count of {k} is no integer"))).collect::<Result<_, _>>()?,
            Some(_) => return Err("`p` is not an object".into()),
        };
        Ok(Sess { ct: text("ct")?, an: text("an")?, cwd: text("cwd")?, p, t: o.get("t").and_then(Value::as_f64) })
    }
}

/// Numbers of the last refresh, for the answer's `perf`.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub refresh_ms: Option<f64>,
    pub read_mb: f64,
    pub files: usize,
}

type FileKey = [i64; 3]; // offset of the next unread line, size, mtime_ns when last read

pub struct Ledger {
    path: PathBuf,
    roots: Vec<PathBuf>,
    bg_path: PathBuf,
    clock: Clock,
    zone: jiff::tz::TimeZone,
    projects: Arc<Projects>,
    files: HashMap<String, FileKey>,
    pub msgs: IndexMap<String, Msg>,
    pub sess: IndexMap<String, Sess>,
    /// `[bytes read, bytes to read]` while a refresh runs; shared so the page can be told while the ledger is busy.
    pub progress: Arc<Mutex<Option<[u64; 2]>>>,
    saved: f64,
    dirty: bool,
    pub stats: Stats,
    /// `(file, cause)` of each transcript the last refresh could not read: its messages are missing from the totals.
    pub skipped: Vec<(String, String)>,
    /// A malformed line is logged once per file.
    complained: HashSet<String>,
    /// Per transcript: how many lines could not be read and the first cause. Served through `skipped` while the file stays listed.
    bad_lines: HashMap<String, (usize, String)>,
}

/// `(path, size, mtime_ns, default session id)` of a session file.
type Listed = (String, i64, i64, String);

fn mtime_f(m: &std::fs::Metadata) -> f64 {
    m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9
}

/// The entries of a folder; one that is not there is none, any other failure is logged (once per kind and folder), counted, and
/// pushed on `bad` as `(folder, cause)` so the breakdown names it.
fn entries(p: &Path, bad: &mut Vec<(String, String)>) -> Vec<(std::fs::DirEntry, std::fs::FileType)> {
    match std::fs::read_dir(p) {
        // fallback: a session folder may be gone or never made (no subagents); that is no error
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => {
            fallback::used_once(&p.display().to_string(), "token ledger folder", format!("{}: {e}", p.display()), "no files from that folder, listed in the breakdown's skipped");
            bad.push((p.display().to_string(), format!("cannot list the folder: {e}")));
            vec![]
        }
        Ok(rd) => {
            let mut out = vec![];
            for e in rd {
                match e.and_then(|e| e.file_type().map(|t| (e, t))) {
                    Ok(x) => out.push(x),
                    Err(e) => {
                        fallback::used_once(&p.display().to_string(), "token ledger folder", format!("{}: {e}", p.display()), "the entries but the failing one, listed in the breakdown's skipped");
                        bad.push((p.display().to_string(), format!("cannot read an entry of the folder: {e}")));
                    }
                }
            }
            // by name: a message that two files hold is counted where first read, so the order must not depend on the file system
            out.sort_by_key(|(e, _)| e.file_name());
            out
        }
    }
}

/// `str(v)` of a decoded JSON value: a string as it is, anything else as its JSON text.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `int(x or 0)` of a usage count.
fn count(v: Option<&Value>) -> Result<i64, String> {
    match v {
        None => Ok(0),
        Some(v) if !truthy(v) => Ok(0),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).ok_or_else(|| format!("count {n} out of range")),
        Some(Value::String(s)) => s.trim().parse().map_err(|e| format!("count {s:?}: {e}")),
        Some(other) => Err(format!("count {other} is no number")),
    }
}

impl Ledger {
    pub fn new(path: PathBuf, roots: Vec<PathBuf>, bg_path: PathBuf, clock: Clock, zone: jiff::tz::TimeZone, projects: Arc<Projects>) -> Ledger {
        let mut l = Ledger {
            path,
            roots,
            bg_path,
            clock,
            zone,
            projects,
            files: HashMap::new(),
            msgs: IndexMap::new(),
            sess: IndexMap::new(),
            progress: Arc::new(Mutex::new(None)),
            saved: 0.0,
            dirty: false,
            stats: Stats::default(),
            skipped: vec![],
            complained: HashSet::new(),
            bad_lines: HashMap::new(),
        };
        match l.load() {
            Ok(()) => {}
            Err(e) => {
                fallback::used("token ledger file", e, "an empty ledger, read again from the transcripts");
                (l.files, l.msgs, l.sess) = (HashMap::new(), IndexMap::new(), IndexMap::new());
            }
        }
        l
    }

    fn load(&mut self) -> Result<(), String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()), // the first run has no ledger yet
            Err(e) => return Err(format!("cannot read {}: {e}", self.path.display())),
        };
        let at = |e: String| format!("{}: {e}", self.path.display());
        let d: Value = serde_json::from_str(&text).map_err(|e| at(e.to_string()))?;
        let o = d.as_object().ok_or_else(|| at("not an object".into()))?;
        if o.get("v").and_then(Value::as_i64) != Some(1) {
            return Err(at("not version 1".into()));
        }
        let sect = |k: &str| o.get(k).and_then(Value::as_object).ok_or_else(|| at(format!("no `{k}` object")));
        for (path, f) in sect("files")? {
            let a = f.as_array().filter(|a| a.len() == 3).ok_or_else(|| at(format!("file {path}: not a list of 3")))?;
            let n = |i: usize| a[i].as_i64().ok_or_else(|| at(format!("file {path}: field {i} is no integer")));
            self.files.insert(path.clone(), [n(0)?, n(1)?, n(2)?]);
        }
        for (id, m) in sect("msgs")? {
            self.msgs.insert(id.clone(), Msg::from_json(m).map_err(|e| at(format!("message {id}: {e}")))?);
        }
        for (sid, s) in sect("sess")? {
            self.sess.insert(sid.clone(), Sess::from_json(s).map_err(|e| at(format!("session {sid}: {e}")))?);
        }
        Ok(())
    }

    /// `(path, size, mtime_ns, default session id)` of every session file changed since `cut`.
    /// With the folders that could not be listed.
    fn list(&self, cut: f64) -> (Vec<Listed>, Vec<(String, String)>) {
        let mut bad = vec![];
        let mut out = vec![];
        let mut add = |path: &Path, sid: &str| {
            // fallback: a file that vanished between listing and stat is not read
            if let Some(m) = crate::core::fallback::gone(std::fs::metadata(path), "token ledger file", path) {
                if mtime_f(&m) >= cut {
                    out.push((path.display().to_string(), m.size() as i64, m.mtime() * 1_000_000_000 + m.mtime_nsec(), sid.to_string()));
                }
            }
        };
        for root in &self.roots {
            for (pd, _) in entries(root, &mut bad).into_iter().filter(|(_, t)| t.is_dir()) {
                for (e, ft) in entries(&pd.path(), &mut bad) {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if let Some(sid) = name.strip_suffix(".jsonl") {
                        add(&e.path(), sid);
                    } else if ft.is_dir() && e.metadata().is_ok_and(|m| mtime_f(&m) >= cut - TOKEN_KEEP_S) {
                        for (s, _) in entries(&e.path().join("subagents"), &mut bad) {
                            if s.file_name().to_string_lossy().ends_with(".jsonl") {
                                add(&s.path(), &name);
                            }
                        }
                    }
                }
            }
        }
        add(&self.bg_path, BG_SID);
        (out, bad)
    }

    fn sess_mut(&mut self, sid: &str) -> &mut Sess {
        self.sess.entry(sid.to_string()).or_default()
    }

    fn complain(&mut self, path: &str, why: &str) {
        if self.complained.insert(path.to_string()) {
            fallback::used("token ledger line", format!("{path}: {why}"), "that line skipped (reported once per file)");
        }
    }

    fn line(&mut self, ln: &[u8], sid0: &str) -> Result<(), String> {
        let head = &ln[..ln.len().min(40)];
        let has = |h: &[u8], pat: &[u8]| h.windows(pat.len()).any(|w| w == pat);
        if has(head, b"\"custom-title\"") || has(head, b"\"agent-name\"") {
            let d: Value = serde_json::from_slice(ln).map_err(|e| e.to_string())?;
            let custom = d["type"] == "custom-title";
            let v = if custom { &d["customTitle"] } else { &d["agentName"] };
            if let Some(t) = v.as_str().map(str::trim).filter(|t| !t.is_empty()) {
                let sid = match d["sessionId"].as_str() {
                    Some(s) if !s.is_empty() => s.to_string(),
                    _ => sid0.to_string(),
                };
                let t: String = t.chars().take(120).collect();
                let s = self.sess_mut(&sid);
                if custom { s.ct = Some(t) } else { s.an = Some(t) }
            }
            return Ok(());
        }
        if !has(ln, b"\"usage\"") || !has(ln, b"\"assistant\"") {
            return Ok(());
        }
        let d: Value = serde_json::from_slice(ln).map_err(|e| e.to_string())?;
        if d["type"] != "assistant" {
            return Ok(());
        }
        let Some(msg) = d.get("message").filter(|m| m.is_object()) else { return Ok(()) };
        let Some(u) = msg.get("usage").and_then(Value::as_object) else { return Ok(()) };
        let model = msg["model"].as_str().filter(|m| !m.is_empty());
        let mid = [&msg["id"], &d["requestId"], &d["uuid"]].into_iter().find(|v| truthy(v)).and_then(Value::as_str);
        let t = d["timestamp"].as_str().and_then(|s| parse_iso_ts(s, &self.zone)).filter(|t| *t != 0.0);
        let (Some(model), Some(mid), Some(t)) = (model.filter(|m| !m.starts_with('<')), mid, t) else { return Ok(()) }; // <synthetic>: no API call
        let sid = match &d["sessionId"] {
            v if truthy(v) => py_str(v),
            _ => sid0.to_string(),
        };
        let (c5, c1) = match u.get("cache_creation").and_then(Value::as_object).filter(|c| !c.is_empty()) {
            Some(cc) => (count(cc.get("ephemeral_5m_input_tokens"))?, count(cc.get("ephemeral_1h_input_tokens"))?),
            None => (count(u.get("cache_creation_input_tokens"))?, 0),
        };
        let vals = [count(u.get("input_tokens"))?, count(u.get("output_tokens"))?, c5, c1, count(u.get("cache_read_input_tokens"))?];
        let fast = i64::from(u.get("speed").and_then(Value::as_str) == Some("fast"));
        let t = super::util::py_round(t, 1);
        match self.msgs.get_mut(mid) {
            None => {
                self.msgs.insert(mid.to_string(), Msg { t, sid: sid.clone(), model: model.chars().take(60).collect(), v: vals, fast });
            }
            Some(r) if r.sid != sid => return Ok(()), // the same message in another session's file: counted where first read
            Some(r) => {
                for k in 0..5 {
                    r.v[k] = r.v[k].max(vals[k]);
                }
                r.fast = r.fast.max(fast);
            }
        }
        let cwd = d["cwd"].as_str().filter(|c| !c.is_empty()).map(|c| c.chars().take(300).collect::<String>());
        let mut texts = vec![];
        let blocks: &[Value] = match msg["content"].as_array() {
            Some(a) => a,
            None => &[],
        };
        for b in blocks {
            if b["type"] == "tool_use" {
                if let Some(inp) = b["input"].as_object() {
                    let parts: Vec<String> = ["file_path", "notebook_path", "path", "command"]
                        .iter()
                        .filter_map(|k| inp.get(*k).filter(|v| truthy(v)))
                        .map(py_str)
                        .collect();
                    if !parts.is_empty() {
                        texts.push(parts.join(" "));
                    }
                }
            }
        }
        let mut found: Vec<Vec<String>> = vec![];
        for txt in &texts {
            let cut: String = txt.chars().take(4000).collect();
            let mut seen = vec![];
            for p in self.projects.work_projects(&cut) {
                if !seen.contains(&p) {
                    seen.push(p);
                }
            }
            found.push(seen);
        }
        let s = self.sess_mut(&sid);
        s.t = Some(match s.t {
            Some(x) => x.max(t),
            None => t,
        });
        if s.cwd.is_none() {
            s.cwd = cwd;
        }
        for projects in found {
            for p in projects {
                match s.p.iter_mut().find(|(k, _)| *k == p) {
                    Some(e) => e.1 += 1,
                    None => s.p.push((p, 1)),
                }
            }
        }
        Ok(())
    }

    /// Read what is new in one file; the bytes read.
    fn read(&mut self, path: &str, size: i64, mtime_ns: i64, sid0: &str) -> Result<u64, String> {
        let prev = self.files.get(path).copied();
        if prev.is_some_and(|f| f[1] == size && f[2] == mtime_ns) {
            return Ok(0);
        }
        let off = match prev {
            Some(f) if size >= f[0] => f[0],
            _ => 0, // a file that shrank is read again from the start (ids dedupe)
        };
        if off == 0 {
            self.bad_lines.remove(path); // its lines are counted again below
        }
        let mut fh = std::fs::File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;
        fh.seek(SeekFrom::Start(off as u64)).map_err(|e| format!("{path}: {e}"))?;
        let (mut pos, mut carry) = (off as u64, Vec::<u8>::new());
        while pos < size as u64 {
            let mut chunk = vec![0u8; CHUNK.min(size as u64 - pos) as usize];
            let n = fh.read(&mut chunk).map_err(|e| format!("cannot read {path}: {e}"))?;
            if n == 0 {
                break;
            }
            chunk.truncate(n);
            pos += n as u64;
            if let Some(p) = self.progress.lock().expect("progress lock").as_mut() {
                p[0] += n as u64;
            }
            let mut buf = std::mem::take(&mut carry);
            buf.extend_from_slice(&chunk);
            let Some(i) = buf.iter().rposition(|b| *b == b'\n') else {
                carry = buf;
                continue;
            };
            for ln in buf[..i].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                if let Err(e) = self.line(ln, sid0) {
                    self.bad_lines.entry(path.to_string()).or_insert((0, e.clone())).0 += 1;
                    self.complain(path, &e);
                }
            }
            carry = buf[i + 1..].to_vec();
        }
        // a last line still being written is read next time
        self.files.insert(path.to_string(), [pos as i64 - carry.len() as i64, size, mtime_ns]);
        Ok(pos - off as u64)
    }

    /// Read what is new, drop what is older than `TOKEN_KEEP_S`, save now and then. The bytes read.
    pub fn refresh(&mut self) -> u64 {
        let t0 = std::time::Instant::now();
        let now = (self.clock)();
        let cut = now - TOKEN_KEEP_S;
        let (listed, folder_errs) = self.list(cut);
        let todo: Vec<_> = listed.iter().filter(|x| !self.files.get(&x.0).is_some_and(|f| f[1] == x.1 && f[2] == x.2)).cloned().collect();
        let read_to = |p: &str| match self.files.get(p) {
            Some(f) => f[0],
            // fallback: a file never read has read zero bytes, as Python
            None => 0,
        };
        let total: i64 = todo.iter().map(|x| (x.1 - read_to(&x.0)).max(0)).sum();
        *self.progress.lock().expect("progress lock") = Some([0, total as u64]);
        let mut n = 0;
        self.skipped = folder_errs;
        for x in &todo {
            match self.read(&x.0, x.1, x.2, &x.3) {
                Ok(b) => n += b,
                Err(e) => {
                    self.skipped.push((x.0.clone(), e.clone())); // served in the breakdown body
                    fallback::used("token ledger file", e, "that file skipped this round");
                }
            }
        }
        let keep: HashSet<&String> = listed.iter().map(|x| &x.0).collect();
        self.files.retain(|p, _| keep.contains(p));
        self.bad_lines.retain(|p, _| keep.contains(p));
        for (p, (n, first)) in &self.bad_lines {
            self.skipped.push((p.clone(), format!("{n} line(s) could not be read and are left out of the totals; first: {first}")));
        }
        let before = self.msgs.len();
        self.msgs.retain(|_, r| r.t >= cut);
        let old = before - self.msgs.len();
        let live: HashSet<&String> = self.msgs.values().map(|r| &r.sid).collect();
        // fallback: a session with no message time counts as time 0, as Python's `or 0`
        let gone: Vec<String> = self.sess.iter().filter(|(s, v)| !live.contains(s) && v.t.unwrap_or(0.0) < cut).map(|(s, _)| s.clone()).collect();
        for s in gone {
            self.sess.shift_remove(&s);
        }
        *self.progress.lock().expect("progress lock") = None;
        if n > 0 || old > 0 {
            self.dirty = true;
        }
        if self.dirty && (now - self.saved >= TOKEN_SAVE_S || n > SAVE_BYTES) && !is_shadow() {
            if let Err(e) = self.save(now) {
                fallback::used("token ledger save", e, "the ledger kept in memory only");
            }
        }
        self.stats = Stats { refresh_ms: Some(super::util::py_round(t0.elapsed().as_secs_f64() * 1000.0, 1)), read_mb: super::util::py_round(n as f64 / 1e6, 2), files: listed.len() };
        n
    }

    pub fn save(&mut self, now: f64) -> Result<(), String> {
        let files: Map<String, Value> = self.files.iter().map(|(p, f)| (p.clone(), json!(f))).collect();
        let msgs: Map<String, Value> = self.msgs.iter().map(|(k, m)| (k.clone(), m.to_json())).collect();
        let sess: Map<String, Value> = self.sess.iter().map(|(k, s)| (k.clone(), s.to_json())).collect();
        let body = json!({"v": 1, "files": files, "msgs": msgs, "sess": sess});
        write_atomic(&self.path, body.to_string().as_bytes(), Mode::Secret).map_err(|e| e.to_string())?;
        (self.saved, self.dirty) = (now, false);
        Ok(())
    }
}

/// Append the tokens of one of the dashboard's own `claude -p` replies, one transcript-shaped line per model, so the plan breakdown
/// counts them (the calls run with `--no-session-persistence`, so Claude Code keeps no session file for them). `d` is the reply's JSON;
/// a reply with no `modelUsage` adds nothing. The file is cut back to `TOKEN_KEEP_S` when it grows past `BG_USAGE_MAX`. Writes, so it
/// fails in shadow mode with the shadow error.
pub fn note_bg_usage(d: &Value, path: &Path, now: f64, id: impl Fn() -> String) -> Result<(), String> {
    let Some(mu) = d.get("modelUsage").and_then(Value::as_object).filter(|m| !m.is_empty()) else { return Ok(()) };
    let ts = jiff::Timestamp::from_microsecond((now * 1e6).floor() as i64).map_err(|e| e.to_string())?.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let mut lines = String::new();
    for (model, u) in mu {
        let Some(u) = u.as_object() else { continue };
        let n = |k: &str| count(u.get(k));
        let usage = json!({"input_tokens": n("inputTokens")?, "output_tokens": n("outputTokens")?, "cache_creation_input_tokens": n("cacheCreationInputTokens")?,
                           "cache_read_input_tokens": n("cacheReadInputTokens")?});
        lines.push_str(&json!({"type": "assistant", "sessionId": BG_SID, "timestamp": ts, "message": {"id": format!("bg-{}", id()), "model": model, "usage": usage}}).to_string());
        lines.push('\n');
    }
    append(path, lines.as_bytes()).map_err(|e| e.to_string())?;
    let size = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?.len();
    if size > BG_USAGE_MAX {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let zone = jiff::tz::TimeZone::UTC;
        let mut keep = String::new();
        for ln in text.lines() {
            let v: Value = serde_json::from_str(ln).map_err(|e| format!("{}: {e}", path.display()))?;
            let t = v["timestamp"].as_str().and_then(|s| parse_iso_ts(s, &zone)).ok_or_else(|| format!("{}: a line with no time", path.display()))?;
            if t >= now - TOKEN_KEEP_S {
                keep.push_str(ln);
                keep.push('\n');
            }
        }
        write_atomic(path, keep.as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{load, reference_dir, reference_home, same};
    use super::*;

    const NOW: f64 = 1_765_000_000.0;

    pub fn projects() -> Arc<Projects> {
        // the paths of the reference transcripts name the reference home; the folders need not exist, so no name is a worktree
        let d = crate::core::testutil::scratch("plan-ledger-projects");
        Arc::new(Projects::new(vec![d.join("Code")], d.join("opt"), None, &reference_home()))
    }

    fn ledger(name: &str) -> (Ledger, PathBuf) {
        let d = crate::core::testutil::scratch(&format!("plan-ledger-{name}"));
        let t = reference_dir().join("transcripts");
        let l = Ledger::new(d.join("ledger.json"), vec![t.clone()], t.join("bg.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        (l, d)
    }

    fn dump(l: &Ledger) -> Value {
        let sess: Map<String, Value> = l.sess.iter().map(|(k, s)| (k.clone(), s.to_json())).collect();
        let msgs: Map<String, Value> = l.msgs.iter().map(|(k, m)| (k.clone(), m.to_json())).collect();
        let files: Map<String, Value> = l.files.iter().map(|(p, f)| (Path::new(p).strip_prefix(reference_dir().join("transcripts")).unwrap().display().to_string(), json!([f[0], f[1]]))).collect();
        json!({"msgs": msgs, "sess": sess, "files": files})
    }

    #[test]
    fn a_refresh_reads_what_the_python_ledger_reads() {
        let (mut l, _) = ledger("refresh");
        let n = l.refresh();
        assert!(n > 0);
        same(&dump(&l), &load("ledger.json"), "ledger");
        assert_eq!(l.stats.files, 4);
        assert_eq!(l.refresh(), 0, "nothing new: nothing read");
    }

    #[test]
    fn a_saved_ledger_is_read_back_and_reads_only_what_came_after() {
        let (mut l, d) = ledger("saved");
        l.refresh();
        l.save(NOW).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(d.join("ledger.json")).unwrap()).unwrap();
        // the keys Python's save writes (compat/plan/reference/ledger_saved_keys.json)
        let keys: Vec<&str> = saved.as_object().unwrap().keys().map(String::as_str).collect();
        let want = load("ledger_saved_keys.json");
        let mut want_keys: Vec<&str> = want["keys"].as_array().unwrap().iter().map(|k| k.as_str().unwrap()).collect();
        let mut got = keys.clone();
        got.sort();
        want_keys.sort();
        assert_eq!(got, want_keys);
        assert_eq!(saved["v"], want["v"]);
        let t = reference_dir().join("transcripts");
        let mut again = Ledger::new(d.join("ledger.json"), vec![t.clone()], t.join("bg.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        assert_eq!(again.msgs.len(), l.msgs.len());
        assert_eq!(again.refresh(), 0, "the offsets were saved");
        same(&dump(&again), &load("ledger.json"), "ledger after a restart");
    }

    #[test]
    fn a_growing_file_is_read_from_its_offset_and_a_partial_line_waits() {
        let d = crate::core::testutil::scratch("plan-ledger-grow");
        let root = d.join("projects");
        std::fs::create_dir_all(root.join("p")).unwrap();
        let f = root.join("p/sid1.jsonl");
        let msg = |id: &str, out: i64| format!(r#"{{"type":"assistant","sessionId":"sid1","timestamp":"2025-12-06T05:00:00.000Z","message":{{"id":"{id}","model":"claude-opus-5-5","usage":{{"input_tokens":1,"output_tokens":{out}}}}}}}"#);
        let (a, b) = (msg("a", 5), msg("b", 7));
        std::fs::write(&f, format!("{a}\n{}", &b[..30])).unwrap();
        let mut l = Ledger::new(d.join("l.json"), vec![root.clone()], d.join("none.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        l.refresh();
        assert_eq!(l.msgs.len(), 1, "the unfinished line is not read");
        std::fs::write(&f, format!("{a}\n{b}\n{}\n", msg("a", 9))).unwrap(); // b finished, then another block of a with more output
        l.refresh();
        assert_eq!(l.msgs.len(), 2);
        assert_eq!(l.msgs["a"].v[1], 9, "a later block of a message can only raise its counts");
        assert_eq!(l.msgs["b"].v[1], 7);
        // a shrunk file is read again from the start; the ids dedupe
        std::fs::write(&f, format!("{a}\n")).unwrap();
        l.refresh();
        assert_eq!(l.msgs.len(), 2);
    }

    #[test]
    fn a_local_agents_tokens_are_counted_at_no_plan_share() {
        let d = crate::core::testutil::scratch("plan-ledger-local");
        let home = crate::agents::provider::local_home(&d);
        let s = crate::agents::local_agent::Session::create(&home, "notes", &d).unwrap();
        s.assistant("lfm", vec![], &serde_json::json!({"prompt_tokens": 100, "completion_tokens": 7})).unwrap();
        let mut l = Ledger::new(d.join("l.json"), vec![home.join("projects")], d.join("none.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        l.refresh();
        let m = l.msgs.values().next().expect("the local message is counted");
        assert_eq!((m.model.as_str(), m.v[0], m.v[1], m.sid.as_str()), ("local/lfm", 100, 7, s.sid.as_str()));
        assert_eq!(super::super::breakdown::usage_weight(m), (0.0, true), "no plan share, and not an unknown model");
    }

    #[test]
    fn a_malformed_line_is_counted_and_the_rest_is_read() {
        let d = crate::core::testutil::scratch("plan-ledger-bad");
        let root = d.join("projects");
        std::fs::create_dir_all(root.join("p")).unwrap();
        let ok = r#"{"type":"assistant","sessionId":"s","timestamp":"2025-12-06T05:00:00Z","message":{"id":"a","model":"m","usage":{"input_tokens":1}}}"#;
        std::fs::write(root.join("p/s.jsonl"), format!("{{\"usage\": \"assistant\" broken\n{ok}\n")).unwrap();
        let before = fallback::count();
        let mut l = Ledger::new(d.join("l.json"), vec![root], d.join("none.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        l.refresh();
        assert_eq!(l.msgs.len(), 1);
        assert!(fallback::count() > before, "the broken line is reported");
    }

    #[test]
    fn a_damaged_ledger_file_is_reported_and_starts_empty() {
        let d = crate::core::testutil::scratch("plan-ledger-damaged");
        std::fs::write(d.join("l.json"), "{\"v\": 2}").unwrap();
        let before = fallback::count();
        let l = Ledger::new(d.join("l.json"), vec![], d.join("none.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        assert!(l.msgs.is_empty());
        assert!(fallback::count() > before);
    }

    #[test]
    fn background_calls_are_written_as_transcript_lines_and_read_back() {
        let d = crate::core::testutil::scratch("plan-ledger-bg");
        let p = d.join("bg.jsonl");
        let reply = json!({"modelUsage": {"claude-haiku-5-5": {"inputTokens": 11, "outputTokens": 12, "cacheCreationInputTokens": 13, "cacheReadInputTokens": 14}, "other": "skipped"}});
        note_bg_usage(&reply, &p, NOW, || "abc".into()).unwrap();
        note_bg_usage(&json!({"result": "x"}), &p, NOW, || "never".into()).unwrap();
        // the shape of Python's own line (compat/plan/reference/transcripts/bg.jsonl, written by job.note_bg_usage's format)
        let want: Value = serde_json::from_str(std::fs::read_to_string(reference_dir().join("transcripts/bg.jsonl")).unwrap().trim()).unwrap();
        let got: Value = serde_json::from_str(std::fs::read_to_string(&p).unwrap().trim()).unwrap();
        assert_eq!(got["type"], want["type"]);
        assert_eq!(got["sessionId"], want["sessionId"]);
        assert_eq!(got["timestamp"], "2025-12-06T05:46:40.000Z");
        assert_eq!(got["message"]["id"], "bg-abc");
        assert_eq!(got["message"]["usage"], json!({"input_tokens": 11, "output_tokens": 12, "cache_creation_input_tokens": 13, "cache_read_input_tokens": 14}));
        let mut l = Ledger::new(d.join("l.json"), vec![], p.clone(), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        l.refresh();
        assert_eq!(l.msgs["bg-abc"].v, [11, 12, 13, 0, 14]);
        // a file over the limit is cut back to the last eight days
        let old = json!({"type": "assistant", "sessionId": BG_SID, "timestamp": "2025-11-01T00:00:00.000Z", "message": {"id": "bg-old", "model": "m", "usage": {}}}).to_string();
        let big = format!("{old}\n").repeat(BG_USAGE_MAX as usize / old.len() + 2);
        std::fs::write(&p, big).unwrap();
        note_bg_usage(&reply, &p, NOW, || "new".into()).unwrap();
        let left = std::fs::read_to_string(&p).unwrap();
        assert_eq!(left.lines().count(), 1);
        assert!(left.contains("bg-new"));
    }

    #[test]
    fn a_transcript_that_cannot_be_opened_is_listed_with_its_cause_and_the_rest_is_counted() {
        // stage 5 merge review 2: the totals left the session out and said ready, with the cause on stderr only
        use std::os::unix::fs::PermissionsExt;
        let d = crate::core::testutil::scratch("plan-ledger-skipped");
        let proj = d.join("claude/p");
        std::fs::create_dir_all(&proj).unwrap();
        let line = |sid: &str, id: &str| format!("{}\n", json!({"type": "assistant", "sessionId": sid, "timestamp": jiff::Timestamp::from_second(NOW as i64 - 1000).unwrap().to_string(), "message": {"id": id, "model": "claude-opus-5-5", "usage": {"input_tokens": 5}}}));
        std::fs::write(proj.join("s1.jsonl"), line("s1", "m1")).unwrap();
        std::fs::write(proj.join("s2.jsonl"), line("s2", "m2")).unwrap();
        std::fs::set_permissions(proj.join("s2.jsonl"), std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(proj.join("s2.jsonl")).is_ok() {
            return; // this process may read any file (root): nothing to show
        }
        let mut l = Ledger::new(d.join("ledger.json"), vec![d.join("claude")], d.join("bg.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        l.refresh();
        std::fs::set_permissions(proj.join("s2.jsonl"), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(l.msgs.len(), 1);
        assert_eq!(l.skipped.len(), 1, "{:?}", l.skipped);
        assert!(l.skipped[0].0.ends_with("s2.jsonl") && l.skipped[0].1.contains("Permission denied"), "{:?}", l.skipped);
        l.refresh();
        assert!(l.skipped.is_empty() && l.msgs.len() == 2, "the file reads once it can be opened: {:?}", l.skipped);
    }

    #[test]
    fn a_project_folder_that_cannot_be_listed_and_a_damaged_line_are_listed_with_their_causes() {
        // stage 6 fix 4: the folder and the line were left out of `skipped`, with a stderr line only
        use std::os::unix::fs::PermissionsExt;
        let d = crate::core::testutil::scratch("plan-ledger-folder-line");
        let (proj, locked) = (d.join("claude/p"), d.join("claude/z"));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&locked).unwrap();
        let line = |id: &str| format!("{}\n", json!({"type": "assistant", "sessionId": "s1", "timestamp": jiff::Timestamp::from_second(NOW as i64 - 1000).unwrap().to_string(), "message": {"id": id, "model": "claude-opus-5-5", "usage": {"input_tokens": 5}}}));
        let bad = r#"{"type": "assistant", "sessionId": "s1", "message": {"id": "m9", "usage": {"input_tok"#;
        std::fs::write(proj.join("s1.jsonl"), format!("{}{bad}\n{}", line("m1"), line("m2"))).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return; // this process may list any folder (root): nothing to show
        }
        let mut l = Ledger::new(d.join("ledger.json"), vec![d.join("claude")], d.join("bg.jsonl"), Arc::new(|| NOW), jiff::tz::TimeZone::UTC, projects());
        l.refresh();
        assert_eq!(l.msgs.len(), 2, "the good lines count");
        let of = |p: &std::path::Path| l.skipped.iter().find(|s| s.0 == p.display().to_string()).map(|s| s.1.clone());
        assert!(of(&locked).is_some_and(|c| c.contains("Permission denied")), "{:?}", l.skipped);
        assert!(of(&proj.join("s1.jsonl")).is_some_and(|c| c.contains("1 line(s)")), "{:?}", l.skipped);
        l.refresh();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(l.skipped.len(), 2, "both stay listed while they stay damaged: {:?}", l.skipped);
    }
}
