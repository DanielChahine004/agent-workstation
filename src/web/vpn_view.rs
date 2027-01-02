//! The live view of the VPN sign-in page (config `[vpn] view_cmd` with `view_host`): `/api/vpn/view`, `/input`, `/close`.
//!
//! Flow: the user's tap sends `POST /api/vpn/view` while a reconnect run is live; a fresh one-use token goes into `vpn-view-token`
//! beside the Reconnect token and the helper runs as `vpn view --token <token>` under `job _supervise`, which ends it and everything it
//! started when this server is gone (macOS keeps what left the helper's process tree; a Windows program started from WSL is told only
//! by `close` and the end of its stdin). Each opening is told to the phone. No view opens while an add-on has a script or a worker
//! that is not byte for byte one this program ships (`apps::shipped`): those run with the dashboard's rights. Its stdout lines are frames or one last
//! `{"closed": ...}` ([`Line`]); its stdin takes the user's taps, text and keys ([`Input`]). Both are stream sockets, not pipes: a pipe
//! can be reopened through `/proc/<pid>/fd` by any program of this user, and read with `tee`. The opener gets a random key that every
//! later request carries, so one viewer has the view. It ends on the helper's word, on "Close view", when nobody asks for frames,
//! when the run ends, at the time limit and when the server stops; the helper is then killed with everything it started.
//!
//! What is typed and what is shown stay in memory: no log, record, status, error text or panic message holds a part of them. The
//! record (`<state>/vpn-view.log`) says only when a view opened and closed, and why. While a request or a thread holds such bytes
//! ([`Hold`]) this user's other programs may not read the server's memory, and every freed block is wiped ([`crate::core::wipe`]).
//!
//! The view's page is `GET /vpn-view` ([`page`]), a document of its own with a policy that runs its one script and no add-on's. It
//! carries the one-use value a view is opened with, given only to a navigation, which a script in another page cannot read.
//!
//! The routes answer only over the private network ([`private_way`]), to the login `view_login` on a device in `view_devices`. This is
//! no defence against a program that runs as this user on this PC: it can write that request's headers itself (loopback TCP, the Host,
//! a login, a client address and the page header; no secret), or run the helper without this server.

use super::http::{csrf_ok, Out, Req};
use super::App;
use crate::core::config::ViewConfig;
use crate::core::testrun::{self, Outside};
use crate::core::when;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::IpAddr;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::{Duration, Instant};

pub const PATH: &str = "/api/vpn/view";
/// The view's own page.
pub const PAGE_PATH: &str = "/vpn-view";
const PAGE: &str = include_str!("../../web/vpnview.html");
const INPUT_PATH: &str = "/api/vpn/view/input";
const CLOSE_PATH: &str = "/api/vpn/view/close";
/// The largest body of an input.
pub const BODY_MAX: usize = 8192;
/// The most characters of one text.
const TEXT_MAX: usize = 512;
/// The longest line the helper may print (a frame of a 780 px wide JPEG is well under 1 MB).
const LINE_MAX: u64 = 4 << 20;
/// How long a request for a newer frame is held.
const HOLD: Duration = Duration::from_secs(2);
/// How long the helper has to end after `close` before it is killed.
const GRACE: Duration = Duration::from_secs(1);
/// How long the supervisor has to end the helper's processes after SIGTERM (it gives them 3 s itself).
const KILL_WAIT: Duration = Duration::from_secs(10);
/// How often an open view asks whether its run goes on.
const RUN_CHECK: Duration = Duration::from_secs(1);

/// Why the helper says it ended the view (its last line).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(from = "String")]
pub enum Closed {
    SignedIn,
    LeftSite,
    Timeout,
    RunEnded,
    RefusedInput,
    ClosedByUser,
    ViewerStalled,
    /// A reason this dashboard does not know; the helper's word is not quoted (it is the helper's free text).
    Unknown,
}

