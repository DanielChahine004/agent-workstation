//! Sockets and threads of `job serve`: one thread per connection (an accept loop hands each connection to its own thread, as
//! Python's `ThreadingHTTPServer` does) and the sampler thread. The HTTP/1.1 reading and writing is here, with a read timeout per
//! connection. Nothing here decides an answer; the routes do (`routes::handle`).

use crate::core::testrun::{self, Outside};
use super::http::{finish, Out, Req, Resp};
use super::pyurl::{normalise_target, py_int, py_repr, reason};
use super::routes::{handle, is_hook_ask, is_next_wait, wants_body};
use super::sample::{Sample, Sampler};
use super::stop::Registered;
use super::timers::{Schedule, Timer, Timers, TICK_S};
use super::App;
use crate::cli::ctx::{describe, Ctx, Fail, Res};
use crate::cli::held::{auto_held_set, start_job_auto};
use crate::core::when;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Connections served at once; one more is answered 503 and closed. A phone and a few tabs poll once a second: 256 is far more
/// than anyone needs, and keeps stalled clients from taking every thread of the process.
const MAX_CONNS: usize = 256;
/// A connection that sends nothing for this long is closed (Python's `ServeMixin.timeout`: the page polls every second, so an
/// idle keep-alive connection is rare and cheap to close).
const IDLE_S: u64 = 60;
/// Once the first byte of a request has arrived, the whole request (head and body) must have arrived within this many seconds,
/// else the connection is closed. A request is under 70 kB and comes from a phone or this PC over a local link, so it takes
/// milliseconds; 10 s tolerates a bad radio link and still frees a thread held by a client that stalls (a slow-body attack).
const REQUEST_S: u64 = 10;
/// A client that does not take the answer for this long is dropped.
const WRITE_S: u64 = 30;
/// Longest request line or header line, line end included (Python: `rfile.readline(65537)`, refused above 65536), and most
/// header lines, the blank line that ends them included (Python `_MAXHEADERS`: more than 100 is refused).
const LINE_MAX: usize = 65536;
const HEADERS_MAX: usize = 100;

/// glibc's mmap threshold (allocations from this size up are mapped on their own and unmapped when freed) and trim threshold (the
/// free tail an arena may keep), fixed. Left alone, glibc raises the first to the largest mapped block it has freed (here 4 MB) and
/// the second to twice that, and every connection has its own thread and arena, whose free tail `malloc_trim` does not return.
/// Measured under 48 connections: 56 arenas holding 270 MB by default, 52 MB at 1 MB, with `/api/status` p95 within noise of the
/// default; 128 kB saved little more and was about 10% slower.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MALLOC_THRESHOLD: libc::c_int = 1 << 20;

/// Fixes both thresholds at [`MALLOC_THRESHOLD`]. One set in the environment wins: `MALLOC_MMAP_THRESHOLD_` or
/// `MALLOC_TRIM_THRESHOLD_`, or `glibc.malloc.mmap_threshold` or `glibc.malloc.trim_threshold` in `GLIBC_TUNABLES`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn fix_malloc_thresholds() {
    let tunables = std::env::var_os("GLIBC_TUNABLES");
    let tuned = |name: &str| tunables.as_ref().is_some_and(|all| all.to_string_lossy().split(':').any(|t| t.split_once('=').is_some_and(|(k, _)| k == name)));
    for (param, name, env, tunable) in [
        (libc::M_MMAP_THRESHOLD, "M_MMAP_THRESHOLD", "MALLOC_MMAP_THRESHOLD_", "glibc.malloc.mmap_threshold"),
        (libc::M_TRIM_THRESHOLD, "M_TRIM_THRESHOLD", "MALLOC_TRIM_THRESHOLD_", "glibc.malloc.trim_threshold"),
    ] {
        if std::env::var_os(env).is_some() || tuned(tunable) {
            continue;
        }
        // SAFETY: mallopt sets one limit of the allocator; no pointer is passed
        if unsafe { libc::mallopt(param, MALLOC_THRESHOLD) } != 1 {
            crate::core::fallback::used("allocator thresholds", format!("mallopt({name}) was refused"), "glibc's own moving threshold");
        }
    }
}

/// Only glibc has these thresholds (the released Linux binaries use musl).
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn fix_malloc_thresholds() {}

/// A socket whose every read waits at most until the deadline (or, with none set, the idle time).
struct Timed {
    s: TcpStream,
    deadline: Option<Instant>,
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let wait = match self.deadline {
            Some(d) => d.checked_duration_since(Instant::now()).filter(|w| !w.is_zero()).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "the request did not arrive in time"))?,
            None => Duration::from_secs(IDLE_S),
        };
        self.s.set_read_timeout(Some(wait))?;
        self.s.read(buf)
    }
}

