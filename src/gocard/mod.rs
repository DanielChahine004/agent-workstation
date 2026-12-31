//! The Go card: an agent proposes a Claude session (`job session propose`) and the dashboard starts it on the PC (the user, 25 Dec
//! 2026); with the config key `session_needs_go`, or when it could not start by itself, the user taps Go on the Map
//! (job.py `sg_*`, `tests/test_session_go.py`, and `plan/specs/stage4_go_card_notes.md`). Only the dashboard server starts a record:
//! no command-line command does. Every rule is checked when the record is proposed and again at launch (the state file is not trusted).
//!
//! Nothing here starts a process by itself in a test: the launcher, the watcher and the clock are passed in.

pub mod cli;
pub mod launch;
pub mod sha256;

use crate::core::state::{write_atomic, FileLock, Mode, State};
use crate::web::pagetoken::PageTokens;
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

pub const PLACES: [&str; 2] = ["wsl", "windows"];
pub const MODELS: [&str; 4] = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2"];
/// Never `bypassPermissions` or `dontAsk`.
pub const MODES: [&str; 4] = ["auto", "default", "acceptEdits", "plan"];
pub const TITLE_MAX: usize = 80;
pub const PROMPT_MAX: usize = 20000;
/// Characters cmd.exe and the program-argument quoting read.
const BAD_TITLE: &str = "\"&|<>^%!`\\";
pub const EXPIRE_S: f64 = 24.0 * 3600.0;
pub const STARTING_MAX_S: f64 = 300.0;
pub const BLANK_MODE: &str = "auto";
/// A proposal older than this when the server first sees it waits for Go.
pub const AUTO_MAX_AGE_S: f64 = 600.0;
/// The window of the `session_auto_per_hour` bound.
pub const AUTO_RATE_WINDOW_S: f64 = 3600.0;
/// Set in the environment of a session that started by itself: what it proposes waits for Go (depth 1).
pub const AUTO_ENV: &str = "JOB_AUTO_SESSION";

#[derive(Debug, Clone, PartialEq)]
pub struct SgError {
    pub code: u16,
    pub msg: String,
}

impl std::fmt::Display for SgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

pub fn err<T>(code: u16, msg: impl Into<String>) -> Result<T, SgError> {
    Err(SgError { code, msg: msg.into() })
}

fn bad_text() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    // bidi controls and control characters except newline and tab
    R.get_or_init(|| Regex::new("[\u{202a}-\u{202e}\u{2066}-\u{2069}\x00-\x08\x0b-\x1f\x7f]").expect("fixed pattern"))
}

/// `[0-9a-f]{8}`, whole text.
fn id_ok(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The files and folders the Go card reads and writes: the state folder, the Claude binary folder, and the Windows side.
pub struct GoPaths {
    pub state: State,
    /// Where the newest Claude binary lives (`<claude home>/remote/ccd-cli`).
    pub cli_dir: std::path::PathBuf,
    /// `<claude home>/projects` of the WSL side, where a started session's transcript appears.
    pub wsl_projects: std::path::PathBuf,
    pub win: Option<WinSide>,
    /// The first project root: the folder a blank session starts in.
    pub new_dir: String,
}

/// What a Windows start needs, all derived from the configured Windows Claude home (`/mnt/<drive>/Users/<user>/.claude`).
pub struct WinSide {
    /// `<drive>/Windows/System32/cmd.exe`, by full path: the dashboard runs as a systemd service, whose PATH has no Windows folders.
    pub cmd: std::path::PathBuf,
    /// `<claude home>/projects` seen from WSL.
    pub projects: std::path::PathBuf,
    /// `%LOCALAPPDATA%\Temp\jobs-go` seen from WSL.
    pub temp: std::path::PathBuf,
    /// The same folder in Windows form (`C:\Users\...`).
    pub temp_win: String,
}

impl WinSide {
    /// From a Windows Claude home such as `/mnt/c/Users/<user>/.claude`.
    pub fn from_claude_home(home: &Path) -> Result<WinSide, SgError> {
        let parts: Vec<String> = home.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        // ["/", "mnt", "c", "Users", "<user>", ".claude"]
        if parts.len() < 6 || parts[1] != "mnt" || parts[2].len() != 1 || parts[3] != "Users" {
            return err(500, format!("the Windows Claude folder {} is not of the form /mnt/<drive>/Users/<user>/...", home.display()));
        }
        let (drive, user) = (&parts[2], &parts[4]);
        let user_dir = Path::new("/mnt").join(drive).join("Users").join(user);
        Ok(WinSide {
            cmd: Path::new("/mnt").join(drive).join("Windows/System32/cmd.exe"),
            projects: home.join("projects"),
            temp: user_dir.join("AppData/Local/Temp/jobs-go"),
            temp_win: format!("{}:\\Users\\{user}\\AppData\\Local\\Temp\\jobs-go", drive.to_uppercase()),
        })
    }
}

/// `C:\a\b` -> `/mnt/c/a/b`.
pub fn win_to_wsl(d: &str) -> Result<String, SgError> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(r"^([A-Za-z]):(?:[\\/](.*))?$").expect("fixed pattern"));
    match r.captures(d) {
        Some(c) => Ok(format!("/mnt/{}/{}", c[1].to_lowercase(), c.get(2).map_or("", |m| m.as_str()).replace('\\', "/"))), // fallback: a path with nothing after the drive has an empty tail
        None => err(400, format!("a Windows dir must be a C:\\... path, not {}", py_repr(d))),
    }
}

/// Python's `repr` of a text (single quotes unless the text holds one and no double quote).
pub fn py_repr(s: &str) -> String {
    crate::cli::ctx::py_repr(s)
}

fn dir_exists(place: &str, d: &str) -> Result<bool, SgError> {
    Ok(Path::new(&if place == "windows" { win_to_wsl(d)? } else { d.to_string() }).is_dir())
}

fn check(place: Option<&str>, d: Option<&str>, model: Option<&str>, mode: Option<&str>) -> Result<(), SgError> {
    let shown = |v: Option<&str>| v.map_or("None".to_string(), py_repr); // fallback: a missing value shows as None in the message
    let place = match place.filter(|p| PLACES.contains(p)) {
        Some(p) => p,
        None => return err(400, format!("place must be one of {}, not {}", PLACES.join(", "), shown(place))),
    };
    let d = match d {
        Some(d) if !d.is_empty() && !d.chars().any(|c| (BAD_TITLE.contains(c) && c != '\\') || (c as u32) < 32) => d,
        _ => return err(400, format!("dir is empty or has a character not allowed in a launch line: {}", shown(d))),
    };
    if place == "wsl" && !d.starts_with('/') {
        return err(400, format!("a WSL dir must be an absolute path, not {}", py_repr(d)));
    }
    if place == "windows" && d.ends_with(['\\', '/']) && d.chars().count() > 3 {
        return err(400, format!("a Windows dir must not end with a separator: {}", py_repr(d)));
    }
    if !dir_exists(place, d)? {
        let looked = if place == "windows" { format!(" (looked at {})", win_to_wsl(d)?) } else { String::new() };
        return err(400, format!("dir {d} does not exist{looked}"));
    }
    if !model.is_some_and(|m| MODELS.contains(&m)) {
        return err(400, format!("model must be one of {}, not {}", MODELS.join(", "), shown(model)));
    }
    if !mode.is_some_and(|m| MODES.contains(&m)) {
        return err(400, format!("mode must be one of {}, not {}", MODES.join(", "), shown(mode)));
    }
    Ok(())
}

fn new_id() -> String {
    let mut b = [0u8; 4];
    crate::core::random::fill(&mut b).expect("the system gives random bytes");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[allow(clippy::too_many_arguments)]
fn new_record(title: &str, place: &str, d: &str, model: &str, mode: &str, why: &str, by: &str, prompt: &str, status: &str, now: f64) -> Value {
    json!({"id": new_id(), "title": title, "place": place, "dir": d, "model": model, "mode": mode, "why": why, "by": by,
           "prompt": prompt, "created": now, "status": status, "link": "", "note": "", "error": ""})
}

fn s_of<'a>(r: &'a Value, k: &str) -> Option<&'a str> {
    r.get(k).and_then(Value::as_str)
}

/// Every rule on one record's fields: at propose time and again at launch.
pub fn validate(rec: &Value, blank: bool) -> Result<(), SgError> {
    match s_of(rec, "id") {
        Some(id) if id_ok(id) => {}
        other => return err(400, format!("id must be 8 hex digits, not {}", other.map_or_else(|| rec.get("id").map_or("None".to_string(), Value::to_string), py_repr))), // fallback: a missing id shows as None in the message
    }
    let t = s_of(rec, "title");
    match t {
        Some(t) if !t.trim().is_empty() && t.chars().count() <= TITLE_MAX && !t.chars().any(|c| BAD_TITLE.contains(c)) && !bad_text().is_match(t) && !t.contains('\n') && !t.contains('\t') => {}
        _ => return err(400, format!("title must be 1 to {TITLE_MAX} characters without any of {}, bidi or control characters", sorted_bad_title())),
    }
    if t.is_some_and(|t| t.starts_with('-')) {
        return err(400, "title must not start with '-': Claude would read it as an option");
    }
    check(s_of(rec, "place"), s_of(rec, "dir"), s_of(rec, "model"), s_of(rec, "mode"))?;
    for k in ["why", "by"] {
        match s_of(rec, k) {
            Some(x) if !bad_text().is_match(x) => {}
            _ => return err(400, format!("{k} must be text without bidi or control characters")),
        }
    }
    let Some(pr) = s_of(rec, "prompt") else {
        return err(400, format!("prompt must be {} to {PROMPT_MAX} characters, not {}", if blank { 0 } else { 1 }, rec.get("prompt").map_or("None".to_string(), Value::to_string))); // fallback: a missing prompt shows as None in the message
    };
    let n = pr.chars().count();
    if !((if blank { 0 } else { 1 })..=PROMPT_MAX).contains(&n) {
        return err(400, format!("prompt must be {} to {PROMPT_MAX} characters, not {n}", if blank { 0 } else { 1 }));
    }
    if bad_text().is_match(pr) {
        return err(400, "prompt has a bidi control or a control character other than newline and tab");
    }
    if pr.trim_start().starts_with('-') {
        return err(400, "prompt must not start with '-': Claude would read it as an option");
    }
    Ok(())
}

