//! `workstation-helper vpn start|status|view|run`: reconnect the university VPN from a tap on the phone or the dashboard. The dashboard,
//! in WSL, runs `vpn start --token HEX`; that checks a one-use token, keeps one run at a time and one run per 10 minutes, and starts a
//! detached `vpn run`, the worker. The worker opens the VPN page in a Chrome profile of its own (`--headless=new`), waits for the page,
//! presses two buttons by their visible text, and then watches for the VPN client's process: Chrome opens the client itself, exactly as
//! when the user clicks, because the profile holds one "allow" pair (the portal's origin and the client's scheme). Okta, on the user's
//! phone, is the real gate. The helper types nothing; a password is typed by the user through the live view (`vpn view`, `view.rs`).
//!
//! The page Chrome shows is hostile (spec_vpn_fix1.md): it may try to get buttons pressed on another origin, or to write its own data into
//! the helper's files. So: nothing is pressed unless the top document is on `portal_origin`, checked inside the press itself; no text of
//! the page, only fixed texts, reaches the state file or the record, and every stored text is cut at `MAX_TEXT`.
//!
//! Everything here is plain logic over the `VpnPlatform` trait (Windows calls: `winvpn.rs`) and the `Browser` trait (Chrome over a pipe:
//! `cdp.rs`), so every rule is tested on Linux with fakes. Durations on the monotonic clock (`Mono`) inside one process; across
//! processes only wall times can be kept, see `gap_verdict`.

use crate::json::{self, Json};
use crate::record::{Kind, Record};
use crate::policy;
use crate::profile;
use crate::view::{self, Cmd};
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
/// Seconds, from the second button, that the run watches for the VPN client's process.
pub const CLIENT_WAIT: u64 = 300;
/// Seconds after Chrome was asked to open the client with no client process, before the state says Chrome is asking.
pub const ASKED_SECS: u64 = 5;
/// `vpn start` tries the run lock again for this long (milliseconds) before it takes a held lock for a run.
pub const LOCK_RETRY_MS: u64 = 2000;
const LOCK_RETRY_STEP_MS: u64 = 100;

/// Seconds the whole run has, from the worker's start: the first button, the second, and the watch for the client, with what a person
/// signing in needs between them.
pub const RUN_LIMIT: u64 = OKTA_WAIT + if MANUAL_WAIT > 2 * STEP_WAIT + CLIENT_WAIT { MANUAL_WAIT } else { 2 * STEP_WAIT + CLIENT_WAIT } + 60;
/// Seconds, in manual mode (no button names), from the portal's page showing, that the run waits for the user's own taps to start the client.
pub const MANUAL_WAIT: u64 = 600;
/// Seconds the main frame must stay on the portal, with no password field, before manual mode says "Signed in" (a page that is about to
/// redirect to sign-in is not yet signed in).
pub const MANUAL_SETTLE: u64 = 3;
/// Lost script contexts (the page navigated under a look or a press) a run may have; more ends it as failed.
pub const MAX_LOST: u32 = 20;
/// Seconds the worker waits for `vpn start` to let go of the run lock.
pub const LOCK_WAIT: u64 = 10;
/// Pause between looks at the page.
pub const POLL_MS: u64 = 500;
/// The finest pause inside a poll: the live view is served between the pieces.
const NAP_MS: u64 = 100;
/// The shortest token, in hex digits.
pub const TOKEN_MIN_LEN: usize = 16;
/// The longest text stored in the state file or the record, in characters.
pub const MAX_TEXT: usize = 200;
/// A run started this recently whose worker still lives is taken as busy even if the lock is not yet held (the worker is starting).
pub const START_WINDOW: i64 = 30;

/// Whether `vpn.toml` may name a portal page that is not `https` (`http`, `file`): for tests only. A release build has neither a test
/// build nor the feature, so no setting of the PC's can turn it on.
pub const LOCAL_PAGES: bool = cfg!(any(test, feature = "test-pages"));

/// What the state tells the user when a password is asked for.
pub const PASSWORD_DO: &str = "a password is asked for: open the live view to type it (never typed by the helper)";
/// What the state tells the user at the portal in manual mode (no button names in `vpn.toml`).
pub const MANUAL_DO: &str = "Signed in: tap the VPN buttons on the VPN page in the live view";
/// What the state tells the user while the phone's approval is awaited.
pub const APPROVAL_DO: &str = "approve the sign-in on your phone";

/// Cuts a text to `MAX_TEXT` characters.
pub fn cap(s: &str) -> String {
    s.chars().take(MAX_TEXT).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Running,
    /// A password field shows on the portal or a sign-in site; the run waits and never types.
    PasswordNeeded,
    /// The second button is pressed: the phone's approval, and then the client's start, are awaited.
    WaitingForApproval,
    /// The VPN client's process appeared. Whether the tunnel then came up is not checked.
    ConnectedClientStarted,
    /// Chrome asked to open the client, and no client process came: Chrome's own box is waiting for someone.
    ChromeAsked,
    Failed,
    Refused,
}

impl State {
    pub const ALL: [State; 8] = [State::Idle, State::Running, State::PasswordNeeded, State::WaitingForApproval, State::ConnectedClientStarted, State::ChromeAsked, State::Failed, State::Refused];

    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Running => "running",
            State::PasswordNeeded => "password_needed",
            State::WaitingForApproval => "waiting_for_approval",
            State::ConnectedClientStarted => "connected_client_started",
            State::ChromeAsked => "chrome_asked",
            State::Failed => "failed",
            State::Refused => "refused",
        }
    }

    pub fn parse(s: &str) -> Result<State, String> {
        State::ALL.into_iter().find(|x| x.name() == s).ok_or_else(|| "the state is not one of idle, running, password_needed, waiting_for_approval, connected_client_started, chrome_asked, failed, refused".to_string())
    }

    /// The states of a run that is going: the live view is accepted in these (and only while the worker lives, `Status::live`).
    pub fn is_going(self) -> bool {
        matches!(self, State::Running | State::PasswordNeeded | State::WaitingForApproval)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Open,
    Portal,
    Tunnel,
    Start,
    Client,
}

impl Step {
    pub const ALL: [Step; 5] = [Step::Open, Step::Portal, Step::Tunnel, Step::Start, Step::Client];
    pub fn name(self) -> &'static str {
        match self {
            Step::Open => "open",
            Step::Portal => "portal",
            Step::Tunnel => "tunnel",
            Step::Start => "start",
            Step::Client => "client",
        }
    }
    pub fn parse(s: &str) -> Result<Step, String> {
        Step::ALL.into_iter().find(|x| x.name() == s).ok_or_else(|| "the step is not one of open, portal, tunnel, start, client".to_string())
    }
}

/// What `vpn status` prints and the state file holds: every field always present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub step: Option<Step>,
    pub since: UnixSecs,
    /// The run's worker is alive and waiting or working (the state is a waiting one), or it has ended and the state is final. Status
    /// rewrites only a live state whose worker is gone (review 6b.2).
    pub live: bool,
    pub error: Option<String>,
    pub do_: Option<String>,
    /// A Chrome policy that may block or auto-allow the client's link: a fixed text, never a policy's own words.
    pub warning: Option<String>,
    pub run: u64,
}

impl Status {
    /// No run yet (no state file).
    pub fn idle() -> Status {
        Status { state: State::Idle, step: None, since: 0, live: false, error: None, do_: None, warning: None, run: 0 }
    }

    pub fn to_json(&self) -> Json {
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
            ("live".into(), Json::Bool(self.live)),
            ("error".into(), opt_s(&self.error)),
            ("do".into(), opt_s(&self.do_)),
            ("warning".into(), opt_s(&self.warning)),
            ("run".into(), Json::int(self.run as i64)),
        ])
    }

    /// Reads a state file's text; a missing field or one of the wrong kind is an error naming it.
    pub fn from_json(text: &str) -> Result<Status, String> {
        let j = json::parse(text)?;
        let field = |k: &str| j.get(k).ok_or_else(|| format!("the state has no field {k:?}"));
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
        let live = field("live")?.as_bool().ok_or("field \"live\" is not true or false")?;
        Ok(Status { state, step, since, live, error: opt_s("error")?, do_: opt_s("do")?, warning: opt_s("warning")?, run: run as u64 })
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
        // a `test-pages` build only: a release helper has no variable that moves its files
        if cfg!(feature = "test-pages") {
            if let Some(d) = std::env::var_os("WORKSTATION_HELPER_VPN_DIR") {
                return Ok(Dirs { root: d.into() });
            }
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
    /// The live view's own token: the same mechanism as `token`, another name, so a start token never opens a view.
    pub fn view_token(&self) -> PathBuf {
        self.root.join("vpn-view-token")
    }
    /// The live view's channel name for the run that is going (written by its worker, in the user's own folder).
    pub fn view_pipe(&self) -> PathBuf {
        self.root.join("vpn-view-pipe")
    }
    pub fn gap(&self) -> PathBuf {
        self.root.join("vpn-last-start")
    }
    /// How many starts have been let through (each can raise an approval on the user's phone), one number.
    pub fn alerts(&self) -> PathBuf {
        self.root.join("vpn-phone-alerts")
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
    pub fn record(&self) -> PathBuf {
        self.root.join("helper").join("record.tsv")
    }
}

/// `vpn.toml`: nothing of the university is in the repo; the README shows a placeholder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub chrome: String,
    /// `https://...` (a test build may also take `http` and `file`): the page Chrome opens.
    pub portal_url: String,
    /// The two button names; both empty is manual mode (`manual()`): the helper presses nothing, the user taps in the live view.
    pub button1: String,
    pub button2: String,
    /// The scheme of the VPN client's link (`f5-vpn`): the one pair the profile allows, for the portal's origin.
    pub scheme: String,
    /// The VPN client's program name (`f5vpn.exe`): its process appearing after the second button is the run's success.
    pub client_exe: String,
    /// The origin whose page holds the two buttons (`https://host[:port]`). Nothing is pressed anywhere else.
    pub portal_origin: String,
    /// Origins of sign-in pages (Okta, say): nothing is pressed there; a password field there means "password needed".
    pub signin_origins: Vec<String>,
}

/// Where the main frame is, as far as the worker cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Portal,
    SignIn,
    Other,
}

impl Config {
    /// The hosts the config names (portal page, portal, sign-in pages), lower case, for the policy check.
    pub fn hosts(&self) -> Vec<String> {
        let mut v: Vec<String> = [self.portal_url.as_str(), self.portal_origin.as_str()].into_iter().chain(self.signin_origins.iter().map(String::as_str)).map(host_of_url).collect();
        v.retain(|h| !h.is_empty());
        v
    }

    /// The origins the live view may drive: the portal's and the sign-in sites'.
    pub fn origins(&self) -> Vec<String> {
        std::iter::once(self.portal_origin.clone()).chain(self.signin_origins.iter().cloned()).collect()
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

    /// Whether the origin is one the live view may allow once (the portal's, or a configured sign-in origin).
    pub fn is_known_origin(&self, origin: &str) -> bool {
        self.place(origin) != Place::Other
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
        _ => Err("a value is a quoted string or a list of them".into()),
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

fn check_portal_url(s: &str, local_ok: bool) -> Result<(), String> {
    let scheme_ok = s.starts_with("https://") || (local_ok && (s.starts_with("http://") || s.starts_with("file:///")));
    if !scheme_ok {
        return Err("portal_url must start with https://".into());
    }
    if s.len() > 2048 || s.bytes().any(|b| b <= b' ' || b == 0x7f || b == b'"' || b == b'\'') {
        return Err("portal_url has a space, a quote, a control character, or is over 2048 bytes".into());
    }
    Ok(())
}

/// Schemes that are never a VPN client's: web, file and script schemes, and the ones that open Windows or Chrome itself.
const DENIED_SCHEMES: [&str; 17] = ["http", "https", "file", "javascript", "data", "ftp", "ws", "wss", "about", "chrome", "blob", "mailto", "view-source", "filesystem", "chrome-extension", "ms-msdt", "search-ms"];

pub fn check_scheme(s: &str) -> Result<(), String> {
    let ok = !s.is_empty() && s.as_bytes()[0].is_ascii_lowercase() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'-'));
    if !ok {
        return Err("scheme must be lowercase letters, digits, + . -".into());
    }
    if DENIED_SCHEMES.contains(&s) {
        return Err(format!("scheme {s:?} is not allowed: it must be a custom scheme with a Windows handler"));
    }
    Ok(())
}

/// The folders a Chrome program may be in: Program Files (both), and the per-user Chrome folder.
fn chrome_roots() -> Vec<String> {
    let mut v = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(d) = std::env::var_os(var) {
            v.push(d.to_string_lossy().into_owned());
        }
    }
    if let Some(d) = std::env::var_os("LOCALAPPDATA") {
        v.push(format!("{}\\Google\\Chrome\\Application", d.to_string_lossy()));
    }
    v
}

/// `chrome` must be a file named chrome.exe below one of `roots` (compared without regard to case, `/` and `\\` alike, no `..`).
pub fn check_chrome(path: &str, roots: &[String]) -> Result<(), String> {
    let norm = |s: &str| s.replace('/', "\\").to_ascii_lowercase();
    let p = norm(path);
    if p.split('\\').any(|c| c == "..") {
        return Err("the path has a .. in it".into());
    }
    if p.rsplit('\\').next() != Some("chrome.exe") {
        return Err("the program must be named chrome.exe".into());
    }
    let inside = roots.iter().any(|r| {
        let r = norm(r);
        let r = r.trim_end_matches('\\');
        !r.is_empty() && p.len() > r.len() + 1 && p.starts_with(r) && p.as_bytes()[r.len()] == b'\\'
    });
    if inside {
        Ok(())
    } else {
        Err("the program must be below Program Files, Program Files (x86) or %LOCALAPPDATA%\\Google\\Chrome\\Application".into())
    }
}

/// A program's file name: letters, digits and . _ - , ending in `.exe`, no folder.
pub fn check_exe(s: &str) -> Result<(), String> {
    let ok = s.len() > 4 && s.len() <= 64 && s.to_ascii_lowercase().ends_with(".exe") && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err("client_exe is a program's file name ending in .exe, with no folder (letters, digits, . _ -)".into())
    }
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
        if !["chrome", "portal_url", "button1", "button2", "scheme", "client_exe", "portal_origin", "signin_origins"].contains(&k.as_str()) {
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
    let scheme = text_of("scheme")?.unwrap_or_else(|| "f5-vpn".to_string()); // fallback: the F5 client's own scheme, named in the README
    check_scheme(&scheme).map_err(|e| format!("vpn.toml: {e}"))?;
    if !(scheme == "f5-vpn" || (local_ok && scheme == "f5-vpn-test")) {
        return Err(format!("vpn.toml: scheme {scheme:?} is not allowed: the only scheme this helper opens is f5-vpn"));
    }
    let client_exe = text_of("client_exe")?.unwrap_or_else(|| "f5vpn.exe".to_string()); // fallback: the F5 client's own program name, named in the README; vpn.toml may change it
    check_exe(&client_exe).map_err(|e| format!("vpn.toml: {e}"))?;
    let portal_url = need("portal_url")?;
    check_portal_url(&portal_url, local_ok).map_err(|e| format!("vpn.toml: {e}"))?;
    let portal_origin = check_origin(&need("portal_origin")?, local_ok).map_err(|e| format!("vpn.toml: portal_origin: {e}"))?;
    if crate::cdp::origin_of(&portal_url) != portal_origin {
        return Err("vpn.toml: portal_url must be on portal_origin".into());
    }
    let chrome = need("chrome")?;
    let signin_origins = match list_of("signin_origins")? {
        Some(l) => l.iter().map(|o| check_origin(o, local_ok)).collect::<Result<Vec<_>, _>>().map_err(|e| format!("vpn.toml: signin_origins: {e}"))?,
        None => Vec::new(), // fallback: no separate sign-in origins are named; the README says what that means
    };
    if !local_ok {
        check_chrome(&chrome, &chrome_roots()).map_err(|e| format!("vpn.toml: chrome: {e}"))?;
    }
    let (button1, button2) = match (text_of("button1")?, text_of("button2")?) {
        (Some(a), Some(b)) => (a, b),
        (None, None) => (String::new(), String::new()), // fallback: manual mode, named in the README: no button names, the user taps
        _ => return Err("vpn.toml: button1 and button2 must both be given or both left out".into()),
    };
    Ok(Config { chrome, portal_url, button1, button2, scheme, client_exe, portal_origin, signin_origins })
}

impl Config {
    /// No button names: the helper presses nothing anywhere.
    pub fn manual(&self) -> bool {
        self.button1.is_empty() && self.button2.is_empty()
    }
}

/// Chrome's page, as the worker needs it. Nothing here reads a field's value. Every error text is fixed or made of Chrome's own codes:
/// never a page's exception, value, title or URL.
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
    /// Whether a certificate error was seen on any load.
    fn security_fault(&mut self) -> Result<bool, String>;
    /// Texts for the record about what happened to the browser's tabs since the last call (a new tab was closed or taken over).
    fn notes(&mut self) -> Result<Vec<String>, String>;
    /// Drops the requests for the client's scheme seen so far.
    fn forget_asked(&mut self) -> Result<(), String>;
    /// The oldest request for the client's scheme not yet taken (a frame, or the page, was navigated to it), with the origin of the document
    /// that asked (empty if not known). Chrome itself decides what happens to it.
    fn asked(&mut self) -> Result<Option<Asked>, String>;
    /// Starts sending the page's pictures (JPEG, quality 60, at most 780 wide).
    fn screencast_start(&mut self) -> Result<(), String>;
    fn screencast_stop(&mut self) -> Result<(), String>;
    /// The next picture, if one is ready and enough time has passed since the last (at most 4 a second).
    fn screencast_frame(&mut self) -> Result<Option<ViewFrame>, String>;
    /// A press and release of the left button at a point of the last picture (its own pixels).
    fn tap(&mut self, x: i64, y: i64) -> Result<(), String>;
    /// Types text into the focused field of the page.
    fn insert_text(&mut self, text: &str) -> Result<(), String>;
    fn key(&mut self, key: Key) -> Result<(), String>;
    /// Closes Chrome, waits for it to end, ends the process the helper started if it does not (also when `Browser.close` is not answered).
    fn close(&mut self) -> Result<(), String>;
    /// Whether the Chrome process the helper started has ended (asked of its handle).
    fn ended(&mut self) -> Result<bool, String>;
    /// After Chrome was closed, at success: ends every process left in Chrome's job except the client (a process of this program name that
    /// started at or after `since`), waits until they are gone, and lets the client outlive the worker. Any other exit keeps the kill.
    fn release_client(&mut self, client_exe: &str, since: UnixSecs) -> Result<(), String>;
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

