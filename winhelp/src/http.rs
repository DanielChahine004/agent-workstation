//! The little HTTP the helper speaks: one request per connection (no keep-alive), a bounded head and body read within one deadline, and
//! the Host and origin checks the dashboard's command cards use (src/web/http.rs in the `job` crate: `host_ok`, `csrf_ok`).

use std::cell::Cell;
use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::rc::Rc;
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// Request bodies over this size are refused (a Start request sends a token of 32 characters).
pub const MAX_BODY: usize = 4096;
/// The request line and headers together.
pub const MAX_HEAD: usize = 16 * 1024;
/// The whole request must arrive within this time of its first byte, however slowly the rest comes.
pub const DEADLINE: Duration = Duration::from_secs(5);
/// A connection that sends nothing is closed after this long (a browser's idle preconnect).
pub const IDLE: Duration = Duration::from_secs(5);
/// After an answer is written, at most this many unread request bytes are taken in before the connection closes, so they cannot turn
/// the answer into a reset (closing a socket with unread bytes sends a reset, which can discard the answer the client has not read).
pub const LINGER_BYTES: usize = 64 * 1024;
/// ... and the connection waits at most this long for the client to finish.
pub const LINGER: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// The TCP peer is a loopback address (the Tailscale proxy on this PC connects so); set by `read`.
    pub peer_loopback: bool,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The path without its query.
    pub fn route(&self) -> &str {
        self.path.split(['?', '#']).next().expect("split yields a first piece")
    }

    /// A field of a form body (`a=1&b=2`); tokens are hex, so no unescaping is needed and none is done.
    pub fn form(&self, name: &str) -> Option<&str> {
        self.body.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
    }
}

/// A stream whose every read waits only for what is left of its limit: `idle` from the start until the first byte, then `request` from
/// that first byte.
struct Timed<'a> {
    s: &'a TcpStream,
    start: Instant,
    idle: Duration,
    request: Duration,
    /// When the first byte came.
    first: Rc<Cell<Option<Instant>>>,
    /// Bytes taken in so far, shared with `read`: a failure with none is an idle connection, not a bad request.
    got: Rc<Cell<usize>>,
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // fallback: before the first byte the limit is the idle one (named in the struct's doc)
        let end = self.first.get().map_or(self.start + self.idle, |f| f + self.request);
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the request did not arrive within its deadline"));
        }
        self.s.set_read_timeout(Some(left))?;
        let mut s = self.s;
        let n = s.read(buf)?;
        if n > 0 && self.first.get().is_none() {
            self.first.set(Some(Instant::now()));
        }
        self.got.set(self.got.get() + n);
        Ok(n)
    }
}

/// Why a request was not read. The text of `Bad` is for the helper's own log; no client ever gets it.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadErr {
    /// Nothing at all came before the connection failed, timed out or closed (a browser's idle preconnect): closed with no answer.
    Idle,
    /// Part of a request came, or a request that cannot be served.
    Bad(String),
}

impl std::fmt::Display for ReadErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadErr::Idle => write!(f, "no request came on the connection"),
            ReadErr::Bad(s) => write!(f, "{s}"),
        }
    }
}

/// The answer to a request that cannot be served: short, plain, no internal text, a way back.
pub const BAD_PAGE: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Workstation</title></head>\
<body style=\"font:16px system-ui,sans-serif;padding:24px\"><p>That request could not be read.</p><p><a href=\"/\" style=\"display:inline-block;padding:12px 0\">Back to the start page</a></p></body></html>";

/// Reads one request: at most `MAX_HEAD + MAX_BODY` bytes, all within `request` of the first byte; `IDLE` is waited for that byte.
pub fn read(stream: &TcpStream, request: Duration) -> Result<Req, ReadErr> {
    read_with(stream, IDLE, request)
}