type Rd = BufReader<Timed>;

/// What came off the socket before the body.
enum Head {
    /// The client left, went quiet, or sent a request line with no words: nothing to answer.
    Closed,
    /// An error page Python's `send_error` would send; the connection closes after it.
    Refused(u16, String),
    Request { req: Req, close: bool, expect_continue: bool },
}

/// One line of at most `LINE_MAX` bytes counting its line end, without that end; Ok(None) if the line is longer (Python:
/// `len(readline(65537)) > 65536`), Err on a stall or a closed socket.
fn read_line(rd: &mut Rd) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let n = rd.by_ref().take(LINE_MAX as u64 + 1).read_until(b'\n', &mut line)?;
    if n > LINE_MAX {
        return Ok(None);
    }
    while line.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
        line.pop();
    }
    Ok(Some(line))
}

/// `http.server`'s `parse_request` for the request line and headers. `view` is set when the line names a route of the sign-in view,
/// whose refusals no cache may keep.
fn read_head(rd: &mut Rd, view: &mut bool) -> std::io::Result<Head> {
    rd.get_mut().deadline = None;
    if rd.fill_buf()?.is_empty() {
        return Ok(Head::Closed);
    }
    rd.get_mut().deadline = Some(Instant::now() + Duration::from_secs(REQUEST_S));
    let Some(raw) = read_line(rd)? else { return Ok(Head::Refused(414, reason(414).into())) };
    let latin1 = |b: &[u8]| b.iter().map(|&c| c as char).collect::<String>();
    let line = latin1(&raw);
    // Python `str.split()` on the Latin-1 text: white space is \t \n \x0b \x0c \r, \x1c-\x1f, space, \x85 and \xa0
    let words: Vec<&str> = line.split(|c: char| matches!(c, '\t'..='\r' | '\x1c'..='\x1f' | ' ' | '\u{85}' | '\u{a0}')).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Ok(Head::Closed);
    }
    *view = words.get(1).is_some_and(|t| t.starts_with(super::vpn_view::PATH));
    let mut close = true;
    let mut http11 = false;
    if words.len() >= 3 {
        let version = words[words.len() - 1];
        let base = version.strip_prefix("HTTP/");
        // Python: exactly one point, both parts digits, each at most 10 digits
        let nums: Option<(u64, u64)> = match base.and_then(|b| b.split_once('.')) {
            Some((a, b)) if [a, b].iter().all(|x| !x.is_empty() && x.len() <= 10 && x.bytes().all(|c| c.is_ascii_digit())) => {
                match (a.parse(), b.parse()) {
                    (Ok(a), Ok(b)) => Some((a, b)),
                    // at most 10 digits always fit a u64: reaching here is a bug, not bad input
                    (a, b) => panic!("HTTP version digits did not parse: {a:?} {b:?}"),
                }
            }
            _ => None, // fallback: a version that is not HTTP digits point digits is refused with 400 below
        };
        let Some(v) = nums else { return Ok(Head::Refused(400, format!("Bad request version ({})", py_repr(version)))) };
        if v >= (1, 1) {
            close = false;
            http11 = true;
        }
        if v >= (2, 0) {
            return Ok(Head::Refused(505, format!("Invalid HTTP version ({})", base.expect("parsed"))));
        }
    }
    if !(2..=3).contains(&words.len()) {
        return Ok(Head::Refused(400, format!("Bad request syntax ({})", py_repr(&line))));
    }
    let (method, target) = (words[0], words[1]);
    if words.len() == 2 {
        close = true;
        if method != "GET" {
            return Ok(Head::Refused(400, format!("Bad HTTP/0.9 request type ({})", py_repr(method))));
        }
    }
    let mut headers: Vec<(String, String)> = vec![];
    let mut lines = 0;
    // Python (`http.client.parse_headers`, the email parser): a line is a header when what stands before its first colon is a run of
    // printable ASCII with no space; the first line that is not ends the headers (the rest is ignored); a value loses only the
    // blanks after the colon, so `X-Requested-By: x ` keeps its trailing space; a line that starts with a blank continues the header
    // above it, and one with no header above it is no header (here the connection also closes: it may be the start of a smuggled head).
    let mut in_headers = true;
    loop {
        let Some(h) = read_line(rd)? else { return Ok(Head::Refused(431, "Line too long".into())) };
        lines += 1;
        if lines > HEADERS_MAX {
            return Ok(Head::Refused(431, "Too many headers".into()));
        }
        if h.is_empty() {
            break;
        }
        if !in_headers {
            continue;
        }
        let text = latin1(&h);
        if text.starts_with([' ', '\t']) {
            match headers.last_mut() {
                Some(last) => last.1 = format!("{}\r\n{text}", last.1),
                None => close = true,
            }
        } else if let Some((k, v)) = text.split_once(':').filter(|(k, _)| k.bytes().all(|c| (0x21..=0x7e).contains(&c) && c != b':')) {
            headers.push((k.to_string(), v.trim_start_matches([' ', '\t']).to_string()));
        } else {
            in_headers = false;
        }
    }
    let get = |n: &str| headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.as_str());
    match get("Connection").map(str::to_lowercase).as_deref() {
        Some("close") => close = true,
        Some("keep-alive") => close = false,
        _ => {}
    }
    let expect_continue = get("Expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue")) && words.len() == 3 && http11; // Python answers 100 only to an HTTP/1.1 request
    // Python `int(value)`: an empty value is none; anything `int()` refuses answers 400 and closes (the body cannot be framed);
    // a negative number is a length no body has: no length, and the connection closes
    // two Content-Length lines that disagree, or one beside a Transfer-Encoding, cannot frame the body: 400 and the connection closes
    // (Python takes the first and keeps the connection, so the bytes after it can be read as another request)
    let lengths: Vec<&str> = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length")).map(|(_, v)| v.as_str()).collect();
    if lengths.iter().skip(1).any(|v| py_int(v) != py_int(lengths[0]) || v.is_empty() != lengths[0].is_empty()) {
        return Ok(Head::Refused(400, format!("Conflicting Content-Length ({})", py_repr(&lengths.join(", ")))));
    }
    if !lengths.is_empty() && get("Transfer-Encoding").is_some() {
        return Ok(Head::Refused(400, "Content-Length with Transfer-Encoding".into()));
    }
    let content_length = match get("Content-Length").filter(|v| !v.is_empty()) {
        None => None,
        Some(v) => match py_int(v) {
            None => return Ok(Head::Refused(400, format!("Bad Content-Length ({})", py_repr(v)))),
            Some(n) if n < 0 => {
                close = true;
                None
            }
            // fallback: a length beyond usize is the largest size, which every route refuses as too large
            Some(n) => Some(usize::try_from(n).unwrap_or(usize::MAX)),
        },
    };
    let req = Req { method: method.to_string(), target: normalise_target(target), headers, body: vec![], content_length, peer: None };
    Ok(Head::Request { req, close, expect_continue })
}