/// A key the live view may send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Tab,
    Backspace,
}

/// One picture of the page, for the live view: a base64 JPEG and its size in pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewFrame {
    pub data: String,
    pub w: u32,
    pub h: u32,
}

/// A request for the client's scheme: Chrome was asked to open the client. `origin` is the origin of the document that asked, as Chrome's
/// own events say (empty if the frame was never seen).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked {
    pub origin: String,
}

/// What one look at the main page shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageLook {
    pub origin: String,
    pub password: bool,
}

/// How long the profile wipe waits for Chrome's process to end after its pipe closed, and how often it looks.
const ENDED_WAIT_MS: u64 = 10_000;
const ENDED_STEP_MS: u64 = 100;

/// The worker's side of the live view's channel: one viewer at a time. Lines are whole; a viewer that has gone is an error.
pub trait ViewLink {
    /// Whether a viewer is connected (one that arrived since the last call is accepted).
    fn connected(&mut self) -> Result<bool, String>;
    /// One whole line the viewer sent, if one is waiting.
    fn read_line(&mut self) -> Result<Option<String>, String>;
    fn write_line(&mut self, line: &str) -> Result<(), String>;
    /// Ends this viewer; the next one may connect.
    fn hang_up(&mut self);
}

/// The viewer's two ends of the worker's channel: lines from the worker, and lines to it.
pub type ViewPipes = (Box<dyn std::io::BufRead + Send>, Box<dyn std::io::Write + Send>);

/// What the VPN logic needs from the system. The Windows one is `winvpn::WinVpn`; tests use a fake.
pub trait VpnPlatform {
    type B: Browser;
    type L: ViewLink;
    fn wall(&self) -> UnixSecs;
    fn mono(&self) -> Mono;
    fn sleep_ms(&mut self, ms: u64);
    fn pid(&self) -> u32;
    /// Whether a process with this id runs.
    fn pid_alive(&mut self, pid: u32) -> Result<bool, String>;
    /// When the process with this id was created (a number that differs between two processes that had the same id); None if it is gone
    /// or cannot be asked (access denied: not ours).
    fn pid_created(&mut self, pid: u32) -> Result<Option<u64>, String>;
    /// Ends the process with this id if, and only if, its creation time is `created`.
    fn terminate_pid(&mut self, pid: u32, created: u64) -> Result<(), String>;
    /// The named mutex `Local\AgentWorkstationVpn`, taken without waiting: false if a run holds it. The caller keeps it until it exits
    /// or calls `release_run_lock`.
    fn try_run_lock(&mut self) -> Result<bool, String>;
    /// Lets go of the lock `try_run_lock` took (`vpn status` only looks).
    fn release_run_lock(&mut self);
    /// The worker's side: waits up to `secs` for the lock (held by `vpn start` until it exits) and keeps it for the run.
    fn wait_run_lock(&mut self, secs: u64) -> Result<(), String>;
    /// Starts `vpn run` detached (no console window, no inherited handles); returns its process id.
    fn spawn_worker(&mut self) -> Result<u32, String>;
    /// Starts Chrome (`--headless=new`) on the profile folder; returns the page and Chrome's process id. `left_secs` is what is left of the
    /// run's time: the launch and every later call of the page wait no longer than that.
    /// `made` is called with the process id and creation time of the Chrome that was just made, while it is still suspended and before it is
    /// in its job and runs: it records them (the marker). An error from it ends that Chrome unrun.
    fn launch_chrome(&mut self, cfg: &Config, profile: &Path, left_secs: u64, made: &mut dyn FnMut(u32, u64) -> Result<(), String>) -> Result<(Self::B, u32), String>;
    /// Every value of the policies `AutoLaunchProtocolsFromOrigins`, `URLAllowlist` and `URLBlocklist` (read only; HKLM and HKCU,
    /// `Google\Chrome` and `Chromium`, and each one's `Recommended`, both forms), for `policy::judge`. A value that cannot be read is an error.
    fn policy_entries(&mut self) -> Result<Vec<policy::Entry>, String>;
    /// Whether a process named `exe` (the program's file name, any case) has started at or after `since` (wall seconds). Read from the
    /// process list, by name and start time; a list that cannot be read whole is an error.
    fn client_started_since(&mut self, exe: &str, since: UnixSecs) -> Result<bool, String>;
    /// The worker's side of the live view's channel (a named pipe only the current user may open); made once the run's Chrome is up.
    /// The channel's name is made at random for this run and kept in `dirs.view_pipe()` (the user's own folder) until the link ends.
    fn view_listen(&mut self, dirs: &Dirs) -> Result<Self::L, String>;
    /// The viewer's side: opens the worker's channel (an error if no run owns one).
    /// Reads the channel's name from `dirs.view_pipe()` and opens it; before anything is sent, the process at the other end must be the
    /// run's worker (`worker_pid(dirs)`) and run as this user.
    fn view_connect(&mut self, dirs: &Dirs) -> Result<ViewPipes, String>;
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

/// The Chrome the marker names: its process id and creation time (0 and 0 while Chrome is not yet made).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Marker {
    pid: u32,
    created: u64,
}

