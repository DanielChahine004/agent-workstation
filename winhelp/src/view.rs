//! The live view of the helper's Chrome (`workstation-helper vpn view --token HEX`): a remote control for the one page of a run that waits
//! for a password (or sits on Chrome's own dialog). Two halves:
//!
//! - the worker's half (`vpn.rs`, `Run::service_view`) owns a local channel (a named pipe that only the current user may open), takes
//!   one viewer at a time, sends the page's pictures and does what the viewer asks, nothing else;
//! - the viewer's half (`pump`, here) is a pipe between that channel and the process's own standard input and output. It keeps nothing.
//!
//! The protocol, JSON lines. Out: `{"frame": "<base64 jpeg>", "w": N, "h": N}` (and `{"notice": "..."}`, a fixed text). In: exactly one
//! of `{"tap": [x, y]}` (the picture's own pixels), `{"text": "..."}`, `{"key": "Enter" | "Tab" | "Backspace"}`,
//! `{"close": true}`. Anything else is refused and the view ends. Nothing read from the viewer is logged, recorded, kept in the state or
//! written to disk: what a text holds goes from the line to Chrome and nowhere else.

use crate::json::{self, Json};
use crate::vpn::{Key, ViewFrame};
use std::io::{BufRead, Write};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

/// How long a connection may take to present the view's token, in seconds.
pub const AUTH_SECS: u64 = 5;
/// The reasons a view ends with: the last line the viewer gets is `{"closed": reason}`, and the record names the same reason.
pub const CLOSE_SIGNED_IN: &str = "signed_in";
pub const CLOSE_LEFT_SITE: &str = "left_site";
pub const CLOSE_TIMEOUT: &str = "timeout";
pub const CLOSE_RUN_ENDED: &str = "run_ended";
pub const CLOSE_REFUSED_INPUT: &str = "refused_input";
pub const CLOSE_BY_USER: &str = "closed_by_user";
/// The viewer did not read for `WRITE_SECS`: the worker lets it go.
pub const CLOSE_VIEWER_STALLED: &str = "viewer_stalled";
/// A write to the viewer may take this long, in seconds, before the view ends.
pub const WRITE_SECS: u64 = 5;
/// How long the viewer's own process waits: the worker owns the clock (`VIEW_SECS`), the viewer ends 10 s after it.
pub const VIEWER_SECS: u64 = VIEW_SECS + 10;

/// A view is open: the panic hook then prints no payload (a payload could hold what was typed).
pub static VIEW_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Installs the panic hook: while a view is open (always, in the viewer's own process) a panic prints a fixed text and no payload or
/// location; otherwise the standard report.
pub fn install_panic_hook(always: bool) {
    let standard = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if always || VIEW_OPEN.load(std::sync::atomic::Ordering::SeqCst) {
            eprintln!("internal error (details withheld while a live view is open)");
        } else {
            standard(info);
        }
    }));
}

/// How long a view lasts at most, in seconds.
pub const VIEW_SECS: u64 = 600;
/// The longest text one `text` line may hold, in characters.
pub const MAX_TEXT_CHARS: usize = 256;
/// The longest line read from the viewer, in bytes.
pub const MAX_LINE: usize = 4096;

/// What the viewer asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum Cmd {
    Tap(i64, i64),
    /// Never printed: a `Debug` of it shows only its length.
    Text(Secret),
    Key(Key),
    Close,
}

/// A text typed by the user; its `Debug` shows its length, never its characters.
#[derive(PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret({} characters)", self.0.chars().count())
    }
}

/// Why a line was refused: fixed texts, never the line.
pub const REFUSED_NOT_JSON: &str = "refused: the line is not JSON";
pub const REFUSED_SHAPE: &str = "refused: the line is not one of tap, text, key, close";
pub const REFUSED_TOO_LONG: &str = "refused: the text is too long";

/// Reads one line from the viewer. Strict: an object with exactly one member, of the kinds above.
pub fn parse_cmd(line: &str) -> Result<Cmd, &'static str> {
    let j = json::parse(line).map_err(|_| REFUSED_NOT_JSON)?;
    let Json::Obj(members) = &j else { return Err(REFUSED_SHAPE) };
    let [(key, val)] = members.as_slice() else { return Err(REFUSED_SHAPE) };
    match (key.as_str(), val) {
        ("tap", Json::Arr(p)) => match p.as_slice() {
            [x, y] => match (x.as_i64(), y.as_i64()) {
                (Some(x), Some(y)) => Ok(Cmd::Tap(x, y)),
                _ => Err(REFUSED_SHAPE),
            },
            _ => Err(REFUSED_SHAPE),
        },
        ("text", Json::Str(s)) => {
            if s.chars().count() > MAX_TEXT_CHARS {
                return Err(REFUSED_TOO_LONG);
            }
            Ok(Cmd::Text(Secret(s.clone())))
        }
        ("key", Json::Str(k)) => match k.as_str() {
            "Enter" => Ok(Cmd::Key(Key::Enter)),
            "Tab" => Ok(Cmd::Key(Key::Tab)),
            "Backspace" => Ok(Cmd::Key(Key::Backspace)),
            _ => Err(REFUSED_SHAPE),
        },
        ("close", Json::Bool(true)) => Ok(Cmd::Close),
        _ => Err(REFUSED_SHAPE),
    }
}

