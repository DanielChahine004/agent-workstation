//! `workstation-helper vpn start|status|run`: reconnect the university VPN from a tap on the phone or the dashboard (first slice, local
//! pages only). The dashboard, in WSL, runs `vpn start --token HEX`; that checks a one-use token, keeps one run at a time and one run
//! per 10 minutes, and starts a detached `vpn run`, the worker. The worker opens the VPN page in a Chrome profile of its own, waits for
//! the page, presses two buttons by their visible text, and hands the VPN client's link to Windows. Okta, on the user's phone, is the
//! real gate: nothing here signs in, types, or reads a field.
//!
//! The page Chrome shows is hostile (spec_vpn_fix1.md): it may try to steer the VPN client's command line, to get buttons pressed on
//! another origin, or to write its own data into the helper's files. So: the link is checked character by character and its host against
//! a list (`pattern.rs`); nothing is pressed unless the main frame is on `portal_origin`; no text of the page, only fixed texts,
//! reaches the state file or the record, and every stored text is cut at `MAX_TEXT`.
//!
//! Everything here is plain logic over the `VpnPlatform` trait (Windows calls: `winvpn.rs`) and the `Browser` trait (Chrome over a pipe:
//! `cdp.rs`), so every rule is tested on Linux with fakes. Durations on the monotonic clock (`Mono`) inside one process; across
//! processes only wall times can be kept, see `gap_verdict`.

use crate::cdp::FrameKind;
use crate::json::{self, Json};
use crate::record::{Kind, Record};
use crate::pattern::Pattern;
use crate::policy;
use crate::profile;
use crate::shape::{self, Caught};
use crate::{Mono, UnixSecs};
use std::path::{Path, PathBuf};

/// Seconds between two starts.
pub const GAP_SECS: i64 = 600;
/// A token file older than this (seconds) is stale.
pub const TOKEN_MAX_AGE: i64 = 30;
/// Seconds the VPN page has to show its first button (the user may be answering Okta meanwhile).
pub const OKTA_WAIT: u64 = 300;
/// Seconds each later step has.
pub const STEP_WAIT: u64 = 60;
/// `vpn start` tries the run lock again for this long (milliseconds) before it takes a held lock for a run.
pub const LOCK_RETRY_MS: u64 = 2000;
const LOCK_RETRY_STEP_MS: u64 = 100;
/// How long ShellExecute may take before the hand-over fails.
pub const OPEN_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
/// The text of that failure.
pub const OPEN_TIMEOUT: &str = "Windows did not finish opening the VPN client's link in time";
/// The state's error after `OPEN_TIMEOUT`: the link was given to Windows, so the client may have been opened; the state is handed_over.
pub const MAYBE_OPENED: &str = "the VPN client may have been opened";
/// Said when the link was handed over but the state could not be written (3 tries).
pub const STATE_NOT_WRITTEN: &str = "the link was handed to Windows, but the state could not be written";

/// Runs `f` on a thread and waits at most `limit` for its answer; None when it does not come (the thread is left to finish by itself).
pub fn within<T: Send + 'static>(limit: std::time::Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // fallback: the waiter may have given up; the answer then has nowhere to go
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).ok() // fallback: a timeout and a thread that ended without answering both mean no answer in time
}

/// Seconds the whole run has, from the worker's start.
pub const RUN_LIMIT: u64 = 300;
/// The same for `vpn inspect`: the user is at the PC, so it gets longer (spec_vpn_fix4.md).
pub const INSPECT_LIMIT: u64 = 600;
/// Lost script contexts (the page navigated under a look or a press) a run may have; more ends it as failed.
pub const MAX_LOST: u32 = 20;
/// How long a hand-over lasts, from `handed_over_at`.
pub const SESSION_SECS: i64 = 36000;
/// Seconds the worker waits for `vpn start` to let go of the run lock.
pub const LOCK_WAIT: u64 = 10;
/// Pause between looks at the page.
pub const POLL_MS: u64 = 500;
/// The shortest token, in hex digits.
pub const TOKEN_MIN_LEN: usize = 16;
/// The longest text stored in the state file or the record, in characters.
pub const MAX_TEXT: usize = 200;
/// The longest `do` text (what the user is to do, a fixed text of the helper's own).
pub const MAX_DO_TEXT: usize = 400;
/// The longest hand-off link, in bytes.
/// A run started this recently whose worker still lives is taken as busy even if the lock is not yet held (the worker is starting).
pub const START_WINDOW: i64 = 30;

/// Whether `vpn.toml` may name a start page that is not `https` (`http`, `file`): for tests only. A release build has neither a test
/// build nor the feature, so no setting of the PC's can turn it on.
pub const LOCAL_PAGES: bool = cfg!(any(test, feature = "test-pages"));

/// The text shown when the page asks for a password.
/// What the state tells the user when the VPN page held a frame from another site (or a sandboxed one): the helper will not reconnect it.
pub const FRAME_DO: &str = "The VPN page embeds a frame from another site; this helper will not reconnect it. Use the VPN client.";
pub const SIGN_IN_DO: &str = "Sign in in the helper's Chrome window on the PC (in person or through Chrome Remote Desktop on your phone). The remote view may drop when the VPN connects; the dashboard shows the result. If Chrome asks \"Open ...?\", press Cancel; never tick \"always allow\".";

/// What the PC's screen session is, read from Windows' session state (never guessed from a timeout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// Active and unlocked: Chrome can be started and driven.
    Usable,
    /// Active but locked: the user unlocks it in Chrome Remote Desktop first.
    Locked,
    /// Not the active session (disconnected, a service session, none).
    Gone,
}

/// The fixed texts of the two screen faults (status `error`).
pub const SCREEN_LOCKED: &str = "The PC is locked: unlock it in Chrome Remote Desktop first.";
pub const SCREEN_GONE: &str = "the PC's screen session is not available";

/// Decides the screen from Windows' own numbers: the helper's session id (0 is the services session), its connect state (`WTSActive` is 0)
/// and its lock flag (`WTS_SESSIONSTATE_LOCK` is 0, `WTS_SESSIONSTATE_UNLOCK` is 1, anything else is unknown).
pub fn screen_of(own_session: u32, connect_state: i32, lock_flag: i32) -> Screen {
    if own_session == 0 || connect_state != 0 {
        Screen::Gone
    } else if lock_flag == 0 {
        Screen::Locked
    } else {
        Screen::Usable
    }
}

/// Cuts a text to `MAX_TEXT` characters.
pub fn cap(s: &str) -> String {
    s.chars().take(MAX_TEXT).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Running,
    /// Windows accepted the VPN client's link (ShellExecute). Whether the tunnel then came up is not checked yet.
    HandedOver,
    Failed,
    SignInNeeded,
    Refused,
    /// `vpn inspect` caught the link and wrote its shape (`vpn-shape.json`); nothing was handed over.
    Inspected,
}

impl State {
    /// States that had a worker before the `waiting` field existed.
    fn has_worker(self) -> bool {
        matches!(self, State::Running | State::SignInNeeded)
    }

    pub const ALL: [State; 7] = [State::Idle, State::Running, State::HandedOver, State::Failed, State::SignInNeeded, State::Refused, State::Inspected];
    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Running => "running",
            State::HandedOver => "handed_over",
            State::Failed => "failed",
            State::SignInNeeded => "sign_in_needed",
            State::Refused => "refused",
            State::Inspected => "inspected",
        }
    }
    pub fn parse(s: &str) -> Result<State, String> {
        State::ALL.into_iter().find(|x| x.name() == s).ok_or_else(|| "the state is not one of idle, running, handed_over, failed, sign_in_needed, refused, inspected".to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Open,
    Okta,
    Tunnel,
    Start,
    Client,
    Check,
}

impl Step {
    pub const ALL: [Step; 6] = [Step::Open, Step::Okta, Step::Tunnel, Step::Start, Step::Client, Step::Check];
    pub fn name(self) -> &'static str {
        match self {
            Step::Open => "open",
            Step::Okta => "okta",
            Step::Tunnel => "tunnel",
            Step::Start => "start",
            Step::Client => "client",
            Step::Check => "check",
        }
    }
    pub fn parse(s: &str) -> Result<Step, String> {
        Step::ALL.into_iter().find(|x| x.name() == s).ok_or_else(|| "the step is not one of open, okta, tunnel, start, client, check".to_string())
    }
}

/// What `vpn status` prints and the state file holds: every field always present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub step: Option<Step>,
    pub since: UnixSecs,
    pub handed_over_at: Option<UnixSecs>,
    pub ends_at: Option<UnixSecs>,
    pub error: Option<String>,
    pub do_: Option<String>,
    pub run: u64,
    /// The run's worker is alive and the state may still change (`running`, or `sign_in_needed` while the worker waits for the user). A
    /// `sign_in_needed` that is final (the run's time ended, or the user closed Chrome) has this false: with the run lock free, a waiting
    /// state has lost its worker, a final one has not.
    pub waiting: bool,
}

impl Status {
    /// No run yet (no state file).
    pub fn idle() -> Status {
        Status { state: State::Idle, step: None, since: 0, handed_over_at: None, ends_at: None, error: None, do_: None, run: 0, waiting: false }
    }

    pub fn to_json(&self) -> Json {
        let opt_i = |v: Option<i64>| match v {
            Some(n) => Json::int(n),
            None => Json::Null,
        };
        let opt_s = |v: &Option<String>| match v {
            Some(s) => Json::str(&cap(s)),
            None => Json::Null,
        };
        Json::Obj(vec![
            ("state".into(), Json::str(self.state.name())),
            (
                "step".into(),
                match self.step {
                    Some(s) => Json::str(s.name()),
                    None => Json::Null,
                },
            ),
            ("since".into(), Json::int(self.since)),
            ("handed_over_at".into(), opt_i(self.handed_over_at)),
            ("ends_at".into(), opt_i(self.ends_at)),
            ("error".into(), opt_s(&self.error)),
            (
                "do".into(),
                match &self.do_ {
                    Some(s) => Json::str(&s.chars().take(MAX_DO_TEXT).collect::<String>()),
                    None => Json::Null,
                },
            ),
            ("run".into(), Json::int(self.run as i64)),
            ("waiting".into(), Json::Bool(self.waiting)),
        ])
    }

    /// Reads a state file's text; a missing field or one of the wrong kind is an error naming it.
    pub fn from_json(text: &str) -> Result<Status, String> {
        let j = json::parse(text)?;
        let field = |k: &str| j.get(k).ok_or_else(|| format!("the state has no field {k:?}"));
        let opt_i = |k: &str| -> Result<Option<i64>, String> {
            let v = field(k)?;
            if v.is_null() {
                return Ok(None);
            }
            v.as_i64().map(Some).ok_or_else(|| format!("field {k:?} is not a whole number or null"))
        };
        let opt_s = |k: &str| -> Result<Option<String>, String> {
            let v = field(k)?;
            if v.is_null() {
                return Ok(None);
            }
            v.as_str().map(|s| Some(s.to_string())).ok_or_else(|| format!("field {k:?} is not text or null"))
        };
        let state = State::parse(field("state")?.as_str().ok_or("field \"state\" is not text")?)?;
        let step = match opt_s("step")? {
            Some(s) => Some(Step::parse(&s)?),
            None => None,
        };
        let since = field("since")?.as_i64().ok_or("field \"since\" is not a whole number")?;
        let run = field("run")?.as_i64().ok_or("field \"run\" is not a whole number")?;
        if run < 0 {
            return Err("field \"run\" is negative".into());
        }
        // fallback: a state file of an older helper has no such field; there a `running` or `sign_in_needed` state had a worker, as before
        let waiting = match j.get("waiting") {
            Some(w) => w.as_bool().ok_or("field \"waiting\" is not true or false")?,
            None => state.has_worker(),
        };
        Ok(Status { state, step, since, handed_over_at: opt_i("handed_over_at")?, ends_at: opt_i("ends_at")?, error: opt_s("error")?, do_: opt_s("do")?, run: run as u64, waiting })
    }

    pub fn line(&self) -> String {
        self.to_json().write()
    }
}

/// The files of the VPN reconnect: all in one folder, `%LOCALAPPDATA%\agent-workstation` (`WORKSTATION_HELPER_VPN_DIR` names another,
/// for tests only, as `WORKSTATION_HELPER_LXSS` does for the registry).
#[derive(Clone, Debug)]
pub struct Dirs {
    pub root: PathBuf,
}

impl Dirs {
    pub fn from_env() -> Result<Dirs, String> {
        if let Some(d) = std::env::var_os("WORKSTATION_HELPER_VPN_DIR") {
            return Ok(Dirs { root: d.into() });
        }
        let l = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
        Ok(Dirs { root: PathBuf::from(l).join("agent-workstation") })
    }
    pub fn state(&self) -> PathBuf {
        self.root.join("vpn-state.json")
    }
    pub fn token(&self) -> PathBuf {
        self.root.join("vpn-token")
    }
    pub fn gap(&self) -> PathBuf {
        self.root.join("vpn-last-start")
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("vpn.toml")
    }
    pub fn profile(&self) -> PathBuf {
        self.root.join("vpn-profile")
    }
    /// Written when a run is about to start Chrome, removed only after the profile has been scrubbed: a run that dies leaves it, and the
    /// next `vpn status` or `vpn start` scrubs first. Holds Chrome's process id (0 until it is known).
    pub fn marker(&self) -> PathBuf {
        self.root.join("vpn-chrome-marker")
    }
    pub fn shape(&self) -> PathBuf {
        self.root.join("vpn-shape.json")
    }
    pub fn record(&self) -> PathBuf {
        self.root.join("helper").join("record.tsv")
    }
}

/// `vpn.toml`: nothing of the university is in the repo; the README shows a placeholder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub chrome: String,
    /// `https://...` (a test build may also take `http` and `file`).
    pub start_url: String,
    pub button1: String,
    pub button2: String,
    /// The scheme of the VPN client's link (`f5-vpn`): a custom scheme with a Windows handler; never `http`, `file` and the like.
    pub handoff_scheme: String,
    /// More schemes of the client (`f5-epi`) that no link may use: every guard (allow-pair removal, dialog handling, policy check) covers
    /// them as well as `handoff_scheme`, and a link to one is refused. In `vpn.toml`: `handoff_scheme = ["f5-vpn", "f5-epi"]`, the first
    /// being the one the pattern and the hand-over use.
    pub other_schemes: Vec<String>,
    /// The one shape of link that may be handed over (`pattern.rs`). None: every link is refused.
    pub handoff_pattern: Option<Pattern>,
    /// The origin whose page holds the two buttons (`https://host[:port]`). Nothing is pressed anywhere else.
    pub portal_origin: String,
    /// Origins of sign-in pages (Okta, say): nothing is pressed there; a password field there means "sign in at the PC".
    pub signin_origins: Vec<String>,
    /// No window; for tests. By default the user can see Chrome at the PC.
    pub headless: bool,
    /// Path segments and key names that `vpn inspect` may write as they are: the ones F5's public documentation names. Every other one is
    /// written as its kind and length.
    pub inspect_words: Vec<String>,
}

/// Where the main frame is, as far as the worker cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Portal,
    SignIn,
    Other,
}

impl Config {
    /// Every scheme the config lists, the hand-over one first.
    pub fn schemes(&self) -> Vec<&str> {
        std::iter::once(self.handoff_scheme.as_str()).chain(self.other_schemes.iter().map(String::as_str)).collect()
    }

    /// The hosts the config names (start page, portal, sign-in pages, the pattern's host), lower case, for the policy check.
    pub fn hosts(&self) -> Vec<String> {
        let mut v: Vec<String> = [self.start_url.as_str(), self.portal_origin.as_str()].into_iter().chain(self.signin_origins.iter().map(String::as_str)).map(host_of_url).collect();
        if let Some(p) = &self.handoff_pattern {
            v.push(host_of_url(&p.show()));
        }
        v.retain(|h| !h.is_empty());
        v
    }

    pub fn place(&self, origin: &str) -> Place {
        if origin == self.portal_origin {
            Place::Portal
        } else if self.signin_origins.iter().any(|o| o == origin) {
            Place::SignIn
        } else {
            Place::Other
        }
    }
}

/// The host of a URL, lower case, no port (empty if there is none).
fn host_of_url(u: &str) -> String {
    let rest = u.split_once("://").map_or("", |(_, r)| r); // fallback: an address with no scheme has no host
    rest.split(['/', ':', '?', '#']).next().unwrap_or_default().to_ascii_lowercase() // fallback: split always gives a first part
}

enum Val {
    Text(String),
    List(Vec<String>),
    Bare(String),
}

/// One quoted string from the start of `raw`: its text and what follows the closing quote.
fn toml_string(raw: &str) -> Result<(String, &str), String> {
    let quote = raw.chars().next().ok_or("a value is missing")?;
    let body = &raw[1..];
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return Ok((out, &body[i + 1..]));
        }
        if c == '\\' && quote == '"' {
            match chars.next() {
                Some((_, '\\')) => out.push('\\'),
                Some((_, '"')) => out.push('"'),
                Some((_, 't')) => out.push('\t'),
                Some((_, o)) => return Err(format!("unsupported escape \\{o} (write a Windows path with \\\\, or in single quotes)")),
                None => return Err("a string ends after a backslash".into()),
            }
        } else {
            out.push(c);
        }
    }
    Err("a string is not closed".into())
}

fn toml_value(raw: &str) -> Result<Val, String> {
    let raw = raw.trim();
    let after = |rest: &str| -> Result<(), String> {
        let rest = rest.trim();
        if rest.is_empty() || rest.starts_with('#') {
            Ok(())
        } else {
            Err(format!("text after the value: {rest:?}"))
        }
    };
    match raw.chars().next() {
        Some('"' | '\'') => {
            let (s, rest) = toml_string(raw)?;
            after(rest)?;
            Ok(Val::Text(s))
        }
        Some('[') => {
            let mut rest = raw[1..].trim_start();
            let mut items = Vec::new();
            loop {
                if let Some(r) = rest.strip_prefix(']') {
                    after(r)?;
                    return Ok(Val::List(items));
                }
                if !matches!(rest.chars().next(), Some('"' | '\'')) {
                    return Err("a list holds quoted strings, one line, closed by ]".into());
                }
                let (s, r) = toml_string(rest)?;
                items.push(s);
                rest = r.trim_start();
                if let Some(r) = rest.strip_prefix(',') {
                    rest = r.trim_start();
                } else if !rest.starts_with(']') {
                    return Err("expected , or ] in a list".into());
                }
            }
        }
        _ => Ok(Val::Bare(raw.split('#').next().expect("split gives one piece").trim().to_string())),
    }
}

/// `https://host[:port]` (a test build also takes `http`), no path, no user, nothing but host characters.
pub fn check_origin(s: &str, local_ok: bool) -> Result<String, String> {
    let rest = match s.strip_prefix("https://") {
        Some(r) => r,
        None if local_ok => s.strip_prefix("http://").ok_or("an origin must start with https://")?,
        None => return Err("an origin must start with https://".into()),
    };
    let host_ok = !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
    if !host_ok {
        return Err("an origin is scheme://host[:port], with no path, user or spaces".into());
    }
    Ok(s.to_ascii_lowercase())
}

fn check_start_url(s: &str, local_ok: bool) -> Result<(), String> {
    let scheme_ok = s.starts_with("https://") || (local_ok && (s.starts_with("http://") || s.starts_with("file:///")));
    if !scheme_ok {
        return Err("start_url must start with https://".into());
    }
    if s.len() > 2048 || s.bytes().any(|b| b <= b' ' || b == 0x7f || b == b'"' || b == b'\'') {
        return Err("start_url has a space, a quote, a control character, or is over 2048 bytes".into());
    }
    Ok(())
}

/// Schemes that are never a VPN client's: web, file and script schemes, and the ones that open Windows or Chrome itself.
const DENIED_SCHEMES: [&str; 17] = ["http", "https", "file", "javascript", "data", "ftp", "ws", "wss", "about", "chrome", "blob", "mailto", "view-source", "filesystem", "chrome-extension", "ms-msdt", "search-ms"];

pub fn check_scheme(s: &str) -> Result<(), String> {
    let ok = !s.is_empty() && s.as_bytes()[0].is_ascii_lowercase() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'-'));
    if !ok {
        return Err("handoff_scheme must be lowercase letters, digits, + . -".into());
    }
    if DENIED_SCHEMES.contains(&s) {
        return Err(format!("handoff_scheme {s:?} is not allowed: it must be a custom scheme with a Windows handler"));
    }
    Ok(())
}

pub fn parse_config(text: &str) -> Result<Config, String> {
    parse_config_with(text, LOCAL_PAGES)
}