pub(super) fn write_resp(w: &mut impl Write, r: &Resp, close: bool) -> std::io::Result<()> {
    // fallback: a reply with no text uses the standard phrase
    let text = r.text.as_deref().unwrap_or_else(|| reason(r.code));
    let mut head = format!("HTTP/1.1 {} {}\r\nServer: job\r\nDate: {}\r\n", r.code, text, jiff::Timestamp::now().strftime("%a, %d %b %Y %H:%M:%S GMT"));
    for (k, v) in &r.headers {
        // a value with a control character would split the head: refuse it loudly, never send it
        if k.bytes().chain(v.bytes()).any(|c| (c < 0x20 && c != b'\t') || c == 0x7f) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("header {k:?} has a control character; not sent")));
        }
        head += &format!("{k}: {v}\r\n");
    }
    if close && !r.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("Connection")) {
        head += "Connection: close\r\n";
    }
    head += "\r\n";
    w.write_all(head.as_bytes())?;
    w.write_all(&r.body)?;
    w.flush()
}

/// An answer for a request that never became a `Req`.
fn refuse(w: &mut impl Write, code: u16, message: &str, view: bool) -> std::io::Result<()> {
    let probe = Req { method: "GET".into(), target: "/".into(), headers: vec![], body: vec![], content_length: None, peer: None };
    let mut out = Out::error_page(code, message);
    if view {
        out = out.header("Cache-Control", "no-store");
    }
    write_resp(w, &finish(out, &probe), true)
}

/// Writes one answer, unless the stopping server has already answered "restarting".
fn send(conn: &Registered, w: &mut impl Write, r: &Resp, close: bool) -> std::io::Result<()> {
    conn.claim()?;
    write_resp(w, r, close)?;
    conn.answered();
    Ok(())
}