/// One picture as a line.
pub fn frame_line(f: &ViewFrame) -> String {
    Json::Obj(vec![("frame".into(), Json::str(&f.data)), ("w".into(), Json::int(i64::from(f.w))), ("h".into(), Json::int(i64::from(f.h)))]).write()
}

/// The viewer's first line: the view's token.
pub fn token_line(token: &str) -> String {
    format!("{}\n", Json::Obj(vec![("token".into(), Json::str(token))]).write())
}

/// The token of a first line, if the line is exactly `{"token": "<hex>"}`.
pub fn parse_token(line: &str) -> Option<String> {
    // fallback: a first line that is not the token is no token
    let Json::Obj(m) = json::parse(line).ok()? else { return None };
    match m.as_slice() {
        [(k, Json::Str(t))] if k == "token" => Some(t.clone()),
        _ => None,
    }
}

/// The last line of a view: why it ended.
pub fn closed_line(reason: &str) -> String {
    Json::Obj(vec![("closed".into(), Json::str(reason))]).write()
}

/// A fixed text for the viewer.
pub fn notice_line(text: &str) -> String {
    Json::Obj(vec![("notice".into(), Json::str(text))]).write()
}

/// One line read from the viewer's input.
enum Input {
    Line(String),
    End,
    /// Longer than `MAX_LINE` bytes, or not UTF-8: refused, never copied.
    Refused,
}

/// Reads one line of at most `MAX_LINE` bytes (the newline included), as UTF-8.
fn read_input(r: &mut impl BufRead) -> Input {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            // fallback: a broken input ends it like the end of the input
            Err(_) => return Input::End,
        };
        if chunk.is_empty() {
            return if buf.is_empty() { Input::End } else { finish_line(buf) };
        }
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(n) => (n + 1, true),
            None => (chunk.len(), false),
        };
        buf.extend_from_slice(&chunk[..take]);
        r.consume(take);
        if buf.len() > MAX_LINE {
            return Input::Refused;
        }
        if done {
            return finish_line(buf);
        }
    }
}

fn finish_line(buf: Vec<u8>) -> Input {
    match String::from_utf8(buf) {
        Ok(s) => Input::Line(s),
        // fallback: a line that is not UTF-8 is refused, which ends the view with a closed line
        Err(_) => Input::Refused,
    }
}

