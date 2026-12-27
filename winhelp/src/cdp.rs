//! Chrome DevTools over a pipe (`--remote-debugging-pipe`): JSON messages, each ended by a NUL byte, written to Chrome's fd 3 and read from
//! its fd 4. This module knows nothing of Windows: it works on any `Read` and `Write`, so a fake Chrome tests it on Linux. `CdpBrowser`
//! is the `vpn::Browser` the worker drives. It reads no field's value, types only what the live view hands it (`vpn view`), looks for a
//! visible password field, looks for a visible button by its text, clicks it, and watches the navigations Chrome is asked for by name
//! of the client's scheme (Chrome itself then decides what to launch).
//!
//! The page is hostile (spec_vpn_fix1.md, spec_vpn_fix2.md). So: every script runs in an isolated world (the page's overrides of built-ins
//! cannot reach it); the main frame's origin is read from Chrome (`Page.getFrameTree`), not from the page, and checked again inside each
//! press; every error text here is fixed or made of Chrome's own codes, never a page's exception, value, title or URL; Chrome's events
//! are filtered before they are parsed, so a page that floods them cannot grow this program's memory.

use crate::json::{self, Json};
use crate::vpn::{Asked, Browser, Key, PageLook, Press, ViewFrame};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long one DevTools call may take (never longer than what is left of the run).
const CALL_WAIT: Duration = Duration::from_secs(10);
/// How long Chrome has, after `Browser.close`, to answer and end before the helper ends the process it started.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// What `close` gets at least, when the run's time is already used up.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// How long Chrome has to show its first page after it starts.
const TARGET_WAIT: Duration = Duration::from_secs(15);
/// The largest message read from Chrome; a larger one ends the run.
const MAX_MESSAGE: usize = 16 << 20;
/// Messages waiting between the reader thread and the run: a page that floods Chrome's events waits here, not in memory.
const CHANNEL_DEPTH: usize = 256;
/// Frames (and links) remembered at most.
const MAX_FRAMES: usize = 64;
/// What a Chrome error that means "the page changed under the call" ends with (a fixed text; the page's own message is never kept).
const LOST: &str = " (the page changed under the call)";
/// The live view's pictures: JPEG quality, widest picture, and the fewest time between two pictures (4 a second at most).
pub const VIEW_QUALITY: i64 = 60;
pub const VIEW_MAX_WIDTH: i64 = 780;
const VIEW_GAP: Duration = Duration::from_millis(250);

/// Whether an error from a call means the page navigated between creating the script's world and running the script in it.
pub fn is_lost(e: &str) -> bool {
    e.ends_with(LOST)
}

/// The Chrome process the worker started: ended by its own handle, never by a name.
pub trait ChromeProc: Send {
    /// Whether the process still runs.
    fn alive(&mut self) -> Result<bool, String>;
    /// Ends the process this helper started (its handle, so no other process can be hit).
    fn terminate(&mut self) -> Result<(), String>;
    fn pid(&self) -> u32;
    /// See `Browser::release_client`.
    fn release_client(&mut self, client_exe: &str, since: crate::UnixSecs) -> Result<(), String>;
}

/// Whether the message's first bytes name this method (Chrome writes `"method"` first).
fn has_method(msg: &[u8], m: &str) -> bool {
    let p = format!("\"method\":\"{m}\"");
    msg[..msg.len().min(128)].windows(p.len()).any(|w| w == p.as_bytes())
}

/// The events worth keeping, decided from the message's first bytes before it is parsed: where each frame went, a failed load (for
/// certificate errors), a frame that lives in another process, the live view's pictures, and, only when the message names the client's
/// scheme, a requested navigation.
fn wanted_event(msg: &[u8], prefixes: &[String]) -> bool {
    if ["Page.frameNavigated", "Page.frameDetached", "Network.loadingFailed", "Target.attachedToTarget", "Page.screencastFrame", "Target.targetCreated", "Target.targetInfoChanged", "Target.targetDestroyed"].iter().any(|m| has_method(msg, m)) {
        return true;
    }
    has_method(msg, "Page.frameRequestedNavigation") && prefixes.iter().any(|p| msg.windows(p.len()).any(|w| w == p.as_bytes()))
}

/// The fixed texts of an event Chrome sent that could not be read.
pub const EVENT_UNREADABLE: &str = "Chrome sent an event that could not be read; the run was stopped";

/// The origin of an address (`scheme://host[:port]`, lower case, no port that is the scheme's own), as Chrome writes a security origin.
pub fn origin_of(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return String::new() }; // fallback: an address with no scheme has no origin, which matches no allowed one
    let auth = rest.split(['/', '?', '#']).next().unwrap_or(""); // fallback: split always gives a first part
    let host = auth.rsplit_once('@').map_or(auth, |p| p.1); // fallback: no user part means the whole authority is the host
    let host = host.to_ascii_lowercase();
    let host = match (scheme, host.strip_suffix(":443"), host.strip_suffix(":80")) {
        ("https", Some(h), _) | ("http", _, Some(h)) => h.to_string(),
        _ => host,
    };
    format!("{}://{host}", scheme.to_ascii_lowercase())
}

/// A screencast picture waiting for the view.
struct Shot {
    data: String,
    dev_w: f64,
    dev_h: f64,
    /// Chrome's number for this picture; `Page.screencastFrameAck` with it asks for the next.
    ack: i64,
}

/// What Chrome's events say, kept in the order they came and in constant memory.
/// A request for the client's scheme as seen, with the frame and session it came on (to ask for the frame's origin if it is not known).
struct AskedAt {
    origin: String,
    frame: String,
    session: Option<String>,
}

pub struct Watch {
    /// `scheme:` of the client's scheme: a navigation to it is Chrome being asked to open the client.
    prefixes: Vec<String>,
    /// The main frame's committed document's origin and the main frame's id, from `Page.frameNavigated`.
    pub doc_origin: String,
    main_frame: String,
    /// The loader id of the main document: it changes with every navigation of the main frame.
    main_loader: String,
    /// The page's own session: a root frame of another session is a frame in another process, not the main frame.
    main_session: String,
    /// Child frames by id with their origin (up to `MAX_FRAMES`, the oldest going first).
    frames: VecDeque<(String, String)>,
    /// Navigations to the client's scheme that were asked for, with the origin of the document that asked.
    asked: VecDeque<AskedAt>,
    /// Sessions of frames in other processes, whose page events are not yet turned on.
    attach: Vec<String>,
    shot: Option<Shot>,
    pub cert_error: bool,
    /// Page targets (a new tab or a popup) created or changed since the last look: (target id, address), the newest of each id.
    pages: VecDeque<(String, String)>,
    /// Page targets that were destroyed since the last look.
    gone: Vec<String>,
}

impl Watch {
    pub fn new(scheme: &str) -> Watch {
        Watch { prefixes: vec![format!("{scheme}:")], doc_origin: String::new(), main_frame: String::new(), main_loader: String::new(), main_session: String::new(), frames: VecDeque::new(), asked: VecDeque::new(), attach: Vec::new(), shot: None, cert_error: false, pages: VecDeque::new(), gone: Vec::new() }
    }

    /// A frame in another process, seen when it was attached (its first document's origin).
    fn note_frame(&mut self, id: &str, origin: &str) {
        self.frames.retain(|x| x.0 != id);
        if self.frames.len() >= MAX_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back((id.to_string(), origin.to_string()));
    }

    fn is_link(&self, url: &str) -> bool {
        self.prefixes.iter().any(|p| url.starts_with(p.as_str()))
    }

    fn frame_origin(&self, id: &str) -> String {
        if id == self.main_frame {
            return self.doc_origin.clone();
        }
        self.frames.iter().find(|f| f.0 == id).map(|f| f.1.clone()).unwrap_or_default() // fallback: a frame whose document was never seen has an unknown origin, shown as empty
    }

    /// Takes one event, in arrival order.
    pub fn event(&mut self, e: &Json) {
        let Some(method) = e.get("method").and_then(Json::as_str) else { return };
        let p = e.get("params");
        let session = e.get("sessionId").and_then(Json::as_str).map(str::to_string);
        let text = |o: Option<&Json>, k: &str| o.and_then(|x| x.get(k)).and_then(Json::as_str).map(str::to_string);
        match method {
            "Page.frameNavigated" => {
                let f = p.and_then(|p| p.get("frame"));
                let (Some(id), Some(origin)) = (text(f, "id"), text(f, "securityOrigin")) else { return };
                let root = f.is_some_and(|f| f.get("parentId").is_none());
                let own_session = session.as_deref().is_none_or(|s| self.main_session.is_empty() || s == self.main_session);
                if root && own_session {
                    // a new main document: the frames of the old one went with it
                    self.frames.clear();
                    self.main_frame = id;
                    self.doc_origin = origin;
                    self.main_loader = text(f, "loaderId").unwrap_or_default(); // fallback: a frame with no loader id has none to compare, shown as empty
                    // the last picture is of the old document: it is not sent for the new one
                    self.shot = None;
                } else {
                    self.frames.retain(|x| x.0 != id);
                    if self.frames.len() >= MAX_FRAMES {
                        self.frames.pop_front();
                    }
                    self.frames.push_back((id, origin));
                }
            }
            "Page.frameDetached" => {
                if let Some(id) = text(p, "frameId") {
                    self.frames.retain(|x| x.0 != id);
                }
            }
            "Page.frameRequestedNavigation" => {
                if let (Some(frame), Some(url)) = (text(p, "frameId"), text(p, "url")) {
                    if self.is_link(&url) {
                        if self.asked.len() >= MAX_FRAMES {
                            self.asked.pop_front();
                        }
                        self.asked.push_back(AskedAt { origin: self.frame_origin(&frame), frame, session: session.clone() });
                    }
                }
            }
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let ti = p.and_then(|p| p.get("targetInfo"));
                if let (Some(id), Some("page")) = (text(ti, "targetId"), text(ti, "type").as_deref()) {
                    self.pages.retain(|x| x.0 != id);
                    if self.pages.len() >= MAX_FRAMES {
                        self.pages.pop_front();
                    }
                    self.pages.push_back((id, text(ti, "url").unwrap_or_default())); // fallback: a target with no address yet is shown as empty, and looked at again when it changes
                }
            }
            "Target.targetDestroyed" => {
                if let Some(id) = text(p, "targetId") {
                    if self.gone.len() < MAX_FRAMES {
                        self.gone.push(id);
                    }
                }
            }
            "Target.attachedToTarget" => {
                let ti = p.and_then(|p| p.get("targetInfo"));
                if let (Some(s), Some("iframe")) = (text(p, "sessionId"), text(ti, "type").as_deref()) {
                    if self.attach.len() < MAX_FRAMES {
                        self.attach.push(s);
                    }
                    // the frame's id is its target's id; its first document has committed already (Chrome sends no `frameNavigated` for it
                    // here), so its origin is that of the address it was attached with: a request for the client from it names that origin
                    if let (Some(id), Some(url)) = (text(ti, "targetId"), text(ti, "url")) {
                        let o = origin_of(&url);
                        if !o.is_empty() {
                            self.note_frame(&id, &o);
                        }
                    }
                }
            }
            "Page.screencastFrame" if session.as_deref().is_none_or(|s| s == self.main_session) => {
                let m = p.and_then(|p| p.get("metadata"));
                let (Some(data), Some(ack)) = (text(p, "data"), p.and_then(|p| p.get("sessionId")).and_then(Json::as_i64)) else { return };
                let dev = |k: &str| m.and_then(|m| m.get(k)).and_then(Json::as_f64).filter(|v| *v >= 1.0);
                if let (Some(dev_w), Some(dev_h)) = (dev("deviceWidth"), dev("deviceHeight")) {
                    self.shot = Some(Shot { data, dev_w, dev_h, ack });
                }
            }
            "Network.loadingFailed" if text(p, "errorText").is_some_and(|t| t.contains("ERR_CERT")) => self.cert_error = true,
            _ => {}
        }
    }
}