impl From<String> for Closed {
    fn from(word: String) -> Closed {
        match word.as_str() {
            "signed_in" => Closed::SignedIn,
            "left_site" => Closed::LeftSite,
            "timeout" => Closed::Timeout,
            "run_ended" => Closed::RunEnded,
            "refused_input" => Closed::RefusedInput,
            "closed_by_user" => Closed::ClosedByUser,
            "viewer_stalled" => Closed::ViewerStalled,
            // fallback: a newer helper's reason is still an end of the view, named as unknown
            _ => Closed::Unknown,
        }
    }
}

/// Why a view is over.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Helper(Closed),
    ByPage,
    TimeUp,
    PageGone,
    Restarting,
    /// The run could not be read, so it cannot be said to go on.
    RunUnread,
    /// The helper ended with no last line.
    HelperGone(Option<i32>),
    BadLine,
    InputLost,
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let words = match self {
            End::Helper(Closed::SignedIn) => "signed in",
            End::Helper(Closed::LeftSite) => "the window left the sign-in site",
            End::Helper(Closed::Timeout) | End::TimeUp => "the 10 minutes are over",
            End::Helper(Closed::RunEnded) => "the sign-in run ended",
            End::Helper(Closed::ViewerStalled) => "The view stopped responding and was closed",
            End::Helper(Closed::Unknown) => "the helper ended the view for a reason this dashboard does not know",
            End::RunUnread => "the sign-in run could not be read",
            End::Helper(Closed::RefusedInput) => "the helper refused what was sent",
            End::Helper(Closed::ClosedByUser) | End::ByPage => "closed on the page",
            End::PageGone => "the page went away",
            End::Restarting => "the dashboard is restarting",
            End::HelperGone(Some(c)) => return write!(f, "the helper ended the view (exit {c})"),
            End::HelperGone(None) => "the helper was stopped",
            End::BadLine => "the helper sent a line that is not a frame",
            End::InputLost => "the helper stopped taking input",
        };
        f.write_str(words)
    }
}

/// One picture of the sign-in page and the size taps are given in.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    frame: String,
    w: u32,
    h: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClosedLine {
    closed: Closed,
}

/// A line of the helper's stdout. A parse error is never shown: it could quote the line.
#[derive(Deserialize)]
#[serde(untagged)]
enum Line {
    Frame(Frame),
    Closed(ClosedLine),
}

/// Text the user typed. No `Debug` or `Display`: it goes to the helper's stdin only.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct Typed(String);

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum Key {
    Enter,
    Tab,
    Backspace,
}

/// What the page may send, and the line the helper gets.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Input {
    Tap([u32; 2]),
    Text(Typed),
    Key(Key),
}

/// The line that asks the helper to end the view.
const CLOSE_LINE: &[u8] = b"{\"close\":true}\n";

struct Shared {
    seq: u64,
    frame: Option<Frame>,
    end: Option<End>,
    /// When the page last asked for a frame, and how many such requests are held now.
    asked: Instant,
    asking: usize,
}

/// Wait up to `limit`; the exit code (none for a signal) once the child has ended, else none.
fn wait_for(child: &mut Child, limit: Duration) -> Option<Option<i32>> {
    let t0 = Instant::now();
    while t0.elapsed() < limit {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code()),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                eprintln!("job serve: vpn view: cannot wait for the helper: {e}");
                break;
            }
        }
    }
    None
}

struct Proc {
    child: Child,
    reaped: Option<Option<i32>>,
    /// Released once the helper is gone.
    hold: Option<Hold>,
}

/// What an open view's run is found to be.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Run {
    Live,
    Over,
    Unread,
}

/// One view and its helper process.
struct Session {
    key: String,
    shared: Mutex<Shared>,
    changed: Condvar,
    stdin: Mutex<Option<UnixStream>>,
    proc: Mutex<Proc>,
    record: Arc<Record>,
}

struct Record(std::path::PathBuf);

impl Record {
    fn add(&self, words: &str) -> std::io::Result<()> {
        let t = when::format_in(when::now(), &when::local_zone(), "%Y-%m-%d %H:%M:%S").expect("the clock is in range");
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.0)?;
        f.write_all(format!("{t} {words}\n").as_bytes())
    }
}