/// Serve one connection until it closes: a request, its answer, repeat while the client keeps the connection.
fn serve_conn(app: &Arc<App>, stream: TcpStream, conn: &Registered) -> std::io::Result<()> {
    // before the reader, so dropped after it: a view request's bytes are freed before the memory may be read again
    let mut _hold = None;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(WRITE_S)))?;
    let mut w = stream.try_clone()?;
    // fallback: a socket whose addresses cannot be read has no peer; the connector's loopback routes refuse such a request
    let peer = match (stream.peer_addr(), stream.local_addr()) {
        (Ok(p), Ok(l)) => Some(super::http::Peer { addr: p.ip(), server_port: l.port() }),
        // fallback: a socket whose addresses cannot be read has no peer and the connector routes refuse it
        _ => None,
    };
    let mut rd: Rd = BufReader::new(Timed { s: stream, deadline: None });
    loop {
        // wait here for the first byte, so that a stop tells an idle connection from one with a request on the way
        rd.get_mut().deadline = None;
        if rd.fill_buf()?.is_empty() {
            return Ok(());
        }
        conn.begin();
        let mut view = false;
        let (mut req, mut close, expect_continue) = match read_head(&mut rd, &mut view)? {
            Head::Closed => return Ok(()),
            Head::Refused(code, message) => {
                conn.claim()?;
                refuse(&mut w, code, &message, view)?;
                conn.answered();
                return Ok(());
            }
            Head::Request { req, close, expect_continue } => (req, close, expect_continue),
        };
        req.peer = peer;
        // the one place every request passes, the two answered on their own socket below among them
        app.uses.request(&req, when::now());
        if view {
            _hold = Some(super::vpn_view::Hold::new());
            close = true; // the reader and what it buffered go with this request
        }
        if expect_continue {
            w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        // The body is read only when the request is one the router takes a body from, after its Host and CSRF checks; any other
        // body stays unread, so a client cannot hold this thread with one, and the connection closes after the answer.
        if req.content_length.is_some_and(|n| n > 0) {
            if wants_body(&req) {
                let mut body = vec![0u8; req.content_length.expect("checked")];
                rd.read_exact(&mut body)?; // a stalled body ends in the request deadline: the connection closes
                req.body = body;
            } else {
                close = true;
            }
        }
        if req.header("Transfer-Encoding").is_some() {
            close = true;
        }
        // only these two are certainly safe to send again, so only they are told "restarting" when a stop cuts them
        if is_hook_ask(&req) || is_next_wait(&req) {
            conn.repeatable();
        }
        // the hook's ask is held for minutes and must know whether its caller is still there: it writes its own reply
        if is_hook_ask(&req) {
            let mut caller = SocketCaller { s: &mut w, req: &req, conn };
            return std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| super::voice_question::ask(app, &req, &mut caller)))
                // fallback: a panicking handler closes the connection; the panic message is logged and the hook shows the selector
                .unwrap_or_else(|_| Err(std::io::Error::other("the ask handler panicked")));
        }
        // so is the wait for the next held question: a caller that goes away must free its place
        if is_next_wait(&req) {
            let mut caller = SocketCaller { s: &mut w, req: &req, conn };
            return std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| super::voice_question::next(app, &req, &mut caller)))
                // fallback: a panicking handler closes the connection; the panic message is logged
                .unwrap_or_else(|_| Err(std::io::Error::other("the next-question handler panicked")));
        }
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(app, &req)))
            // fallback: a panicking handler answers 500 naming the cause; the panic message is logged
            .unwrap_or_else(|_| Out::text(500, "internal error: the handler panicked (see the server's log)"));
        let resp = finish(out, &req);
        close |= resp.close || app.stop.stopping();
        send(conn, &mut w, &resp, close)?;
        // a stop that began while this was written has passed this connection by, so it closes itself
        if close || app.stop.stopping() {
            return Ok(());
        }
    }
}

/// The socket of a held ask. The connection closes after its one reply.
struct SocketCaller<'a> {
    s: &'a mut TcpStream,
    req: &'a Req,
    conn: &'a Registered,
}

impl super::voice_question::Caller for SocketCaller<'_> {
    /// A closed connection reads as end of file; one still open has nothing to read yet.
    fn gone(&mut self) -> bool {
        let peek = self.s.set_nonblocking(true).and_then(|()| self.s.peek(&mut [0]));
        if let Err(e) = self.s.set_nonblocking(false) {
            eprintln!("job serve: a held question's socket cannot be set back to blocking: {e}");
            return true;
        }
        match peek {
            Ok(n) => n == 0,
            Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
        }
    }
    fn deliver(&mut self, out: Out) -> std::io::Result<()> {
        send(self.conn, self.s, &finish(out, self.req), true)
    }
}