pub struct Cdp {
    out: Box<dyn Write + Send>,
    rx: Receiver<Result<Json, String>>,
    next: i64,
    pub watch: Watch,
}

impl Cdp {
    /// `input` is Chrome's output (its fd 4), `output` goes to Chrome's input (fd 3). A thread reads `input` until it ends. `scheme` is the
    /// client's: only events that name it are kept besides the ones about frames, certificates and the live view.
    pub fn new(mut input: impl Read + Send + 'static, output: impl Write + Send + 'static, scheme: &str) -> Cdp {
        let (tx, rx) = sync_channel(CHANNEL_DEPTH);
        let want: Vec<String> = vec![format!("{scheme}:")];
        std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 65536];
            loop {
                let n = match input.read(&mut chunk) {
                    Ok(0) => {
                        // fallback: the receiver may be gone at the end; nothing is lost then
                        let _ = tx.send(Err("Chrome closed the pipe".to_string()));
                        return;
                    }
                    Ok(n) => n,
                    // fallback: the read error's own text is not kept (it is an OS message); the run is told the pipe failed
                    Err(_) => {
                        // fallback: the receiver may be gone at the end; the error is sent when it is not
                        let _ = tx.send(Err("Chrome's pipe could not be read".to_string()));
                        return;
                    }
                };
                buf.extend_from_slice(&chunk[..n]);
                while let Some(i) = buf.iter().position(|&b| b == 0) {
                    let msg: Vec<u8> = buf.drain(..=i).collect();
                    let msg = &msg[..msg.len() - 1];
                    let response = msg.starts_with(b"{\"id\":");
                    if !response && !wanted_event(msg, &want) {
                        continue; // an event nobody reads: dropped unparsed
                    }
                    match std::str::from_utf8(msg).map_err(|_| "Chrome sent text that is not UTF-8".to_string()).and_then(json::parse_lossy) {
                        Ok(j) => {
                            // fallback: the receiver is gone once the browser is closed; the reader then ends
                            if tx.send(Ok(j)).is_err() {
                                return;
                            }
                        }
                        // an answer or a wanted event that cannot be read ends the run (a lone surrogate in a page's text is not unreadable: it was replaced)
                        Err(e) => {
                            // fallback: the receiver may be gone at the end; the error is sent when it is not
                            let _ = tx.send(Err(if response { e } else { EVENT_UNREADABLE.to_string() }));
                            return;
                        }
                    }
                }
                if buf.len() > MAX_MESSAGE {
                    // fallback: the receiver may be gone at the end; the error is sent when it is not
                    let _ = tx.send(Err("Chrome sent a message over 16 MB".to_string()));
                    return;
                }
            }
        });
        Cdp { out: Box::new(output), rx, next: 0, watch: Watch::new(scheme) }
    }

    /// An event goes into the watch at once, in the order it arrived; nothing is queued, so a flood cannot push an important one out.
    fn keep(&mut self, m: Json) {
        if m.get("method").is_some() {
            self.watch.event(&m);
        }
    }

    /// One call and its answer; messages that arrive meanwhile and are not the answer go to the watch.
    pub fn call(&mut self, method: &str, params: Json, session: Option<&str>) -> Result<Json, String> {
        self.call_within(method, params, session, CALL_WAIT)
    }

    pub fn call_within(&mut self, method: &str, params: Json, session: Option<&str>, wait: Duration) -> Result<Json, String> {
        self.next += 1;
        let id = self.next;
        let mut m = vec![("id".to_string(), Json::int(id)), ("method".to_string(), Json::str(method)), ("params".to_string(), params)];
        if let Some(s) = session {
            m.push(("sessionId".to_string(), Json::str(s)));
        }
        let mut text = Json::Obj(m).write().into_bytes();
        text.push(0);
        self.out.write_all(&text).and_then(|()| self.out.flush()).map_err(|_| format!("{method}: Chrome's pipe could not be written"))?;
        let start = Instant::now();
        loop {
            let left = wait.checked_sub(start.elapsed()).ok_or_else(|| format!("{method}: no answer from Chrome in time"))?;
            let msg = match self.rx.recv_timeout(left) {
                Ok(m) => m?,
                Err(RecvTimeoutError::Timeout) => return Err(format!("{method}: no answer from Chrome in time")),
                Err(RecvTimeoutError::Disconnected) => return Err(format!("{method}: the pipe reader ended")),
            };
            if msg.get("id").and_then(Json::as_i64) == Some(id) {
                if let Some(e) = msg.get("error") {
                    // only the error's code, a number: its message may quote the page. The message is read, not kept, to tell that the
                    // page changed under the call (code -32000, or a context that is gone): the fixed `LOST` ends the text then.
                    let code = e.get("code").and_then(Json::as_i64);
                    let gone = e.get("message").and_then(Json::as_str).is_some_and(|m| m.contains("context was destroyed") || m.contains("Cannot find context"));
                    let lost = if code == Some(-32000) || gone { LOST } else { "" };
                    return Err(match code {
                        Some(c) => format!("{method}: Chrome answered with error code {c}{lost}"),
                        None => format!("{method}: Chrome answered with an error{lost}"),
                    });
                }
                return msg.get("result").cloned().ok_or_else(|| format!("{method}: the answer has no result"));
            }
            self.keep(msg);
        }
    }

    /// Takes in every message waiting; an error means the pipe has ended.
    pub fn pump(&mut self) -> Result<(), String> {
        loop {
            match self.rx.try_recv() {
                Ok(m) => {
                    let m = m?;
                    self.keep(m);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Err("the pipe reader ended".into()),
            }
        }
    }
}

/// The JavaScript helpers every script starts with. `vis(e)`: the element takes room on the page and is not hidden (a `position:fixed`
/// element has no `offsetParent`, so that is not used). `all(sel, root, frames)`: matches in the document and in every open shadow root
/// (closed ones cannot be seen), and, when `frames` is true, in every same-origin iframe (a cross-origin one cannot be read from here).
const PRELUDE: &str = "const vis = e => { const w = e.ownerDocument.defaultView; if (!w) return false; const s = w.getComputedStyle(e); return e.getClientRects().length > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };\
 const all = (sel, root = document, frames = false) => { let out = [...root.querySelectorAll(sel)]; for (const h of root.querySelectorAll('*')) { if (h.shadowRoot) out = out.concat(all(sel, h.shadowRoot, frames)); if (frames && (h.localName === 'iframe' || h.localName === 'frame')) { let d = null; try { d = h.contentDocument; } catch (e) {} if (d) out = out.concat(all(sel, d, frames)); } } return out; };";

/// How often one look at the page is repeated when a commit landed between the script and the stream.
const PAGE_LOOK_TRIES: u32 = 5;

/// The password detector (best effort, README): `type` in any case, `autocomplete=current-password` on any input, in the document, in open
/// shadow roots and in same-origin iframes.
const PASSWORD_SCRIPT: &str = "all('input[type=\"password\" i],input[autocomplete~=\"current-password\" i]', document, true).some(vis)";

/// A script that tells whether a visible button (or link) carries exactly this text, as `find`'s result (an element or undefined).
fn find_button(text: &str) -> String {
    format!(
        "all('button,a,input[type=button],input[type=submit],[role=button]').find(e => (e.innerText||e.value||'').replace(/\\s+/g,' ').trim() === {} && vis(e))",
        Json::str(text).write()
    )
}

fn origin_is(origin: &str) -> String {
    format!("location.origin === {}", Json::str(origin).write())
}

