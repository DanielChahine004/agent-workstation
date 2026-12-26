//! Chrome DevTools over a pipe (`--remote-debugging-pipe`): JSON messages, each ended by a NUL byte, written to Chrome's fd 3 and read from
//! its fd 4. This module knows nothing of Windows: it works on any `Read` and `Write`, so a fake Chrome tests it on Linux. `CdpBrowser`
//! is the `vpn::Browser` the worker drives. It reads no field's value and types into nothing: it looks for a visible password field,
//! looks for a visible button by its text, clicks it, and watches the navigations Chrome is asked for.
//!
//! The page is hostile (spec_vpn_fix1.md, spec_vpn_fix2.md). So: every script runs in an isolated world (the page's overrides of built-ins
//! cannot reach it); the main frame's origin is read from Chrome (`Page.getFrameTree`), not from the page, and checked again inside each
//! press; every error text here is fixed or made of Chrome's own codes, never a page's exception, value, title or URL; Chrome's events
//! are filtered before they are parsed, so a page that floods them cannot grow this program's memory.
//!
//! Lesson of the second review: judge each origin and each link over the order of events, not at one moment. A page can change in the
//! time between two polls (it goes to another origin, asks for the link there, and comes back within 20 ms). So `Watch` reads Chrome's
//! events in the order Chrome sent them, as they arrive, and stamps each link with the main-frame document committed before it in that
//! stream (`Page.frameNavigated`); a poll's later look at the origin is never used to judge a link.

use crate::json::{self, Json};
use crate::shape::{Arrival, Caught};
use crate::vpn::{Browser, Press};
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
/// An event larger than this is dropped unparsed (a link is at most 2049 bytes; the rest is headers and the page's own data).
const MAX_EVENT: usize = 256 << 10;
/// Messages waiting between the reader thread and the run: a page that floods Chrome's events waits here, not in memory.
const CHANNEL_DEPTH: usize = 256;
/// Links (and pop-ups) kept at most, the oldest going first.
const MAX_LINKS: usize = 64;
/// A link longer than this is stored cut at this length, which the link check then refuses.
const MAX_LINK: usize = 2049;
/// What a Chrome error that means "the page changed under the call" ends with (a fixed text; the page's own message is never kept).
const LOST: &str = " (the page changed under the call)";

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
}

/// Whether the message's first bytes name this method (Chrome writes `"method"` first).
fn has_method(msg: &[u8], m: &str) -> bool {
    let p = format!("\"method\":\"{m}\"");
    msg[..msg.len().min(128)].windows(p.len()).any(|w| w == p.as_bytes())
}

/// The events worth keeping, decided from the message's first bytes before it is parsed: where the main frame went, a failed load (for
/// certificate errors), and, only when the message names the link's scheme, a requested navigation, a request, or a new window.
fn wanted_event(msg: &[u8], scheme: &str) -> bool {
    if has_method(msg, "Page.frameNavigated") || has_method(msg, "Network.loadingFailed") {
        return true;
    }
    let linkish = ["Page.frameRequestedNavigation", "Network.requestWillBeSent", "Target.targetCreated", "Target.targetInfoChanged"].iter().any(|m| has_method(msg, m));
    let needle = format!("{scheme}:");
    linkish && msg.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// A navigation to the hand-off scheme that Chrome was asked for, with the main-frame document that was committed when it was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    /// The origin of the main frame's committed document at that point of the event stream.
    pub origin: String,
    /// Asked for by the main frame (not a child frame, and for a pop-up: opened by the main frame).
    pub main: bool,
    /// How it reached Chrome: a navigation, a redirect of the main frame's request, or a new window.
    pub via: Arrival,
}

/// What Chrome's events say, kept in the order they came and in constant memory.
pub struct Watch {
    prefix: String,
    /// The main frame's committed document's origin and the main frame's id, from `Page.frameNavigated`.
    pub doc_origin: String,
    main_frame: String,
    main_target: String,
    seen_nav: bool,
    pub links: VecDeque<Link>,
    /// New windows whose address is the link: closed by the browser, so Chrome never acts on them.
    popups: Vec<String>,
    pub cert_error: bool,
}

