//! Chrome DevTools over a pipe (`--remote-debugging-pipe`): JSON messages, each ended by a NUL byte, written to Chrome's fd 3 and read from
//! its fd 4. This module knows nothing of Windows: it works on any `Read` and `Write`, so a fake Chrome tests it on Linux. `CdpBrowser`
//! is the `vpn::Browser` the worker drives. It reads no field's value and types into nothing: it looks for a visible password field,
//! looks for a visible button by its text, clicks it, and watches the navigations Chrome is asked for.
//!
//! The page is hostile (spec_vpn_fix1.md). So: every script runs in an isolated world (the page's overrides of built-ins cannot reach it);
//! the main frame's origin is read from Chrome (`Page.getFrameTree`), not from the page, and checked again inside each press; every error
//! text here is fixed or made of Chrome's own codes, never a page's exception, value, title or URL; Chrome's events are filtered before they
//! are parsed, so a page that floods them cannot grow this program's memory.

use crate::json::{self, Json};
use crate::vpn::Browser;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long one DevTools call may take.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// How long Chrome has, after `Browser.close`, to answer and end before the helper ends the process it started.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// How long Chrome has to show its first page after it starts.
const TARGET_WAIT: Duration = Duration::from_secs(15);
/// The largest message read from Chrome; a larger one ends the run.
const MAX_MESSAGE: usize = 16 << 20;
/// Events kept at most (the oldest go first).
const MAX_EVENTS: usize = 256;
/// A link longer than this is stored cut at this length, which the link check then refuses.
const MAX_LINK: usize = 2049;

/// The Chrome process the worker started: ended by its own handle, never by a name.
pub trait ChromeProc: Send {
    /// Whether the process still runs.
    fn alive(&mut self) -> Result<bool, String>;
    /// Ends the process this helper started (its handle, so no other process can be hit).
    fn terminate(&mut self) -> Result<(), String>;
    fn pid(&self) -> u32;
}

/// The events worth keeping: a requested navigation, and a failed load (for certificate errors). Everything else Chrome sends is dropped
/// before it is parsed.
fn wanted_event(msg: &[u8]) -> bool {
    let head = &msg[..msg.len().min(256)];
    [&b"\"method\":\"Page.frameRequestedNavigation\""[..], &b"\"method\":\"Network.loadingFailed\""[..]].iter().any(|p| head.windows(p.len()).any(|w| w == *p))
}

pub struct Cdp {
    out: Box<dyn Write + Send>,
    rx: Receiver<Result<Json, String>>,
    next: i64,
    events: VecDeque<Json>,
}