/// Chrome's own error codes for a failed navigation are `net::ERR_NAME`; anything else is not repeated.
fn net_error(t: &str) -> Option<&str> {
    let ok = t.strip_prefix("net::ERR_").is_some_and(|r| !r.is_empty() && r.len() < 50 && r.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'));
    ok.then_some(t)
}

/// What the last picture said about its size: the page's width and height (CSS pixels) and the picture's own (pixels).
#[derive(Clone, Copy)]
struct Scale {
    dev_w: f64,
    dev_h: f64,
    w: u32,
    h: u32,
}

pub struct CdpBrowser<P: ChromeProc> {
    cdp: Cdp,
    proc: P,
    session: String,
    /// The origins the live view may drive: the portal's and the sign-in sites'. Input goes to nothing else; a new tab on any other is closed.
    allowed: Vec<String>,
    /// The first page's target, and the page the view shows now (a new tab on an allowed origin takes over; its closing gives back the first).
    home: String,
    current: String,
    /// Texts for the run's record (a new tab closed or taken over), taken by `Browser::notes`.
    notes: Vec<String>,
    /// `CLOSE_WAIT`; a test shortens it.
    pub close_wait: Duration,
    /// `CALL_WAIT`; a test shortens it.
    pub call_wait: Duration,
    /// When the run's time (`vpn::RUN_LIMIT`, from the worker's start) is used up: no call waits past it.
    pub deadline: Instant,
    /// Scripts whose page changed under them (counted, and looked at again by the caller).
    lost: u32,
    /// The live view: when the last picture went out, the least time between two, and the last picture's size.
    last_out: Option<Instant>,
    pub view_gap: Duration,
    scale: Option<Scale>,
    /// A screencast is running (pictures that arrive after it was stopped are dropped).
    casting: bool,
}

impl<P: ChromeProc> CdpBrowser<P> {
    /// Finds Chrome's first page, attaches to it, turns on its page and network events, denies downloads, and takes frames in other
    /// processes in (their navigation requests reach the watch). `left` is what is left of the run's time.
    pub fn connect(cdp: Cdp, proc: P, left: Duration, allowed: Vec<String>) -> Result<CdpBrowser<P>, String> {
        let mut b = CdpBrowser { cdp, proc, session: String::new(), allowed, home: String::new(), current: String::new(), notes: Vec::new(), close_wait: CLOSE_WAIT, call_wait: CALL_WAIT, deadline: Instant::now() + left, lost: 0, last_out: None, view_gap: VIEW_GAP, scale: None, casting: false };
        let start = Instant::now();
        let target = loop {
            let r = b.call_browser("Target.getTargets", Json::Obj(vec![]))?;
            let found = match r.get("targetInfos") {
                Some(Json::Arr(a)) => a.iter().find(|t| t.get("type").and_then(Json::as_str) == Some("page")).and_then(|t| t.get("targetId")).and_then(Json::as_str).map(str::to_string),
                _ => return Err("Target.getTargets: the answer has no targetInfos".into()),
            };
            if let Some(id) = found {
                break id;
            }
            if start.elapsed() > TARGET_WAIT {
                return Err(format!("Chrome showed no page within {} s", TARGET_WAIT.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let r = b.call_browser("Target.attachToTarget", Json::Obj(vec![("targetId".into(), Json::str(&target)), ("flatten".into(), Json::Bool(true))]))?;
        b.session = r.get("sessionId").and_then(Json::as_str).ok_or("Target.attachToTarget: the answer has no sessionId")?.to_string();
        b.cdp.watch.main_session = b.session.clone();
        b.home = target.clone();
        b.current = target;
        // new tabs and popups are seen as they appear (their targets), not only the page's frames
        b.call_browser("Target.setDiscoverTargets", Json::Obj(vec![("discover".into(), Json::Bool(true))]))?;
        // a page's download never lands in the user's Downloads folder
        b.call_browser("Browser.setDownloadBehavior", Json::Obj(vec![("behavior".into(), Json::str("deny"))]))?;
        b.call("Page.enable", Json::Obj(vec![]))?;
        b.call("Network.enable", Json::Obj(vec![]))?;
        let session = b.session.clone();
        b.auto_attach(&session)?;
        let (id, origin) = b.frame()?;
        if b.cdp.watch.main_frame.is_empty() {
            b.cdp.watch.main_frame = id;
            b.cdp.watch.doc_origin = origin;
        }
        Ok(b)
    }

    /// Every frame in another process (a cross-site iframe) gets its own session, so that its navigation requests are seen.
    fn auto_attach(&mut self, session: &str) -> Result<(), String> {
        let wait = self.left()?.min(self.call_wait);
        let params = Json::Obj(vec![("autoAttach".into(), Json::Bool(true)), ("waitForDebuggerOnStart".into(), Json::Bool(true)), ("flatten".into(), Json::Bool(true))]);
        self.cdp.call_within("Target.setAutoAttach", params, Some(session), wait).map(|_| ())
    }

    /// Turns on the page events of each frame that went to another process since the last look.
    fn enable_attached(&mut self) -> Result<(), String> {
        while let Some(s) = self.cdp.watch.attach.pop() {
            let wait = self.left()?.min(self.call_wait);
            // a frame in another process starts paused, so that its page events are on before its first script runs; it is let go below
            // fallback: a frame that went away before its events could be turned on is counted as a lost look
            if self.cdp.call_within("Page.enable", Json::Obj(vec![]), Some(&s), wait).is_err() || self.auto_attach(&s).is_err() {
                self.lost += 1;
            }
            // fallback: a frame that went away before it was let go is counted as a lost look
            if self.cdp.call_within("Runtime.runIfWaitingForDebugger", Json::Obj(vec![]), Some(&s), wait).is_err() {
                self.lost += 1;
            }
        }
        Ok(())
    }

    /// What is left of the run's time; an error when none is.
    fn left(&self) -> Result<Duration, String> {
        let d = self.deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            return Err(format!("the whole run took longer than {} s", crate::vpn::RUN_LIMIT));
        }
        Ok(d)
    }

    /// A call on the page's session, waiting at most `call_wait` and never past the run's end.
    fn call(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let wait = self.left()?.min(self.call_wait);
        self.cdp.call_within(method, params, Some(&self.session), wait)
    }

    /// A call on the browser itself (no session).
    fn call_browser(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let wait = self.left()?.min(self.call_wait);
        self.cdp.call_within(method, params, None, wait)
    }

    /// The main frame's id and origin, as Chrome knows them.
    fn frame(&mut self) -> Result<(String, String), String> {
        let (id, origin, _) = self.frame_info()?;
        Ok((id, origin))
    }

    /// The main frame's id, origin and loader id (empty if Chrome gives none).
    fn frame_info(&mut self) -> Result<(String, String, String), String> {
        let r = self.call("Page.getFrameTree", Json::Obj(vec![]))?;
        let f = r.get("frameTree").and_then(|t| t.get("frame")).ok_or("Page.getFrameTree: the answer has no frame")?;
        let id = f.get("id").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no id")?.to_string();
        let origin = f.get("securityOrigin").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no origin")?.to_string();
        let loader = f.get("loaderId").and_then(Json::as_str).unwrap_or_default().to_string(); // fallback: a frame with no loader id has none to compare, shown as empty
        Ok((id, origin, loader))
    }

    /// Runs a script in an isolated world of the main frame; it must give true or false. `None`: the page navigated between the world
    /// being made and the script running (Chrome's -32000 or a lost context); that is counted, and the caller looks again.
    fn eval_bool(&mut self, body: &str) -> Result<Option<bool>, String> {
        match self.eval_json(body)? {
            Some(v) => v.as_bool().map(Some).ok_or_else(|| "Runtime.evaluate: the answer is not true or false".to_string()),
            None => Ok(None),
        }
    }

    /// As `eval_bool`, for a script whose value is any JSON value.
    fn eval_json(&mut self, body: &str) -> Result<Option<Json>, String> {
        let (frame, _) = self.frame()?;
        let w = self.call("Page.createIsolatedWorld", Json::Obj(vec![("frameId".into(), Json::str(&frame)), ("worldName".into(), Json::str("workstation-helper")), ("grantUniveralAccess".into(), Json::Bool(false))]));
        let w = match w {
            Ok(w) => w,
            Err(e) if is_lost(&e) => return Ok(self.lose()), // fallback: a page that changed under the call is counted and looked at again
            Err(e) => return Err(e),
        };
        let ctx = w.get("executionContextId").and_then(Json::as_i64).ok_or("Page.createIsolatedWorld: the answer has no context")?;
        let expression = format!("(() => {{ {PRELUDE} return {body}; }})()");
        let r = self.call("Runtime.evaluate", Json::Obj(vec![("expression".into(), Json::str(&expression)), ("contextId".into(), Json::int(ctx)), ("returnByValue".into(), Json::Bool(true))]));
        let r = match r {
            Ok(r) => r,
            Err(e) if is_lost(&e) => return Ok(self.lose()), // fallback: a page that changed under the call is counted and looked at again
            Err(e) => return Err(e),
        };
        if r.get("exceptionDetails").is_some() {
            return Err("Runtime.evaluate: the page check could not run".into());
        }
        r.get("result").and_then(|x| x.get("value")).cloned().map(Some).ok_or_else(|| "Runtime.evaluate: the answer has no value".to_string())
    }

    /// One check made in the same step as an input: the main document is the one that was looked at (its loader id is the same before and
    /// after the check) and the element that would get the input (the focused one, or the one under `point`) is not a frame of another
    /// origin. False: the input is dropped.
    fn input_guard(&mut self, point: Option<(f64, f64)>) -> Result<bool, String> {
        self.digest()?;
        // the document Chrome says is on the page must be on an allowed origin: a commit that landed since the caller's look is seen here
        if !self.allowed.contains(&self.cdp.watch.doc_origin) {
            return Ok(false);
        }
        let before = self.cdp.watch.main_loader.clone();
        let allowed = Json::Arr(self.allowed.iter().map(|o| Json::str(o)).collect()).write();
        let target = match point {
            Some((x, y)) => format!("document.elementFromPoint({x}, {y})"),
            None => "document.activeElement".to_string(),
        };
        let body = format!("(() => {{ if (!{allowed}.includes(location.origin)) return false; const e = {target}; if (!e || (e.localName !== 'iframe' && e.localName !== 'frame')) return true; let d = null; try {{ d = e.contentDocument; }} catch (x) {{}} return !!d; }})()");
        let ok = self.eval_bool(&body)?;
        self.digest()?;
        Ok(ok == Some(true) && self.cdp.watch.main_loader == before && self.allowed.contains(&self.cdp.watch.doc_origin))
    }

    fn lose<T>(&mut self) -> Option<T> {
        self.lost += 1;
        None
    }

    /// The main frame's origin, as Chrome's frame tree has it (tests only: a run reads origin and password together in `page_look`).
    #[cfg(test)]
    fn main_origin(&mut self) -> Result<String, String> {
        Ok(self.frame()?.1)
    }

    #[cfg(test)]
    fn password_visible(&mut self) -> Result<bool, String> {
        self.look(PASSWORD_SCRIPT)
    }

    /// A look at the page: a lost context counts as "not seen now" (counted; the caller looks again at its next poll).
    fn look(&mut self, body: &str) -> Result<bool, String> {
        match self.eval_bool(body)? {
            Some(v) => Ok(v),
            None => Ok(false), // fallback: a page that changed under the look is counted and looked at again
        }
    }

    /// Takes in what Chrome has sent: the events go to the watch in their order, and frames in other processes get their events turned on.
    fn digest(&mut self) -> Result<(), String> {
        self.cdp.pump()?;
        self.enable_attached()?;
        self.tabs()
    }

    /// New tabs and popups, as Chrome's target events told them: one on an allowed origin takes over the view and its input; one on any
    /// other origin is closed at once (it is never attached, so no picture of it is sent and no input reaches it). One with no address yet
    /// is looked at again when its address comes. When the tab that was taken over is gone, the first page is shown again.
    fn tabs(&mut self) -> Result<(), String> {
        while let Some((id, url)) = self.cdp.watch.pages.pop_front() {
            if id == self.home || id == self.current || url.is_empty() || url == "about:blank" {
                continue;
            }
            let o = origin_of(&url);
            if self.allowed.contains(&o) {
                self.adopt(&id, &o)?;
            } else {
                let shown = if o.is_empty() { "an address with no origin".to_string() } else { o };
                match self.call_browser("Target.closeTarget", Json::Obj(vec![("targetId".into(), Json::str(&id))])) {
                    Ok(_) => self.notes.push(format!("a new tab on {shown} was closed")),
                    // fallback: a tab that changed under the close is said in the record, not a failure of the run
                    Err(e) if is_lost(&e) => self.notes.push(format!("a new tab on {shown} could not be closed: it changed")),
                    Err(e) => return Err(e),
                }
            }
        }
        let gone = std::mem::take(&mut self.cdp.watch.gone);
        if self.current != self.home && gone.contains(&self.current) {
            let home = self.home.clone();
            self.adopt(&home, "the first page")?;
        }
        Ok(())
    }

    /// Makes a page target the one the view shows and drives.
    fn adopt(&mut self, target: &str, what: &str) -> Result<(), String> {
        let casting = self.casting;
        if casting {
            // fallback: the tab being left may be gone already; its pictures stop with it
            if self.call("Page.stopScreencast", Json::Obj(vec![])).is_err() {
                self.lost += 1;
            }
        }
        let r = self.call_browser("Target.attachToTarget", Json::Obj(vec![("targetId".into(), Json::str(target)), ("flatten".into(), Json::Bool(true))]))?;
        let session = r.get("sessionId").and_then(Json::as_str).ok_or("Target.attachToTarget: the answer has no sessionId")?.to_string();
        self.session = session.clone();
        self.current = target.to_string();
        let w = &mut self.cdp.watch;
        w.main_session = session.clone();
        w.frames.clear();
        w.attach.clear();
        w.shot = None;
        self.scale = None;
        self.call("Page.enable", Json::Obj(vec![]))?;
        self.call("Network.enable", Json::Obj(vec![]))?;
        self.auto_attach(&session)?;
        let (id, origin, loader) = self.frame_info()?;
        let w = &mut self.cdp.watch;
        w.main_frame = id;
        w.doc_origin = origin;
        w.main_loader = loader;
        self.notes.push(format!("the view now shows {what}"));
        if casting {
            self.screencast_start()?;
        }
        Ok(())
    }
}

impl<P: ChromeProc> Browser for CdpBrowser<P> {
    fn navigate(&mut self, url: &str) -> Result<(), String> {
        // the navigation and the first load get what is left of the run, not one call's 10 s: a slow page is not a failure
        let wait = self.left()?;
        let r = self.cdp.call_within("Page.navigate", Json::Obj(vec![("url".into(), Json::str(url))]), Some(&self.session), wait)?;
        match r.get("errorText").and_then(Json::as_str) {
            Some(e) if e.contains("ERR_CERT") => {
                self.cdp.watch.cert_error = true;
                Err("Page.navigate: a certificate error".into())
            }
            Some(e) => Err(match net_error(e) {
                Some(code) => format!("Page.navigate: {code}"),
                None => "Page.navigate: the navigation failed".into(),
            }),
            None => Ok(()),
        }
    }

    fn page_look(&mut self) -> Result<PageLook, String> {
        // one script gives the page's origin and whether it shows a password field, so both are of the same document; the origin is then
        // checked against the main document of Chrome's ordered events, and if a commit landed in between, the page is read again
        let body = format!("{{ o: location.origin, p: {PASSWORD_SCRIPT} }}");
        for _ in 0..PAGE_LOOK_TRIES {
            let Some(v) = self.eval_json(&body)? else { continue };
            let (Some(o), Some(p)) = (v.get("o").and_then(Json::as_str), v.get("p").and_then(Json::as_bool)) else {
                return Err("Runtime.evaluate: the answer is not an origin and a flag".into());
            };
            self.digest()?;
            if o == self.cdp.watch.doc_origin {
                return Ok(PageLook { origin: o.to_string(), password: p });
            }
            self.lost += 1;
            std::thread::sleep(Duration::from_millis(20));
            self.digest()?;
        }
        // fallback: a page that kept changing under the looks is counted, shown as the stream's document with no password, and looked at again at the next poll
        Ok(PageLook { origin: self.cdp.watch.doc_origin.clone(), password: false })
    }

    fn button_visible(&mut self, text: &str, origin: &str) -> Result<bool, String> {
        self.look(&format!("{} && !!({})", origin_is(origin), find_button(text)))
    }

    fn press(&mut self, text: &str, origin: &str) -> Result<Press, String> {
        let script = format!("(() => {{ if (!({})) return false; const b = {}; if (!b) return false; b.click(); return true; }})()", origin_is(origin), find_button(text));
        Ok(match self.eval_bool(&script)? {
            Some(true) => Press::Pressed,
            Some(false) => Press::NotThere,
            None => Press::Lost,
        })
    }

    fn lost_contexts(&self) -> u32 {
        self.lost
    }

    fn security_fault(&mut self) -> Result<bool, String> {
        self.digest()?;
        Ok(self.cdp.watch.cert_error)
    }

    fn notes(&mut self) -> Result<Vec<String>, String> {
        self.digest()?;
        Ok(std::mem::take(&mut self.notes))
    }

    fn forget_asked(&mut self) -> Result<(), String> {
        self.digest()?;
        self.cdp.watch.asked.clear();
        Ok(())
    }

    fn asked(&mut self) -> Result<Option<Asked>, String> {
        self.digest()?;
        let Some(a) = self.cdp.watch.asked.pop_front() else { return Ok(None) };
        let mut origin = a.origin;
        if origin.is_empty() {
            // the frame's first document committed before its events were on, so its origin is asked for now (the frame is still there:
            // a request for another scheme does not leave the document)
            if let Some(s) = a.session.as_deref().filter(|s| *s != self.cdp.watch.main_session) {
                let wait = self.left()?.min(self.call_wait);
                // fallback: a frame that cannot be asked has an unknown origin, shown as empty
                if let Ok(t) = self.cdp.call_within("Page.getFrameTree", Json::Obj(vec![]), Some(s), wait) {
                    let f = t.get("frameTree").and_then(|t| t.get("frame"));
                    if f.and_then(|f| f.get("id")).and_then(Json::as_str) == Some(a.frame.as_str()) {
                        origin = f.and_then(|f| f.get("securityOrigin")).and_then(Json::as_str).unwrap_or_default().to_string(); // fallback: a frame with no origin has an unknown one
                    }
                }
            }
        }
        Ok(Some(Asked { origin }))
    }

    fn screencast_start(&mut self) -> Result<(), String> {
        self.last_out = None;
        self.scale = None;
        self.cdp.watch.shot = None;
        self.casting = true;
        let p = vec![("format".into(), Json::str("jpeg")), ("quality".into(), Json::int(VIEW_QUALITY)), ("maxWidth".into(), Json::int(VIEW_MAX_WIDTH)), ("everyNthFrame".into(), Json::int(1))];
        self.call("Page.startScreencast", Json::Obj(p)).map(|_| ())
    }

    fn screencast_stop(&mut self) -> Result<(), String> {
        self.casting = false;
        self.cdp.watch.shot = None;
        self.call("Page.stopScreencast", Json::Obj(vec![])).map(|_| ())
    }

    fn screencast_frame(&mut self) -> Result<Option<ViewFrame>, String> {
        self.digest()?;
        if !self.casting || self.last_out.is_some_and(|t| t.elapsed() < self.view_gap) {
            return Ok(None);
        }
        let Some(s) = self.cdp.watch.shot.take() else { return Ok(None) };
        // Chrome fits the picture to the widest allowed, keeping the page's proportions
        let w = s.dev_w.min(VIEW_MAX_WIDTH as f64).round().max(1.0);
        let h = (s.dev_h * w / s.dev_w).round().max(1.0);
        self.scale = Some(Scale { dev_w: s.dev_w, dev_h: s.dev_h, w: w as u32, h: h as u32 });
        // the next picture comes after this one is acknowledged: so, at most one every `view_gap`
        self.call("Page.screencastFrameAck", Json::Obj(vec![("sessionId".into(), Json::int(s.ack))]))?;
        self.last_out = Some(Instant::now());
        Ok(Some(ViewFrame { data: s.data, w: w as u32, h: h as u32 }))
    }

    fn tap(&mut self, x: i64, y: i64) -> Result<(), String> {
        let Some(sc) = self.scale else { return Err("the view has no picture yet, so a tap has no place".into()) };
        if x < 0 || y < 0 || x > i64::from(sc.w) || y > i64::from(sc.h) {
            return Err("the tap is outside the picture".into());
        }
        let cx = x as f64 * sc.dev_w / f64::from(sc.w);
        let cy = y as f64 * sc.dev_h / f64::from(sc.h);
        if !self.input_guard(Some((cx, cy)))? {
            return Err("the tap was dropped: the page changed, or it is on a frame of another origin".into());
        }
        for kind in ["mousePressed", "mouseReleased"] {
            let p = vec![("type".into(), Json::str(kind)), ("x".into(), Json::Num(cx)), ("y".into(), Json::Num(cy)), ("button".into(), Json::str("left")), ("clickCount".into(), Json::int(1))];
            self.call("Input.dispatchMouseEvent", Json::Obj(p))?;
        }
        Ok(())
    }

    fn insert_text(&mut self, text: &str) -> Result<(), String> {
        if !self.input_guard(None)? {
            return Err("the input was dropped: the page changed, or the focus is in a frame of another origin".into());
        }
        self.call("Input.insertText", Json::Obj(vec![("text".into(), Json::str(text))])).map(|_| ())
    }

    fn key(&mut self, key: Key) -> Result<(), String> {
        if !self.input_guard(None)? {
            return Err("the input was dropped: the page changed, or the focus is in a frame of another origin".into());
        }
        let (name, code, vk, text) = match key {
            Key::Enter => ("Enter", "Enter", 13, Some("\r")),
            Key::Tab => ("Tab", "Tab", 9, None),
            Key::Backspace => ("Backspace", "Backspace", 8, None),
        };
        for kind in ["keyDown", "keyUp"] {
            let mut p = vec![("type".into(), Json::str(kind)), ("key".into(), Json::str(name)), ("code".into(), Json::str(code)), ("windowsVirtualKeyCode".into(), Json::int(vk))];
            if let (Some(t), "keyDown") = (text, kind) {
                p.push(("text".into(), Json::str(t)));
            }
            self.call("Input.dispatchKeyEvent", Json::Obj(p))?;
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), String> {
        // Browser.close answers, then Chrome exits. Whatever goes wrong, a Chrome that is still there is ended by its own handle. It gets
        // what is left of the run's time, and at least a short grace, so that the run's end does not leave Chrome behind.
        // The ask and the wait for the process share one limit: the run's end plus `CLOSE_GRACE` at most, never the two added.
        let wait = self.close_wait.min(self.deadline.saturating_duration_since(Instant::now()).max(CLOSE_GRACE));
        let start = Instant::now();
        let asked = self.cdp.call_within("Browser.close", Json::Obj(vec![]), None, wait).map(|_| ());
        let ended = loop {
            if !self.proc.alive()? {
                break true;
            }
            if start.elapsed() > wait {
                break false;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if ended {
            return Ok(()); // an answer lost to Chrome exiting is the same success
        }
        self.proc.terminate()?;
        match asked {
            Ok(()) => Err(format!("Chrome (process {}) did not close in time and was ended", self.proc.pid())),
            Err(e) => Err(format!("Chrome (process {}) did not close ({e}) and was ended", self.proc.pid())),
        }
    }

    fn ended(&mut self) -> Result<bool, String> {
        Ok(!self.proc.alive()?)
    }

    fn release_client(&mut self, client_exe: &str, since: crate::UnixSecs) -> Result<(), String> {
        self.proc.release_client(client_exe, since)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{Arc, Mutex};

    pub struct PipeR(pub Receiver<Vec<u8>>, pub Vec<u8>);
    impl Read for PipeR {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(v) => self.1 = v,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }
    pub struct PipeW(pub Sender<Vec<u8>>);
    impl Write for PipeW {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.send(b.to_vec()).map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e.to_string()))?;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub struct FakeProc(pub Arc<Mutex<bool>>, pub bool);
    impl ChromeProc for FakeProc {
        fn alive(&mut self) -> Result<bool, String> {
            Ok(self.1 || *self.0.lock().unwrap())
        }
        fn terminate(&mut self) -> Result<(), String> {
            *self.0.lock().unwrap() = false;
            self.1 = false;
            Ok(())
        }
        fn pid(&self) -> u32 {
            4242
        }
        fn release_client(&mut self, _: &str, _: crate::UnixSecs) -> Result<(), String> {
            Ok(())
        }
    }

    /// What the fake page shows and does.
    #[derive(Clone)]
    pub struct FakePage {
        pub password: bool,
        pub buttons: Vec<String>,
        pub origin: String,
        pub main_frame: String,
        /// The text of a page exception returned by every script (None: scripts work).
        pub exception: Option<String>,
        /// Browser.close gets no answer and Chrome does not end.
        pub mute_close: bool,
        /// Events of no interest sent before each answer, and their size.
        pub flood: usize,
        /// Events sent when a button is pressed, in this order.
        pub press_events: Vec<Json>,
        /// How long `Page.navigate` takes to answer.
        pub navigate_delay: Duration,
        /// The next this many `Runtime.evaluate` calls find the page changed (Chrome's -32000).
        pub lose_evals: u32,
        /// The origin a script sees (`location.origin`) when it is not the one the frame tree shows: a page that changed under the look.
        pub script_origin: Option<String>,
        /// The page's size (CSS pixels), for the screencast's metadata.
        pub device: (i64, i64),
        /// The element under a tap, or focused, is a frame of another origin.
        pub cross_frame: bool,
        /// Events sent while a guard script runs (a navigation landing between the check and the input).
        pub guard_events: Vec<Json>,
    }

    impl FakePage {
        pub fn new(pw: bool, buttons: &[&str]) -> FakePage {
            FakePage { password: pw, buttons: buttons.iter().map(|s| s.to_string()).collect(), origin: "https://portal.test".into(), main_frame: "MAIN".into(), exception: None, mute_close: false, flood: 0, press_events: Vec::new(), navigate_delay: Duration::ZERO, lose_evals: 0, script_origin: None, device: (1000, 500), cross_frame: false, guard_events: Vec::new() }
        }
    }

    pub type Rig = (CdpBrowser<FakeProc>, Arc<Mutex<Vec<String>>>, Arc<Mutex<bool>>, Arc<Mutex<FakePage>>);

    /// A fake Chrome: answers by method, keeps what it was asked, and sends the page's events when a button is pressed or a screencast starts.
    pub fn fake_chrome(page: Arc<Mutex<FakePage>>, asked: Arc<Mutex<Vec<String>>>, alive: Arc<Mutex<bool>>) -> (Cdp, FakeProc) {
        let (to_chrome, chrome_in) = std::sync::mpsc::channel::<Vec<u8>>();
        let (from_chrome, chrome_out) = std::sync::mpsc::channel::<Vec<u8>>();
        let alive2 = alive.clone();
        std::thread::spawn(move || {
            let mut r = PipeR(chrome_in, Vec::new());
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut shots = 0i64;
            let send = |v: Json| {
                let mut t = v.write().into_bytes();
                t.push(0);
                // fallback: the test may have ended and dropped the receiver
                let _ = from_chrome.send(t);
            };
            loop {
                let n = r.read(&mut chunk).unwrap();
                if n == 0 {
                    *alive2.lock().unwrap() = false;
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
                while let Some(i) = buf.iter().position(|&b| b == 0) {
                    let msg: Vec<u8> = buf.drain(..=i).collect();
                    let m = json::parse(std::str::from_utf8(&msg[..msg.len() - 1]).unwrap()).unwrap();
                    let id = m.get("id").unwrap().as_i64().unwrap();
                    let method = m.get("method").unwrap().as_str().unwrap().to_string();
                    let params = m.get("params").unwrap().clone();
                    let session = m.get("sessionId").and_then(Json::as_str).map(str::to_string);
                    if i32::try_from(id).is_err() {
                        // Chrome reads an id as a 32-bit integer and refuses a larger one without an answer (seen in real Chrome 159)
                        asked.lock().unwrap().push(format!("REFUSED (id {id} does not fit 32 bits) {method}"));
                        continue;
                    }
                    asked.lock().unwrap().push(format!("{method} {}{}", params.write(), session.as_ref().map(|s| format!(" @{s}")).unwrap_or_default()));
                    let pg = page.lock().unwrap().clone();
                    for k in 0..pg.flood {
                        // a page that floods Chrome's events (history.pushState with a huge URL), and one with a lone surrogate
                        let url = "A".repeat(100_000);
                        send(Json::Obj(vec![("method".into(), Json::str("Page.navigatedWithinDocument")), ("params".into(), Json::Obj(vec![("url".into(), Json::str(&format!("{url}{k}")))]))]));
                    }
                    if pg.flood > 0 {
                        let mut raw = br#"{"method":"Page.javascriptDialogOpening","params":{"message":"\ud800"}}"#.to_vec();
                        raw.push(0);
                        let _ = from_chrome.send(raw); // fallback: the test may have ended
                    }
                    if method == "Browser.close" && pg.mute_close {
                        continue;
                    }
                    if method == "Page.navigate" {
                        std::thread::sleep(pg.navigate_delay);
                    }
                    if method == "Runtime.evaluate" && pg.lose_evals > 0 {
                        page.lock().unwrap().lose_evals -= 1;
                        send(Json::Obj(vec![("id".into(), Json::int(id)), ("error".into(), Json::Obj(vec![("code".into(), Json::int(-32000)), ("message".into(), Json::str("Cannot find context with specified id"))]))]));
                        continue;
                    }
                    let result = match method.as_str() {
                        "Target.getTargets" => Json::Obj(vec![("targetInfos".into(), Json::Arr(vec![Json::Obj(vec![("type".into(), Json::str("page")), ("targetId".into(), Json::str("T1"))])]))]),
                        "Target.attachToTarget" => Json::Obj(vec![("sessionId".into(), Json::str("S1"))]),
                        "Page.getFrameTree" => Json::Obj(vec![("frameTree".into(), Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str(&pg.main_frame)), ("securityOrigin".into(), Json::str(&pg.origin))]))]))]),
                        "Page.createIsolatedWorld" => Json::Obj(vec![("executionContextId".into(), Json::int(7))]),
                        "Page.startScreencast" | "Page.screencastFrameAck" => {
                            shots += 1;
                            // the answer first, then the picture: Chrome sends the next one after the acknowledgement
                            send(Json::Obj(vec![("id".into(), Json::int(id)), ("result".into(), Json::Obj(vec![]))]));
                            let meta = Json::Obj(vec![("deviceWidth".into(), Json::int(pg.device.0)), ("deviceHeight".into(), Json::int(pg.device.1))]);
                            send(Json::Obj(vec![
                                ("method".into(), Json::str("Page.screencastFrame")),
                                ("params".into(), Json::Obj(vec![("data".into(), Json::str(&format!("JPEG{shots}"))), ("metadata".into(), meta), ("sessionId".into(), Json::int(shots))])),
                                ("sessionId".into(), Json::str("S1")),
                            ]));
                            continue;
                        }
                        "Runtime.evaluate" => {
                            let e = params.get("expression").unwrap().as_str().unwrap().to_string();
                            if let Some(t) = &pg.exception {
                                Json::Obj(vec![("exceptionDetails".into(), Json::Obj(vec![("text".into(), Json::str(t)), ("exception".into(), Json::Obj(vec![("description".into(), Json::str(t))]))]))])
                            } else {
                                if e.contains("o: location.origin") {
                                    send(Json::Obj(vec![("id".into(), Json::int(id)), ("result".into(), Json::Obj(vec![("result".into(), Json::Obj(vec![("type".into(), Json::str("object")), ("value".into(), Json::Obj(vec![("o".into(), Json::str(&pg.script_origin.clone().unwrap_or_else(|| pg.origin.clone()))), ("p".into(), Json::Bool(pg.password))]))]))]))]));
                                    continue;
                                }
                                let v = if e.contains("document.activeElement") || e.contains("document.elementFromPoint") {
                                    for ev in &pg.guard_events {
                                        send(ev.clone());
                                    }
                                    !pg.cross_frame
                                } else if e.contains("current-password") {
                                    pg.password
                                } else {
                                    let origin_ok = !e.contains("location.origin === ") || e.contains(&format!("location.origin === {}", Json::str(&pg.origin).write()));
                                    let wanted: Vec<&String> = pg.buttons.iter().filter(|t| e.contains(&Json::str(t).write())).collect();
                                    let pressing = e.contains("b.click()");
                                    if origin_ok && pressing && !wanted.is_empty() {
                                        for ev in &pg.press_events {
                                            send(ev.clone());
                                        }
                                    }
                                    origin_ok && !wanted.is_empty()
                                };
                                Json::Obj(vec![("result".into(), Json::Obj(vec![("type".into(), Json::str("boolean")), ("value".into(), Json::Bool(v))]))])
                            }
                        }
                        "Browser.close" => {
                            *alive2.lock().unwrap() = false;
                            Json::Obj(vec![])
                        }
                        _ => Json::Obj(vec![]),
                    };
                    send(Json::Obj(vec![("id".into(), Json::int(id)), ("result".into(), result)]));
                }
            }
        });
        (Cdp::new(PipeR(chrome_out, Vec::new()), PipeW(to_chrome), "f5-vpn-test"), FakeProc(alive, false))
    }

    pub fn rig(page: FakePage) -> Rig {
        let page = Arc::new(Mutex::new(page));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(Mutex::new(true));
        let (cdp, proc) = fake_chrome(page.clone(), asked.clone(), alive.clone());
        (CdpBrowser::connect(cdp, proc, Duration::from_secs(300), vec![ORIGIN.to_string()]).unwrap(), asked, alive, page)
    }

    const ORIGIN: &str = "https://portal.test";
    const LINK: &str = "f5-vpn-test://vpn.test/?server=vpn.test";

    fn ev(method: &str, params: Json, session: &str) -> Json {
        Json::Obj(vec![("method".into(), Json::str(method)), ("params".into(), params), ("sessionId".into(), Json::str(session))])
    }

    fn navigated(id: &str, parent: Option<&str>, origin: &str, session: &str) -> Json {
        let mut f = vec![("id".into(), Json::str(id)), ("securityOrigin".into(), Json::str(origin)), ("url".into(), Json::str("https://x.test/"))];
        if let Some(p) = parent {
            f.push(("parentId".into(), Json::str(p)));
        }
        ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(f))]), session)
    }

    fn requested(url: &str, frame: &str, session: &str) -> Json {
        ev("Page.frameRequestedNavigation", Json::Obj(vec![("url".into(), Json::str(url)), ("frameId".into(), Json::str(frame)), ("reason".into(), Json::str("scriptInitiated"))]), session)
    }

    #[test]
    fn looks_and_presses_and_types_nothing() {
        let (mut b, asked, alive, _) = rig(FakePage::new(false, &["Tunnel"]));
        assert!(!b.password_visible().unwrap());
        assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        assert!(!b.button_visible("Other", ORIGIN).unwrap());
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        b.close().unwrap();
        assert!(!*alive.lock().unwrap());
        let asked = asked.lock().unwrap();
        assert!(asked.iter().any(|a| a.starts_with("Page.enable")));
        assert!(asked.iter().all(|a| !a.contains("Input.") && !a.contains("insertText")), "nothing is typed unless the live view asks: {asked:?}");
    }

    /// Downloads are denied before the page can start one, and a frame in another process gets its own events.
    #[test]
    fn connect_denies_downloads_and_takes_other_process_frames_in() {
        let (mut b, asked, _, _) = rig(FakePage::new(false, &[]));
        {
            let a = asked.lock().unwrap();
            assert!(a.iter().any(|x| x.starts_with("Browser.setDownloadBehavior") && x.contains("\"behavior\":\"deny\"")), "{a:?}");
            assert!(a.iter().any(|x| x.starts_with("Target.setAutoAttach") && x.contains("\"flatten\":true") && x.contains("\"waitForDebuggerOnStart\":true") && x.ends_with("@S1")), "{a:?}");
        }
        b.cdp.watch.event(&ev("Target.attachedToTarget", Json::Obj(vec![("sessionId".into(), Json::str("S9")), ("targetInfo".into(), Json::Obj(vec![("type".into(), Json::str("iframe"))]))]), "S1"));
        b.digest().unwrap();
        let a = asked.lock().unwrap();
        assert!(a.iter().any(|x| x.starts_with("Page.enable") && x.ends_with("@S9")), "the frame's page events are turned on: {a:?}");
        assert!(a.iter().any(|x| x.starts_with("Target.setAutoAttach") && x.ends_with("@S9")), "and its own frames are taken in");
        let (enable, resume) = (a.iter().position(|x| x.starts_with("Page.enable") && x.ends_with("@S9")), a.iter().position(|x| x.starts_with("Runtime.runIfWaitingForDebugger") && x.ends_with("@S9")));
        assert!(enable.is_some() && resume.is_some() && enable < resume, "the paused frame is let go after its events are on: {a:?}");
    }

    /// A navigation to the client's scheme is `asked`, with the origin of the document that asked; another scheme is not.
    #[test]
    fn a_navigation_to_the_scheme_is_asked_with_the_origin_of_the_frame() {
        let mut p = FakePage::new(false, &["Start"]);
        p.press_events = vec![navigated("MAIN", None, ORIGIN, "S1"), navigated("K1", Some("MAIN"), "https://other.test", "S1"), requested(LINK, "MAIN", "S1"), requested(LINK, "K1", "S1"), requested("https://example.invalid/", "MAIN", "S1"), requested(LINK, "NEVERSEEN", "S1")];
        let (mut b, _, _, _) = rig(p);
        assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(150));
        let got: Vec<String> = std::iter::from_fn(|| b.asked().unwrap()).map(|a| a.origin).collect();
        assert_eq!(got, [ORIGIN, "https://other.test", ""], "main, a child frame, and a frame never seen (unknown)");
        assert_eq!(b.asked().unwrap(), None);
    }

    /// A root frame that comes from another session (a frame in another process) is a child frame, never the main document.
    #[test]
    fn a_frame_of_another_session_does_not_move_the_main_document() {
        let (mut b, _, _, _) = rig(FakePage::new(false, &[]));
        b.cdp.watch.event(&navigated("MAIN", None, ORIGIN, "S1"));
        b.cdp.watch.event(&navigated("OOPIF", None, "https://evil.test", "S9"));
        assert_eq!(b.cdp.watch.doc_origin, ORIGIN);
        b.cdp.watch.event(&requested(LINK, "OOPIF", "S9"));
        assert_eq!(b.asked().unwrap().unwrap().origin, "https://evil.test");
        b.cdp.watch.event(&navigated("MAIN", None, "https://next.test", "S1"));
        assert_eq!(b.cdp.watch.doc_origin, "https://next.test");
    }

    /// The reader keeps a requested navigation only when it names the scheme, and loses none of the frames' own events in a flood.
    #[test]
    fn an_event_flood_is_dropped_and_the_pipe_survives() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.flood = 20;
        p.press_events = vec![requested(LINK, "MAIN", "S1")];
        let (mut b, _, _, _) = rig(p);
        for _ in 0..5 {
            assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        }
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(150));
        assert!(b.asked().unwrap().is_some(), "the request still arrives through the flood");
    }

    /// A press on another origin does nothing, checked inside the script itself.
    #[test]
    fn a_press_on_another_origin_does_nothing() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.origin = "https://evil.test".into();
        let (mut b, _, _, _) = rig(p);
        assert_eq!(b.main_origin().unwrap(), "https://evil.test");
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::NotThere);
        assert!(!b.button_visible("Tunnel", ORIGIN).unwrap());
        let js = format!("{} && ", origin_is(ORIGIN));
        assert!(js.contains(r#"location.origin === "https://portal.test""#));
    }

    /// Scripts run in an isolated world, and a page's exception text is never repeated.
    #[test]
    fn scripts_run_isolated_and_page_text_is_not_repeated() {
        let (mut b, asked, _, page) = rig(FakePage::new(false, &["Tunnel"]));
        assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        {
            let asked = asked.lock().unwrap();
            assert!(asked.iter().any(|a| a.starts_with("Page.createIsolatedWorld") && a.contains("\"grantUniveralAccess\":false")));
            let evals: Vec<&String> = asked.iter().filter(|a| a.starts_with("Runtime.evaluate")).collect();
            assert!(!evals.is_empty() && evals.iter().all(|a| a.contains("\"contextId\":7")), "every script names the isolated world: {evals:?}");
        }
        page.lock().unwrap().exception = Some("PAGETEXT document.cookie=COOKIESECRET f5-vpn://h/?token=LINKSECRET".into());
        for e in [b.button_visible("Tunnel", ORIGIN).unwrap_err(), b.press("Tunnel", ORIGIN).unwrap_err(), b.password_visible().unwrap_err()] {
            assert!(!e.contains("PAGETEXT") && !e.contains("COOKIESECRET") && !e.contains("LINKSECRET"), "{e}");
            assert!(e.len() < 100);
        }
    }

    #[test]
    fn the_scripts_see_fixed_and_shadow_password_fields() {
        // the script text: position:fixed has no offsetParent, so visibility is by client rects and style, and open shadow roots are walked
        assert!(PRELUDE.contains("getClientRects().length > 0") && PRELUDE.contains("shadowRoot"));
        assert!(!PRELUDE.contains("offsetParent"));
        assert!(!find_button("x").contains("offsetParent"));
    }

    /// The password detector's script.
    #[test]
    fn the_password_detector_takes_any_case_current_password_and_same_origin_iframes() {
        assert!(PASSWORD_SCRIPT.contains("[type=\"password\" i]"), "{PASSWORD_SCRIPT}");
        assert!(PASSWORD_SCRIPT.contains("autocomplete~=\"current-password\" i"));
        assert!(PASSWORD_SCRIPT.contains("document, true"), "iframes are searched");
        assert!(PRELUDE.contains("contentDocument") && PRELUDE.contains("localName === 'iframe'"));
        assert!(!find_button("x").contains("true)"), "buttons are not looked for in iframes");
    }

    /// A certificate error on any load is seen.
    #[test]
    fn a_certificate_error_is_seen() {
        let (mut b, _, _, _) = rig(FakePage::new(false, &[]));
        assert!(!b.security_fault().unwrap());
        b.cdp.watch.event(&json::parse(r#"{"method":"Network.loadingFailed","params":{"errorText":"net::ERR_CERT_AUTHORITY_INVALID"}}"#).unwrap());
        assert!(b.security_fault().unwrap());
    }

    #[test]
    fn the_button_text_is_quoted_into_the_script() {
        let js = find_button("a\"b'c</script>");
        assert!(js.contains(r#"=== "a\"b'c</script>""#), "{js}");
    }

    #[test]
    fn only_chromes_own_net_error_codes_are_repeated() {
        assert_eq!(net_error("net::ERR_NAME_NOT_RESOLVED"), Some("net::ERR_NAME_NOT_RESOLVED"));
        assert_eq!(net_error("net::ERR_x <script>"), None);
        assert_eq!(net_error("secret"), None);
    }

    /// A Chrome that does not answer Browser.close, or does not end, is ended by its handle.
    #[test]
    fn a_chrome_that_does_not_end_is_ended_by_its_handle() {
        let (mut b, _, alive, _) = rig(FakePage::new(false, &[]));
        b.close_wait = Duration::from_millis(300);
        b.proc.1 = true; // ignores Browser.close
        let e = b.close().unwrap_err();
        assert!(e.contains("4242"), "{e}");
        assert!(!b.proc.1 && !*alive.lock().unwrap(), "terminate ended it by its handle");
    }

    #[test]
    fn a_close_that_gets_no_answer_still_ends_chrome() {
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, alive, _) = rig(p);
        b.close_wait = Duration::from_millis(300);
        b.proc.1 = true;
        let e = b.close().unwrap_err();
        assert!(e.contains("no answer from Chrome"), "{e}");
        assert!(!b.proc.1 && !*alive.lock().unwrap());
    }

    #[test]
    fn close_keeps_within_the_runs_end_plus_the_grace() {
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, alive, _) = rig(p);
        b.deadline = Instant::now() - Duration::from_secs(1); // the run's time is used up
        let t = Instant::now();
        let e = b.close().unwrap_err();
        let took = t.elapsed();
        assert!(e.contains("did not close") && !*alive.lock().unwrap(), "{e}");
        assert!(took < CLOSE_GRACE + Duration::from_millis(700), "{took:?} is more than the grace {CLOSE_GRACE:?}");
        assert!(took >= CLOSE_GRACE - Duration::from_millis(200), "{took:?}");
    }

    /// A page that changed under a script is counted and looked at again, never an error and never a blind repeat.
    #[test]
    fn a_page_that_changed_under_a_script_is_counted_not_failed() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.lose_evals = 1;
        let (mut b, _, _, page) = rig(p);
        assert!(!b.button_visible("Tunnel", ORIGIN).unwrap(), "a lost look is `not seen now`");
        assert_eq!(b.lost_contexts(), 1);
        assert!(b.button_visible("Tunnel", ORIGIN).unwrap(), "looked at again");
        page.lock().unwrap().lose_evals = 1;
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Lost);
        assert_eq!(b.lost_contexts(), 2);
        // an error that is not a lost context is still an error
        page.lock().unwrap().exception = Some("x".into());
        assert!(b.password_visible().is_err());
        assert_eq!(b.lost_contexts(), 2);
    }

    #[test]
    fn only_chromes_32000_or_a_gone_context_is_a_lost_context() {
        assert!(is_lost(&format!("Runtime.evaluate: Chrome answered with error code -32000{LOST}")));
        assert!(!is_lost("Runtime.evaluate: Chrome answered with error code -32601"));
        assert!(!is_lost("Runtime.evaluate: the page check could not run"));
    }

    /// A page that takes longer than one call's 10 s still loads: the navigation gets what is left of the run.
    #[test]
    fn a_slow_page_gets_the_runs_remaining_time_not_one_calls() {
        let mut p = FakePage::new(false, &[]);
        p.navigate_delay = Duration::from_millis(600);
        let (mut b, _, _, _) = rig(p);
        b.call_wait = Duration::from_millis(150); // the stand-in for 10 s
        b.navigate("https://x.test/").unwrap();
        // a plain call still has only its own wait
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, _, _) = rig(p);
        b.call_wait = Duration::from_millis(150);
        let e = b.cdp.call_within("Browser.close", Json::Obj(vec![]), None, b.call_wait).unwrap_err();
        assert!(e.contains("no answer"), "{e}");
    }

    /// No call waits past the end of the run, and a close gets only a short grace then.
    #[test]
    fn nothing_waits_past_the_end_of_the_run() {
        let mut p = FakePage::new(false, &[]);
        p.navigate_delay = Duration::from_secs(3);
        let (mut b, _, _, _) = rig(p);
        b.deadline = Instant::now() + Duration::from_millis(300);
        let t = Instant::now();
        let e = b.navigate("https://x.test/").unwrap_err();
        assert!(e.contains("no answer") && t.elapsed() < Duration::from_secs(2), "{e} after {:?}", t.elapsed());
        b.deadline = Instant::now() - Duration::from_secs(1);
        assert!(b.main_origin().unwrap_err().contains("whole run took longer"));
        assert!(b.navigate("https://x.test/").unwrap_err().contains("whole run took longer"));
        // a close after the end: the grace only, then the process is ended by its handle
        let mut p = FakePage::new(false, &[]);
        p.mute_close = true;
        let (mut b, _, alive, _) = rig(p);
        b.proc.1 = true;
        b.deadline = Instant::now() - Duration::from_secs(1);
        let t = Instant::now();
        assert!(b.close().is_err());
        assert!(t.elapsed() >= CLOSE_GRACE && t.elapsed() < CLOSE_WAIT, "{:?}", t.elapsed());
        assert!(!*alive.lock().unwrap() && !b.proc.1);
    }

    /// The browser is launched with the run's remaining time as its deadline.
    #[test]
    fn connect_takes_the_runs_remaining_time_as_the_deadline() {
        let (b, _, _, _) = rig(FakePage::new(false, &[]));
        let left = b.deadline.saturating_duration_since(Instant::now());
        assert!(left > Duration::from_secs(290) && left <= Duration::from_secs(300), "{left:?}");
    }

    /// The live view: the picture is asked for as JPEG at quality 60, at most 780 wide; its size comes from the page's; at most one picture
    /// every `view_gap`; each is acknowledged so that Chrome sends the next.
    #[test]
    fn the_screencast_is_a_throttled_jpeg_whose_size_follows_the_page() {
        let (mut b, asked, _, _) = rig(FakePage::new(false, &[]));
        b.view_gap = Duration::from_millis(300);
        b.screencast_start().unwrap();
        {
            let a = asked.lock().unwrap();
            let s = a.iter().find(|x| x.starts_with("Page.startScreencast")).unwrap();
            assert!(s.contains("\"format\":\"jpeg\"") && s.contains("\"quality\":60") && s.contains("\"maxWidth\":780"), "{s}");
        }
        std::thread::sleep(Duration::from_millis(100));
        let f = b.screencast_frame().unwrap().expect("the first picture");
        assert_eq!((f.data.as_str(), f.w, f.h), ("JPEG1", 780, 390), "1000x500 page, shown 780 wide");
        assert!(asked.lock().unwrap().iter().any(|x| x.starts_with("Page.screencastFrameAck") && x.contains("\"sessionId\":1")));
        std::thread::sleep(Duration::from_millis(100));
        assert!(b.screencast_frame().unwrap().is_none(), "less than the gap since the last picture");
        std::thread::sleep(Duration::from_millis(300));
        let f2 = b.screencast_frame().unwrap().expect("the next picture, once the gap has passed");
        assert_eq!(f2.data, "JPEG2");
        b.screencast_stop().unwrap();
        assert!(b.screencast_frame().unwrap().is_none());
    }

    /// A tap is in the picture's own pixels; the page gets it scaled to its own, pressed and released; text and keys go to the page.
    #[test]
    fn taps_text_and_keys_reach_the_page_scaled_and_refused_outside_the_picture() {
        let mut p = FakePage::new(false, &[]);
        p.device = (390, 800); // narrower than the picture's limit: shown as it is
        let (mut b, asked, _, _) = rig(p);
        assert!(b.tap(1, 1).unwrap_err().contains("no picture"));
        b.screencast_start().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let f = b.screencast_frame().unwrap().unwrap();
        assert_eq!((f.w, f.h), (390, 800));
        b.tap(195, 400).unwrap();
        assert!(b.tap(391, 0).unwrap_err().contains("outside") && b.tap(-1, 0).unwrap_err().contains("outside"));
        b.insert_text("hunter2").unwrap();
        b.key(Key::Enter).unwrap();
        b.key(Key::Tab).unwrap();
        b.key(Key::Backspace).unwrap();
        let a = asked.lock().unwrap();
        let mouse: Vec<&String> = a.iter().filter(|x| x.starts_with("Input.dispatchMouseEvent")).collect();
        assert_eq!(mouse.len(), 2, "one press and one release: {mouse:?}");
        assert!(mouse[0].contains("mousePressed") && mouse[1].contains("mouseReleased") && mouse.iter().all(|m| m.contains("\"x\":195") && m.contains("\"y\":400") && m.contains("\"button\":\"left\"")));
        assert!(a.iter().any(|x| x.starts_with("Input.insertText") && x.contains("hunter2")));
        let keys: Vec<&String> = a.iter().filter(|x| x.starts_with("Input.dispatchKeyEvent")).collect();
        assert_eq!(keys.len(), 6);
        assert!(keys[0].contains("\"key\":\"Enter\"") && keys[0].contains("\"windowsVirtualKeyCode\":13") && keys[0].contains("keyDown") && keys[1].contains("keyUp"));
        assert!(keys[2].contains("\"windowsVirtualKeyCode\":9") && keys[4].contains("\"windowsVirtualKeyCode\":8"));
    }

    /// A tap is scaled when the picture is smaller than the page: a 1560x1000 page shown 780 wide.
    #[test]
    fn a_tap_is_scaled_from_the_picture_to_the_page() {
        let mut p = FakePage::new(false, &[]);
        p.device = (1560, 1000);
        let (mut b, asked, _, _) = rig(p);
        b.screencast_start().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let f = b.screencast_frame().unwrap().unwrap();
        assert_eq!((f.w, f.h), (780, 500));
        b.tap(390, 250).unwrap();
        let a = asked.lock().unwrap();
        assert!(a.iter().filter(|x| x.starts_with("Input.dispatchMouseEvent")).all(|m| m.contains("\"x\":780") && m.contains("\"y\":500")), "{a:?}");
    }

    /// S6: an input is dropped when the element that would get it is a frame of another origin, or when the main document changed between
    /// the check and the input; and the stored picture goes with a navigation (V6).
    #[test]
    fn an_input_is_dropped_for_a_cross_origin_frame_or_a_changed_page_and_a_navigation_clears_the_picture() {
        let dev = |mut p: FakePage| {
            p.device = (390, 800);
            p
        };
        let count = |a: &Vec<String>| (a.iter().filter(|x| x.starts_with("Input.dispatchMouseEvent")).count(), a.iter().filter(|x| x.starts_with("Input.insertText")).count(), a.iter().filter(|x| x.starts_with("Input.dispatchKeyEvent")).count());
        // a frame of another origin has the focus or is under the tap
        let mut p = dev(FakePage::new(false, &[]));
        p.cross_frame = true;
        let (mut b, asked, _, _) = rig(p);
        b.screencast_start().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        b.screencast_frame().unwrap().unwrap();
        assert!(b.tap(10, 10).unwrap_err().contains("dropped"));
        assert!(b.insert_text("x").unwrap_err().contains("dropped"));
        assert!(b.key(Key::Enter).unwrap_err().contains("dropped"));
        assert_eq!(count(&asked.lock().unwrap()), (0, 0, 0), "nothing reached a frame of another origin");
        // the main document changes between the check and the input
        let mut p = dev(FakePage::new(false, &[]));
        p.guard_events = vec![{
            let mut f = vec![("id".into(), Json::str("MAIN")), ("securityOrigin".into(), Json::str(ORIGIN)), ("url".into(), Json::str("https://x.test/")), ("loaderId".into(), Json::str("L2"))];
            f.shrink_to_fit();
            ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(f))]), "S1")
        }];
        let (mut b, asked, _, _) = rig(p);
        assert!(b.insert_text("x").unwrap_err().contains("dropped"));
        assert_eq!(count(&asked.lock().unwrap()), (0, 0, 0), "a navigation between the check and the input drops the input");
        // a navigation clears the stored picture
        let (mut b, _, _, _) = rig(FakePage::new(false, &[]));
        b.cdp.watch.shot = Some(Shot { data: "OLD".into(), dev_w: 1.0, dev_h: 1.0, ack: 1 });
        b.cdp.watch.event(&navigated("MAIN", None, ORIGIN, "S1"));
        assert!(b.cdp.watch.shot.is_none());
    }

    /// A frame in another process is known by its target's id and address when it is attached (Chrome sends no `frameNavigated` for its
    /// first document), so a request for the client from it names its origin.
    #[test]
    fn a_frame_in_another_process_is_known_by_its_target_when_attached() {
        let mut w = Watch::new("f5-vpn-test");
        w.event(&navigated("MAIN", None, ORIGIN, "S1"));
        let ti = Json::Obj(vec![("type".into(), Json::str("iframe")), ("targetId".into(), Json::str("KID")), ("url".into(), Json::str("http://127.0.0.2:8080/launch.html"))]);
        w.event(&ev("Target.attachedToTarget", Json::Obj(vec![("sessionId".into(), Json::str("S9")), ("targetInfo".into(), ti)]), "S1"));
        w.event(&requested(LINK, "KID", "S9"));
        assert_eq!(w.asked.pop_front().unwrap().origin, "http://127.0.0.2:8080");
    }

    fn target_event(method: &str, id: &str, url: &str) -> Json {
        Json::Obj(vec![("method".into(), Json::str(method)), ("params".into(), Json::Obj(vec![("targetInfo".into(), Json::Obj(vec![("type".into(), Json::str("page")), ("targetId".into(), Json::str(id)), ("url".into(), Json::str(url))]))]))])
    }

    /// R3: a commit that landed after the caller's look, on an origin not allowed, drops the input in the guard's own step.
    #[test]
    fn an_off_list_commit_between_the_look_and_the_guard_drops_the_input() {
        let mut p = FakePage::new(false, &[]);
        p.device = (390, 800);
        let (mut b, asked, _, _) = rig(p);
        b.screencast_start().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        b.screencast_frame().unwrap().unwrap();
        // the commit is in the watch before the guard starts: the loader id the guard reads first is already the new one
        let mut f = vec![("id".into(), Json::str("MAIN")), ("securityOrigin".into(), Json::str("http://127.0.0.2:9")), ("url".into(), Json::str("http://127.0.0.2:9/")), ("loaderId".into(), Json::str("L9"))];
        f.shrink_to_fit();
        b.cdp.watch.event(&ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(f))]), "S1"));
        assert!(b.tap(10, 10).unwrap_err().contains("dropped"));
        assert!(b.insert_text("x").unwrap_err().contains("dropped"));
        assert!(b.key(Key::Enter).unwrap_err().contains("dropped"));
        assert!(!asked.lock().unwrap().iter().any(|x| x.starts_with("Input.")), "nothing reached the page");
    }

    /// R2: a new tab on another origin is closed at once and never attached (no picture, no input); one on an allowed origin takes over;
    /// its closing gives the first page back.
    #[test]
    fn a_new_tab_on_another_origin_is_closed_and_one_on_an_allowed_origin_is_shown() {
        let (mut b, asked, _, _) = rig(FakePage::new(false, &[]));
        // not yet navigated: left alone, looked at again when it has an address
        b.cdp.watch.event(&target_event("Target.targetCreated", "P2", "about:blank"));
        assert!(b.notes().unwrap().is_empty());
        b.cdp.watch.event(&target_event("Target.targetInfoChanged", "P2", "http://127.0.0.2:9/x"));
        assert_eq!(b.notes().unwrap(), ["a new tab on http://127.0.0.2:9 was closed"]);
        {
            let a = asked.lock().unwrap();
            assert!(a.iter().any(|x| x.starts_with("Target.closeTarget") && x.contains("P2")), "{a:?}");
            assert!(!a.iter().any(|x| x.starts_with("Target.attachToTarget") && x.contains("P2")), "a closed tab was attached");
        }
        // an allowed origin: attached, and the view shows it
        b.cdp.watch.event(&target_event("Target.targetCreated", "P3", "https://portal.test/vpn"));
        let n = b.notes().unwrap();
        assert_eq!(n, ["the view now shows https://portal.test"], "{n:?}");
        assert!(asked.lock().unwrap().iter().any(|x| x.starts_with("Target.attachToTarget") && x.contains("P3")));
        assert_eq!(b.current, "P3");
        // it goes: the first page again
        b.cdp.watch.event(&Json::Obj(vec![("method".into(), Json::str("Target.targetDestroyed")), ("params".into(), Json::Obj(vec![("targetId".into(), Json::str("P3"))]))]));
        b.notes().unwrap();
        assert_eq!(b.current, b.home);
    }

    #[test]
    fn origin_of_an_address() {
        assert_eq!(origin_of("https://Portal.TEST:443/a?b"), "https://portal.test");
        assert_eq!(origin_of("http://127.0.0.1:8000/x"), "http://127.0.0.1:8000");
        assert_eq!(origin_of("f5-vpn://x"), "f5-vpn://x");
        assert_eq!(origin_of("nothing"), "");
    }
}
