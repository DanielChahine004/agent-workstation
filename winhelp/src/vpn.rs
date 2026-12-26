//! `workstation-helper vpn start|status|run`: reconnect the university VPN from a tap on the phone or the dashboard (first slice, local
//! pages only). The dashboard, in WSL, runs `vpn start --token HEX`; that checks a one-use token, keeps one run at a time and one run
//! per 10 minutes, and starts a detached `vpn run`, the worker. The worker opens the VPN page in a Chrome profile of its own, waits for
//! the page, presses two buttons by their visible text, and hands the VPN client's link to Windows. Okta, on the user's phone, is the
//! real gate: nothing here signs in, types, or reads a field.
//!
//! The page Chrome shows is hostile (spec_vpn_fix1.md): it may try to steer the VPN client's command line, to get buttons pressed on
//! another origin, or to write its own data into the helper's files. So: the link is checked character by character and its host against
//! a list (`validate_handoff`); nothing is pressed unless the main frame is on `portal_origin`; no text of the page, only fixed texts,
//! reaches the state file or the record, and every stored text is cut at `MAX_TEXT`.
//!
//! Everything here is plain logic over the `VpnPlatform` trait (Windows calls: `winvpn.rs`) and the `Browser` trait (Chrome over a pipe:
//! `cdp.rs`), so every rule is tested on Linux with fakes. Durations on the monotonic clock (`Mono`) inside one process; across
//! processes only wall times can be kept, see `gap_verdict`.

use crate::json::{self, Json};
use crate::record::{Kind, Record};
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
/// Seconds the whole run has, from the worker's start.
pub const RUN_LIMIT: u64 = 300;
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
/// The longest hand-off link, in bytes.
pub const MAX_LINK: usize = 2048;
/// A run started this recently whose worker still lives is taken as busy even if the lock is not yet held (the worker is starting).
pub const START_WINDOW: i64 = 30;

/// Whether `vpn.toml` may name a start page that is not `https` (`http`, `file`): for tests only. A release build has neither a test
/// build nor the feature, so no setting of the PC's can turn it on.
pub const LOCAL_PAGES: bool = cfg!(any(test, feature = "test-pages"));

/// The text shown when the page asks for a password.
pub const SIGN_IN_DO: &str = "sign in at the PC: the VPN page asked for a password";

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
}

impl State {
    pub const ALL: [State; 6] = [State::Idle, State::Running, State::HandedOver, State::Failed, State::SignInNeeded, State::Refused];
    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Running => "running",
            State::HandedOver => "handed_over",
            State::Failed => "failed",
            State::SignInNeeded => "sign_in_needed",
            State::Refused => "refused",
        }
    }
    pub fn parse(s: &str) -> Result<State, String> {
        State::ALL.into_iter().find(|x| x.name() == s).ok_or_else(|| "the state is not one of idle, running, handed_over, failed, sign_in_needed, refused".to_string())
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
}

impl Status {
    /// No run yet (no state file).
    pub fn idle() -> Status {
        Status { state: State::Idle, step: None, since: 0, handed_over_at: None, ends_at: None, error: None, do_: None, run: 0 }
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
            ("do".into(), opt_s(&self.do_)),
            ("run".into(), Json::int(self.run as i64)),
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
        Ok(Status { state, step, since, handed_over_at: opt_i("handed_over_at")?, ends_at: opt_i("ends_at")?, error: opt_s("error")?, do_: opt_s("do")?, run: run as u64 })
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
    /// The hosts a link may name.
    pub handoff_hosts: Vec<String>,
    /// The origin whose page holds the two buttons (`https://host[:port]`). Nothing is pressed anywhere else.
    pub portal_origin: String,
    /// Origins of sign-in pages (Okta, say): nothing is pressed there; a password field there means "sign in at the PC".
    pub signin_origins: Vec<String>,
    /// No window; for tests. By default the user can see Chrome at the PC.
    pub headless: bool,
}

/// Where the main frame is, as far as the worker cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Portal,
    SignIn,
    Other,
}

impl Config {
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

fn check_host(s: &str) -> Result<String, String> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':')) {
        return Err("a handoff_hosts entry is host or host:port, with letters, digits, . - and :".into());
    }
    Ok(s.to_ascii_lowercase())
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
        if !["chrome", "start_url", "button1", "button2", "handoff_scheme", "handoff_hosts", "portal_origin", "signin_origins", "headless"].contains(&k.as_str()) {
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
    let handoff_scheme = match text_of("handoff_scheme")? {
        Some(s) => s,
        None => "f5-vpn".to_string(), // fallback: the F5 client's own scheme, named in the README; vpn.toml may change it
    };
    check_scheme(&handoff_scheme).map_err(|e| format!("vpn.toml: {e}"))?;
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
    let hosts = list_of("handoff_hosts")?.ok_or("vpn.toml: handoff_hosts is missing")?;
    if hosts.is_empty() {
        return Err("vpn.toml: handoff_hosts must name at least one host".into());
    }
    let handoff_hosts = hosts.iter().map(|h| check_host(h)).collect::<Result<Vec<_>, _>>().map_err(|e| format!("vpn.toml: {e}"))?;
    Ok(Config { chrome: need("chrome")?, start_url, button1: need("button1")?, button2: need("button2")?, handoff_scheme, handoff_hosts, portal_origin, signin_origins, headless })
}