/// Requests and threads that hold typed text or frames; a panic then says where, never what.
static HELD: AtomicUsize = AtomicUsize::new(0);
/// Orders the count with the flag it drives.
static FLIP: Mutex<()> = Mutex::new(());

/// Kept by whatever has typed text or a frame in memory: the session, its reader and each request of a view route. Drop it only
/// after those bytes are freed, since the last one lets this user's programs read the memory again.
pub(crate) struct Hold(());

impl Hold {
    pub(crate) fn new() -> Hold {
        let _flip = FLIP.lock().expect("dumpable lock");
        crate::core::wipe::on();
        if HELD.fetch_add(1, Ordering::SeqCst) == 0 {
            set_dumpable(false);
        }
        Hold(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let _flip = FLIP.lock().expect("dumpable lock");
        if HELD.fetch_sub(1, Ordering::SeqCst) == 1 {
            set_dumpable(true);
        }
    }
}

/// While this user's other programs may not read the server's memory and no core dump is written (Linux).
fn set_dumpable(on: bool) {
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_DUMPABLE takes an integer and changes only this process's flag
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, libc::c_ulong::from(on)) } != 0 {
        eprintln!("job serve: vpn view: cannot set the dumpable flag: {}", std::io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    // fallback: only Linux has the flag
    let _ = on;
}

/// What a panic prints while a view is open: the place, not the message.
fn withheld(location: Option<&std::panic::Location<'_>>) -> String {
    // fallback: only the wording of the panic line
    let at = location.map_or_else(|| "an unknown place".to_string(), ToString::to_string);
    format!("job serve: panic at {at} (the message is withheld while a sign-in view is open)")
}

fn guard_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if HELD.load(Ordering::SeqCst) == 0 {
                prev(info);
            } else {
                eprintln!("{}", withheld(info.location()));
            }
        }));
    });
}

impl Session {
    fn ended(&self) -> bool {
        self.shared.lock().expect("view lock").end.is_some()
    }

    /// Ends the view for `why` (the first reason stands) and returns once its processes are gone.
    fn end(&self, why: End) {
        {
            let mut s = self.shared.lock().expect("view lock");
            if s.end.is_none() {
                s.end = Some(why);
                s.frame = None;
                if let Err(e) = self.record.add(&format!("view closed ({why})")) {
                    eprintln!("job serve: vpn view: the record is not written: {e}");
                }
                self.changed.notify_all();
            }
        }
        self.reap();
    }

    /// Asks the helper to close and waits `GRACE`; then SIGTERM to its supervisor, which ends every process the helper started.
    /// One caller at a time; later ones find it done.
    fn reap(&self) -> Option<i32> {
        let mut p = self.proc.lock().expect("view process lock");
        if let Some(code) = p.reaped {
            return code;
        }
        // a writer stuck on a full socket holds the lock: then the signal below frees it
        // fallback: a held lock is a stuck writer; the signal below ends it
        if let Ok(mut stdin) = self.stdin.try_lock() {
            if let Some(mut pipe) = stdin.take() {
                // fallback: a helper that has ended takes no close; it is reaped below
                let _ = pipe.write_all(CLOSE_LINE);
            }
        }
        let pid = p.child.id() as libc::pid_t;
        let mut code = wait_for(&mut p.child, GRACE);
        if code.is_none() {
            // SAFETY: the pid of a child not yet waited for
            unsafe { libc::kill(pid, libc::SIGTERM) };
            code = wait_for(&mut p.child, KILL_WAIT);
            if code.is_none() {
                eprintln!("job serve: vpn view: the helper's processes did not end; its supervisor is killed");
                if let Err(e) = p.child.kill() {
                    eprintln!("job serve: vpn view: cannot kill the supervisor: {e}");
                }
            }
        }
        if let Err(e) = p.child.wait() {
            eprintln!("job serve: vpn view: cannot wait for the helper: {e}");
        }
        // fallback: no code is known for a helper that had to be killed
        let code = code.flatten();
        p.reaped = Some(code);
        p.hold = None;
        code
    }