/// The marker, or None if there is none. Its text is `pid created`; an older marker of only a pid has no creation time (0: not provable).
fn read_marker(dirs: &Dirs) -> Result<Option<Marker>, String> {
    let damaged = || format!("{} is damaged", dirs.marker().display());
    match std::fs::read_to_string(dirs.marker()) {
        Ok(t) => {
            let mut f = t.split_whitespace();
            // fallback: a pid that is not a number is a damaged marker, an error below
            let pid = f.next().and_then(|x| x.parse::<u32>().ok()).ok_or_else(damaged)?;
            let created = match f.next() {
                Some(c) => c.parse::<u64>().map_err(|_| damaged())?,
                None => 0, // fallback: a marker with only a pid has no creation time, which proves nothing
            };
            Ok(Some(Marker { pid, created }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", dirs.marker().display())),
    }
}

fn write_marker(dirs: &Dirs, m: Marker) -> Result<(), String> {
    let tmp = dirs.marker().with_extension("new");
    std::fs::write(&tmp, format!("{} {}", m.pid, m.created)).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dirs.marker()).map_err(|e| format!("cannot replace {}: {e}", dirs.marker().display()))
}

/// The marked Chrome's process id, if that very process (same creation time) still runs. A process with the same id and another or an
/// unknown creation time is not ours.
fn marked_chrome_alive<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<Option<Marker>, String> {
    let Some(m) = read_marker(dirs)? else { return Ok(None) };
    if m.pid == 0 || m.created == 0 {
        return Ok(None);
    }
    Ok(v.pid_created(m.pid)?.filter(|c| *c == m.created).map(|_| m))
}

/// With the run lock held: if a run left its marker and its Chrome is gone, scrubs the profile and removes the marker. A Chrome that
/// still runs is left (the marker stays). An error says what could not be scrubbed.
fn scrub_marked_locked<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<(), String> {
    if read_marker(dirs)?.is_none() || marked_chrome_alive(v, dirs)?.is_some() {
        return Ok(());
    }
    profile::wipe(&dirs.profile())?;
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

/// `vpn status`: the state file's line, or idle if there is none; true to the worker. A state that says its worker lives (`live`) while no
/// worker holds the run lock, and the worker's process (told by `START_WINDOW`) is not just starting, is a run whose worker died: it is
/// marked `failed` ("the worker ended without finishing") in the state file and the record, and printed so. A final state (`live` false:
/// the worker wrote it as its last word) is printed as it is.
pub fn status<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<Status, String> {
    scrub_if_marked(v, dirs)?;
    let s = read_state(dirs)?.unwrap_or_else(Status::idle); // fallback: no state file means no run yet, which is idle
    if !s.live {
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
    if !s.live {
        return Ok(s);
    }
    let wall = v.wall();
    if worker_is_starting(v, read_gap(dirs)?, &s, wall)? {
        return Ok(s);
    }
    let mut rec = open_record(dirs, wall)?;
    mark_worker_gone(dirs, &mut rec, &s, wall)
}

/// Whether the worker of a live run is just starting: its process lives and the start was under `START_WINDOW` seconds ago (a live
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
    let f = Status { state: State::Failed, step: prior.step, since: wall, live: false, error: Some("the worker ended without finishing".into()), do_: None, warning: prior.warning.clone(), run: prior.run };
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

/// The last start: when (wall time), by which `vpn start` process, whether the run got as far as showing the portal page (the phone may
/// have been asked), and the worker's process id (0 until it is started).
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

/// The process id of the worker `vpn start` spawned for the last run (0: none).
pub fn worker_pid(dirs: &Dirs) -> Result<u32, String> {
    // fallback: no last-start file means no worker is known, which is 0 and is refused by every caller
    Ok(read_gap(dirs)?.map_or(0, |g| g.worker))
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

/// Counts one more start in `vpn-phone-alerts` (each start that gets as far as Chrome can raise an approval on the user's phone) and
/// returns the new count. A file that is not a number is an error, never a restart from 0.
fn bump_alerts(dirs: &Dirs) -> Result<u64, String> {
    let p = dirs.alerts();
    let n = match std::fs::read_to_string(&p) {
        Ok(t) => t.trim().parse::<u64>().map_err(|_| format!("{} is not a number; delete the file to restart the count", p.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(format!("cannot read {}: {e}", p.display())),
    };
    write_atomic(&p, &format!("{}\n", n + 1))?;
    Ok(n + 1)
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
/// A last run that did not reach the portal page (it failed before the user had anything to approve) leaves no wait; every run that
/// showed the portal keeps it, whatever came after (a page that moved, a refused look: none of them frees the phone). A clock set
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

/// Reads and deletes the token file `path`, then judges it: it must equal `given`, be under `TOKEN_MAX_AGE` s old, and be read once. The
/// answer says why not; neither token is ever put in a message.
pub fn check_token_file(path: &Path, given: &str, wall: UnixSecs, consume: bool) -> Result<(), String> {
    let p = path;
    let meta = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("no token file: the dashboard writes one just before it starts a run".into()),
        Err(e) => return Err(format!("cannot read the token file: {e}")),
    };
    let content = std::fs::read_to_string(p).map_err(|e| format!("cannot read the token file: {e}"));
    // deleted at once, whatever it holds, so one file is read once (the viewer's own look at the view token leaves it for the worker)
    if consume {
        std::fs::remove_file(p).map_err(|e| format!("cannot delete the token file ({e}); it was not used"))?;
    }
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

/// The start token (`vpn-token`).
pub fn check_token(dirs: &Dirs, given: &str, wall: UnixSecs) -> Result<(), String> {
    check_token_file(&dirs.token(), given, wall, true)
}

/// A refused start prints its refusal and writes no state: the state file keeps telling the truth about the run it describes.
fn refuse(prior: &Status, wall: UnixSecs, why: String, rec: &mut Record) -> Result<Outcome, String> {
    note(rec, wall, &format!("VPN start refused: {why}"))?;
    let s = Status { state: State::Refused, step: None, since: wall, live: false, error: Some(why), do_: None, warning: None, run: prior.run };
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
            Outcome { code: 5, status: Status { state: State::Failed, step: Some(Step::Open), since: v.wall(), live: false, error: Some(cap(&e)), do_: None, warning: None, run: prior.run } }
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
        // a run is going: its own state (a final state left from an earlier run is shown as running: this one is)
        let mut s = prior;
        if !s.live {
            s.state = State::Running;
            s.live = true;
        }
        return Ok(Outcome { code: 0, status: s });
    }
    // the state is read again under the lock: a worker that finished since the first read has left its own state
    prior = state_for_start(dirs, v.wall(), &mut rec)?;
    let last = read_gap(dirs)?;
    if let Some(m) = marked_chrome_alive(v, dirs)? {
        // this start holds the lock, so no worker is going: the Chrome of an earlier run is an orphan. Its job ends it within moments; one
        // that is still there (left suspended when its worker died before the job took it) is ended here, by its id and creation time
        for _ in 0..30 {
            if marked_chrome_alive(v, dirs)?.is_none() {
                break;
            }
            v.sleep_ms(100);
        }
        if marked_chrome_alive(v, dirs)?.is_some() {
            v.terminate_pid(m.pid, m.created)?;
            for _ in 0..30 {
                if marked_chrome_alive(v, dirs)?.is_none() {
                    break;
                }
                v.sleep_ms(100);
            }
        }
        if marked_chrome_alive(v, dirs)?.is_some() {
            let s = Status { error: Some(format!("the Chrome of an earlier run (process {}) still runs; nothing was started", m.pid)), ..prior };
            return Ok(Outcome { code: 5, status: s });
        }
    }
    scrub_marked_locked(v, dirs)?;
    if prior.live {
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
    let alerts = bump_alerts(dirs)?;
    let s = Status { state: State::Running, step: Some(Step::Open), since: wall, live: true, error: None, do_: None, warning: None, run };
    // the record first: a run that cannot be recorded does not start
    note(&mut rec, wall, &format!("VPN sign-in started (run {run}; phone alert count {alerts})"))?;
    write_state(dirs, &s)?;
    let me = v.pid();
    write_gap(dirs, &Gap { wall, pid: me, reached_okta: false, worker: 0 })?;
    match v.spawn_worker() {
        Ok(w) => {
            write_gap(dirs, &Gap { wall, pid: me, reached_okta: false, worker: w })?;
            Ok(Outcome { code: 0, status: s })
        }
        Err(e) => {
            let why = cap(&format!("cannot start the worker: {e}"));
            let f = Status { state: State::Failed, step: Some(Step::Open), since: v.wall(), live: false, error: Some(why.clone()), ..s };
            write_state(dirs, &f)?;
            note(&mut rec, f.since, &format!("VPN failed at step open: {why}"))?;
            Ok(Outcome { code: 5, status: f })
        }
    }
}

fn too_soon(prior: Status, n: i64) -> Outcome {
    Outcome { code: 4, status: Status { error: Some(format!("next start allowed in {n} s")), ..prior } }
}

/// How a run ended without the client starting. The text is fixed (or Chrome's own code), never the page's.
struct Fail {
    step: Step,
    error: String,
    /// Chrome asked to open the client and nothing started: the run's last state is `chrome_asked`, not `failed`.
    asked: bool,
}

impl Fail {
    fn at(step: Step, error: impl AsRef<str>) -> Fail {
        Fail { step, error: cap(error.as_ref()), asked: false }
    }

    /// Chrome asked before opening the client, from a document of this origin (cut to host characters).
    fn asked(origin: &str) -> Fail {
        let o: String = origin.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '/' | '-')).take(80).collect();
        let o = if o.is_empty() { "an unknown page".to_string() } else { o };
        Fail { step: Step::Client, error: cap(&format!("Chrome asked before opening the VPN client; the link came from {o}. Nothing was opened.")), asked: true }
    }
}

/// The live view being served: when it opened, in seconds of the monotonic clock.
struct ViewOn {
    /// When the connection came (until the token is accepted), then when the view began.
    opened: Mono,
    /// The viewer presented the view's token.
    authed: bool,
    /// The viewer sent a text while the page showed a password field (a password may have been entered), or the run went through a
    /// password page while the view was open: the view then ends when the portal shows again.
    typed: bool,
    /// The last time the page was looked at for the end of the view.
    checked: Mono,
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
    /// The run's time in seconds.
    limit: u64,
    /// The state the run is in while no password is asked for.
    base: State,
    /// The last look found a password field on the portal or a sign-in origin: the state is `password_needed`.
    signing_in: bool,
    /// Presses repeated after a lost context (each is recorded as a count only).
    repeats: u32,
    /// A Chrome policy matters: the text shown beside every state.
    warning: Option<String>,
    link: Option<V::L>,
    view: Option<ViewOn>,
}

/// HH:MM of a wall time (UTC), for the record's view lines.
fn hh_mm(wall: UnixSecs) -> String {
    let s = wall.rem_euclid(86400);
    format!("{:02}:{:02}", s / 3600, s % 3600 / 60)
}

impl<V: VpnPlatform> Run<'_, V> {
    /// Writes the run's state. `live`: the worker goes on (a final state says so by being false).
    fn put(&mut self, state: State, step: Option<Step>, error: Option<String>, do_: Option<String>, live: bool) -> Result<(), String> {
        let since = self.v.wall();
        write_state(self.dirs, &Status { state, step, since, live, error: error.map(|e| cap(&e)), do_, warning: self.warning.clone(), run: self.run })
    }

    /// The state while the run goes on and nothing needs a person: `base`, with its own text.
    fn put_base(&mut self) -> Result<(), String> {
        let do_ = match self.base {
            State::WaitingForApproval => Some(APPROVAL_DO.to_string()),
            State::PasswordNeeded => Some(MANUAL_DO.to_string()),
            _ => None,
        };
        let (base, step) = (self.base, self.step);
        self.put(base, Some(step), None, do_, true)
    }

    fn enter(&mut self, step: Step, line: &str) -> Result<(), String> {
        self.step = step;
        self.signing_in = false;
        self.put_base()?;
        self.say(&format!("VPN step {}: {line}", step.name()))
    }

    fn say(&mut self, line: &str) -> Result<(), String> {
        let w = self.v.wall();
        note(&mut self.rec, w, line)
    }

    /// What is left of the run's time, in whole seconds.
    fn left_secs(&self) -> u64 {
        self.limit.saturating_sub(self.v.mono().secs_after(self.began))
    }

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

    fn tally(&self, lost: u32) -> String {
        if lost == 0 && self.repeats == 0 {
            return String::new();
        }
        format!(" (the page changed under {lost} looks or presses; {} presses were repeated)", self.repeats)
    }

    /// More than `MAX_LOST` lost contexts end the run. It keeps the 10 minute wait: the portal was shown, so the phone may have been asked.
    fn check_lost<B: Browser>(&self, b: &B) -> Result<(), Fail> {
        if b.lost_contexts() > MAX_LOST {
            return Err(Fail::at(self.step, format!("the page changed under the helper more than {MAX_LOST} times")));
        }
        Ok(())
    }

    /// A pause of `ms`, in pieces, serving the live view between them.
    fn nap<B: Browser>(&mut self, b: &mut B, ms: u64) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(NAP_MS);
            self.v.sleep_ms(step);
            left -= step;
            self.service_view(b);
        }
    }

    /// One look at the page. A password field on the portal or a sign-in origin sets `password_needed` (and back to the run's state when
    /// it is gone); one anywhere else fails the run. Returns the look.
    fn look<B: Browser>(&mut self, b: &mut B) -> Result<crate::vpn::PageLook, Fail> {
        let step = self.step;
        let fail = |e: String| Fail::at(step, e);
        for n in b.notes().map_err(fail)? {
            self.say(&n).map_err(fail)?;
        }
        if b.security_fault().map_err(fail)? {
            return Err(Fail::at(step, "a certificate error stopped the run"));
        }
        let look = b.page_look().map_err(fail)?;
        let place = self.cfg.place(&look.origin);
        if look.password && place == Place::Other {
            return Err(Fail::at(step, "a password field is on a site that is not the VPN site or a sign-in site; nothing was typed"));
        }
        if look.password && !self.signing_in {
            self.signing_in = true;
            self.put(State::PasswordNeeded, Some(step), None, Some(PASSWORD_DO.into()), true).map_err(fail)?;
            self.say("VPN password needed: the portal or a sign-in site asked for one; the run waits for it and types nothing").map_err(fail)?;
        } else if !look.password && self.signing_in {
            self.signing_in = false;
            self.put_base().map_err(fail)?;
        }
        Ok(look)
    }

    /// Looks at the page every `POLL_MS` until `ready` is true, `limit` seconds pass, or the whole run passes `RUN_LIMIT`. Each look: a
    /// certificate error ends the run; the main frame's origin (from Chrome) decides what may happen: `ready` (which may press) is asked
    /// only on the portal origin; on a sign-in origin or any other, nothing is pressed or typed and the run waits. While a password is
    /// asked for, only the run's own time limits the wait (the user may take the whole of it).
    fn wait_for<B: Browser>(&mut self, b: &mut B, limit: u64, what: &str, mut ready: impl FnMut(&mut B, &str) -> Result<bool, String>) -> Result<(), Fail> {
        let step = self.step;
        let began = self.v.mono();
        let mut password_seen = false;
        loop {
            let look = self.look(b)?;
            password_seen |= self.signing_in;
            if self.cfg.place(&look.origin) == Place::Portal && ready(b, &look.origin).map_err(|e| Fail::at(step, e))? {
                return Ok(());
            }
            self.check_lost(b)?;
            if !password_seen && self.v.mono().secs_after(began) >= limit {
                return Err(Fail::at(step, format!("timed out after {limit} s waiting for {what}")));
            }
            if self.left_secs() == 0 {
                return Err(Fail::at(step, format!("the whole run took longer than {} s", self.limit)));
            }
            self.nap(b, POLL_MS);
        }
    }

    /// Presses a button on the portal. A press whose page changed under it is never repeated blindly: the page is read again first. If
    /// the next step is shown (`next_shown`), the run goes on; if the same button is still shown, it is pressed once more (at most once);
    /// if neither is shown the page is moving and the wait that follows looks again.
    fn press_button<B: Browser>(&mut self, b: &mut B, text: &str, which: &str, repeat: bool, next_shown: &mut dyn FnMut(&mut B) -> Result<bool, String>) -> Result<(), Fail> {
        let step = self.step;
        let portal = self.cfg.portal_origin.clone();
        let not_there = || Fail::at(step, format!("{which} was not there when it was pressed"));
        match b.press(text, &portal).map_err(|e| Fail::at(step, e))? {
            Press::Pressed => return Ok(()),
            Press::NotThere => return Err(not_there()),
            Press::Lost => {}
        }
        self.check_lost(b)?;
        if !repeat {
            // the click may have happened; a second one could ask the phone twice, so the run goes on to watch for the client
            return Ok(());
        }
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

    /// The steps of every run: open the portal, press the two buttons (each only while the top document is on the portal's origin), then
    /// watch for the client's process.
    fn drive<B: Browser>(&mut self, b: &mut B) -> Result<(), Fail> {
        let cfg = self.cfg.clone();
        let io = |step: Step| move |e: String| Fail::at(step, e);
        self.enter(Step::Open, "opening the VPN page").map_err(io(Step::Open))?;
        // the portal may ask the phone as soon as the page loads, so the 10 minute wait holds from the call, whatever comes after
        let g = read_gap(self.dirs).map_err(io(Step::Open))?.ok_or_else(|| Fail::at(Step::Open, "the last-start file is gone"))?;
        write_gap(self.dirs, &Gap { reached_okta: true, ..g }).map_err(io(Step::Open))?;
        b.navigate(&cfg.portal_url).map_err(io(Step::Open))?;

        if cfg.manual() {
            return self.drive_manual(b);
        }
        self.enter(Step::Portal, "waiting for the VPN page's first button").map_err(io(Step::Portal))?;
        let b1 = cfg.button1.clone();
        self.wait_for(b, OKTA_WAIT, "the VPN page's first button", |b, o| b.button_visible(&b1, o))?;
        let portal = cfg.portal_origin.clone();

        self.enter(Step::Tunnel, "pressing the first button").map_err(io(Step::Tunnel))?;
        let b2 = cfg.button2.clone();
        self.press_button(b, &cfg.button1, "the first button", true, &mut |b: &mut B| b.button_visible(&b2, &portal))?;

        self.enter(Step::Start, "waiting for the second button").map_err(io(Step::Start))?;
        self.wait_for(b, STEP_WAIT, "the second button", |b, o| b.button_visible(&b2, o))?;
        b.forget_asked().map_err(io(Step::Start))?;
        let pressed_at = self.v.wall();
        self.press_button(b, &cfg.button2, "the second button", false, &mut |_: &mut B| Ok(false))?;

        self.base = State::WaitingForApproval;
        self.enter(Step::Client, "waiting for the VPN client to start").map_err(io(Step::Client))?;
        self.watch_client(b, pressed_at, CLIENT_WAIT, false).map(|_| ())
    }

    /// Manual mode: the helper presses nothing. Once the main frame has stayed on the portal for `MANUAL_SETTLE` s with no password field
    /// (after any sign-in) the state asks the user to tap the VPN buttons in the live view (state `password_needed`, step `portal`,
    /// `MANUAL_DO`), the view stays open, and the client's process is watched for up to `MANUAL_WAIT` s. If the page then moves to a
    /// sign-in site or asks for a password, the run goes back to waiting and the `MANUAL_WAIT` clock starts again at the next settle.
    fn drive_manual<B: Browser>(&mut self, b: &mut B) -> Result<(), Fail> {
        let io = |step: Step| move |e: String| Fail::at(step, e);
        self.enter(Step::Portal, "waiting for the VPN page, to be tapped by the user").map_err(io(Step::Portal))?;
        loop {
            self.settle_on_portal(b)?;
            self.base = State::PasswordNeeded;
            b.forget_asked().map_err(io(Step::Portal))?;
            let shown_at = self.v.wall();
            self.put_base().map_err(io(Step::Portal))?;
            self.say("VPN portal shown: the user taps the buttons in the live view").map_err(io(Step::Portal))?;
            if self.watch_client(b, shown_at, MANUAL_WAIT, true)? {
                return Ok(());
            }
            self.base = State::Running;
            self.put_base().map_err(io(Step::Portal))?;
            self.say("VPN page left the portal: waiting for it again").map_err(io(Step::Portal))?;
        }
    }

    /// Waits until the main frame has been on the portal's origin, with no password field, for `MANUAL_SETTLE` s without a break.
    fn settle_on_portal<B: Browser>(&mut self, b: &mut B) -> Result<(), Fail> {
        let step = self.step;
        let began = self.v.mono();
        let mut since: Option<Mono> = None;
        let mut password_seen = false;
        loop {
            let look = self.look(b)?;
            password_seen |= self.signing_in;
            if self.cfg.place(&look.origin) == Place::Portal && !look.password {
                let s = *since.get_or_insert(self.v.mono());
                if self.v.mono().secs_after(s) >= MANUAL_SETTLE {
                    return Ok(());
                }
            } else {
                since = None;
            }
            self.check_lost(b)?;
            if !password_seen && self.v.mono().secs_after(began) >= OKTA_WAIT {
                return Err(Fail::at(step, format!("timed out after {OKTA_WAIT} s waiting for the VPN page")));
            }
            if self.left_secs() == 0 {
                return Err(Fail::at(step, format!("the whole run took longer than {} s", self.limit)));
            }
            self.nap(b, POLL_MS);
        }
    }

    /// From the second button: watches up to `CLIENT_WAIT` s for the client's process (by name, started at or after the button).
    /// A request for the client's scheme with no process after `ASKED_SECS` s is Chrome's own box (state `chrome_asked`).
    /// Gives true when the client started. In manual mode (`manual`) it gives false when the page leaves the portal or asks for a password.
    fn watch_client<B: Browser>(&mut self, b: &mut B, pressed_at: UnixSecs, wait: u64, manual: bool) -> Result<bool, Fail> {
        let began = self.v.mono();
        let mut first_asked: Option<(Mono, String)> = None;
        loop {
            let look = self.look(b)?;
            if manual && (self.cfg.place(&look.origin) != Place::Portal || look.password) {
                return Ok(false);
            }
            if let Some(a) = b.asked().map_err(|e| Fail::at(Step::Client, e))? {
                if first_asked.is_none() {
                    first_asked = Some((self.v.mono(), a.origin));
                }
            }
            if self.v.client_started_since(&self.cfg.client_exe.clone(), pressed_at).map_err(|e| Fail::at(Step::Client, e))? {
                return Ok(true);
            }
            if let Some((at, origin)) = &first_asked {
                // headless Chrome's own box cannot be pressed by anyone: the run ends and Chrome is closed
                if self.v.mono().secs_after(*at) >= ASKED_SECS {
                    return Err(Fail::asked(origin));
                }
            }
            self.check_lost(b)?;
            if self.v.mono().secs_after(began) >= wait {
                return Err(Fail::at(Step::Client, format!("the VPN client did not start within {wait} s")));
            }
            if self.left_secs() == 0 {
                return Err(Fail::at(Step::Client, format!("the whole run took longer than {} s", self.limit)));
            }
            self.nap(b, POLL_MS);
        }
    }

    // ---- the live view -------------------------------------------------------------------------------------------------------------

    /// Serves the live view, if the run has a channel: accepts a viewer, sends the page's pictures, does what the viewer asks. Nothing
    /// read from the viewer is kept; a failure of the view ends the view, never the run.
    fn service_view<B: Browser>(&mut self, b: &mut B) {
        let Some(mut link) = self.link.take() else { return };
        self.view_step(b, &mut link);
        self.link = Some(link);
    }

    fn view_step<B: Browser>(&mut self, b: &mut B, link: &mut V::L) {
        if self.view.is_none() {
            // fallback: a channel that cannot be asked is no viewer; the run goes on and the next call asks again
            if !link.connected().unwrap_or(false) {
                return;
            }
            self.view = Some(ViewOn { opened: self.v.mono(), authed: false, typed: false, checked: self.v.mono() });
            view::VIEW_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let (opened, authed) = self.view.as_ref().map(|o| (o.opened, o.authed)).expect("a view is open here");
        let age = self.v.mono().secs_after(opened);
        if !authed {
            // the first line must be the view's token; a connection that does not present it in 5 s is dropped
            match link.read_line() {
                Ok(Some(line)) => {
                    let tok = view::parse_token(&line);
                    drop(line);
                    // fallback: a token that does not check out refuses the connection
                    let ok = tok.is_some_and(|t| check_token_file(&self.dirs.view_token(), &t, self.v.wall(), true).is_ok());
                    if !ok {
                        return self.end_view(b, link, view::CLOSE_REFUSED_INPUT);
                    }
                }
                Ok(None) if age < view::AUTH_SECS => return,
                _ => return self.end_view(b, link, view::CLOSE_REFUSED_INPUT),
            }
            // fallback: a picture stream that cannot start ends the view; the run goes on
            if b.screencast_start().is_err() {
                return self.end_view(b, link, view::CLOSE_RUN_ENDED);
            }
            let w = self.v.wall();
            if let Some(o) = self.view.as_mut() {
                o.authed = true;
                o.opened = self.v.mono();
            }
            self.say_quiet(&format!("view opened {}", hh_mm(w)));
            return;
        }
        if age >= view::VIEW_SECS {
            return self.end_view(b, link, view::CLOSE_TIMEOUT);
        }
        loop {
            match link.read_line() {
                Ok(None) => break,
                Ok(Some(line)) => {
                    let cmd = view::parse_cmd(&line);
                    drop(line);
                    match cmd {
                        Err(why) => {
                            // fallback: the viewer may be gone already; the view ends either way
                            let _ = link.write_line(&view::notice_line(why));
                            return self.end_view(b, link, view::CLOSE_REFUSED_INPUT);
                        }
                        Ok(Cmd::Close) => return self.end_view(b, link, view::CLOSE_BY_USER),
                        Ok(c) => {
                            // the page is checked before each input: off the VPN site and its sign-in sites nothing is sent to it
                            let look = match self.view_origin(b) {
                                Ok(Some(l)) => l,
                                _ => return self.end_view(b, link, view::CLOSE_LEFT_SITE),
                            };
                            // only a text sent while a password field shows may be a password
                            if matches!(c, Cmd::Text(_)) && look.password {
                                if let Some(o) = self.view.as_mut() {
                                    o.typed = true;
                                }
                            }
                            if let Some(why) = self.do_cmd(b, c) {
                                // fallback: a viewer that cannot be told has gone
                                if link.write_line(&view::notice_line(why)).is_err() {
                                    return self.end_view(b, link, view::CLOSE_BY_USER);
                                }
                            }
                        }
                    }
                }
                // fallback: a channel that fails means the viewer left
                Err(_) => return self.end_view(b, link, view::CLOSE_BY_USER),
            }
        }
        let frame = match b.screencast_frame() {
            Ok(f) => f,
            // fallback: a picture stream that fails means Chrome is gone
            Err(_) => return self.end_view(b, link, view::CLOSE_RUN_ENDED),
        };
        // the page is checked before each picture, and at least once a second without one
        let now = self.v.mono();
        let due = frame.is_some() || self.view.as_ref().is_some_and(|o| now.secs_after(o.checked) >= 1);
        if due {
            if let Some(o) = self.view.as_mut() {
                o.checked = now;
            }
            let look = match self.view_origin(b) {
                Ok(Some(l)) => l,
                _ => return self.end_view(b, link, view::CLOSE_LEFT_SITE),
            };
            // signed in: the portal shows, with no password field, after a password was typed, the run left its password state, or it
            // went on to the phone's approval (or the client's start)
            if self.signing_in {
                if let Some(o) = self.view.as_mut() {
                    o.typed = true;
                }
            }
            let past_password = self.view.as_ref().is_some_and(|o| o.typed) || self.base == State::WaitingForApproval;
            if !self.cfg.manual() && past_password && look.origin == self.cfg.portal_origin && !look.password && !self.signing_in {
                return self.end_view(b, link, view::CLOSE_SIGNED_IN);
            }
        }
        if let Some(f) = frame {
            if let Err(e) = link.write_line(&view::frame_line(&f)) {
                // a viewer that did not read in time is told so; any other failure means it has gone
                let why = if e == view::CLOSE_VIEWER_STALLED { view::CLOSE_VIEWER_STALLED } else { view::CLOSE_BY_USER };
                self.end_view(b, link, why);
            }
        }
    }

    /// The page's look if its top document is on the portal's origin or a configured sign-in origin; None on any other origin.
    fn view_origin<B: Browser>(&mut self, b: &mut B) -> Result<Option<PageLook>, String> {
        let look = b.page_look()?;
        Ok(if self.cfg.is_known_origin(&look.origin) { Some(look) } else { None })
    }

    /// Does one command of the viewer; the answer is a fixed notice for the viewer, if the command could not be done.
    fn do_cmd<B: Browser>(&mut self, b: &mut B, c: Cmd) -> Option<&'static str> {
        match c {
            Cmd::Tap(x, y) => b.tap(x, y).err().map(|_| "the tap was not delivered"),
            Cmd::Text(t) => b.insert_text(t.as_str()).err().map(|_| "the text was not delivered"),
            Cmd::Key(k) => b.key(k).err().map(|_| "the key was not delivered"),
            Cmd::Close => None,
        }
    }

    /// Ends the view: the viewer gets a last `{"closed": reason}` line and is let go, the pictures stop, and the record says when and why.
    fn end_view<B: Browser>(&mut self, b: &mut B, link: &mut V::L, why: &str) {
        // fallback: the viewer may be gone already; the view ends either way
        let _ = link.write_line(&view::closed_line(why));
        link.hang_up();
        // fallback: Chrome may be gone or busy; the pictures stop with the view whatever it answers
        let _ = b.screencast_stop();
        let opened = self.view.take().is_some_and(|o| o.authed);
        view::VIEW_OPEN.store(false, std::sync::atomic::Ordering::SeqCst);
        if opened {
            let w = self.v.wall();
            self.say_quiet(&format!("view closed {} ({why})", hh_mm(w)));
        } else {
            self.say_quiet("view refused: the connection did not present the view's token");
        }
    }

    /// A record line that may fail without failing the view.
    fn say_quiet(&mut self, line: &str) {
        // fallback: a record line that cannot be written must not end the viewer's session; the run's own lines still fail the run
        let _ = self.say(line);
    }
}

/// `vpn run`: the detached worker. Returns the exit code: 0 the client started, or the run ended while a password was needed; 5 failed.
pub fn worker<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> i32 {
    report(worker_inner(v, dirs))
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

fn worker_inner<V: VpnPlatform>(v: &mut V, dirs: &Dirs) -> Result<i32, String> {
    let began = v.mono(); // the run's time starts here, before the wait for the lock
    v.wait_run_lock(LOCK_WAIT)?;
    let wall = v.wall();
    // only the worker that `vpn start` spawned (its id is in the last-start file, written after the token was used) acts: a `vpn run`
    // typed by hand is refused, whatever the state file says
    let mine = v.pid();
    if read_gap(dirs)?.is_none_or(|g| g.worker != mine) {
        eprintln!("workstation-helper vpn run: refused: only `vpn start` starts a run");
        return Ok(3);
    }
    let prior = read_state(dirs)?.ok_or("no state file: `vpn run` is started by `vpn start`")?;
    if prior.state != State::Running || !prior.live {
        return Err(format!("the state is {}, not a run that was just started: `vpn run` is started by `vpn start`", prior.state.name()));
    }
    let rec = open_record(dirs, wall)?;
    let cfg = match std::fs::read_to_string(dirs.config()) {
        Ok(t) => parse_config(&t),
        Err(e) => Err(format!("cannot read {}: {e}", dirs.config().display())),
    };
    let placeholder = Config { chrome: String::new(), portal_url: String::new(), button1: String::new(), button2: String::new(), scheme: String::new(), client_exe: String::new(), portal_origin: String::new(), signin_origins: Vec::new() };
    let mut run = Run { v, dirs, cfg: placeholder, rec, run: prior.run, step: Step::Open, began, limit: RUN_LIMIT, base: State::Running, signing_in: false, repeats: 0, warning: None, link: None, view: None };
    let cfg = match cfg {
        Ok(c) => c,
        Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>),
    };
    run.cfg = cfg.clone();
    // a Chrome policy that blocks the client's link, or lets pages open it unasked, is said in the status; Chrome itself decides the launch
    run.warning = match run.v.policy_entries().and_then(|entries| policy::judge(&entries, &[cfg.scheme.as_str()], &cfg.hosts())) {
        Ok(j) => j.warning().map(str::to_string),
        Err(_) => Some("a Chrome policy could not be read, so it is not known whether one blocks or auto-allows the VPN client's link".to_string()), // fallback: a policy that cannot be read is said in the status, not a reason to refuse
    };
    // scrubbed before every launch as well as after: what an earlier run that died left is gone before Chrome sees the profile
    if let Err(e) = profile::wipe(&dirs.profile()) {
        return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>);
    }
    // exactly one allow pair: the portal's origin and the client's scheme, so that Chrome opens the client for the portal as for a click
    if let Err(e) = profile::prepare(&dirs.profile(), &cfg.portal_origin, &cfg.scheme) {
        return finish_failed(&mut run, Fail::at(Step::Open, format!("cannot prepare the profile: {e}")), None::<&mut V::B>);
    }
    run.enter(Step::Open, "starting Chrome")?;
    // fallback: the first marker names no Chrome yet (pid 0), which is not an error value here
    if let Err(e) = write_marker(dirs, Marker { pid: 0, created: 0 }) {
        return finish_failed(&mut run, Fail::at(Step::Open, e), None::<&mut V::B>);
    }
    let left = run.left_secs();
    // the marker names Chrome (id and creation time) before it runs a single instruction
    let mut made = |pid: u32, created: u64| write_marker(dirs, Marker { pid, created });
    let (mut browser, pid) = match run.v.launch_chrome(&cfg, &dirs.profile(), left, &mut made) {
        Ok(x) => x,
        Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, format!("cannot start Chrome: {e}")), None::<&mut V::B>),
    };
    run.say(&format!("VPN Chrome started (process {pid})"))?;
    match run.v.view_listen(dirs) {
        Ok(l) => run.link = Some(l),
        Err(e) => return finish_failed(&mut run, Fail::at(Step::Open, format!("cannot open the live view's channel: {e}")), Some(&mut browser)),
    }
    match run.drive(&mut browser) {
        Ok(()) => {
            let tally = run.tally(browser.lost_contexts());
            run.put(State::ConnectedClientStarted, None, None, None, false)?;
            run.say(&format!("VPN client {} started{tally}", cfg.client_exe))?;
            run.close_and_wipe(&mut browser)?;
            // the client outlives the worker: everything else in Chrome's job is ended, and the job's kill is lifted
            if let Err(e) = browser.release_client(&cfg.client_exe, wall) {
                run.put(State::Failed, Some(Step::Client), Some(format!("the VPN client started but could not be kept alive: {e}")), None, false)?;
                run.say(&format!("VPN failed at step client: {e}"))?;
                return Ok(5);
            }
            Ok(0)
        }
        Err(f) => finish_failed(&mut run, f, Some(&mut browser)),
    }
}

impl<V: VpnPlatform> Run<'_, V> {
    /// The run is over: the view ends, Chrome is closed and the profile wiped.
    fn close_and_wipe<B: Browser>(&mut self, b: &mut B) -> Result<(), String> {
        if let Some(mut link) = self.link.take() {
            if self.view.is_some() {
                self.end_view(b, &mut link, view::CLOSE_RUN_ENDED);
            }
            drop(link);
        }
        if let Err(e) = b.close() {
            let w = self.v.wall();
            note_problem(&mut self.rec, w, &format!("VPN Chrome: {e}"))?;
        }
        self.wipe(b)
    }
}