fn sorted_bad_title() -> String {
    let mut c: Vec<char> = BAD_TITLE.chars().collect();
    c.sort_unstable();
    c.into_iter().collect()
}

/// sha256 of the fields the card shows; the page sends it with Go so the server starts what the user saw.
pub fn shown_hash(rec: &Value) -> Result<String, SgError> {
    let mut parts = vec![];
    for k in ["title", "place", "dir", "model", "mode", "prompt"] {
        match rec.get(k) {
            Some(v) => parts.push(v.as_str().map_or_else(|| v.to_string(), String::from)), // fallback: a value that is not text shows in its JSON form
            None => return err(409, format!("{} lacks the field {}", s_of(rec, "id").unwrap_or("?"), py_repr(k))), // fallback: a record with no id is named `?` in the refusal
        }
    }
    Ok(sha256::hex(parts.join("\0").as_bytes()))
}

/// The store of records: `session_go.json` (a list) under `session_go.lock`.
pub struct Store<'a> {
    pub paths: &'a GoPaths,
}

impl Store<'_> {
    pub(crate) fn file(&self) -> std::path::PathBuf {
        self.paths.state.dir().join("session_go.json")
    }

    fn lock(&self) -> Result<FileLock, SgError> {
        FileLock::acquire(&self.paths.state.dir().join("session_go.lock")).map_err(|e| SgError { code: 500, msg: e.to_string() })
    }

    pub(crate) fn load(&self) -> Result<Vec<Value>, SgError> {
        let p = self.file();
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return err(500, format!("cannot read {}: {e}", p.display())),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(a)) => Ok(a),
            Ok(_) => err(500, format!("{} does not hold a list", p.display())),
            Err(e) => err(500, format!("{} is not valid JSON: {e}", p.display())),
        }
    }

    fn save(&self, recs: &[Value]) -> Result<(), SgError> {
        let text = serde_json::to_string_pretty(&Value::Array(recs.to_vec())).expect("JSON serialises");
        write_atomic(&self.file(), text.as_bytes(), Mode::Secret).map_err(|e| SgError { code: 500, msg: e.to_string() })
    }

    /// Store one ready record; the error names the first check that failed.
    #[allow(clippy::too_many_arguments)]
    pub fn propose(&self, title: &str, place: &str, d: &str, model: &str, mode: &str, why: &str, by: &str, prompt: &str, now: f64) -> Result<Value, SgError> {
        let rec = new_record(title, place, d, model, mode, why, by, prompt, "ready", now);
        validate(&rec, false)?;
        let _l = self.lock()?;
        let mut recs = self.load()?;
        recs.push(rec.clone());
        self.save(&recs)?;
        Ok(rec)
    }

    /// Fail records stuck in `starting`; drop the ones that ended more than 24 h ago. `(records, changed)`.
    pub(crate) fn sweep(recs: Vec<Value>, now: f64) -> (Vec<Value>, bool) {
        let mut changed = false;
        let mut recs = recs;
        for r in recs.iter_mut() {
            let since = r.get("claimed_t").or_else(|| r.get("created")).and_then(Value::as_f64).unwrap_or(0.0); // fallback: Python does the same: a record with no time counts as the epoch
            if s_of(r, "status") == Some("starting") && now - since > STARTING_MAX_S {
                let o = r.as_object_mut().expect("a record is an object");
                o.insert("status".into(), json!("failed"));
                o.insert("done_t".into(), json!(now));
                o.insert("error".into(), json!("stuck in starting for over 5 min: the dashboard stopped during the start"));
                changed = true;
            }
        }
        let n = recs.len();
        recs.retain(|r| {
            let ended = matches!(s_of(r, "status"), Some("started" | "failed" | "dismissed" | "needs_desk"));
            let t = r.get("done_t").or_else(|| r.get("started_t")).and_then(Value::as_f64).unwrap_or(now); // fallback: Python does the same: an ended record with no end time is not yet old
            !(ended && now - t > EXPIRE_S)
        });
        let dropped = recs.len() != n;
        (recs, changed || dropped)
    }

    pub fn records(&self, now: f64) -> Result<Vec<Value>, SgError> {
        if crate::core::state::is_shadow() {
            // the preview changes nothing: the expired records are left out of the answer and stay in the file
            return Ok(Self::sweep(self.load()?, now).0);
        }
        let _l = self.lock()?;
        let (recs, changed) = Self::sweep(self.load()?, now);
        if changed {
            self.save(&recs)?;
        }
        Ok(recs)
    }

    pub fn update(&self, rid: &str, fields: &[(&str, Value)]) -> Result<Value, SgError> {
        let _l = self.lock()?;
        let mut recs = self.load()?;
        for r in recs.iter_mut() {
            if s_of(r, "id") == Some(rid) {
                let o = r.as_object_mut().expect("a record is an object");
                for (k, v) in fields {
                    o.insert((*k).into(), v.clone());
                }
                let out = r.clone();
                self.save(&recs)?;
                return Ok(out);
            }
        }
        err(404, format!("no session record {rid}"))
    }

    pub fn dismiss(&self, rid: &str, now: f64) -> Result<Value, SgError> {
        let _l = self.lock()?;
        let mut recs = self.load()?;
        let Some(r) = recs.iter_mut().find(|x| s_of(x, "id") == Some(rid)) else { return err(404, format!("no session record {rid}")) };
        let status = s_of(r, "status").unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
        if !["ready", "failed", "needs_desk"].contains(&status.as_str()) {
            return err(409, format!("{rid} is {status}; only a ready, failed or needs_desk record is dismissed"));
        }
        let o = r.as_object_mut().expect("a record is an object");
        o.insert("status".into(), json!("dismissed"));
        o.insert("done_t".into(), json!(now));
        let out = r.clone();
        self.save(&recs)?;
        Ok(out)
    }

    /// The user's Go: claim a ready record and read it in one lock (so a second tap is refused), refuse it when the card the user saw
    /// (`shown`) differs from the stored record, start it, record the result.
    pub fn go(&self, rid: &str, shown: &str, run: &Hooks, now: &dyn Fn() -> f64) -> Result<Value, SgError> {
        let rec = {
            let _l = self.lock()?;
            let mut recs = self.load()?;
            let Some(r) = recs.iter_mut().find(|x| s_of(x, "id") == Some(rid)) else { return err(404, format!("no session record {rid}")) };
            let status = s_of(r, "status").unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
            if status != "ready" {
                return err(409, format!("{rid} is {status}, not ready"));
            }
            if shown_hash(r)? != shown {
                return err(409, format!("{rid} changed after the card was shown; reload and read it again"));
            }
            let o = r.as_object_mut().expect("a record is an object");
            o.insert("status".into(), json!("starting"));
            o.insert("claimed_t".into(), json!(now()));
            let rec = r.clone();
            self.save(&recs)?;
            rec
        };
        self.run_launch(&rec, run, now)
    }

    /// A blank session: the same launch without a prompt.
    pub fn new_session(&self, place: &str, d: &str, model: &str, run: &Hooks, now: &dyn Fn() -> f64) -> Result<Value, SgError> {
        check(Some(place), Some(d), Some(model), Some(BLANK_MODE))?;
        let mut rec = new_record("New session", place, d, model, BLANK_MODE, "", "dashboard", "", "starting", now());
        rec["claimed_t"] = json!(now());
        rec["blank"] = json!(true);
        validate(&rec, true)?;
        {
            let _l = self.lock()?;
            let mut recs = self.load()?;
            recs.push(rec.clone());
            self.save(&recs)?;
        }
        self.run_launch(&rec, run, now)
    }

    /// Starts every ready record marked `auto`, one at a time, within the bounds: at most `per_hour` in an hour, none proposed
    /// over [`AUTO_MAX_AGE_S`] before, none asked for by a session that itself started by itself. One over a bound, or that does
    /// not start, is left `ready` without the mark, with the reason on the card (`why`), so the user's Go can start it. True when
    /// any record changed.
    pub fn start_auto(&self, per_hour: u32, run: &Hooks, now: &dyn Fn() -> f64) -> Result<bool, SgError> {
        let mut any = false;
        loop {
            let rec = {
                let _l = self.lock()?;
                let mut recs = self.load()?;
                let t = now();
                let started = recs.iter().filter(|r| r.get("auto_t").and_then(Value::as_f64).is_some_and(|a| t - a < AUTO_RATE_WINDOW_S)).count();
                let Some(r) = recs.iter_mut().find(|r| s_of(r, "status") == Some("ready") && r.get("auto") == Some(&Value::Bool(true))) else { return Ok(any) };
                any = true;
                let bound = if r.get("from_auto") == Some(&Value::Bool(true)) {
                    Some("the session that asked had itself started by itself (depth 1)".to_string())
                } else if r.get("created").and_then(Value::as_f64).is_none_or(|c| t - c > AUTO_MAX_AGE_S) {
                    Some(format!("proposed over {} minutes before the dashboard saw it", AUTO_MAX_AGE_S / 60.0))
                } else if started >= per_hour as usize {
                    Some(format!("{started} sessions already started by themselves in the last hour (session_auto_per_hour = {per_hour})"))
                } else {
                    None
                };
                if let Some(bound) = bound {
                    to_go_card(r, &bound);
                    self.save(&recs)?;
                    continue;
                }
                let o = r.as_object_mut().expect("a record is an object");
                o.remove("auto");
                o.insert("auto_started".into(), json!(true));
                o.insert("auto_t".into(), json!(t));
                o.insert("status".into(), json!("starting"));
                o.insert("claimed_t".into(), json!(t));
                let rec = r.clone();
                self.save(&recs)?;
                rec
            };
            let out = self.run_launch(&rec, run, now)?;
            if s_of(&out, "status") == Some("failed") {
                let _l = self.lock()?;
                let mut recs = self.load()?;
                for r in recs.iter_mut().filter(|r| s_of(r, "id") == s_of(&out, "id")) {
                    let error = s_of(r, "error").unwrap_or("no reason recorded").to_string(); // fallback: a failed record always holds its error
                    to_go_card(r, &error);
                }
                self.save(&recs)?;
            }
        }
    }

    /// Launch the record claimed under the lock; the launcher re-checks it. Records the result.
    fn run_launch(&self, rec: &Value, run: &Hooks, now: &dyn Fn() -> f64) -> Result<Value, SgError> {
        let rid = s_of(rec, "id").unwrap_or("").to_string(); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
        let blank = super::agents::text::truthy(rec.get("blank"));
        let outcome = validate(rec, blank).and_then(|()| (run.launch)(rec));
        match outcome {
            Err(e) => {
                eprintln!("session go {rid}: start failed: {e}");
                self.update(&rid, &[("status", json!("failed")), ("done_t", json!(now())), ("error", json!(e.msg))])
            }
            Ok(extra) => {
                let mut fields: Vec<(&str, Value)> = vec![("status", json!("started")), ("started_t", json!(now()))];
                let extra_pairs: Vec<(String, Value)> = extra.as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default(); // fallback: a launcher that reports nothing adds no fields, as Python
                for (k, v) in &extra_pairs {
                    fields.push((k.as_str(), v.clone()));
                }
                let out = self.update(&rid, &fields)?;
                (run.watch)(&out);
                Ok(out)
            }
        }
    }
}