    /// The helper's stdout, to its end.
    fn read(&self, out: UnixStream) {
        let mut rd = BufReader::new(out);
        loop {
            let mut line = Vec::new();
            let got = rd.by_ref().take(LINE_MAX).read_until(b'\n', &mut line);
            if self.ended() {
                return;
            }
            match got {
                Ok(0) => break,
                Ok(_) if line.last() == Some(&b'\n') => match serde_json::from_slice(&line) {
                    Ok(Line::Frame(frame)) => {
                        let mut s = self.shared.lock().expect("view lock");
                        if s.end.is_none() {
                            s.seq += 1;
                            s.frame = Some(frame);
                            self.changed.notify_all();
                        }
                    }
                    Ok(Line::Closed(c)) => return self.end(End::Helper(c.closed)),
                    // fallback: the parse error could quote the line; the end names the kind
                    Err(_) => return self.end(End::BadLine),
                },
                Ok(_) => return self.end(End::BadLine),
                Err(e) => {
                    eprintln!("job serve: vpn view: cannot read the helper: {e}");
                    break;
                }
            }
        }
        // it closed its stdout: give it a moment to exit, for its code
        let t0 = Instant::now();
        let code = loop {
            let status = self.proc.lock().expect("view process lock").child.try_wait();
            match status {
                Ok(Some(s)) => break s.code(),
                Ok(None) if t0.elapsed() < GRACE => std::thread::sleep(Duration::from_millis(10)),
                // fallback: no code is known; the reason says the helper was stopped
                _ => break None,
            }
        };
        self.end(End::HelperGone(code));
    }

    /// The time limit, the page that stopped asking, and the run that ended.
    fn watch(&self, limit: Duration, idle: Duration, run: impl Fn() -> Run) {
        let opened = Instant::now();
        let mut checked = Instant::now();
        let mut s = self.shared.lock().expect("view lock");
        let why = loop {
            if s.end.is_some() {
                return;
            }
            if opened.elapsed() >= limit {
                break End::TimeUp;
            }
            if s.asking == 0 && s.asked.elapsed() >= idle {
                break End::PageGone;
            }
            if checked.elapsed() >= RUN_CHECK {
                drop(s); // the helper takes its time: no lock is held meanwhile
                match run() {
                    Run::Live => {}
                    Run::Over => return self.end(End::Helper(Closed::RunEnded)),
                    Run::Unread => return self.end(End::RunUnread),
                }
                checked = Instant::now();
                s = self.shared.lock().expect("view lock");
                continue;
            }
            s = self.changed.wait_timeout(s, Duration::from_millis(100)).expect("view lock").0;
        };
        drop(s);
        self.end(why);
    }

    /// The view as the page sees it, held up to `HOLD` for a frame newer than `after`.
    fn frame(&self, after: u64) -> Value {
        let mut s = self.shared.lock().expect("view lock");
        s.asking += 1;
        s = self.changed.wait_timeout_while(s, HOLD, |s| s.end.is_none() && s.seq <= after).expect("view lock").0;
        s.asking -= 1;
        s.asked = Instant::now();
        let state = match (&s.end, &s.frame) {
            (Some(_), _) => "ended",
            (None, Some(_)) => "live",
            (None, None) => "connecting",
        };
        let new = s.frame.as_ref().filter(|_| s.seq > after);
        json!({"state": state, "why": s.end.map(|e| e.to_string()), "seq": s.seq, "frame": new.map(|f| &f.frame), "w": s.frame.as_ref().map(|f| f.w), "h": s.frame.as_ref().map(|f| f.h)})
    }

    fn send(&self, input: &Input) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(input).expect("an input serialises");
        line.push(b'\n');
        let mut stdin = self.stdin.lock().expect("view stdin lock");
        let pipe = stdin.as_mut().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
        pipe.write_all(&line)?;
        pipe.flush()
    }
}

