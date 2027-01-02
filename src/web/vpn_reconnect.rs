//! Reconnect the VPN by asking the Windows helper (config `[vpn] reconnect_cmd`): `GET` and `POST /api/vpn/reconnect`.
//!
//! Flow: the user's tap sends `POST`; a fresh token goes into `reconnect_token_file` and the helper is run as `vpn start --token
//! <token>` (it opens the sign-in page; the user approves on the phone). `GET` runs `vpn status`: one process at a time, its answer
//! kept 2 s. Both commands print one JSON line ([`RunStatus`]); anything else is a [`Failure`] that names the cause. Nothing here
//! starts a run without a `POST`. The token is a check for honest clients only, and is in no log and no error text.

use super::http::Out;
use super::App;
use crate::core::config::ReconnectConfig;
use crate::core::testrun::{self, Outside};
use crate::core::when;
use crate::run::proc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const START_LIMIT: Duration = Duration::from_secs(5);
const STATUS_LIMIT: Duration = Duration::from_secs(3);
/// A `status` answer, good or not, is given again this long.
const CACHE: Duration = Duration::from_secs(2);
/// Characters of the helper's own output quoted in an error.
const QUOTE: usize = 200;

/// Where a run stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Idle,
    Running,
    /// The VPN client's link was handed to Windows. Not "connected": only the dashboard's own check (`web::vpn`) says that.
    HandedOver,
    Failed,
    SignInNeeded,
    PasswordNeeded,
    WaitingForApproval,
    ConnectedClientStarted,
    /// The run is over: Chrome asked before opening the client, so nothing was opened. `error` says so.
    ChromeAsked,
}

impl RunState {
    /// A run that goes on: its page is asked again, and its sign-in page may be viewed.
    pub fn is_live(self) -> bool {
        matches!(self, RunState::Running | RunState::PasswordNeeded | RunState::WaitingForApproval)
    }
}

/// The part of a run that is going on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Open,
    Okta,
    Tunnel,
    Start,
    Client,
    Check,
}

/// The helper's line. Every field must be present (null where the type allows it). Times are unix seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunStatus {
    pub state: RunState,
    #[serde(deserialize_with = "Option::deserialize")]
    pub step: Option<Step>,
    pub since: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub handed_over_at: Option<f64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ends_at: Option<f64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub error: Option<String>,
    /// What the user is to do, in the helper's words.
    #[serde(rename = "do", deserialize_with = "Option::deserialize")]
    pub todo: Option<String>,
    /// The number of the run; it grows with each one.
    pub run: u64,
}

/// The two commands of the helper.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Verb {
    Start,
    Status,
}

impl Verb {
    fn word(self) -> &'static str {
        match self {
            Verb::Start => "start",
            Verb::Status => "status",
        }
    }
}

/// Why the helper gave no usable answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// It could not be run, or was still running at the time limit.
    NotRun(String),
    /// No file at `reconnect_cmd`.
    Missing(String),
    /// `vpn start` exit 3: the helper did not accept the start; its state is as before.
    Refused(String),
    Exit { verb: &'static str, code: Option<i32>, why: String },
    BadAnswer { verb: &'static str, why: String },
    /// The token file could not be written.
    Token(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::NotRun(why) => write!(f, "the VPN helper did not run: {why}"),
            Failure::Missing(path) => write!(f, "Reconnect helper not found: {path}"),
            Failure::Refused(why) => write!(f, "The helper refused the start: {why}"),
            Failure::Exit { verb, code: Some(c), why } => write!(f, "vpn {verb} failed (exit {c}): {why}"),
            Failure::Exit { verb, code: None, why } => write!(f, "vpn {verb} was stopped by a signal: {why}"),
            Failure::BadAnswer { verb, why } => write!(f, "vpn {verb} gave a bad answer: {why}"),
            Failure::Token(why) => write!(f, "the start token was not written: {why}"),
        }
    }
}

/// The one-use secret of a start. No `Debug` or `Display`: it goes to the file and to the command line only.
struct Token(String);