/// The hand-off link, checked before Windows sees it: `<scheme>://<host><path-and-query>`, the host on the list, only the characters
/// `A-Za-z0-9 - . _ ~ : / ? # [ ] @ ! $ & ( ) * + , ; = %` (so no quote, space or control character), at most `MAX_LINK` bytes. The
/// answer names the host, which may be recorded (it is on the list). The reasons are fixed texts.
pub fn validate_handoff(url: &str, cfg: &Config) -> Result<String, &'static str> {
    if url.len() > MAX_LINK {
        return Err("the link is over 2048 bytes");
    }
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&()*+,;=%".contains(&b);
    if !url.bytes().all(allowed) {
        return Err("the link has a character that is not allowed");
    }
    let rest = url.strip_prefix(&format!("{}://", cfg.handoff_scheme)).ok_or("the link does not have the configured scheme")?;
    let host = rest.split(['/', '?', '#']).next().expect("split gives one piece").to_ascii_lowercase();
    if !cfg.handoff_hosts.contains(&host) {
        return Err("the link's host is not in handoff_hosts");
    }
    Ok(host)
}

/// Chrome's page, as the worker needs it. Nothing here types into a field or reads one's value. Every error text is fixed or made of
/// Chrome's own codes: never a page's exception, value, title or URL.
pub trait Browser {
    fn navigate(&mut self, url: &str) -> Result<(), String>;
    /// The main frame's origin, as Chrome knows it (not as the page says).
    fn main_origin(&mut self) -> Result<String, String>;
    /// Whether an `input[type=password]` is visible, also `position:fixed` and inside an open shadow root. The main frame only.
    fn password_visible(&mut self) -> Result<bool, String>;
    /// Whether a visible button or link carries exactly this text, while the main frame is on `origin`.
    fn button_visible(&mut self, text: &str, origin: &str) -> Result<bool, String>;
    /// Clicks that button, only while the main frame is on `origin` (checked in the same script); false if it is not there.
    fn press(&mut self, text: &str, origin: &str) -> Result<bool, String>;
    /// Drops the navigations seen so far.
    fn forget_navigations(&mut self) -> Result<(), String>;
    /// The first navigation of the main frame to this scheme, while the main frame is on `origin`, taken once. Chrome's own navigation
    /// to it is cancelled.
    fn handoff_url(&mut self, scheme: &str, origin: &str) -> Result<Option<String>, String>;
    /// Whether a certificate error was seen on any load.
    fn security_fault(&mut self) -> Result<bool, String>;
    /// Closes Chrome, waits for it to end, ends the process the helper started if it does not (also when `Browser.close` is not answered).
    fn close(&mut self) -> Result<(), String>;
    /// Blocks until Chrome has ended (the user closed it).
    fn wait_closed(&mut self);
}

/// What the cluster check found. The check is a stub for now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    NotChecked,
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
    /// The named mutex `Local\AgentWorkstationVpn`, taken without waiting: false if a run holds it. The caller keeps it until it exits.
    fn try_run_lock(&mut self) -> Result<bool, String>;
    /// The worker's side: waits up to `secs` for the lock (held by `vpn start` until it exits) and keeps it for the run.
    fn wait_run_lock(&mut self, secs: u64) -> Result<(), String>;
    /// Starts `vpn run` detached (no console window, no inherited handles); returns its process id.
    fn spawn_worker(&mut self) -> Result<u32, String>;
    /// Whether Windows has a handler registered for this URL scheme.
    fn scheme_registered(&mut self, scheme: &str) -> Result<bool, String>;
    /// Starts Chrome on the profile folder; returns the page and Chrome's process id.
    fn launch_chrome(&mut self, cfg: &Config, profile: &Path) -> Result<(Self::B, u32), String>;
    /// Hands a link to Windows (ShellExecute).
    fn open_handoff(&mut self, url: &str) -> Result<(), String>;
    /// Whether a cluster machine answers. A stub: "not checked".
    fn check_cluster(&mut self) -> Result<Checked, String>;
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