/// Why no view was opened.
#[derive(Debug)]
enum Refused {
    Missing,
    AlreadyOpen,
    Stopping,
    Failed(String),
}

pub struct Views {
    cfg: ViewConfig,
    record: Arc<Record>,
    current: Mutex<Option<Arc<Session>>>,
    /// The value of the page loaded last, until it opens a view.
    page: Mutex<Option<String>>,
    stopping: AtomicBool,
}

fn secret() -> Result<String, String> {
    let mut b = [0u8; 32];
    crate::core::random::fill(&mut b).map_err(|e| format!("no random bytes: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

impl Views {
    pub fn new(cfg: ViewConfig, state_dir: &std::path::Path) -> Views {
        guard_panics();
        Views { cfg, record: Arc::new(Record(state_dir.join("vpn-view.log"))), current: Mutex::default(), page: Mutex::default(), stopping: AtomicBool::new(false) }
    }

    /// The helper's path when no file is there.
    pub fn missing(&self) -> Option<String> {
        (!self.cfg.cmd.is_file()).then(|| self.cfg.cmd.display().to_string())
    }

    /// Write a new token, start the helper, and give the opener the view's key; `run` says whether the run goes on.
    fn open(&self, run: impl Fn() -> Run + Send + 'static) -> Result<String, Refused> {
        let mut current = self.current.lock().expect("views lock");
        if self.stopping.load(Ordering::SeqCst) {
            return Err(Refused::Stopping);
        }
        if let Some(old) = current.as_ref() {
            if !old.ended() {
                return Err(Refused::AlreadyOpen);
            }
            old.reap();
        }
        if !testrun::allowed(Outside::Vpn) {
            return Err(Refused::Failed("a test run may not run the helper".into()));
        }
        if self.missing().is_some() {
            return Err(Refused::Missing);
        }
        // the supervisor: it ends the helper and all it started when this server is gone, however it went
        let job = crate::core::exe::to_run().map_err(|e| Refused::Failed(format!("cannot name this program: {e}")))?;
        let token = secret().map_err(Refused::Failed)?;
        let key = secret().map_err(Refused::Failed)?;
        super::vpn_reconnect::write_token(&self.cfg.token_file, &token).map_err(Refused::Failed)?;
        let socket = || UnixStream::pair().map_err(|e| Refused::Failed(format!("cannot make a socket for the helper: {e}")));
        let ((stdin, their_in), (stdout, their_out)) = (socket()?, socket()?);
        self.record.add("view opened").map_err(|e| Refused::Failed(format!("the record cannot be written: {e}")))?;
        let (hold, reading) = (Hold::new(), Hold::new());
        let helper = crate::core::testrun::program(&self.cfg.cmd).map_err(Refused::Failed)?;
        // stderr is dropped: the helper could repeat there what it was sent
        let spawned = Command::new(job).args(["_supervise", "--watch", &std::process::id().to_string(), "--stdin-first", "--"]).arg(helper).args(["vpn", "view", "--token", &token]).stdin(Stdio::from(OwnedFd::from(their_in))).stdout(Stdio::from(OwnedFd::from(their_out))).stderr(Stdio::null()).process_group(0).spawn();
        let child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let why = format!("the helper did not start: {e}");
                if let Err(e) = self.record.add("view closed (the helper did not start)") {
                    eprintln!("job serve: vpn view: the record is not written: {e}");
                }
                return Err(Refused::Failed(why));
            }
        };
        let session = Arc::new(Session {
            key: key.clone(),
            shared: Mutex::new(Shared { seq: 0, frame: None, end: None, asked: Instant::now(), asking: 0 }),
            changed: Condvar::new(),
            stdin: Mutex::new(Some(stdin)),
            proc: Mutex::new(Proc { child, reaped: None, hold: Some(hold) }),
            record: Arc::clone(&self.record),
        });
        *current = Some(Arc::clone(&session));
        let (limit, idle) = (self.cfg.limit, self.cfg.idle);
        let (a, b) = (Arc::clone(&session), Arc::clone(&session));
        let started = std::thread::Builder::new()
            .name("vpn-view-read".into())
            .spawn(move || {
                // fallback: not a discarded result: a guard, dropped last, after the reader's buffers
                let _reading = reading;
                a.read(stdout)
            })
            .and_then(|_| std::thread::Builder::new().name("vpn-view-watch".into()).spawn(move || b.watch(limit, idle, run)));
        if let Err(e) = started {
            session.end(End::HelperGone(None));
            return Err(Refused::Failed(format!("cannot start a thread: {e}")));
        }
        Ok(key)
    }

    /// End the view just opened because of `why`.
    fn abandon(&self, key: &str) {
        if let Some(s) = self.find(Some(key)) {
            s.end(End::ByPage);
        }
    }

    /// The view whose key this is.
    fn find(&self, key: Option<&str>) -> Option<Arc<Session>> {
        let current = self.current.lock().expect("views lock");
        current.as_ref().filter(|s| key == Some(s.key.as_str())).cloned()
    }

    /// The server stops: end the view, wait until its processes are gone, open no other.
    pub fn shut(&self) {
        let current = {
            let current = self.current.lock().expect("views lock");
            self.stopping.store(true, Ordering::SeqCst);
            current.clone()
        };
        if let Some(s) = current {
            s.end(End::Restarting);
        }
    }
}

/// The address of the client, as `tailscale serve` names it: it sets `X-Forwarded-For` to the one address, replacing what was sent.
fn client_addr(req: &Req) -> Option<IpAddr> {
    // fallback: no header, a list or a word that is no address names no client, which is refused
    req.header("X-Forwarded-For")?.trim().parse::<IpAddr>().ok().map(|a| a.to_canonical())
}

/// Did this request come over the private network to `host`, from the user `login`? `tailscale serve` (tailnet only) passes it on from this PC with the
/// Host the browser asked for and names the tailnet user; it removes such headers a client sends. A public (Funnel) request names no
/// user and says it is one; the connector and every other program on this PC ask under a local name.
pub fn private_way(req: &Req, host: &str, login: &str) -> bool {
    let loopback = req.peer.is_some_and(|p| p.addr.to_canonical().is_loopback());
    loopback
        && req.header("Host").is_some_and(|h| h.eq_ignore_ascii_case(host))
        && req.header("Tailscale-User-Login") == Some(login)
        && req.header("Tailscale-Funnel-Request").is_none()
}

fn answer(code: u16, v: Value) -> Out {
    Out::json(code, &v).header("Cache-Control", "no-store")
}

fn refused(code: u16, why: &str) -> Out {
    answer(code, json!({"error": why}))
}

/// The view set-up of this server and the device that asks, when the request came the right way from a listed device; else the
/// code and the words of the refusal.
fn gate<'a>(app: &'a Arc<App>, req: &Req) -> Result<(&'a Views, IpAddr), (u16, String)> {
    if crate::core::state::is_shadow() {
        return Err((409, "shadow mode: use the live dashboard".into()));
    }
    let Some(views) = app.vpn.as_ref().and_then(|v| v.views()) else { return Err((404, "not set up: [vpn] view_cmd is not set".into())) };
    if !private_way(req, &views.cfg.host, &views.cfg.login) {
        return Err((403, "The sign-in page opens only at the dashboard's private network address.".into()));
    }
    let device = client_addr(req);
    // fallback: only the wording of the refusal
    let this = device.map_or_else(|| "not named".to_string(), |a| a.to_string());
    if views.cfg.devices.is_empty() {
        return Err((409, format!("To use the sign-in view, set [vpn] view_devices in config.toml to the private-network address of each device that may view (this one is {this}).")));
    }
    match device.filter(|a| views.cfg.devices.contains(a)) {
        Some(a) => Ok((views, a)),
        None => Err((403, format!("This device (address {this}) may not view the sign-in page: it is not in [vpn] view_devices."))),
    }
}