/// Leaves a record to the user's Go, saying on the card why it did not start by itself.
fn to_go_card(r: &mut Value, reason: &str) {
    let why = format!("did not start by itself: {} | {}", bad_text().replace_all(reason, " "), s_of(r, "why").unwrap_or("")); // fallback: a record with no reason adds none
    let o = r.as_object_mut().expect("a record is an object");
    o.remove("auto");
    o.remove("auto_started");
    o.remove("done_t");
    o.insert("status".into(), json!("ready"));
    o.insert("why".into(), json!(why));
}

/// What starts a session and what watches it after: replaced by recorders in tests.
pub type LaunchFn = Box<dyn Fn(&Value) -> Result<Value, SgError> + Send + Sync>;

pub struct Hooks {
    pub launch: LaunchFn,
    pub watch: Box<dyn Fn(&Value) + Send + Sync>,
}

/// `(code, text)` refusing a Go or New that did not come from the dashboard page, else None: same-origin fetch plus a one-use page token.
pub fn guard(site: Option<&str>, token: Option<&str>, tokens: &PageTokens, now: f64) -> Option<(u16, String)> {
    let same_origin = site.is_some_and(|s| s.trim().eq_ignore_ascii_case("same-origin"));
    if !same_origin || tokens.take(token, now).is_none() {
        return Some((403, "Only the dashboard page can start a session. Reload the page and try again.".into()));
    }
    None
}

/// `POST /api/session/{go,new,dismiss}`: `(http code, text)`. Go and New need the page's same-origin request and token.
#[allow(clippy::too_many_arguments)]
pub fn route(path: &str, p: &serde_json::Map<String, Value>, site: Option<&str>, token: Option<&str>, tokens: &PageTokens, store: &Store, run: &Hooks, now: &dyn Fn() -> f64) -> (u16, String) {
    let go = || -> Result<Value, SgError> {
        match path {
            "/api/session/new" => {
                let t = |k: &str| p.get(k).and_then(Value::as_str);
                let (Some(place), Some(d), Some(model)) = (t("place"), t("dir"), t("model")) else { return err(400, "place, dir and model must be text") };
                store.new_session(place, d, model, run, now)
            }
            "/api/session/go" => {
                let (Some(id), Some(shown)) = (p.get("id").and_then(Value::as_str), p.get("shown").and_then(Value::as_str)) else { return err(400, "id and shown must be text") };
                store.go(id, shown, run, now)
            }
            "/api/session/dismiss" => match p.get("id").and_then(Value::as_str) {
                Some(id) => store.dismiss(id, now()),
                None => err(400, "id must be text"),
            },
            _ => err(404, "no such route"),
        }
    };
    if path == "/api/session/go" || path == "/api/session/new" {
        if let Some(bad) = guard(site, token, tokens, now()) {
            return bad;
        }
    }
    match go() {
        Ok(v) => (200, v.to_string()),
        Err(e) => (e.code, e.msg),
    }
}

pub fn blank_check(place: &str, d: &str, model: &str) -> Result<(), SgError> {
    check(Some(place), Some(d), Some(model), Some(BLANK_MODE))
}

#[cfg(test)]
mod tests {
//! Port of `tests/test_session_go.py` of the Python workstation (main 366f830). No test starts a real session: tmux, cmd.exe and the
//! Claude binary are replaced by recorders; the state folder is a scratch folder.

use super::launch::*;
use super::*;
use crate::core::testutil::scratch;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Python's `sg_newest_binary` on a folder that does not exist: `no Claude binary: cannot read DIR (No such file or directory)`
/// (job.py 5223754: the text is `e.strerror`, without Rust's ` (os error 2)` suffix; the HTTP golden `244_session_go_list` has it).
#[test]
fn a_missing_cli_folder_reads_as_pythons_strerror() {
    let e = newest_binary(Path::new("/no/such/made-up/cli-dir")).unwrap_err();
    assert_eq!((e.code, e.msg.as_str()), (500, "no Claude binary: cannot read /no/such/made-up/cli-dir (No such file or directory)"));
}

const HOSTILE: &str = "'; rm -rf ~ #\n$(x) `y` \"q\" \\ done";

struct Fx {
    paths: GoPaths,
}

fn fx(name: &str) -> Fx {
    let d = scratch(&format!("go-{name}"));
    std::fs::create_dir_all(d.join("state")).unwrap();
    let paths = GoPaths {
        state: State::new(d.join("state")),
        cli_dir: d.join("cli"),
        wsl_projects: d.join("proj"),
        win: Some(WinSide { cmd: "/mnt/c/Windows/System32/cmd.exe".into(), projects: d.join("winproj"), temp: d.join("wintemp"), temp_win: "C:\\T\\jobs-go".into() }),
        new_dir: "/tmp".into(),
    };
    Fx { paths }
}

impl Fx {
    fn store(&self) -> Store<'_> {
        Store { paths: &self.paths }
    }

    fn propose(&self, f: impl FnOnce(&mut Args)) -> Result<Value, SgError> {
        let mut a = Args::default();
        f(&mut a);
        self.store().propose(&a.title, &a.place, &a.dir, &a.model, &a.mode, &a.why, &a.by, &a.prompt, crate::core::when::now())
    }

    fn ok(&self) -> Value {
        self.propose(|_| {}).unwrap()
    }

    fn raw(&self) -> Vec<Value> {
        match std::fs::read_to_string(self.paths.state.dir().join("session_go.json")) {
            Ok(t) => serde_json::from_str(&t).unwrap(),
            Err(_) => vec![],
        }
    }

    fn put(&self, recs: &[Value]) {
        std::fs::write(self.paths.state.dir().join("session_go.json"), serde_json::to_string(recs).unwrap()).unwrap();
    }
}

struct Args {
    title: String,
    place: String,
    dir: String,
    model: String,
    mode: String,
    why: String,
    by: String,
    prompt: String,
}

impl Default for Args {
    fn default() -> Self {
        Args { title: "PR manager".into(), place: "wsl".into(), dir: "/tmp".into(), model: "claude-opus-5-5".into(), mode: "auto".into(), why: "replaces the old one".into(), by: "Coordinator".into(), prompt: "Do the thing.".into() }
    }
}

fn windows_exists() -> bool {
    Path::new("/mnt/c/Windows").is_dir()
}

fn hooks(launched: Arc<Mutex<Vec<Value>>>, watched: Arc<Mutex<Vec<Value>>>) -> Hooks {
    Hooks {
        launch: Box::new(move |r| {
            launched.lock().unwrap().push(r.clone());
            Ok(json!({}))
        }),
        watch: Box::new(move |r| watched.lock().unwrap().push(r.clone())),
    }
}

fn quiet() -> Hooks {
    hooks(Arc::default(), Arc::default())
}