/// `local_ok`: a test build, which may start from `http` and `file` pages (`LOCAL_PAGES`).
pub fn parse_config_with(text: &str, local_ok: bool) -> Result<Config, String> {
    let mut m: Vec<(String, Val)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (k, v) = l.split_once('=').ok_or_else(|| format!("vpn.toml line {}: expected key = value", n + 1))?;
        m.push((k.trim().to_string(), toml_value(v).map_err(|e| format!("vpn.toml line {}: {e}", n + 1))?));
    }
    for (i, (k, _)) in m.iter().enumerate() {
        if m[..i].iter().any(|(x, _)| x == k) {
            return Err(format!("vpn.toml: duplicate key {k:?}"));
        }
        if !["chrome", "start_url", "button1", "button2", "handoff_scheme", "handoff_pattern", "portal_origin", "signin_origins", "headless", "inspect_words"].contains(&k.as_str()) {
            return Err(format!("vpn.toml: unknown key {k:?}"));
        }
    }
    let get = |k: &str| m.iter().find(|(x, _)| x == k).map(|(_, v)| v);
    let text_of = |k: &str| -> Result<Option<String>, String> {
        match get(k) {
            Some(Val::Text(v)) if !v.is_empty() => Ok(Some(v.clone())),
            Some(_) => Err(format!("vpn.toml: {k} must be a non-empty quoted string")),
            None => Ok(None),
        }
    };
    let list_of = |k: &str| -> Result<Option<Vec<String>>, String> {
        match get(k) {
            Some(Val::List(v)) => Ok(Some(v.clone())),
            Some(_) => Err(format!("vpn.toml: {k} must be a list of quoted strings, such as [\"a\", \"b\"]")),
            None => Ok(None),
        }
    };
    let need = |k: &str| text_of(k)?.ok_or_else(|| format!("vpn.toml: {k} is missing"));
    let mut listed: Vec<String> = match get("handoff_scheme") {
        Some(Val::Text(v)) if !v.is_empty() => vec![v.clone()],
        Some(Val::List(v)) if !v.is_empty() => v.clone(),
        Some(_) => return Err("vpn.toml: handoff_scheme must be a non-empty quoted string or a list of them".into()),
        None => vec!["f5-vpn".to_string()], // fallback: the F5 client's own scheme, named in the README; vpn.toml may change it
    };
    for (i, sc) in listed.iter().enumerate() {
        check_scheme(sc).map_err(|e| format!("vpn.toml: {e}"))?;
        if listed[..i].contains(sc) {
            return Err(format!("vpn.toml: handoff_scheme lists {sc:?} twice"));
        }
    }
    let handoff_scheme = listed.remove(0);
    let other_schemes = listed;
    let headless = match get("headless") {
        Some(Val::Bare(v)) if v == "true" => true,
        Some(Val::Bare(v)) if v == "false" => false,
        Some(_) => return Err("vpn.toml: headless must be true or false".into()),
        None => false, // fallback: headed, so the user can see Chrome at the PC; vpn.toml may change it
    };
    let start_url = need("start_url")?;
    check_start_url(&start_url, local_ok).map_err(|e| format!("vpn.toml: {e}"))?;
    let portal_origin = check_origin(&need("portal_origin")?, local_ok).map_err(|e| format!("vpn.toml: portal_origin: {e}"))?;
    let signin_origins = match list_of("signin_origins")? {
        Some(l) => l.iter().map(|o| check_origin(o, local_ok)).collect::<Result<Vec<_>, _>>().map_err(|e| format!("vpn.toml: signin_origins: {e}"))?,
        None => Vec::new(), // fallback: no separate sign-in origins are named; the README says what that means
    };
    let inspect_words = match list_of("inspect_words")? {
        Some(l) => {
            for w in &l {
                if w.is_empty() || w.len() > 32 || !w.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
                    return Err("vpn.toml: inspect_words: a word is 1 to 32 characters of letters, digits . _ -".into());
                }
            }
            l
        }
        None => Vec::new(), // fallback: no word is named, so inspect writes every path segment and key name as its kind and length
    };
    // no pattern: every link is refused when it comes (spec_vpn_fix3.md); `vpn inspect` prints one for the user to review
    let handoff_pattern = match text_of("handoff_pattern")? {
        Some(t) => Some(Pattern::parse(&t, &handoff_scheme).map_err(|e| format!("vpn.toml: {e}"))?),
        None => None,
    };
    Ok(Config { chrome: need("chrome")?, start_url, button1: need("button1")?, button2: need("button2")?, handoff_scheme, other_schemes, handoff_pattern, portal_origin, signin_origins, headless, inspect_words })
}

/// Chrome's page, as the worker needs it. Nothing here types into a field or reads one's value. Every error text is fixed or made of
/// Chrome's own codes: never a page's exception, value, title or URL.
pub trait Browser {
    /// Opens a page; it and the first load get what is left of the run's time (a slow page is not a failure).
    fn navigate(&mut self, url: &str) -> Result<(), String>;
    /// One look at the main page: its origin and whether a password field is visible (best effort, README: `type=password` in any case, or
    /// `autocomplete=current-password`, also `position:fixed`, inside an open shadow root or a same-origin iframe), read in one script so
    /// both are of the same document, and checked against the main document of Chrome's ordered events (a commit in between: read again).
    /// A page that kept changing under the look gives no password, and is counted in `lost_contexts`.
    fn page_look(&mut self) -> Result<PageLook, String>;
    /// Whether a visible button or link carries exactly this text, while the main frame is on `origin`. A page that changed under the look
    /// gives false (counted).
    fn button_visible(&mut self, text: &str, origin: &str) -> Result<bool, String>;
    /// Clicks that button, only while the main frame is on `origin` (checked in the same script). `Lost`: the page changed under the
    /// script, and whether the click happened is not known.
    fn press(&mut self, text: &str, origin: &str) -> Result<Press, String>;
    /// How many looks and presses so far found the page changed under them.
    fn lost_contexts(&self) -> u32;
    /// How many large events (that no rule could need) were dropped unread.
    fn dropped_events(&self) -> u32;
    /// What the run saw, as counts only (links before button 1 and from frames, other schemes, downloads, frames from other sites).
    fn counts(&self) -> crate::cdp::Counts;
    /// Tells the browser which origin is the portal's and which ones the main frame may be on besides it (the sign-in origins).
    fn know_origins(&mut self, portal: &str, allowed: &[String]) -> Result<(), String>;
    /// From now on a main-frame commit off those origins, or on `about:`, `blob:` or `data:`, is a fault (read from Chrome's ordered events).
    fn guard_navigation(&mut self) -> Result<(), String>;
    /// The first fault Chrome's events showed, as a fixed text: a second window or tab, a commit off the allowed origins, too many frames.
    fn stray(&mut self) -> Result<Option<String>, String>;
    /// Drops the links seen so far.
    fn forget_navigations(&mut self) -> Result<(), String>;
    /// Whether a link of a listed scheme has been asked for since the links were last dropped (read before button 1, it is a link that
    /// came before the button was pressed).
    fn early_link(&mut self) -> Result<bool, String>;
    /// The first link to the hand-off scheme that the main frame asked for (by a navigation, a redirect, or a window it opened) while its
    /// committed document was on `origin`: judged by that document at the time of the link in Chrome's event stream, not by where the page
    /// is now. Taken once. Chrome's own navigation to it is cancelled.
    fn handoff_url(&mut self, origin: &str) -> Result<Option<Caught>, String>;
    /// For each main document from button 1 on (the current one last), the kind of each of its frames.
    fn frame_report(&mut self) -> Result<Vec<Vec<FrameKind>>, String>;
    /// The browser's cookies as counts (session-only, and the days left of each dated one); no name, value or domain. `now`: Unix seconds.
    fn cookie_report(&mut self, now: i64) -> Result<crate::cdp::CookieReport, String>;
    /// Whether a certificate error was seen on any load.
    fn security_fault(&mut self) -> Result<bool, String>;
    /// Closes Chrome, waits for it to end, ends the process the helper started if it does not (also when `Browser.close` is not answered).
    fn close(&mut self) -> Result<(), String>;
    /// Blocks until Chrome has ended (the user closed it) or `secs` pass; true if it ended.
    fn wait_closed(&mut self, secs: u64) -> bool;
    /// Whether the Chrome process the helper started has ended (asked of its handle).
    fn ended(&mut self) -> Result<bool, String>;
}

/// What a press found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Pressed,
    /// The button was not there (or the main frame was not on the origin).
    NotThere,
    /// The page changed under the script: the click may or may not have happened.
    Lost,
}

/// What the cluster check found. The check is a stub for now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    NotChecked,
}

/// A scheme's handler as Windows will use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub command: String,
    /// `UserChoice`, `HKCU` or `HKCR`: where the command was found.
    pub source: &'static str,
}

/// How long the profile wipe waits for Chrome's process to end after its pipe closed, and how often it looks.
const ENDED_WAIT_MS: u64 = 10_000;
const ENDED_STEP_MS: u64 = 100;

/// Said when a Chrome policy lets pages start the VPN client.
pub const POLICY_REFUSED: &str = "a Chrome policy lets pages start the VPN client without the helper; the run was not started";

/// What one look at the main page shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageLook {
    pub origin: String,
    pub password: bool,
}

/// What the VPN logic needs from the system. The Windows one is `winvpn::WinVpn`; tests use a fake.
pub trait VpnPlatform {
    type B: Browser;
    fn wall(&self) -> UnixSecs;
    fn mono(&self) -> Mono;
    fn sleep_ms(&mut self, ms: u64);
    fn pid(&self) -> u32;
    /// Whether a process with this id runs.
    fn pid_alive(&mut self, pid: u32) -> Result<bool, String>;
    /// The named mutex `Local\AgentWorkstationVpn`, taken without waiting: false if a run holds it. The caller keeps it until it exits
    /// or calls `release_run_lock`.
    fn try_run_lock(&mut self) -> Result<bool, String>;
    /// Lets go of the lock `try_run_lock` took (`vpn status` only looks).
    fn release_run_lock(&mut self);
    /// The worker's side: waits up to `secs` for the lock (held by `vpn start` until it exits) and keeps it for the run.
    fn wait_run_lock(&mut self, secs: u64) -> Result<(), String>;
    /// Starts `vpn run` detached (no console window, no inherited handles); returns its process id.
    fn spawn_worker(&mut self, mode: Mode) -> Result<u32, String>;
    /// The state of the session the helper runs in (Windows' session state, read only).
    fn screen(&mut self) -> Result<Screen, String>;
    /// Whether Windows has a handler registered for this URL scheme.
    fn scheme_registered(&mut self, scheme: &str) -> Result<bool, String>;
    /// Starts Chrome on the profile folder; returns the page and Chrome's process id. `left_secs` is what is left of the run's time: the
    /// launch and every later call of the page wait no longer than that.
    fn launch_chrome(&mut self, cfg: &Config, profile: &Path, left_secs: u64) -> Result<(Self::B, u32), String>;
    /// The command of the handler Windows will use for the scheme (read only): the user's choice, else `HKCU\Software\Classes`, else
    /// `HKCR`; None if there is none.
    fn scheme_command(&mut self, scheme: &str) -> Result<Option<Found>, String>;
    /// Every value of the policies `AutoLaunchProtocolsFromOrigins` and `URLAllowlist` (read only; HKLM and HKCU, `Google\Chrome` and
    /// `Chromium`, and each one's `Recommended`, both forms), for `policy::judge`. A value that cannot be read is an error.
    fn policy_entries(&mut self) -> Result<Vec<policy::Entry>, String>;
    /// Whether a cluster machine answers. A stub: "not checked".
    fn check_cluster(&mut self) -> Result<Checked, String>;
}

/// Hands a link to Windows (ShellExecute). A separate trait, so that code that needs only `VpnPlatform` (`vpn inspect`) cannot reach it:
/// the call does not exist there, by type, not by a flag.
pub trait Opener: VpnPlatform {
    /// Gives the link to Windows; ShellExecute gets `limit` at most. A call that does not return in time is `OPEN_TIMEOUT`.
    fn open_handoff(&mut self, url: &str, limit: std::time::Duration) -> Result<(), String>;
}

/// What a worker is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `vpn start`: the whole run, ending in the hand-over.
    Start,
    /// `vpn inspect`: the same run up to the link, which is read for its shape and dropped.
    Inspect,
}

/// What a command prints, and its exit code. Exit codes: 0 done; 1 the state file cannot be read; 2 bad arguments; 3 refused; 4 too soon
/// after the last start; 5 any other failure.
#[derive(Debug)]
pub struct Outcome {
    pub code: i32,
    pub status: Status,
}