/// Whether the browser says this request loads a page of its own, asked by this site or by the user: not a script's fetch, a frame
/// or another site. A script cannot set these headers.
fn navigated(req: &Req) -> bool {
    req.header("Sec-Fetch-Dest") == Some("document") && req.header("Sec-Fetch-Mode") == Some("navigate") && matches!(req.header("Sec-Fetch-Site"), Some("same-origin" | "none"))
}

fn escaped(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// `GET /vpn-view`: the view's page, with a new one-use value for a navigation; a refusal is the same page saying why.
pub(crate) fn page(app: &Arc<App>, req: &Req) -> Out {
    let (script, value) = match (secret(), secret()) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(why), _) | (_, Err(why)) => return refused(502, &why),
    };
    let (code, value, why) = match gate(app, req) {
        Ok((views, _)) if navigated(req) => {
            *views.page.lock().expect("view page lock") = Some(value.clone());
            (200, value, String::new())
        }
        Ok(_) => (200, String::new(), String::new()),
        Err((code, why)) => (code, String::new(), why),
    };
    // the two values before the words, which could hold a placeholder's name
    let html = PAGE.replace("{{SCRIPT}}", &script).replace("{{PAGE}}", &value).replace("{{WHY}}", &escaped(&why));
    let csp = format!("default-src 'none'; script-src 'nonce-{script}'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'");
    Out::new(code, html.into_bytes(), "text/html; charset=utf-8")
        .header("Cache-Control", "no-store")
        .header("Content-Security-Policy", &csp)
        // a page that opens this one, or that this one came from, holds no handle on it
        .header("Cross-Origin-Opener-Policy", "same-origin")
        .header("X-Frame-Options", "DENY")
        .header("Referrer-Policy", "no-referrer")
}