fn clock() -> f64 {
    crate::core::when::now()
}

// ---- propose

#[test]
fn writes_one_ready_record_with_a_copy_of_the_prompt() {
    let f = fx("propose");
    let r = f.ok();
    assert_eq!(r["status"], "ready");
    for (k, v) in [("title", "PR manager"), ("place", "wsl"), ("dir", "/tmp"), ("model", "claude-opus-5-5"), ("mode", "auto"), ("prompt", "Do the thing."), ("why", "replaces the old one"), ("by", "Coordinator")] {
        assert_eq!(r[k], v, "{k}");
    }
    assert_eq!(f.raw(), vec![r.clone()]);
    assert!((r["created"].as_f64().unwrap() - clock()).abs() < 5.0);
    assert!(id_ok(r["id"].as_str().unwrap()));
}

#[test]
fn refusals_name_the_cause_and_store_nothing() {
    let f = fx("refuse");
    type Edit = Box<dyn Fn(&mut Args)>;
    let cases: Vec<(&str, Edit)> = vec![
        ("place", Box::new(|a| a.place = "mac".into())),
        ("does not exist", Box::new(|a| a.dir = "/no/such/dir".into())),
        ("model", Box::new(|a| a.model = "gpt-5".into())),
        ("mode", Box::new(|a| a.mode = "bypassPermissions".into())),
        ("mode", Box::new(|a| a.mode = "dontAsk".into())),
        ("prompt", Box::new(|a| a.prompt = String::new())),
        ("prompt", Box::new(|a| a.prompt = "x".repeat(20001))),
        ("title", Box::new(|a| a.title = "t".repeat(81))),
        ("title", Box::new(|a| a.title = String::new())),
        ("title", Box::new(|a| a.title = "a & calc".into())), // cmd.exe would run the rest
        ("prompt", Box::new(|a| a.prompt = "--dangerously-skip-permissions".into())), // would be read as a flag
    ];
    for (word, edit) in cases {
        let e = f.propose(|a| edit(a)).unwrap_err();
        assert!(e.msg.contains(word), "{word}: {e}");
        assert_eq!(e.code, 400);
    }
    assert!(!f.paths.state.dir().join("session_go.json").exists(), "a refused proposal was stored");
}

#[test]
fn limits_are_inclusive() {
    let f = fx("limits");
    f.propose(|a| {
        a.prompt = "x".repeat(20000);
        a.title = "t".repeat(80);
    })
    .unwrap();
    assert_eq!(f.store().records(clock()).unwrap().len(), 1);
}

#[test]
fn every_allowed_model_and_mode() {
    let f = fx("allowed");
    for m in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2"] {
        f.propose(|a| a.model = m.into()).unwrap();
    }
    for m in ["auto", "default", "acceptEdits", "plan"] {
        f.propose(|a| a.mode = m.into()).unwrap();
    }
    assert_eq!(f.store().records(clock()).unwrap().len(), 8);
}

#[test]
fn windows_dir_is_checked_through_mnt() {
    assert_eq!(win_to_wsl("C:\\Users\\someone\\Code").unwrap(), "/mnt/c/Users/someone/Code");
    assert_eq!(win_to_wsl("D:/x/y").unwrap(), "/mnt/d/x/y");
    let f = fx("windir");
    assert!(f.propose(|a| {
        a.place = "windows".into();
        a.dir = "C:\\no\\such\\folder".into()
    })
    .unwrap_err()
    .msg
    .contains("does not exist"));
    assert!(f.propose(|a| {
        a.place = "windows".into();
        a.dir = "/tmp".into()
    })
    .unwrap_err()
    .msg
    .contains("C:"));
    if windows_exists() {
        f.propose(|a| {
            a.place = "windows".into();
            a.dir = "C:\\Windows".into()
        })
        .unwrap(); // exists on every Windows PC
        assert!(f.propose(|a| {
            a.place = "windows".into();
            a.dir = "C:\\Windows\\".into()
        })
        .unwrap_err()
        .msg
        .contains("separator"));
    } else {
        eprintln!("NOT RUN: no /mnt/c/Windows on this machine, the Windows folder checks that need a real folder were skipped");
    }
}

// ---- commands

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| m.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
}

#[test]
fn wsl_argv_is_a_list_and_the_prompt_is_one_unchanged_element() {
    let f = fx("argv");
    let rec = f.propose(|a| {
        a.prompt = HOSTILE.into();
        a.title = "My title".into();
    })
    .unwrap();
    let env = clean_env(&env_of(&[("HOME", "/h"), ("PATH", "/p"), ("USER", "u")])).unwrap();
    let argv = wsl_argv(&rec, "/bin/claude-x", &env);
    let id = rec["id"].as_str().unwrap();
    let want: Vec<String> = ["systemd-run", "--user", "--scope", "--quiet", &format!("--unit=claude-go-{id}"), "--", "tmux", "new-session", "-d", "-s", &format!("go-{id}"), "-c", "/tmp", "--", "env", "-i", "HOME=/h", "PATH=/p", "USER=u", "LANG=C.UTF-8", "TERM=xterm-256color", "CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1", "/bin/claude-x", "--remote-control=My title", "--model", "claude-opus-5-5", "--permission-mode", "auto", HOSTILE].map(String::from).to_vec();
    assert_eq!(argv, want);
    assert_eq!(argv.last().unwrap(), HOSTILE);
}

#[test]
fn clean_env_has_only_the_six_names_and_fails_loudly_when_one_is_missing() {
    let e = clean_env(&env_of(&[("CLAUDE_CODE_X", "1"), ("CLAUDECODE", "1"), ("HOME", "/h"), ("PATH", "/p"), ("USER", "u"), ("LANG", "C"), ("TERM", "t")])).unwrap();
    assert_eq!(e, [("HOME", "/h"), ("PATH", "/p"), ("USER", "u"), ("LANG", "C.UTF-8"), ("TERM", "xterm-256color"), ("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN", "1")].map(|(a, b)| (a.to_string(), b.to_string())));
    // a systemd service has no TERM and often no LANG: both are fixed (failed live 17 Dec)
    assert!(clean_env(&env_of(&[("HOME", "/h"), ("PATH", "/p"), ("USER", "u")])).is_ok());
    let miss = clean_env(&env_of(&[])).unwrap_err();
    assert!(miss.msg.contains("HOME"), "{miss}");
}

#[test]
fn blank_session_argv_has_no_prompt() {
    let rec = json!({"id": "abcd1234", "title": "New session", "dir": "/home/u/Code", "model": "claude-opus-5-5", "mode": "auto", "prompt": ""});
    let argv = wsl_argv(&rec, "/bin/c", &vec![]);
    assert_eq!(&argv[argv.len() - 2..], ["--permission-mode", "auto"]);
}

#[derive(Default)]
struct Recorder {
    runs: Mutex<Vec<(Vec<String>, Env)>>,
    spawns: Mutex<Vec<(Vec<String>, PathBuf)>>,
    code: i32,
    stderr: String,
}

impl Runner for Arc<Recorder> {
    fn run(&self, argv: &[String], env: &Env, _t: u64) -> std::io::Result<(i32, String, String)> {
        self.runs.lock().unwrap().push((argv.to_vec(), env.clone()));
        Ok((self.code, String::new(), self.stderr.clone()))
    }
    fn spawn_detached(&self, argv: &[String], cwd: &Path) -> std::io::Result<()> {
        self.spawns.lock().unwrap().push((argv.to_vec(), cwd.to_path_buf()));
        Ok(())
    }
}

fn binary(d: &Path, name: &str, elf: bool, exe: bool) {
    std::fs::create_dir_all(d).unwrap();
    let f = d.join(name);
    let mut b = if elf { b"\x7fELF".to_vec() } else { b"#!/bin".to_vec() };
    b.extend([0u8; 8]);
    crate::core::exe::write_exe(&f, b, if exe { 0o755 } else { 0o644 }).unwrap();
}

/// Runs what the pane's first shell would run: the `env -i K=V ...` words of the start, with `/bin/sh -c` in place of Claude.
struct FirstShell {
    script: &'static str,
    said: Mutex<Vec<(String, Vec<String>)>>,
}

impl Runner for Arc<FirstShell> {
    fn run(&self, argv: &[String], _env: &Env, _t: u64) -> std::io::Result<(i32, String, String)> {
        let at = argv.windows(2).position(|w| w == ["env", "-i"]).expect("an env -i in the start");
        let vars: Vec<String> = argv[at + 2..].iter().take_while(|a| !a.starts_with('/')).cloned().collect();
        let o = std::process::Command::new("/usr/bin/env").arg("-i").args(&vars).args(["/bin/sh", "-c", self.script]).output()?;
        self.said.lock().unwrap().push((String::from_utf8_lossy(&o.stdout).into_owned(), vars));
        Ok((0, String::new(), String::new()))
    }
    fn spawn_detached(&self, _: &[String], _: &Path) -> std::io::Result<()> {
        unreachable!("a WSL start spawns nothing detached")
    }
}