/// The state file: `None` if absent, an error if it exists and cannot be read.
pub fn read_state(dirs: &Dirs) -> Result<Option<Status>, String> {
    let p = dirs.state();
    match std::fs::read_to_string(&p) {
        Ok(t) => Status::from_json(&t).map(Some).map_err(|e| format!("{}: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

/// Writes a whole new file and renames it in place, so a reader never sees half of one.
fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

pub fn write_state(dirs: &Dirs, s: &Status) -> Result<(), String> {
    std::fs::create_dir_all(&dirs.root).map_err(|e| format!("cannot make {}: {e}", dirs.root.display()))?;
    write_atomic(&dirs.state(), &format!("{}\n", s.line()))
}

/// `vpn status`: the state file's line, or idle if there is none; true to the worker. A run that says `running` while no worker holds
/// the run lock, and the worker's process (told by `START_WINDOW`) is not just starting, is a run whose worker died: it is marked
/// `failed` ("the worker ended without finishing") in the state file and the record, and printed so.
/// The marker's Chrome process id (0: not known), or None if there is no marker.
fn read_marker(dirs: &Dirs) -> Result<Option<u32>, String> {
    match std::fs::read_to_string(dirs.marker()) {
        Ok(t) => t.trim().parse::<u32>().map(Some).map_err(|_| format!("{} is damaged", dirs.marker().display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", dirs.marker().display())),
    }
}

fn write_marker(dirs: &Dirs, pid: u32) -> Result<(), String> {
    let tmp = dirs.marker().with_extension("new");
    std::fs::write(&tmp, pid.to_string()).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dirs.marker()).map_err(|e| format!("cannot replace {}: {e}", dirs.marker().display()))
}

/// How often, and how far apart, the wipe of a failed start's profile is tried again.
const MARKER_WIPE_TRIES: u32 = 20;
const MARKER_WIPE_STEP_MS: u64 = 500;

/// With the run lock held: if a run left its marker and its Chrome is gone, scrubs the profile and removes the marker. A Chrome that
/// still runs is left (the marker stays). An error says what could not be scrubbed.
fn scrub_marked_locked<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<(), String> {
    let Some(pid) = read_marker(dirs)? else { return Ok(()) };
    if pid != 0 && v.pid_alive(pid)? {
        return Ok(());
    }
    // a Chrome that failed to start was ended by its handle; its helper processes follow within moments and hold files till then
    let mut tries = 0;
    loop {
        match profile::wipe(&dirs.profile()) {
            Ok(()) => break,
            Err(e) if pid == 0 && tries < MARKER_WIPE_TRIES => {
                let _ = e; // fallback: the files are tried again, the error is raised if they stay held
                tries += 1;
                v.sleep_ms(MARKER_WIPE_STEP_MS);
            }
            Err(e) => return Err(e),
        }
    }
    std::fs::remove_file(dirs.marker()).map_err(|e| format!("cannot remove {}: {e}", dirs.marker().display()))
}

/// `vpn status`: a run that died leaves its marker, and the profile holds what its pages left: scrub first, if no run holds the lock.
fn scrub_if_marked<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<(), String> {
    if !dirs.marker().exists() {
        return Ok(());
    }
    if !v.try_run_lock()? {
        return Ok(()); // a run holds the lock: its worker lives and scrubs by itself
    }
    let r = scrub_marked_locked(v, dirs);
    v.release_run_lock();
    r
}

pub fn status<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<Status, String> {
    scrub_if_marked(v, dirs)?;
    let s = read_state(dirs)?.unwrap_or_else(Status::idle); // fallback: no state file means no run yet, which is idle
    if !s.waiting {
        return Ok(s);
    }
    if !v.try_run_lock()? {
        return Ok(s); // a run holds the lock: its worker lives
    }
    // the lock is held from here to the end, and the state is read again under it: the worker may have finished since the first read
    let r = status_locked(v, dirs);
    v.release_run_lock();
    r
}

fn status_locked<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<Status, String> {
    let s = read_state(dirs)?.unwrap_or_else(Status::idle); // fallback: no state file means no run yet, which is idle
    if !s.waiting {
        return Ok(s);
    }
    let wall = v.wall();
    if worker_is_starting(v, read_gap(dirs)?, &s, wall)? {
        return Ok(s);
    }
    let mut rec = open_record(dirs, wall)?;
    mark_worker_gone(dirs, &mut rec, &s, wall)
}

/// Whether the worker of a `running` run is just starting: its process lives and the start was under `START_WINDOW` seconds ago (a live
/// process later than that may be another program's, with the worker's number reused). Asked only while the run lock is free.
fn worker_is_starting<V: VpnPlatform>(v: &mut V, last: Option<Gap>, prior: &Status, wall: UnixSecs) -> Result<bool, String> {
    let worker = match last {
        Some(g) => g.worker,
        None => 0, // fallback: no last start on file means no worker pid is known, and none is asked about
    };
    Ok(worker != 0 && wall - prior.since < START_WINDOW && v.pid_alive(worker)?)
}

/// The run whose worker is gone is `failed`, in the state file and the record.
fn mark_worker_gone(dirs: &Dirs, rec: &mut Record, prior: &Status, wall: UnixSecs) -> Result<Status, String> {
    let f = Status { state: State::Failed, step: prior.step, since: wall, handed_over_at: None, ends_at: None, error: Some("the worker ended without finishing".into()), do_: None, run: prior.run, waiting: false };
    write_state(dirs, &f)?;
    note(rec, wall, &format!("VPN run {} failed: the worker ended without finishing", prior.run))?;
    Ok(f)
}

/// The record, which must be there: a run never goes unrecorded. A record that cannot be read is set aside; if even that fails, or the
/// folder cannot be made, this is an error and nothing starts.
fn open_record(dirs: &Dirs, wall: UnixSecs) -> Result<Record, String> {
    let dir = dirs.root.join("helper");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let (mut r, aside) = Record::open_or_set_aside(dirs.record(), wall).map_err(|e| format!("nothing is started unrecorded: the record cannot be opened ({e})"))?;
    if let Some(n) = aside {
        r.add(wall, Kind::Problem, &cap(&n))?;
    }
    Ok(r)
}

fn note(r: &mut Record, wall: UnixSecs, text: &str) -> Result<(), String> {
    r.add(wall, Kind::Vpn, &cap(text))
}

fn note_problem(r: &mut Record, wall: UnixSecs, text: &str) -> Result<(), String> {
    r.add(wall, Kind::Problem, &cap(text))
}

/// The last start: when (wall time), by which `vpn start` process, whether the run got as far as the Okta step, and the worker's process id
/// (0 until it is started).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub wall: UnixSecs,
    pub pid: u32,
    pub reached_okta: bool,
    pub worker: u32,
}

impl Gap {
    fn text(&self) -> String {
        format!("{} {} {} {}\n", self.wall, self.pid, u8::from(self.reached_okta), self.worker)
    }
    fn parse(t: &str) -> Result<Gap, String> {
        let f: Vec<&str> = t.split_whitespace().collect();
        let [w, p, o, k] = f[..] else { return Err(format!("expected four numbers, found {}", f.len())) };
        let wall = w.parse::<i64>().map_err(|e| format!("time {w:?}: {e}"))?;
        let pid = p.parse::<u32>().map_err(|e| format!("pid {p:?}: {e}"))?;
        let worker = k.parse::<u32>().map_err(|e| format!("worker pid {k:?}: {e}"))?;
        let reached_okta = match o {
            "0" => false,
            "1" => true,
            _ => return Err(format!("okta flag {o:?} is not 0 or 1")),
        };
        Ok(Gap { wall, pid, reached_okta, worker })
    }
}

fn read_gap(dirs: &Dirs) -> Result<Option<Gap>, String> {
    let p = dirs.gap();
    match std::fs::read_to_string(&p) {
        Ok(t) => Gap::parse(&t).map(Some).map_err(|e| format!("{}: {e}; delete the file to allow a start", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

fn write_gap(dirs: &Dirs, g: &Gap) -> Result<(), String> {
    write_atomic(&dirs.gap(), &g.text())
}

/// Whether a start may go ahead.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    /// Not yet: this many seconds more.
    Wait(i64),
    /// The wall clock is earlier than the last start's: the wait begins again from now (the caller re-anchors the file).
    ClockWentBack,
}

/// The gap between starts. A monotonic clock does not survive a process, so the last start's wall time is kept, with its process id.
/// A last run that did not reach the Okta step (it failed before the user had anything to approve) leaves no wait. A clock set
/// back never lets a start through early (the wait is then `GAP_SECS` from the moment seen) and never locks out for longer than that;
/// a clock set forward ends the wait early, which the README names: Okta still asks.
pub fn gap_verdict(last: Option<Gap>, wall: UnixSecs) -> Verdict {
    match last {
        None => Verdict::Allowed,
        Some(g) if !g.reached_okta => Verdict::Allowed,
        Some(g) if wall < g.wall => Verdict::ClockWentBack,
        Some(g) if wall - g.wall >= GAP_SECS => Verdict::Allowed,
        Some(g) => Verdict::Wait(GAP_SECS - (wall - g.wall)),
    }
}

/// Reads and deletes the token file, then judges it: it must equal `given`, be under `TOKEN_MAX_AGE` s old, and be read once. The
/// answer says why not; neither token is ever put in a message.
pub fn check_token(dirs: &Dirs, given: &str, wall: UnixSecs) -> Result<(), String> {
    let p = dirs.token();
    let meta = match std::fs::metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("no token file: the dashboard writes one just before it starts a run".into()),
        Err(e) => return Err(format!("cannot read the token file: {e}")),
    };
    let content = std::fs::read_to_string(&p).map_err(|e| format!("cannot read the token file: {e}"));
    // deleted at once, whatever it holds, so one file is read once
    std::fs::remove_file(&p).map_err(|e| format!("cannot delete the token file ({e}); it was not used"))?;
    let content = content?;
    let mtime = meta.modified().map_err(|e| format!("the token file has no time: {e}"))?;
    let mtime = mtime.duration_since(std::time::UNIX_EPOCH).map_err(|_| "the token file is dated before 1970".to_string())?.as_secs() as i64;
    if mtime > wall {
        return Err("the token file is dated in the future".into());
    }
    if wall - mtime >= TOKEN_MAX_AGE {
        return Err(format!("the token file is stale (older than {TOKEN_MAX_AGE} s)"));
    }
    let want = content.trim().as_bytes();
    // the whole length is always compared
    let same = want.len() == given.len() && want.iter().zip(given.as_bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    if !same {
        return Err("the token does not match".into());
    }
    Ok(())
}

/// A refused start prints its refusal and writes no state: the state file keeps telling the truth about the run it describes.
fn refuse(prior: &Status, wall: UnixSecs, why: String, rec: &mut Record) -> Result<Outcome, String> {
    note(rec, wall, &format!("VPN start refused: {why}"))?;
    let s = Status { state: State::Refused, step: None, since: wall, handed_over_at: None, ends_at: None, error: Some(why), do_: None, run: prior.run, waiting: false };
    Ok(Outcome { code: 3, status: s })
}

/// The state for a start: absent is idle; one that cannot be read is set aside and the problem recorded.
fn state_for_start(dirs: &Dirs, wall: UnixSecs, rec: &mut Record) -> Result<Status, String> {
    match read_state(dirs) {
        Ok(s) => Ok(s.unwrap_or_else(Status::idle)), // fallback: no state file means no run yet, which is idle
        Err(why) => {
            let aside = dirs.state().with_extension(format!("json.damaged-{wall}"));
            std::fs::rename(dirs.state(), &aside).map_err(|e| format!("{why}; and it could not be moved aside to {}: {e}", aside.display()))?;
            note_problem(rec, wall, &format!("the VPN state could not be read ({why}); it was moved aside to {}", aside.display()))?;
            Ok(Status::idle())
        }
    }
}

/// `vpn start --token HEX`: returns at once; the work is the worker's.
pub fn start<V: VpnPlatform>(v: &mut V, dirs: &Dirs, token: &str) -> Outcome {
    start_mode(v, dirs, token, Mode::Start)
}

/// `vpn inspect --token HEX`: the same token, lock, gap and record rules as `start`; its worker never hands anything to Windows.
pub fn inspect<V: VpnPlatform>(v: &mut V, dirs: &Dirs, token: &str) -> Outcome {
    start_mode(v, dirs, token, Mode::Inspect)
}

fn start_mode<V: VpnPlatform>(v: &mut V, dirs: &Dirs, token: &str, mode: Mode) -> Outcome {
    match start_inner(v, dirs, token, mode) {
        Ok(o) => o,
        Err(e) => {
            // fallback: a start that cannot go on says why in the status line and exits 5; the state file is written when it can be
            let prior = read_state(dirs).unwrap_or(None).unwrap_or_else(Status::idle);
            Outcome { code: 5, status: Status { state: State::Failed, step: Some(Step::Open), since: v.wall(), handed_over_at: None, ends_at: None, error: Some(cap(&e)), do_: None, run: prior.run, waiting: false } }
        }
    }
}

fn start_inner<V: VpnPlatform>(v: &mut V, dirs: &Dirs, token: &str, mode: Mode) -> Result<Outcome, String> {
    let wall = v.wall();
    if token.len() < TOKEN_MIN_LEN || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("--token must be at least {TOKEN_MIN_LEN} hex digits"));
    }
    std::fs::create_dir_all(&dirs.root).map_err(|e| format!("cannot make {}: {e}", dirs.root.display()))?;
    let mut rec = open_record(dirs, wall)?;
    let mut prior = state_for_start(dirs, wall, &mut rec)?;
    if let Err(why) = check_token(dirs, token, wall) {
        return refuse(&prior, wall, why, &mut rec);
    }
    // a `vpn status` poll holds the lock for a moment: that is not a run. The lock is tried again for `LOCK_RETRY_MS` before a run is assumed.
    let mut waited = 0;
    let got = loop {
        if v.try_run_lock()? {
            break true;
        }
        if waited >= LOCK_RETRY_MS {
            break false;
        }
        v.sleep_ms(LOCK_RETRY_STEP_MS);
        waited += LOCK_RETRY_STEP_MS;
    };
    if !got {
        // a run is going: its own state, shown as running (a run waiting for the user to sign in keeps that)
        let mut s = prior;
        if s.state != State::SignInNeeded {
            s.state = State::Running;
        }
        return Ok(Outcome { code: 0, status: s });
    }
    // the state is read again under the lock: a worker that finished since the first read has left its own state
    prior = state_for_start(dirs, v.wall(), &mut rec)?;
    let last = read_gap(dirs)?;
    scrub_marked_locked(v, dirs)?;
    if prior.waiting {
        // the lock is free, so no worker holds it: either one is just starting, or the one of this run is gone
        if worker_is_starting(v, last, &prior, wall)? {
            return Ok(Outcome { code: 0, status: prior });
        }
        prior = mark_worker_gone(dirs, &mut rec, &prior, wall)?;
    }
    match gap_verdict(last, wall) {
        Verdict::Allowed => {}
        Verdict::Wait(n) => return Ok(too_soon(prior, n)),
        Verdict::ClockWentBack => {
            let g = last.expect("a clock can only be seen to go back against a last start");
            write_gap(dirs, &Gap { wall, ..g })?;
            note_problem(&mut rec, wall, "the PC's clock is earlier than the last VPN start's time; the 10 minute wait begins again now")?;
            return Ok(too_soon(prior, GAP_SECS));
        }
    }
    let run = prior.run + 1;
    let s = Status { state: State::Running, step: Some(Step::Open), since: wall, handed_over_at: None, ends_at: None, error: None, do_: None, run, waiting: true };
    // the record first: a run that cannot be recorded does not start
    match mode {
        Mode::Start => note(&mut rec, wall, &format!("VPN sign-in started (run {run})"))?,
        Mode::Inspect => note(&mut rec, wall, &format!("VPN link inspection started (run {run})"))?,
    }
    write_state(dirs, &s)?;
    write_gap(dirs, &Gap { wall, pid: v.pid(), reached_okta: false, worker: 0 })?;
    match v.spawn_worker(mode) {
        Ok(w) => {
            write_gap(dirs, &Gap { wall, pid: v.pid(), reached_okta: false, worker: w })?;
            Ok(Outcome { code: 0, status: s })
        }
        Err(e) => {
            let why = cap(&format!("cannot start the worker: {e}"));
            let f = Status { state: State::Failed, step: Some(Step::Open), since: v.wall(), error: Some(why.clone()), waiting: false, ..s };
            write_state(dirs, &f)?;
            note(&mut rec, f.since, &format!("VPN failed at step open: {why}"))?;
            Ok(Outcome { code: 5, status: f })
        }
    }
}

fn too_soon(prior: Status, n: i64) -> Outcome {
    Outcome { code: 4, status: Status { error: Some(format!("next start allowed in {n} s")), ..prior } }
}

/// The page asked for the VPN client's link before the first button was pressed: the link is refused, and the wait stays (the user's
/// phone may have been asked).
const EARLY_LINK: &str = "the link came before the button was pressed";

/// How a run ended before it was handed over. The text is fixed (or Chrome's own code), never the page's.
struct Fail {
    step: Step,
    error: String,
}

impl Fail {
    fn at(step: Step, error: impl AsRef<str>) -> Fail {
        Fail { step, error: cap(error.as_ref()) }
    }
}

/// Where a run got to: the link was caught, or the page asked for a password.
enum Reached {
    Link(Caught),
    SignIn(Step),
}

enum Wait {
    Ready,
    SignIn,
}

struct Run<'a, V: VpnPlatform> {
    v: &'a mut V,
    dirs: &'a Dirs,
    cfg: Config,
    rec: Record,
    run: u64,
    step: Step,
    /// When the worker started: the run's time (`limit`) counts from here.
    began: Mono,
    /// The run's time in seconds: `RUN_LIMIT` for a start, `INSPECT_LIMIT` for an inspect.
    limit: u64,
    /// A password field was seen at some point (on a sign-in origin the run waits; anywhere else it stops).
    seen_password: bool,
    /// The last look found a password field: the user still has to sign in. False once it is gone (the sign-in was done), so a later
    /// refusal is not shown as "sign in at the PC".
    signing_in: bool,
    /// Button 1 has been pressed: from now on the page may not leave `portal_origin` except for a sign-in origin.
    after_button1: bool,
    /// Presses repeated after a lost context (each is recorded as a count only).
    repeats: u32,
}

impl<V: VpnPlatform> Run<'_, V> {
    fn put(&mut self, state: State, step: Option<Step>, error: Option<String>, do_: Option<String>, handed_over_at: Option<UnixSecs>) -> Result<(), String> {
        let since = self.v.wall();
        let ends_at = handed_over_at.map(|c| c + SESSION_SECS);
        write_state(self.dirs, &Status { state, step, since, handed_over_at, ends_at, error: error.map(|e| cap(&e)), do_, run: self.run, waiting: state == State::Running })
    }

    /// The `sign_in_needed` state: `waiting` while the worker waits for the user, not once the run is over.
    fn put_sign_in(&mut self, step: Step, error: Option<String>, waiting: bool) -> Result<(), String> {
        let since = self.v.wall();
        write_state(self.dirs, &Status { state: State::SignInNeeded, step: Some(step), since, handed_over_at: None, ends_at: None, error: error.map(|e| cap(&e)), do_: Some(SIGN_IN_DO.into()), run: self.run, waiting })
    }

    fn enter(&mut self, step: Step, line: &str) -> Result<(), String> {
        self.step = step;
        self.put(State::Running, Some(step), None, None, None)?;
        self.say(&format!("VPN step {}: {line}", step.name()))
    }

    fn say(&mut self, line: &str) -> Result<(), String> {
        let w = self.v.wall();
        note(&mut self.rec, w, line)
    }

    /// What is left of the run's 300 s, in whole seconds.
    fn left_secs(&self) -> u64 {
        self.limit.saturating_sub(self.v.mono().secs_after(self.began))
    }

    /// The counts of lost contexts and repeated presses, for a record line; nothing of the page.
    /// After Chrome has ended (asked of its handle): the profile is wiped (spec_vpn_fix4.md). A Chrome still running, or a name that could
    /// not be deleted, is an error in the state and the record; the run's own result is kept.
    fn wipe<B: Browser>(&mut self, b: &mut B) -> Result<(), String> {
        // Chrome's pipe closes a moment before its process has ended: the process gets up to `ENDED_WAIT_MS` to go
        let mut ended = b.ended();
        let mut waited = 0;
        while matches!(ended, Ok(false)) && waited < ENDED_WAIT_MS {
            self.v.sleep_ms(ENDED_STEP_MS);
            waited += ENDED_STEP_MS;
            ended = b.ended();
        }
        let problem = match ended {
            Ok(true) => profile::wipe(&self.dirs.profile()).err(),
            Ok(false) => Some("Chrome was still running, so the profile was not wiped".to_string()),
            Err(e) => Some(format!("the profile was not wiped: {e}")),
        };
        let Some(p) = problem else {
            // the marker goes only after a scrub has finished
            return match std::fs::remove_file(self.dirs.marker()) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("cannot remove {}: {e}", self.dirs.marker().display())),
            };
        };
        let w = self.v.wall();
        note_problem(&mut self.rec, w, &format!("VPN profile: {p}"))?;
        let mut s = read_state(self.dirs)?.ok_or("no state file after the run")?;
        s.error = Some(cap(&match s.error.take() {
            Some(e) => format!("{e}; {p}"),
            None => p,
        }));
        write_state(self.dirs, &s)
    }
    fn tally(&self, b: &impl Browser) -> String {
        let (lost, dropped, c) = (b.lost_contexts(), b.dropped_events(), b.counts());
        let mut parts = Vec::new();
        for (n, what) in [
            (c.links_before_button_1, "links before button 1"),
            (c.links_from_frames, "links from a frame"),
            (c.other_schemes, "other schemes"),
            (c.downloads, "downloads refused"),
            (c.cross_site_frames_portal, "cross-site frames on the VPN page"),
            (c.cross_site_frames_signin, "cross-site frames on a sign-in page"),
        ] {
            if n != 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        if lost != 0 || self.repeats != 0 {
            parts.push(format!("the page changed under {lost} looks or presses; {} presses were repeated", self.repeats));
        }
        if dropped != 0 {
            parts.push(format!("{dropped} large events no rule could need were dropped unread"));
        }
        if parts.is_empty() {
            return String::new();
        }
        format!(" ({})", parts.join("; "))
    }

    /// More than `MAX_LOST` lost contexts end the run. The 10 minute wait stays: the page was shown and may have asked the user's phone.
    fn check_lost<B: Browser>(&self, b: &B) -> Result<(), Fail> {
        if b.lost_contexts() > MAX_LOST {
            return Err(Fail::at(self.step, format!("the page changed under the helper more than {MAX_LOST} times")));
        }
        Ok(())
    }

    /// Looks at the page every `POLL_MS` until `ready` is true, `limit` seconds pass, or the whole run passes `RUN_LIMIT`. Each look:
    /// a certificate error ends the run; the main frame's origin (from Chrome) decides what may happen. On `portal_origin` a visible
    /// password field is a sign-in stop and `ready` is asked (it may press); on a sign-in origin only the password field is looked
    /// for and nothing is pressed or typed; on any other origin the run waits before button 1 and fails after it ("the page left the
    /// VPN site"). The detector is best effort (README): what keeps this safe is that nothing is pressed or typed off the portal.
    fn wait_for<B: Browser>(&mut self, b: &mut B, limit: u64, what: &str, mut ready: impl FnMut(&mut B, &str) -> Result<bool, String>) -> Result<Wait, Fail> {
        let step = self.step;
        let fail = |e: String| Fail::at(step, e);
        let began = self.v.mono();
        loop {
            if let Some(why) = b.stray().map_err(fail)? {
                return Err(Fail::at(step, why));
            }
            if b.security_fault().map_err(fail)? {
                return Err(Fail::at(step, "a certificate error stopped the run"));
            }
            if !self.after_button1 && b.early_link().map_err(fail)? {
                return Err(Fail::at(step, EARLY_LINK));
            }
            let look = b.page_look().map_err(fail)?;
            self.signing_in = look.password;
            let origin = look.origin;
            let place = self.cfg.place(&origin);
            if place == Place::Other && self.after_button1 {
                // the commit that put the page there is in Chrome's events, which came before this answer: its own text, if it has one
                if let Some(why) = b.stray().map_err(fail)? {
                    return Err(Fail::at(step, why));
                }
                // the link's own event (read before this answer) names the portal document it came from, and the reader thread has already sent
                // the page to about:blank to take Chrome's own dialog down: a link that was asked for from the portal is taken, whatever the page shows now
                if step == Step::Client && ready(b, &self.cfg.portal_origin.clone()).map_err(fail)? {
                    return Ok(Wait::Ready);
                }
                return Err(Fail::at(step, "the page left the VPN site"));
            }
            if look.password {
                if place != Place::SignIn {
                    self.seen_password = true;
                    return Ok(Wait::SignIn);
                }
                // a sign-in origin: the user types the password at the PC; nothing is pressed or typed here, and the run goes on watching
                if !self.seen_password {
                    self.seen_password = true;
                    self.put_sign_in(step, None, true).map_err(fail)?;
                    self.say("VPN sign-in needed at the PC: a sign-in site asked for a password; the run waits for it").map_err(fail)?;
                }
            }
            if place == Place::Portal && ready(b, &origin).map_err(fail)? {
                return Ok(Wait::Ready);
            }
            self.check_lost(b)?;
            // once a password was asked for, only the run's own time limits the wait (the user may take the whole of it)
            if !self.seen_password && self.v.mono().secs_after(began) >= limit {
                return Err(Fail::at(step, format!("timed out after {limit} s waiting for {what}")));
            }
            if self.left_secs() == 0 {
                return Err(Fail::at(step, format!("the whole run took longer than {} s", self.limit)));
            }
            self.v.sleep_ms(POLL_MS);
        }
    }

    /// Presses a button on the portal. A press whose page changed under it is never repeated blindly: the page is read again first. If
    /// the next step is shown (`next_shown`), the run goes on; if the same button is still shown, it is pressed once more (at most once);
    /// if neither is shown the page is moving and the wait that follows looks again.
    fn press_button<B: Browser>(&mut self, b: &mut B, text: &str, which: &str, next_shown: &mut dyn FnMut(&mut B) -> Result<bool, String>) -> Result<(), Fail> {
        let step = self.step;
        let portal = self.cfg.portal_origin.clone();
        let not_there = || Fail::at(step, format!("{which} was not there when it was pressed"));
        match b.press(text, &portal).map_err(|e| Fail::at(step, e))? {
            Press::Pressed => return Ok(()),
            Press::NotThere => return Err(not_there()),
            Press::Lost => {}
        }
        self.check_lost(b)?;
        if next_shown(b).map_err(|e| Fail::at(step, e))? {
            return Ok(());
        }
        if !b.button_visible(text, &portal).map_err(|e| Fail::at(step, e))? {
            return Ok(());
        }
        self.repeats += 1;
        match b.press(text, &portal).map_err(|e| Fail::at(step, e))? {
            Press::Pressed => Ok(()),
            Press::NotThere => Err(not_there()),
            Press::Lost => Err(Fail::at(step, "the page changed under the press twice; it was not pressed a third time")),
        }
    }

    /// The steps of every run, up to and including catching the link (the same for `start` and `inspect`).
    fn drive_to_link<B: Browser>(&mut self, b: &mut B) -> Result<Reached, Fail> {
        let cfg = self.cfg.clone();
        let io = |step: Step| move |e: String| Fail::at(step, e);
        self.enter(Step::Open, "opening the VPN page").map_err(io(Step::Open))?;
        let mut allowed = vec![cfg.portal_origin.clone()];
        allowed.extend(cfg.signin_origins.iter().cloned());
        b.know_origins(&cfg.portal_origin, &allowed).map_err(io(Step::Open))?;
        b.navigate(&cfg.start_url).map_err(io(Step::Open))?;

        self.enter(Step::Okta, "waiting for the VPN page's first button").map_err(io(Step::Okta))?;
        let g = read_gap(self.dirs).map_err(io(Step::Okta))?.ok_or_else(|| Fail::at(Step::Okta, "the last-start file is gone"))?;
        write_gap(self.dirs, &Gap { reached_okta: true, ..g }).map_err(io(Step::Okta))?;
        let b1 = cfg.button1.clone();
        if let Wait::SignIn = self.wait_for(b, OKTA_WAIT, "the VPN page's first button", |b, o| b.button_visible(&b1, o))? {
            return Ok(Reached::SignIn(Step::Okta));
        }
        let portal = cfg.portal_origin.clone();

        self.enter(Step::Tunnel, "pressing the first button").map_err(io(Step::Tunnel))?;
        self.after_button1 = true;
        b.guard_navigation().map_err(io(Step::Tunnel))?;
        let b2 = cfg.button2.clone();
        self.press_button(b, &cfg.button1, "the first button", &mut |b: &mut B| b.button_visible(&b2, &portal))?;

        self.enter(Step::Start, "waiting for the second button").map_err(io(Step::Start))?;
        if let Wait::SignIn = self.wait_for(b, STEP_WAIT, "the second button", |b, o| b.button_visible(&b2, o))? {
            return Ok(Reached::SignIn(Step::Start));
        }
        b.forget_navigations().map_err(io(Step::Start))?;
        let mut early: Option<Caught> = None;
        self.press_button(b, &cfg.button2, "the second button", &mut |b: &mut B| {
            early = b.handoff_url(&portal)?;
            Ok(early.is_some())
        })?;

        self.enter(Step::Client, "waiting for the VPN client's link").map_err(io(Step::Client))?;
        let mut url = early;
        if url.is_none() {
            let mut got = None;
            if let Wait::SignIn = self.wait_for(b, STEP_WAIT, "the VPN client's link", |b, o| {
                got = b.handoff_url(o)?;
                Ok(got.is_some())
            })? {
                return Ok(Reached::SignIn(Step::Client));
            }
            url = got;
        }
        let caught = url.expect("the wait ended ready only with a link");
        Ok(Reached::Link(caught))
    }

    /// The handler Windows will use for the scheme (read from the registry), where it was found, and whether it quotes `%1`.
    fn handler(&mut self) -> Result<Option<(shape::Handler, &'static str)>, Fail> {
        let scheme = self.cfg.handoff_scheme.clone();
        match self.v.scheme_command(&scheme).map_err(|e| Fail::at(Step::Client, e))? {
            None => Ok(None),
            Some(c) => match shape::parse_handler(&c.command) {
                Ok(h) => Ok(Some((h, c.source))),
                Err(why) => Err(Fail::at(Step::Client, why)),
            },
        }
    }

    /// `vpn inspect`'s end: the link becomes a shape and is dropped; the shape and the handler go to `vpn-shape.json`. Nothing is
    /// handed over: this type has no `open_handoff` to call.
    fn record_shape<B: Browser>(&mut self, b: &mut B, caught: Caught) -> Result<(), Fail> {
        let io = |e: String| Fail::at(Step::Client, e);
        // the hosts the config names: the portal's, the sign-in origins' and the start page's
        let mut known: Vec<String> = vec![shape::host_of_origin(&self.cfg.portal_origin).to_ascii_lowercase()];
        known.extend(self.cfg.signin_origins.iter().map(|o| shape::host_of_origin(o).to_ascii_lowercase()));
        known.push(shape::host_of_origin(&self.cfg.start_url).to_ascii_lowercase());
        let sh = shape::shape_of(&caught.url, &known, &self.cfg.inspect_words, caught.how);
        drop(caught);
        let handler = match self.handler() {
            Ok(h) => h,
            // fallback: a handler with no %1 or no program is written as unquoted with no program, so the file shows that it is wrong
            Err(_) => {
                let scheme = self.cfg.handoff_scheme.clone();
                self.v.scheme_command(&scheme).map_err(io)?.map(|c| (shape::Handler { exe: String::new(), quoted: false }, c.source))
            }
        };
        let frames = b.frame_report().map_err(io)?;
        let kept = shape::Kept { password_asked: self.seen_password, cookies: b.cookie_report(self.v.wall()).map_err(io)? };
        write_atomic(&self.dirs.shape(), &format!("{}\n", sh.to_json(handler.as_ref().map(|(h, s)| (h, *s)), &frames, &b.counts(), &kept))).map_err(io)?;
        let tally = self.tally(b);
        self.put(State::Inspected, None, None, Some(cap(&format!("shape written to {}: {}", self.dirs.shape().display(), shape::READ_FIRST))), None).map_err(io)?;
        self.say(&format!("VPN link shape written ({}){tally}", sh.counts())).map_err(io)?;
        Ok(())
    }
}

impl<V: Opener> Run<'_, V> {
    /// `vpn start`'s end: the link is checked, the handler is checked, and Windows gets the link.
    fn hand_over<B: Browser>(&mut self, b: &mut B, caught: Caught) -> Result<(), Fail> {
        let cfg = self.cfg.clone();
        let io = |step: Step| move |e: String| Fail::at(step, e);
        let url = caught.url;
        // the link goes to Windows only after it matches the whole pattern; nothing of it but its host (the pattern's) is kept
        let Some(pattern) = &cfg.handoff_pattern else { return Err(Fail::at(Step::Client, "no handoff_pattern is set, so no link is accepted")) };
        let url = pattern.check(&url).map_err(|why| Fail::at(Step::Client, format!("the VPN client's link was not accepted: {why}")))?;
        let host = pattern.host.clone();
        // the handler must put %1 in double quotes, or a link could add arguments to the VPN client's command line
        match self.handler()?.map(|h| h.0) {
            Some(h) if h.quoted => {}
            Some(_) => return Err(Fail::at(Step::Client, shape::HANDLER_UNQUOTED)),
            None => return Err(Fail::at(Step::Client, "the VPN client's handler has no command line")),
        }
        // ShellExecute's time is part of the run's: it gets 10 s at most, and no more than is left of the run's own
        let left = self.left_secs();
        if left == 0 {
            return Err(Fail::at(Step::Client, format!("the whole run took longer than {} s", self.limit)));
        }
        let at_open = self.v.wall();
        match self.v.open_handoff(&url, OPEN_LIMIT.min(std::time::Duration::from_secs(left))) {
            Ok(()) => {}
            Err(e) if e == OPEN_TIMEOUT => {
                // Windows may have opened the client after the call gave up: the link is handed over as far as anyone can tell
                let line = format!("VPN client link ({}://{host}) handed to Windows; Windows did not answer in time, so the client may have been opened", cfg.handoff_scheme);
                if !self.record_handover(at_open, Some(MAYBE_OPENED), &line)? {
                    // the record line could not be written: the state says so beside the note that the client may have been opened
                    self.put(State::HandedOver, None, Some(format!("{MAYBE_OPENED}; the record could not be written")), None, Some(at_open)).map_err(io(Step::Client))?;
                }
                return Ok(());
            }
            Err(e) => return Err(Fail::at(Step::Client, e)),
        }

        // From here Windows has the link. The state says so first (three tries); whatever goes wrong after (the record, the check) is a
        // note on a handed_over state, never a failure of it.
        let at = self.v.wall();
        let tally = self.tally(b);
        let mut problem: Option<&str> = None;
        if !self.record_handover(at, None, &format!("VPN client link ({}://{host}) handed to Windows{tally}", cfg.handoff_scheme))? {
            problem = Some("the record could not be written");
        }
        if !self.say_or("VPN step check: checking that a cluster machine answers") {
            problem = Some("the record could not be written");
        }
        match self.v.check_cluster() {
            Ok(Checked::NotChecked) => {
                if !self.say_or("VPN reachability not checked (the check is not built yet)") {
                    problem = Some("the record could not be written");
                }
            }
            Err(_) => problem = Some("the reachability check could not run"), // fallback: the link is handed over; the check's failure is shown beside the state
        }
        if let Some(p) = problem {
            self.put(State::HandedOver, None, Some(p.into()), None, Some(at)).map_err(io(Step::Client))?;
        }
        Ok(())
    }

    /// The one place the hand-over is written, for the normal path and for a ShellExecute that did not answer: the state `handed_over`
    /// (`error` is its note, if any; three tries), then the record line. A state that cannot be written is the failure
    /// `STATE_NOT_WRITTEN`; the result is false if the record line could not be written.
    fn record_handover(&mut self, at: UnixSecs, error: Option<&str>, line: &str) -> Result<bool, Fail> {
        let mut tries = 0;
        let wrote = loop {
            tries += 1;
            match self.put(State::HandedOver, None, error.map(str::to_string), None, Some(at)) {
                Ok(()) => break Ok(()),
                Err(e) if tries >= 3 => break Err(e),
                Err(_) => self.v.sleep_ms(200), // fallback: the write is tried again; the third failure is reported
            }
        };
        if let Err(e) = wrote {
            self.say_or(&format!("{STATE_NOT_WRITTEN}: {e}"));
            return Err(Fail::at(Step::Client, STATE_NOT_WRITTEN));
        }
        Ok(self.say_or(line))
    }

    /// A record line after the hand-over: whether it could be written (a failure is shown in the state's error, not as a failed run).
    fn say_or(&mut self, line: &str) -> bool {
        match self.say(line) {
            Ok(()) => true,
            Err(_) => false, // fallback: the record could not be written after the hand-over; the state's error says so
        }
    }
}

/// `vpn run`: the detached worker. Returns the exit code: 0 handed over, or waiting for the user to sign in; 5 failed.
pub fn worker<V: Opener>(v: &mut V, dirs: &Dirs) -> i32 {
    report(worker_inner(v, dirs, Mode::Start, |run, b, c| run.hand_over(b, c)))
}

/// `vpn run-inspect`: the worker of `vpn inspect`. It needs only `VpnPlatform`, so it has no way to hand a link to Windows.
///
/// By construction: `open_handoff` (ShellExecute) is a method of `Opener`, not of `VpnPlatform`, and the inspect worker is generic over
/// `VpnPlatform` alone. The three doc tests below are one proof. The inspect worker takes a platform that has no hand-over method:
///
/// ```
/// use workstation_helper::vpn::{worker_inspect, Dirs, VpnPlatform};
/// fn inspect_with<V: VpnPlatform>(v: &mut V, d: &Dirs) -> i32 {
///     worker_inspect(v, d)
/// }
/// ```
///
/// Code that has only `VpnPlatform` cannot call a hand-over (this does not compile):
///
/// ```compile_fail,E0599
/// use workstation_helper::vpn::VpnPlatform;
/// fn reach<V: VpnPlatform>(v: &mut V) {
///     let _ = v.open_handoff("f5-vpn://x/", std::time::Duration::from_secs(1));
/// }
/// ```
///
/// and the start worker cannot be given a platform that has only `VpnPlatform` (this does not compile either):
///
/// ```compile_fail,E0277
/// use workstation_helper::vpn::{worker, Dirs, VpnPlatform};
/// fn start_with<V: VpnPlatform>(v: &mut V, d: &Dirs) -> i32 {
///     worker(v, d)
/// }
/// ```
///
/// Control for the two failures above: the same call compiles where the bound includes `Opener`:
///
/// ```
/// use workstation_helper::vpn::{worker, Dirs, Opener};
/// fn start_with<V: Opener>(v: &mut V, d: &Dirs) -> i32 {
///     worker(v, d)
/// }
/// fn reach<V: Opener>(v: &mut V) {
///     let _ = v.open_handoff("f5-vpn://x/", std::time::Duration::from_secs(1));
/// }
/// ```
pub fn worker_inspect<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> i32 {
    report(worker_inner(v, dirs, Mode::Inspect, |run, b, c| run.record_shape(b, c)))
}

fn report(r: Result<i32, String>) -> i32 {
    match r {
        Ok(c) => c,
        Err(e) => {
            eprintln!("workstation-helper vpn run: {}", cap(&e));
            5
        }
    }
}

fn worker_inner<V: VpnPlatform, F>(v: &mut V, dirs: &Dirs, mode: Mode, finish: F) -> Result<i32, String>
where
    F: FnOnce(&mut Run<'_, V>, &mut V::B, Caught) -> Result<(), Fail>,
{
    let began = v.mono(); // the run's 300 s start here, before the wait for the lock
    v.wait_run_lock(LOCK_WAIT)?;
    let wall = v.wall();
    let prior = read_state(dirs)?.ok_or("no state file: `vpn run` is started by `vpn start`")?;
    if prior.state != State::Running {
        return Err(format!("the state is {}, not running: `vpn run` is started by `vpn start`", prior.state.name()));
    }
    let rec = open_record(dirs, wall)?;
    let cfg = match std::fs::read_to_string(dirs.config()) {
        Ok(t) => parse_config(&t),
        Err(e) => Err(format!("cannot read {}: {e}", dirs.config().display())),
    };
    let placeholder = Config { chrome: String::new(), start_url: String::new(), button1: String::new(), button2: String::new(), handoff_scheme: String::new(), other_schemes: Vec::new(), handoff_pattern: None, portal_origin: String::new(), signin_origins: Vec::new(), headless: false, inspect_words: Vec::new() };
    let limit = if mode == Mode::Inspect { INSPECT_LIMIT } else { RUN_LIMIT };
    let mut run = Run { v, dirs, cfg: placeholder, rec, run: prior.run, step: Step::Open, began, limit, seen_password: false, signing_in: false, after_button1: false, repeats: 0 };
    let cfg = match cfg {
        Ok(c) => c,
        Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>),
    };
    // inspect never hands over, so the scheme needs no handler for it to run (its handler is read and written to the shape)
    if mode == Mode::Start {
        match run.v.scheme_registered(&cfg.handoff_scheme) {
            Ok(true) => {}
            Ok(false) => return finish_failed(&mut run, Fail::at(Step::Open, format!("Windows has no handler registered for the scheme {}", cfg.handoff_scheme)), None::<&mut V::B>),
            Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>),
        }
    }
    run.cfg = cfg.clone();
    let judged = run.v.policy_entries().and_then(|entries| policy::judge(&entries, &cfg.schemes(), &cfg.hosts()));
    match judged {
        Ok(false) => {}
        Ok(true) => return finish_failed(&mut run, Fail::at(Step::Open, POLICY_REFUSED), None::<&mut V::B>),
        Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>),
    }
    // scrubbed before every launch as well as after: what an earlier run that died left is gone before Chrome sees the profile
    if let Err(e) = profile::wipe(&dirs.profile()) {
        return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>);
    }
    if let Err(e) = profile::prepare(&dirs.profile()) {
        return finish_failed(&mut run, Fail::at(Step::Open, format!("cannot prepare the profile: {e}")), None::<&mut V::B>);
    }
    run.enter(Step::Open, "starting Chrome")?;
    if let Err(e) = write_marker(dirs, 0) {
        return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>);
    }
    if !cfg.headless {
        // a locked or gone screen is read from the session state, before Chrome starts (a headed Chrome cannot be shown or driven there)
        match run.v.screen() {
            Ok(Screen::Usable) => {}
            Ok(Screen::Locked) => return finish_failed(&mut run, Fail::at(Step::Open, SCREEN_LOCKED), None::<&mut V::B>),
            Ok(Screen::Gone) => return finish_failed(&mut run, Fail::at(Step::Open, SCREEN_GONE), None::<&mut V::B>),
            Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, format!("the session state cannot be read: {e}")), None::<&mut V::B>),
        }
    }
    let left = run.left_secs();
    let (mut browser, pid) = match run.v.launch_chrome(&cfg, &dirs.profile(), left) {
        Ok(x) => x,
        Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, format!("cannot start Chrome: {e}")), None::<&mut V::B>),
    };
    if let Err(e) = write_marker(dirs, pid) {
        return finish_failed(&mut run, Fail::at(Step::Open, e), Some(&mut browser));
    }
    run.say(&format!("VPN Chrome started (process {pid})"))?;
    match run.drive_to_link(&mut browser) {
        Ok(Reached::Link(c)) => match finish(&mut run, &mut browser, c) {
            Ok(()) => {
                if let Err(e) = browser.close() {
                    let w = run.v.wall();
                    note_problem(&mut run.rec, w, &format!("VPN Chrome: {e}"))?;
                }
                run.wipe(&mut browser)?;
                Ok(0)
            }
            Err(f) => finish_failed(&mut run, f, Some(&mut browser)),
        },
        Ok(Reached::SignIn(step)) => {
            run.put_sign_in(step, None, true)?;
            let tally = run.tally(&browser);
            run.say(&format!("VPN sign-in needed at the PC: the VPN page asked for a password{tally}; Chrome is left open until the run's time ends"))?;
            // Chrome ends when its pipe closes: the worker stays until the user closes Chrome, or the run's time ends (then Chrome is closed)
            let left = run.left_secs();
            if !browser.wait_closed(left) {
                run.say("VPN sign-in: the run's time ended; Chrome is closed")?;
                if let Err(e) = browser.close() {
                    let w = run.v.wall();
                    note_problem(&mut run.rec, w, &format!("VPN Chrome: {e}"))?;
                }
            }
            run.wipe(&mut browser)?;
            // the run is over: the state stays `sign_in_needed`, no longer waiting (a later status must not take it for a lost worker)
            run.put_sign_in(step, None, false)?;
            Ok(0)
        }
        Err(f) => finish_failed(&mut run, f, Some(&mut browser)),
    }
}