/// Counts a connection while its thread lives.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(listener: TcpListener, app: Arc<App>) {
    let live = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("job serve: cannot accept a connection: {e}");
                std::thread::sleep(Duration::from_millis(100)); // e.g. out of file handles: do not spin
                continue;
            }
        };
        if app.stop.stopping() {
            return; // the listener closes with this loop
        }
        if live.fetch_add(1, Ordering::SeqCst) >= MAX_CONNS {
            live.fetch_sub(1, Ordering::SeqCst);
            eprintln!("job serve: {MAX_CONNS} connections open: refusing one");
            let mut s = stream;
            // fallback: the client is gone or the busy refusal could not be sent; nothing more can be done for it
            let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
            // fallback: the client is gone or the busy refusal could not be sent; nothing more can be done for it
            let _ = refuse_busy(&mut s);
            continue;
        }
        let (slot, app) = (Slot(Arc::clone(&live)), Arc::clone(&app));
        let conn = match app.stop.register(&stream) {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(e) => {
                live.fetch_sub(1, Ordering::SeqCst);
                eprintln!("job serve: cannot keep track of a connection: {e}");
                continue;
            }
        };
        let spawned = std::thread::Builder::new().name("http-conn".into()).spawn(move || {
            let served = serve_conn(&app, stream, &conn);
            drop(conn);
            drop(slot); // the connection stops counting when its thread is done
            if let Err(e) = served {
                use std::io::ErrorKind::*;
                // a client that left, or stalled until the deadline, is not a server fault
                if !matches!(e.kind(), BrokenPipe | ConnectionReset | ConnectionAborted | TimedOut | WouldBlock | UnexpectedEof) {
                    eprintln!("job serve: connection: {e}");
                }
            }
        });
        if let Err(e) = spawned {
            live.fetch_sub(1, Ordering::SeqCst); // the closure, with its slot, was dropped by the failed spawn
            eprintln!("job serve: cannot start a thread for a connection: {e}");
        }
    }
}

fn refuse_busy(w: &mut impl Write) -> std::io::Result<()> {
    let probe = Req { method: "GET".into(), target: "/".into(), headers: vec![], body: vec![], content_length: None, peer: None };
    let mut r = finish(Out::text(503, "too many connections"), &probe);
    r.close = true;
    write_resp(w, &r, true)
}

/// Waits for SIGTERM, then stops softly (`stop`) and ends the process.
fn stop_on_sigterm(app: Arc<App>, addr: std::net::SocketAddr) -> Res<()> {
    let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM]).map_err(|e| Fail::Msg(format!("job serve: cannot watch for SIGTERM: {e}")))?;
    let wait = move || {
        signals.forever().next();
        // before the drain: the sign-in view's helper must be gone when this process ends, and its held request answers at once
        if let Some(views) = app.vpn.as_ref().and_then(|v| v.views()) {
            views.shut();
        }
        let report = app.stop.drain(app.ctx.cfg.stop_grace, addr, || app.voice_q.stop(), |s, out| {
            let probe = Req { method: "GET".into(), target: "/".into(), headers: vec![], body: vec![], content_length: None, peer: None };
            write_resp(s, &finish(out, &probe), true)
        });
        eprintln!("job serve: {report}");
        std::process::exit(0);
    };
    std::thread::Builder::new().name("stop".into()).spawn(wait).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
    Ok(())
}

fn sampler_loop(app: Arc<App>, mut sampler: Sampler) {
    let (done_tx, done_rx) = mpsc::channel::<f64>();
    loop {
        app.wait(app.pace(when::now()).secs());
        for at in done_rx.try_iter() {
            sampler.idle.finished(at);
        }
        if let Some(s) = sample_once(&app, &mut sampler) {
            // the preview server shows what the idle runner would decide and acts on none of it, and parks nothing
            // a stopping server starts nothing: its end would cut it off
            if !crate::core::state::is_shadow() && !app.stop.stopping() {
                act_on(&app, &s, &done_tx);
                super::commands::tick(&app);
                // the agents list decides which nudged sessions are parked
                let agents = s.v.get("agents").and_then(|a| a.as_array()).cloned().unwrap_or_default(); // fallback: a sample without an agents block has no sessions
                super::nudge::park_run(&app, &agents, when::now());
                super::away_wake::maybe_tick(&app, &agents, when::now());
            }
        }
        // at most once a minute, after any sample, failed or not
        if let Err(e) = app.uses.flush_due(when::now()) {
            eprintln!("job serve: use counts: {e}; counts stay in memory, the write is tried again each minute, further failures are only counted");
        }
    }
}

fn sample_once(app: &Arc<App>, sampler: &mut Sampler) -> Option<Arc<Sample>> {
    match sampler.sample(&app.ctx, &app.agents) {
        Ok(s) => {
            let s = Arc::new(s);
            app.plan.spend.add_sample(&s.v);
            app.set_latest(Ok(Arc::clone(&s)));
            Some(s)
        }
        Err(f) => {
            let m = describe(&f);
            eprintln!("job serve: sample failed: {m}");
            app.set_latest(Err(m)); // the status route says so, loudly, until a sample works
            None
        }
    }
}