/// A temp HOME whose login profile is `profile`, with stubs `job` and `node` in `HOME/tools`, and a runtime folder for this user:
/// what a service with a bare PATH and no XDG_RUNTIME_DIR would start a session with.
fn bare_service(name: &str, profile: &str) -> (Fx, Vec<(String, String)>) {
    let f = fx(name);
    binary(&f.paths.cli_dir, "2.1.1-abc", true, true);
    let home = scratch(&format!("home-{name}"));
    std::fs::create_dir_all(home.join("tools")).unwrap();
    for tool in ["job", "node"] {
        crate::core::exe::write_exe(&home.join("tools").join(tool), "#!/bin/sh\n", 0o755).unwrap();
    }
    std::fs::write(home.join(".profile"), profile).unwrap();
    let base = scratch(&format!("run-{name}"));
    std::fs::create_dir_all(base.join(crate::core::userbus::uid().to_string())).unwrap();
    let env = [("HOME", home.to_str().unwrap()), ("PATH", "/usr/bin:/bin"), ("USER", "u"), ("SHELL", "/bin/bash"), ("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_RUNTIME_BASE", base.to_str().unwrap())];
    let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    (f, env)
}

fn lookup(env: &[(String, String)]) -> impl Fn(&str) -> Option<String> + '_ {
    move |k| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
}

const FIND: &str = "command -v job; command -v node; echo \"$XDG_RUNTIME_DIR\"";

#[test]
fn a_started_sessions_first_shell_finds_the_login_tools_and_the_runtime_dir() {
    let (f, env) = bare_service("logintools", "export PATH=\"$HOME/tools:$PATH\"\n");
    let rec = f.ok();
    let sh = Arc::new(FirstShell { script: FIND, said: Default::default() });
    launch(&rec, &f.paths, &sh, &lookup(&env)).unwrap();
    let get = lookup(&env);
    let (home, base) = (get("HOME").unwrap(), get("JOBRS_TEST_RUNTIME_BASE").unwrap());
    let said = sh.said.lock().unwrap()[0].0.clone();
    assert_eq!(said, format!("{home}/tools/job\n{home}/tools/node\n{base}/{}\n", crate::core::userbus::uid()));
}

#[test]
fn the_variables_the_start_sets_win_over_the_login_profile() {
    let profile = "export PATH=\"$HOME/tools:$PATH\" HOME=/elsewhere USER=other LANG=xx TERM=dumb CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=0 CLAUDE_CONFIG_DIR=/x MY_TOKEN=s3cret\n";
    let (f, mut env) = bare_service("loginwins", profile);
    env.push(("JOB_SERVICE_SECRET".into(), "s3cret".into()));
    let rec = f.ok();
    let sh = Arc::new(FirstShell { script: "true", said: Default::default() });
    launch(&rec, &f.paths, &sh, &lookup(&env)).unwrap();
    let vars = sh.said.lock().unwrap()[0].1.clone();
    let home = lookup(&env)("HOME").unwrap();
    for want in [format!("HOME={home}"), "USER=u".into(), "LANG=C.UTF-8".into(), "TERM=xterm-256color".into(), "CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1".into()] {
        assert!(vars.contains(&want), "{want}: {vars:?}");
    }
    assert!(!vars.iter().any(|v| v.contains("s3cret") || v.starts_with("CLAUDE_CONFIG_DIR")), "nothing but PATH comes from the profile, nothing of the service: {vars:?}");
}

#[test]
fn a_login_shell_that_fails_is_a_counted_fallback_to_the_service_path() {
    let (f, mut env) = bare_service("loginfails", "exit 7\n");
    env.push(("XDG_RUNTIME_DIR".into(), "/run/user/1".into()));
    let rec = f.ok();
    let sh = Arc::new(FirstShell { script: "true", said: Default::default() });
    let before = crate::core::fallback::own::count();
    launch(&rec, &f.paths, &sh, &lookup(&env)).unwrap();
    assert!(sh.said.lock().unwrap()[0].1.contains(&"PATH=/usr/bin:/bin".to_string()));
    assert_eq!(crate::core::fallback::own::count() - before, 1, "the login environment");
}

const ENV3: [(&str, &str); 4] = [("HOME", "/h"), ("PATH", "/p"), ("USER", "u"), ("XDG_RUNTIME_DIR", "/run/user/1")];

#[test]
fn launch_wsl_runs_the_argv_without_a_shell_and_reports_the_binary_version() {
    let f = fx("launchwsl");
    binary(&f.paths.cli_dir, "2.1.345-0cb6427fc088", true, true);
    let rec = f.propose(|a| a.prompt = HOSTILE.into()).unwrap();
    let rc = Arc::new(Recorder::default());
    let out = launch(&rec, &f.paths, &rc, &env_of(&ENV3)).unwrap();
    assert_eq!(out, json!({"binary_version": "2.1.345"}));
    let runs = rc.runs.lock().unwrap();
    let (argv, env) = &runs[0];
    assert_eq!(argv[0], "systemd-run");
    assert_eq!(argv.last().unwrap(), HOSTILE);
    assert!(env.contains(&("XDG_RUNTIME_DIR".to_string(), "/run/user/1".to_string())), "systemd-run --user finds the user's systemd through it");
    assert!(!env.iter().any(|(k, _)| k.starts_with("CLAUDE") && k != "CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN"), "no CLAUDE variable but the one that turns the fullscreen pop-up off");
    assert!(env.contains(&("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN".to_string(), "1".to_string())));
}

#[test]
fn launch_wsl_needs_a_runtime_dir_and_reports_a_tmux_failure_with_its_message() {
    let f = fx("launchfail");
    binary(&f.paths.cli_dir, "2.1.1-abc", true, true);
    let rec = f.ok();
    let rc = Arc::new(Recorder { code: 1, stderr: "duplicate session: go-x".into(), ..Default::default() });
    let e = launch(&rec, &f.paths, &rc, &env_of(&ENV3)).unwrap_err();
    assert!(e.msg.contains("duplicate session"), "{e}");
    // unset: filled from the runtime folder when there is one, else an error that names it
    let base = scratch("launchbus");
    let env = [("HOME", "/h"), ("PATH", "/p"), ("USER", "u"), ("JOBRS_TEST_UNITS", "1"), ("JOBRS_TEST_RUNTIME_BASE", base.to_str().unwrap())];
    let e = launch(&rec, &f.paths, &Arc::new(Recorder::default()), &env_of(&env)).unwrap_err();
    assert!(e.msg.contains("XDG_RUNTIME_DIR") && e.msg.contains("does not exist"), "{e}");
    let dir = base.join(crate::core::userbus::uid().to_string());
    std::fs::create_dir(&dir).unwrap();
    let rc = Arc::new(Recorder::default());
    launch(&rec, &f.paths, &rc, &env_of(&env)).unwrap();
    assert!(rc.runs.lock().unwrap()[0].1.contains(&("XDG_RUNTIME_DIR".to_string(), dir.display().to_string())));
}

#[test]
fn newest_binary_by_version_not_by_name() {
    let f = fx("newest");
    let d = &f.paths.cli_dir;
    for n in ["2.1.9-aaaa", "2.1.10-bbbb", "2.1.345-cccc", "2.0.999-dddd"] {
        binary(d, n, true, true);
    }
    assert_eq!(newest_binary(d).unwrap(), d.join("2.1.345-cccc"));
    binary(d, "2.1.10-ffff", true, true);
    binary(d, "3.0.0-eeee", true, true);
    assert_eq!(newest_binary(d).unwrap(), d.join("3.0.0-eeee"));
    assert_eq!(binary_version(&d.join("3.0.0-eeee")), "3.0.0");
}

#[test]
fn newest_binary_skips_names_that_do_not_match_non_elf_and_non_executable() {
    let f = fx("newest2");
    let d = &f.paths.cli_dir;
    binary(d, "2.1.5-abc", true, true);
    binary(d, "9.9.9-abc", false, true);
    binary(d, "9.9.8-abc", true, false);
    for n in ["9.9.7", "9.9-abc", "9.9.6-xyz", "9.9.5-abc.bak", "1evil"] {
        binary(d, n, true, true);
    }
    std::fs::create_dir(d.join("9.9.4-abc")).unwrap();
    assert_eq!(newest_binary(d).unwrap(), d.join("2.1.5-abc"));
}

#[test]
fn newest_binary_none_is_a_named_error() {
    let f = fx("newest3");
    std::fs::create_dir_all(&f.paths.cli_dir).unwrap();
    let e = newest_binary(&f.paths.cli_dir).unwrap_err();
    assert!(e.msg.contains(&f.paths.cli_dir.display().to_string()), "{e}");
    assert!(newest_binary(&f.paths.cli_dir.join("missing")).is_err());
}

#[test]
fn windows_launcher_args_and_files() {
    if !windows_exists() {
        eprintln!("NOT RUN: no /mnt/c/Windows on this machine");
        return;
    }
    let f = fx("winlaunch");
    let rec = f.propose(|a| {
        a.place = "windows".into();
        a.dir = "C:\\Windows".into();
        a.prompt = HOSTILE.into();
        a.title = "Upstream manager".into();
        a.model = "claude-sonnet-5-5".into();
        a.mode = "plan".into();
    })
    .unwrap();
    let rc = Arc::new(Recorder::default());
    launch(&rec, &f.paths, &rc, &env_of(&[])).unwrap();
    let id = rec["id"].as_str().unwrap();
    let (argv, cwd) = rc.spawns.lock().unwrap()[0].clone();
    let want: Vec<String> = ["/mnt/c/Windows/System32/cmd.exe", "/c", "start", "Claude session", "powershell.exe", "-NoExit", "-ExecutionPolicy", "Bypass", "-File", "C:\\T\\jobs-go\\go.ps1", "-NameFile", &format!("C:\\T\\jobs-go\\{id}.name.txt"), "-Model", "claude-sonnet-5-5", "-Mode", "plan", "-PromptFile", &format!("C:\\T\\jobs-go\\{id}.txt"), "-Dir", "C:\\Windows"].map(String::from).to_vec();
    assert_eq!(argv, want);
    assert_eq!(cwd, Path::new("/mnt/c"));
    let t = &f.paths.win.as_ref().unwrap().temp;
    let rd = |n: &str| String::from_utf8(std::fs::read(t.join(n)).unwrap()).unwrap().trim_start_matches('\u{feff}').to_string();
    assert_eq!(rd(&format!("{id}.txt")), HOSTILE);
    assert_eq!(rd(&format!("{id}.name.txt")), "Upstream manager");
    assert!(!argv[2..].join(" ").replacen("Claude session", "", 1).contains("Upstream manager"), "the title is on the cmd.exe line");
    let ps = rd("go.ps1");
    for frag in ["param(", "--remote-control=$Name", "$Model", "$Mode", "$PromptFile", "$Dir", "--permission-mode", ".local\\bin\\claude.exe"] {
        assert!(ps.contains(frag), "{frag}");
    }
}