/// The viewer's process: copies lines from the worker's channel to `output` and lines from `input` to the channel, until either side ends
/// or `limit` passes. It keeps no line's content. Every end leaves the viewer a last `{"closed": reason}` line: the worker's own if it sent
/// one, else the viewer's: input over `closed_by_user`, a line over `MAX_LINE` bytes or not UTF-8 `refused_input` (not copied on), the
/// worker's channel gone `run_ended`, the limit `timeout`. Returns why it ended (a fixed text).
pub fn pump(
    from_worker: impl BufRead + Send + 'static,
    to_worker: impl Write + Send + 'static,
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
    limit: Duration,
) -> &'static str {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let (tx, rx) = std::sync::mpsc::channel::<(&'static str, &'static str)>();
    let tx2 = tx.clone();
    let out = Arc::new(Mutex::new(output));
    let out1 = out.clone();
    let closed = Arc::new(AtomicBool::new(false));
    let closed1 = closed.clone();
    std::thread::spawn(move || {
        let mut r = from_worker;
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                // fallback: an ended or broken pipe ends the pump
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line.starts_with("{\"closed\"") {
                        closed1.store(true, Ordering::SeqCst);
                    }
                    // fallback: a poisoned output ends the pump like a broken one
                    let Ok(mut o) = out1.lock() else { break };
                    // fallback: an ended or broken pipe ends the pump
                    if o.write_all(line.as_bytes()).and_then(|()| o.flush()).is_err() {
                        break;
                    }
                }
            }
        }
        // fallback: the waiting side may be gone already; then there is nobody to tell
        let _ = tx.send(("the run ended the view", CLOSE_RUN_ENDED));
    });
    std::thread::spawn(move || {
        let (mut r, mut w) = (input, to_worker);
        let end = loop {
            match read_input(&mut r) {
                Input::End => break ("the viewer's input ended", CLOSE_BY_USER),
                Input::Refused => break ("the viewer's input was refused", CLOSE_REFUSED_INPUT),
                // fallback: an ended or broken pipe ends the pump
                Input::Line(l) => {
                    // fallback: a channel that cannot be written means the run ended the view
                    if w.write_all(l.as_bytes()).and_then(|()| w.flush()).is_err() {
                        break ("the run ended the view", CLOSE_RUN_ENDED);
                    }
                }
            }
        };
        // fallback: the waiting side may be gone already; then there is nobody to tell
        let _ = tx2.send(end);
    });
    let (why, reason) = match rx.recv_timeout(limit) {
        Ok(x) => x,
        Err(RecvTimeoutError::Timeout) => ("the view's time ended", CLOSE_TIMEOUT),
        Err(RecvTimeoutError::Disconnected) => ("the view's threads ended", CLOSE_RUN_ENDED),
    };
    if !closed.load(Ordering::SeqCst) {
        // fallback: a poisoned or gone output has no one to tell
        if let Ok(mut o) = out.lock() {
            // fallback: an output that is gone has no one to tell
            let _ = o.write_all(format!("{}\n", closed_line(reason)).as_bytes()).and_then(|()| o.flush());
        }
    }
    why
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_command_parses_and_nothing_else_does() {
        assert_eq!(parse_cmd(r#"{"tap":[10,20]}"#), Ok(Cmd::Tap(10, 20)));
        assert_eq!(parse_cmd(r#"{"key":"Enter"}"#), Ok(Cmd::Key(Key::Enter)));
        assert_eq!(parse_cmd(r#"{"key":"Tab"}"#), Ok(Cmd::Key(Key::Tab)));
        assert_eq!(parse_cmd(r#"{"key":"Backspace"}"#), Ok(Cmd::Key(Key::Backspace)));
        assert_eq!(parse_cmd(r#"{"close":true}"#), Ok(Cmd::Close));
        assert_eq!(parse_cmd(r#"{"text":"abc"}"#).unwrap(), Cmd::Text(Secret("abc".into())));
        for bad in [
            "{}",
            "[]",
            "1",
            r#"{"tap":[1]}"#,
            r#"{"tap":[1,2,3]}"#,
            r#"{"tap":[1.5,2]}"#,
            r#"{"tap":["1",2]}"#,
            r#"{"key":"Escape"}"#,
            r#"{"key":"enter"}"#,
            r#"{"key":1}"#,
            r#"{"text":5}"#,
            r#"{"close":false}"#,
            r#"{"allow_once":true}"#,
            r#"{"close":true,"text":"x"}"#,
            r#"{"eval":"1"}"#,
            r#"{"navigate":"https://x.test"}"#,
        ] {
            assert_eq!(parse_cmd(bad), Err(REFUSED_SHAPE), "{bad}");
        }
        assert_eq!(parse_cmd("{not json"), Err(REFUSED_NOT_JSON));
        assert_eq!(parse_cmd(&format!(r#"{{"text":"{}"}}"#, "a".repeat(MAX_TEXT_CHARS + 1))), Err(REFUSED_TOO_LONG));
        assert!(parse_cmd(&format!(r#"{{"text":"{}"}}"#, "a".repeat(MAX_TEXT_CHARS))).is_ok());
    }

    /// A refusal names no part of the line, and a text's Debug shows no character of it.
    #[test]
    fn a_refusal_and_a_debug_never_show_the_line() {
        let line = r#"{"text":"PASSWORD-123","x":1}"#;
        assert!(!parse_cmd(line).unwrap_err().contains("PASSWORD"));
        let c = parse_cmd(r#"{"text":"PASSWORD-123"}"#).unwrap();
        assert!(!format!("{c:?}").contains("PASSWORD") && format!("{c:?}").contains("12 characters"), "{c:?}");
    }

    #[test]
    fn the_token_line_and_the_closed_line() {
        assert_eq!(token_line("ab12"), "{\"token\":\"ab12\"}\n");
        assert_eq!(parse_token(r#"{"token":"ab12"}"#).as_deref(), Some("ab12"));
        for bad in ["{}", r#"{"token":5}"#, r#"{"token":"a","x":1}"#, "nope", r#"{"tap":[1,2]}"#] {
            assert_eq!(parse_token(bad), None, "{bad}");
        }
        assert_eq!(closed_line(CLOSE_SIGNED_IN), r#"{"closed":"signed_in"}"#);
        let all = [CLOSE_SIGNED_IN, CLOSE_LEFT_SITE, CLOSE_TIMEOUT, CLOSE_RUN_ENDED, CLOSE_REFUSED_INPUT, CLOSE_BY_USER, CLOSE_VIEWER_STALLED];
        assert_eq!(all, ["signed_in", "left_site", "timeout", "run_ended", "refused_input", "closed_by_user", "viewer_stalled"]);
        assert_eq!(VIEWER_SECS, 610);
    }

    #[test]
    fn a_picture_and_a_notice_are_one_line_each() {
        let l = frame_line(&ViewFrame { data: "QUJD".into(), w: 780, h: 390 });
        assert_eq!(l, r#"{"frame":"QUJD","w":780,"h":390}"#);
        assert_eq!(notice_line("x"), r#"{"notice":"x"}"#);
    }

    /// The viewer's process copies both ways and ends when either side ends.
    #[test]
    fn the_pump_copies_lines_both_ways_and_ends_with_either_side() {
        use std::io::Cursor;
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (out, to_w) = (Sink(Arc::default()), Sink(Arc::default()));
        // the worker's side sends two pictures and ends; the viewer sends a tap then waits
        let (_keep_open, rx) = std::sync::mpsc::channel::<u8>();
        struct Hang(std::sync::mpsc::Receiver<u8>);
        impl std::io::Read for Hang {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.0.recv(); // fallback: waits for ever, as a terminal's input does; the test only needs the other side to end
                Ok(0)
            }
        }
        let why = pump(Cursor::new(b"{\"frame\":\"A\",\"w\":1,\"h\":1}\n{\"frame\":\"B\",\"w\":1,\"h\":1}\n".to_vec()), to_w.clone(), std::io::BufReader::new(Hang(rx)), out.clone(), Duration::from_secs(5));
        assert_eq!(why, "the run ended the view");
        assert_eq!(String::from_utf8(out.0.lock().unwrap().clone()).unwrap(), "{\"frame\":\"A\",\"w\":1,\"h\":1}\n{\"frame\":\"B\",\"w\":1,\"h\":1}\n{\"closed\":\"run_ended\"}\n", "the worker's channel ended without a closed line: the viewer writes one");
        // the viewer ends first: its input is over
        let (_k2, rx2) = std::sync::mpsc::channel::<u8>();
        let out2 = Sink(Arc::default());
        let why = pump(std::io::BufReader::new(Hang(rx2)), to_w.clone(), Cursor::new(b"{\"tap\":[1,2]}\n{\"close\":true}\n".to_vec()), out2.clone(), Duration::from_secs(5));
        assert_eq!(why, "the viewer's input ended");
        assert_eq!(String::from_utf8(to_w.0.lock().unwrap().clone()).unwrap(), "{\"tap\":[1,2]}\n{\"close\":true}\n");
        assert!(String::from_utf8(out2.0.lock().unwrap().clone()).unwrap().ends_with("{\"closed\":\"closed_by_user\"}\n"));
        // the time limit
        let (_k3, a) = std::sync::mpsc::channel::<u8>();
        let (_k4, b) = std::sync::mpsc::channel::<u8>();
        let out3 = Sink(Arc::default());
        let why = pump(std::io::BufReader::new(Hang(a)), Sink(Arc::default()), std::io::BufReader::new(Hang(b)), out3.clone(), Duration::from_millis(200));
        assert_eq!(why, "the view's time ended");
        assert_eq!(String::from_utf8(out3.0.lock().unwrap().clone()).unwrap(), "{\"closed\":\"timeout\"}\n");
        // a worker that already said why is not told over
        let (_k5, c) = std::sync::mpsc::channel::<u8>();
        let out4 = Sink(Arc::default());
        pump(Cursor::new(b"{\"closed\":\"signed_in\"}\n".to_vec()), Sink(Arc::default()), std::io::BufReader::new(Hang(c)), out4.clone(), Duration::from_secs(5));
        assert_eq!(String::from_utf8(out4.0.lock().unwrap().clone()).unwrap(), "{\"closed\":\"signed_in\"}\n");
        // V4: a line over 4096 bytes, or not UTF-8, is refused, not copied, and the viewer is told
        for (name, bytes) in [("long", format!("{}\n", "a".repeat(MAX_LINE + 10)).into_bytes()), ("utf8", vec![0xff, 0xfe, b'\n'])] {
            let (_k, h) = std::sync::mpsc::channel::<u8>();
            let (o, w) = (Sink(Arc::default()), Sink(Arc::default()));
            pump(std::io::BufReader::new(Hang(h)), w.clone(), Cursor::new(bytes), o.clone(), Duration::from_secs(5));
            assert_eq!(String::from_utf8(o.0.lock().unwrap().clone()).unwrap(), "{\"closed\":\"refused_input\"}\n", "{name}");
            assert!(w.0.lock().unwrap().is_empty(), "{name}: copied on");
        }
    }
}