/// What the idle runner decided: end a "start now" window, or start a held job (off this thread: it checks disks and launches
/// units). `done` gets the time the attempt ended, so the next sample waits for fresh records.
fn act_on(app: &Arc<App>, s: &Sample, done: &mpsc::Sender<f64>) {
    let d = &s.decision;
    if d.end_rush {
        if let Err(f) = auto_held_set(&app.ctx, true, "idle runner") {
            eprintln!("job serve: idle runner: cannot end the start-now window: {}", describe(&f));
        }
    }
    if let Some((id, _rush)) = &d.start {
        let (app, id, done) = (Arc::clone(app), id.clone(), done.clone());
        let (app2, id2, done2) = (Arc::clone(&app), id.clone(), done.clone());
        let spawned = std::thread::Builder::new().name("idle-start".into()).spawn(move || {
            match start_job_auto(&app2.ctx, &id2, "idle auto-start") {
                Ok((_, msg)) => eprintln!("job serve: idle runner: {id2}: {msg}"),
                Err(f) => eprintln!("job serve: idle runner: {id2}: {}", describe(&f)),
            }
            // fallback: the receiver is gone when the server is already stopping
            let _ = done2.send(when::now());
        });
        if let Err(e) = spawned {
            eprintln!("job serve: idle runner: cannot start a thread for {id}: {e}");
            // fallback: the receiver is gone when the server is already stopping
            let _ = done.send(when::now());
        }
    }
}

/// The in-server timers (design section 1): the nightly backup, the hourly away nudge (at :24, not Persistent), and the health
/// checks and the queue watch (every 5 minutes). The upstream poll belongs to the stage that builds it.
fn timer_table(app: &Arc<App>) -> Vec<Timer> {
    let ctx = &app.ctx;
    let (src, dest, keep) = (ctx.state.dir().to_path_buf(), ctx.cfg.backups_dir.clone(), ctx.cfg.backups_keep as usize);
    let (nudge_app, health_app, update_app, watch_app) = (Arc::clone(app), Arc::clone(app), Arc::clone(app), Arc::clone(app));
    let mut table = vec![Timer {
        name: "health",
        schedule: Schedule::Every { minutes: 5 },
        persistent: false,
        action: Box::new(move || super::health::pass(&health_app)),
    }, Timer {
        name: "queue-watch",
        schedule: Schedule::Every { minutes: 5 },
        persistent: false,
        action: Box::new(move || super::queue_watch::timer(&watch_app)),
    }, Timer {
        name: "update",
        schedule: Schedule::Every { minutes: 5 },
        persistent: false,
        action: Box::new(move || super::versions::auto_timer(&update_app)),
    }, Timer {
        name: "backup",
        schedule: Schedule::Daily { hour: 3, minute: 30 },
        persistent: true,
        action: Box::new(move || {
            let d = super::backup::backup_state(&src, &dest, when::now(), keep).map_err(|e| e.to_string())?;
            // fallback: size in the log line only
            Ok(format!("{} ({} kB{})", d.path.display(), std::fs::metadata(&d.path).map(|m| m.len() / 1024).unwrap_or(0), if d.vanished > 0 { format!(", {} files vanished while archiving", d.vanished) } else { String::new() }))
        }),
    }];
    if testrun::allowed(Outside::Claude) {
        table.push(Timer {
            name: "away-nudge",
            schedule: Schedule::Hourly { minute: 24 },
            persistent: false,
            action: Box::new(move || super::nudge::auto_nudge(&nudge_app)),
        });
    }
    table
}

fn timers_loop(timers: Timers, app: Arc<App>) {
    while !app.stop.stopping() {
        if let Err(e) = timers.tick(when::now()) {
            eprintln!("job serve: timers: {e}");
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(TICK_S));
    }
}