impl Watch {
    pub fn new(scheme: &str) -> Watch {
        Watch { prefix: format!("{scheme}:"), doc_origin: String::new(), main_frame: String::new(), main_target: String::new(), seen_nav: false, links: VecDeque::new(), popups: Vec::new(), cert_error: false }
    }

    fn link(&mut self, url: &str, main: bool, via: Arrival) {
        if !url.starts_with(&self.prefix) {
            return;
        }
        if self.links.len() >= MAX_LINKS {
            self.links.pop_front();
        }
        self.links.push_back(Link { url: url.chars().take(MAX_LINK).collect(), origin: self.doc_origin.clone(), main, via });
    }

    /// Takes one event, in arrival order.
    pub fn event(&mut self, e: &Json) {
        let Some(method) = e.get("method").and_then(Json::as_str) else { return };
        let p = e.get("params");
        let text = |o: Option<&Json>, k: &str| o.and_then(|x| x.get(k)).and_then(Json::as_str).map(str::to_string);
        match method {
            "Page.frameNavigated" => {
                let f = p.and_then(|p| p.get("frame"));
                if f.is_some_and(|f| f.get("parentId").is_none()) {
                    if let (Some(id), Some(origin)) = (text(f, "id"), text(f, "securityOrigin")) {
                        self.main_frame = id;
                        self.doc_origin = origin;
                        self.seen_nav = true;
                    }
                }
            }
            "Page.frameRequestedNavigation" => {
                if let (Some(frame), Some(url)) = (text(p, "frameId"), text(p, "url")) {
                    let main = frame == self.main_frame;
                    self.link(&url, main, Arrival::Direct);
                }
            }
            "Network.requestWillBeSent" => {
                if let Some(url) = text(p.and_then(|p| p.get("request")), "url") {
                    let main = text(p, "frameId").is_some_and(|f| f == self.main_frame);
                    let via = if p.is_some_and(|p| p.get("redirectResponse").is_some()) { Arrival::Redirect } else { Arrival::Direct };
                    self.link(&url, main, via);
                }
            }
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let ti = p.and_then(|p| p.get("targetInfo"));
                if let (Some(url), Some(id)) = (text(ti, "url"), text(ti, "targetId")) {
                    if id != self.main_target && text(ti, "type").is_some_and(|t| t == "page") && url.starts_with(&self.prefix) {
                        let main = text(ti, "openerFrameId").is_some_and(|f| f == self.main_frame);
                        self.link(&url, main, Arrival::NewTarget);
                        if self.popups.len() < MAX_LINKS {
                            self.popups.push(id);
                        }
                    }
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
    /// hand-off link's: only events that name it are kept besides the ones about the main frame and certificates.
    pub fn new(mut input: impl Read + Send + 'static, output: impl Write + Send + 'static, scheme: &str) -> Cdp {
        let (tx, rx) = sync_channel(CHANNEL_DEPTH);
        let want = scheme.to_string();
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
                    // a main-frame navigation is never dropped nor skipped, however large: it tells where the main frame is, and a stale answer
                    // would let a link from another origin count as the portal's
                    let nav = has_method(msg, "Page.frameNavigated");
                    if !response && !nav && (msg.len() > MAX_EVENT || !wanted_event(msg, &want)) {
                        continue; // an event nobody reads: dropped unparsed
                    }
                    let parsed = std::str::from_utf8(msg).map_err(|_| "Chrome sent text that is not UTF-8".to_string()).and_then(json::parse);
                    match parsed {
                        Ok(j) => {
                            // fallback: the receiver is gone once the browser is closed; the reader then ends
                            if tx.send(Ok(j)).is_err() {
                                return;
                            }
                        }
                        // a response or a navigation that cannot be read is an error; another event that cannot be read (a lone surrogate in a
                        // page's text, say) is dropped
                        Err(e) if response || nav => {
                            // fallback: the receiver may be gone at the end; the error is sent when it is not
                            let _ = tx.send(Err(e));
                            return;
                        }
                        // fallback: an event nobody can read is dropped, as the ones nobody wants are
                        Err(_) => {}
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

    /// Blocks until the pipe ends (Chrome exited, or closed it).
    pub fn wait_end(&mut self) {
        while self.rx.recv().is_ok_and(|m| m.is_ok()) {} // fallback: any end of the pipe, error or not, is the end this waits for
    }
}

/// The JavaScript helpers every script starts with. `vis(e)`: the element takes room on the page and is not hidden (a `position:fixed`
/// element has no `offsetParent`, so that is not used). `all(sel, root, frames)`: matches in the document and in every open shadow root
/// (closed ones cannot be seen), and, when `frames` is true, in every same-origin iframe (a cross-origin one cannot be read from here).
const PRELUDE: &str = "const vis = e => { const w = e.ownerDocument.defaultView; if (!w) return false; const s = w.getComputedStyle(e); return e.getClientRects().length > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };\
 const all = (sel, root = document, frames = false) => { let out = [...root.querySelectorAll(sel)]; for (const h of root.querySelectorAll('*')) { if (h.shadowRoot) out = out.concat(all(sel, h.shadowRoot, frames)); if (frames && (h.localName === 'iframe' || h.localName === 'frame')) { let d = null; try { d = h.contentDocument; } catch (e) {} if (d) out = out.concat(all(sel, d, frames)); } } return out; };";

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

pub struct CdpBrowser<P: ChromeProc> {
    cdp: Cdp,
    proc: P,
    session: String,
    /// `CLOSE_WAIT`; a test shortens it.
    pub close_wait: Duration,
    /// `CALL_WAIT`; a test shortens it.
    pub call_wait: Duration,
    /// When the run's time (`vpn::RUN_LIMIT`, from the worker's start) is used up: no call waits past it.
    pub deadline: Instant,
    /// Scripts whose page changed under them (counted, and looked at again by the caller).
    lost: u32,
}

impl<P: ChromeProc> CdpBrowser<P> {
    /// Finds Chrome's first page, attaches to it and turns on its page, network and target events. `left` is what is left of the run's time.
    pub fn connect(cdp: Cdp, proc: P, left: Duration) -> Result<CdpBrowser<P>, String> {
        let mut b = CdpBrowser { cdp, proc, session: String::new(), close_wait: CLOSE_WAIT, call_wait: CALL_WAIT, deadline: Instant::now() + left, lost: 0 };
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
        b.cdp.watch.main_target = target.clone();
        let r = b.call_browser("Target.attachToTarget", Json::Obj(vec![("targetId".into(), Json::str(&target)), ("flatten".into(), Json::Bool(true))]))?;
        b.session = r.get("sessionId").and_then(Json::as_str).ok_or("Target.attachToTarget: the answer has no sessionId")?.to_string();
        b.call("Page.enable", Json::Obj(vec![]))?;
        b.call("Network.enable", Json::Obj(vec![]))?;
        b.call_browser("Target.setDiscoverTargets", Json::Obj(vec![("discover".into(), Json::Bool(true))]))?;
        let (id, origin) = b.frame()?;
        if !b.cdp.watch.seen_nav {
            b.cdp.watch.main_frame = id;
            b.cdp.watch.doc_origin = origin;
        }
        Ok(b)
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
        let r = self.call("Page.getFrameTree", Json::Obj(vec![]))?;
        let f = r.get("frameTree").and_then(|t| t.get("frame")).ok_or("Page.getFrameTree: the answer has no frame")?;
        let id = f.get("id").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no id")?.to_string();
        let origin = f.get("securityOrigin").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no origin")?.to_string();
        Ok((id, origin))
    }

    /// Runs a script in an isolated world of the main frame; it must give true or false. `None`: the page navigated between the world
    /// being made and the script running (Chrome's -32000 or a lost context); that is counted, and the caller looks again.
    fn eval_bool(&mut self, body: &str) -> Result<Option<bool>, String> {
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
        r.get("result").and_then(|x| x.get("value")).and_then(Json::as_bool).map(Some).ok_or_else(|| "Runtime.evaluate: the answer is not true or false".to_string())
    }

    fn lose(&mut self) -> Option<bool> {
        self.lost += 1;
        None
    }

    /// A look at the page: a lost context counts as "not seen now" (counted; the caller looks again at its next poll).
    fn look(&mut self, body: &str) -> Result<bool, String> {
        match self.eval_bool(body)? {
            Some(v) => Ok(v),
            None => Ok(false), // fallback: a page that changed under the look is counted and looked at again
        }
    }

    /// Takes in what Chrome has sent: the events go to the watch in their order.
    fn digest(&mut self) -> Result<(), String> {
        self.cdp.pump()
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

    fn main_origin(&mut self) -> Result<String, String> {
        Ok(self.frame()?.1)
    }

    fn password_visible(&mut self) -> Result<bool, String> {
        self.look(PASSWORD_SCRIPT)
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

    fn forget_navigations(&mut self) -> Result<(), String> {
        self.digest()?;
        self.cdp.watch.links.clear();
        Ok(())
    }

    fn handoff_url(&mut self, origin: &str) -> Result<Option<Caught>, String> {
        self.digest()?;
        // a window opened with the link is closed whatever happens to the link, so that Chrome never acts on it
        let popups = std::mem::take(&mut self.cdp.watch.popups);
        for id in popups {
            // fallback: the window may be gone already; the link in it is judged all the same
            let _ = self.call_browser("Target.closeTarget", Json::Obj(vec![("targetId".into(), Json::str(&id))]));
        }
        // each link is judged by the main-frame document committed before it in the event stream, never by where the page is now
        let taken = self.cdp.watch.links.iter().find(|l| l.main && l.origin == origin).map(|l| Caught { url: l.url.clone(), how: l.via });
        self.cdp.watch.links.clear();
        let Some(url) = taken else { return Ok(None) };
        // Chrome's own navigation to the link is cancelled, so that only the helper hands it over
        self.call("Page.stopLoading", Json::Obj(vec![])).map_err(|_| "Chrome's own navigation to the link could not be stopped".to_string())?;
        self.call("Page.navigate", Json::Obj(vec![("url".into(), Json::str("about:blank"))])).map_err(|_| "Chrome's own navigation to the link could not be cancelled".to_string())?;
        Ok(Some(url))
    }

    fn security_fault(&mut self) -> Result<bool, String> {
        self.digest()?;
        Ok(self.cdp.watch.cert_error)
    }

    fn close(&mut self) -> Result<(), String> {
        // Browser.close answers, then Chrome exits. Whatever goes wrong, a Chrome that is still there is ended by its own handle. It gets
        // what is left of the run's time, and at least a short grace, so that the run's end does not leave Chrome behind.
        let wait = self.close_wait.min(self.deadline.saturating_duration_since(Instant::now()).max(CLOSE_GRACE));
        let asked = self.cdp.call_within("Browser.close", Json::Obj(vec![]), None, wait).map(|_| ());
        let start = Instant::now();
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

    fn wait_closed(&mut self) {
        self.cdp.wait_end();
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
    }

    /// What the fake page shows and does.
    #[derive(Clone)]
    pub struct FakePage {
        pub password: bool,
        pub buttons: Vec<String>,
        pub origin: String,
        pub main_frame: String,
        /// The frame the navigation event names when a button is pressed.
        pub nav_frame: String,
        /// The text of a page exception returned by every script (None: scripts work).
        pub exception: Option<String>,
        /// Browser.close gets no answer and Chrome does not end.
        pub mute_close: bool,
        /// Events of no interest sent before each answer, and their size.
        pub flood: usize,
        pub nav_url: String,
        /// When set, these events are sent when a button is pressed, in this order, instead of the one navigation event.
        pub press_events: Vec<Json>,
        /// How long `Page.navigate` takes to answer.
        pub navigate_delay: Duration,
        /// The next this many `Runtime.evaluate` calls find the page changed (Chrome's -32000).
        pub lose_evals: u32,
    }

    impl FakePage {
        pub fn new(pw: bool, buttons: &[&str]) -> FakePage {
            FakePage { password: pw, buttons: buttons.iter().map(|s| s.to_string()).collect(), origin: "https://portal.test".into(), main_frame: "MAIN".into(), nav_frame: "MAIN".into(), exception: None, mute_close: false, flood: 0, nav_url: "f5-vpn-test://h/?x".into(), press_events: Vec::new(), navigate_delay: Duration::ZERO, lose_evals: 0 }
        }
    }

    pub type Rig = (CdpBrowser<FakeProc>, Arc<Mutex<Vec<String>>>, Arc<Mutex<bool>>, Arc<Mutex<FakePage>>);

    /// A fake Chrome: answers by method, keeps what it was asked, and sends a navigation event when a button is pressed.
    pub fn fake_chrome(page: Arc<Mutex<FakePage>>, asked: Arc<Mutex<Vec<String>>>, alive: Arc<Mutex<bool>>) -> (Cdp, FakeProc) {
        let (to_chrome, chrome_in) = std::sync::mpsc::channel::<Vec<u8>>();
        let (from_chrome, chrome_out) = std::sync::mpsc::channel::<Vec<u8>>();
        let alive2 = alive.clone();
        std::thread::spawn(move || {
            let mut r = PipeR(chrome_in, Vec::new());
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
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
                    asked.lock().unwrap().push(format!("{method} {}", params.write()));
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
                        "Runtime.evaluate" => {
                            let e = params.get("expression").unwrap().as_str().unwrap().to_string();
                            if let Some(t) = &pg.exception {
                                Json::Obj(vec![("exceptionDetails".into(), Json::Obj(vec![("text".into(), Json::str(t)), ("exception".into(), Json::Obj(vec![("description".into(), Json::str(t))]))]))])
                            } else {
                                let v = if e.contains("current-password") {
                                    pg.password
                                } else {
                                    let origin_ok = !e.contains("location.origin === ") || e.contains(&format!("location.origin === {}", Json::str(&pg.origin).write()));
                                    let wanted: Vec<&String> = pg.buttons.iter().filter(|t| e.contains(&Json::str(t).write())).collect();
                                    let pressing = e.contains("b.click()");
                                    if origin_ok && pressing && !wanted.is_empty() {
                                        if pg.press_events.is_empty() {
                                            send(Json::Obj(vec![
                                                ("method".into(), Json::str("Page.frameRequestedNavigation")),
                                                ("params".into(), Json::Obj(vec![("url".into(), Json::str(&pg.nav_url)), ("frameId".into(), Json::str(&pg.nav_frame)), ("reason".into(), Json::str("scriptInitiated"))])),
                                                ("sessionId".into(), Json::str("S1")),
                                            ]));
                                        }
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
        (CdpBrowser::connect(cdp, proc, Duration::from_secs(300)).unwrap(), asked, alive, page)
    }

    const ORIGIN: &str = "https://portal.test";

    fn poll_link(b: &mut CdpBrowser<FakeProc>) -> Option<String> {
        for _ in 0..50 {
            if let Some(u) = b.handoff_url(ORIGIN).unwrap() {
                return Some(u.url);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn looks_presses_and_catches_the_handoff_from_the_main_frame() {
        let (mut b, asked, alive, _) = rig(FakePage::new(false, &["Tunnel"]));
        assert!(!b.password_visible().unwrap());
        assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        assert!(!b.button_visible("Other", ORIGIN).unwrap());
        b.forget_navigations().unwrap();
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        assert_eq!(poll_link(&mut b).as_deref(), Some("f5-vpn-test://h/?x"));
        assert_eq!(b.handoff_url(ORIGIN).unwrap(), None, "a hand-off URL is taken once");
        b.close().unwrap();
        assert!(!*alive.lock().unwrap());
        let asked = asked.lock().unwrap();
        assert!(asked.iter().any(|a| a.starts_with("Page.enable")));
        assert!(asked.iter().all(|a| !a.contains("Input.") && !a.contains("insertText")), "nothing is typed: {asked:?}");
    }

    /// Fault 1: Chrome's own navigation to the link is cancelled when the helper takes the link.
    #[test]
    fn taking_the_link_cancels_chromes_own_navigation_to_it() {
        let (mut b, asked, _, _) = rig(FakePage::new(false, &["Tunnel"]));
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        assert!(poll_link(&mut b).is_some());
        let asked = asked.lock().unwrap();
        let stop = asked.iter().position(|a| a.starts_with("Page.stopLoading")).expect("stopLoading");
        let blank = asked.iter().position(|a| a.contains("Page.navigate") && a.contains("about:blank")).expect("about:blank");
        assert!(stop < blank);
    }

    /// Fault 2: a link from another frame, or while the main frame is on another origin, is not taken.
    #[test]
    fn a_link_from_an_iframe_or_another_origin_is_not_taken() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.nav_frame = "CHILD".into();
        let (mut b, asked, _, _) = rig(p);
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.handoff_url(ORIGIN).unwrap(), None, "a child frame's link");
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")));

    }

    /// Fault 2: a press on another origin does nothing, checked inside the script itself.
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

    /// Fault 3: scripts run in an isolated world, and a page's exception text is never repeated.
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

    /// Fault 5: a flood of events does not grow the queue or kill the pipe; a lone surrogate in an event is dropped, not fatal.
    #[test]
    fn an_event_flood_is_dropped_and_the_pipe_survives() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.flood = 20;
        let (mut b, _, _, _) = rig(p);
        for _ in 0..5 {
            assert!(b.button_visible("Tunnel", ORIGIN).unwrap());
        }
        assert!(b.cdp.watch.links.len() <= MAX_LINKS, "{} links kept", b.cdp.watch.links.len());
        assert_eq!(b.press("Tunnel", ORIGIN).unwrap(), Press::Pressed);
        assert!(poll_link(&mut b).is_some(), "the link still arrives through the flood");
    }

    #[test]
    fn a_navigation_to_another_scheme_is_not_the_handoff() {
        let mut p = FakePage::new(false, &["A"]);
        p.nav_url = "https://example.invalid/".into();
        let (mut b, _, _, _) = rig(p);
        assert_eq!(b.press("A", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.handoff_url(ORIGIN).unwrap(), None);
    }

    /// Fault 7: a certificate error on any load is seen.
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

    /// Fault 5: a Chrome that does not answer Browser.close, or does not end, is ended by its handle.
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

    // ---- spec_vpn_fix2.md ----

    const LINK: &str = "f5-vpn-test://vpn.test/?server=vpn.test";

    fn ev(method: &str, params: Json) -> Json {
        Json::Obj(vec![("method".into(), Json::str(method)), ("params".into(), params), ("sessionId".into(), Json::str("S1"))])
    }

    fn navigated(origin: &str) -> Json {
        ev("Page.frameNavigated", Json::Obj(vec![("frame".into(), Json::Obj(vec![("id".into(), Json::str("MAIN")), ("securityOrigin".into(), Json::str(origin)), ("url".into(), Json::str("https://x.test/"))]))]))
    }

    fn requested(url: &str, frame: &str) -> Json {
        ev("Page.frameRequestedNavigation", Json::Obj(vec![("url".into(), Json::str(url)), ("frameId".into(), Json::str(frame)), ("reason".into(), Json::str("scriptInitiated"))]))
    }

    fn request_sent(url: &str, frame: &str) -> Json {
        ev("Network.requestWillBeSent", Json::Obj(vec![("requestId".into(), Json::str("R1")), ("frameId".into(), Json::str(frame)), ("request".into(), Json::Obj(vec![("url".into(), Json::str(url))])), ("redirectResponse".into(), Json::Obj(vec![("status".into(), Json::int(302))]))]))
    }

    fn window(id: &str, url: &str, opener: &str) -> Json {
        Json::Obj(vec![
            ("method".into(), Json::str("Target.targetCreated")),
            ("params".into(), Json::Obj(vec![("targetInfo".into(), Json::Obj(vec![("targetId".into(), Json::str(id)), ("type".into(), Json::str("page")), ("url".into(), Json::str(url)), ("openerFrameId".into(), Json::str(opener))]))])),
        ])
    }

    /// A rig whose button press makes Chrome send exactly these events.
    fn rig_with(events: Vec<Json>) -> Rig {
        let mut p = FakePage::new(false, &["Start"]);
        p.press_events = events;
        rig(p)
    }

    fn press_and_poll(b: &mut CdpBrowser<FakeProc>) -> Option<String> {
        assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
        std::thread::sleep(Duration::from_millis(150));
        b.handoff_url(ORIGIN).unwrap().map(|c| c.url)
    }

    /// Fault 1 (review 2): the page goes to another origin, asks for the link there, and is back on the portal within 20 ms. The poll
    /// then finds the portal, but the link was asked for by the other origin's document and is refused.
    #[test]
    fn a_link_asked_for_on_another_origin_in_a_quick_round_trip_is_refused() {
        let (mut b, asked, _, _) = rig_with(vec![navigated("https://evil.test"), requested(LINK, "MAIN"), navigated(ORIGIN)]);
        assert_eq!(b.main_origin().unwrap(), ORIGIN, "the poll sees the portal again");
        assert_eq!(press_and_poll(&mut b), None, "the link came from the other origin's document");
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")));
        // the same events without the round trip: taken
        let (mut b, _, _, _) = rig_with(vec![navigated(ORIGIN), requested(LINK, "MAIN")]);
        assert_eq!(press_and_poll(&mut b).as_deref(), Some(LINK));
    }

    /// Fault 9: a link that arrives as a redirect of the main frame's request is judged by the same rules.
    #[test]
    fn a_link_by_redirect_is_taken_from_the_portal_and_refused_from_another_origin() {
        let (mut b, _, _, _) = rig_with(vec![request_sent(LINK, "MAIN")]);
        assert_eq!(press_and_poll(&mut b).as_deref(), Some(LINK));
        let (mut b, _, _, _) = rig_with(vec![navigated("https://evil.test"), request_sent(LINK, "MAIN"), navigated(ORIGIN)]);
        assert_eq!(press_and_poll(&mut b), None);
        let (mut b, _, _, _) = rig_with(vec![request_sent(LINK, "CHILD")]);
        assert_eq!(press_and_poll(&mut b), None, "a request of a child frame");
    }

    /// Fault 9: a link that arrives in a new window the main frame opened is judged the same way, and the window is closed either way.
    #[test]
    fn a_link_in_a_new_window_is_judged_like_any_link_and_the_window_is_closed() {
        let (mut b, asked, _, _) = rig_with(vec![window("P1", LINK, "MAIN")]);
        assert_eq!(press_and_poll(&mut b).as_deref(), Some(LINK));
        assert!(asked.lock().unwrap().iter().any(|a| a.starts_with("Target.closeTarget") && a.contains("P1")), "the window is closed");
        let (mut b, asked, _, _) = rig_with(vec![navigated("https://evil.test"), window("P2", LINK, "MAIN"), navigated(ORIGIN)]);
        assert_eq!(press_and_poll(&mut b), None, "opened from another origin");
        assert!(asked.lock().unwrap().iter().any(|a| a.starts_with("Target.closeTarget") && a.contains("P2")), "closed all the same");
        let (mut b, _, _, _) = rig_with(vec![window("P3", LINK, "CHILD")]);
        assert_eq!(press_and_poll(&mut b), None, "opened by a child frame");
        let (mut b, asked, _, _) = rig_with(vec![window("P4", "about:blank", "MAIN")]);
        assert_eq!(press_and_poll(&mut b), None);
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Target.closeTarget")), "a window with another address is left alone");
    }

    /// Fault 1: a main-frame navigation that cannot be read, or is huge, is never skipped (a stale origin would let a link through).
    #[test]
    fn a_navigation_event_is_never_dropped_unread() {
        let (to_chrome, _chrome_in) = std::sync::mpsc::channel::<Vec<u8>>();
        let (from_chrome, chrome_out) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut cdp = Cdp::new(PipeR(chrome_out, Vec::new()), PipeW(to_chrome), "f5-vpn-test");
        // 300 KB URL, over the size an ordinary event may have: still read
        let big = format!("{{\"method\":\"Page.frameNavigated\",\"params\":{{\"frame\":{{\"id\":\"M\",\"securityOrigin\":\"https://evil.test\",\"url\":\"https://evil.test/{}\"}}}}}}", "A".repeat(300_000));
        let mut raw = big.into_bytes();
        raw.push(0);
        from_chrome.send(raw).unwrap();
        let t = Instant::now();
        while cdp.watch.doc_origin != "https://evil.test" {
            cdp.pump().unwrap();
            assert!(t.elapsed() < Duration::from_secs(5), "the large navigation was not read");
            std::thread::sleep(Duration::from_millis(10));
        }
        // one that cannot be read (a lone surrogate): the run ends, it is not skipped
        let mut raw = br#"{"method":"Page.frameNavigated","params":{"frame":{"id":"M","securityOrigin":"\ud800"}}}"#.to_vec();
        raw.push(0);
        from_chrome.send(raw).unwrap();
        let t = Instant::now();
        let e = loop {
            if let Err(e) = cdp.pump() {
                break e;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "an unreadable navigation was skipped");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!e.is_empty());
    }

    /// Fault 3: a page that changed under a script is counted and looked at again, never an error and never a blind repeat.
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

    /// Fault 5: the password detector's script.
    #[test]
    fn the_password_detector_takes_any_case_current_password_and_same_origin_iframes() {
        assert!(PASSWORD_SCRIPT.contains("[type=\"password\" i]"), "{PASSWORD_SCRIPT}");
        assert!(PASSWORD_SCRIPT.contains("autocomplete~=\"current-password\" i"));
        assert!(PASSWORD_SCRIPT.contains("document, true"), "iframes are searched");
        assert!(PRELUDE.contains("contentDocument") && PRELUDE.contains("localName === 'iframe'"));
        assert!(!find_button("x").contains("true)"), "buttons are not looked for in iframes");
    }

    /// Fault 4: a page that takes longer than one call's 10 s still loads: the navigation gets what is left of the run.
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

    /// Fault 7: no call waits past the end of the run, and a close gets only a short grace then.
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

    /// Fault 7: the browser is launched with the run's remaining time as its deadline.
    #[test]
    fn connect_takes_the_runs_remaining_time_as_the_deadline() {
        let (b, _, _, _) = rig(FakePage::new(false, &[]));
        let left = b.deadline.saturating_duration_since(Instant::now());
        assert!(left > Duration::from_secs(290) && left <= Duration::from_secs(300), "{left:?}");
    }

    /// spec_vpn_inspect.md: how the link arrived is kept (`direct`, `redirect`, `new_target`).
    #[test]
    fn how_the_link_arrived_is_told() {
        for (events, how) in [(vec![requested(LINK, "MAIN")], Arrival::Direct), (vec![request_sent(LINK, "MAIN")], Arrival::Redirect), (vec![window("P1", LINK, "MAIN")], Arrival::NewTarget)] {
            let (mut b, _, _, _) = rig_with(events);
            assert_eq!(b.press("Start", ORIGIN).unwrap(), Press::Pressed);
            std::thread::sleep(Duration::from_millis(150));
            let c = b.handoff_url(ORIGIN).unwrap().expect("a link");
            assert_eq!(c.how, how);
            assert!(!format!("{c:?}").contains("vpn.test"), "Debug shows no text of the link");
        }
    }
}