#[test]
fn windows_blank_session_has_no_prompt_file_and_the_title_is_never_on_the_command_line() {
    if !windows_exists() {
        eprintln!("NOT RUN: no /mnt/c/Windows on this machine");
        return;
    }
    let f = fx("winblank");
    let rec = json!({"id": "abcd1234", "place": "windows", "title": "New session", "dir": "C:\\Windows", "model": "claude-opus-5-5", "mode": "auto", "prompt": "", "why": "", "by": "", "blank": true});
    let rc = Arc::new(Recorder::default());
    launch(&rec, &f.paths, &rc, &env_of(&[])).unwrap();
    assert!(!rc.spawns.lock().unwrap()[0].0.contains(&"-PromptFile".to_string()));
    let rec2 = f.propose(|a| {
        a.place = "windows".into();
        a.dir = "C:\\Windows".into();
        a.title = "calc".into();
    })
    .unwrap();
    launch(&rec2, &f.paths, &rc, &env_of(&[])).unwrap();
    let argv = rc.spawns.lock().unwrap()[1].0.clone();
    assert_eq!(&argv[..5], ["/mnt/c/Windows/System32/cmd.exe", "/c", "start", "Claude session", "powershell.exe"]);
    assert!(!argv.contains(&"calc".to_string()));
}

#[test]
fn windows_start_uses_cmd_by_full_path() {
    // the dashboard runs as a systemd service, whose PATH has no /mnt/c/Windows/System32 (failed live 17 Dec)
    let w = WinSide::from_claude_home(Path::new("/mnt/c/Users/someone/.claude")).unwrap();
    assert_eq!(w.cmd, Path::new("/mnt/c/Windows/System32/cmd.exe"));
    assert_eq!(w.temp_win, "C:\\Users\\someone\\AppData\\Local\\Temp\\jobs-go");
    assert_eq!(w.temp, Path::new("/mnt/c/Users/someone/AppData/Local/Temp/jobs-go"));
    assert!(WinSide::from_claude_home(Path::new("/home/x/.claude")).is_err());
}

// ---- Go flow

fn go(f: &Fx, rid: &str, run: &Hooks) -> Result<Value, SgError> {
    let shown = f.raw().iter().find(|r| r["id"] == rid).map_or("0".repeat(64), |r| shown_hash(r).unwrap());
    f.store().go(rid, &shown, run, &clock)
}

#[test]
fn go_marks_started_with_a_time_and_hands_the_launcher_and_watcher_the_stored_record() {
    let f = fx("go1");
    let r = f.propose(|a| a.prompt = HOSTILE.into()).unwrap();
    let (l, w) = (Arc::default(), Arc::default());
    let out = go(&f, r["id"].as_str().unwrap(), &hooks(Arc::clone(&l), Arc::clone(&w))).unwrap();
    assert_eq!(out["status"], "started");
    assert!((out["started_t"].as_f64().unwrap() - clock()).abs() < 5.0);
    assert_eq!(f.store().records(clock()).unwrap()[0]["status"], "started");
    let l: Arc<Mutex<Vec<Value>>> = l;
    assert_eq!(l.lock().unwrap()[0]["prompt"], HOSTILE);
    assert_eq!(w.lock().unwrap().len(), 1);
}

#[test]
fn go_on_a_record_that_is_not_ready_is_refused() {
    for end in ["started", "dismissed", "failed", "needs_desk"] {
        let f = fx(&format!("go2{end}"));
        let r = f.ok();
        let mut recs = f.raw();
        recs[0]["status"] = json!(end);
        f.put(&recs);
        let l: Arc<Mutex<Vec<Value>>> = Arc::default();
        let e = go(&f, r["id"].as_str().unwrap(), &hooks(Arc::clone(&l), Arc::default())).unwrap_err();
        assert_eq!(e.code, 409, "{end}");
        assert!(l.lock().unwrap().is_empty(), "{end}");
    }
}

#[test]
fn double_go_starts_once_and_a_go_during_the_launch_is_refused() {
    let f = fx("go3");
    let r = f.ok();
    let rid = r["id"].as_str().unwrap().to_string();
    let l: Arc<Mutex<Vec<Value>>> = Arc::default();
    go(&f, &rid, &hooks(Arc::clone(&l), Arc::default())).unwrap();
    assert_eq!(go(&f, &rid, &hooks(Arc::clone(&l), Arc::default())).unwrap_err().code, 409);
    assert_eq!(l.lock().unwrap().len(), 1);
    // while the first launch runs, the record is "starting": a second tap is refused
    let g = fx("go3b");
    let r = g.ok();
    let rid = r["id"].as_str().unwrap().to_string();
    let inner: Arc<Mutex<Vec<u16>>> = Arc::default();
    let (inner2, paths) = (Arc::clone(&inner), &g.paths);
    let rid2 = rid.clone();
    let slow = Hooks {
        launch: Box::new({
            let paths_dir = paths.state.dir().to_path_buf();
            move |_| {
                let again = GoPaths { state: State::new(&paths_dir), cli_dir: "/x".into(), wsl_projects: "/x".into(), win: None, new_dir: "/x".into() };
                let shown = shown_hash(&Store { paths: &again }.load().unwrap()[0]).unwrap();
                match (Store { paths: &again }).go(&rid2, &shown, &quiet(), &clock) {
                    Err(e) => inner2.lock().unwrap().push(e.code),
                    Ok(_) => inner2.lock().unwrap().push(200),
                }
                Ok(json!({}))
            }
        }),
        watch: Box::new(|_| {}),
    };
    go(&g, &rid, &slow).unwrap();
    assert_eq!(*inner.lock().unwrap(), vec![409]);
}

#[test]
fn go_unknown_id_is_404_and_a_failure_is_recorded_with_its_text() {
    let f = fx("go4");
    assert_eq!(go(&f, "00000000", &quiet()).unwrap_err().code, 404);
    let r = f.ok();
    let boom = Hooks { launch: Box::new(|_| err(500, "no Claude binary in /x")), watch: Box::new(|_| {}) };
    let out = go(&f, r["id"].as_str().unwrap(), &boom).unwrap();
    assert_eq!(out["status"], "failed");
    assert!(out["error"].as_str().unwrap().contains("no Claude binary in /x"));
    assert_eq!(f.store().records(clock()).unwrap()[0]["status"], "failed");
}

#[test]
fn dismiss() {
    let f = fx("dismiss");
    let r = f.ok();
    let rid = r["id"].as_str().unwrap();
    assert_eq!(f.store().dismiss(rid, clock()).unwrap()["status"], "dismissed");
    assert!(f.store().dismiss(rid, clock()).is_err(), "already dismissed");
    assert!(f.store().dismiss("00000000", clock()).is_err());
    let s = f.ok();
    go(&f, s["id"].as_str().unwrap(), &quiet()).unwrap();
    assert!(f.store().dismiss(s["id"].as_str().unwrap(), clock()).is_err(), "a started session is not dismissed");
}

#[test]
fn blank_session() {
    let f = fx("blank");
    let l: Arc<Mutex<Vec<Value>>> = Arc::default();
    let w: Arc<Mutex<Vec<Value>>> = Arc::default();
    let out = f.store().new_session("wsl", "/tmp", "claude-opus-5-5", &hooks(Arc::clone(&l), Arc::clone(&w)), &clock).unwrap();
    assert_eq!((out["status"].as_str(), out["title"].as_str(), out["mode"].as_str(), out["prompt"].as_str()), (Some("started"), Some("New session"), Some("auto"), Some("")));
    assert_eq!(l.lock().unwrap()[0]["dir"], "/tmp");
    assert!(f.store().new_session("wsl", "/no/such", "claude-opus-5-5", &quiet(), &clock).is_err());
    assert!(f.store().new_session("wsl", "/tmp", "bad-model", &quiet(), &clock).is_err());
    let boom = Hooks { launch: Box::new(|_| err(500, "x")), watch: Box::new(|_| {}) };
    assert_eq!(f.store().new_session("wsl", "/tmp", "claude-opus-5-5", &boom, &clock).unwrap()["status"], "failed");
}