/// `job serve`: bind, take the first sample (a failure stops the start), then answer until killed.
pub fn serve(mut ctx: Ctx, host: &str, port: u16) -> Res<i32> {
    fix_malloc_thresholds();
    // a test server run with the account's own home would read the real projects, sessions and add-on apps in the background
    if ctx.test_units && testrun::account_home().map_err(|e| Fail::Msg(format!("job serve: {e}")))? == ctx.home {
        let scratch = ctx.state.dir().join("test-home");
        testrun::hide_home(&mut ctx.cfg, &ctx.home, &scratch);
    }
    match crate::run::choose::choose(true) {
        Ok(c) => eprintln!("job serve: {}", c.line()),
        Err(e) => {
            // the page still works; whatever needs a back-end fails with its error when it is asked
            crate::core::fallback::used("job back-end", e, "a server that shows jobs and answers buttons that need no back-end");
        }
    }
    let app = Arc::new(App::new(ctx.without_support_check()));
    app.wire();
    if !crate::core::state::is_shadow() {
        // one server per state folder: the add-on units are named from the folder, so a second server would run (and stop) the first one's
        let dir = app.ctx.state.dir();
        let path = dir.join("serve.lock");
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(|e| Fail::Msg(format!("job serve: cannot open {}: {e}", path.display())))?;
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a file descriptor this process owns; the descriptor is kept open (leaked) so the lock lasts as long as the process
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Fail::Msg(format!("job serve: a server already runs on this state folder ({}); stop it first", dir.display())));
        }
        std::mem::forget(f);
    }
    let listener = TcpListener::bind((host, port)).map_err(|e| Fail::Msg(format!("job serve: cannot listen on {host}:{port}: {e}")))?;
    if !crate::core::state::is_shadow() {
        // the phone connector's key to its loopback routes: new at every start (a shadow server must not replace the live one's)
        if let Err(e) = super::connector::new_deliver_secret(app.ctx.state.dir()) {
            crate::core::fallback::used("connector delivery secret", e, "a server whose connector routes refuse every call");
        }
    }
    app.docs.load()?;
    let mut sampler = app.sampler(when::now());
    app.storage.start_loops(port == 0).map_err(|e| Fail::Msg(format!("job serve: {e}")))?;
    // Windows is read on its own thread, never while a request or a sample waits
    if let Some(vpn) = app.vpn.clone().filter(|_| !crate::core::state::is_shadow() && testrun::allowed(testrun::Outside::Vpn)) {
        sampler.vpn = Some(Arc::clone(&vpn));
        std::thread::Builder::new().name("vpn".into()).spawn(move || loop {
            vpn.tick(when::now());
            vpn.watch_reconnect(when::now());
            std::thread::sleep(Duration::from_secs_f64(super::vpn::EVERY_S));
        }).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
    }
    // a failed first reading (a slow `nvidia-smi`, say) is reported like any later one, and the server still starts (20 Dec 2026)
    sample_once(&app, &mut sampler);
    super::upstream::handlers::start_threads(&app).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
    let addr = listener.local_addr().map_err(|e| Fail::Msg(format!("job serve: the server has no address: {e}")))?;
    if !crate::core::state::is_shadow() {
        app.voice_q.load(app.ctx.state.dir());
    }
    stop_on_sigterm(Arc::clone(&app), addr)?;
    println!("serving on http://{addr}");
    {
        let app = Arc::clone(&app);
        std::thread::Builder::new().name("accept".into()).spawn(move || accept_loop(listener, app)).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
    }
    {
        let app = Arc::clone(&app);
        std::thread::Builder::new().name("spec-checks".into()).spawn(move || app.docs.run_specs()).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
    }
    super::plan::start_threads(&app).map_err(Fail::Msg)?;
    {
        let app = Arc::clone(&app);
        std::thread::Builder::new().name("status".into()).spawn(move || super::status::refresh_loop(app)).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
    }
    if crate::core::state::is_shadow() {
        eprintln!("job serve: shadow mode (read only): no idle runner, no timers, no unit actions, no add-on commands");
    } else {
        super::tell::start(&app).map_err(|e| Fail::Msg(format!("job serve: {e}")))?;
        super::apps::start_loops(&app, addr).map_err(Fail::Msg)?;
        super::health::set_addr(addr);
        if testrun::allowed(Outside::Claude) {
            let app = Arc::clone(&app);
            std::thread::Builder::new().name("auto-sessions".into()).spawn(move || super::agents_api::auto_sessions_loop(app)).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
        }
        let mut table = timer_table(&app);
        table.extend(super::upstream::handlers::timers(&app));
        let timers = Timers::new(app.ctx.state.dir(), table);
        let stopping = Arc::clone(&app);
        std::thread::Builder::new().name("timers".into()).spawn(move || timers_loop(timers, stopping)).map_err(|e| Fail::Msg(format!("job serve: cannot start a thread: {e}")))?;
    }
    sampler_loop(app, sampler);
    Ok(0)
}

#[cfg(test)]
#[cfg(all(target_os = "linux", target_env = "gnu"))] // apart, so that tools/check_fallbacks.py sees test code
mod tests {
    use std::hint::black_box;

    /// Set in the child process that measures: `fix` calls the function under test first, `default` does not.
    const PROBE: &str = "JOB_TEST_MALLOC_PROBE";