/// `vpn status`: the state file's line, or idle if there is none. Touches nothing else.
pub fn status(dirs: &Dirs) -> Result<Status, String> {
    Ok(read_state(dirs)?.unwrap_or_else(Status::idle)) // fallback: no state file means no run yet, which is idle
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
    let s = Status { state: State::Refused, step: None, since: wall, handed_over_at: None, ends_at: None, error: Some(why), do_: None, run: prior.run };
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
    match start_inner(v, dirs, token) {
        Ok(o) => o,
        Err(e) => {
            // fallback: a start that cannot go on says why in the status line and exits 5; the state file is written when it can be
            let prior = read_state(dirs).unwrap_or(None).unwrap_or_else(Status::idle);
            Outcome { code: 5, status: Status { state: State::Failed, step: Some(Step::Open), since: v.wall(), handed_over_at: None, ends_at: None, error: Some(cap(&e)), do_: None, run: prior.run } }
        }
    }
}

fn start_inner<V: VpnPlatform>(v: &mut V, dirs: &Dirs, token: &str) -> Result<Outcome, String> {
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
    if !v.try_run_lock()? {
        // a run is going: its own state, shown as running (a run waiting for the user to sign in keeps that)
        let mut s = prior;
        if s.state != State::SignInNeeded {
            s.state = State::Running;
        }
        return Ok(Outcome { code: 0, status: s });
    }
    let last = read_gap(dirs)?;
    if prior.state == State::Running {
        // the lock is free, so no worker holds it: either one is just starting, or the one of this run is gone
        let worker = match last {
            Some(g) => g.worker,
            None => 0, // fallback: no last start on file means no worker pid is known, and none is asked about
        };
        if worker != 0 && wall - prior.since < START_WINDOW && v.pid_alive(worker)? {
            return Ok(Outcome { code: 0, status: prior });
        }
        let f = Status { state: State::Failed, step: prior.step, since: wall, handed_over_at: None, ends_at: None, error: Some("the worker ended without finishing".into()), do_: None, run: prior.run };
        write_state(dirs, &f)?;
        note(&mut rec, wall, &format!("VPN run {} failed: the worker ended without finishing", prior.run))?;
        prior = f;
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
    let s = Status { state: State::Running, step: Some(Step::Open), since: wall, handed_over_at: None, ends_at: None, error: None, do_: None, run };
    // the record first: a run that cannot be recorded does not start
    note(&mut rec, wall, &format!("VPN sign-in started (run {run})"))?;
    write_state(dirs, &s)?;
    write_gap(dirs, &Gap { wall, pid: v.pid(), reached_okta: false, worker: 0 })?;
    match v.spawn_worker() {
        Ok(w) => {
            write_gap(dirs, &Gap { wall, pid: v.pid(), reached_okta: false, worker: w })?;
            Ok(Outcome { code: 0, status: s })
        }
        Err(e) => {
            let why = cap(&format!("cannot start the worker: {e}"));
            let f = Status { state: State::Failed, step: Some(Step::Open), since: v.wall(), error: Some(why.clone()), ..s };
            write_state(dirs, &f)?;
            note(&mut rec, f.since, &format!("VPN failed at step open: {why}"))?;
            Ok(Outcome { code: 5, status: f })
        }
    }
}

fn too_soon(prior: Status, n: i64) -> Outcome {
    Outcome { code: 4, status: Status { error: Some(format!("next start allowed in {n} s")), ..prior } }
}

/// How a run ended before it was handed over. The text is fixed (or Chrome's own code), never the page's.
struct Fail {
    step: Step,
    error: String,
}

enum Done {
    HandedOver,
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
    began: Mono,
}

impl<V: VpnPlatform> Run<'_, V> {
    fn put(&mut self, state: State, step: Option<Step>, error: Option<String>, do_: Option<String>, handed_over_at: Option<UnixSecs>) -> Result<(), String> {
        let since = self.v.wall();
        let ends_at = handed_over_at.map(|c| c + SESSION_SECS);
        write_state(self.dirs, &Status { state, step, since, handed_over_at, ends_at, error: error.map(|e| cap(&e)), do_, run: self.run })
    }

    fn enter(&mut self, step: Step, line: &str) -> Result<(), String> {
        self.step = step;
        self.put(State::Running, Some(step), None, None, None)?;
        let w = self.v.wall();
        note(&mut self.rec, w, &format!("VPN step {}: {line}", step.name()))
    }

    fn say(&mut self, line: &str) -> Result<(), String> {
        let w = self.v.wall();
        note(&mut self.rec, w, line)
    }

    /// Looks at the page every `POLL_MS` until `ready` is true, `limit` seconds pass, or the whole run passes `RUN_LIMIT`. Each look:
    /// a certificate error ends the run; the main frame's origin (from Chrome) decides what may happen. On `portal_origin` a visible
    /// password field is a sign-in stop and `ready` is asked (it may press); on a sign-in origin only the password field is looked
    /// for; anywhere else nothing is done but waiting. Fields are looked for in the main frame only (README).
    fn wait_for<B: Browser>(&mut self, b: &mut B, limit: u64, what: &str, mut ready: impl FnMut(&mut B, &str) -> Result<bool, String>) -> Result<Wait, Fail> {
        let step = self.step;
        let fail = |e: String| Fail { step, error: cap(&e) };
        let began = self.v.mono();
        loop {
            if b.security_fault().map_err(fail)? {
                return Err(Fail { step, error: "a certificate error stopped the run".into() });
            }
            let origin = b.main_origin().map_err(fail)?;
            let place = self.cfg.place(&origin);
            if place != Place::Other && b.password_visible().map_err(fail)? {
                return Ok(Wait::SignIn);
            }
            if place == Place::Portal && ready(b, &origin).map_err(fail)? {
                return Ok(Wait::Ready);
            }
            if self.v.mono().secs_after(began) >= limit {
                return Err(Fail { step, error: format!("timed out after {limit} s waiting for {what}") });
            }
            if self.v.mono().secs_after(self.began) >= RUN_LIMIT {
                return Err(Fail { step, error: format!("the whole run took longer than {RUN_LIMIT} s") });
            }
            self.v.sleep_ms(POLL_MS);
        }
    }

    fn drive<B: Browser>(&mut self, b: &mut B) -> Result<Done, Fail> {
        let cfg = self.cfg.clone();
        let io = |step: Step| move |e: String| Fail { step, error: cap(&e) };
        self.enter(Step::Open, "opening the VPN page").map_err(io(Step::Open))?;
        b.navigate(&cfg.start_url).map_err(io(Step::Open))?;

        self.enter(Step::Okta, "waiting for the VPN page's first button").map_err(io(Step::Okta))?;
        let g = read_gap(self.dirs).map_err(io(Step::Okta))?.ok_or_else(|| Fail { step: Step::Okta, error: "the last-start file is gone".into() })?;
        write_gap(self.dirs, &Gap { reached_okta: true, ..g }).map_err(io(Step::Okta))?;
        let b1 = cfg.button1.clone();
        if let Wait::SignIn = self.wait_for(b, OKTA_WAIT, "the VPN page's first button", |b, o| b.button_visible(&b1, o))? {
            return Ok(Done::SignIn(Step::Okta));
        }
        let portal = cfg.portal_origin.clone();

        self.enter(Step::Tunnel, "pressing the first button").map_err(io(Step::Tunnel))?;
        if !b.press(&cfg.button1, &portal).map_err(io(Step::Tunnel))? {
            return Err(Fail { step: Step::Tunnel, error: "the first button was not there when it was pressed".into() });
        }

        self.enter(Step::Start, "waiting for the second button").map_err(io(Step::Start))?;
        let b2 = cfg.button2.clone();
        if let Wait::SignIn = self.wait_for(b, STEP_WAIT, "the second button", |b, o| b.button_visible(&b2, o))? {
            return Ok(Done::SignIn(Step::Start));
        }
        b.forget_navigations().map_err(io(Step::Start))?;
        if !b.press(&cfg.button2, &portal).map_err(io(Step::Start))? {
            return Err(Fail { step: Step::Start, error: "the second button was not there when it was pressed".into() });
        }

        self.enter(Step::Client, "waiting for the VPN client's link").map_err(io(Step::Client))?;
        let mut url = None;
        let scheme = cfg.handoff_scheme.clone();
        if let Wait::SignIn = self.wait_for(b, STEP_WAIT, "the VPN client's link", |b, o| {
            url = b.handoff_url(&scheme, o)?;
            Ok(url.is_some())
        })? {
            return Ok(Done::SignIn(Step::Client));
        }
        let url = url.expect("the wait ended ready only with a link");
        // the link goes to Windows only after it has passed the check; nothing of it but its host (on the list) is kept
        let host = validate_handoff(&url, &cfg).map_err(|why| Fail { step: Step::Client, error: format!("the VPN client's link was not accepted: {why}") })?;
        self.v.open_handoff(&url).map_err(io(Step::Client))?;
        self.say(&format!("VPN client link ({}://{host}) handed to Windows", cfg.handoff_scheme)).map_err(io(Step::Client))?;

        self.enter(Step::Check, "checking that a cluster machine answers").map_err(io(Step::Check))?;
        match self.v.check_cluster().map_err(io(Step::Check))? {
            Checked::NotChecked => self.say("VPN reachability not checked (the check is not built yet)").map_err(io(Step::Check))?,
        }
        Ok(Done::HandedOver)
    }
}