#[test]
fn expiry_after_24_hours_and_a_record_stuck_starting_fails_loudly() {
    let f = fx("expiry");
    let now = clock();
    let mut recs = vec![];
    for (i, (status, key, age)) in [("started", Some("started_t"), 25.0), ("failed", Some("done_t"), 25.0), ("dismissed", Some("done_t"), 25.0), ("started", Some("started_t"), 23.0), ("failed", Some("done_t"), 1.0), ("ready", None, 48.0)].into_iter().enumerate() {
        let mut r = json!({"id": format!("{i:08x}"), "status": status, "created": now - 50.0 * 3600.0});
        if let Some(k) = key {
            r[k] = json!(now - age * 3600.0);
            r["done_t"] = r[k].clone();
        }
        recs.push(r);
    }
    f.put(&recs);
    let kept: Vec<String> = f.store().records(now).unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(kept, ["00000003", "00000004", "00000005"]);
    assert_eq!(f.raw().len(), 3, "expired records are removed from the file");
    f.put(&[json!({"id": "aaaaaaaa", "status": "starting", "created": now - 3600.0, "start_claimed": now - 3600.0})]);
    let r = &f.store().records(now).unwrap()[0];
    assert_eq!(r["status"], "failed");
    assert!(r["error"].as_str().unwrap().contains("starting"));
}

// ---- watch

struct Clock(Mutex<f64>);

impl Clock {
    fn now(&self) -> f64 {
        *self.0.lock().unwrap()
    }
    fn sleep(&self, s: f64) {
        *self.0.lock().unwrap() += s;
    }
}

fn started(f: &Fx, t0: f64, edit: impl FnOnce(&mut Args)) -> Value {
    f.propose(edit).unwrap();
    let mut recs = f.raw();
    let o = recs.last_mut().unwrap();
    o["status"] = json!("started");
    o["started_t"] = json!(t0);
    f.put(&recs);
    recs.pop().unwrap()
}

fn transcript(d: &Path, name: &str, prompt: &str, link: Option<&str>) {
    std::fs::create_dir_all(d).unwrap();
    let mut lines = vec![json!({"type": "queue-operation", "operation": "enqueue", "content": prompt}), json!({"type": "user", "message": {"role": "user", "content": prompt}})];
    if let Some(l) = link {
        lines.push(json!({"type": "system", "subtype": "bridge_status", "content": format!("/remote-control is active · Continue at {l}"), "url": l}));
    }
    std::fs::write(d.join(name), lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
}

#[test]
fn find_link_picks_the_transcript_whose_first_message_is_the_prompt() {
    let f = fx("find");
    let d = f.paths.wsl_projects.join("-tmp");
    transcript(&d, "a.jsonl", "other prompt", Some("https://claude.ai/code/session_AAA"));
    transcript(&d, "b.jsonl", HOSTILE, Some("https://claude.ai/code/session_BBB"));
    assert_eq!(find_link(&f.paths.wsl_projects, "-tmp", HOSTILE, 0.0).as_deref(), Some("https://claude.ai/code/session_BBB"));
    assert_eq!(find_link(&f.paths.wsl_projects, "-tmp", "no such prompt", 0.0), None);
    assert_eq!(find_link(&f.paths.state.dir().join("nodir"), "-tmp", HOSTILE, 0.0), None);
    // block content, and a transcript older than the start is not ours
    let d2 = f.paths.wsl_projects.join("-tmp2");
    std::fs::create_dir_all(&d2).unwrap();
    std::fs::write(d2.join("c.jsonl"), format!("{}\n{}", json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "hello"}]}}), json!({"type": "system", "subtype": "bridge_status", "url": "https://claude.ai/code/session_CCC"}))).unwrap();
    assert_eq!(find_link(&f.paths.wsl_projects, "-tmp2", "hello", 0.0).as_deref(), Some("https://claude.ai/code/session_CCC"));
    assert_eq!(find_link(&f.paths.wsl_projects, "-tmp2", "hello", clock() + 100.0), None);
}

#[test]
fn dirkey_is_the_claude_folder_name() {
    assert_eq!(dirkey("/home/u/Code"), "-home-u-Code");
    assert_eq!(dirkey("C:\\Users\\someone\\Code"), "C--Users-someone-Code");
}

fn watch_with(f: &Fx, rec: &Value, projects: &Path, pane: &dyn Fn(&str) -> Result<String, SgError>, c: &Clock) {
    watch(rec, &f.store(), projects, pane, &|| c.now(), &|s| c.sleep(s));
}

#[test]
fn watch_stores_the_link_or_says_so_after_60_seconds() {
    let f = fx("watch1");
    let c = Clock(Mutex::new(clock()));
    let t0 = c.now();
    let rec = started(&f, t0, |a| a.dir = "/tmp".into());
    transcript(&f.paths.wsl_projects.join("-tmp"), "s.jsonl", rec["prompt"].as_str().unwrap(), Some("https://claude.ai/code/session_XYZ"));
    // the transcript is newer than t0 - 5 only if written after it: it was
    watch_with(&f, &rec, &f.paths.wsl_projects, &|_| Ok("claude is starting".into()), &c);
    let r = &f.store().records(clock()).unwrap()[0];
    assert_eq!((r["status"].as_str(), r["link"].as_str()), (Some("started"), Some("https://claude.ai/code/session_XYZ")));
    // no transcript at all: 60 s, then a note
    let g = fx("watch2");
    let c = Clock(Mutex::new(clock()));
    let t0 = c.now();
    let rec = started(&g, t0, |a| a.dir = "/tmp".into());
    watch_with(&g, &rec, &g.paths.wsl_projects, &|_| Ok("claude".into()), &c);
    let r = &g.store().records(clock()).unwrap()[0];
    assert_eq!((r["status"].as_str(), r["link"].as_str()), (Some("started"), Some("")));
    assert!(r["note"].as_str().unwrap().contains("link not found"));
    assert!(c.now() - t0 >= 60.0);
}

#[test]
fn watch_trust_question_marks_needs_desk_and_is_only_looked_for_in_the_first_20_seconds() {
    let f = fx("watch3");
    let c = Clock(Mutex::new(clock()));
    let t0 = c.now();
    let rec = started(&f, t0, |a| a.dir = "/tmp".into());
    watch_with(&f, &rec, &f.paths.wsl_projects, &|_| Ok("Do you trust the files in this folder?\n 1. Yes, I trust this folder".into()), &c);
    let r = &f.store().records(clock()).unwrap()[0];
    assert_eq!(r["status"], "needs_desk");
    assert!(r["note"].as_str().unwrap().contains("trust this folder on the PC first"));
    assert!(c.now() - t0 < 20.0);
    // after 20 s the question is not looked for
    let g = fx("watch4");
    let c = Clock(Mutex::new(clock()));
    let t0 = c.now();
    let rec = started(&g, t0, |a| a.dir = "/tmp".into());
    let n = Mutex::new(0);
    watch_with(&g, &rec, &g.paths.wsl_projects, &|_| {
        let mut n = n.lock().unwrap();
        *n += 1;
        Ok(if *n <= 25 { "claude".into() } else { "Do you trust the files in this folder?".into() })
    }, &c);
    assert_eq!(g.store().records(clock()).unwrap()[0]["status"], "started");
}

#[test]
fn watch_windows_has_no_pane_and_waits_for_the_user_at_the_pc_but_a_link_keeps_it_started() {
    let f = fx("watch5");
    let c = Clock(Mutex::new(clock()));
    let t0 = c.now();
    let rec = {
        let r = f.ok();
        let mut recs = f.raw();
        recs[0]["place"] = json!("windows");
        recs[0]["dir"] = json!("C:\\Windows");
        recs[0]["status"] = json!("started");
        recs[0]["started_t"] = json!(t0);
        f.put(&recs);
        let _ = r;
        recs[0].clone()
    };
    watch_with(&f, &rec, &f.paths.win.as_ref().unwrap().projects, &|_| panic!("windows has no tmux pane"), &c);
    let r = &f.store().records(clock()).unwrap()[0];
    assert_eq!(r["status"], "needs_desk");
    assert_eq!(r["note"], "waiting for an answer in the window on the PC");
    // with a link
    let g = fx("watch6");
    let c = Clock(Mutex::new(clock()));
    let rec = {
        g.ok();
        let mut recs = g.raw();
        recs[0]["place"] = json!("windows");
        recs[0]["dir"] = json!("C:\\Windows");
        recs[0]["status"] = json!("started");
        recs[0]["started_t"] = json!(c.now());
        g.put(&recs);
        recs[0].clone()
    };
    transcript(&g.paths.win.as_ref().unwrap().projects.join("C--Windows"), "s.jsonl", rec["prompt"].as_str().unwrap(), Some("https://claude.ai/code/session_WIN"));
    watch_with(&g, &rec, &g.paths.win.as_ref().unwrap().projects, &|_| panic!("no pane"), &c);
    let r = &g.store().records(clock()).unwrap()[0];
    assert_eq!((r["status"].as_str(), r["link"].as_str()), (Some("started"), Some("https://claude.ai/code/session_WIN")));
}

#[test]
fn watch_blank_session_does_not_guess_a_link() {
    let f = fx("watch7");
    let c = Clock(Mutex::new(clock()));
    let rec = json!({"id": "abcd1234", "place": "wsl", "title": "New session", "dir": "/tmp", "model": "claude-opus-5-5", "mode": "auto", "prompt": "", "status": "started", "created": 1.0, "started_t": c.now(), "link": ""});
    f.put(std::slice::from_ref(&rec));
    watch_with(&f, &rec, &f.paths.wsl_projects, &|_| Ok("claude".into()), &c);
    let r = &f.store().records(clock()).unwrap()[0];
    assert_eq!(r["link"], "");
    assert!(r["note"].as_str().unwrap().contains("check the Claude app"));
}

