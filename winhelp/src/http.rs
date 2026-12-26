//! The little HTTP the helper speaks: one request per connection (no keep-alive), a small body, and the Host and origin checks the
//! dashboard's command cards use (src/web/http.rs in the `job` crate: `host_ok`, `csrf_ok`).

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;

/// Request bodies over this size are refused (a Start tap sends a token of 32 characters).
pub const MAX_BODY: usize = 4096;
const MAX_HEAD: usize = 16 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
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

pub fn read(stream: &mut TcpStream) -> Result<Req, String> {
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    let mut head = 0usize;
    r.read_line(&mut line).map_err(|e| format!("reading the request line: {e}"))?;
    head += line.len();
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return Err(format!("bad request line {line:?}"));
    };
    let mut req = Req { method: method.to_string(), path: path.to_string(), ..Req::default() };
    loop {
        let mut h = String::new();
        let n = r.read_line(&mut h).map_err(|e| format!("reading a header: {e}"))?;
        head += n;
        if n == 0 || head > MAX_HEAD {
            return Err("the request head is cut short or too long".into());
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').ok_or_else(|| format!("bad header line {h:?}"))?;
        req.headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let len = match req.header("Content-Length") {
        Some(v) => v.parse::<usize>().map_err(|e| format!("Content-Length {v:?}: {e}"))?,
        None => 0, // fallback: no Content-Length means no body, as HTTP says
    };
    if len > MAX_BODY {
        return Err(format!("a body of {len} bytes is over the limit of {MAX_BODY}"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(|e| format!("reading the body: {e}"))?;
    req.body = String::from_utf8(body).map_err(|e| format!("the body is not UTF-8: {e}"))?;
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

/// Where a tap came from, for the record: the Tailscale name means another device (the phone), a loopback name this PC.
pub fn device(host: &str) -> &'static str {
    if host_name(host).ends_with(".ts.net") {
        "through Tailscale (phone or another device)"
    } else {
        "on this PC"
    }
}

/// The checks every action passes, before its token is looked at. Err names the failed check.
pub fn action_ok(req: &Req) -> Result<(), &'static str> {
    let host = req.header("Host").ok_or("no Host header")?;
    if !host_ok(host) {
        return Err("Host is not this PC or its Tailscale name");
    }
    // a custom header: a page of another site cannot send it without a CORS preflight, which the helper never grants
    if req.header("X-Requested-By") != Some("workstation-helper") {
        return Err("the X-Requested-By header is missing");
    }
    let origin = req.header("Origin").ok_or("no Origin header")?;
    if !netloc(origin).eq_ignore_ascii_case(host) {
        return Err("Origin is not this page's own address");
    }
    match req.header("Sec-Fetch-Site") {
        Some(s) if !s.eq_ignore_ascii_case("same-origin") => Err("Sec-Fetch-Site is not same-origin"),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(h: &[(&str, &str)]) -> Req {
        Req { method: "POST".into(), path: "/winhelp/start".into(), headers: h.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), body: String::new() }
    }

    #[test]
    fn hosts() {
        assert!(host_ok("localhost:8765"));
        assert!(host_ok("127.0.0.1:8765"));
        assert!(host_ok("[::1]:8765"));
        assert!(host_ok("pc.example.ts.net:8443"));
        assert!(!host_ok("evil.example:8765"));
        assert!(!host_ok("ts.net.evil.example"));
        assert_eq!(device("pc.example.ts.net:8443"), "through Tailscale (phone or another device)");
        assert_eq!(device("localhost:8765"), "on this PC");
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
    }

    #[test]
    fn form_and_route() {
        let r = Req { path: "/winhelp/state?x=1".into(), body: "a=1&token=abc".into(), ..Req::default() };
        assert_eq!(r.route(), "/winhelp/state");
        assert_eq!(r.form("token"), Some("abc"));
        assert_eq!(r.form("b"), None);
    }
}