impl Cdp {
    /// `input` is Chrome's output (its fd 4), `output` goes to Chrome's input (fd 3). A thread reads `input` until it ends.
    pub fn new(mut input: impl Read + Send + 'static, output: impl Write + Send + 'static) -> Cdp {
        let (tx, rx) = channel();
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
                    if !response && !wanted_event(msg) {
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
                        // a response that cannot be read is an error; an event that cannot be read (a lone surrogate in a page's text, say) is dropped
                        Err(e) if response => {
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
        Cdp { out: Box::new(output), rx, next: 0, events: VecDeque::new() }
    }

    fn keep(&mut self, m: Json) {
        if m.get("method").is_some() {
            if self.events.len() >= MAX_EVENTS {
                self.events.pop_front();
            }
            self.events.push_back(m);
        }
    }

    /// One call and its answer; messages that arrive meanwhile and are not the answer are kept as events.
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
                    // only the error's code, a number: its message may quote the page
                    return Err(match e.get("code").and_then(Json::as_i64) {
                        Some(c) => format!("{method}: Chrome answered with error code {c}"),
                        None => format!("{method}: Chrome answered with an error"),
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

    pub fn take_events(&mut self) -> Vec<Json> {
        self.events.drain(..).collect()
    }

    /// Blocks until the pipe ends (Chrome exited, or closed it).
    pub fn wait_end(&mut self) {
        while self.rx.recv().is_ok_and(|m| m.is_ok()) {} // fallback: any end of the pipe, error or not, is the end this waits for
    }
}

/// The JavaScript helpers every script starts with. `vis(e)`: the element takes room on the page and is not hidden (a `position:fixed`
/// element has no `offsetParent`, so that is not used). `all(sel)`: matches in the document and in every open shadow root (closed ones
/// cannot be seen).
const PRELUDE: &str = "const vis = e => { const s = getComputedStyle(e); return e.getClientRects().length > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };\
 const all = (sel, root = document) => { let out = [...root.querySelectorAll(sel)]; for (const h of root.querySelectorAll('*')) if (h.shadowRoot) out = out.concat(all(sel, h.shadowRoot)); return out; };";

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
    /// Requested navigations seen: (frame id, URL cut at `MAX_LINK`).
    navs: VecDeque<(String, String)>,
    cert_error: bool,
}

impl<P: ChromeProc> CdpBrowser<P> {
    /// Finds Chrome's first page, attaches to it and turns on its page and network events.
    pub fn connect(mut cdp: Cdp, proc: P) -> Result<CdpBrowser<P>, String> {
        let start = Instant::now();
        let target = loop {
            let r = cdp.call("Target.getTargets", Json::Obj(vec![]), None)?;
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
        let r = cdp.call("Target.attachToTarget", Json::Obj(vec![("targetId".into(), Json::str(&target)), ("flatten".into(), Json::Bool(true))]), None)?;
        let session = r.get("sessionId").and_then(Json::as_str).ok_or("Target.attachToTarget: the answer has no sessionId")?.to_string();
        cdp.call("Page.enable", Json::Obj(vec![]), Some(&session))?;
        cdp.call("Network.enable", Json::Obj(vec![]), Some(&session))?;
        Ok(CdpBrowser { cdp, proc, session, close_wait: CLOSE_WAIT, navs: VecDeque::new(), cert_error: false })
    }

    /// The main frame's id and origin, as Chrome knows them.
    fn frame(&mut self) -> Result<(String, String), String> {
        let r = self.cdp.call("Page.getFrameTree", Json::Obj(vec![]), Some(&self.session))?;
        let f = r.get("frameTree").and_then(|t| t.get("frame")).ok_or("Page.getFrameTree: the answer has no frame")?;
        let id = f.get("id").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no id")?.to_string();
        let origin = f.get("securityOrigin").and_then(Json::as_str).ok_or("Page.getFrameTree: the frame has no origin")?.to_string();
        Ok((id, origin))
    }

    /// Runs a script in an isolated world of the main frame; it must give true or false.
    fn eval_bool(&mut self, body: &str) -> Result<bool, String> {
        let (frame, _) = self.frame()?;
        let w = self.cdp.call("Page.createIsolatedWorld", Json::Obj(vec![("frameId".into(), Json::str(&frame)), ("worldName".into(), Json::str("workstation-helper")), ("grantUniveralAccess".into(), Json::Bool(false))]), Some(&self.session))?;
        let ctx = w.get("executionContextId").and_then(Json::as_i64).ok_or("Page.createIsolatedWorld: the answer has no context")?;
        let expression = format!("(() => {{ {PRELUDE} return {body}; }})()");
        let r = self.cdp.call(
            "Runtime.evaluate",
            Json::Obj(vec![("expression".into(), Json::str(&expression)), ("contextId".into(), Json::int(ctx)), ("returnByValue".into(), Json::Bool(true))]),
            Some(&self.session),
        )?;
        if r.get("exceptionDetails").is_some() {
            return Err("Runtime.evaluate: the page check could not run".into());
        }
        r.get("result").and_then(|x| x.get("value")).and_then(Json::as_bool).ok_or_else(|| "Runtime.evaluate: the answer is not true or false".to_string())
    }

    /// Takes in what Chrome has sent: requested navigations are kept, a failed load with a certificate error is remembered.
    fn digest(&mut self) -> Result<(), String> {
        self.cdp.pump()?;
        for e in self.cdp.take_events() {
            let p = e.get("params");
            match e.get("method").and_then(Json::as_str) {
                Some("Page.frameRequestedNavigation") => {
                    let frame = p.and_then(|p| p.get("frameId")).and_then(Json::as_str);
                    let url = p.and_then(|p| p.get("url")).and_then(Json::as_str);
                    if let (Some(f), Some(u)) = (frame, url) {
                        if self.navs.len() >= MAX_EVENTS {
                            self.navs.pop_front();
                        }
                        self.navs.push_back((f.to_string(), u.chars().take(MAX_LINK).collect()));
                    }
                }
                Some("Network.loadingFailed") if p.and_then(|p| p.get("errorText")).and_then(Json::as_str).is_some_and(|t| t.contains("ERR_CERT")) => {
                    self.cert_error = true;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl<P: ChromeProc> Browser for CdpBrowser<P> {
    fn navigate(&mut self, url: &str) -> Result<(), String> {
        let r = self.cdp.call("Page.navigate", Json::Obj(vec![("url".into(), Json::str(url))]), Some(&self.session))?;
        match r.get("errorText").and_then(Json::as_str) {
            Some(e) if e.contains("ERR_CERT") => {
                self.cert_error = true;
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
        self.eval_bool("all('input[type=password]').some(vis)")
    }

    fn button_visible(&mut self, text: &str, origin: &str) -> Result<bool, String> {
        self.eval_bool(&format!("{} && !!({})", origin_is(origin), find_button(text)))
    }

    fn press(&mut self, text: &str, origin: &str) -> Result<bool, String> {
        self.eval_bool(&format!("(() => {{ if (!({})) return false; const b = {}; if (!b) return false; b.click(); return true; }})()", origin_is(origin), find_button(text)))
    }

    fn forget_navigations(&mut self) -> Result<(), String> {
        self.digest()?;
        self.navs.clear();
        Ok(())
    }

    fn handoff_url(&mut self, scheme: &str, origin: &str) -> Result<Option<String>, String> {
        self.digest()?;
        let prefix = format!("{scheme}:");
        let Some(i) = self.navs.iter().position(|(_, u)| u.starts_with(&prefix)) else { return Ok(None) };
        let Some((frame, url)) = self.navs.remove(i) else { return Ok(None) };
        let (main, now) = self.frame()?;
        if frame != main || now != origin {
            return Ok(None); // a link from another frame, or while the main frame is not on the portal: not taken
        }
        // Chrome's own navigation to the link is cancelled, so that only the helper hands it over
        self.cdp.call("Page.stopLoading", Json::Obj(vec![]), Some(&self.session)).map_err(|_| "Chrome's own navigation to the link could not be stopped".to_string())?;
        self.cdp.call("Page.navigate", Json::Obj(vec![("url".into(), Json::str("about:blank"))]), Some(&self.session)).map_err(|_| "Chrome's own navigation to the link could not be cancelled".to_string())?;
        Ok(Some(url))
    }

    fn security_fault(&mut self) -> Result<bool, String> {
        self.digest()?;
        Ok(self.cert_error)
    }

    fn close(&mut self) -> Result<(), String> {
        // Browser.close answers, then Chrome exits. Whatever goes wrong, a Chrome that is still there is ended by its own handle.
        let asked = self.cdp.call_within("Browser.close", Json::Obj(vec![]), None, self.close_wait).map(|_| ());
        let start = Instant::now();
        let ended = loop {
            if !self.proc.alive()? {
                break true;
            }
            if start.elapsed() > self.close_wait {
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
    }

    impl FakePage {
        pub fn new(pw: bool, buttons: &[&str]) -> FakePage {
            FakePage { password: pw, buttons: buttons.iter().map(|s| s.to_string()).collect(), origin: "https://portal.test".into(), main_frame: "MAIN".into(), nav_frame: "MAIN".into(), exception: None, mute_close: false, flood: 0, nav_url: "f5-vpn-test://h/?x".into() }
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
                                let v = if e.contains("type=password") {
                                    pg.password
                                } else {
                                    let origin_ok = !e.contains("location.origin === ") || e.contains(&format!("location.origin === {}", Json::str(&pg.origin).write()));
                                    let wanted: Vec<&String> = pg.buttons.iter().filter(|t| e.contains(&Json::str(t).write())).collect();
                                    let pressing = e.contains("b.click()");
                                    if origin_ok && pressing && !wanted.is_empty() {
                                        send(Json::Obj(vec![
                                            ("method".into(), Json::str("Page.frameRequestedNavigation")),
                                            ("params".into(), Json::Obj(vec![("url".into(), Json::str(&pg.nav_url)), ("frameId".into(), Json::str(&pg.nav_frame)), ("reason".into(), Json::str("scriptInitiated"))])),
                                            ("sessionId".into(), Json::str("S1")),
                                        ]));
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
        (Cdp::new(PipeR(chrome_out, Vec::new()), PipeW(to_chrome)), FakeProc(alive, false))
    }

    pub fn rig(page: FakePage) -> Rig {
        let page = Arc::new(Mutex::new(page));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(Mutex::new(true));
        let (cdp, proc) = fake_chrome(page.clone(), asked.clone(), alive.clone());
        (CdpBrowser::connect(cdp, proc).unwrap(), asked, alive, page)
    }

    const ORIGIN: &str = "https://portal.test";

    fn poll_link(b: &mut CdpBrowser<FakeProc>) -> Option<String> {
        for _ in 0..50 {
            if let Some(u) = b.handoff_url("f5-vpn-test", ORIGIN).unwrap() {
                return Some(u);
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
        assert!(b.press("Tunnel", ORIGIN).unwrap());
        assert_eq!(poll_link(&mut b).as_deref(), Some("f5-vpn-test://h/?x"));
        assert_eq!(b.handoff_url("f5-vpn-test", ORIGIN).unwrap(), None, "a hand-off URL is taken once");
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
        assert!(b.press("Tunnel", ORIGIN).unwrap());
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
        assert!(b.press("Tunnel", ORIGIN).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.handoff_url("f5-vpn-test", ORIGIN).unwrap(), None, "a child frame's link");
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("Page.stopLoading")));

        let (mut b, _, _, page) = rig(FakePage::new(false, &["Tunnel"]));
        assert!(b.press("Tunnel", ORIGIN).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        page.lock().unwrap().origin = "https://evil.test".into();
        assert_eq!(b.handoff_url("f5-vpn-test", ORIGIN).unwrap(), None, "the main frame left the portal");
    }

    /// Fault 2: a press on another origin does nothing, checked inside the script itself.
    #[test]
    fn a_press_on_another_origin_does_nothing() {
        let mut p = FakePage::new(false, &["Tunnel"]);
        p.origin = "https://evil.test".into();
        let (mut b, _, _, _) = rig(p);
        assert_eq!(b.main_origin().unwrap(), "https://evil.test");
        assert!(!b.press("Tunnel", ORIGIN).unwrap());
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
        assert!(b.cdp.events.len() < MAX_EVENTS, "{} events kept", b.cdp.events.len());
        assert!(b.press("Tunnel", ORIGIN).unwrap());
        assert!(poll_link(&mut b).is_some(), "the link still arrives through the flood");
    }

    #[test]
    fn a_navigation_to_another_scheme_is_not_the_handoff() {
        let mut p = FakePage::new(false, &["A"]);
        p.nav_url = "https://example.invalid/".into();
        let (mut b, _, _, _) = rig(p);
        assert!(b.press("A", ORIGIN).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.handoff_url("f5-vpn-test", ORIGIN).unwrap(), None);
    }

    /// Fault 7: a certificate error on any load is seen.
    #[test]
    fn a_certificate_error_is_seen() {
        let (mut b, _, _, _) = rig(FakePage::new(false, &[]));
        assert!(!b.security_fault().unwrap());
        b.cdp.events.push_back(json::parse(r#"{"method":"Network.loadingFailed","params":{"errorText":"net::ERR_CERT_AUTHORITY_INVALID"}}"#).unwrap());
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
}