impl Token {
    fn new() -> Result<Token, Failure> {
        let mut b = [0u8; 32];
        crate::core::random::fill(&mut b).map_err(|e| Failure::Token(format!("no random bytes: {e}")))?;
        Ok(Token(b.iter().map(|x| format!("{x:02x}")).collect()))
    }

    fn write(&self, file: &std::path::Path) -> Result<(), Failure> {
        write_token(file, &self.0).map_err(Failure::Token)
    }
}

/// A one-use token into a new file that only the owner may read (where the file system keeps modes).
pub(super) fn write_token(file: &std::path::Path, token: &str) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{}: {e}", file.display());
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(fail(e)),
        _ => {}
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file).map_err(fail)?;
    f.write_all(token.as_bytes()).map_err(fail)
}

/// The helper's answer: exactly one line of the agreed JSON.
fn parse(out: &str) -> Result<RunStatus, String> {
    let text = out.trim();
    let n = text.lines().count();
    if n == 0 {
        return Err("it printed nothing".into());
    }
    let quoted: String = text.chars().take(QUOTE).collect();
    if n > 1 {
        return Err(format!("it printed {n} lines, not one: {quoted:?}"));
    }
    serde_json::from_str(text).map_err(|e| format!("not the expected JSON ({e}): {quoted:?}"))
}

/// What an exit code and the printed line mean for `verb`: 0 is the line; `start` exits 3 when the helper refuses it.
fn judge(verb: Verb, code: Option<i32>, stdout: &str, stderr: &str) -> Result<RunStatus, Failure> {
    let name = verb.word();
    let parsed = parse(stdout);
    if code == Some(0) {
        return parsed.map_err(|why| Failure::BadAnswer { verb: name, why });
    }
    // the helper's own words when it gave them, else the last line it wrote
    // fallback: a line that is not the JSON has no error of its own; the output is quoted instead
    let said = parsed.ok().and_then(|s| s.error);
    let last = stderr.trim().lines().last().or_else(|| stdout.trim().lines().last());
    // fallback: only the wording of the error
    let why = said.unwrap_or_else(|| last.map_or_else(|| "it gave no reason".into(), |l| l.chars().take(QUOTE).collect()));
    Err(match (verb, code) {
        (Verb::Start, Some(3)) => Failure::Refused(why),
        _ => Failure::Exit { verb: name, code, why },
    })
}

type Answer = Result<RunStatus, Failure>;

pub struct Reconnect {
    cfg: ReconnectConfig,
    /// The last `status` answer; the lock is held while `status` runs, so one process runs at a time.
    cache: Mutex<Option<(Instant, Answer)>>,
    /// One start at a time: a second one must not replace the token the first is being checked against.
    starting: Mutex<()>,
    /// The missing helper was logged.
    told_missing: AtomicBool,
}

impl Reconnect {
    pub fn new(cfg: ReconnectConfig) -> Reconnect {
        Reconnect { cfg, cache: Mutex::default(), starting: Mutex::default(), told_missing: AtomicBool::new(false) }
    }

    /// The helper's path when no file is there, looked at now; logged the first time in this server's life.
    pub fn missing(&self) -> Option<String> {
        if self.cfg.cmd.is_file() {
            return None;
        }
        let path = self.cfg.cmd.display().to_string();
        if !self.told_missing.swap(true, Ordering::Relaxed) {
            eprintln!("job serve: vpn reconnect: {}", Failure::Missing(path.clone()));
        }
        Some(path)
    }

    fn call(&self, verb: Verb, token: Option<&Token>) -> Answer {
        if !testrun::allowed(Outside::Vpn) {
            return Err(Failure::NotRun("a test run may not run the helper".into()));
        }
        if let Some(path) = self.missing() {
            return Err(Failure::Missing(path));
        }
        let mut cmd = Command::new(crate::core::testrun::program(&self.cfg.cmd).map_err(Failure::NotRun)?);
        cmd.args(["vpn", verb.word()]);
        if let Some(t) = token {
            cmd.args(["--token", &t.0]);
        }
        let limit = match verb {
            Verb::Start => START_LIMIT,
            Verb::Status => STATUS_LIMIT,
        };
        let o = proc::run(&mut cmd, Some(limit)).map_err(|e| Failure::NotRun(format!("vpn {}: {e}", verb.word())))?;
        // a helper may echo its arguments: the token leaves no further than this
        // fallback: a status call has no token to remove
        let clean = |s: &str| token.map_or_else(|| s.to_string(), |t| s.replace(&t.0, "<token>"));
        judge(verb, o.code, &clean(&o.stdout), &clean(&o.stderr))
    }