/// `GET /api/vpn/view?after=N` with the view's key. The router has checked the Host; the page's header is asked here too.
pub(crate) fn get(app: &Arc<App>, req: &Req) -> Out {
    if !csrf_ok(req.header("Host"), req.header("Origin"), req.header("X-Requested-By")) {
        return refused(403, "forbidden");
    }
    let views = match gate(app, req) {
        Ok((v, _)) => v,
        Err((code, why)) => return refused(code, &why),
    };
    let Some(session) = views.find(req.header("X-View-Key")) else { return refused(404, "no such view") };
    // fallback: no or an unreadable `after` asks for the newest frame there is
    let after = req.param("after").and_then(|a| a.parse().ok()).unwrap_or(0);
    answer(200, session.frame(after))
}

/// The three POSTs, after the router's Host and same-origin checks; None for another path.
pub(crate) fn post(app: &Arc<App>, req: &Req, path: &str) -> Option<Out> {
    if ![PATH, INPUT_PATH, CLOSE_PATH].contains(&path) {
        return None;
    }
    Some(match gate(app, req) {
        Ok((views, device)) if path == PATH => open(app, req, views, device),
        Ok((views, _)) => match views.find(req.header("X-View-Key")) {
            None => refused(404, "no such view"),
            Some(s) if path == CLOSE_PATH => {
                s.end(End::ByPage);
                answer(200, json!({"ok": true}))
            }
            Some(s) => input(app, req, &s),
        },
        Err((code, why)) => refused(code, &why),
    })
}