/// `vpn run`: the detached worker. Returns the exit code: 0 handed over, or waiting for the user to sign in; 5 failed.
pub fn worker<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> i32 {
    match worker_inner(v, dirs) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("workstation-helper vpn run: {}", cap(&e));
            5
        }
    }
}

fn worker_inner<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<i32, String> {
    v.wait_run_lock(LOCK_WAIT)?;
    let wall = v.wall();
    let prior = read_state(dirs)?.ok_or("no state file: `vpn run` is started by `vpn start`")?;
    if prior.state != State::Running {
        return Err(format!("the state is {}, not running: `vpn run` is started by `vpn start`", prior.state.name()));
    }
    let rec = open_record(dirs, wall)?;
    let began = v.mono();
    let cfg = match std::fs::read_to_string(dirs.config()) {
        Ok(t) => parse_config(&t),
        Err(e) => Err(format!("cannot read {}: {e}", dirs.config().display())),
    };
    let placeholder = Config { chrome: String::new(), start_url: String::new(), button1: String::new(), button2: String::new(), handoff_scheme: String::new(), handoff_hosts: Vec::new(), portal_origin: String::new(), signin_origins: Vec::new(), headless: false };
    let mut run = Run { v, dirs, cfg: placeholder, rec, run: prior.run, step: Step::Open, began };
    let cfg = match cfg {
        Ok(c) => c,
        Err(e) => return finish_failed(&mut run, Fail { step: Step::Open, error: cap(&e) }, None::<&mut V::B>),
    };
    match run.v.scheme_registered(&cfg.handoff_scheme) {
        Ok(true) => {}
        Ok(false) => return finish_failed(&mut run, Fail { step: Step::Open, error: format!("Windows has no handler registered for the scheme {}", cfg.handoff_scheme) }, None::<&mut V::B>),
        Err(e) => return finish_failed(&mut run, Fail { step: Step::Open, error: cap(&e) }, None::<&mut V::B>),
    }
    run.cfg = cfg.clone();
    run.enter(Step::Open, "starting Chrome")?;
    let (mut browser, pid) = match run.v.launch_chrome(&cfg, &dirs.profile()) {
        Ok(x) => x,
        Err(e) => return finish_failed(&mut run, Fail { step: Step::Open, error: cap(&format!("cannot start Chrome: {e}")) }, None::<&mut V::B>),
    };
    run.say(&format!("VPN Chrome started (process {pid})"))?;
    match run.drive(&mut browser) {
        Ok(Done::HandedOver) => {
            let c = run.v.wall();
            run.put(State::HandedOver, None, None, None, Some(c))?;
            run.say("VPN link handed over to the VPN client")?;
            if let Err(e) = browser.close() {
                let w = run.v.wall();
                note_problem(&mut run.rec, w, &format!("VPN Chrome: {e}"))?;
            }
            Ok(0)
        }
        Ok(Done::SignIn(step)) => {
            run.put(State::SignInNeeded, Some(step), None, Some(SIGN_IN_DO.into()), None)?;
            run.say("VPN sign-in needed at the PC: the VPN page asked for a password; Chrome is left open")?;
            // Chrome ends when its pipe closes, so the worker stays until the user closes Chrome
            browser.wait_closed();
            Ok(0)
        }
        Err(f) => finish_failed(&mut run, f, Some(&mut browser)),
    }
}