fn finish_failed<V: VpnPlatform>(run: &mut Run<'_, V>, f: Fail, browser: Option<&mut impl Browser>) -> Result<i32, String> {
    let tally = match browser.as_ref() {
        Some(b) => run.tally(b.lost_contexts()),
        None => String::new(), // fallback: Chrome never started, so nothing was lost under it
    };
    if f.asked {
        run.put(State::ChromeAsked, Some(f.step), Some(f.error.clone()), None, false)?;
    } else if run.signing_in {
        // a password is asked for at the end: the state says so, as a final one (the worker is done), whatever ended the run
        run.put(State::PasswordNeeded, Some(f.step), Some(f.error.clone()), Some(PASSWORD_DO.into()), false)?;
    } else {
        run.put(State::Failed, Some(f.step), Some(f.error.clone()), None, false)?;
    }
    run.say(&format!("VPN failed at step {}: {}{tally}", f.step.name(), f.error))?;
    if let Some(b) = browser {
        run.close_and_wipe(b)?;
    }
    Ok(if run.signing_in && !f.asked { 0 } else { 5 })
}

/// After a panic in the worker: the state says failed, so the next start is not left waiting on a run that is gone.
pub fn record_panic(dirs: &Dirs, wall: UnixSecs, why: &str) -> Result<(), String> {
    let prior = read_state(dirs)?.unwrap_or_else(Status::idle); // fallback: a panic with no readable state still writes a failed one, with run 0
    write_state(dirs, &Status { state: State::Failed, step: prior.step, since: wall, live: false, error: Some(format!("the worker stopped after an internal error ({})", cap(why))), do_: None, warning: prior.warning, run: prior.run })
}