    /// Run `vpn start` with a new token.
    pub fn start(&self) -> Answer {
        let _one = self.starting.lock().expect("vpn start lock");
        if let Some(path) = self.missing() {
            return Err(Failure::Missing(path));
        }
        let token = Token::new()?;
        token.write(&self.cfg.token_file)?;
        let answer = self.call(Verb::Start, Some(&token));
        *self.cache.lock().expect("vpn status lock") = None; // what was read before the start is old
        answer
    }

    /// `vpn status`, or its answer of the last 2 s; the flag is true when the helper was run for this call.
    pub fn status(&self) -> (Answer, bool) {
        let mut cache = self.cache.lock().expect("vpn status lock");
        if let Some((_, a)) = cache.as_ref().filter(|(at, _)| at.elapsed() < CACHE) {
            return (a.clone(), false);
        }
        let answer = self.call(Verb::Status, None);
        *cache = Some((Instant::now(), answer.clone()));
        (answer, true)
    }

    /// `vpn status` run now, whatever was read before.
    pub fn status_now(&self) -> Answer {
        let mut cache = self.cache.lock().expect("vpn status lock");
        let answer = self.call(Verb::Status, None);
        *cache = Some((Instant::now(), answer.clone()));
        answer
    }
}

/// The routes' answer: the helper's line, 404 when `reconnect_cmd` is not set, 409 for a refused start, 502 with the cause when the
/// helper gave no line.
fn reply(answer: Option<Answer>) -> Out {
    match answer {
        None => Out::json(404, &json!({"error": "not set up: [vpn] reconnect_cmd is not set"})),
        Some(Ok(s)) => Out::json(200, &serde_json::to_value(s).expect("a status serialises")),
        // logged once, where it is found
        Some(Err(e @ Failure::Missing(_))) => Out::json(502, &json!({"error": e.to_string()})),
        Some(Err(e @ Failure::Refused(_))) => {
            eprintln!("job serve: vpn reconnect: {e}");
            Out::json(409, &json!({"error": e.to_string(), "refused": true}))
        }
        Some(Err(e)) => {
            eprintln!("job serve: vpn reconnect: {e}");
            Out::json(502, &json!({"error": e.to_string()}))
        }
    }
}

pub(crate) fn get(app: &Arc<App>) -> Out {
    if crate::core::state::is_shadow() {
        return Out::json(409, &json!({"error": "shadow mode: use the live dashboard"}));
    }
    reply(app.vpn.as_ref().and_then(|v| v.reconnect_status(when::now())))
}

/// Behind the router's Host and same-origin checks; no voice action (route list).
pub(crate) fn post(app: &Arc<App>) -> Out {
    let out = reply(app.vpn.as_ref().and_then(|v| v.reconnect_start(when::now())));
    app.wake(); // the page's next status shows the run
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_read_only_with_every_field() {
        let whole = r#"{"state":"sign_in_needed","step":null,"since":5,"handed_over_at":null,"ends_at":null,"error":null,"do":"x","run":2}"#;
        let got = parse(whole).unwrap();
        assert_eq!((got.state, got.step, got.todo.as_deref(), got.run), (RunState::SignInNeeded, None, Some("x"), 2));
        for field in ["state", "step", "since", "handed_over_at", "ends_at", "error", "do", "run"] {
            let mut v: serde_json::Value = serde_json::from_str(whole).unwrap();
            v.as_object_mut().unwrap().remove(field);
            assert!(parse(&v.to_string()).unwrap_err().contains(field), "{field}");
        }
    }
}