/// `read`, with the wait for the first byte given.
pub fn read_with(stream: &TcpStream, idle: Duration, request: Duration) -> Result<Req, ReadErr> {
    let got = Rc::new(Cell::new(0usize));
    let timed = Timed { s: stream, start: Instant::now(), idle, request, first: Rc::new(Cell::new(None)), got: got.clone() };
    let mut r = BufReader::new(timed.take((MAX_HEAD + MAX_BODY) as u64));
    let mut head = 0usize;
    // a failure before any byte came is an idle connection; after some bytes it is a bad request
    let fail = |why: String| if got.get() == 0 { ReadErr::Idle } else { ReadErr::Bad(why) };
    let mut line = || -> Result<String, ReadErr> {
        let mut l = String::new();
        r.read_line(&mut l).map_err(|e| fail(format!("reading the request head: {e}")))?;
        head += l.len();
        if !l.ends_with('\n') || head > MAX_HEAD {
            return Err(fail("the request head is cut short or over its limit".into()));
        }
        Ok(l.trim_end_matches(['\r', '\n']).to_string())
    };
    let first = line()?;
    let mut parts = first.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return Err(ReadErr::Bad(format!("bad request line {first:?}")));
    };
    let mut req = Req { method: method.to_string(), path: path.to_string(), ..Req::default() };
    loop {
        let h = line()?;
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').ok_or_else(|| ReadErr::Bad(format!("bad header line {h:?}")))?;
        req.headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let len = match req.header("Content-Length") {
        Some(v) => v.parse::<usize>().map_err(|e| ReadErr::Bad(format!("Content-Length {v:?}: {e}")))?,
        None => 0, // fallback: no Content-Length means no body, as HTTP says
    };
    if len > MAX_BODY {
        return Err(ReadErr::Bad(format!("a body of {len} bytes is over the limit of {MAX_BODY}")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(|e| ReadErr::Bad(format!("reading the body: {e}")))?;
    req.body = String::from_utf8(body).map_err(|e| ReadErr::Bad(format!("the body is not UTF-8: {e}")))?;
    // fallback: a peer address that cannot be read counts as not loopback, so its X-Forwarded-For is not trusted
    req.peer_loopback = stream.peer_addr().is_ok_and(|a| a.ip().is_loopback());
    Ok(req)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resp {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

impl Resp {
    pub fn new(status: u16, content_type: &'static str, body: impl Into<String>) -> Resp {
        Resp { status, content_type, body: body.into() }
    }

    pub fn text(status: u16, body: impl Into<String>) -> Resp {
        Resp::new(status, "text/plain; charset=utf-8", body)
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        421 => "Misdirected Request",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// Every answer carries `X-Workstation-Helper: stopped`: the dashboard page (web/index.html) reads it on its status poll and moves to the
/// helper's page, and the helper's own page reads its absence as "the dashboard is back".
pub fn write(stream: &mut TcpStream, r: &Resp) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Workstation-Helper: stopped\r\n\
         X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'\r\n\
         Connection: close\r\n\r\n",
        r.status,
        reason(r.status),
        r.content_type,
        r.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(r.body.as_bytes())?;
    stream.flush()
}

/// Ends a connection after its answer: closes the write side (the client sees the end of the answer), then reads what the client still
/// sends until it closes, `LINGER_BYTES` have come or `LINGER` has passed. Ending by the byte or time limit is the design, not a fault.
pub fn finish(s: &mut TcpStream) -> std::io::Result<()> {
    s.shutdown(std::net::Shutdown::Write)?;
    let end = Instant::now() + LINGER;
    let mut left = LINGER_BYTES;
    let mut buf = [0u8; 4096];
    while left > 0 {
        let wait = end.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            break;
        }
        s.set_read_timeout(Some(wait))?;
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => left = left.saturating_sub(n),
            // fallback: the time limit ends the wait; the answer is already written and the close follows (named in the doc above)
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Host without its port, lower case, brackets of an IPv6 literal removed.
pub fn host_name(host: &str) -> String {
    let h = match host.rsplit_once(':') {
        Some((a, p)) if p.chars().all(|c| c.is_ascii_digit()) => a,
        _ => host,
    };
    h.trim_matches(|c| c == '[' || c == ']').to_lowercase()
}

/// This PC's own names, or a Tailscale name (`tailscale serve` shows the page on the phone); anything else is a DNS-rebinding page.
pub fn host_ok(host: &str) -> bool {
    let h = host_name(host);
    matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1") || h.ends_with(".ts.net")
}

/// `scheme://netloc/...` -> netloc; "" when the text has no `//`.
pub fn netloc(url: &str) -> &str {
    match url.split_once("//") {
        Some((_, rest)) => rest.split(['/', '?', '#']).next().expect("split yields a first piece"),
        None => "",
    }
}

/// Which address a request came through, for the record: all that is known. A loopback name is this PC; a Tailscale name is the
/// private network, and with it the device's Tailscale address as the Tailscale proxy reported it (`X-Forwarded-For`), read only when
/// the TCP peer is loopback, which is how tailscale serve connects. A local program can still send the header. It says nothing about
/// who or what asked.
pub fn via(req: &Req) -> String {
    let host = req.header("Host").unwrap_or_default(); // fallback: no Host gives "", which is not a Tailscale name: this PC (the Host check refuses it before any Start)
    if !host_name(host).ends_with(".ts.net") {
        return "from this PC".into();
    }
    match claimed_address(req) {
        Some(ip) => format!("from {ip} (as the request claimed)"),
        // fallback: no usable client address came with the request; the record names the Host the request claimed
        None if req.peer_loopback => "through a Tailscale name (as the request claimed)".into(),
        // fallback: a peer that is not local; nothing in the request is trusted, the record names the network only
        None => "over the private network (Tailscale)".into(),
    }
}

/// The client address a request claims in `X-Forwarded-For`: the last value of the last such header (the one the nearest proxy added;
/// earlier ones can be written by anybody), with `::ffff:a.b.c.d` read as `a.b.c.d`. Only for a Tailscale Host and a loopback peer.
fn claimed_address(req: &Req) -> Option<std::net::IpAddr> {
    if !req.peer_loopback || !host_name(req.header("Host")?).ends_with(".ts.net") {
        return None;
    }
    let last = req.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("X-Forwarded-For")).flat_map(|(_, v)| v.split(',')).next_back()?;
    // fallback: a value that is not an IP address is dropped, and the record names the network only
    let ip = last.trim().parse::<std::net::IpAddr>().ok()?;
    Some(match ip {
        // fallback: a v6 address that is not v4-mapped stays as it is
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
        v4 => v4,
    })
}

/// The checks before a token is issued or taken: this PC's or its Tailscale name, the custom header (a page of another site cannot
/// send it without a CORS preflight, which the helper never grants), and same-origin when the browser says where a request is from.
/// They keep other websites out; they cannot tell a person's tap from a program on this PC (README, "Actions").
pub fn same_page(req: &Req) -> Result<(), &'static str> {
    let host = req.header("Host").ok_or("no Host header")?;
    if !host_ok(host) {
        return Err("Host is not this PC or its Tailscale name");
    }
    if req.header("X-Requested-By") != Some("workstation-helper") {
        return Err("the X-Requested-By header is missing");
    }
    match req.header("Sec-Fetch-Site") {
        Some(s) if !s.eq_ignore_ascii_case("same-origin") => Err("Sec-Fetch-Site is not same-origin"),
        _ => Ok(()),
    }
}

/// `same_page`, and an Origin equal to the Host (a POST always carries one from a browser).
pub fn action_ok(req: &Req) -> Result<(), &'static str> {
    same_page(req)?;
    let host = req.header("Host").expect("same_page checked the Host header");
    let origin = req.header("Origin").ok_or("no Origin header")?;
    if !netloc(origin).eq_ignore_ascii_case(host) {
        return Err("Origin is not this page's own address");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    fn req(h: &[(&str, &str)]) -> Req {
        Req { method: "POST".into(), path: "/winhelp/start".into(), headers: h.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), body: String::new(), ..Req::default() }
    }

    #[test]
    fn hosts() {
        assert!(host_ok("localhost:8765"));
        assert!(host_ok("127.0.0.1:8765"));
        assert!(host_ok("[::1]:8765"));
        assert!(host_ok("pc.example.ts.net:8443"));
        assert!(!host_ok("evil.example:8765"));
        assert!(!host_ok("ts.net.evil.example"));
        let with = |host: &str| Req { headers: vec![("Host".into(), host.into())], ..Req::default() };
        assert_eq!(via(&with("pc.example.ts.net:8443")), "over the private network (Tailscale)");
        assert_eq!(via(&with("localhost:8765")), "from this PC");
    }

    /// Server review 3: X-Forwarded-For is read only for a loopback peer and a Tailscale Host; the last value counts (the nearest proxy's,
    /// the earlier ones can be written by anybody); a v4-mapped address reads as v4.
    #[test]
    fn the_claimed_address_is_the_last_value_and_only_from_tailscale() {
        let ask = |host: &str, xff: &[&str], loopback: bool| {
            let mut headers = vec![("Host".to_string(), host.to_string())];
            headers.extend(xff.iter().map(|v| ("X-Forwarded-For".to_string(), v.to_string())));
            via(&Req { headers, peer_loopback: loopback, ..Req::default() })
        };
        let ts = "pc.example.ts.net:8443";
        assert_eq!(ask(ts, &["100.64.1.2"], true), "from 100.64.1.2 (as the request claimed)");
        assert_eq!(ask(ts, &["9.9.9.9, 100.64.1.2"], true), "from 100.64.1.2 (as the request claimed)", "a list: the last");
        assert_eq!(ask(ts, &["9.9.9.9", "100.64.1.2"], true), "from 100.64.1.2 (as the request claimed)", "two headers: the last");
        assert_eq!(ask(ts, &["::ffff:100.64.1.2"], true), "from 100.64.1.2 (as the request claimed)", "v4-mapped");
        assert_eq!(ask(ts, &["fd7a:115c::1"], true), "from fd7a:115c::1 (as the request claimed)", "a real v6 stays");
        assert_eq!(ask("localhost:8765", &["100.64.1.2"], true), "from this PC", "Host localhost: ignored");
        assert_eq!(ask(ts, &["100.64.1.2"], false), "over the private network (Tailscale)", "not a loopback peer");
        assert_eq!(ask(ts, &["100.64.1.2, <b>x</b>"], true), "through a Tailscale name (as the request claimed)", "last value not an address");
        assert_eq!(ask(ts, &[], true), "through a Tailscale name (as the request claimed)", "no header at all");
    }

    #[test]
    fn action_checks() {
        let good = [("Host", "localhost:8765"), ("Origin", "http://localhost:8765"), ("X-Requested-By", "workstation-helper"), ("Sec-Fetch-Site", "same-origin")];
        assert_eq!(action_ok(&req(&good)), Ok(()));
        let mut r = req(&good);
        r.headers[1].1 = "http://evil.example".into();
        assert!(action_ok(&r).is_err(), "foreign origin");
        let mut r = req(&good);
        r.headers.remove(2);
        assert!(action_ok(&r).is_err(), "no custom header");
        assert!(same_page(&r).is_err(), "no custom header, no token either");
        let mut r = req(&good);
        r.headers[0].1 = "evil.example:8765".into();
        r.headers[1].1 = "http://evil.example:8765".into();
        assert!(action_ok(&r).is_err(), "rebinding host");
        let mut r = req(&good);
        r.headers.remove(1);
        assert!(action_ok(&r).is_err(), "no origin");
        let mut r = req(&good);
        r.headers[3].1 = "cross-site".into();
        assert!(action_ok(&r).is_err(), "cross-site fetch");
        assert!(same_page(&r).is_err(), "cross-site fetch gets no token");
    }

    #[test]
    fn form_and_route() {
        let r = Req { path: "/winhelp/state?x=1".into(), body: "a=1&token=abc".into(), ..Req::default() };
        assert_eq!(r.route(), "/winhelp/state");
        assert_eq!(r.form("token"), Some("abc"));
        assert_eq!(r.form("b"), None);
    }

    /// A connected pair: the client end and the server end.
    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        (c, s)
    }

    #[test]
    fn a_head_with_no_line_end_stops_at_the_limit() {
        let (mut c, s) = pair();
        // 64 MB with no line end: the reader must stop near its limit, not take it all in (review A5: 200 MB took 208 MB)
        let t = std::thread::spawn(move || {
            let chunk = vec![b'a'; 64 * 1024];
            let mut sent = 0usize;
            for _ in 0..1024 {
                if c.write_all(&chunk).is_err() {
                    break;
                }
                sent += chunk.len();
            }
            sent
        });
        assert!(read(&s, Duration::from_secs(5)).is_err());
        drop(s);
        let sent = t.join().unwrap();
        assert!(sent < 32 << 20, "the reader took {sent} bytes in");
    }

    #[test]
    fn many_short_headers_past_the_limit_are_refused() {
        let (mut c, s) = pair();
        let mut raw = String::from("GET / HTTP/1.1\r\n");
        while raw.len() <= MAX_HEAD {
            raw.push_str("X-A: b\r\n");
        }
        raw.push_str("\r\n");
        c.write_all(raw.as_bytes()).unwrap();
        assert!(read(&s, Duration::from_secs(5)).is_err());
    }

    #[test]
    fn a_slow_drip_ends_at_the_deadline() {
        let (mut c, s) = pair();
        // one byte every 50 ms never trips a per-read timeout; the whole-request deadline (here 300 ms) must end it
        let t = std::thread::spawn(move || {
            for b in b"GET /winhelp/ HTTP/1.1\r\nHost: localhost\r\n".iter().cycle().take(200) {
                if c.write_all(&[*b]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let at = std::time::Instant::now();
        let e = read(&s, Duration::from_millis(300)).unwrap_err().to_string();
        assert!(at.elapsed() < Duration::from_secs(3), "the deadline ends the request: {:?}", at.elapsed());
        assert!(e.contains("deadline") || e.contains("timed out") || e.contains("os error"), "{e}");
        drop(s);
        t.join().unwrap();
    }

    /// Server review 5: the request's time counts from its first byte; the wait before it is the idle limit, which is longer.
    #[test]
    fn the_request_time_counts_from_the_first_byte() {
        let (mut c, s) = pair();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800)); // longer than the request time, shorter than the idle limit
            c.write_all(b"GET /winhelp/ HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            c
        });
        let r = read(&s, Duration::from_millis(600));
        let _c = t.join().unwrap();
        assert_eq!(r.expect("the request reads").path, "/winhelp/");
    }

    /// Server review 5: a silent connection ends at the idle limit as Idle (no answer), whatever the request time.
    #[test]
    fn a_silent_connection_ends_at_the_idle_limit() {
        let (_c, s) = pair();
        let at = Instant::now();
        let r = read_with(&s, Duration::from_millis(300), Duration::from_secs(30));
        assert_eq!(r, Err(ReadErr::Idle));
        assert!(at.elapsed() < Duration::from_secs(3), "{:?}", at.elapsed());
    }

    #[test]
    fn a_whole_request_reads() {
        let (mut c, s) = pair();
        c.write_all(b"POST /winhelp/start HTTP/1.1\r\nHost: localhost:8765\r\nContent-Length: 7\r\n\r\ntoken=x").unwrap();
        let r = read(&s, Duration::from_secs(5)).unwrap();
        assert_eq!((r.method.as_str(), r.route(), r.form("token")), ("POST", "/winhelp/start", Some("x")));
    }
}