/// `vpn view --token HEX`: the viewer's process. The token is the view's own (`vpn-view-token`), one use, 30 s; a run must be going (a
/// waiting state whose worker lives). Then it only pumps lines between the worker's channel and `input` and `output`, for 600 s at most.
/// Returns what to print on stderr if it ends in an error, with the exit code: 3 refused, 5 any other failure.
pub fn view<V: VpnPlatform>(v: &mut V, dirs: &Dirs, token: &str, input: impl std::io::BufRead + Send + 'static, output: impl std::io::Write + Send + 'static) -> Result<&'static str, (i32, String)> {
    if token.len() < TOKEN_MIN_LEN || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err((2, format!("--token must be at least {TOKEN_MIN_LEN} hex digits")));
    }
    // looked at, not used up: the worker takes it when the connection presents it
    check_token_file(&dirs.view_token(), token, v.wall(), false).map_err(|e| (3, format!("the view was refused: {e}")))?;
    let s = status(v, dirs).map_err(|e| (5, e))?;
    if !(s.live && s.state.is_going()) {
        return Err((3, format!("the view was refused: no run is going (the state is {})", s.state.name())));
    }
    let (from_worker, mut to_worker) = v.view_connect(dirs).map_err(|e| (5, e))?;
    to_worker.write_all(view::token_line(token).as_bytes()).and_then(|()| to_worker.flush()).map_err(|e| (5, format!("the view's channel: {e}")))?;
    Ok(view::pump(from_worker, to_worker, input, output, std::time::Duration::from_secs(view::VIEWER_SECS)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    const PORTAL: &str = "https://portal.test";
    const SIGNIN: &str = "https://signin.test";

    /// What runs with the profile folder when the fake launches Chrome.
    type LaunchHook = Box<dyn Fn(&Path)>;

    /// What the fake page shows, by the fake clock's second.
    struct Page {
        password_at: Option<u64>,
        /// The password field is gone from this second (the sign-in was done).
        password_until: Option<u64>,
        button1_at: Option<u64>,
        button2_at: Option<u64>,
        origin: String,
        /// The main frame is on this origin from this second.
        moves_to: Option<(u64, String)>,
        /// Chrome does not end (the handle still shows it running).
        chrome_stays: bool,
        /// Looking for a button panics: a worker that dies after the launch.
        panic_on_click: bool,
        cert_error_at: Option<u64>,
        /// The next presses give these answers, first first (then they act as the page is: pressed on the portal, not there elsewhere).
        press_script: Vec<Press>,
        /// Every press asked for, in order, whatever came of it.
        press_calls: Vec<String>,
        pressed: Vec<(String, String)>,
        /// The next looks (button, password) find the page changed under them.
        lose_looks: u32,
        lost: u32,
        /// Chrome asks to open the client from this origin, this many seconds after the second button was pressed.
        asked: Option<(u64, String)>,
        asked_given: bool,
        /// The widest `left_secs` a launch was given.
        launched_with: Option<u64>,
        closed: bool,
        navigated: Vec<String>,
        /// `navigate` fails (after the call was made).
        navigate_fails: bool,
        /// The client programs `release_client` was told to keep.
        released: Vec<String>,
        // the live view
        casting: bool,
        frames: u32,
        frame_marker: String,
        taps: Vec<(i64, i64)>,
        texts: Vec<String>,
        keys: Vec<Key>,
        stops: u32,
        starts: u32,
        /// Texts the browser has for the record (a new tab closed).
        notes: Vec<String>,
        /// With a probe folder: the seconds at which a look found the state asking the user to tap (manual mode).
        tap_text_at: Vec<u64>,
        probe_dir: Option<Dirs>,
    }

    impl Default for Page {
        fn default() -> Page {
            Page {
                password_at: None,
                password_until: None,
                button1_at: Some(1),
                button2_at: Some(2),
                origin: PORTAL.into(),
                moves_to: None,
                chrome_stays: false,
                panic_on_click: false,
                cert_error_at: None,
                press_script: Vec::new(),
                press_calls: Vec::new(),
                pressed: Vec::new(),
                lose_looks: 0,
                lost: 0,
                asked: None,
                asked_given: false,
                launched_with: None,
                closed: false,
                navigated: Vec::new(),
                navigate_fails: false,
                released: Vec::new(),
                casting: false,
                frames: 0,
                frame_marker: "JPEG".into(),
                taps: Vec::new(),
                texts: Vec::new(),
                keys: Vec::new(),
                stops: 0,
                starts: 0,
                notes: Vec::new(),
                tap_text_at: Vec::new(),
                probe_dir: None,
            }
        }
    }

    struct FakeB {
        page: Rc<RefCell<Page>>,
        t: Rc<Cell<u64>>,
        /// The fake second the second button was pressed.
        start_pressed_at: Option<u64>,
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
            if self.page.borrow().navigate_fails {
                return Err("net::ERR_FAILED".into());
            }
            Ok(())
        }
        fn page_look(&mut self) -> Result<PageLook, String> {
            let dir = self.page.borrow().probe_dir.clone();
            if let Some(d) = dir {
                if read_state(&d).unwrap().is_some_and(|s| s.state == State::PasswordNeeded && s.do_.as_deref() == Some(MANUAL_DO)) {
                    let t = self.t.get();
                    self.page.borrow_mut().tap_text_at.push(t);
                }
            }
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
                    if text == "Start" {
                        self.start_pressed_at = Some(self.t.get());
                    }
                    return Ok(Press::Lost);
                }
                if next == Press::NotThere {
                    return Ok(Press::NotThere);
                }
            }
            p.pressed.push((text.into(), o));
            if text == "Start" {
                self.start_pressed_at = Some(self.t.get());
            }
            Ok(Press::Pressed)
        }
        fn lost_contexts(&self) -> u32 {
            self.page.borrow().lost
        }
        fn security_fault(&mut self) -> Result<bool, String> {
            Ok(self.page.borrow().cert_error_at.is_some_and(|a| self.t.get() >= a))
        }
        fn notes(&mut self) -> Result<Vec<String>, String> {
            Ok(std::mem::take(&mut self.page.borrow_mut().notes))
        }
        fn forget_asked(&mut self) -> Result<(), String> {
            self.page.borrow_mut().asked_given = false;
            Ok(())
        }
        fn asked(&mut self) -> Result<Option<Asked>, String> {
            let mut p = self.page.borrow_mut();
            let (Some(from), Some((after, origin))) = (self.start_pressed_at, p.asked.clone()) else { return Ok(None) };
            if !p.asked_given && self.t.get() >= from + after {
                p.asked_given = true;
                return Ok(Some(Asked { origin }));
            }
            Ok(None)
        }
        fn screencast_start(&mut self) -> Result<(), String> {
            let mut p = self.page.borrow_mut();
            p.casting = true;
            p.starts += 1;
            Ok(())
        }
        fn screencast_stop(&mut self) -> Result<(), String> {
            let mut p = self.page.borrow_mut();
            p.casting = false;
            p.stops += 1;
            Ok(())
        }
        fn screencast_frame(&mut self) -> Result<Option<ViewFrame>, String> {
            let mut p = self.page.borrow_mut();
            if p.casting && u64::from(p.frames) <= self.t.get() {
                p.frames += 1;
                return Ok(Some(ViewFrame { data: format!("{}{}", p.frame_marker, p.frames), w: 780, h: 390 }));
            }
            Ok(None)
        }
        fn tap(&mut self, x: i64, y: i64) -> Result<(), String> {
            self.page.borrow_mut().taps.push((x, y));
            Ok(())
        }
        fn insert_text(&mut self, text: &str) -> Result<(), String> {
            self.page.borrow_mut().texts.push(text.into());
            Ok(())
        }
        fn key(&mut self, key: Key) -> Result<(), String> {
            self.page.borrow_mut().keys.push(key);
            Ok(())
        }
        fn close(&mut self) -> Result<(), String> {
            self.page.borrow_mut().closed = true;
            Ok(())
        }
        fn ended(&mut self) -> Result<bool, String> {
            Ok(!self.page.borrow().chrome_stays && self.page.borrow().closed)
        }
        fn release_client(&mut self, client_exe: &str, _: UnixSecs) -> Result<(), String> {
            let mut p = self.page.borrow_mut();
            assert!(p.closed, "Chrome was closed before the job is released");
            p.released.push(client_exe.to_string());
            Ok(())
        }
    }

    /// What the viewer's side of the fake channel does, by the fake clock's second.
    #[derive(Default)]
    struct Chan {
        /// A viewer connects at each of these seconds, first first.
        connects: VecDeque<u64>,
        connected: bool,
        /// Lines the viewer sends, each from a second.
        incoming: VecDeque<(u64, String)>,
        sent: Vec<String>,
        hangups: u32,
        /// Writing to the viewer fails (it has gone).
        gone: bool,
        /// Writing to the viewer times out (it does not read).
        stalled: bool,
    }

    struct FakeLink {
        chan: Rc<RefCell<Chan>>,
        t: Rc<Cell<u64>>,
    }

    impl ViewLink for FakeLink {
        fn connected(&mut self) -> Result<bool, String> {
            let mut c = self.chan.borrow_mut();
            if !c.connected && c.connects.front().is_some_and(|a| self.t.get() >= *a) {
                c.connected = true;
                c.connects.pop_front();
            }
            Ok(c.connected)
        }
        fn read_line(&mut self) -> Result<Option<String>, String> {
            let mut c = self.chan.borrow_mut();
            if c.incoming.front().is_some_and(|(at, _)| self.t.get() >= *at) {
                return Ok(c.incoming.pop_front().map(|(_, l)| l));
            }
            Ok(None)
        }
        fn write_line(&mut self, line: &str) -> Result<(), String> {
            let mut c = self.chan.borrow_mut();
            if c.gone {
                return Err("the viewer went".into());
            }
            if c.stalled {
                return Err(view::CLOSE_VIEWER_STALLED.into());
            }
            c.sent.push(line.into());
            Ok(())
        }
        fn hang_up(&mut self) {
            let mut c = self.chan.borrow_mut();
            c.connected = false;
            c.hangups += 1;
        }
    }

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A reader that waits a little before it reports its end, as a channel does when the run ends the view (the viewer then still
    /// copies what its input held).
    struct Lag(std::io::Cursor<Vec<u8>>);
    impl std::io::Read for Lag {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(b)?;
            if n == 0 {
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            Ok(n)
        }
    }

    struct Fake {
        wall: Rc<Cell<i64>>,
        t: Rc<Cell<u64>>,
        page: Rc<RefCell<Page>>,
        chan: Rc<RefCell<Chan>>,
        lock_free: bool,
        /// The first this many tries of the run lock find it held (a `vpn status` poll holding it for a moment).
        lock_busy_tries: u32,
        lock_tries: u32,
        /// Called at each try of the run lock, with the number of the try.
        on_lock_try: Option<Box<dyn FnMut(u32)>>,
        spawned: u32,
        spawn_fails: bool,
        chrome_fails: bool,
        /// Runs with the profile folder when Chrome is launched: what the page leaves in it.
        on_launch: Option<LaunchHook>,
        alive: Vec<u32>,
        /// Creation times of processes by id (a process not listed was created at 5000).
        created: std::collections::HashMap<u32, u64>,
        /// Processes `terminate_pid` ended.
        terminated: Vec<u32>,
        ms: u64,
        /// More policy values the registry holds.
        policy_values: Vec<policy::Entry>,
        policy_unreadable: bool,
        /// The client's process: its program name and when it started, in seconds from the second button (negative: before it).
        client: Option<(String, i64)>,
        /// Every state the state file held at each look for the client, in order, without repeats.
        probe: Option<Dirs>,
        seen_states: Vec<String>,
        /// The `do` text of every `password_needed` state the probe saw, without repeats.
        seen_do: Vec<String>,
        /// The viewer's side of the channel for `vpn view`: what the worker sends, and where what the viewer sends goes.
        view_lines_from_worker: Vec<u8>,
        view_to_worker: Arc<Mutex<Vec<u8>>>,
        view_connect_fails: bool,
        listen_fails: bool,
    }

    impl Fake {
        fn new() -> Fake {
            let t = Rc::new(Cell::new(0));
            Fake {
                wall: Rc::new(Cell::new(1_800_000_000)),
                t,
                page: Rc::new(RefCell::new(Page::default())),
                chan: Rc::new(RefCell::new(Chan::default())),
                lock_free: true,
                lock_busy_tries: 0,
                lock_tries: 0,
                on_lock_try: None,
                spawned: 0,
                spawn_fails: false,
                chrome_fails: false,
                on_launch: None,
                alive: Vec::new(),
                created: std::collections::HashMap::new(),
                terminated: Vec::new(),
                ms: 0,
                policy_values: Vec::new(),
                policy_unreadable: false,
                client: Some(("f5vpn.exe".into(), 3)),
                probe: None,
                seen_states: Vec::new(),
                seen_do: Vec::new(),
                view_lines_from_worker: Vec::new(),
                view_to_worker: Arc::new(Mutex::new(Vec::new())),
                view_connect_fails: false,
                listen_fails: false,
            }
        }
    }

    impl VpnPlatform for Fake {
        type B = FakeB;
        type L = FakeLink;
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
            if self.spawned > 0 {
                999 // the worker's own id, once `vpn start` has spawned it (the fake runs both in one object)
            } else {
                777
            }
        }
        fn pid_alive(&mut self, pid: u32) -> Result<bool, String> {
            Ok(self.alive.contains(&pid))
        }
        fn pid_created(&mut self, pid: u32) -> Result<Option<u64>, String> {
            Ok(self.alive.contains(&pid).then_some(self.created.get(&pid).copied().unwrap_or(5000)))
        }
        fn terminate_pid(&mut self, pid: u32, created: u64) -> Result<(), String> {
            assert_eq!(self.created.get(&pid).copied().unwrap_or(5000), created, "only the very process is ended");
            self.terminated.push(pid);
            self.alive.retain(|p| *p != pid);
            Ok(())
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
        fn spawn_worker(&mut self) -> Result<u32, String> {
            if self.spawn_fails {
                return Err("no such file".into());
            }
            self.spawned += 1;
            Ok(999)
        }
        fn release_run_lock(&mut self) {}
        fn launch_chrome(&mut self, _: &Config, profile: &Path, left_secs: u64, made: &mut dyn FnMut(u32, u64) -> Result<(), String>) -> Result<(FakeB, u32), String> {
            if self.chrome_fails {
                return Err("chrome.exe not found".into());
            }
            if let Some(h) = &self.on_launch {
                h(profile);
            }
            self.page.borrow_mut().launched_with = Some(left_secs);
            made(1234, 5000)?;
            Ok((FakeB { page: self.page.clone(), t: self.t.clone(), start_pressed_at: None }, 1234))
        }
        fn policy_entries(&mut self) -> Result<Vec<policy::Entry>, String> {
            if self.policy_unreadable {
                return Err("a Chrome policy cannot be read".into());
            }
            Ok(self.policy_values.clone())
        }
        fn client_started_since(&mut self, exe: &str, since: UnixSecs) -> Result<bool, String> {
            if let Some(d) = &self.probe {
                let st = read_state(d).unwrap();
                if let Some(t) = st.as_ref().filter(|t| t.state == State::PasswordNeeded).and_then(|t| t.do_.clone()) {
                    if self.seen_do.last() != Some(&t) {
                        self.seen_do.push(t);
                    }
                }
                let s = st.map(|s| s.state.name().to_string()).unwrap_or_default();
                if self.seen_states.last() != Some(&s) {
                    self.seen_states.push(s);
                }
            }
            Ok(self.client.as_ref().is_some_and(|(e, after)| {
                let started = since + after;
                e.eq_ignore_ascii_case(exe) && started >= since && self.wall.get() >= started
            }))
        }
        fn view_listen(&mut self, _: &Dirs) -> Result<FakeLink, String> {
            if self.listen_fails {
                return Err("no pipe".into());
            }
            Ok(FakeLink { chan: self.chan.clone(), t: self.t.clone() })
        }
        fn view_connect(&mut self, _: &Dirs) -> Result<ViewPipes, String> {
            if self.view_connect_fails {
                return Err("no run owns a channel".into());
            }
            Ok((Box::new(std::io::BufReader::new(Lag(std::io::Cursor::new(self.view_lines_from_worker.clone())))), Box::new(Sink(self.view_to_worker.clone()))))
        }
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const CFG: &str = "chrome = 'C:\\x\\chrome.exe'\nportal_url = \"https://portal.test/vpn\"\nbutton1 = \"Tunnel\"\nbutton2 = \"Start\"\nscheme = \"f5-vpn-test\"\nclient_exe = \"f5vpn.exe\"\nportal_origin = \"https://portal.test\"\nsignin_origins = [\"https://signin.test\"]\n";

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
    fn put_token_at(path: &Path, content: &str, wall: i64, age: i64) {
        std::fs::write(path, content).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs((wall - age) as u64)).unwrap();
    }

    fn put_token(dirs: &Dirs, content: &str, wall: i64, age: i64) {
        put_token_at(&dirs.token(), content, wall, age);
    }

    /// Every byte of every file under the folder, as text, and again with each file read as UTF-16 (the scan of the no-logging test).
    fn all_text(dirs: &Dirs) -> String {
        fn walk(p: &Path, out: &mut String) {
            for e in std::fs::read_dir(p).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    let b = std::fs::read(&p).unwrap();
                    out.push_str(&String::from_utf8_lossy(&b));
                    let u: Vec<u16> = b.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                    out.push_str(&String::from_utf16_lossy(&u));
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

    /// The record's lines of the VPN, as text.
    fn texts(d: &Dirs) -> Vec<String> {
        Record::open(d.record()).unwrap().all().iter().map(|e| e.text()).collect()
    }

    // ---- the tap token, one run at a time, the gap ----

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

    /// A start counts the run and the phone alert, records both, and spawns one worker.
    #[test]
    fn success_counts_the_run_and_the_phone_alert_records_and_spawns_once() {
        let d = scratch("ok");
        let mut f = Fake::new();
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 0);
        assert_eq!((o.status.state, o.status.step, o.status.run, o.status.live), (State::Running, Some(Step::Open), 1, true));
        assert_eq!(f.spawned, 1);
        assert_eq!(read_state(&d).unwrap().unwrap(), o.status);
        assert!(texts(&d).contains(&"VPN sign-in started (run 1; phone alert count 1)".to_string()), "{:?}", texts(&d));
        assert_eq!(std::fs::read_to_string(d.alerts()).unwrap().trim(), "1");
        assert_eq!(read_gap(&d).unwrap().unwrap(), Gap { wall: f.wall(), pid: 777, reached_okta: false, worker: 999 });
        f.wall.set(f.wall() + GAP_SECS);
        assert_eq!(do_start(&mut f, &d).status.run, 2);
        assert_eq!(std::fs::read_to_string(d.alerts()).unwrap().trim(), "2");
        assert!(texts(&d).contains(&"VPN sign-in started (run 2; phone alert count 2)".to_string()));
    }

    /// A refused, too-soon or busy start raises no alert; a count that cannot be read is an error, never a restart from 0.
    #[test]
    fn the_phone_alert_count_moves_only_with_a_start_that_goes_on_and_a_damaged_count_is_an_error() {
        let d = scratch("alerts");
        let mut f = Fake::new();
        assert_eq!(start(&mut f, &d, TOKEN).code, 3); // refused: no token
        assert!(!d.alerts().exists());
        assert_eq!(do_start(&mut f, &d).code, 0);
        let g = read_gap(&d).unwrap().unwrap();
        write_gap(&d, &Gap { reached_okta: true, ..g }).unwrap();
        f.wall.set(f.wall() + 5);
        assert_eq!(do_start(&mut f, &d).code, 4, "too soon");
        assert_eq!(std::fs::read_to_string(d.alerts()).unwrap().trim(), "1");
        f.wall.set(f.wall() + GAP_SECS);
        std::fs::write(d.alerts(), "many").unwrap();
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 5, "{o:?}");
        assert!(o.status.error.unwrap().contains("vpn-phone-alerts"));
        assert_eq!(f.spawned, 1, "no run was started");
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
        write_state(&d, &Status { state: State::ConnectedClientStarted, step: None, since: f.wall(), live: false, error: None, do_: None, warning: None, run: 1 }).unwrap();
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
    fn a_run_that_failed_before_the_portal_leaves_no_wait() {
        let d = scratch("early");
        let mut f = Fake::new();
        f.chrome_fails = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(read_state(&d).unwrap().unwrap().step, Some(Step::Open));
        f.wall.set(f.wall() + 1);
        assert_eq!(do_start(&mut f, &d).code, 0, "no 10 minute wait after a failure at open");
    }

    /// Every way a run ends after the portal was shown keeps the wait (the phone may have been asked).
    #[test]
    fn every_run_that_showed_the_portal_keeps_the_wait_whatever_ended_it() {
        type Tweak = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(&str, Tweak)> = vec![
            ("no first button", Box::new(|f| f.page.borrow_mut().button1_at = None)),
            ("no second button", Box::new(|f| f.page.borrow_mut().button2_at = None)),
            ("no client", Box::new(|f| f.client = None)),
            ("certificate error", Box::new(|f| f.page.borrow_mut().cert_error_at = Some(1))),
            ("password on another site", Box::new(|f| {
                let mut p = f.page.borrow_mut();
                p.origin = "https://evil.test".into();
                p.password_at = Some(0);
            })),
            ("lost contexts", Box::new(|f| f.page.borrow_mut().lose_looks = 1000)),
            ("success", Box::new(|_| {})),
        ];
        for (name, tweak) in cases {
            let d = scratch("keepwait");
            let mut f = Fake::new();
            tweak(&mut f);
            assert_eq!(do_start(&mut f, &d).code, 0);
            worker(&mut f, &d);
            assert!(read_gap(&d).unwrap().unwrap().reached_okta, "{name}: the wait is kept");
            f.wall.set(f.wall() + 1);
            assert_eq!(do_start(&mut f, &d).code, 4, "{name}");
        }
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
        assert_eq!((s.state, s.step, s.live), (State::Failed, Some(Step::Open), false));
        assert!(s.error.unwrap().contains("cannot start the worker"));
    }

    // ---- a whole run ----

    /// Button 1, button 2 (each on the portal), then the stand-in client's process: `connected_client_started`; Chrome closed and scrubbed.
    #[test]
    fn the_whole_run_presses_two_buttons_and_ends_when_the_client_process_starts() {
        let d = scratch("full");
        let mut f = Fake::new();
        f.probe = Some(d.clone());
        let seen_pref = Rc::new(RefCell::new(String::new()));
        let (sp, pd) = (seen_pref.clone(), d.profile());
        f.on_launch = Some(Box::new(move |_| *sp.borrow_mut() = std::fs::read_to_string(pd.join("Default").join("Preferences")).unwrap()));
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step, s.error, s.do_, s.live, s.run), (State::ConnectedClientStarted, None, None, None, false, 1));
        let p = f.page.borrow();
        assert_eq!(p.pressed.iter().map(|(t, o)| (t.as_str(), o.as_str())).collect::<Vec<_>>(), [("Tunnel", PORTAL), ("Start", PORTAL)]);
        assert_eq!(p.navigated, ["https://portal.test/vpn"]);
        assert!(p.closed, "Chrome is closed once the client has started");
        assert!(texts(&d).iter().any(|t| t.contains("VPN client f5vpn.exe started")));
        for step in ["open", "portal", "tunnel", "start", "client"] {
            assert!(texts(&d).iter().any(|t| t.starts_with(&format!("VPN step {step}:"))), "{step} in {:?}", texts(&d));
        }
        assert!(read_gap(&d).unwrap().unwrap().reached_okta);
        // the profile held exactly one allow pair when Chrome started: the portal's origin and the scheme
        assert!(seen_pref.borrow().contains(r#""allowed_origin_protocol_pairs":{"https://portal.test":{"f5-vpn-test":true}}"#), "{}", seen_pref.borrow());
        assert_eq!(f.seen_states, ["waiting_for_approval"], "{:?}", f.seen_states);
        assert!(!all_text(&d).contains(TOKEN));
        assert!(!d.marker().exists(), "the profile was scrubbed");
    }

    /// The client is the program named in the config, and a process that started before the second button is no sign of this run.
    #[test]
    fn the_client_is_found_by_name_and_by_a_start_after_the_second_button() {
        for (name, client, cfg_exe, want) in [
            ("same", Some(("f5vpn.exe", 3)), "f5vpn.exe", 0),
            ("case", Some(("F5VPN.EXE", 3)), "f5vpn.exe", 0),
            ("other name", Some(("other.exe", 3)), "f5vpn.exe", 5),
            ("config name", Some(("vpnclient.exe", 3)), "vpnclient.exe", 0),
            ("older process", Some(("f5vpn.exe", -5)), "f5vpn.exe", 5),
            ("none", None, "f5vpn.exe", 5),
        ] {
            let d = scratch("clientname");
            std::fs::write(d.config(), CFG.replace("f5vpn.exe", cfg_exe)).unwrap();
            let mut f = Fake::new();
            f.client = client.map(|(e, a)| (e.to_string(), a));
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), want, "{name}");
            let s = read_state(&d).unwrap().unwrap();
            if want == 0 {
                assert_eq!(s.state, State::ConnectedClientStarted, "{name}");
            } else {
                assert_eq!((s.state, s.step), (State::Failed, Some(Step::Client)), "{name}");
                assert!(s.error.unwrap().contains("did not start within 300 s"), "{name}");
                assert!(f.t.get() >= 300 && f.t.get() < 320, "{name}: the watch took {} s", f.t.get());
                assert!(f.page.borrow().closed, "{name}: Chrome is closed when the time runs out");
            }
        }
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
    fn the_worker_refuses_to_run_without_a_start() {
        let d = scratch("nostart");
        let mut f = Fake::new();
        assert_eq!(worker(&mut f, &d), 3);
        write_state(&d, &Status { state: State::Idle, ..Status::idle() }).unwrap();
        assert_eq!(worker(&mut f, &d), 3);
        assert!(f.page.borrow().navigated.is_empty());
    }

    // ---- the page is hostile: nothing is pressed off the portal ----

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
            assert_eq!(read_state(&d).unwrap().unwrap().step, Some(Step::Portal));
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
        assert!(read_state(&d).unwrap().unwrap().error.unwrap().contains("timed out"));
    }

    #[test]
    fn after_button_1_a_page_on_another_origin_is_only_waited_on() {
        let d = scratch("after1");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.button1_at = Some(0);
            p.button2_at = Some(5);
            p.moves_to = Some((2, "https://evil.test".into()));
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.step, s.state), (Some(Step::Start), State::Failed));
        assert!(s.error.unwrap().contains("timed out after 60 s"));
        assert_eq!(f.page.borrow().press_calls, ["Tunnel"]);
    }

    /// A press the page changed under is never repeated blindly: the next button, or the same one still shown, decides.
    #[test]
    fn a_press_that_the_page_changed_under_is_read_again_before_it_is_ever_repeated() {
        let d = scratch("lost-next");
        let mut f = Fake::new();
        f.page.borrow_mut().press_script = vec![Press::Lost];
        f.page.borrow_mut().button2_at = Some(0);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Start"]);
        let d = scratch("lost-again");
        let mut f = Fake::new();
        f.page.borrow_mut().press_script = vec![Press::Lost];
        f.page.borrow_mut().button2_at = Some(50);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Tunnel", "Start"]);
        assert!(texts(&d).iter().any(|t| t.contains("1 presses were repeated")), "{:?}", texts(&d));
        let d = scratch("lost-twice");
        let mut f = Fake::new();
        f.page.borrow_mut().press_script = vec![Press::Lost, Press::Lost];
        f.page.borrow_mut().button2_at = Some(50);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Tunnel"]);
        assert!(read_state(&d).unwrap().unwrap().error.unwrap().contains("twice"));
    }

    /// The second button is never repeated after a lost look: a second click could ask the phone twice.
    #[test]
    fn the_second_button_is_pressed_once_even_when_the_page_changed_under_the_press() {
        let d = scratch("lost-start");
        let mut f = Fake::new();
        f.page.borrow_mut().press_script = vec![Press::Pressed, Press::Lost];
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().press_calls, ["Tunnel", "Start"], "one press of the second button, not two");
    }

    #[test]
    fn more_than_20_lost_contexts_fail_the_run_with_a_fixed_text_and_the_wait_stays() {
        let d = scratch("lost");
        let mut f = Fake::new();
        f.page.borrow_mut().lose_looks = 1000;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.error.as_deref(), Some("the page changed under the helper more than 20 times"));
        assert!(read_gap(&d).unwrap().unwrap().reached_okta);
        f.wall.set(f.wall() + 1);
        assert_eq!(do_start(&mut f, &d).code, 4, "a second start is held back");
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
    fn the_first_button_has_300_s_and_the_whole_run_has_a_limit() {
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
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Portal)));
        assert!(s.error.unwrap().contains("timed out after 300 s"));
        assert!(f.page.borrow().closed, "Chrome is closed on a failure");
        let d = scratch("total");
        let mut f = Fake::new();
        f.page.borrow_mut().button1_at = Some(290);
        f.page.borrow_mut().button2_at = Some(340);
        f.client = None;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert!(s.error.unwrap().contains("did not start within 300 s"), "the watch's own 300 s ends it first");
        assert!(f.t.get() >= 640 && f.t.get() < 700, "{} s", f.t.get());
        assert_eq!(f.page.borrow().launched_with, Some(RUN_LIMIT));
    }

    // ---- passwords: the run waits and never types ----

    #[test]
    fn a_password_on_a_sign_in_origin_is_password_needed_and_the_run_goes_on_when_it_is_gone() {
        let d = scratch("pw-signin");
        let mut f = Fake::new();
        f.probe = Some(d.clone());
        {
            let mut p = f.page.borrow_mut();
            p.origin = SIGNIN.into();
            p.password_at = Some(2);
            p.password_until = Some(40);
            p.moves_to = Some((40, PORTAL.into()));
            p.button1_at = Some(41);
            p.button2_at = Some(42);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::ConnectedClientStarted);
        assert_eq!(f.page.borrow().pressed.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>(), ["Tunnel", "Start"]);
        let p = f.page.borrow();
        assert!(p.texts.is_empty() && p.taps.is_empty() && p.keys.is_empty(), "the run itself types and taps nothing");
        assert!(texts(&d).iter().any(|t| t.starts_with("VPN password needed")), "{:?}", texts(&d));
    }

    /// A password still asked for when the run's time ends is a final `password_needed` (the worker is done), and status keeps it (6b.2).
    #[test]
    fn a_final_password_needed_stays_and_a_waiting_one_whose_worker_died_becomes_failed() {
        let d = scratch("pw-final");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.origin = SIGNIN.into();
            p.password_at = Some(2);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0, "the user did not sign in: the run's time ended, with the password still needed");
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.live), (State::PasswordNeeded, false));
        assert_eq!(s.do_.as_deref(), Some(PASSWORD_DO));
        assert!(f.page.borrow().closed && f.page.borrow().pressed.is_empty());
        f.alive.clear();
        f.wall.set(f.wall() + START_WINDOW + 5);
        let before = std::fs::read(d.state()).unwrap();
        assert_eq!(status(&mut f, &d).unwrap(), s);
        assert_eq!(std::fs::read(d.state()).unwrap(), before, "nothing was rewritten");
        assert!(!std::fs::read_to_string(d.record()).unwrap().contains("worker ended"));
        write_state(&d, &Status { live: true, ..s.clone() }).unwrap();
        let s2 = status(&mut f, &d).unwrap();
        assert_eq!((s2.state, s2.live, s2.error.as_deref()), (State::Failed, false, Some("the worker ended without finishing")));
    }

    #[test]
    fn a_password_on_the_portal_waits_and_on_any_other_origin_it_stops_the_run() {
        let d = scratch("pw-portal");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.password_at = Some(2);
            p.password_until = Some(30);
            p.button1_at = Some(0);
        }
        f.client = Some(("f5vpn.exe".into(), 35));
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::ConnectedClientStarted);
        assert!(f.t.get() >= 30, "the run waited for the password to go: {}", f.t.get());
        let d = scratch("pw-other");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.origin = "https://evil.test".into();
            p.password_at = Some(0);
        }
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::Failed);
        assert!(s.error.unwrap().contains("nothing was typed"));
        assert!(f.page.borrow().pressed.is_empty() && f.page.borrow().texts.is_empty());
    }

    // ---- Chrome's own box ----

    /// S7: a request for the client's scheme with no client process 5 s later ends the run in `chrome_asked` (headless Chrome's box cannot be
    /// pressed), with the origin that asked; the client starting in time ends it as connected.
    #[test]
    fn chrome_asked_ends_the_run_after_5_s_without_a_client_and_never_when_the_client_comes_in_time() {
        let d = scratch("asked");
        let mut f = Fake::new();
        f.page.borrow_mut().asked = Some((0, SIGNIN.into()));
        f.client = Some(("f5vpn.exe".into(), 40));
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.live, s.do_), (State::ChromeAsked, false, None));
        assert_eq!(s.error.as_deref(), Some("Chrome asked before opening the VPN client; the link came from https://signin.test. Nothing was opened."));
        assert!(f.page.borrow().closed, "Chrome was closed");
        assert!(!s.error.unwrap().contains("Remote Desktop"));
        let d = scratch("asked-fast");
        let mut f = Fake::new();
        f.probe = Some(d.clone());
        f.page.borrow_mut().asked = Some((0, PORTAL.into()));
        f.client = Some(("f5vpn.exe".into(), 3));
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.seen_states, ["waiting_for_approval"], "{:?}", f.seen_states);
        // an origin with odd characters is cut to host characters
        assert_eq!(Fail::asked("https://a.test\n<b>").error, "Chrome asked before opening the VPN client; the link came from https://a.testb. Nothing was opened.");
    }

    // ---- policy: a warning, never a refusal ----

    #[test]
    fn a_chrome_policy_is_a_warning_in_the_status_and_never_stops_the_run() {
        let entry = |policy: &str, form: policy::Form, text: &str| policy::Entry { place: "HKLM Chromium".into(), policy: policy.into(), form, text: text.into() };
        let cases: Vec<(&str, Vec<policy::Entry>, bool, Option<&str>)> = vec![
            ("none", vec![], false, None),
            ("auto-launch", vec![entry("AutoLaunchProtocolsFromOrigins", policy::Form::One, r#"[{"allowed_origins":["*"],"protocol":"f5-vpn-test"}]"#)], false, Some("without asking")),
            ("allowlist host", vec![entry("URLAllowlist", policy::Form::Numbered, "portal.test")], false, Some("without asking")),
            ("blocklist scheme", vec![entry("URLBlocklist", policy::Form::Numbered, "f5-vpn-test://*")], false, Some("block")),
            ("unreadable value", vec![entry("URLBlocklist", policy::Form::One, "{not json")], false, Some("could not be read")),
            ("unreadable registry", vec![], true, Some("could not be read")),
        ];
        for (name, values, unreadable, want) in cases {
            let d = scratch("policy");
            let mut f = Fake::new();
            f.policy_values = values;
            f.policy_unreadable = unreadable;
            assert_eq!(do_start(&mut f, &d).code, 0);
            assert_eq!(worker(&mut f, &d), 0, "{name}: the run goes on, Chrome decides");
            let s = read_state(&d).unwrap().unwrap();
            assert_eq!(s.state, State::ConnectedClientStarted, "{name}");
            match want {
                None => assert_eq!(s.warning, None, "{name}"),
                Some(w) => {
                    let text = s.warning.as_deref().unwrap_or_else(|| panic!("{name}: no warning"));
                    assert!(text.contains(w), "{name}: {text}");
                    assert!(!text.contains("vpn.example") && !text.contains("{not json"), "{name}: the warning quotes no policy value: {text}");
                }
            }
            assert!(!f.page.borrow().navigated.is_empty(), "{name}: Chrome was started");
        }
    }

    // ---- the state file ----

    #[test]
    fn the_state_json_always_has_every_field() {
        let keys = ["state", "step", "since", "live", "error", "do", "warning", "run"];
        let mut all = vec![Status::idle()];
        for s in State::ALL {
            for st in Step::ALL {
                all.push(Status { state: s, step: Some(st), since: 5, live: true, error: Some("e \"x\"".into()), do_: Some("d".into()), warning: Some("w".into()), run: 3 });
            }
            all.push(Status { state: s, step: None, since: 5, live: false, error: None, do_: None, warning: None, run: 0 });
        }
        for s in all {
            let line = s.line();
            assert!(!line.contains('\n'));
            let j = json::parse(&line).unwrap();
            let Json::Obj(m) = &j else { panic!("not an object") };
            assert_eq!(m.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), keys, "{line}");
            assert_eq!(Status::from_json(&line).unwrap(), s);
        }
        let head = r#""step":null,"since":0,"error":null,"do":null,"warning":null,"run":0"#;
        assert!(Status::from_json(&format!(r#"{{"state":"idle",{head}}}"#)).unwrap_err().contains("\"live\""));
        assert!(Status::from_json(&format!(r#"{{"state":"weird","live":false,{head}}}"#)).is_err());
        for old in ["sign_in_needed", "handed_over", "connected", "inspected"] {
            assert!(Status::from_json(&format!(r#"{{"state":"{old}","live":false,{head}}}"#)).is_err(), "{old}: the old name is gone");
        }
        let names: Vec<&str> = State::ALL.iter().map(|s| s.name()).collect();
        assert_eq!(names, ["idle", "running", "password_needed", "waiting_for_approval", "connected_client_started", "chrome_asked", "failed", "refused"]);
    }

    #[test]
    fn status_reads_the_file_and_fails_only_when_it_cannot() {
        let d = scratch("status");
        let mut f = Fake::new();
        assert_eq!(status(&mut f, &d).unwrap(), Status::idle(), "no file is idle");
        assert!(!d.state().exists(), "status writes nothing");
        std::fs::write(d.state(), "not json").unwrap();
        assert!(status(&mut f, &d).unwrap_err().contains("vpn-state.json"));
        let s = Status { state: State::ConnectedClientStarted, step: None, since: 9, live: false, error: None, do_: None, warning: None, run: 4 };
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
    fn status_marks_a_run_whose_worker_died_as_failed() {
        let d = scratch("status-dead");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.lock_free = false;
        f.wall.set(f.wall() + 100);
        assert_eq!(status(&mut f, &d).unwrap().state, State::Running);
        f.lock_free = true;
        f.alive.push(999);
        f.wall.set(f.wall() - 100 + 5);
        assert_eq!(status(&mut f, &d).unwrap().state, State::Running);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::Running, "nothing was written");
        f.wall.set(f.wall() + START_WINDOW + 1);
        let s = status(&mut f, &d).unwrap();
        assert_eq!((s.state, s.error.as_deref(), s.live), (State::Failed, Some("the worker ended without finishing"), false));
        assert_eq!(read_state(&d).unwrap().unwrap(), s, "in the state file as well");
        assert!(texts(&d).contains(&"VPN run 1 failed: the worker ended without finishing".to_string()));
        let d = scratch("status-dead2");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.wall.set(f.wall() + 2);
        assert_eq!(status(&mut f, &d).unwrap().state, State::Failed);
        let before = std::fs::read(d.state()).unwrap();
        assert_eq!(status(&mut f, &d).unwrap().state, State::Failed);
        assert_eq!(std::fs::read(d.state()).unwrap(), before);
    }

    /// Every waiting state whose worker is gone is rewritten as failed; every final one, with the same worker gone, is printed as it is (6b.2).
    #[test]
    fn a_waiting_state_whose_worker_is_gone_is_failed_and_a_final_one_is_not() {
        for st in State::ALL {
            if matches!(st, State::Idle | State::Refused) {
                continue;
            }
            for live in [true, false] {
                let d = scratch("live-final");
                let mut f = Fake::new();
                assert_eq!(do_start(&mut f, &d).code, 0);
                f.wall.set(f.wall() + START_WINDOW + 5);
                let s = Status { state: st, step: Some(Step::Client), since: f.wall(), live, error: Some("e".into()), do_: Some("d".into()), warning: None, run: 1 };
                write_state(&d, &s).unwrap();
                let got = status(&mut f, &d).unwrap();
                if live {
                    assert_eq!((got.state, got.live), (State::Failed, false), "{st:?} waiting");
                } else {
                    assert_eq!(got, s, "{st:?} final");
                    assert_eq!(read_state(&d).unwrap().unwrap(), s);
                }
            }
        }
    }

    #[test]
    fn status_does_not_mark_a_run_failed_that_finished_between_its_read_and_its_lock() {
        let d = scratch("status-race");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.alive.clear();
        f.wall.set(f.wall() + START_WINDOW + 5);
        let done = Status { state: State::ConnectedClientStarted, step: None, since: f.wall(), live: false, error: None, do_: None, warning: None, run: 1 };
        let (dd, dn) = (d.clone(), done.clone());
        f.on_lock_try = Some(Box::new(move |_| write_state(&dd, &dn).unwrap()));
        let s = status(&mut f, &d).unwrap();
        assert_eq!(s, done, "the finished run is shown as it is");
        assert_eq!(read_state(&d).unwrap().unwrap(), done);
        assert!(!std::fs::read_to_string(d.record()).unwrap().contains("worker ended"));
        assert!(f.lock_tries >= 1);
        let d = scratch("status-gone");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.alive.clear();
        f.wall.set(f.wall() + START_WINDOW + 5);
        assert_eq!(status(&mut f, &d).unwrap().state, State::Failed);
    }

    /// A `vpn start` whose lock attempt meets a status poll's hold tries again for up to 2 s before it decides a run is going.
    #[test]
    fn start_retries_the_lock_for_2_s_before_it_decides_a_run_is_going() {
        let d = scratch("start-retry");
        let mut f = Fake::new();
        f.lock_busy_tries = 5;
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.state, f.spawned), (0, State::Running, 1));
        assert_eq!(o.status.run, 1);
        assert_eq!(f.lock_tries, 6);
        let d = scratch("start-retry-long");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        f.lock_tries = 0;
        f.lock_busy_tries = u32::MAX;
        f.wall.set(f.wall() + 5);
        let w0 = f.wall();
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.state, f.spawned), (0, State::Running, 1));
        assert_eq!(f.lock_tries as u64, LOCK_RETRY_MS / 100 + 1, "tried every 100 ms for 2 s");
        assert!(f.wall() - w0 >= 2, "and waited");
    }

    #[test]
    fn a_record_that_cannot_be_opened_refuses_the_start() {
        let d = scratch("norecord");
        let mut f = Fake::new();
        std::fs::create_dir_all(d.record().join("x")).unwrap();
        std::fs::create_dir_all(d.root.join("helper").join(format!("record.tsv.damaged-{}", f.wall())).join("y")).unwrap();
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 5, "{o:?}");
        assert!(o.status.error.unwrap().contains("unrecorded"));
        assert_eq!(f.spawned, 0, "no run without a record");
        assert!(!d.state().exists());
        write_state(&d, &Status { state: State::Running, step: Some(Step::Open), since: f.wall(), live: true, error: None, do_: None, warning: None, run: 1 }).unwrap();
        assert_eq!(worker(&mut f, &d), 3);
        assert!(f.page.borrow().navigated.is_empty());
    }

    /// A refused start never overwrites the state of the run it did not start.
    #[test]
    fn a_refused_start_never_overwrites_the_state() {
        for st in [State::PasswordNeeded, State::ConnectedClientStarted, State::Running, State::Failed, State::Idle] {
            let d = scratch("refuse-keeps");
            let s = Status { state: st, step: None, since: 11, live: false, error: None, do_: None, warning: None, run: 3 };
            write_state(&d, &s).unwrap();
            let before = std::fs::read(d.state()).unwrap();
            let mut f = Fake::new();
            let o = start(&mut f, &d, TOKEN);
            assert_eq!((o.code, o.status.state), (3, State::Refused));
            assert_eq!(o.status.run, 3);
            assert_eq!(std::fs::read(d.state()).unwrap(), before, "{st:?}");
            put_token(&d, "ffffffffffffffffffffffffffffffff", f.wall(), 1);
            assert_eq!(start(&mut f, &d, TOKEN).code, 3);
            assert_eq!(std::fs::read(d.state()).unwrap(), before);
        }
    }

    #[test]
    fn a_start_that_finds_a_dead_worker_fails_the_old_run_and_goes_on() {
        let d = scratch("deadworker");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).status.run, 1);
        f.wall.set(f.wall() + 5);
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.run), (0, 2), "{o:?}");
        assert!(texts(&d).contains(&"VPN run 1 failed: the worker ended without finishing".to_string()));
        assert_eq!(f.spawned, 2);
        f.alive.push(999);
        f.wall.set(f.wall() + 5);
        let before = std::fs::read(d.state()).unwrap();
        let o = do_start(&mut f, &d);
        assert_eq!((o.code, o.status.state, o.status.run), (0, State::Running, 2));
        assert_eq!(std::fs::read(d.state()).unwrap(), before);
        assert_eq!(f.spawned, 2);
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

    /// Every stored text is cut at 200 characters.
    #[test]
    fn browser_errors_are_cut_and_every_stored_text_is_at_most_200_characters() {
        assert_eq!(cap(&"x".repeat(500)).chars().count(), MAX_TEXT);
        assert_eq!(cap("é".repeat(300).as_str()).chars().count(), MAX_TEXT, "by characters, not bytes");
        let long = "A".repeat(5000);
        let s = Status { state: State::Failed, step: None, since: 1, live: false, error: Some(long.clone()), do_: Some(long.clone()), warning: Some(long), run: 1 };
        let back = Status::from_json(&s.line()).unwrap();
        assert_eq!(back.error.unwrap().chars().count(), MAX_TEXT);
        assert_eq!(back.do_.unwrap().chars().count(), MAX_TEXT);
        assert_eq!(back.warning.unwrap().chars().count(), MAX_TEXT);
        let d = scratch("capped");
        let mut rec = open_record(&d, 1).unwrap();
        note(&mut rec, 2, &"B".repeat(5000)).unwrap();
        note_problem(&mut rec, 3, &"C".repeat(5000)).unwrap();
        assert!(Record::open(d.record()).unwrap().all().iter().all(|e| e.detail.chars().count() <= MAX_TEXT));
    }

    #[test]
    fn config_reads_defaults_lists_and_rejects() {
        let c = cfg();
        assert_eq!((c.chrome.as_str(), c.button1.as_str(), c.scheme.as_str(), c.client_exe.as_str()), ("C:\\x\\chrome.exe", "Tunnel", "f5-vpn-test", "f5vpn.exe"));
        assert_eq!((c.portal_origin.as_str(), c.signin_origins.as_slice()), ("https://portal.test", &["https://signin.test".to_string()][..]));
        let t = "# c\nchrome = \"C:\\\\a b\\\\c.exe\" # trailing\nportal_url = \"https://x.test/\"\nbutton1 = \"A\"\nbutton2 = \"B\"\nportal_origin = 'https://x.test'\n";
        let c = parse_config(t).unwrap();
        assert_eq!((c.chrome.as_str(), c.scheme.as_str(), c.client_exe.as_str()), ("C:\\a b\\c.exe", "f5-vpn", "f5vpn.exe"));
        assert!(c.signin_origins.is_empty());
        assert!(parse_config("chrome = \"x\"\n").unwrap_err().contains("is missing"));
        assert!(parse_config(&format!("{CFG}extra = \"x\"\n")).unwrap_err().contains("unknown key"));
        for gone in ["handoff_scheme = \"f5-vpn\"", "handoff_pattern = \"x\"", "headless = \"true\"", "start_url = \"https://x.test/\"", "inspect_words = []"] {
            assert!(parse_config(&format!("{CFG}{gone}\n")).unwrap_err().contains("unknown key"), "{gone}");
        }
        assert!(parse_config(&format!("{CFG}scheme = \"x\"\n")).unwrap_err().contains("duplicate"));
        assert!(parse_config("chrome = \"C:\\x\"\n").unwrap_err().contains("escape"));
        assert!(parse_config(&CFG.replace("chrome = 'C:\\x\\chrome.exe'", "chrome = \"\"")).unwrap_err().contains("non-empty"));
        assert!(parse_config("chrome\n").unwrap_err().contains("line 1"));
        for bad in ["http", "javascript", "F5", "", "a b"] {
            assert!(parse_config(&CFG.replace("f5-vpn-test", bad)).is_err(), "scheme {bad:?}");
        }
        for bad in ["f5vpn", "..\\f5vpn.exe", "a/b.exe", ".exe", "f5 vpn.exe"] {
            assert!(parse_config(&CFG.replace("f5vpn.exe", bad)).is_err(), "client_exe {bad:?}");
        }
    }

    #[test]
    fn the_portal_page_must_be_https_in_a_release_build() {
        let local = CFG.replace("https://portal.test/vpn", "http://127.0.0.1:1/x").replace("\"https://portal.test\"", "\"http://127.0.0.1:1\"").replace("f5-vpn-test", "f5-vpn");
        assert!(parse_config_with(&local, true).is_ok());
        assert!(parse_config_with(&local, false).unwrap_err().contains("https"));
        assert!(parse_config_with(&CFG.replace("https://portal.test", "http://portal.test").replace("f5-vpn-test", "f5-vpn"), false).unwrap_err().contains("https"));
    }

    // ---- the profile ----

    /// Writes the files a Chrome profile holds into the run's profile folder, as a real run would leave them.
    fn fill_at(p: &Path) {
        for rel in ["Default/History", "Default/Visited Links", "Default/Top Sites", "Default/Sessions/Session_1", "Default/Cache/Cache_Data/data_2", "Default/Code Cache/js/x", "Default/Service Worker/CacheStorage/y", "Default/Network/Network Persistent State", "Default/Network/Cookies", "Default/Network/Cookies-journal", "Local State", "Default/Login Data"] {
            let f = rel.split('/').fold(p.to_path_buf(), |a, s| a.join(s));
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "x").unwrap();
        }
    }

    /// After a run Chrome has ended and the wipe has run; the sign-in stays.
    #[test]
    fn after_a_run_the_profile_is_wiped_except_the_sign_in() {
        let d = scratch("wipe-start");
        let mut f = Fake::new();
        let p = d.profile();
        f.on_launch = Some(Box::new(move |_| fill_at(&p)));
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let p = d.profile();
        for gone in ["Default/History", "Default/Visited Links", "Default/Top Sites", "Default/Sessions", "Default/Cache", "Default/Code Cache", "Default/Service Worker", "Default/Network/Network Persistent State", "Default/Login Data"] {
            assert!(!gone.split('/').fold(p.clone(), |a, s| a.join(s)).exists(), "{gone} is still there");
        }
        for kept in profile::KEPT {
            assert!(kept.split('/').fold(p.clone(), |a, s| a.join(s)).exists(), "{kept} was deleted");
        }
        let pref = std::fs::read_to_string(p.join("Default").join("Preferences")).unwrap();
        assert!(!pref.contains("allowed_origin_protocol_pairs") && pref.contains("\"credentials_enable_service\":false"), "the pair is not kept after the run: {pref}");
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
        assert_eq!(s.state, State::ConnectedClientStarted, "the result stands");
        assert!(s.error.unwrap().contains("still running"));
        assert!(texts(&d).iter().any(|t| t.contains("VPN profile:")), "{:?}", texts(&d));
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
        assert!(texts(&d).iter().any(|t| t.contains("could not be wiped")));
    }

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

    /// The profile is scrubbed before every launch (what an earlier, dead run left is gone when Chrome starts).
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

    /// A run whose record cannot be written after the launch dies; the next `vpn status` scrubs the profile.
    #[test]
    fn a_run_that_dies_after_the_launch_is_scrubbed_by_the_next_status() {
        let d = scratch("died-record");
        let mut f = Fake::new();
        let (p, rec) = (d.profile(), d.record());
        f.on_launch = Some(Box::new(move |_| {
            fill_at(&p);
            std::fs::create_dir_all(p.join("Default").join("IndexedDB")).unwrap();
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

    /// A panic after the launch; the same.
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

    /// A marker whose Chrome still runs, or whose run holds the lock, is not scrubbed; `vpn start` scrubs too.
    #[test]
    fn a_marker_is_scrubbed_only_when_no_chrome_runs_and_by_start_as_well() {
        let d = scratch("marker-rules");
        dirty(&d);
        write_marker(&d, Marker { pid: 4321, created: 5000 }).unwrap();
        let mut f = Fake::new();
        f.alive = vec![4321];
        status(&mut f, &d).unwrap();
        assert!(d.profile().join("Default").join("IndexedDB").exists(), "Chrome runs: nothing is deleted under it");
        // C4: a start that holds the lock finds the marked Chrome still there (left suspended): it is ended, by id and creation time
        let o = do_start(&mut f, &d);
        assert_eq!(o.code, 0, "{o:?}");
        assert_eq!(f.terminated, [4321]);
        only_kept_remain(&d);
        // C3: the same id with another creation time is another process: not ended, and the profile is scrubbed
        dirty(&d);
        write_marker(&d, Marker { pid: 4321, created: 5000 }).unwrap();
        let mut f = Fake::new();
        f.alive = vec![4321];
        f.created.insert(4321, 9999);
        status(&mut f, &d).unwrap();
        assert!(!d.marker().exists(), "a process with the marker's id and another creation time is not ours: scrubbed");
        assert!(f.terminated.is_empty());
        only_kept_remain(&d);
        // an older marker (a pid only) proves nothing either
        dirty(&d);
        std::fs::write(d.marker(), "4321").unwrap();
        status(&mut f, &d).unwrap();
        assert!(f.terminated.is_empty() && !d.marker().exists());
        dirty(&d);
        write_marker(&d, Marker { pid: 4321, created: 5000 }).unwrap();
        let mut f = Fake::new();
        f.alive.clear();
        f.lock_free = false;
        status(&mut f, &d).unwrap();
        assert!(d.profile().join("Default").join("IndexedDB").exists(), "a run holds the lock: its worker scrubs");
        f.lock_free = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        only_kept_remain(&d);
    }

    // ---- the live view (5b) ----

    fn line_at(at: u64, l: &str) -> (u64, String) {
        (at, l.to_string())
    }

    fn tok_line(at: u64) -> (u64, String) {
        (at, view::token_line(TOKEN).trim_end().to_string())
    }

    /// The viewer's last line, if it is a closed line: its reason.
    fn closed_reason(sent: &[String]) -> Option<String> {
        let last = sent.last()?;
        match json::parse(last).ok()? {
            Json::Obj(m) => match m.as_slice() {
                [(k, Json::Str(r))] if k == "closed" => Some(r.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Runs a worker whose page asks for a password from second 2 to `until`, with a viewer who connects at second 5 and sends `lines`.
    fn view_run(name: &str, until: u64, lines: Vec<(u64, String)>, tweak: impl FnOnce(&mut Fake)) -> (Dirs, Fake, Vec<String>) {
        let d = scratch(name);
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.password_at = Some(2);
            p.password_until = Some(until);
        }
        f.chan.borrow_mut().connects = VecDeque::from([5]);
        f.chan.borrow_mut().incoming = lines.into();
        put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
        f.client = None;
        tweak(&mut f);
        assert_eq!(do_start(&mut f, &d).code, 0);
        worker(&mut f, &d); // 0 if its time ended on a password, 5 if no client came: the view is what is under test
        let sent = f.chan.borrow().sent.clone();
        (d, f, sent)
    }

    /// Pictures go to the viewer; a tap, a text, keys and a close reach the page; the record has only the times; the last line is `closed`.
    #[test]
    fn the_view_sends_pictures_does_what_it_is_asked_and_ends_with_a_closed_line() {
        let lines = vec![tok_line(5), line_at(6, r#"{"tap":[100,50]}"#), line_at(7, r#"{"text":"PW-SECRET-123"}"#), line_at(8, r#"{"key":"Enter"}"#), line_at(8, r#"{"key":"Tab"}"#), line_at(9, r#"{"key":"Backspace"}"#), line_at(12, r#"{"close":true}"#)];
        let (d, f, sent) = view_run("view-ok", 60, lines, |_| {});
        let p = f.page.borrow();
        assert_eq!(p.taps, [(100, 50)]);
        assert_eq!(p.texts, ["PW-SECRET-123"]);
        assert_eq!(p.keys, [Key::Enter, Key::Tab, Key::Backspace]);
        assert!(sent.iter().any(|l| l.starts_with(r#"{"frame":"JPEG"#)), "{sent:?}");
        assert!(sent.iter().all(|l| !l.contains("PW-SECRET")));
        assert_eq!(closed_reason(&sent).as_deref(), Some("closed_by_user"), "{sent:?}");
        assert!(p.stops >= 1 && !p.casting, "the pictures stop with the view");
        assert!(!d.view_token().exists(), "the token was used up");
        let rec = texts(&d);
        let v: Vec<&String> = rec.iter().filter(|t| t.starts_with("view ")).collect();
        assert_eq!(v.len(), 2, "{rec:?}");
        assert!(v[0].starts_with("view opened ") && v[0].len() == "view opened HH:MM".len(), "{}", v[0]);
        assert!(v[1].starts_with("view closed ") && v[1].ends_with("(closed_by_user)"), "{}", v[1]);
    }

    /// 5b.3: the text a viewer types and the pixels of a frame never reach the record, the state, the status line, a log or any file under
    /// the run's folder (scanned as bytes, as UTF-8 and as UTF-16), nor the `Debug` of the command that carried it.
    #[test]
    fn a_typed_text_and_a_frame_never_reach_the_record_the_state_or_any_file() {
        const SECRET: &str = "PW-SECRET-q9x7Z-hunter2";
        const PIXELS: &str = "MARKERPIXELS-zz81";
        let lines = vec![tok_line(5), line_at(6, &format!(r#"{{"text":"{SECRET}"}}"#)), line_at(8, r#"{"close":true}"#)];
        let (d, f, sent) = view_run("view-secret", 60, lines, |f| f.page.borrow_mut().frame_marker = PIXELS.into());
        assert_eq!(f.page.borrow().texts, [SECRET]);
        assert!(sent.iter().any(|l| l.contains(PIXELS)), "the frames did reach the viewer");
        let everything = all_text(&d);
        for m in [SECRET, "hunter2", PIXELS] {
            assert!(!everything.contains(m), "{m} reached a file");
        }
        assert!(everything.contains("view opened") && everything.contains("view closed"), "the scan found the record it scans");
        assert!(sent.iter().all(|l| !l.contains("hunter2")), "{sent:?}");
        let s = status(&mut Fake::new(), &d).unwrap();
        assert!(!s.line().contains("hunter2"));
        assert!(!format!("{:?}", view::parse_cmd(&format!(r#"{{"text":"{SECRET}"}}"#))).contains("hunter2"));
        // the viewer's own process keeps nothing either: it pumps
        let d2 = scratch("view-secret-client");
        let mut f2 = Fake::new();
        write_state(&d2, &Status { state: State::PasswordNeeded, step: Some(Step::Portal), since: f2.wall(), live: true, error: None, do_: None, warning: None, run: 1 }).unwrap();
        f2.lock_free = false;
        put_token_at(&d2.view_token(), TOKEN, f2.wall(), 1);
        let input = std::io::Cursor::new(format!("{{\"text\":\"{SECRET}\"}}\n").into_bytes());
        view(&mut f2, &d2, TOKEN, input, Sink(Arc::default())).unwrap();
        let to_worker = String::from_utf8_lossy(&f2.view_to_worker.lock().unwrap()).to_string();
        assert!(to_worker.starts_with(r#"{"token":"#) && to_worker.contains(SECRET), "token line first, then the text, to the worker only");
        assert!(!all_text(&d2).contains(SECRET), "and no file");
    }

    /// 5b.2 refused_input: anything but the four shapes is refused with a fixed text, and the view ends (not the run).
    #[test]
    fn a_line_that_is_not_a_command_is_refused_and_the_view_ends() {
        for (name, bad) in [("shape", r#"{"eval":"1"}"#), ("json", "not json"), ("two", r#"{"key":"Enter","text":"x"}"#), ("key", r#"{"key":"Escape"}"#), ("allow", r#"{"allow_once":true}"#)] {
            let (d, f, sent) = view_run(&format!("view-bad-{name}"), 60, vec![tok_line(5), line_at(6, bad), line_at(7, r#"{"tap":[1,2]}"#)], |_| {});
            assert!(sent.iter().any(|l| l.starts_with(r#"{"notice":"refused"#)), "{name}: {sent:?}");
            assert!(f.page.borrow().taps.is_empty(), "{name}: nothing after the refusal was done");
            assert_eq!(closed_reason(&sent).as_deref(), Some("refused_input"), "{name}: {sent:?}");
            assert!(texts(&d).iter().any(|t| t.starts_with("view closed") && t.ends_with("(refused_input)")), "{name}: {:?}", texts(&d));
            assert!(read_state(&d).unwrap().unwrap().error.unwrap().contains("did not start within 300 s"), "{name}: the run went on to its own end");
        }
    }

    /// 5b.4: a connection that does not present the view's token first is refused; a reused token and a second connection are refused.
    #[test]
    fn a_connection_without_the_token_is_refused_and_a_used_token_and_a_second_connection_fail() {
        // a command first: refused, no pictures started
        let (d, f, sent) = view_run("view-notoken", 60, vec![line_at(5, r#"{"tap":[1,2]}"#)], |_| {});
        assert!(f.page.borrow().taps.is_empty() && f.page.borrow().starts == 0, "no picture stream, no input");
        assert_eq!(closed_reason(&sent).as_deref(), Some("refused_input"), "{sent:?}");
        assert!(texts(&d).iter().any(|t| t.starts_with("view refused")), "{:?}", texts(&d));
        assert!(d.view_token().exists(), "a connection that did not present it leaves it unused");
        // silence for 5 s: dropped
        let (_, f, _) = view_run("view-silent", 60, vec![], |_| {});
        assert_eq!(f.page.borrow().starts, 0);
        // a wrong token
        let (_, f, sent) = view_run("view-wrongtoken", 60, vec![line_at(5, r#"{"token":"ffffffffffffffffffffffffffffffff"}"#), line_at(6, r#"{"tap":[1,2]}"#)], |_| {});
        assert!(f.page.borrow().taps.is_empty() && f.page.borrow().starts == 0);
        assert_eq!(closed_reason(&sent).as_deref(), Some("refused_input"));
        // the start token is not the view's token: the view token file is a different file
        let (d, f, _) = view_run("view-ok-then-reuse", 60, vec![tok_line(5), line_at(7, r#"{"close":true}"#), tok_line(20), line_at(21, r#"{"tap":[3,4]}"#)], |f| f.chan.borrow_mut().connects.push_back(20));
        assert!(!d.view_token().exists());
        assert_eq!(f.page.borrow().starts, 1, "the first view only; the second connection used a token that was gone");
        assert!(f.page.borrow().taps.is_empty());
        assert_eq!(f.chan.borrow().hangups, 2);
        // a stale token
        let (_, f, _) = view_run("view-stale", 60, vec![tok_line(5)], |f| f.chan.borrow_mut().connects = VecDeque::from([40]));
        assert_eq!(f.page.borrow().starts, 0, "30 s old at the time it was presented");
    }

    /// 5b.1: before each frame and each input the page must be on the portal or a sign-in origin; otherwise it is dropped and the view ends.
    #[test]
    fn the_view_ends_and_drops_input_and_frames_when_the_page_is_off_the_site() {
        // the page leaves at second 8: a tap sent at second 9 is not delivered, the last line says why
        let lines = vec![tok_line(5), line_at(6, r#"{"tap":[1,1]}"#), line_at(9, r#"{"tap":[2,2]}"#), line_at(9, r#"{"text":"x"}"#)];
        let (d, f, sent) = view_run("view-left", 60, lines, |f| f.page.borrow_mut().moves_to = Some((8, "https://evil.test".into())));
        assert_eq!(f.page.borrow().taps, [(1, 1)], "only the input made while the page was on the site");
        assert!(f.page.borrow().texts.is_empty());
        assert_eq!(closed_reason(&sent).as_deref(), Some("left_site"), "{sent:?}");
        assert!(sent.iter().all(|l| !l.contains("JPEG9") && !l.contains("JPEG10")), "no frame made after the page left the site: {sent:?}");
        assert!(texts(&d).iter().any(|t| t.starts_with("view closed") && t.ends_with("(left_site)")));
        // input is checked at the moment it arrives, even before any frame is due
        let (_, f, sent) = view_run("view-left-input", 60, vec![tok_line(5), line_at(6, r#"{"key":"Enter"}"#)], |f| {
            let mut p = f.page.borrow_mut();
            p.moves_to = Some((6, "https://evil.test".into()));
            p.frames = 1000; // no frame is due: only the input check can end it
        });
        assert!(f.page.borrow().keys.is_empty(), "the key was dropped");
        assert_eq!(closed_reason(&sent).as_deref(), Some("left_site"));
        // a sign-in origin is on the site
        let (_, f, _) = view_run("view-signin", 60, vec![tok_line(5), line_at(6, r#"{"tap":[5,5]}"#), line_at(7, r#"{"close":true}"#)], |f| f.page.borrow_mut().moves_to = Some((3, SIGNIN.into())));
        assert_eq!(f.page.borrow().taps, [(5, 5)]);
    }

    /// 5b.2 signed_in: after a text was typed, the page back on the portal origin with no password field ends the view; the run goes on.
    #[test]
    fn the_view_ends_signed_in_when_the_page_is_back_on_the_portal_after_a_password() {
        let lines = vec![tok_line(5), line_at(6, r#"{"text":"pw"}"#)];
        let (d, _f, sent) = view_run("view-signed-in", 12, lines, |f| {
            let mut p = f.page.borrow_mut();
            p.origin = SIGNIN.into();
            p.moves_to = Some((12, PORTAL.into()));
            p.button1_at = Some(13);
            p.button2_at = Some(14);
            drop(p);
            f.client = Some(("f5vpn.exe".into(), 3));
        });
        assert_eq!(closed_reason(&sent).as_deref(), Some("signed_in"), "{sent:?}");
        assert!(texts(&d).iter().any(|t| t.starts_with("view closed") && t.ends_with("(signed_in)")));
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::ConnectedClientStarted, "the run went on");
        // not before a password: looking at a portal that never asked for one is not signing in
        let (_, _, sent) = view_run("view-no-text", 20, vec![tok_line(5), line_at(30, r#"{"close":true}"#)], |f| {
            let mut p = f.page.borrow_mut();
            p.password_at = None;
            p.button1_at = None; // the run waits at the portal's first button: state running
        });
        assert_ne!(closed_reason(&sent).as_deref(), Some("signed_in"), "{sent:?}");
    }

    /// 5b.2 timeout, run_ended; a viewer that has gone ends the view as closed_by_user.
    #[test]
    fn the_view_ends_at_600_s_when_the_run_ends_and_when_the_viewer_goes() {
        let d = scratch("view-600");
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.password_at = Some(2); // a password page for ever: the run waits, only the view's own 600 s ends the view
            p.button1_at = None;
        }
        f.client = None;
        f.chan.borrow_mut().connects = VecDeque::from([5]);
        f.chan.borrow_mut().incoming = VecDeque::from([tok_line(5)]);
        put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
        assert_eq!(do_start(&mut f, &d).code, 0);
        worker(&mut f, &d);
        let sent = f.chan.borrow().sent.clone();
        assert_eq!(closed_reason(&sent).as_deref(), Some("timeout"), "{:?}", sent.last());
        assert!(texts(&d).iter().any(|t| t.starts_with("view closed") && t.ends_with("(timeout)")), "{:?}", texts(&d));
        // the run ends while the view is open
        let (d, f, sent) = view_run("view-run-ends", 40, vec![tok_line(5)], |f| {
            f.client = Some(("f5vpn.exe".into(), 3));
            f.page.borrow_mut().password_until = Some(10);
        });
        assert_eq!(closed_reason(&sent).as_deref(), Some("run_ended"), "{sent:?}");
        assert!(texts(&d).iter().any(|t| t.starts_with("view closed") && t.ends_with("(run_ended)")), "{:?}", texts(&d));
        assert!(f.chan.borrow().hangups >= 1 && f.page.borrow().stops >= 1);
        // a viewer that has gone
        let (d, _, _) = view_run("view-gone", 20, vec![tok_line(5)], |f| f.chan.borrow_mut().gone = true);
        assert!(texts(&d).iter().any(|t| t.starts_with("view closed") && t.ends_with("(closed_by_user)")), "{:?}", texts(&d));
    }

    /// C1: at success, after Chrome was closed, the worker hands the job over (the client outlives it); a failed run does not.
    #[test]
    fn a_connected_run_releases_the_client_from_the_job_and_a_failed_one_does_not() {
        let d = scratch("c1");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        assert_eq!(f.page.borrow().released, ["f5vpn.exe"]);
        let d = scratch("c1-fail");
        let mut f = Fake::new();
        f.client = None;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert!(f.page.borrow().released.is_empty(), "a run that failed keeps the kill: the client, if any, ends with it");
    }

    /// `vpn view`: its own token, one use; only while a run waits and its worker lives.
    #[test]
    fn vpn_view_takes_its_own_token_and_only_for_a_run_that_is_going() {
        let live = |st: State| Status { state: st, step: Some(Step::Portal), since: 1_800_000_000, live: true, error: None, do_: None, warning: None, run: 1 };
        let go = |d: &Dirs, f: &mut Fake, given: &str| view(f, d, given, std::io::Cursor::new(b"{\"close\":true}\n".to_vec()), Sink(Arc::default()));
        for st in [State::Running, State::PasswordNeeded, State::WaitingForApproval] {
            let d = scratch("view-ok-state");
            let mut f = Fake::new();
            f.lock_free = false;
            write_state(&d, &live(st)).unwrap();
            f.view_lines_from_worker = b"{\"frame\":\"A\",\"w\":1,\"h\":1}\n".to_vec();
            put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
            assert!(go(&d, &mut f, TOKEN).is_ok(), "{st:?}");
            assert!(d.view_token().exists(), "the worker, not the viewer, uses the token up when the connection presents it");
            let sent = String::from_utf8_lossy(&f.view_to_worker.lock().unwrap()).to_string();
            assert_eq!(sent, format!("{}{{\"close\":true}}\n", view::token_line(TOKEN)), "the token line first, then the viewer's own lines");
        }
        for (name, s) in [("final", Status { live: false, ..live(State::PasswordNeeded) }), ("connected", Status { live: false, ..live(State::ConnectedClientStarted) }), ("failed", Status { live: false, ..live(State::Failed) }), ("idle", Status::idle())] {
            let d = scratch("view-no-state");
            let mut f = Fake::new();
            f.lock_free = false;
            write_state(&d, &s).unwrap();
            put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
            let (code, e) = go(&d, &mut f, TOKEN).unwrap_err();
            assert_eq!(code, 3, "{name}");
            assert!(e.contains("no run is going"), "{name}: {e}");
        }
        let d = scratch("view-dead");
        let mut f = Fake::new();
        write_state(&d, &live(State::PasswordNeeded)).unwrap();
        f.wall.set(f.wall() + START_WINDOW + 5);
        put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
        assert_eq!(go(&d, &mut f, TOKEN).unwrap_err().0, 3);
        // exit 3 without the token; the start token opens no view
        let d = scratch("view-tokens");
        let mut f = Fake::new();
        f.lock_free = false;
        write_state(&d, &live(State::PasswordNeeded)).unwrap();
        put_token(&d, TOKEN, f.wall(), 1);
        let (code, e) = go(&d, &mut f, TOKEN).unwrap_err();
        assert_eq!((code, e.contains("no token file")), (3, true), "a start token opens no view: {e}");
        assert!(d.token().exists(), "and the start token was not used up by it");
        put_token_at(&d.view_token(), "ffffffffffffffffffffffffffffffff", f.wall(), 1);
        assert!(go(&d, &mut f, TOKEN).unwrap_err().1.contains("does not match"));
        put_token_at(&d.view_token(), TOKEN, f.wall(), TOKEN_MAX_AGE);
        assert!(go(&d, &mut f, TOKEN).unwrap_err().1.contains("stale"));
        std::fs::remove_file(d.view_token()).unwrap();
        assert!(go(&d, &mut f, TOKEN).unwrap_err().1.contains("no token file"));
        assert_eq!(go(&d, &mut f, "xyz").unwrap_err().0, 2, "a malformed token argument");
        let d = scratch("view-nochan");
        let mut f = Fake::new();
        f.lock_free = false;
        f.view_connect_fails = true;
        write_state(&d, &live(State::PasswordNeeded)).unwrap();
        put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
        assert_eq!(go(&d, &mut f, TOKEN).unwrap_err().0, 5);
    }

    #[test]
    fn a_channel_that_cannot_be_made_is_a_failure_at_open_and_chrome_is_closed() {
        let d = scratch("nochannel");
        let mut f = Fake::new();
        f.listen_fails = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!((s.state, s.step), (State::Failed, Some(Step::Open)));
        assert!(s.error.unwrap().contains("live view's channel"));
        assert!(f.page.borrow().closed && f.page.borrow().navigated.is_empty());
    }

    #[test]
    fn the_record_time_is_hh_mm() {
        assert_eq!(hh_mm(0), "00:00");
        assert_eq!(hh_mm(3600 * 14 + 60 * 3 + 59), "14:03");
        assert_eq!(hh_mm(86399), "23:59");
        assert_eq!(hh_mm(1_800_000_000), "08:00");
    }

    // ---- fix round (spec section 6) ----

    /// S3: `vpn run` acts only when the last-start file names this process as the worker; a hand-typed run exits 3 and changes nothing.
    #[test]
    fn a_hand_typed_run_is_refused_and_a_started_one_is_not() {
        let d = scratch("s3");
        let mut f = Fake::new();
        assert_eq!(do_start(&mut f, &d).code, 0);
        let before = std::fs::read_to_string(d.state()).unwrap();
        let mut hand = Fake::new(); // a process that `vpn start` did not spawn: its id is 777, the worker's is 999
        assert_eq!(worker(&mut hand, &d), 3);
        assert_eq!(std::fs::read_to_string(d.state()).unwrap(), before, "the state was left alone");
        assert!(hand.page.borrow().navigated.is_empty());
        let d = scratch("s3-none"); // no last-start file at all
        let mut hand = Fake::new();
        write_state(&d, &Status { state: State::Running, step: Some(Step::Open), since: hand.wall(), live: true, error: None, do_: None, warning: None, run: 1 }).unwrap();
        assert_eq!(worker(&mut hand, &d), 3);
        assert!(hand.page.borrow().navigated.is_empty());
    }

    /// S4: the wait holds from the navigate call, even when the call fails.
    #[test]
    fn the_wait_holds_when_the_navigation_itself_fails() {
        let d = scratch("s4");
        let mut f = Fake::new();
        f.page.borrow_mut().navigate_fails = true;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        assert!(read_gap(&d).unwrap().unwrap().reached_okta, "the 10 minute wait is kept");
    }

    /// S5: what vpn.toml may name.
    #[test]
    fn vpn_toml_names_only_a_chrome_under_program_files_the_f5_scheme_and_a_portal_url_on_its_origin() {
        let roots = ["C:\\Program Files".to_string(), "C:\\Users\\u\\AppData\\Local\\Google\\Chrome\\Application".to_string()];
        for ok in ["C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe", "c:/program files/Google/Chrome/Application/CHROME.EXE", "C:\\Users\\u\\AppData\\Local\\Google\\Chrome\\Application\\chrome.exe"] {
            assert!(check_chrome(ok, &roots).is_ok(), "{ok}");
        }
        for bad in ["C:\\Users\\u\\Downloads\\chrome.exe", "C:\\Program Files\\x\\evil.exe", "C:\\Program Files\\..\\Temp\\chrome.exe", "C:\\Program FilesX\\chrome.exe", "chrome.exe", "\\\\host\\share\\chrome.exe", "C:\\Program Files\\chrome.exe.bat"] {
            assert!(check_chrome(bad, &roots).is_err(), "{bad}");
        }
        assert!(check_chrome("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe", &[]).is_err(), "no root known: refused");
        let base = |extra: &str, chrome: &str, url: &str| format!("chrome = '{chrome}'\nportal_url = \"{url}\"\nbutton1 = \"a\"\nbutton2 = \"b\"\nportal_origin = \"https://portal.test\"\n{extra}");
        let good_chrome = format!("{}\\Google\\Chrome\\Application\\chrome.exe", chrome_roots().first().cloned().unwrap_or_default());
        let _ = good_chrome;
        // the scheme: anything but f5-vpn is refused (the test scheme only in a test build)
        let e = parse_config_with(&base("scheme = \"mailto-ish\"\n", "C:\\x\\chrome.exe", "https://portal.test/x"), true).unwrap_err();
        assert!(e.contains("not allowed"), "{e}");
        assert!(parse_config_with(&base("scheme = \"f5-vpn-test\"\n", "C:\\x\\chrome.exe", "https://portal.test/x"), true).is_ok());
        let e = parse_config_with(&base("scheme = \"f5-vpn-test\"\n", "C:\\x\\chrome.exe", "https://portal.test/x"), false).unwrap_err();
        assert!(e.contains("not allowed") || e.contains("chrome"), "{e}");
        // the portal URL is on the portal origin
        let e = parse_config_with(&base("", "C:\\x\\chrome.exe", "https://other.test/x"), true).unwrap_err();
        assert!(e.contains("portal_url must be on portal_origin"), "{e}");
        assert!(parse_config_with(&base("", "C:\\x\\chrome.exe", "https://portal.test:443/x"), true).is_ok());
        // signin origins are https
        let e = parse_config_with(&base("signin_origins = [\"http://s.test\"]\n", "C:\\x\\chrome.exe", "https://portal.test/x"), false).unwrap_err();
        assert!(e.contains("https://"), "{e}");
        // outside a test build the chrome path is checked
        let e = parse_config_with(&base("", "C:\\x\\chrome.exe", "https://portal.test/x"), false).unwrap_err();
        assert!(e.contains("chrome"), "{e}");
    }

    /// V2: only a text sent while a password field shows counts as typed; a text on a page with no password never makes `signed_in`.
    #[test]
    fn a_text_sent_with_no_password_field_showing_is_not_a_typed_password() {
        let lines = vec![tok_line(5), line_at(6, r#"{"text":"hello"}"#), line_at(40, r#"{"close":true}"#)];
        let (_, _, sent) = view_run("view-v2", 20, lines, |f| {
            let mut p = f.page.borrow_mut();
            p.password_at = None;
            p.button1_at = None;
        });
        assert_eq!(closed_reason(&sent).as_deref(), Some("closed_by_user"), "{sent:?}");
    }

    /// V3: a view opened when the run is already past the password (waiting for the phone) closes signed_in within 2 s.
    #[test]
    fn a_view_on_a_signed_in_portal_closes_within_2_s() {
        // the viewer would close at second 7; the view must have ended by itself before: auth at 5, so within 2 s
        let (d, _, sent) = view_run("view-v3", 20, vec![tok_line(5), line_at(7, r#"{"close":true}"#)], |f| {
            f.page.borrow_mut().password_at = None; // the default page presses both buttons by itself and the run waits for the phone
        });
        assert_eq!(closed_reason(&sent).as_deref(), Some("signed_in"), "{sent:?}");
        assert!(texts(&d).iter().any(|t| t.ends_with("(signed_in)")), "{:?}", texts(&d));
    }

    /// V7: a viewer that does not read ends the view; the run goes on.
    #[test]
    fn a_viewer_that_does_not_read_ends_the_view_as_stalled() {
        let (d, _, _) = view_run("view-v7", 60, vec![tok_line(5)], |f| f.chan.borrow_mut().stalled = true);
        assert!(texts(&d).iter().any(|t| t.starts_with("view closed") && t.ends_with("(viewer_stalled)")), "{:?}", texts(&d));
    }

    // ---- manual mode: no button names, the user taps in the live view (section 8) ----

    const MANUAL_CFG: &str = "chrome = 'C:\\x\\chrome.exe'\nportal_url = \"https://portal.test/vpn\"\nscheme = \"f5-vpn-test\"\nclient_exe = \"f5vpn.exe\"\nportal_origin = \"https://portal.test\"\nsignin_origins = [\"https://signin.test\"]\n";

    /// Section 8.1: button1 and button2 come both or neither; neither is manual mode.
    #[test]
    fn the_two_button_names_come_both_or_neither() {
        assert!(!cfg().manual());
        let c = parse_config(MANUAL_CFG).unwrap();
        assert!(c.manual() && c.button1.is_empty() && c.button2.is_empty());
        for half in [CFG.replace("button2 = \"Start\"\n", ""), CFG.replace("button1 = \"Tunnel\"\n", "")] {
            assert!(parse_config(&half).unwrap_err().contains("both be given or both left out"), "{half}");
        }
        assert!(parse_config(&CFG.replace("button1 = \"Tunnel\"\n", "button1 = \"\"\n")).unwrap_err().contains("non-empty"));
    }

    /// A manual run at the portal: nothing is pressed, the state asks the user to tap (password_needed, step portal, the fixed text), the
    /// view stays open past the sign-in (no `signed_in`), and the client's start ends the run and the view (run_ended).
    #[test]
    fn manual_mode_presses_nothing_keeps_the_view_open_and_ends_when_the_client_starts() {
        let d = scratch("manual");
        std::fs::write(d.root.join("vpn.toml"), MANUAL_CFG).unwrap();
        let mut f = Fake::new();
        {
            let mut p = f.page.borrow_mut();
            p.password_at = Some(2);
            p.password_until = Some(12); // the sign-in, then the portal
        }
        f.client = Some(("f5vpn.exe".into(), 120)); // 120 s after the portal showed: the user's taps started it
        f.chan.borrow_mut().connects = VecDeque::from([5]);
        f.chan.borrow_mut().incoming = VecDeque::from([tok_line(5), line_at(6, r#"{"text":"pw"}"#), line_at(60, r#"{"tap":[10,20]}"#)]);
        put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
        f.probe = Some(d.clone());
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let sent = f.chan.borrow().sent.clone();
        assert!(f.page.borrow().press_calls.is_empty(), "the helper presses nothing: {:?}", f.page.borrow().press_calls);
        assert_eq!(f.page.borrow().taps, [(10, 20)], "the user's tap at the portal reached the page");
        assert_eq!(closed_reason(&sent).as_deref(), Some("run_ended"), "the view stayed open after the sign-in: {sent:?}");
        assert!(f.seen_do.iter().any(|t| t == MANUAL_DO), "{:?}", f.seen_do);
        assert_eq!(read_state(&d).unwrap().unwrap().state, State::ConnectedClientStarted);
        assert!(texts(&d).iter().any(|t| t.starts_with("VPN portal shown")), "{:?}", texts(&d));
        assert_eq!(f.page.borrow().released, ["f5vpn.exe"]);
    }

    /// No client within `MANUAL_WAIT` s of the portal: the run fails at the client step, the view ends run_ended, nothing was pressed.
    #[test]
    fn manual_mode_gives_the_user_ten_minutes() {
        let d = scratch("manual-late");
        std::fs::write(d.root.join("vpn.toml"), MANUAL_CFG).unwrap();
        let mut f = Fake::new();
        f.client = None;
        f.chan.borrow_mut().connects = VecDeque::from([5]);
        f.chan.borrow_mut().incoming = VecDeque::from([tok_line(5)]);
        put_token_at(&d.view_token(), TOKEN, f.wall(), 1);
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::Failed);
        assert!(s.error.unwrap().contains("within 600 s"));
        assert!(f.page.borrow().press_calls.is_empty());
        assert_eq!(closed_reason(&f.chan.borrow().sent).as_deref(), Some("run_ended"));
    }

    // ---- section 9: R1 no false "Signed in", R2 notes about tabs ----

    fn manual_fake(name: &str) -> (Dirs, Fake) {
        let d = scratch(name);
        std::fs::write(d.root.join("vpn.toml"), MANUAL_CFG).unwrap();
        let f = Fake::new();
        f.page.borrow_mut().probe_dir = Some(d.clone());
        (d, f)
    }

    /// R1: a portal page with no password field for 2 s and then a password page is not "signed in": the tap text comes only after the
    /// page has stayed on the portal, with no password, for `MANUAL_SETTLE` s.
    #[test]
    fn manual_mode_says_signed_in_only_after_the_portal_has_stayed_three_seconds() {
        let (d, mut f) = manual_fake("manual-settle");
        {
            let mut p = f.page.borrow_mut();
            p.password_at = Some(2); // the portal shows for 2 s, then asks for a password until 20
            p.password_until = Some(20);
        }
        f.client = Some(("f5vpn.exe".into(), 120));
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 0);
        let at = f.page.borrow().tap_text_at.clone();
        let first = at.iter().min().copied().expect("the tap text was shown");
        assert!(first >= 20 + MANUAL_SETTLE, "the tap text came at second {first}, before the portal had stayed {MANUAL_SETTLE} s: {at:?}");
    }

    /// R1: the page moves to a sign-in site after the tap text: back to waiting (the 600 s clock is gone; the 300 s wait for the page runs).
    #[test]
    fn manual_mode_goes_back_to_waiting_when_the_page_moves_to_sign_in() {
        let (d, mut f) = manual_fake("manual-moves");
        {
            let p = &mut *f.page.borrow_mut();
            p.moves_to = Some((40, SIGNIN.into()));
        }
        f.client = None;
        assert_eq!(do_start(&mut f, &d).code, 0);
        assert_eq!(worker(&mut f, &d), 5);
        let s = read_state(&d).unwrap().unwrap();
        assert_eq!(s.state, State::Failed);
        let e = s.error.unwrap();
        assert!(e.contains("timed out after 300 s waiting for the VPN page"), "{e}");
        let at = f.page.borrow().tap_text_at.clone();
        assert!(!at.is_empty() && at.iter().all(|t| *t < 41), "the tap text was shown while on the portal only: {at:?}");
        assert!(texts(&d).iter().any(|t| t.contains("left the portal")), "{:?}", texts(&d));
        assert!(f.page.borrow().press_calls.is_empty());
    }

    /// R2: what the browser says about its tabs reaches the record.
    #[test]
    fn a_new_tab_closed_by_the_browser_is_in_the_record() {
        let d = scratch("tab-note");
        let mut f = Fake::new();
        f.page.borrow_mut().notes = vec!["a new tab on http://127.0.0.2:9 was closed".into()];
        assert_eq!(do_start(&mut f, &d).code, 0);
        worker(&mut f, &d);
        assert!(texts(&d).iter().any(|t| t == "a new tab on http://127.0.0.2:9 was closed"), "{:?}", texts(&d));
    }
}