fn finish_failed<V: VpnPlatform>(run: &mut Run<'_, V>, f: Fail, browser: Option<&mut impl Browser>) -> Result<i32, String> {
    let tally = match browser.as_ref() {
        Some(b) => run.tally(&**b),
        None => String::new(), // fallback: Chrome never started, so nothing was lost under it
    };
    if run.signing_in {
        // a password is asked for now: the state says so, whatever ended the run
        run.put_sign_in(f.step, Some(f.error.clone()), false)?;
    } else {
        // a frame from another site (or a sandboxed one) on the VPN page: the user is told what to do instead
        let do_ = (f.error == crate::cdp::FAULT_FOREIGN).then(|| FRAME_DO.to_string());
        run.put(State::Failed, Some(f.step), Some(f.error.clone()), do_, None)?;
    }
    run.say(&format!("VPN failed at step {}: {}{tally}", f.step.name(), f.error))?;
    if let Some(b) = browser {
        if let Err(e) = b.close() {
            let w = run.v.wall();
            note_problem(&mut run.rec, w, &format!("VPN Chrome: {e}"))?;
        }
        run.wipe(b)?;
    }
    Ok(5)
}

/// After a panic in the worker: the state says failed, so the next start is not left waiting on a run that is gone.
pub fn record_panic(dirs: &Dirs, wall: UnixSecs, why: &str) -> Result<(), String> {
    let prior = read_state(dirs)?.unwrap_or_else(Status::idle); // fallback: a panic with no readable state still writes a failed one, with run 0
    write_state(dirs, &Status { state: State::Failed, step: prior.step, since: wall, handed_over_at: None, ends_at: None, error: Some(format!("the worker stopped after an internal error ({})", cap(why))), do_: None, run: prior.run, waiting: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::Arrival;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const PORTAL: &str = "https://portal.test";
    const SIGNIN: &str = "https://signin.test";

    /// What runs with the profile folder when the fake launches Chrome.
    type LaunchHook = Box<dyn Fn(&Path)>;

    /// What the fake page shows, by the fake clock's second.
    struct Page {
        /// The answer of `Storage.getCookies` the fake gives.
        cookies: Option<Json>,
        password_at: Option<u64>,
        /// The password field is gone from this second (the sign-in was done).
        password_until: Option<u64>,
        button1_at: Option<u64>,
        button2_at: Option<u64>,
        link_at: Option<u64>,
        /// `handoff_url` fails with this text (a fault the page's events showed).
        handoff_error: Option<String>,
        link: String,
        arrival: Arrival,
        origin: String,
        /// Chrome does not end (the handle still shows it running).
        chrome_stays: bool,
        /// Looking for a button panics: a worker that dies after the launch.
        panic_on_click: bool,
        /// What `frame_report` gives.
        frames: Vec<Vec<FrameKind>>,
        /// The main frame is on this origin from this second.
        moves_to: Option<(u64, String)>,
        /// The link was asked for from the portal's document and is kept in Chrome's events, whatever the page shows afterwards.
        link_sticks: bool,
        /// The page asked for the link by itself from this second, with no button pressed.
        early_link_at: Option<u64>,
        cert_error_at: Option<u64>,
        /// From this second Chrome's events show a fault (a second window, a commit off the sites), as this fixed text.
        stray_at: Option<(u64, String)>,
        /// The origins the run told the browser (the portal's, then the allowed ones), and what had been pressed when guarding began.
        known: Option<(String, Vec<String>)>,
        guarded_after_presses: Option<usize>,
        pressed: Vec<(String, String)>,
        /// The next presses give these answers, first first (then they act as the page is: pressed on the portal, not there elsewhere).
        press_script: Vec<Press>,
        /// Every press asked for, in order, whatever came of it.
        press_calls: Vec<String>,
        /// The next looks (button, password) find the page changed under them.
        lose_looks: u32,
        /// How many looks and presses were lost so far.
        lost: u32,
        /// The widest `left_secs` a launch was given.
        launched_with: Option<u64>,
        closed: bool,
        waited_closed: bool,
        navigated: Vec<String>,
    }

    impl Default for Page {
        fn default() -> Page {
            Page {
                cookies: None,
                password_at: None,
                button1_at: Some(1),
                button2_at: Some(2),
                link_at: Some(2),
                handoff_error: None,
                link: "f5-vpn-test://vpn.test/?session=SECRET-LINK".into(),
                arrival: Arrival::Direct,
                origin: PORTAL.into(),
                moves_to: None,
                link_sticks: false,
                early_link_at: None,
                password_until: None,
                cert_error_at: None,
                stray_at: None,
                known: None,
                guarded_after_presses: None,
                pressed: Vec::new(),
                press_script: Vec::new(),
                press_calls: Vec::new(),
                lose_looks: 0,
                lost: 0,
                launched_with: None,
                closed: false,
                waited_closed: false,
                navigated: Vec::new(),
                frames: Vec::new(),
                chrome_stays: false,
                panic_on_click: false,
            }
        }
    }

    struct FakeB {
        page: Rc<RefCell<Page>>,
        t: Rc<Cell<u64>>,
        seen_link: bool,
    }

    impl FakeB {
        /// A look that the page changed under, if the page is scripted to.
        fn looks_lost(&self) -> bool {
            let mut p = self.page.borrow_mut();
            if p.lose_looks > 0 {
                p.lose_looks -= 1;
                p.lost += 1;
                return true;
            }
            false
        }

        fn origin(&self) -> String {
            let p = self.page.borrow();
            match &p.moves_to {
                Some((at, o)) if self.t.get() >= *at => o.clone(),
                _ => p.origin.clone(),
            }
        }
    }

    impl Browser for FakeB {
        fn navigate(&mut self, url: &str) -> Result<(), String> {
            self.page.borrow_mut().navigated.push(url.into());
            Ok(())
        }
        fn page_look(&mut self) -> Result<PageLook, String> {
            if self.looks_lost() {
                return Ok(PageLook { origin: self.origin(), password: false });
            }
            Ok(PageLook { origin: self.origin(), password: self.page.borrow().password_at.is_some_and(|a| self.t.get() >= a && self.page.borrow().password_until.is_none_or(|u| self.t.get() < u)) })
        }
        fn button_visible(&mut self, text: &str, origin: &str) -> Result<bool, String> {
            assert!(!self.page.borrow().panic_on_click, "test panic");
            if self.looks_lost() || self.origin() != origin {
                return Ok(false);
            }
            let p = self.page.borrow();
            let at = if text == "Tunnel" { p.button1_at } else { p.button2_at };
            Ok(at.is_some_and(|a| self.t.get() >= a))
        }
        fn press(&mut self, text: &str, origin: &str) -> Result<Press, String> {
            if self.origin() != origin {
                return Ok(Press::NotThere);
            }
            let o = self.origin();
            let mut p = self.page.borrow_mut();
            p.press_calls.push(text.into());
            if !p.press_script.is_empty() {
                let next = p.press_script.remove(0);
                if next == Press::Lost {
                    // the click may have happened: the page changed before the script could say so
                    p.lost += 1;
                    p.pressed.push((text.into(), o));
                    return Ok(Press::Lost);
                }
                if next == Press::NotThere {
                    return Ok(Press::NotThere);
                }
            }
            p.pressed.push((text.into(), o));
            Ok(Press::Pressed)
        }
        fn dropped_events(&self) -> u32 {
            0
        }
        fn cookie_report(&mut self, now: i64) -> Result<crate::cdp::CookieReport, String> {
            Ok(self.page.borrow().cookies.clone().map_or_else(Default::default, |c| crate::cdp::cookie_report(&c, now, PORTAL, &[SIGNIN.to_string()])))
        }
        fn counts(&self) -> crate::cdp::Counts {
            crate::cdp::Counts { links_before_button_1: u32::from(self.page.borrow().early_link_at.is_some_and(|a| self.t.get() >= a)), ..Default::default() }
        }
        fn lost_contexts(&self) -> u32 {
            self.page.borrow().lost
        }
        fn know_origins(&mut self, portal: &str, allowed: &[String]) -> Result<(), String> {
            self.page.borrow_mut().known = Some((portal.to_string(), allowed.to_vec()));
            Ok(())
        }
        fn guard_navigation(&mut self) -> Result<(), String> {
            let mut p = self.page.borrow_mut();
            let n = p.pressed.len();
            p.guarded_after_presses = Some(n);
            Ok(())
        }
        fn stray(&mut self) -> Result<Option<String>, String> {
            Ok(self.page.borrow().stray_at.as_ref().filter(|(a, _)| self.t.get() >= *a).map(|(_, w)| w.clone()))
        }
        fn forget_navigations(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn early_link(&mut self) -> Result<bool, String> {
            let p = self.page.borrow();
            Ok(p.early_link_at.is_some_and(|a| self.t.get() >= a))
        }
        fn handoff_url(&mut self, origin: &str) -> Result<Option<Caught>, String> {
            let p = self.page.borrow();
            if let Some(e) = &p.handoff_error {
                return Err(e.clone());
            }
            let ready = p.link_at.is_some_and(|a| self.t.get() >= a) && p.pressed.iter().any(|(x, _)| x == "Start") && (self.origin() == origin || p.link_sticks);
            if ready && !self.seen_link {
                self.seen_link = true;
                return Ok(Some(Caught { url: p.link.clone(), how: p.arrival }));
            }
            Ok(None)
        }
        fn security_fault(&mut self) -> Result<bool, String> {
            Ok(self.page.borrow().cert_error_at.is_some_and(|a| self.t.get() >= a))
        }
        fn close(&mut self) -> Result<(), String> {
            self.page.borrow_mut().closed = true;
            Ok(())
        }
        fn wait_closed(&mut self, _: u64) -> bool {
            self.page.borrow_mut().waited_closed = true;
            true
        }
        fn ended(&mut self) -> Result<bool, String> {
            Ok(!self.page.borrow().chrome_stays && (self.page.borrow().closed || self.page.borrow().waited_closed))
        }
        fn frame_report(&mut self) -> Result<Vec<Vec<FrameKind>>, String> {
            Ok(self.page.borrow().frames.clone())
        }
    }

    struct Fake {
        wall: Rc<Cell<i64>>,
        t: Rc<Cell<u64>>,
        page: Rc<RefCell<Page>>,
        lock_free: bool,
        /// The first this many tries of the run lock find it held (a `vpn status` poll holding it for a moment).
        lock_busy_tries: u32,
        lock_tries: u32,
        /// Called at each try of the run lock, with the number of the try.
        on_lock_try: Option<Box<dyn FnMut(u32)>>,
        spawned: u32,
        spawn_fails: bool,
        chrome_fails: bool,
        /// The session state the fake reports.
        screen: Screen,
        /// Runs with the profile folder when Chrome is launched: what the page leaves in it.
        on_launch: Option<LaunchHook>,
        registered: bool,
        alive: Vec<u32>,
        opened: Rc<RefCell<Vec<String>>>,
        ms: u64,
        /// When the link is handed over, this record file is replaced by a folder, so that the next write to it fails.
        break_record: Option<PathBuf>,
        /// The handler's command line in the registry.
        command: Option<String>,
        /// The limit each `open_handoff` was given.
        open_limits: Vec<std::time::Duration>,
        /// `open_handoff` fails with this text.
        open_error: Option<String>,
        /// When the link is handed over, this state file is replaced by a folder, so that every write of the state fails.
        break_state: Option<PathBuf>,
        /// A Chrome policy names the scheme.
        policy: bool,
        /// More policy values the registry holds.
        policy_values: Vec<policy::Entry>,
        /// The mode of each worker started.
        modes: Vec<Mode>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                wall: Rc::new(Cell::new(1_800_000_000)),
                t: Rc::new(Cell::new(0)),
                page: Rc::new(RefCell::new(Page::default())),
                lock_free: true,
                lock_busy_tries: 0,
                lock_tries: 0,
                on_lock_try: None,
                spawned: 0,
                spawn_fails: false,
                chrome_fails: false,
                screen: Screen::Usable,
                on_launch: None,
                registered: true,
                alive: Vec::new(),
                opened: Rc::new(RefCell::new(Vec::new())),
                ms: 0,
                break_record: None,
                command: Some(r#""C:\f5\f5vpn.exe" "%1""#.into()),
                policy: false,
                policy_values: Vec::new(),
                open_limits: Vec::new(),
                open_error: None,
                break_state: None,
                modes: Vec::new(),
            }
        }
    }

    impl VpnPlatform for Fake {
        type B = FakeB;
        fn wall(&self) -> UnixSecs {
            self.wall.get()
        }
        fn mono(&self) -> Mono {
            Mono::at(self.t.get())
        }
        fn sleep_ms(&mut self, ms: u64) {
            // the fake clock follows the sleeps: whole seconds on the monotonic clock, the wall clock moves with it
            self.ms += ms;
            self.wall.set(self.wall.get() + (self.ms / 1000 - self.t.get()) as i64);
            self.t.set(self.ms / 1000);
        }
        fn pid(&self) -> u32 {
            777
        }
        fn pid_alive(&mut self, pid: u32) -> Result<bool, String> {
            Ok(self.alive.contains(&pid))
        }
        fn try_run_lock(&mut self) -> Result<bool, String> {
            self.lock_tries += 1;
            if let Some(hook) = self.on_lock_try.as_mut() {
                // forced interleaving: something else happens between the caller's earlier read and this lock
                hook(self.lock_tries);
            }
            Ok(self.lock_free && self.lock_tries > self.lock_busy_tries)
        }
        fn wait_run_lock(&mut self, _: u64) -> Result<(), String> {
            Ok(())
        }
        fn spawn_worker(&mut self, mode: Mode) -> Result<u32, String> {
            self.modes.push(mode);
            if self.spawn_fails {
                return Err("no such file".into());
            }
            self.spawned += 1;
            Ok(999)
        }
        fn scheme_registered(&mut self, _: &str) -> Result<bool, String> {
            Ok(self.registered)
        }
        fn screen(&mut self) -> Result<Screen, String> {
            Ok(self.screen)
        }
        fn release_run_lock(&mut self) {}
        fn launch_chrome(&mut self, _: &Config, profile: &Path, left_secs: u64) -> Result<(FakeB, u32), String> {
            if self.chrome_fails {
                return Err("chrome.exe not found".into());
            }
            if let Some(h) = &self.on_launch {
                h(profile);
            }
            self.page.borrow_mut().launched_with = Some(left_secs);
            Ok((FakeB { page: self.page.clone(), t: self.t.clone(), seen_link: false }, 1234))
        }
        fn scheme_command(&mut self, _: &str) -> Result<Option<Found>, String> {
            Ok(self.command.clone().map(|command| Found { command, source: "HKCR" }))
        }
        fn policy_entries(&mut self) -> Result<Vec<policy::Entry>, String> {
            let mut v = self.policy_values.clone();
            if self.policy {
                v.push(policy::Entry { place: "HKCU Chrome".into(), policy: "AutoLaunchProtocolsFromOrigins".into(), form: policy::Form::One, text: r#"[{"allowed_origins":["*"],"protocol":"f5-vpn-test"}]"#.into() });
            }
            Ok(v)
        }
        fn check_cluster(&mut self) -> Result<Checked, String> {
            Ok(Checked::NotChecked)
        }
    }

    impl Opener for Fake {
        fn open_handoff(&mut self, url: &str, limit: std::time::Duration) -> Result<(), String> {
            self.open_limits.push(limit);
            if let Some(p) = &self.break_state {
                std::fs::remove_file(p).unwrap();
                std::fs::create_dir(p).unwrap();
            }
            if let Some(p) = &self.break_record {
                std::fs::remove_file(p).unwrap();
                std::fs::create_dir(p).unwrap();
            }
            if let Some(e) = &self.open_error {
                return Err(e.clone());
            }
            self.opened.borrow_mut().push(url.into());
            Ok(())
        }
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const CFG: &str = "chrome = 'C:\\x\\chrome.exe'\nstart_url = \"https://vpn.example.invalid/\"\nbutton1 = \"Tunnel\"\nbutton2 = \"Start\"\nhandoff_scheme = \"f5-vpn-test\"\nhandoff_pattern = \"f5-vpn-test://vpn.test/?session=[token:1-32]\"\nportal_origin = \"https://portal.test\"\nsignin_origins = [\"https://signin.test\"]\n";

    fn scratch(name: &str) -> Dirs {
        let d = std::env::temp_dir().join(format!("winhelp-vpn-{name}-{}", std::process::id()));
        if d.exists() {
            std::fs::remove_dir_all(&d).unwrap();
        }
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("vpn.toml"), CFG).unwrap();
        Dirs { root: d }
    }

    /// A token file written `age` seconds before the fake's wall time.
    fn put_token(dirs: &Dirs, content: &str, wall: i64, age: i64) {
        std::fs::write(dirs.token(), content).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(dirs.token()).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs((wall - age) as u64)).unwrap();
    }

    fn all_text(dirs: &Dirs) -> String {
        fn walk(p: &Path, out: &mut String) {
            for e in std::fs::read_dir(p).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push_str(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
                    out.push('\n');
                }
            }
        }
        let mut s = String::new();
        walk(&dirs.root, &mut s);
        s
    }

    fn do_start(f: &mut Fake, d: &Dirs) -> Outcome {
        put_token(d, TOKEN, f.wall(), 1);
        start(f, d, TOKEN)
    }

    fn cfg() -> Config {
        parse_config(CFG).unwrap()
    }

    // ---- the first slice's rules ----

    #[test]
    fn token_wrong_is_refused_and_never_written() {
        let d = scratch("wrong");
        let mut f = Fake::new();
        let wrong = "ffffffffffffffffffffffffffffffff";
        put_token(&d, TOKEN, f.wall(), 1);
        let o = start(&mut f, &d, wrong);
        assert_eq!(o.code, 3);
        assert_eq!(o.status.state, State::Refused);
        assert!(o.status.error.as_deref().unwrap().contains("does not match"));
        assert_eq!(f.spawned, 0);
        let all = all_text(&d);
        assert!(!all.contains(wrong) && !all.contains(TOKEN), "a token was written: {all}");
        assert!(!o.status.line().contains(wrong) && !o.status.line().contains(TOKEN));
    }

    #[test]
    fn token_missing_is_refused() {
        let d = scratch("missing");
        let mut f = Fake::new();
        let o = start(&mut f, &d, TOKEN);
        assert_eq!(o.code, 3);
        assert!(o.status.error.unwrap().contains("no token file"));
        assert_eq!(f.spawned, 0);
    }

    #[test]
    fn token_stale_is_refused_and_deleted() {
        let d = scratch("stale");
        let mut f = Fake::new();
        put_token(&d, TOKEN, f.wall(), TOKEN_MAX_AGE);
        let o = start(&mut f, &d, TOKEN);
        assert_eq!(o.code, 3);
        assert!(o.status.error.unwrap().contains("stale"));
        assert!(!d.token().exists(), "read, so deleted");
        // 29 s old is still good
        let d = scratch("fresh");
        put_token(&d, TOKEN, f.wall(), TOKEN_MAX_AGE - 1);
        assert_eq!(start(&mut f, &d, TOKEN).code, 0);
    }

    #[test]
    fn token_dated_in_the_future_is_refused() {
        let d = scratch("future");
        let mut f = Fake::new();
        put_token(&d, TOKEN, f.wall(), -5);
        let o = start(&mut f, &d, TOKEN);
        assert_eq!(o.code, 3);
        assert!(o.status.error.unwrap().contains("future"));
    }

    #[test]
    fn token_is_used_once() {
        let d = scratch("once");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert!(!d.token().exists(), "the file is deleted once read");
        let o = start(&mut f, &d, TOKEN);
        assert_eq!(o.code, 3, "{o:?}");
        assert!(o.status.error.unwrap().contains("no token file"));
        assert_eq!(f.spawned, 1);
    }

    #[test]
    fn a_bad_token_argument_is_an_error_not_a_refusal() {
        let d = scratch("badarg");
        let mut f = Fake::new();
        put_token(&d, TOKEN, f.wall(), 1);
        for bad in ["", "xyz", "0123"] {
            assert_eq!(start(&mut f, &d, bad).code, 5);
        }
        assert!(d.token().exists(), "a malformed argument does not use up the file");
    }

    #[test]
    fn success_counts_the_run_records_and_spawns_once() {
        let d = scratch("ok");
        let mut f = Fake::new();
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 0);
        assert_eq!((o.status.state, o.status.step, o.status.run), (State::Running, Some(Step::Open), 1));
        assert_eq!(f.spawned, 1);
        assert_eq!(read_state(&d).unwrap().unwrap(), o.status);
        let rec = Record::open(d.record()).unwrap();
        assert!(rec.all().iter().any(|e| e.kind == Kind::Vpn && e.text() == "VPN sign-in started (run 1)"), "{:?}", rec.all());
        // the gap file keeps the start's wall time, its pid and the worker's
        assert_eq!(read_gap(&d).unwrap().unwrap(), Gap { wall: f.wall(), pid: 777, reached_okta: false, worker: 999 });
        // the next start, after the gap, is run 2 (the first run's worker is gone)
        f.wall.set(f.wall() + GAP_SECS);
        assert_eq!(do_start(&mut f, &d).status.run, 2);
    }

    #[test]
    fn a_busy_run_prints_running_and_changes_nothing() {
        let d = scratch("busy");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        let before = std::fs::read(d.state()).unwrap();
        let gap = std::fs::read(d.gap()).unwrap();
        f.lock_free = false;
        f.wall.set(f.wall() + 5);
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.state), (0, State::Running));
        assert_eq!(std::fs::read(d.state()).unwrap(), before, "state unchanged");
        assert_eq!(std::fs::read(d.gap()).unwrap(), gap);
        assert_eq!(f.spawned, 1, "no second worker");
    }

    #[test]
    fn the_gap_refuses_then_allows_and_leaves_the_state_alone() {
        let d = scratch("gap");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        let g = read_gap(&d).unwrap().unwrap();
        write_gap(&d, &Gap { reached_okta: true, ..g }).unwrap();
        write_state(&d, &Status { state: State::HandedOver, step: None, since: f.wall(), handed_over_at: Some(f.wall()), ends_at: Some(f.wall() + 36000), error: None, do_: None, run: 1, waiting: false }).unwrap();
        let before = std::fs::read(d.state()).unwrap();
        f.wall.set(f.wall() + 100);
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 4);
        assert_eq!(o.status.error.as_deref(), Some("next start allowed in 500 s"));
        assert_eq!(std::fs::read(d.state()).unwrap(), before, "state unchanged");
        assert_eq!(f.spawned, 1);
        f.wall.set(f.wall() + 499);
        assert_eq!(do_start(&mut f, &d).code, 4);
        f.wall.set(f.wall() + 1);
        assert_eq!(do_start(&mut f, &d).code, 0);
    }

    /// Away 2: the session state decides (Windows' own numbers), never a timeout.
    #[test]
    fn the_screen_is_read_from_the_session_state() {
        assert_eq!(screen_of(2, 0, 1), Screen::Usable, "active, unlocked");
        assert_eq!(screen_of(2, 0, 0), Screen::Locked, "active, locked");
        assert_eq!(screen_of(2, 4, 1), Screen::Gone, "WTSDisconnected is 4");
        assert_eq!(screen_of(2, 1, 1), Screen::Gone, "WTSConnected, not active");
        assert_eq!(screen_of(0, 0, 1), Screen::Gone, "the services session has no screen");
        assert_eq!(screen_of(2, 0, -1), Screen::Usable, "an unknown lock flag is not a lock (a run on a locked screen would then fail in Chrome's own way)");
    }

    #[test]
    fn a_locked_or_gone_screen_ends_the_run_at_once_with_its_own_text_and_no_wait() {
        for (name, screen, text) in [("locked", Screen::Locked, SCREEN_LOCKED), ("gone", Screen::Gone, SCREEN_GONE)] {
            let d = scratch(&format!("screen-{name}"));
            let mut f = Fake::new();
            f.screen = screen;
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 5);
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!((s.state, s.step, s.error.as_deref()), (State::Failed, Some(Step::Open), Some(text)), "{name}");
            assert!(f.page.borrow().launched_with.is_none(), "{name}: Chrome was not started");
            f.wall.set(f.wall() + 1);
            assert_eq!(do_start(&mut f, &d).code, 0, "{name}: nothing happened, so no wait");
        }
    }

    /// Away 1: inspect records whether a password was asked and the cookies as counts; no name, value or domain reaches the shape file.
    #[test]
    fn inspect_records_the_password_and_the_cookie_classes_and_no_name_value_or_domain() {
        let d = scratch("cookies");
        std::fs::write(d.config(), INSPECT_CFG).unwrap();
        let mut f = Fake::new();
        // expiry: now + 3.5 days and now + 40.5 days (the expected whole days, 3 and 40, come from this arithmetic, not from the code)
        let now = f.wall() as f64;
        let c = |name: &str, dom: &str, exp: f64, session: bool| {
            Json::Obj(vec![("name".into(), Json::str(name)), ("value".into(), Json::str("VALUESECRET")), ("domain".into(), Json::str(dom)), ("expires".into(), Json::Num(exp)), ("session".into(), Json::Bool(session))])
        };
        f.page.borrow_mut().cookies = Some(Json::Obj(vec![(
            "cookies".into(),
            Json::Arr(vec![
                c("NAMESECRET1", ".portal.test", now + 3.5 * 86400.0, false),
                c("NAMESECRET2", "signin.test", now + 40.5 * 86400.0, false),
                c("NAMESECRET3", "elsewhere.example", now + 86400.0 * 0.5, false),
                c("NAMESECRET4", "portal.test", -1.0, true),
                c("NAMESECRET5", "portal.test", -1.0, true),
            ]),
        )]));
        {
            let mut p = f.page.borrow_mut();
            p.origin = SIGNIN.into();
            p.password_at = Some(1);
            p.password_until = Some(3);
            p.moves_to = Some((3, PORTAL.into()));
        }
        assert_eq!(inspect_start(&mut f, &d).code, 0);
        assert_eq!(worker_inspect(&mut f, &d), 0);
        let shape = std::fs::read_to_string(d.shape()).unwrap();
        for secret in ["NAMESECRET", "VALUESECRET", "portal.test", "signin.test", "elsewhere.example"] {
            assert!(!shape.contains(secret), "{secret} reached the shape file: {shape}");
        }
        let j = json::parse(&shape).unwrap();
        let ck = j.get("cookies").unwrap();
        assert_eq!(ck.get("session").unwrap().as_i64(), Some(2));
        assert_eq!(ck.get("dated_total").unwrap().as_i64(), Some(3));
        let Some(Json::Arr(dated)) = ck.get("dated") else { panic!("{shape}") };
        let got: Vec<(i64, String)> = dated.iter().map(|x| (x.get("days_left").unwrap().as_i64().unwrap(), x.get("host").unwrap().as_str().unwrap().to_string())).collect();
        assert_eq!(got, vec![(3, "portal host".to_string()), (40, "sign-in host".to_string()), (0, "other host".to_string())]);
        assert_eq!(j.get("password_asked").unwrap().as_bool(), Some(true));
    }

    #[test]
    fn a_run_that_failed_before_okta_leaves_no_wait() {
        let d = scratch("early");
        let mut f = Fake::new();
        f.chrome_fails = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(read_state(&d).unwrap().unwrap().step, Some(Step::Open));
        f.wall.set(f.wall() + 1);
        assert_eq!(do_start(&mut f, &d).code, 0, "no 10 minute wait after a failure at open");
    }

    #[test]
    fn a_run_that_failed_at_okta_keeps_the_wait() {
        let d = scratch("late");
        let mut f = Fake::new();
        f.page.borrow_mut().button1_at = None;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(read_state(&d).unwrap().unwrap().step, Some(Step::Okta));
        f.wall.set(f.wall() + 1);
        assert_eq!(do_start(&mut f, &d).code, 4);
    }

    #[test]
    fn a_clock_set_back_restarts_the_wait_from_now() {
        let g = |wall| Gap { wall, pid: 1, reached_okta: true, worker: 0 };
        assert_eq!(gap_verdict(Some(g(1000)), 900), Verdict::ClockWentBack);
        assert_eq!(gap_verdict(Some(g(1000)), 1599), Verdict::Wait(1));
        assert_eq!(gap_verdict(Some(g(1000)), 1600), Verdict::Allowed);
        assert_eq!(gap_verdict(None, 5), Verdict::Allowed);
        let d = scratch("back");
        let mut f = Fake::new();
        let w = f.wall();
        write_gap(&d, &g(w + 100_000)).unwrap();
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 4);
        assert_eq!(o.status.error.as_deref(), Some("next start allowed in 600 s"));
        assert_eq!(read_gap(&d).unwrap().unwrap().wall, w, "re-anchored at the time seen, so no lockout for years");
        f.wall.set(w + 600);
        assert_eq!(do_start(&mut f, &d).code, 0);
    }

    #[test]
    fn a_worker_that_cannot_be_started_is_a_failure_at_open() {
        let d = scratch("nospawn");
        let mut f = Fake::new();
        f.spawn_fails = true;
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Open)));
        assert!(s.error.unwrap().contains("cannot start the worker"));
    }

    #[test]
    fn the_whole_run_hands_the_link_to_windows_and_closes_chrome() {
        let d = scratch("full");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::HandedOver);
        let c = s.handed_over_at.unwrap();
        assert_eq!(s.ends_at, Some(c + 36000));
        assert_eq!((s.step, s.error, s.do_, s.run), (None, None, None, 1));
        let p = f.page.borrow();
        assert_eq!(p.pressed.iter().map(|(t, o)| (t.as_str(), o.as_str())).collect::<Vec<_>>(), [("Tunnel", PORTAL), ("Start", PORTAL)]);
        assert_eq!(p.navigated, ["https://vpn.example.invalid/"]);
        assert!(p.closed && !p.waited_closed);
        assert_eq!(*f.opened.borrow(), ["f5-vpn-test://vpn.test/?session=SECRET-LINK"]);
        let all = all_text(&d);
        assert!(!all.contains("SECRET-LINK") && !all.contains("session=SECRET"), "the link is not kept: {all}");
        assert!(all.contains("(f5-vpn-test://vpn.test) handed to Windows"), "its host, from the list, is: {all}");
        let rec = Record::open(d.record()).unwrap();
        let texts: Vec<String> = rec.all().iter().map(|e| e.text()).collect();
        for step in ["open", "okta", "tunnel", "start", "client", "check"] {
            assert!(texts.iter().any(|t| t.starts_with(&format!("VPN step {step}:"))), "{step} in {texts:?}");
        }
        assert!(texts.iter().any(|t| t.contains("not checked")), "the check is a stub: {texts:?}");
        assert!(read_gap(&d).unwrap().unwrap().reached_okta);
        assert!(!all.contains(TOKEN));
    }

    #[test]
    fn a_password_field_stops_the_run_as_sign_in_needed_and_leaves_chrome_open() {
        for (name, at) in [("pw-at-start", 0u64), ("pw-after-button1", 3)] {
            let d = scratch(name);
            let mut f = Fake::new();
            f.page.borrow_mut().password_at = Some(at);
            if at > 0 {
                f.page.borrow_mut().button2_at = Some(5); // the page asks for the password while the second button is awaited
            }
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 0);
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!(s.state, State::SignInNeeded, "{name}");
            assert_eq!(s.do_.as_deref(), Some(SIGN_IN_DO));
            let p = f.page.borrow();
            assert!(!p.closed, "Chrome is left open");
            assert!(p.waited_closed);
            assert!(!p.pressed.iter().any(|(t, _)| t == "Start"), "no press after the password field showed: {:?}", p.pressed);
            assert!(f.opened.borrow().is_empty());
        }
    }

    #[test]
    fn okta_times_out_after_300_s_as_failed_at_okta() {
        let d = scratch("timeout");
        let mut f = Fake::new();
        f.page.borrow_mut().button1_at = Some(299);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0, "a button at 299 s is in time");
        let d = scratch("timeout2");
        let mut f = Fake::new();
        f.page.borrow_mut().button1_at = Some(301);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Okta)));
        assert!(s.error.unwrap().contains("timed out after 300 s"));
        assert!(f.page.borrow().closed, "Chrome is closed on a failure");
        assert!(f.t.get() >= 300 && f.t.get() < 310, "the fake clock read {} s", f.t.get());
    }

    #[test]
    fn a_missing_config_is_a_failure_at_open_that_names_the_file() {
        let d = scratch("noconfig");
        std::fs::remove_file(d.config()).unwrap();
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Open)));
        assert!(s.error.unwrap().contains("vpn.toml"));
    }

    #[test]
    fn the_state_json_always_has_every_field() {
        let keys = ["state", "step", "since", "handed_over_at", "ends_at", "error", "do", "run", "waiting"];
        let mut all = vec![Status::idle()];
        for s in State::ALL {
            for st in Step::ALL {
                all.push(Status { state: s, step: Some(st), since: 5, handed_over_at: Some(7), ends_at: Some(36007), error: Some("e \"x\"".into()), do_: Some("d".into()), run: 3, waiting: false });
            }
            all.push(Status { state: s, step: None, since: 5, handed_over_at: None, ends_at: None, error: None, do_: None, run: 0, waiting: false });
        }
        for s in all {
            let line = s.line();
            assert!(!line.contains('\n'));
            let j = json::parse(&line).unwrap();
            let Json::Obj(m) = &j else { panic!("not an object") };
            assert_eq!(m.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), keys, "{line}");
            assert_eq!(Status::from_json(&line).unwrap(), s);
        }
        assert!(Status::from_json(r#"{"state":"idle","step":null,"since":0,"handed_over_at":null,"ends_at":null,"error":null,"do":null}"#).unwrap_err().contains("\"run\""));
        assert!(Status::from_json(r#"{"state":"weird","step":null,"since":0,"handed_over_at":null,"ends_at":null,"error":null,"do":null,"run":0}"#).is_err());
        assert!(Status::from_json(r#"{"state":"connected","step":null,"since":0,"handed_over_at":null,"ends_at":null,"error":null,"do":null,"run":0}"#).is_err(), "the old name is gone");
    }

    #[test]
    fn status_reads_the_file_and_fails_only_when_it_cannot() {
        let d = scratch("status");
        let mut f = Fake::new();
        assert_eq!(status(&mut f, &d).unwrap(), Status::idle(), "no file is idle");
        assert!(!d.state().exists(), "status writes nothing");
        std::fs::write(d.state(), "not json").unwrap();
        assert!(status(&mut f, &d).unwrap_err().contains("vpn-state.json"));
        let s = Status { state: State::HandedOver, step: None, since: 9, handed_over_at: Some(9), ends_at: Some(36009), error: None, do_: None, run: 4, waiting: false };
        write_state(&d, &s).unwrap();
        assert_eq!(status(&mut f, &d).unwrap(), s);
    }

    #[test]
    fn a_state_file_that_cannot_be_read_is_set_aside_by_a_start() {
        let d = scratch("damaged");
        std::fs::write(d.state(), "garbage").unwrap();
        let mut f = Fake::new();
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.run), (0, 1));
        assert_eq!(std::fs::read_dir(&d.root).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("damaged")).count(), 1);
    }

    #[test]
    fn the_worker_refuses_to_run_without_a_start() {
        let d = scratch("nostart");
        let mut f = Fake::new();
        assert_eq!(worker(&mut f, &d), 5);
        write_state(&d, &Status { state: State::Idle, ..Status::idle() }).unwrap();
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(f.opened.borrow().len(), 0);
    }

    // ---- review 1: the page is hostile ----

    /// Fault 1 and review 2 fault 2, now by the pattern (`pattern.rs` has the matching tests): a link outside it is never handed over, and
    /// with no pattern every link is refused.
    #[test]
    fn a_link_outside_the_pattern_is_never_handed_over() {
        for (link, pattern, why) in [
            ("f5-vpn-test:x\" /injected \"arg two", Some("f5-vpn-test://vpn.test/?session=[token:1-32]"), "not accepted"),
            ("f5-vpn-test://attacker.example/?session=ABC", Some("f5-vpn-test://vpn.test/?session=[token:1-32]"), "not accepted"),
            ("f5-vpn-test://vpn.test/?session=ABC&extra=1", Some("f5-vpn-test://vpn.test/?session=[token:1-32]"), "not accepted"),
            ("f5-vpn-test://vpn.test/?session=ABC", None, "no handoff_pattern"),
        ] {
            let d = scratch("pattern-refuses");
            let text = match pattern {
                Some(p) => CFG.replace("handoff_pattern = \"f5-vpn-test://vpn.test/?session=[token:1-32]\"\n", &format!("handoff_pattern = \"{p}\"\n")),
                None => CFG.replace("handoff_pattern = \"f5-vpn-test://vpn.test/?session=[token:1-32]\"\n", ""),
            };
            std::fs::write(d.config(), text).unwrap();
            let mut f = Fake::new();
            f.page.borrow_mut().link = link.into();
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 5);
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!((s.state, s.step), (State::Failed, Some(Step::Client)));
            let e = s.error.unwrap();
            assert!(e.contains(why) && !e.contains("attacker") && !e.contains("injected"), "{e}");
            assert!(f.opened.borrow().is_empty(), "{link}");
        }
    }

    /// The pattern is checked when the config is read.
    #[test]
    fn the_config_checks_the_pattern() {
        let t = |p: &str| format!("chrome = 'c'\nstart_url = \"https://v.example/\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"https://v.example\"\n{p}");
        assert!(parse_config_with(&t(""), false).unwrap().handoff_pattern.is_none());
        assert!(parse_config_with(&t("handoff_pattern = \"f5-vpn://h.example/x?a=[hex:1-4]\"\n"), false).unwrap().handoff_pattern.is_some());
        for bad in ["handoff_pattern = \"f5-vpn-other://h.example/\"\n", "handoff_pattern = \"f5-vpn://h.example\"\n", "handoff_pattern = \"f5-vpn://h.example/?a=%20\"\n", "handoff_pattern = []\n"] {
            assert!(parse_config_with(&t(bad), false).is_err(), "{bad}");
        }
        for old in ["handoff_hosts = [\"h\"]\n", "handoff_keys = [\"a\"]\n", "handoff_host_keys = [\"a\"]\n"] {
            assert!(parse_config_with(&t(old), false).unwrap_err().contains("unknown key"), "{old}");
        }
    }

    #[test]
    fn a_bad_link_never_reaches_windows_and_is_not_copied_into_the_files() {
        for bad in ["f5-vpn-test:x\" /injected \"arg two", "f5-vpn-test://attacker.example/?server=attacker.example&x=a\" b"] {
            let d = scratch("badlink");
            let mut f = Fake::new();
            f.page.borrow_mut().link = bad.into();
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 5);
            assert!(f.opened.borrow().is_empty(), "nothing is handed over");
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!((s.state, s.step), (State::Failed, Some(Step::Client)));
            let all = all_text(&d);
            assert!(!all.contains("injected") && !all.contains("attacker"), "{all}");
            assert!(f.page.borrow().closed);
        }
    }

    #[test]
    fn config_refuses_web_and_script_schemes() {
        let base = |extra: &str| format!("chrome = 'c'\nstart_url = \"https://v.example/\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"https://v.example\"\n{extra}");
        assert!(parse_config_with(&base("handoff_scheme = \"f5-vpn\"\n"), false).is_ok());
        for s in ["http", "https", "file", "javascript", "data", "ftp", "about", "blob", "mailto", "chrome", "HTTP", "x y", "1a", ""] {
            let e = parse_config_with(&base(&format!("handoff_scheme = \"{s}\"\n")), false);
            assert!(e.is_err(), "scheme {s:?} was accepted");
        }
    }

    #[test]
    fn a_scheme_with_no_windows_handler_stops_the_run_before_chrome_starts() {
        let d = scratch("nohandler");
        let mut f = Fake::new();
        f.registered = false;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Open)));
        assert!(s.error.unwrap().contains("no handler"));
        assert!(f.page.borrow().navigated.is_empty());
    }

    /// Fault 2: origins.
    #[test]
    fn the_start_url_must_be_https_in_a_release_build() {
        let t = |url: &str| format!("chrome = 'c'\nstart_url = \"{url}\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"https://v.example\"\n");
        assert!(parse_config_with(&t("https://v.example/x"), false).is_ok());
        for u in ["http://v.example/", "file:///C:/x.html", "javascript:alert(1)", "data:text/html,x", "ftp://v.example/", "about:blank"] {
            assert!(parse_config_with(&t(u), false).unwrap_err().contains("https"), "{u}");
            if u.starts_with("http://") || u.starts_with("file:") {
                assert!(parse_config_with(&t(u), true).is_ok(), "{u} is for the test switch");
            } else {
                assert!(parse_config_with(&t(u), true).is_err(), "{u}");
            }
        }
        let o = |o: &str| format!("chrome = 'c'\nstart_url = \"https://v.example/\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"{o}\"\n");
        assert!(parse_config_with(&o("http://v.example"), false).is_err());
        assert!(parse_config_with(&o("https://v.example/path"), false).is_err());
        assert!(parse_config_with(&o("https://user@v.example"), false).is_err());
        assert!(parse_config_with(&o("https://V.example:8443"), false).unwrap().portal_origin == "https://v.example:8443");
    }

    #[test]
    fn nothing_is_pressed_on_another_origin_even_a_listed_sign_in_origin() {
        for (name, origin) in [("other", "https://evil.test"), ("signin", SIGNIN)] {
            let d = scratch(name);
            let mut f = Fake::new();
            {
                let mut p = f.page.borrow_mut();
                p.origin = origin.into();
                p.button1_at = Some(0);
                p.button2_at = Some(0);
            }
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 5, "{name}: it only waits, then times out");
            let p = f.page.borrow();
            assert!(p.pressed.is_empty(), "{name}: pressed {:?}", p.pressed);
            assert!(f.opened.borrow().is_empty());
            assert_eq!(read_state(&d).unwrap().unwrap().step, Some(Step::Okta));
        }
    }

    #[test]
    fn a_page_that_moves_to_another_origin_gets_no_second_press() {
        let d = scratch("moves");
        let mut f = Fake::new();
        f.page.borrow_mut().moves_to = Some((1, "https://evil.test".into()));
        f.page.borrow_mut().button1_at = Some(0);
        f.page.borrow_mut().button2_at = Some(1);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let p = f.page.borrow();
        assert_eq!(p.pressed.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["Tunnel"], "only the press made on the portal");
        assert!(f.opened.borrow().is_empty());
        assert!(read_state(&d).unwrap().unwrap().error.unwrap().contains("the page left the VPN site"));
    }

    /// Review 2, fault 5: after button 1 the page may only be on the portal or a sign-in origin.
    #[test]
    fn after_button_1_a_page_on_any_other_origin_fails_the_run_and_a_sign_in_origin_is_only_waited_on() {
        let go = |name: &str, to: &str, tweak: &dyn Fn(&mut Page)| {
            let d = scratch(name);
            let mut f = Fake::new();
            {
                let mut p = f.page.borrow_mut();
                p.button1_at = Some(0);
                p.button2_at = Some(100);
                p.moves_to = Some((2, to.into()));
                tweak(&mut p);
            }
            assert_eq!(do_start(&mut f, &d).code, 0);
            let code = worker(&mut f, &d);
            let s = read_state(&d).unwrap().unwrap();
            let pressed: Vec<String> = f.page.borrow().pressed.iter().map(|(t, _)| t.clone()).collect();
            let typed_or_pressed_later = f.page.borrow().press_calls.len();
            (code, s, pressed, typed_or_pressed_later, f.t.get())
        };
        let (code, s, pressed, calls, t) = go("left", "https://evil.test", &|_| {});
        assert_eq!((code, s.state, s.step), (5, State::Failed, Some(Step::Start)));
        assert_eq!(s.error.as_deref(), Some("the page left the VPN site"));
        assert_eq!((pressed, calls), (vec!["Tunnel".to_string()], 1));
        assert!(t < 10, "stopped at once, not after the step's wait: {t}");
        // a sign-in origin: waited on, nothing pressed, until the step's own limit
        let (code, s, pressed, calls, _) = go("signin-wait", SIGNIN, &|_| {});
        assert_eq!((code, s.state), (5, State::Failed));
        assert!(s.error.unwrap().contains("timed out"), "waited the step out");
        assert_eq!((pressed, calls), (vec!["Tunnel".to_string()], 1), "nothing pressed there");
        // a password field on the sign-in origin: waited on, nothing pressed, for the run's whole 300 s (spec_vpn_fix4.md 4a.2); the state
        // says sign_in_needed because a password was seen
        let (code, s, _, calls, t) = go("signin-pw", SIGNIN, &|p| p.password_at = Some(3));
        assert_eq!((code, s.state), (5, State::SignInNeeded));
        assert!(s.error.unwrap().contains("took longer than 300 s"));
        assert_eq!(calls, 1);
        assert!(t >= 300, "waited past the step's 60 s limit: {t}");
        // before button 1 an unknown origin is only waited out (the start page may pass through others)
        let d = scratch("before");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.button1_at = Some(3);
            p.moves_to = Some((1, "https://evil.test".into()));
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert!(read_state(&d).unwrap().unwrap().error.unwrap().contains("timed out"));
        assert!(f.page.borrow().press_calls.is_empty());
    }

    /// Review 2, fault 3: a press the page changed under is never repeated blindly.
    #[test]
    fn a_press_that_the_page_changed_under_is_read_again_before_it_is_ever_repeated() {
        // the next button is shown: carry on, the first button is pressed once
        let d = scratch("lost-next");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.press_script = vec![Press::Lost];
            p.button1_at = Some(0);
            p.button2_at = Some(0);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Start"], "no second press of the first button");
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::HandedOver);
        // the same button is still shown and the next is not: pressed once more, at most once
        let d = scratch("lost-same");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.press_script = vec![Press::Lost];
            p.button1_at = Some(0);
            p.button2_at = Some(4);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Tunnel", "Start"]);
        let all = all_text(&d);
        assert!(all.contains("1 presses were repeated") && all.contains("the page changed under 1 looks or presses"), "the count is in the record: {all}");
        assert!(!all.contains("SECRET-LINK"));
        // lost twice: not a third time
        let d = scratch("lost-twice");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.press_script = vec![Press::Lost, Press::Lost];
            p.button1_at = Some(0);
            p.button2_at = Some(4);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Tunnel"]);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Tunnel)));
        assert!(s.error.unwrap().contains("not pressed a third time"));
        // the second button: lost, and the link is already there: carry on without pressing again
        let d = scratch("lost-link");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.press_script = vec![Press::Pressed, Press::Lost];
            p.button1_at = Some(0);
            p.button2_at = Some(0);
            p.link_at = Some(0);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Start"], "Start pressed once; the link was there when the page was read again");
        assert_eq!(f.opened.borrow().len(), 1);
    }

    /// Review 2, fault 3: lost contexts are counted and capped; the cap is `failed`, with a fixed text, and the wait stays (review 6b.1).
    #[test]
    fn more_than_20_lost_contexts_fail_the_run_with_a_fixed_text_and_the_wait_stays() {
        let d = scratch("lostcap");
        let mut f = Fake::new();
        f.page.borrow_mut().lose_looks = 1000;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Okta)));
        assert_eq!(s.error.as_deref(), Some("the page changed under the helper more than 20 times"));
        let lost = f.page.borrow().lost;
        assert!((21..=22).contains(&lost), "stopped when the poll that saw the 21st ended: {lost}");
        assert!(f.page.borrow().closed);
        assert!(read_gap(&d).unwrap().unwrap().reached_okta, "the page was shown: the wait stays");
        f.wall.set(f.wall() + 1);
        assert_eq!(do_start(&mut f, &d).code, 4, "a second start waits: the page was shown");
        let all = all_text(&d);
        assert!(all.contains("VPN failed at step okta: the page changed under the helper more than 20 times (the page changed under 2"), "{all}");
        assert!(all.contains("looks or presses; 0 presses were repeated)"), "{all}");
    }

    /// Review 6b.1: a link before button 1 ends the run with its own text, keeps the wait, and the second start answers 4.
    #[test]
    fn a_link_before_button_1_keeps_the_wait_with_its_own_text() {
        let d = scratch("early-link");
        let mut f = Fake::new();
        f.page.borrow_mut().early_link_at = Some(0);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step, s.error.as_deref()), (State::Failed, Some(Step::Okta), Some("the link came before the button was pressed")));
        assert!(f.page.borrow().press_calls.is_empty(), "nothing was pressed");
        assert!(all_text(&d).contains("(1 links before button 1)"), "the count is in the record: {}", all_text(&d));
        f.wall.set(f.wall() + 1);
        assert_eq!(do_start(&mut f, &d).code, 4, "the second start waits");
    }

    /// Review 2, fault 3: which failures keep the 10 minute wait.
    #[test]
    fn which_failures_keep_the_wait_and_which_do_not() {
        let allowed_after = |name: &str, tweak: &dyn Fn(&mut Fake)| -> bool {
            let d = scratch(name);
            let mut f = Fake::new();
            tweak(&mut f);
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 5, "{name} fails");
            f.wall.set(f.wall() + 1);
            do_start(&mut f, &d).code == 0
        };
        // no wait: the run did not get to Okta (no page action, before Chrome showed the portal)
        assert!(allowed_after("w-chrome", &|f| f.chrome_fails = true));
        assert!(allowed_after("w-scheme", &|f| f.registered = false));
        // the wait stays: the portal was shown and Okta may have been asked
        assert!(!allowed_after("w-lost", &|f| f.page.borrow_mut().lose_looks = 1000));
        assert!(!allowed_after("w-early-link", &|f| f.page.borrow_mut().early_link_at = Some(0)));
        assert!(!allowed_after("w-okta-timeout", &|f| f.page.borrow_mut().button1_at = None));
        assert!(!allowed_after("w-cert", &|f| {
            let mut p = f.page.borrow_mut();
            p.cert_error_at = Some(1);
            p.button1_at = Some(5);
        }));
        assert!(!allowed_after("w-badlink", &|f| f.page.borrow_mut().link = "f5-vpn-test://evil.example/".into()));
        assert!(!allowed_after("w-left", &|f| {
            let mut p = f.page.borrow_mut();
            p.button2_at = Some(100);
            p.moves_to = Some((2, "https://evil.test".into()));
        }));
        assert!(!allowed_after("w-press-lost-twice", &|f| f.page.borrow_mut().press_script = vec![Press::Lost, Press::Lost]));
    }

    /// Review 2, fault 6: `vpn status` does not say `running` for a run whose worker is gone.
    #[test]
    fn status_marks_a_run_whose_worker_died_as_failed() {
        let d = scratch("status-dead");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        // the lock is held: a worker lives
        f.lock_free = false;
        f.wall.set(f.wall() + 100);
        assert_eq!(status(&mut f, &d).unwrap().state, State::Running);
        // the lock is free, the worker's process lives and the start was just now: it is starting
        f.lock_free = true;
        f.alive.push(999);
        f.wall.set(f.wall() - 100 + 5);
        assert_eq!(status(&mut f, &d).unwrap().state, State::Running);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::Running, "nothing was written");
        // the process lives, but long after the start (a reused number): gone
        f.wall.set(f.wall() + START_WINDOW + 1);
        let s = status(&mut f, &d).unwrap();
        assert_eq!((s.state, s.error.as_deref()), (State::Failed, Some("the worker ended without finishing")));
        assert_eq!(read_state(&d).unwrap().unwrap(), s, "in the state file as well");
        assert!(Record::open(d.record()).unwrap().all().iter().any(|e| e.text() == "VPN run 1 failed: the worker ended without finishing"));
        // and the worker's process is gone
        let d = scratch("status-dead2");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.wall.set(f.wall() + 2);
        assert_eq!(status(&mut f, &d).unwrap().state, State::Failed);
        // a state that is not running is never touched
        let before = std::fs::read(d.state()).unwrap();
        assert_eq!(status(&mut f, &d).unwrap().state, State::Failed);
        assert_eq!(std::fs::read(d.state()).unwrap(), before);
    }

    /// Review 2, fault 6: a record that cannot be written after Windows has the link does not turn `handed_over` into `failed`.
    #[test]
    fn a_record_write_error_after_the_hand_over_leaves_the_state_handed_over() {
        let d = scratch("recfail");
        let mut f = Fake::new();
        f.break_record = Some(d.record());
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::HandedOver);
        assert_eq!(s.error.as_deref(), Some("the record could not be written"));
        assert!(s.handed_over_at.is_some() && s.ends_at.is_some());
        assert_eq!(f.opened.borrow().len(), 1);
        assert!(f.page.borrow().closed);
    }

    /// Review 3, rule 1: the run tells the browser the origins before it opens the page, and guards navigation before button 1 is
    /// pressed; a fault from Chrome's events fails the run with its fixed text, at any step, and nothing is handed over.
    #[test]
    fn the_run_guards_navigation_from_button_1_and_a_stray_fault_fails_it() {
        let d = scratch("guard");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let p = f.page.borrow();
        assert_eq!(p.known, Some(("https://portal.test".to_string(), vec!["https://portal.test".to_string(), "https://signin.test".to_string()])));
        assert_eq!(p.guarded_after_presses, Some(0), "guarded before any button was pressed");
        drop(p);
        for (at, step) in [(0u64, "okta"), (2, "tunnel")] {
            let d = scratch("stray");
            let mut f = Fake::new();
            f.page.borrow_mut().stray_at = Some((at, crate::cdp::FAULT_TARGET.to_string()));
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 5, "{step}");
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!(s.state, State::Failed);
            assert_eq!(s.error.as_deref(), Some(crate::cdp::FAULT_TARGET));
            assert!(f.opened.borrow().is_empty());
        }
    }

    /// Review 3, fault 3: `vpn status` reads the state again under the run lock and holds the lock through its write. Forced interleaving:
    /// the worker finishes (hands over) after status's first read and before it takes the lock; status must not mark that run failed.
    #[test]
    fn status_does_not_mark_a_run_failed_that_finished_between_its_read_and_its_lock() {
        let d = scratch("status-race");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.alive.clear(); // the worker's process is gone, as after a finished run
        f.wall.set(f.wall() + START_WINDOW + 5);
        let done = Status { state: State::HandedOver, step: None, since: f.wall(), handed_over_at: Some(f.wall()), ends_at: Some(f.wall() + SESSION_SECS), error: None, do_: None, run: 1, waiting: false };
        let (dd, dn) = (d.clone(), done.clone());
        f.on_lock_try = Some(Box::new(move |_| write_state(&dd, &dn).unwrap()));
        let s = status(&mut f, &d).unwrap();
        assert_eq!(s, done, "the finished run is shown as it is");
        assert_eq!(read_state(&d).unwrap().unwrap(), done);
        let rec = std::fs::read_to_string(d.record()).unwrap();
        assert!(!rec.contains("worker ended"), "{rec}");
        // and the lock is let go
        assert!(f.lock_tries >= 1);
        // the other order: the worker is gone and nothing finished it: marked failed, the lock held through the write
        let d = scratch("status-gone");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.alive.clear();
        f.wall.set(f.wall() + START_WINDOW + 5);
        let s = status(&mut f, &d).unwrap();
        assert_eq!(s.state, State::Failed);
    }

    /// Review 3, fault 3: a `vpn start` whose lock attempt meets a status poll's hold tries again for up to 2 s before it takes the lock
    /// for a run; a real run's lock, held longer, is still taken for one.
    #[test]
    fn start_retries_the_lock_for_2_s_before_it_decides_a_run_is_going() {
        let d = scratch("start-retry");
        let mut f = Fake::new();
        f.lock_busy_tries = 5; // a status poll holds it for half a second
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.state, f.spawned), (0, State::Running, 1), "the start went on and spawned its worker");
        assert_eq!(o.status.run, 1);
        assert_eq!(f.lock_tries, 6);
        // a lock held for longer than the retry: running, and a second worker is not started
        let d = scratch("start-retry-long");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.lock_tries = 0;
        f.lock_busy_tries = u32::MAX;
        let before = f.wall();
        f.wall.set(before + 5);
        let w0 = f.wall();
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.state, f.spawned), (0, State::Running, 1));
        assert_eq!(f.lock_tries as u64, LOCK_RETRY_MS / 100 + 1, "tried every 100 ms for 2 s");
        assert!(f.wall() - w0 >= 2, "and waited");
    }

    /// Review 3: the hand-over's call to Windows has a time limit; a call that does not return gives a fixed text.
    #[test]
    fn a_call_that_does_not_return_in_time_gives_no_answer() {
        use std::time::Duration;
        assert_eq!(within(Duration::from_secs(5), || 7), Some(7));
        let t = std::time::Instant::now();
        assert_eq!(within(Duration::from_millis(100), || std::thread::sleep(Duration::from_secs(3))), None);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert_eq!(within(Duration::from_millis(100), || -> u8 { panic!("a thread that dies") }), None);
        assert_eq!(OPEN_LIMIT.as_secs(), 10);
    }

    // ---- spec_vpn_inspect.md ----

    const INSPECT_CFG: &str = "chrome = 'C:\\x\\chrome.exe'\nstart_url = \"https://vpn.example.invalid/\"\nbutton1 = \"Tunnel\"\nbutton2 = \"Start\"\nhandoff_scheme = \"f5-vpn-test\"\nportal_origin = \"https://portal.test\"\nsignin_origins = [\"https://signin.test\"]\n";

    fn inspect_start(f: &mut Fake, d: &Dirs) -> Outcome {
        put_token(d, TOKEN, f.wall(), 1);
        inspect(f, d, TOKEN)
    }

    const SECRET: &str = "SECRETx7Q9abcdefghijklmnopqrstuZ";

    #[test]
    fn inspect_catches_the_link_writes_its_shape_and_hands_nothing_over() {
        let d = scratch("inspect");
        std::fs::write(d.config(), INSPECT_CFG).unwrap(); // no handoff_pattern: not known yet
        let mut f = Fake::new();
        f.page.borrow_mut().link = format!("f5-vpn-test://vpn.test/{SECRET}/go?{SECRET}=1&session={SECRET}&server=vpn.test&n=42");
        f.page.borrow_mut().arrival = Arrival::Redirect;
        let o = inspect_start(&mut f, &d);
        assert_eq!(o.code, 0);
        assert_eq!(f.modes, [Mode::Inspect], "the worker started is the inspect worker");
        assert_eq!(worker_inspect(&mut f, &d), 0);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step, s.error), (State::Inspected, None, None));
        assert!(s.do_.unwrap().contains("vpn-shape.json"));
        assert!(f.opened.borrow().is_empty(), "nothing is handed over");
        assert!(f.page.borrow().closed);
        let pressed: Vec<String> = f.page.borrow().pressed.iter().map(|(x, _)| x.clone()).collect();
        assert_eq!(pressed, ["Tunnel", "Start"], "inspect presses the two configured buttons and nothing else");
        let shape = std::fs::read_to_string(d.shape()).unwrap();
        assert_eq!(
            shape.trim(),
            r#"{"read_before_sharing":"read this file before you share it: the words listed in inspect_words are written as they are","scheme":"f5-vpn-test","host":"<hostname,8>","port":null,"path":["<base64ish,32>","<other,2>"],"query":[{"key":"<base64ish,32>","value":"<digits,1>"},{"key":"<other,7>","value":"<base64ish,32>"},{"key":"<other,6>","value":"<hostname,8>"},{"key":"<other,1>","value":"<digits,2>"}],"fragment":null,"arrival":"redirect","pattern":null,"pattern_note":"the scheme or the host is not one the config names","handler":{"exe":"f5vpn.exe","percent1_quoted":true,"found_in":"HKCR"},"documents":[],"password_asked":false,"cookies":{"session":0,"dated_total":0,"dated":[]},"counts":{"links_before_button_1":0,"links_from_frames":0,"other_schemes":0,"downloads":0,"cross_site_frames_portal":0,"cross_site_frames_signin":0}}"#
        );
        let all = all_text(&d);
        assert!(!all.contains("SECRET") && !all.contains("x7Q9") && !all.contains("session=") && !all.contains("n=42"), "the link is nowhere: {all}");
        let rec = Record::open(d.record()).unwrap();
        assert!(rec.all().iter().any(|e| e.text().contains("VPN link shape written (2 path segments, 4 query keys, arrived redirect)")), "{:?}", rec.all());
    }

    #[test]
    fn inspect_has_the_starts_token_gap_and_origin_rules() {
        let d = scratch("inspect-rules");
        std::fs::write(d.config(), INSPECT_CFG).unwrap();
        let mut f = Fake::new();
        // no token: refused, nothing started
        assert_eq!(inspect(&mut f, &d, TOKEN).code, 3);
        assert!(f.modes.is_empty());
        // a start, then inspect within the gap
        assert_eq!(inspect_start(&mut f, &d).code, 0);
        let g = read_gap(&d).unwrap().unwrap();
        write_gap(&d, &Gap { reached_okta: true, ..g }).unwrap();
        f.wall.set(f.wall() + 100);
        assert_eq!(inspect_start(&mut f, &d).code, 4, "the same 10 minute gap");
        // a link asked for from another origin is not caught
        let d = scratch("inspect-origin");
        std::fs::write(d.config(), INSPECT_CFG).unwrap();
        let mut f = Fake::new();
        f.page.borrow_mut().moves_to = Some((3, "https://evil.test".into()));
        f.page.borrow_mut().link_at = Some(3);
        assert_eq!(inspect_start(&mut f, &d).code, 0);
        assert_eq!(worker_inspect(&mut f, &d), 5);
        assert!(!d.shape().exists());
        // a password field: sign-in needed, as for a start
        let d = scratch("inspect-pw");
        std::fs::write(d.config(), INSPECT_CFG).unwrap();
        let mut f = Fake::new();
        f.page.borrow_mut().password_at = Some(0);
        assert_eq!(inspect_start(&mut f, &d).code, 0);
        assert_eq!(worker_inspect(&mut f, &d), 0);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::SignInNeeded);
        assert!(!d.shape().exists());
    }

    #[test]
    fn a_start_with_no_pattern_hands_nothing_over() {
        let d = scratch("start-needs-rules");
        std::fs::write(d.config(), INSPECT_CFG).unwrap();
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let e = read_state(&d).unwrap().unwrap().error.unwrap();
        assert!(e.contains("no handoff_pattern"), "{e}");
        assert!(f.opened.borrow().is_empty());
    }

    #[test]
    fn inspect_writes_the_handler_even_when_it_does_not_quote_and_when_there_is_none() {
        for (cmd, want) in [(Some(r#""C:\f5\f5vpn.exe" %1"#), r#""percent1_quoted":false"#), (None, r#""handler":null"#)] {
            let d = scratch("inspect-handler");
            std::fs::write(d.config(), INSPECT_CFG).unwrap();
            let mut f = Fake::new();
            f.command = cmd.map(String::from);
            assert_eq!(inspect_start(&mut f, &d).code, 0);
            assert_eq!(worker_inspect(&mut f, &d), 0);
            assert_eq!(read_state(&d).unwrap().unwrap().state, State::Inspected);
            let shape = std::fs::read_to_string(d.shape()).unwrap();
            assert!(shape.contains(want), "{shape}");
        }
    }

    /// The handler must put %1 in double quotes before every real hand-over.
    #[test]
    fn a_handler_that_does_not_quote_percent_1_refuses_the_hand_over() {
        for (cmd, why) in [(Some(r#""C:\f5\f5vpn.exe" %1"#), shape::HANDLER_UNQUOTED), (Some(r#"C:\f5\f5vpn.exe"#), "no %1"), (None, "no command line")] {
            let d = scratch("unquoted");
            let mut f = Fake::new();
            f.command = cmd.map(String::from);
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 5);
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!((s.state, s.step), (State::Failed, Some(Step::Client)));
            assert!(s.error.unwrap().contains(why));
            assert!(f.opened.borrow().is_empty(), "the link was not handed over");
        }
        // quoted: goes through
        let d = scratch("quoted");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.opened.borrow().len(), 1);
    }

    /// Review 2, fault 7: the launch is given what is left of the run.
    #[test]
    fn the_launch_is_given_the_runs_remaining_seconds() {
        let d = scratch("launchleft");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().launched_with, Some(RUN_LIMIT));
    }

    #[test]
    fn a_link_while_the_page_is_on_another_origin_is_not_taken() {
        let d = scratch("linkmoves");
        let mut f = Fake::new();
        f.page.borrow_mut().moves_to = Some((3, "https://evil.test".into()));
        f.page.borrow_mut().link_at = Some(3);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert!(f.opened.borrow().is_empty());
    }

    #[test]
    fn a_password_field_on_a_sign_in_origin_is_waited_on_and_on_any_other_origin_it_is_a_stop() {
        let d = scratch("pw-signin");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.origin = SIGNIN.into();
            p.password_at = Some(2);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5, "the run's time ended with Chrome still waiting");
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::SignInNeeded, "a password was seen, so not failed");
        assert!(s.error.unwrap().contains("took longer than 300 s"));
        assert!(f.page.borrow().pressed.is_empty() && f.page.borrow().closed, "nothing pressed; Chrome closed at the limit");
        let d = scratch("pw-other");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.origin = "https://evil.test".into();
            p.password_at = Some(0);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0, "a password on an unknown origin is a stop");
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::SignInNeeded);
        assert!(f.page.borrow().pressed.is_empty());
    }

    /// Fault 3: the page's data stays out of the files.
    #[test]
    fn browser_errors_are_cut_and_every_stored_text_is_at_most_200_characters() {
        assert_eq!(cap(&"x".repeat(500)).chars().count(), MAX_TEXT);
        assert_eq!(cap("é".repeat(300).as_str()).chars().count(), MAX_TEXT, "by characters, not bytes");
        let long = "A".repeat(5000);
        let s = Status { state: State::Failed, step: None, since: 1, handed_over_at: None, ends_at: None, error: Some(long.clone()), do_: Some(long), run: 1, waiting: false };
        let back = Status::from_json(&s.line()).unwrap();
        assert_eq!(back.error.unwrap().chars().count(), MAX_TEXT);
        assert_eq!(back.do_.unwrap().chars().count(), MAX_DO_TEXT, "the helper's own fixed do text is longer than a page-fed one may be: still bounded");
        let d = scratch("capped");
        let mut rec = open_record(&d, 1).unwrap();
        note(&mut rec, 2, &"B".repeat(5000)).unwrap();
        note_problem(&mut rec, 3, &"C".repeat(5000)).unwrap();
        assert!(Record::open(d.record()).unwrap().all().iter().all(|e| e.detail.chars().count() <= MAX_TEXT));
    }

    /// Fault 7: limits.
    #[test]
    fn the_whole_run_has_300_s_in_all() {
        let d = scratch("total");
        let mut f = Fake::new();
        // each step's own limit is long enough (the first button at 250 s, the second 45 s later, the link 35 s after that)
        {
            let mut p = f.page.borrow_mut();
            p.button1_at = Some(250);
            p.button2_at = Some(295);
            p.link_at = Some(330);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert!(s.error.as_ref().unwrap().contains("whole run took longer than 300 s"), "{s:?}");
        assert!(f.t.get() >= 300 && f.t.get() < 310);
        assert!(f.page.borrow().closed);
    }

    #[test]
    fn a_certificate_error_stops_the_run_as_failed() {
        let d = scratch("cert");
        let mut f = Fake::new();
        f.page.borrow_mut().cert_error_at = Some(1);
        f.page.borrow_mut().button1_at = Some(5);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::Failed);
        assert_eq!(s.error.as_deref(), Some("a certificate error stopped the run"));
        assert!(f.page.borrow().pressed.is_empty() && f.page.borrow().closed);
    }

    #[test]
    fn a_record_that_cannot_be_opened_refuses_the_start() {
        let d = scratch("norecord");
        let mut f = Fake::new();
        std::fs::create_dir_all(d.record().join("x")).unwrap(); // a folder where the file belongs: cannot be read
        std::fs::create_dir_all(d.root.join("helper").join(format!("record.tsv.damaged-{}", f.wall())).join("y")).unwrap(); // and the aside name is taken
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 5, "{o:?}");
        assert!(o.status.error.unwrap().contains("unrecorded"));
        assert_eq!(f.spawned, 0, "no run without a record");
        assert!(!d.state().exists());
        // and the worker too
        write_state(&d, &Status { state: State::Running, step: Some(Step::Open), since: f.wall(), handed_over_at: None, ends_at: None, error: None, do_: None, run: 1, waiting: false }).unwrap();
        assert_eq!(worker(&mut f, &d), 5);
        assert!(f.page.borrow().navigated.is_empty());
    }

    /// Fault 6: true states.
    #[test]
    fn a_refused_start_never_overwrites_the_state() {
        for st in [State::SignInNeeded, State::HandedOver, State::Running, State::Failed, State::Idle] {
            let d = scratch("refuse-keeps");
            let s = Status { state: st, step: if st == State::SignInNeeded { Some(Step::Okta) } else { None }, since: 11, handed_over_at: (st == State::HandedOver).then_some(5), ends_at: (st == State::HandedOver).then_some(36005), error: None, do_: None, run: 3, waiting: false };
            write_state(&d, &s).unwrap();
            let before = std::fs::read(d.state()).unwrap();
            let mut f = Fake::new();
            let o = start(&mut f, &d, TOKEN); // no token file
            assert_eq!((o.code, o.status.state), (3, State::Refused));
            assert_eq!(o.status.run, 3);
            assert_eq!(std::fs::read(d.state()).unwrap(), before, "{st:?}: the state file is the run's, not the refusal's");
            put_token(&d, "ffffffffffffffffffffffffffffffff", f.wall(), 1);
            assert_eq!(start(&mut f, &d, TOKEN).code, 3);
            assert_eq!(std::fs::read(d.state()).unwrap(), before);
        }
    }

    #[test]
    fn a_start_that_finds_a_dead_worker_fails_the_old_run_and_goes_on() {
        let d = scratch("deadworker");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).status.run, 1); // worker pid 999 never runs: the fake's alive list is empty
        f.wall.set(f.wall() + 5);
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.run), (0, 2), "{o:?}");
        let rec = Record::open(d.record()).unwrap();
        assert!(rec.all().iter().any(|e| e.text() == "VPN run 1 failed: the worker ended without finishing"), "{:?}", rec.all());
        assert_eq!(f.spawned, 2);
        // a worker that lives, just started, with the lock not yet held: busy, nothing changes
        f.alive.push(999);
        f.wall.set(f.wall() + 5);
        let before = std::fs::read(d.state()).unwrap();
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.state, o.status.run), (0, State::Running, 2));
        assert_eq!(std::fs::read(d.state()).unwrap(), before);
        assert_eq!(f.spawned, 2);
        // a live pid long after the start (a reused id) does not hold the run
        f.wall.set(f.wall() + START_WINDOW + 1);
        assert_eq!(do_start(&mut f, &d).status.run, 3);
    }

    #[test]
    fn the_old_run_marked_failed_is_visible_when_the_gap_then_refuses() {
        let d = scratch("deadgap");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        let g = read_gap(&d).unwrap().unwrap();
        write_gap(&d, &Gap { reached_okta: true, ..g }).unwrap();
        f.wall.set(f.wall() + 5);
        assert_eq!(do_start(&mut f, &d).code, 4);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::Failed, "not left saying running with nobody running it");
        assert_eq!(s.run, 1);
    }

    #[test]
    fn config_reads_lists_and_rejects() {
        let c = cfg();
        assert_eq!((c.chrome.as_str(), c.button1.as_str(), c.handoff_scheme.as_str(), c.headless), ("C:\\x\\chrome.exe", "Tunnel", "f5-vpn-test", false));
        assert_eq!((c.portal_origin.as_str(), c.signin_origins.as_slice(), c.handoff_pattern.as_ref().map(Pattern::show)), ("https://portal.test", &["https://signin.test".to_string()][..], Some("f5-vpn-test://vpn.test/?session=[token:1-32]".to_string())));
        let t = "# c\nchrome = \"C:\\\\a b\\\\c.exe\" # trailing\nstart_url = \"https://x.test/\"\nbutton1 = \"A\"\nbutton2 = \"B\"\nportal_origin = 'https://x.test'\nhandoff_pattern = 'f5-vpn://a.test:8443/p?b=@a.test' # one\nheadless = true\n";
        let c = parse_config(t).unwrap();
        assert_eq!((c.chrome.as_str(), c.handoff_scheme.as_str(), c.headless), ("C:\\a b\\c.exe", "f5-vpn", true));
        assert_eq!(c.handoff_pattern.unwrap().host, "a.test:8443");
        assert!(c.signin_origins.is_empty());
        assert!(parse_config("chrome = \"x\"\n").unwrap_err().contains("is missing"));
        assert!(parse_config(&format!("{CFG}extra = \"x\"\n")).unwrap_err().contains("unknown key"));
        assert!(parse_config(&format!("{CFG}headless = maybe\n")).unwrap_err().contains("headless"));
        assert!(parse_config(&format!("{CFG}handoff_pattern = \"x\"\n")).unwrap_err().contains("duplicate"));
        assert!(parse_config(&CFG.replace("handoff_pattern = \"f5-vpn-test://vpn.test/?session=[token:1-32]\"", "handoff_pattern = [\"x\"]")).unwrap_err().contains("quoted string"));
        assert!(parse_config("chrome = \"C:\\x\"\n").unwrap_err().contains("escape"));
        assert!(parse_config(&CFG.replace("chrome = 'C:\\x\\chrome.exe'", "chrome = \"\"")).unwrap_err().contains("non-empty"));
        assert!(parse_config("chrome\n").unwrap_err().contains("line 1"));
    }

    // ---- spec_vpn_fix4.md ----

    /// Writes the files a Chrome profile holds into the run's profile folder, as a real run would leave them.
    fn fill_at(p: &Path) {
        for rel in ["Default/History", "Default/Visited Links", "Default/Top Sites", "Default/Sessions/Session_1", "Default/Cache/Cache_Data/data_2", "Default/Code Cache/js/x", "Default/Service Worker/CacheStorage/y", "Default/Network/Network Persistent State", "Default/Network/Cookies", "Default/Network/Cookies-journal", "Local State", "Default/Login Data"] {
            let f = rel.split('/').fold(p.to_path_buf(), |a, s| a.join(s));
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }
    }

    /// 4a.4 and the user's decision: after a run Chrome has ended and the wipe has run; the sign-in stays. Fails on d95e9ab: nothing wipes.
    #[test]
    fn after_a_run_the_profile_is_wiped_except_the_sign_in_and_preferences_block_the_scheme() {
        for inspect_mode in [false, true] {
            let d = scratch(if inspect_mode { "wipe-inspect" } else { "wipe-start" });
            if inspect_mode {
                std::fs::write(d.config(), INSPECT_CFG).unwrap();
            }
            let mut f = Fake::new();
            let p = d.profile();
            f.on_launch = Some(Box::new(move |_| fill_at(&p)));
            if inspect_mode {
                assert_eq!(inspect_start(&mut f, &d).code, 0);
                assert_eq!(worker_inspect(&mut f, &d), 0);
            } else {
                assert_eq!(do_start(&mut f, &d).code, 0);
                assert_eq!(worker(&mut f, &d), 0);
            }
            let p = d.profile();
            for gone in ["Default/History", "Default/Visited Links", "Default/Top Sites", "Default/Sessions", "Default/Cache", "Default/Code Cache", "Default/Service Worker", "Default/Network/Network Persistent State", "Default/Login Data"] {
                assert!(!gone.split('/').fold(p.clone(), |a, s| a.join(s)).exists(), "{gone} is still there");
            }
            for kept in profile::KEPT {
                assert!(kept.split('/').fold(p.clone(), |a, s| a.join(s)).exists(), "{kept} was deleted");
            }
            let pref = std::fs::read_to_string(p.join("Default").join("Preferences")).unwrap();
            assert!(!pref.contains("excluded_schemes") && pref.contains("\"credentials_enable_service\":false"), "{pref}");
        }
    }

    /// The wipe waits for Chrome to have ended, by its handle: while it runs nothing is deleted and the state and record say so.
    #[test]
    fn a_chrome_that_has_not_ended_is_not_wiped_and_the_state_says_so() {
        let d = scratch("wipe-alive");
        let mut f = Fake::new();
        let p = d.profile();
        f.on_launch = Some(Box::new(move |_| fill_at(&p)));
        f.page.borrow_mut().chrome_stays = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        worker(&mut f, &d);
        assert!(d.profile().join("Default").join("History").exists());
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::HandedOver, "the hand-over stands");
        assert!(s.error.unwrap().contains("still running"));
        let rec = Record::open(d.record()).unwrap();
        assert!(rec.all().iter().any(|e| e.text().contains("VPN profile:")), "{:?}", rec.all());
    }

    /// A wipe that fails is an error in the state and the record (a folder that cannot be deleted).
    #[cfg(unix)]
    #[test]
    fn a_wipe_that_fails_is_an_error_in_the_state_and_the_record() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = scratch("wipe-fail");
        let hist = d.profile().join("Default").join("Sessions");
        let mut f = Fake::new();
        f.on_launch = Some(Box::new(|p| {
            fill_at(p);
            std::fs::set_permissions(p.join("Default").join("Sessions"), std::fs::Permissions::from_mode(0o500)).unwrap();
        }));
        assert_eq!(do_start(&mut f, &d).code, 0);
        worker(&mut f, &d);
        let rooted = std::fs::remove_file(hist.join("Session_1")).is_ok();
        std::fs::set_permissions(&hist, std::fs::Permissions::from_mode(0o700)).unwrap();
        if rooted {
            return; // running as root: the case cannot be made
        }
        let s = read_state(&d).unwrap().unwrap();
        assert!(s.error.unwrap().contains("could not be wiped"));
        let rec = Record::open(d.record()).unwrap();
        assert!(rec.all().iter().any(|e| e.text().contains("could not be wiped")));
    }

    // ---- spec_vpn_fix5.md ----

    /// What a page leaves in the profile, as the files of the kept names and of the others.
    fn dirty(d: &Dirs) {
        fill_at(&d.profile());
        let p = d.profile().join("Default").join("IndexedDB").join("https_site.test_0.indexeddb.leveldb");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("000003.log"), "secret").unwrap();
    }

    fn only_kept_remain(d: &Dirs) {
        assert!(!d.profile().join("Default").join("IndexedDB").exists(), "IndexedDB is still there");
        assert!(!d.profile().join("Default").join("History").exists(), "History is still there");
        for kept in profile::KEPT.iter().filter(|k| !k.ends_with("Preferences")) {
            assert!(kept.split('/').fold(d.profile(), |a, s| a.join(s)).exists(), "{kept} was deleted");
        }
        assert!(!d.marker().exists(), "the marker is still there");
    }

    /// Item 4: the profile is scrubbed before every launch (what an earlier, dead run left is gone when Chrome starts).
    #[test]
    fn the_profile_is_scrubbed_before_every_launch() {
        let d = scratch("scrub-before");
        dirty(&d);
        let seen = Rc::new(RefCell::new(Vec::<bool>::new()));
        let s2 = seen.clone();
        let mut f = Fake::new();
        f.on_launch = Some(Box::new(move |p| s2.borrow_mut().push(p.join("Default").join("IndexedDB").exists() || p.join("Default").join("History").exists())));
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(*seen.borrow(), [false], "the profile held a page's files when Chrome started");
    }

    /// Item 4: a run whose record cannot be written after the launch dies; the next `vpn status` scrubs the profile.
    #[test]
    fn a_run_that_dies_after_the_launch_is_scrubbed_by_the_next_status() {
        let d = scratch("died-record");
        let mut f = Fake::new();
        let (p, rec) = (d.profile(), d.record());
        f.on_launch = Some(Box::new(move |_| {
            fill_at(&p);
            std::fs::create_dir_all(p.join("Default").join("IndexedDB")).unwrap();
            // the record can no longer be written: a folder where its file was
            std::fs::remove_file(&rec).unwrap();
            std::fs::create_dir(&rec).unwrap();
        }));
        assert_eq!(do_start(&mut f, &d).code, 0);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker(&mut f, &d)));
        assert!(r.map_or(true, |code| code != 0), "the run could not have finished");
        assert!(d.marker().exists(), "the dead run leaves its marker");
        assert!(d.profile().join("Default").join("IndexedDB").exists());
        status(&mut f, &d).unwrap();
        only_kept_remain(&d);
    }

    /// Item 4: a panic after the launch; the same.
    #[test]
    fn a_panic_after_the_launch_is_scrubbed_by_the_next_status() {
        let d = scratch("died-panic");
        let mut f = Fake::new();
        let p = d.profile();
        f.on_launch = Some(Box::new(move |_| {
            fill_at(&p);
            std::fs::create_dir_all(p.join("Default").join("IndexedDB")).unwrap();
        }));
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.page.borrow_mut().panic_on_click = true;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker(&mut f, &d)));
        assert!(r.is_err(), "the fake page panicked");
        assert!(d.marker().exists());
        record_panic(&d, f.wall(), "test").unwrap();
        status(&mut f, &d).unwrap();
        only_kept_remain(&d);
    }

    /// Item 4: a marker whose Chrome still runs, or whose run holds the lock, is not scrubbed; `vpn start` scrubs too.
    #[test]
    fn a_marker_is_scrubbed_only_when_no_chrome_runs_and_by_start_as_well() {
        let d = scratch("marker-rules");
        dirty(&d);
        write_marker(&d, 4321).unwrap();
        let mut f = Fake::new();
        f.alive = vec![4321];
        status(&mut f, &d).unwrap();
        assert!(d.profile().join("Default").join("IndexedDB").exists(), "Chrome runs: nothing is deleted under it");
        f.alive.clear();
        f.lock_free = false;
        status(&mut f, &d).unwrap();
        assert!(d.profile().join("Default").join("IndexedDB").exists(), "a run holds the lock: its worker scrubs");
        f.lock_free = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        only_kept_remain(&d);
    }

    /// Item 2 and 6: the policy check covers every listed scheme and the configured hosts, and an unreadable value stops the run.
    #[test]
    fn the_policy_check_covers_every_listed_scheme_and_host_and_refuses_what_it_cannot_read() {
        let entry = |policy: &str, form: policy::Form, text: &str| policy::Entry { place: "HKLM Chromium".into(), policy: policy.into(), form, text: text.into() };
        let two = CFG.replace("handoff_scheme = \"f5-vpn-test\"", "handoff_scheme = [\"f5-vpn-test\", \"f5-epi-test\"]");
        let cases: Vec<(&str, policy::Entry, Option<&str>)> = vec![
            ("other listed scheme in AutoLaunch", entry("AutoLaunchProtocolsFromOrigins", policy::Form::One, r#"[{"allowed_origins":["*"],"protocol":"f5-epi-test"}]"#), Some(POLICY_REFUSED)),
            ("the configured host alone", entry("URLAllowlist", policy::Form::Numbered, "vpn.test"), Some(POLICY_REFUSED)),
            ("the portal host", entry("URLAllowlist", policy::Form::One, r#"["https://portal.test"]"#), Some(POLICY_REFUSED)),
            ("a sign-in host", entry("URLAllowlist", policy::Form::Numbered, "signin.test/path"), Some(POLICY_REFUSED)),
            ("unrelated", entry("URLAllowlist", policy::Form::Numbered, "example.org"), None),
            ("unparseable", entry("AutoLaunchProtocolsFromOrigins", policy::Form::One, "[{"), Some("cannot be read")),
        ];
        for (name, e, want) in cases {
            let d = scratch("policy-cases");
            std::fs::write(d.config(), &two).unwrap();
            let mut f = Fake::new();
            f.policy_values = vec![e];
            assert_eq!(do_start(&mut f, &d).code, 0);
            let code = worker(&mut f, &d);
            let s = read_state(&d).unwrap().unwrap();
            match want {
                Some(w) => {
                    assert_eq!(code, 5, "{name}");
                    assert!(s.error.as_deref().unwrap().contains(w), "{name}: {:?}", s.error);
                    assert!(f.page.borrow().launched_with.is_none(), "{name}: Chrome was started");
                }
                None => assert_eq!(code, 0, "{name}: {:?}", s.error),
            }
        }
    }

    /// Item 6: the config's scheme is one or a list; the first is the hand-over one.
    #[test]
    fn the_handoff_scheme_is_one_or_a_list() {
        let c = parse_config(&CFG.replace("handoff_scheme = \"f5-vpn-test\"", "handoff_scheme = [\"f5-vpn-test\", \"f5-epi\"]")).unwrap();
        assert_eq!(c.schemes(), ["f5-vpn-test", "f5-epi"]);
        assert_eq!(cfg().schemes(), ["f5-vpn-test"]);
        for bad in ["[]", "[\"f5-vpn-test\", \"f5-vpn-test\"]", "[\"f5-vpn-test\", \"http\"]", "[\"F5\"]"] {
            let e = parse_config(&CFG.replace("handoff_scheme = \"f5-vpn-test\"", &format!("handoff_scheme = {bad}")));
            assert!(e.is_err(), "{bad} was accepted");
        }
    }

    /// 4a.1: a Chrome policy that names the scheme refuses the run, in both modes, before Chrome starts.
    #[test]
    fn a_chrome_policy_naming_the_scheme_refuses_the_run_before_chrome_starts() {
        let d = scratch("policy");
        let mut f = Fake::new();
        f.policy = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.error.as_deref()), (State::Failed, Some(POLICY_REFUSED)));
        assert!(f.page.borrow().launched_with.is_none(), "Chrome was not started");
        let d = scratch("policy-inspect");
        std::fs::write(d.config(), INSPECT_CFG).unwrap();
        let mut f = Fake::new();
        f.policy = true;
        assert_eq!(inspect_start(&mut f, &d).code, 0);
        assert_eq!(worker_inspect(&mut f, &d), 5);
        assert_eq!(read_state(&d).unwrap().unwrap().error.as_deref(), Some(POLICY_REFUSED));
        assert!(f.page.borrow().launched_with.is_none());
    }

    /// 4a.2: inspect has 600 s, a run 300 s (on the monotonic clock); a password on a sign-in origin waits, with nothing pressed, and the
    /// state is sign_in_needed because a password was seen; at the limit Chrome is closed.
    #[test]
    fn inspect_waits_600_s_on_a_sign_in_origin_a_run_300_s_and_chrome_is_closed_at_the_limit() {
        for (inspect_mode, secs) in [(false, 300u64), (true, 600)] {
            let d = scratch("signin-limit");
            if inspect_mode {
                std::fs::write(d.config(), INSPECT_CFG).unwrap();
            }
            let mut f = Fake::new();
            {
                let mut p = f.page.borrow_mut();
                p.origin = SIGNIN.into();
                p.password_at = Some(2);
            }
            if inspect_mode {
                assert_eq!(inspect_start(&mut f, &d).code, 0);
                assert_eq!(worker_inspect(&mut f, &d), 5);
            } else {
                assert_eq!(do_start(&mut f, &d).code, 0);
                assert_eq!(worker(&mut f, &d), 5);
            }
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!(s.state, State::SignInNeeded);
            assert!(s.error.unwrap().contains(&format!("took longer than {secs} s")));
            assert!(f.t.get() >= secs && f.t.get() < secs + 5, "{} s for a limit of {secs}", f.t.get());
            assert!(f.page.borrow().closed && f.page.borrow().pressed.is_empty());
            assert_eq!(f.page.borrow().launched_with, Some(secs), "Chrome's own deadline is the same limit");
        }
        // no password ever seen: failed, not sign_in_needed
        let d = scratch("signin-nopw");
        let mut f = Fake::new();
        f.page.borrow_mut().origin = SIGNIN.into();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::Failed);
    }

    /// 4b.4: ShellExecute that does not answer leaves handed_over with the error; one that cannot start the state is a failure of the state.
    #[test]
    fn a_shell_execute_that_times_out_is_handed_over_with_an_error_and_its_time_is_the_runs() {
        let d = scratch("open-timeout");
        let mut f = Fake::new();
        f.open_error = Some(OPEN_TIMEOUT.into());
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.error.as_deref()), (State::HandedOver, Some(MAYBE_OPENED)));
        assert!(s.handed_over_at.is_some() && s.ends_at.is_some());
        // another error is a failure
        let d = scratch("open-fails");
        let mut f = Fake::new();
        f.open_error = Some("ShellExecute could not open the VPN client's link (code 31)".into());
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::Failed);
        // the call's limit: 10 s, and no more than the run has left
        let d = scratch("open-limit");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.button1_at = Some(292);
            p.button2_at = Some(293);
            p.link_at = Some(294);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let lim = f.open_limits.clone();
        assert_eq!(lim.len(), 1);
        assert!(lim[0] <= std::time::Duration::from_secs(8) && lim[0] > std::time::Duration::ZERO, "{lim:?}");
        // a run with time to spare: the call gets its 10 s
        let d = scratch("open-limit-10");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.open_limits, [OPEN_LIMIT]);
    }

    /// Review 5, item 1 (found in real Chrome): the reader thread sends the page to about:blank the moment the link's event is read, so the page the
    /// run looks at is no longer the portal; the link that came from the portal is still taken.
    #[test]
    fn a_link_asked_for_from_the_portal_is_taken_though_the_page_has_already_been_sent_to_about_blank() {
        let d = scratch("link-then-blank");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.link_at = Some(6);
            p.link_sticks = true;
            p.moves_to = Some((6, "null".into()));
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::HandedOver, "{s:?}");
        assert_eq!(*f.opened.borrow(), ["f5-vpn-test://vpn.test/?session=SECRET-LINK"]);
    }

    /// Review 5b.4: after a completed sign-in, a refused link is a failure that says what it was, not "sign in at the PC".
    #[test]
    fn a_link_refused_after_a_completed_sign_in_is_not_shown_as_sign_in_needed() {
        let d = scratch("signin-done-refused");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.origin = SIGNIN.into();
            p.password_at = Some(1);
            p.password_until = Some(4);
            p.moves_to = Some((4, PORTAL.into()));
            p.button1_at = Some(4);
            p.button2_at = Some(5);
            p.link_at = Some(6);
            p.link = "f5-vpn-test://other.test/?session=abc".into();
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::Failed, "{s:?}");
        assert!(s.do_.is_none(), "{s:?}");
        assert!(s.error.unwrap().contains("not accepted"));
        assert!(f.opened.borrow().is_empty());
    }

    /// Review 5b.4: a worker that died while waiting for the user is the same case as a `running` one that ended.
    #[test]
    fn a_dead_worker_that_left_sign_in_needed_is_marked_failed_by_status_and_by_start() {
        for via_start in [false, true] {
            let d = scratch("signin-dead");
            let mut f = Fake::new();
            let st = Status { state: State::SignInNeeded, step: Some(Step::Okta), since: f.wall() - 100, handed_over_at: None, ends_at: None, error: None, do_: Some(SIGN_IN_DO.into()), run: 3, waiting: true };
            write_state(&d, &st).unwrap();
            write_gap(&d, &Gap { wall: f.wall() - 100, pid: 1, reached_okta: false, worker: 77 }).unwrap();
            if via_start {
                let o = do_start(&mut f, &d);
                assert_eq!((o.code, o.status.run), (0, 4), "the start went on past the dead run");
                assert_eq!(f.spawned, 1);
            } else {
                let s = status(&mut f, &d).unwrap();
                assert_eq!((s.state, s.error.as_deref()), (State::Failed, Some("the worker ended without finishing")));
                assert_eq!(read_state(&d).unwrap().unwrap().state, State::Failed, "written, not only shown");
            }
        }
        // a live worker keeps its sign_in_needed
        let d = scratch("signin-alive");
        let mut f = Fake::new();
        f.lock_free = false;
        write_state(&d, &Status { state: State::SignInNeeded, step: Some(Step::Okta), since: f.wall() - 100, handed_over_at: None, ends_at: None, error: None, do_: Some(SIGN_IN_DO.into()), run: 3, waiting: true }).unwrap();
        assert_eq!(status(&mut f, &d).unwrap().state, State::SignInNeeded);
    }

    /// Review 6b.2: a `sign_in_needed` that is final (the run's time ended with the password field still there) is not a lost worker, whatever
    /// asks; a waiting one whose worker is gone is. Both cases, by `status` and by `start`, and the worker's own end writes the final one.
    #[test]
    fn a_final_sign_in_needed_stays_and_a_waiting_one_without_a_worker_becomes_failed() {
        // the whole run: a password on the portal until the run's time ends
        let d = scratch("signin-final");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.password_at = Some(1);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let end = read_state(&d).unwrap().unwrap();
        assert_eq!((end.state, end.waiting), (State::SignInNeeded, false), "the worker's end leaves a final state: {end:?}");
        assert!(end.do_.is_some());
        f.lock_free = true;
        f.wall.set(f.wall() + 700);
        let s = status(&mut f, &d).unwrap();
        assert_eq!((s.state, s.error.as_deref(), s.do_.is_some()), (State::SignInNeeded, None, true), "status keeps it: {s:?}");
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::SignInNeeded, "and writes nothing");
        // a start after the wait is over is a new run, not a rewrite of this one as failed first
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 0, "{:?}", o.status);
        assert_ne!(o.status.run, end.run, "a new run");
        // a waiting state with the lock free is a lost worker
        let d2 = scratch("signin-waiting-lost");
        let mut f2 = Fake::new();
        write_state(&d2, &Status { state: State::SignInNeeded, step: Some(Step::Okta), since: f2.wall() - 100, handed_over_at: None, ends_at: None, error: None, do_: Some(SIGN_IN_DO.into()), run: 3, waiting: true }).unwrap();
        write_gap(&d2, &Gap { wall: f2.wall() - 100, pid: 1, reached_okta: false, worker: 77 }).unwrap();
        let s = status(&mut f2, &d2).unwrap();
        assert_eq!((s.state, s.error.as_deref()), (State::Failed, Some("the worker ended without finishing")));
    }

    /// Review 5b.5: a portal with a frame from another site gets the user's next step in the state.
    #[test]
    fn a_page_with_a_foreign_frame_tells_the_user_to_use_the_client() {
        let d = scratch("foreign-do");
        let mut f = Fake::new();
        f.page.borrow_mut().handoff_error = Some(crate::cdp::FAULT_FOREIGN.into());
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.error.as_deref(), s.do_.as_deref()), (State::Failed, Some(crate::cdp::FAULT_FOREIGN), Some(FRAME_DO)));
        assert!(f.opened.borrow().is_empty());
    }

    /// Review 5b.3: a ShellExecute that did not answer, then a state that cannot be written, is said as what it is (one function writes the
    /// hand-over on both paths), not left as `running` with no word of the hand-over.
    #[test]
    fn a_shellexecute_timeout_then_a_state_that_cannot_be_written_is_said_not_hidden() {
        let d = scratch("timeout-state-broken");
        let mut f = Fake::new();
        f.open_error = Some(OPEN_TIMEOUT.into());
        f.break_state = Some(d.state());
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let rec = Record::open(d.record()).unwrap();
        assert!(rec.all().iter().any(|e| e.text().contains(STATE_NOT_WRITTEN)), "{:?}", rec.all());
        // the same, with the state writable: the hand-over is recorded with its note, as before
        let d = scratch("timeout-state-ok");
        let mut f = Fake::new();
        f.open_error = Some(OPEN_TIMEOUT.into());
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.error.as_deref()), (State::HandedOver, Some(MAYBE_OPENED)));
    }

    /// 4b.4: a state that cannot be written after the hand-over is tried three times, then said as what it is.
    #[test]
    fn a_state_that_cannot_be_written_after_the_hand_over_is_said_not_hidden() {
        let d = scratch("state-broken");
        let mut f = Fake::new();
        f.break_state = Some(d.state());
        assert_eq!(do_start(&mut f, &d).code, 0);
        worker(&mut f, &d);
        assert_eq!(f.opened.borrow().len(), 1, "the link was handed over once");
        let rec = Record::open(d.record()).unwrap();
        assert!(rec.all().iter().any(|e| e.text().contains(STATE_NOT_WRITTEN)), "{:?}", rec.all());
    }

    /// Minor: a config with inspect_words reads them; a word with a character outside the set is an error.
    #[test]
    fn inspect_words_are_read_and_checked() {
        let c = parse_config(&format!("{CFG}inspect_words = [\"connect\", \"x-1.2\"]\n")).unwrap();
        assert_eq!(c.inspect_words, ["connect", "x-1.2"]);
        assert!(cfg().inspect_words.is_empty());
        assert!(parse_config(&format!("{CFG}inspect_words = [\"a b\"]\n")).unwrap_err().contains("inspect_words"));
        assert!(parse_config(&format!("{CFG}inspect_words = \"a\"\n")).is_err());
    }
}