fn finish_failed<V: VpnPlatform>(run: &mut Run<'_, V>, f: Fail, browser: Option<&mut impl Browser>) -> Result<i32, String> {
    run.put(State::Failed, Some(f.step), Some(f.error.clone()), None, None)?;
    run.say(&format!("VPN failed at step {}: {}", f.step.name(), f.error))?;
    if let Some(b) = browser {
        if let Err(e) = b.close() {
            let w = run.v.wall();
            note_problem(&mut run.rec, w, &format!("VPN Chrome: {e}"))?;
        }
    }
    Ok(5)
}

/// After a panic in the worker: the state says failed, so the next start is not left waiting on a run that is gone.
pub fn record_panic(dirs: &Dirs, wall: UnixSecs, why: &str) -> Result<(), String> {
    let prior = read_state(dirs)?.unwrap_or_else(Status::idle); // fallback: a panic with no readable state still writes a failed one, with run 0
    write_state(dirs, &Status { state: State::Failed, step: prior.step, since: wall, handed_over_at: None, ends_at: None, error: Some(format!("the worker stopped after an internal error ({})", cap(why))), do_: None, run: prior.run })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const PORTAL: &str = "https://portal.test";
    const SIGNIN: &str = "https://signin.test";

    /// What the fake page shows, by the fake clock's second.
    struct Page {
        password_at: Option<u64>,
        button1_at: Option<u64>,
        button2_at: Option<u64>,
        link_at: Option<u64>,
        link: String,
        origin: String,
        /// The main frame is on this origin from this second.
        moves_to: Option<(u64, String)>,
        cert_error_at: Option<u64>,
        pressed: Vec<(String, String)>,
        closed: bool,
        waited_closed: bool,
        navigated: Vec<String>,
    }

    impl Default for Page {
        fn default() -> Page {
            Page {
                password_at: None,
                button1_at: Some(1),
                button2_at: Some(2),
                link_at: Some(2),
                link: "f5-vpn-test://vpn.test/?session=SECRET-LINK".into(),
                origin: PORTAL.into(),
                moves_to: None,
                cert_error_at: None,
                pressed: Vec::new(),
                closed: false,
                waited_closed: false,
                navigated: Vec::new(),
            }
        }
    }

    struct FakeB {
        page: Rc<RefCell<Page>>,
        t: Rc<Cell<u64>>,
        seen_link: bool,
    }

    impl FakeB {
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
        fn main_origin(&mut self) -> Result<String, String> {
            Ok(self.origin())
        }
        fn password_visible(&mut self) -> Result<bool, String> {
            Ok(self.page.borrow().password_at.is_some_and(|a| self.t.get() >= a))
        }
        fn button_visible(&mut self, text: &str, origin: &str) -> Result<bool, String> {
            if self.origin() != origin {
                return Ok(false);
            }
            let p = self.page.borrow();
            let at = if text == "Tunnel" { p.button1_at } else { p.button2_at };
            Ok(at.is_some_and(|a| self.t.get() >= a))
        }
        fn press(&mut self, text: &str, origin: &str) -> Result<bool, String> {
            if self.origin() != origin {
                return Ok(false);
            }
            let o = self.origin();
            self.page.borrow_mut().pressed.push((text.into(), o));
            Ok(true)
        }
        fn forget_navigations(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn handoff_url(&mut self, _scheme: &str, origin: &str) -> Result<Option<String>, String> {
            let p = self.page.borrow();
            let ready = p.link_at.is_some_and(|a| self.t.get() >= a) && p.pressed.iter().any(|(x, _)| x == "Start") && self.origin() == origin;
            if ready && !self.seen_link {
                self.seen_link = true;
                return Ok(Some(p.link.clone()));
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
        fn wait_closed(&mut self) {
            self.page.borrow_mut().waited_closed = true;
        }
    }

    struct Fake {
        wall: Rc<Cell<i64>>,
        t: Rc<Cell<u64>>,
        page: Rc<RefCell<Page>>,
        lock_free: bool,
        spawned: u32,
        spawn_fails: bool,
        chrome_fails: bool,
        registered: bool,
        alive: Vec<u32>,
        opened: Rc<RefCell<Vec<String>>>,
        ms: u64,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                wall: Rc::new(Cell::new(1_800_000_000)),
                t: Rc::new(Cell::new(0)),
                page: Rc::new(RefCell::new(Page::default())),
                lock_free: true,
                spawned: 0,
                spawn_fails: false,
                chrome_fails: false,
                registered: true,
                alive: Vec::new(),
                opened: Rc::new(RefCell::new(Vec::new())),
                ms: 0,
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
            Ok(self.lock_free)
        }
        fn wait_run_lock(&mut self, _: u64) -> Result<(), String> {
            Ok(())
        }
        fn spawn_worker(&mut self) -> Result<u32, String> {
            if self.spawn_fails {
                return Err("no such file".into());
            }
            self.spawned += 1;
            Ok(999)
        }
        fn scheme_registered(&mut self, _: &str) -> Result<bool, String> {
            Ok(self.registered)
        }
        fn launch_chrome(&mut self, _: &Config, _: &Path) -> Result<(FakeB, u32), String> {
            if self.chrome_fails {
                return Err("chrome.exe not found".into());
            }
            Ok((FakeB { page: self.page.clone(), t: self.t.clone(), seen_link: false }, 1234))
        }
        fn open_handoff(&mut self, url: &str) -> Result<(), String> {
            self.opened.borrow_mut().push(url.into());
            Ok(())
        }
        fn check_cluster(&mut self) -> Result<Checked, String> {
            Ok(Checked::NotChecked)
        }
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const CFG: &str = "chrome = 'C:\\x\\chrome.exe'\nstart_url = \"https://vpn.example.invalid/\"\nbutton1 = \"Tunnel\"\nbutton2 = \"Start\"\nhandoff_scheme = \"f5-vpn-test\"\nhandoff_hosts = [\"vpn.test\"]\nportal_origin = \"https://portal.test\"\nsignin_origins = [\"https://signin.test\"]\n";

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
        write_state(&d, &Status { state: State::HandedOver, step: None, since: f.wall(), handed_over_at: Some(f.wall()), ends_at: Some(f.wall() + 36000), error: None, do_: None, run: 1 }).unwrap();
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
        assert!(!all.contains("SECRET-LINK") && !all.contains("session="), "the link is not kept: {all}");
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
            assert_eq!(s.do_.as_deref(), Some("sign in at the PC: the VPN page asked for a password"));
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
        let keys = ["state", "step", "since", "handed_over_at", "ends_at", "error", "do", "run"];
        let mut all = vec![Status::idle()];
        for s in State::ALL {
            for st in Step::ALL {
                all.push(Status { state: s, step: Some(st), since: 5, handed_over_at: Some(7), ends_at: Some(36007), error: Some("e \"x\"".into()), do_: Some("d".into()), run: 3 });
            }
            all.push(Status { state: s, step: None, since: 5, handed_over_at: None, ends_at: None, error: None, do_: None, run: 0 });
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
        assert_eq!(status(&d).unwrap(), Status::idle(), "no file is idle");
        assert!(!d.state().exists(), "status writes nothing");
        std::fs::write(d.state(), "not json").unwrap();
        assert!(status(&d).unwrap_err().contains("vpn-state.json"));
        let s = Status { state: State::HandedOver, step: None, since: 9, handed_over_at: Some(9), ends_at: Some(36009), error: None, do_: None, run: 4 };
        write_state(&d, &s).unwrap();
        assert_eq!(status(&d).unwrap(), s);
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

    /// Fault 1: the link.
    #[test]
    fn the_handoff_link_is_checked_character_by_character_and_by_host() {
        let c = cfg();
        assert_eq!(validate_handoff("f5-vpn-test://vpn.test/?server=a&x=1#f", &c), Ok("vpn.test".to_string()));
        assert_eq!(validate_handoff("f5-vpn-test://VPN.test", &c), Ok("vpn.test".to_string()), "a host is compared in lower case");
        for (bad, why) in [
            ("f5-vpn-test:x\" /injected \"arg two", "character"),
            ("f5-vpn-test://vpn.test/?a=b\" c", "character"),
            ("f5-vpn-test://vpn.test/'x", "character"),
            ("f5-vpn-test://vpn.test/a b", "character"),
            ("f5-vpn-test://vpn.test/a\tb", "character"),
            ("f5-vpn-test://vpn.test/a\nb", "character"),
            ("f5-vpn-test://vpn.test/a\\b", "character"),
            ("f5-vpn-test://vpn.test/<x>", "character"),
            ("f5-vpn-test://attacker.example/?server=attacker.example", "host"),
            ("f5-vpn-test://vpn.test.attacker.example/", "host"),
            ("f5-vpn-test://vpn.test@attacker.example/", "host"),
            ("f5-vpn-test://attacker.example@vpn.test/", "host"),
            ("f5-vpn-test:/vpn.test/", "scheme"),
            ("f5-vpn-test:vpn.test", "scheme"),
            ("other://vpn.test/", "scheme"),
            ("https://vpn.test/", "scheme"),
        ] {
            let e = validate_handoff(bad, &c).unwrap_err();
            assert!(e.contains(why), "{bad:?} gave {e:?}");
        }
        let long = format!("f5-vpn-test://vpn.test/{}", "a".repeat(MAX_LINK));
        assert!(validate_handoff(&long, &c).unwrap_err().contains("2048"));
        let edge = format!("f5-vpn-test://vpn.test/{}", "a".repeat(MAX_LINK - "f5-vpn-test://vpn.test/".len()));
        assert_eq!(edge.len(), MAX_LINK);
        assert!(validate_handoff(&edge, &c).is_ok());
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
    fn config_refuses_web_and_script_schemes_and_needs_hosts() {
        let base = |extra: &str| format!("chrome = 'c'\nstart_url = \"https://v.example/\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"https://v.example\"\nhandoff_hosts = [\"h.example\"]\n{extra}");
        assert!(parse_config_with(&base("handoff_scheme = \"f5-vpn\"\n"), false).is_ok());
        for s in ["http", "https", "file", "javascript", "data", "ftp", "about", "blob", "mailto", "chrome", "HTTP", "x y", "1a", ""] {
            let e = parse_config_with(&base(&format!("handoff_scheme = \"{s}\"\n")), false);
            assert!(e.is_err(), "scheme {s:?} was accepted");
        }
        assert!(parse_config_with(&base("handoff_scheme = \"f5-vpn\"\nhandoff_hosts = []\n").replace("handoff_hosts = [\"h.example\"]\n", ""), false).unwrap_err().contains("handoff_hosts"));
        assert!(parse_config_with(&base("").replace("handoff_hosts = [\"h.example\"]\n", "handoff_hosts = [\"h.example/x\"]\n"), false).unwrap_err().contains("handoff_hosts"));
        assert!(parse_config_with(&base("").replace("handoff_hosts = [\"h.example\"]\n", "handoff_hosts = []\n"), false).unwrap_err().contains("at least one"));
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
        let t = |url: &str| format!("chrome = 'c'\nstart_url = \"{url}\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"https://v.example\"\nhandoff_hosts = [\"h.example\"]\n");
        assert!(parse_config_with(&t("https://v.example/x"), false).is_ok());
        for u in ["http://v.example/", "file:///C:/x.html", "javascript:alert(1)", "data:text/html,x", "ftp://v.example/", "about:blank"] {
            assert!(parse_config_with(&t(u), false).unwrap_err().contains("https"), "{u}");
            if u.starts_with("http://") || u.starts_with("file:") {
                assert!(parse_config_with(&t(u), true).is_ok(), "{u} is for the test switch");
            } else {
                assert!(parse_config_with(&t(u), true).is_err(), "{u}");
            }
        }
        let o = |o: &str| format!("chrome = 'c'\nstart_url = \"https://v.example/\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"{o}\"\nhandoff_hosts = [\"h.example\"]\n");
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
    fn a_password_field_on_a_sign_in_origin_is_a_sign_in_stop_but_on_an_unknown_one_it_is_ignored() {
        let d = scratch("pw-signin");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.origin = SIGNIN.into();
            p.password_at = Some(2);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::SignInNeeded);
        assert!(f.page.borrow().pressed.is_empty());
        let d = scratch("pw-other");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.origin = "https://evil.test".into();
            p.password_at = Some(0);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5, "an unknown origin is only waited out");
    }

    /// Fault 3: the page's data stays out of the files.
    #[test]
    fn browser_errors_are_cut_and_every_stored_text_is_at_most_200_characters() {
        assert_eq!(cap(&"x".repeat(500)).chars().count(), MAX_TEXT);
        assert_eq!(cap("é".repeat(300).as_str()).chars().count(), MAX_TEXT, "by characters, not bytes");
        let long = "A".repeat(5000);
        let s = Status { state: State::Failed, step: None, since: 1, handed_over_at: None, ends_at: None, error: Some(long.clone()), do_: Some(long), run: 1 };
        let back = Status::from_json(&s.line()).unwrap();
        assert_eq!(back.error.unwrap().chars().count(), MAX_TEXT);
        assert_eq!(back.do_.unwrap().chars().count(), MAX_TEXT);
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
        write_state(&d, &Status { state: State::Running, step: Some(Step::Open), since: f.wall(), handed_over_at: None, ends_at: None, error: None, do_: None, run: 1 }).unwrap();
        assert_eq!(worker(&mut f, &d), 5);
        assert!(f.page.borrow().navigated.is_empty());
    }

    /// Fault 6: true states.
    #[test]
    fn a_refused_start_never_overwrites_the_state() {
        for st in [State::SignInNeeded, State::HandedOver, State::Running, State::Failed, State::Idle] {
            let d = scratch("refuse-keeps");
            let s = Status { state: st, step: if st == State::SignInNeeded { Some(Step::Okta) } else { None }, since: 11, handed_over_at: (st == State::HandedOver).then_some(5), ends_at: (st == State::HandedOver).then_some(36005), error: None, do_: None, run: 3 };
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
        assert_eq!((c.portal_origin.as_str(), c.signin_origins.as_slice(), c.handoff_hosts.as_slice()), ("https://portal.test", &["https://signin.test".to_string()][..], &["vpn.test".to_string()][..]));
        let t = "# c\nchrome = \"C:\\\\a b\\\\c.exe\" # trailing\nstart_url = \"https://x.test/\"\nbutton1 = \"A\"\nbutton2 = \"B\"\nportal_origin = 'https://x.test'\nhandoff_hosts = ['a.test', \"b.test:8443\"] # two\nheadless = true\n";
        let c = parse_config(t).unwrap();
        assert_eq!((c.chrome.as_str(), c.handoff_scheme.as_str(), c.headless), ("C:\\a b\\c.exe", "f5-vpn", true));
        assert_eq!(c.handoff_hosts, ["a.test", "b.test:8443"]);
        assert!(c.signin_origins.is_empty());
        assert!(parse_config("chrome = \"x\"\n").unwrap_err().contains("is missing"));
        assert!(parse_config(&format!("{CFG}extra = \"x\"\n")).unwrap_err().contains("unknown key"));
        assert!(parse_config(&format!("{CFG}headless = maybe\n")).unwrap_err().contains("headless"));
        assert!(parse_config(&format!("{CFG}handoff_hosts = [\"x\"]\n")).unwrap_err().contains("duplicate"));
        assert!(parse_config(&CFG.replace("handoff_hosts = [\"vpn.test\"]", "handoff_hosts = \"x\"")).unwrap_err().contains("list"));
        assert!(parse_config("chrome = \"C:\\x\"\n").unwrap_err().contains("escape"));
        assert!(parse_config(&CFG.replace("chrome = 'C:\\x\\chrome.exe'", "chrome = \"\"")).unwrap_err().contains("non-empty"));
        assert!(parse_config("chrome\n").unwrap_err().contains("line 1"));
    }
}