    /// What glibc's allocator did in a fresh process, from `mallinfo2`.
    struct Seen {
        /// Bytes still held from the system after 8 MB in 64 kB blocks were allocated and freed: the arena's free tail.
        kept: usize,
        /// Whether a 3 MB block got its own mapping.
        mapped: bool,
    }

    /// The child's side of [`probe`]; does nothing in an ordinary run.
    #[test]
    fn allocator_probe() {
        let Ok(mode) = std::env::var(PROBE) else { return };
        if mode == "fix" {
            super::fix_malloc_thresholds();
        }
        // a thread of its own, as each connection has: its arena is not the main one
        let line = std::thread::spawn(|| {
            // glibc's defaults raise both thresholds when a mapped block is freed
            drop(black_box(Vec::<u8>::with_capacity(8 << 20)));
            // SAFETY (all three calls): mallinfo2 only reads the allocator's own counters
            let before = unsafe { libc::mallinfo2() };
            // before the small blocks: a request that fits an arena's free space is never mapped
            let big = black_box(Vec::<u8>::with_capacity(3 << 20));
            let mapped = unsafe { libc::mallinfo2() }.hblks > before.hblks;
            drop(big);
            let blocks: Vec<Vec<u8>> = (0..128).map(|_| black_box(Vec::with_capacity(64 << 10))).collect();
            drop(blocks);
            let after = unsafe { libc::mallinfo2() };
            format!("PROBE kept={} mapped={mapped}", after.arena.saturating_sub(before.arena))
        })
        .join()
        .expect("probe thread");
        println!("{line}");
    }

    /// Runs [`allocator_probe`] alone in a new process (the thresholds are process-wide), with no allocator setting but `env`.
    fn probe(mode: &str, env: &[(&str, &str)]) -> Seen {
        let mut c = std::process::Command::new(std::env::current_exe().expect("the test binary"));
        c.args(["--exact", "web::server::tests::allocator_probe", "--nocapture", "--test-threads=1"]).env(PROBE, mode);
        for k in ["MALLOC_MMAP_THRESHOLD_", "MALLOC_TRIM_THRESHOLD_", "GLIBC_TUNABLES"] {
            c.env_remove(k);
        }
        let out = c.envs(env.iter().copied()).output().expect("run the probe");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "probe failed: {text}{}", String::from_utf8_lossy(&out.stderr));
        let line = &text[text.find("PROBE kept=").unwrap_or_else(|| panic!("the probe did not run: {text}"))..];
        let mut words = line.split_whitespace().skip(1).map(|w| w.split_once('=').expect("name=value").1);
        Seen { kept: words.next().expect("kept").parse().expect("bytes"), mapped: words.next().expect("mapped") == "true" }
    }

    // The expected figures are mallopt(3)'s: a block from the mmap threshold up is mapped on its own; a free tail above the
    // trim threshold is given back; both thresholds rise on freeing a mapped block unless one of them was set.

    #[test]
    fn without_the_call_the_free_tail_stays_and_a_3_mb_block_comes_from_an_arena() {
        let s = probe("default", &[]);
        assert!(s.kept >= 7 << 20, "glibc kept only {} bytes: these probes no longer tell the two apart", s.kept);
        assert!(!s.mapped);
    }

    #[test]
    fn with_the_call_the_free_tail_is_trimmed_and_a_3_mb_block_is_mapped() {
        let s = probe("fix", &[]);
        assert!(s.kept <= 2 << 20, "{} bytes kept", s.kept);
        assert!(s.mapped, "a 3 MB block came from an arena: the threshold moved");
    }

    #[test]
    fn a_trim_threshold_from_the_environment_wins() {
        for env in [("MALLOC_TRIM_THRESHOLD_", "33554432"), ("GLIBC_TUNABLES", "glibc.malloc.trim_threshold=33554432")] {
            let s = probe("fix", &[env]);
            assert!(s.kept >= 7 << 20, "{env:?}: only {} bytes kept", s.kept);
            assert!(s.mapped, "{env:?}: the mmap threshold is still fixed");
        }
    }

    #[test]
    fn an_mmap_threshold_from_the_environment_wins() {
        for env in [("MALLOC_MMAP_THRESHOLD_", "33554432"), ("GLIBC_TUNABLES", "glibc.malloc.check=0:glibc.malloc.mmap_threshold=33554432")] {
            let s = probe("fix", &[env]);
            assert!(!s.mapped, "{env:?}: a 3 MB block was mapped");
            assert!(s.kept <= 2 << 20, "{env:?}: the trim threshold is still fixed, {} bytes kept", s.kept);
        }
    }
}