// ---- routes and hardening

fn page(tokens: &PageTokens, site: Option<&str>, token: bool) -> (Option<String>, Option<String>) {
    (site.map(String::from), token.then(|| tokens.issue_now()))
}

fn post(f: &Fx, tokens: &PageTokens, path: &str, body: Value, h: (Option<String>, Option<String>), run: &Hooks) -> (u16, String) {
    route(path, body.as_object().unwrap(), h.0.as_deref(), h.1.as_deref(), tokens, &f.store(), run, &clock)
}

#[test]
fn routes() {
    let f = fx("route");
    let t = PageTokens::new();
    let r = f.ok();
    let sha = shown_hash(&r).unwrap();
    let rid = r["id"].as_str().unwrap();
    let q = quiet();
    let ok = || page(&t, Some("same-origin"), true);
    assert_eq!(post(&f, &t, "/api/session/go", json!({"id": rid, "shown": sha}), ok(), &q).0, 200);
    assert_eq!(post(&f, &t, "/api/session/go", json!({"id": rid, "shown": sha}), ok(), &q).0, 409);
    assert_eq!(post(&f, &t, "/api/session/go", json!({"id": "00000000", "shown": sha}), ok(), &q).0, 404);
    assert_eq!(post(&f, &t, "/api/session/go", json!({}), ok(), &q).0, 400);
    assert_eq!(post(&f, &t, "/api/session/go", json!({"id": rid}), ok(), &q).0, 400);
    assert_eq!(post(&f, &t, "/api/session/go", json!({"id": 5, "shown": sha}), ok(), &q).0, 400);
    let new = json!({"place": "wsl", "dir": "/tmp", "model": "claude-opus-5-5"});
    assert_eq!(post(&f, &t, "/api/session/new", new, ok(), &q).0, 200);
    assert_eq!(post(&f, &t, "/api/session/new", json!({"place": "wsl", "dir": "/tmp"}), ok(), &q).0, 400);
    assert_eq!(post(&f, &t, "/api/session/new", json!({"place": "x", "dir": "/tmp", "model": "claude-opus-5-5"}), ok(), &q).0, 400);
    let s = f.ok();
    let none = || (None, None);
    assert_eq!(post(&f, &t, "/api/session/dismiss", json!({"id": s["id"]}), none(), &q).0, 200);
    assert_eq!(post(&f, &t, "/api/session/dismiss", json!({"id": s["id"]}), none(), &q).0, 409);
    assert_eq!(post(&f, &t, "/api/session/other", json!({}), none(), &q).0, 404);
}

#[test]
fn go_and_new_need_the_page_request_and_a_one_use_token() {
    let f = fx("guard");
    let t = PageTokens::new();
    let r = f.ok();
    let body = json!({"id": r["id"], "shown": shown_hash(&r).unwrap()});
    let new = json!({"place": "wsl", "dir": "/tmp", "model": "claude-opus-5-5"});
    let l: Arc<Mutex<Vec<Value>>> = Arc::default();
    let q = hooks(Arc::clone(&l), Arc::default());
    for (path, b) in [("/api/session/go", &body), ("/api/session/new", &new)] {
        let bads: Vec<(Option<String>, Option<String>)> = vec![
            (None, None),
            (None, Some(t.issue_now())),
            (Some("cross-site".into()), Some(t.issue_now())),
            (Some("same-site".into()), Some(t.issue_now())),
            (Some("same-origin".into()), None),
            (Some("same-origin".into()), Some("forged".into())),
        ];
        for h in bads {
            assert_eq!(post(&f, &t, path, b.clone(), h.clone(), &q).0, 403, "{path} {h:?}");
        }
    }
    assert!(l.lock().unwrap().is_empty());
    let tok = t.issue_now();
    let h = || (Some("same-origin".to_string()), Some(tok.clone()));
    assert_eq!(post(&f, &t, "/api/session/new", new.clone(), h(), &q).0, 200);
    assert_eq!(post(&f, &t, "/api/session/new", new, h(), &q).0, 403, "a token is used once");
    assert_eq!(l.lock().unwrap().len(), 1);
}

#[test]
fn hardening_title_prompt_and_stored_records() {
    let f = fx("harden");
    for t in ["-x", "--settings=/tmp/evil", "--dangerously-skip-permissions"] {
        assert!(f.propose(|a| a.title = t.into()).unwrap_err().msg.contains("title"), "{t}");
    }
    f.propose(|a| a.title = "a-b".into()).unwrap();
    assert!(f.propose(|a| a.title = "ends with a backslash\\".into()).unwrap_err().msg.contains("title"));
    for ch in ["\u{202a}", "\u{202e}", "\u{2066}", "\u{2069}", "\0", "\x07", "\x1b", "\r", "\x7f"] {
        assert!(f.propose(|a| a.prompt = format!("a{ch}b")).unwrap_err().msg.contains("prompt"), "{ch:?}");
        assert!(f.propose(|a| a.title = format!("a{ch}b")).unwrap_err().msg.contains("title"), "{ch:?}");
    }
    f.propose(|a| a.prompt = "line one\n\tline two".into()).unwrap(); // newline and tab are allowed in a prompt
    for ch in ["\u{2029}", "\u{200b}", "\u{2065}", "\u{202f}"] {
        f.propose(|a| a.prompt = format!("a{ch}b")).unwrap(); // neighbours of the refused ranges
    }
}

#[test]
fn go_refuses_a_stored_record_that_no_longer_passes_the_checks() {
    for (field, bad) in [("title", "--settings=x"), ("model", "claude-evil"), ("mode", "bypassPermissions"), ("prompt", "--help"), ("prompt", "a\u{202e}b"), ("dir", "/no/such/dir"), ("place", "mac"), ("id", "../../x"), ("title", "a & calc")] {
        let f = fx("tamper");
        let r = f.ok();
        let mut recs = f.raw();
        recs[0][field] = json!(bad);
        f.put(&recs);
        let l: Arc<Mutex<Vec<Value>>> = Arc::default();
        let h = hooks(Arc::clone(&l), Arc::default());
        let key = if field == "id" { bad.to_string() } else { r["id"].as_str().unwrap().to_string() };
        let out = f.store().go(&key, &shown_hash(&recs[0]).unwrap(), &h, &clock).unwrap();
        assert_eq!(out["status"], "failed", "{field}");
        assert!(l.lock().unwrap().is_empty(), "{field}");
        assert!(out["error"].as_str().unwrap().contains(field), "{field}: {}", out["error"]);
    }
}

#[test]
fn the_real_launch_checks_again_too() {
    let f = fx("relaunch");
    let mut rec = f.ok();
    rec["title"] = json!("--settings=x");
    let rc = Arc::new(Recorder::default());
    assert!(launch(&rec, &f.paths, &rc, &env_of(&ENV3)).is_err());
    assert!(rc.runs.lock().unwrap().is_empty() && rc.spawns.lock().unwrap().is_empty());
}

#[test]
fn go_needs_the_hash_of_what_the_card_showed() {
    let f = fx("hash");
    let r = f.propose(|a| a.prompt = "Show me".into()).unwrap();
    let shown = shown_hash(&r).unwrap();
    let mut recs = f.raw();
    recs[0]["prompt"] = json!("Something else"); // changed after the card was drawn
    f.put(&recs);
    let l: Arc<Mutex<Vec<Value>>> = Arc::default();
    let e = f.store().go(r["id"].as_str().unwrap(), &shown, &hooks(Arc::clone(&l), Arc::default()), &clock).unwrap_err();
    assert_eq!(e.code, 409);
    assert!(l.lock().unwrap().is_empty());
    assert_eq!(f.raw()[0]["status"], "ready", "a refused Go leaves the record ready");
}

#[test]
fn shown_hash_matches_the_page_formula() {
    // python3: hashlib.sha256("T\0wsl\0/tmp\0claude-opus-5-5\0auto\0p\nq é".encode()).hexdigest()
    let r = json!({"title": "T", "place": "wsl", "dir": "/tmp", "model": "claude-opus-5-5", "mode": "auto", "prompt": "p\nq \u{e9}"});
    assert_eq!(shown_hash(&r).unwrap(), "1de3c0027a21a5647e4d881d0665a391e2cf1f0294cb6728fb9c1ca445fe0bc1");
}

#[test]
fn the_launcher_gets_the_record_that_was_claimed_not_a_reread_and_its_result_is_stored() {
    let f = fx("claimed");
    let r = f.propose(|a| a.prompt = "claimed text".into()).unwrap();
    let paths_dir = f.paths.state.dir().to_path_buf();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen2 = Arc::clone(&seen);
    let h = Hooks {
        launch: Box::new(move |rec| {
            seen2.lock().unwrap().push(rec["prompt"].as_str().unwrap().to_string());
            Ok(json!({"binary_version": "2.1.345"}))
        }),
        // a swap of the file between claim and launch must not change what was launched
        watch: Box::new(move |_| {
            let p = paths_dir.join("session_go.json");
            let mut recs: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
            recs[0]["prompt"] = json!("swapped text");
            std::fs::write(&p, serde_json::to_string(&recs).unwrap()).unwrap();
        }),
    };
    let out = f.store().go(r["id"].as_str().unwrap(), &shown_hash(&r).unwrap(), &h, &clock).unwrap();
    assert_eq!(*seen.lock().unwrap(), ["claimed text"]);
    assert_eq!(out["binary_version"], "2.1.345");
}
}
