//! Chrome DevTools over a pipe (`--remote-debugging-pipe`): JSON messages, each ended by a NUL byte, written to Chrome's fd 3 and read from
//! its fd 4. This module knows nothing of Windows: it works on any `Read` and `Write`, so a fake Chrome tests it on Linux. `CdpBrowser`
//! is the `vpn::Browser` the worker drives. It reads no field's value and types into nothing: it looks for a visible password field,
//! looks for a visible button by its text, clicks it, and watches the navigations Chrome is asked for.

use crate::json::{self, Json};
use crate::vpn::Browser;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long one DevTools call may take.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// How long Chrome has, after `Browser.close`, to end before the helper ends the process it started.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// How long Chrome has to show its first page after it starts.
const TARGET_WAIT: Duration = Duration::from_secs(15);

/// The Chrome process the worker started: ended by its own handle, never by a name.
pub trait ChromeProc: Send {
    /// Whether the process still runs.
    fn alive(&mut self) -> Result<bool, String>;
    /// Ends the process this helper started (its handle, so no other process can be hit).
    fn terminate(&mut self) -> Result<(), String>;
    fn pid(&self) -> u32;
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
            let mut chunk = [0u8; 8192];
            loop {
                let n = match input.read(&mut chunk) {
                    Ok(0) => {
                        let _ = tx.send(Err("Chrome closed the pipe".to_string())); // fallback: the receiver may be gone at the end; nothing is lost then
                        return;
                    }
                    Ok(n) => n,
                    Err(e) => {
                        let _ = tx.send(Err(format!("reading Chrome's pipe: {e}"))); // fallback: the receiver may be gone at the end; the error is sent when it is not
                        return;
                    }
                };
                buf.extend_from_slice(&chunk[..n]);
                while let Some(i) = buf.iter().position(|&b| b == 0) {
                    let msg: Vec<u8> = buf.drain(..=i).collect();
                    let text = String::from_utf8_lossy(&msg[..msg.len() - 1]).into_owned(); // fallback: bytes that are not UTF-8 become U+FFFD; the JSON parse then fails loudly if it matters
                    // fallback: the receiver is gone once the browser is closed; the reader then ends
                    if tx.send(json::parse(&text)).is_err() {
                        return;
                    }
                }
            }
        });
        Cdp { out: Box::new(output), rx, next: 0, events: VecDeque::new() }
    }

    /// One call and its answer; messages that arrive meanwhile and are not the answer are kept as events.
    pub fn call(&mut self, method: &str, params: Json, session: Option<&str>) -> Result<Json, String> {
        self.next += 1;
        let id = self.next;
        let mut m = vec![("id".to_string(), Json::int(id)), ("method".to_string(), Json::str(method)), ("params".to_string(), params)];
        if let Some(s) = session {
            m.push(("sessionId".to_string(), Json::str(s)));
        }
        let mut text = Json::Obj(m).write().into_bytes();
        text.push(0);
        self.out.write_all(&text).and_then(|()| self.out.flush()).map_err(|e| format!("{method}: writing to Chrome's pipe: {e}"))?;
        let start = Instant::now();
        loop {
            let left = CALL_WAIT.checked_sub(start.elapsed()).ok_or_else(|| format!("{method}: no answer from Chrome within {} s", CALL_WAIT.as_secs()))?;
            let msg = match self.rx.recv_timeout(left) {
                Ok(m) => m?,
                Err(RecvTimeoutError::Timeout) => return Err(format!("{method}: no answer from Chrome within {} s", CALL_WAIT.as_secs())),
                Err(RecvTimeoutError::Disconnected) => return Err(format!("{method}: the pipe reader ended")),
            };
            if msg.get("id").and_then(Json::as_i64) == Some(id) {
                if let Some(e) = msg.get("error") {
                    return Err(format!("{method}: Chrome answered with an error: {}", e.write()));
                }
                return msg.get("result").cloned().ok_or_else(|| format!("{method}: the answer has no result"));
            }
            if msg.get("method").is_some() {
                self.events.push_back(msg);
            }
        }
    }

    /// Takes in every message waiting; an error means the pipe has ended.
    pub fn pump(&mut self) -> Result<(), String> {
        loop {
            match self.rx.try_recv() {
                Ok(m) => {
                    let m = m?;
                    if m.get("method").is_some() {
                        self.events.push_back(m);
                    }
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

/// The JavaScript that tells whether a visible button (or link) carries exactly this text.
fn find_button(text: &str) -> String {
    format!(
        "[...document.querySelectorAll('button,a,input[type=button],input[type=submit],[role=button]')].find(e => (e.innerText||e.value||'').replace(/\\s+/g,' ').trim() === {} && e.offsetParent !== null)",
        Json::str(text).write()
    )
}

pub struct CdpBrowser<P: ChromeProc> {
    cdp: Cdp,
    proc: P,
    session: String,
    /// `CLOSE_WAIT`; a test shortens it.
    pub close_wait: Duration,
}

impl<P: ChromeProc> CdpBrowser<P> {
    /// Finds Chrome's first page, attaches to it and turns on its page events.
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
        Ok(CdpBrowser { cdp, proc, session, close_wait: CLOSE_WAIT })
    }

    fn eval_bool(&mut self, expression: &str) -> Result<bool, String> {
        let r = self.cdp.call("Runtime.evaluate", Json::Obj(vec![("expression".into(), Json::str(expression)), ("returnByValue".into(), Json::Bool(true))]), Some(&self.session))?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(format!("Runtime.evaluate: the page script failed: {}", ex.write()));
        }
        r.get("result").and_then(|x| x.get("value")).and_then(Json::as_bool).ok_or_else(|| format!("Runtime.evaluate: the answer is not true or false: {}", r.write()))
    }
}

impl<P: ChromeProc> Browser for CdpBrowser<P> {
    fn navigate(&mut self, url: &str) -> Result<(), String> {
        let r = self.cdp.call("Page.navigate", Json::Obj(vec![("url".into(), Json::str(url))]), Some(&self.session))?;
        match r.get("errorText").and_then(Json::as_str) {
            Some(e) => Err(format!("Page.navigate: {e}")),
            None => Ok(()),
        }
    }

    fn password_visible(&mut self) -> Result<bool, String> {
        self.eval_bool("[...document.querySelectorAll('input[type=password]')].some(e => e.offsetParent !== null)")
    }

    fn button_visible(&mut self, text: &str) -> Result<bool, String> {
        self.eval_bool(&format!("!!({})", find_button(text)))
    }

    fn press(&mut self, text: &str) -> Result<bool, String> {
        self.eval_bool(&format!("(() => {{ const b = {}; if (!b) return false; b.click(); return true; }})()", find_button(text)))
    }

    fn forget_navigations(&mut self) {
        // fallback: a pipe that already ended shows at the next call, which fails loudly
        let _ = self.cdp.pump();
        self.cdp.take_events();
    }

    fn handoff_url(&mut self, scheme: &str) -> Result<Option<String>, String> {
        self.cdp.pump()?;
        let prefix = format!("{scheme}:");
        let mut found = None;
        let mut rest = Vec::new();
        for e in self.cdp.take_events() {
            let is_nav = e.get("method").and_then(Json::as_str) == Some("Page.frameRequestedNavigation");
            let url = if is_nav { e.get("params").and_then(|p| p.get("url")).and_then(Json::as_str).map(str::to_string) } else { None };
            match url {
                Some(u) if found.is_none() && u.starts_with(&prefix) => found = Some(u),
                _ => rest.push(e),
            }
        }
        self.cdp.events.extend(rest);
        Ok(found)
    }

    fn close(&mut self) -> Result<(), String> {
        // Browser.close answers, then Chrome exits; an answer lost to the pipe closing is the same success
        match self.cdp.call("Browser.close", Json::Obj(vec![]), None) {
            Ok(_) => {}
            Err(e) if !self.proc.alive()? => {
                let _ = e; // fallback: Chrome ended before it answered; that is what was asked
            }
            Err(e) => return Err(e),
        }
        let start = Instant::now();
        while self.proc.alive()? {
            if start.elapsed() > self.close_wait {
                self.proc.terminate()?;
                return Err(format!("Chrome (process {}) did not close within {} s and was ended", self.proc.pid(), self.close_wait.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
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

    /// A fake Chrome: answers by method, keeps what it was asked, and sends a navigation event when a button is pressed.
    /// `page` says what the page shows: `(password visible, button texts visible)`.
    pub fn fake_chrome(page: Arc<Mutex<(bool, Vec<String>)>>, asked: Arc<Mutex<Vec<String>>>, alive: Arc<Mutex<bool>>) -> (Cdp, FakeProc) {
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
                    let result = match method.as_str() {
                        "Target.getTargets" => Json::Obj(vec![("targetInfos".into(), Json::Arr(vec![Json::Obj(vec![("type".into(), Json::str("page")), ("targetId".into(), Json::str("T1"))])]))]),
                        "Target.attachToTarget" => Json::Obj(vec![("sessionId".into(), Json::str("S1"))]),
                        "Runtime.evaluate" => {
                            let e = params.get("expression").unwrap().as_str().unwrap().to_string();
                            let pg = page.lock().unwrap().clone();
                            let v = if e.contains("type=password") {
                                pg.0
                            } else {
                                let wanted: Vec<&String> = pg.1.iter().filter(|t| e.contains(&Json::str(t).write())).collect();
                                let pressing = e.contains("b.click()");
                                if pressing && !wanted.is_empty() {
                                    send(Json::Obj(vec![
                                        ("method".into(), Json::str("Page.frameRequestedNavigation")),
                                        ("params".into(), Json::Obj(vec![("url".into(), Json::str(&format!("f5-vpn-test://h/?{}", wanted[0]))), ("reason".into(), Json::str("scriptInitiated"))])),
                                        ("sessionId".into(), Json::str("S1")),
                                    ]));
                                }
                                !wanted.is_empty()
                            };
                            Json::Obj(vec![("result".into(), Json::Obj(vec![("type".into(), Json::str("boolean")), ("value".into(), Json::Bool(v))]))])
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

    type Rig = (CdpBrowser<FakeProc>, Arc<Mutex<Vec<String>>>, Arc<Mutex<bool>>);

    fn browser(pw: bool, buttons: &[&str]) -> Rig {
        let page = Arc::new(Mutex::new((pw, buttons.iter().map(|s| s.to_string()).collect())));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(Mutex::new(true));
        let (cdp, proc) = fake_chrome(page, asked.clone(), alive.clone());
        (CdpBrowser::connect(cdp, proc).unwrap(), asked, alive)
    }

    #[test]
    fn looks_presses_and_catches_the_handoff() {
        let (mut b, asked, alive) = browser(false, &["Tunnel"]);
        assert!(!b.password_visible().unwrap());
        assert!(b.button_visible("Tunnel").unwrap());
        assert!(!b.button_visible("Other").unwrap());
        b.forget_navigations();
        assert!(b.press("Tunnel").unwrap());
        // the navigation event is queued behind the answer; poll as the worker does
        let mut url = None;
        for _ in 0..50 {
            url = b.handoff_url("f5-vpn-test").unwrap();
            if url.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(url.as_deref(), Some("f5-vpn-test://h/?Tunnel"));
        assert_eq!(b.handoff_url("f5-vpn-test").unwrap(), None, "a hand-off URL is taken once");
        b.close().unwrap();
        assert!(!*alive.lock().unwrap());
        let asked = asked.lock().unwrap();
        assert!(asked.iter().any(|a| a.starts_with("Page.enable")));
        assert!(asked.iter().all(|a| !a.contains("Input.") && !a.contains("insertText")), "nothing is typed: {asked:?}");
    }

    #[test]
    fn a_visible_password_field_is_seen() {
        let (mut b, _, _) = browser(true, &[]);
        assert!(b.password_visible().unwrap());
    }

    #[test]
    fn a_navigation_to_another_scheme_is_not_the_handoff() {
        let (mut b, _, _) = browser(false, &["A"]);
        b.cdp.events.push_back(json::parse(r#"{"method":"Page.frameRequestedNavigation","params":{"url":"https://example.invalid/"}}"#).unwrap());
        assert_eq!(b.handoff_url("f5-vpn-test").unwrap(), None);
    }

    #[test]
    fn the_button_text_is_quoted_into_the_script() {
        let js = find_button("a\"b'c</script>");
        assert!(js.contains(r#"=== "a\"b'c</script>""#), "{js}");
    }

    #[test]
    fn a_chrome_that_does_not_end_is_ended_by_its_handle() {
        let (mut b, _, alive) = browser(false, &[]);
        b.close_wait = Duration::from_millis(300);
        b.proc.1 = true; // ignores Browser.close
        let e = b.close().unwrap_err();
        assert!(e.contains("did not close") && e.contains("4242"), "{e}");
        assert!(!b.proc.1 && !*alive.lock().unwrap(), "terminate ended it by its handle");
    }
}