fn open(app: &Arc<App>, req: &Req, views: &Views, device: IpAddr) -> Out {
    let value = req.header("X-View-Page").filter(|v| !v.is_empty());
    if value.is_none() || views.page.lock().expect("view page lock").as_deref() != value {
        return refused(403, "Open the view from its own page: tap \"Show the sign-in page\" on the dashboard.");
    }
    let unfit: Vec<String> = app.apps.unfit_for_view().iter().map(ToString::to_string).collect();
    if !unfit.is_empty() {
        return refused(409, &format!("Remove or turn off {} to use the sign-in view", unfit.join(", ")));
    }
    let Some(vpn) = app.vpn.as_ref() else { return refused(404, "not set up: [vpn] view_cmd is not set") };
    let run = match vpn.reconnect_status_now(when::now()) {
        Some(Ok(st)) if st.state.is_live() => st.run,
        Some(Err(e)) => return refused(502, &e.to_string()),
        Some(Ok(_)) | None => return refused(409, "no VPN sign-in run is going: tap Reconnect first"),
    };
    if let Err(why) = app.apps.can_alert(app.ctx.state.dir(), when::now()) {
        return refused(409, &format!("No view opens, as the phone cannot be sent an alert of it: {why}."));
    }
    let shared = Arc::clone(app);
    let check = move || match shared.vpn.as_ref().and_then(|v| v.reconnect_status_now(when::now())) {
        Some(Ok(st)) if st.state.is_live() && st.run == run => Run::Live,
        Some(Ok(_)) | None => Run::Over,
        Some(Err(e)) => {
            eprintln!("job serve: vpn view: the run is not read: {e}");
            Run::Unread
        }
    };
    match views.open(check) {
        Ok(key) => match vpn.viewed(device, when::now()) {
            Ok(()) => {
                views.page.lock().expect("view page lock").take(); // good once
                app.wake(); // the phone is told at once
                answer(200, json!({"key": key}))
            }
            Err(why) => {
                views.abandon(&key);
                refused(502, &format!("the phone cannot be told of the view, so none is opened: {why}"))
            }
        },
        Err(Refused::AlreadyOpen) => refused(409, "a view is already open; it closes within a minute once nobody watches it"),
        Err(Refused::Stopping) => refused(409, "the dashboard is restarting"),
        Err(Refused::Missing) => refused(502, "the view helper is not found"),
        Err(Refused::Failed(why)) => {
            eprintln!("job serve: vpn view: {why}");
            refused(502, &why)
        }
    }
}

/// One tap, text or key. Nothing of the body is in any answer.
fn input(app: &Arc<App>, req: &Req, s: &Session) -> Out {
    const WHAT: &str = "not a tap, text or key";
    // fallback: the parse error could quote the typed text; the fixed answer names the kind
    let Ok(input) = serde_json::from_slice::<Input>(&req.body) else { return refused(400, WHAT) };
    if s.ended() {
        return refused(409, "the view has ended");
    }
    match &input {
        Input::Text(t) if t.0.is_empty() || t.0.chars().count() > TEXT_MAX => return refused(400, "a text is 1 to 512 characters"),
        Input::Tap([x, y]) => {
            let shared = s.shared.lock().expect("view lock");
            if !shared.frame.as_ref().is_some_and(|f| *x <= f.w && *y <= f.h) {
                return refused(400, "the tap is outside the picture");
            }
        }
        Input::Text(_) | Input::Key(_) => {}
    }
    app.wake();
    match s.send(&input) {
        Ok(()) => answer(200, json!({"ok": true})),
        // fallback: a failed write ends the view, named
        Err(_) => {
            s.end(End::InputLost);
            refused(409, "the view has ended")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::http::Peer;

    #[test]
    fn a_panic_while_a_view_is_open_says_only_where() {
        let line = withheld(Some(std::panic::Location::caller()));
        assert!(line.contains("vpn_view.rs") && line.contains("withheld"), "{line}");
    }

    #[test]
    fn a_peer_that_is_not_this_pc_is_not_the_private_way() {
        let req = |addr: &str| Req {
            method: "GET".into(),
            target: PATH.into(),
            headers: vec![("Host".into(), "pc.example.ts.net:8443".into()), ("Tailscale-User-Login".into(), "someone@example.org".into())],
            body: vec![],
            content_length: None,
            peer: Some(Peer { addr: addr.parse().unwrap(), server_port: 1 }),
        };
        let ok = |a: &str| private_way(&req(a), "pc.example.ts.net:8443", "someone@example.org");
        assert!(ok("127.0.0.1") && ok("::1"));
        assert!(!ok("192.0.2.7") && !ok("100.64.0.7"));
        assert!(!private_way(&Req { peer: None, ..req("127.0.0.1") }, "pc.example.ts.net:8443", "someone@example.org"));
        assert!(!private_way(&req("127.0.0.1"), "pc.example.ts.net:8443", "Someone@example.org"));
    }
}
