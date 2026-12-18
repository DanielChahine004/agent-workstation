//! `/apps/<name>/api/*` to the add-on's own server on `127.0.0.1:<port>`. One request, one connection (`HTTP/1.0`, so the answer
//! is not chunked and ends where the connection does). The answer is read whole (at most 32 MB, at most 60 s): an add-on that
//! streams (server-sent events) is not served this way.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const BODY_MAX: usize = 32 << 20;
const READ_S: u64 = 60;

/// One call to an add-on: where it listens, the secret it was started with and the request to pass on.
#[derive(Clone, Copy)]
pub struct Call<'a> {
    pub port: u16,
    pub secret: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub content_type: Option<&'a str>,
    pub accept: Option<&'a str>,
    pub body: &'a [u8],
}

pub struct Up {
    pub code: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A header value that cannot break the request structure.
fn clean(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|c| c == b'\t' || (0x20..0x7f).contains(&c))
}

/// Connect to the add-on's port, trying again until `wait_s` pass (a command that was just started needs a moment to listen).
fn connect(port: u16, wait_s: f64) -> Result<TcpStream, String> {
    let addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
    let t0 = Instant::now();
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
            Ok(s) => return Ok(s),
            Err(e) => {
                if t0.elapsed().as_secs_f64() >= wait_s {
                    return Err(format!("nothing answers on 127.0.0.1:{port} ({e}); the add-on's command is not running or does not listen there"));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Send one request and read the answer. `secret` is the add-on's `$JOB_APP_SECRET`, sent as `X-Job-App-Secret`: the add-on refuses a call without it. `path` is the upstream path and query as the client sent it (checked printable).
pub fn forward(c: &Call, wait_s: f64) -> Result<Up, String> {
    let Call { port, secret, method, path, content_type, accept, body } = *c;
    if !path.starts_with('/') || !path.bytes().all(|c| (0x21..0x7f).contains(&c)) {
        return Err(format!("the path {path:?} cannot be sent"));
    }
    let mut s = connect(port, wait_s)?;
    s.set_read_timeout(Some(Duration::from_secs(READ_S))).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
    let mut head = format!("{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nX-Job-App-Secret: {secret}\r\n");
    for (k, v) in [("Content-Type", content_type), ("Accept", accept)] {
        if let Some(v) = v.filter(|v| clean(v)) {
            head += &format!("{k}: {v}\r\n");
        }
    }
    if method == "POST" {
        head += &format!("Content-Length: {}\r\n", body.len());
    }
    head += "\r\n";
    s.write_all(head.as_bytes()).and_then(|()| s.write_all(body)).map_err(|e| format!("cannot send to 127.0.0.1:{port}: {e}"))?;
    let mut raw = vec![];
    let n = s.take(BODY_MAX as u64 + 1).read_to_end(&mut raw).map_err(|e| format!("cannot read the answer of 127.0.0.1:{port}: {e}"))?;
    if n > BODY_MAX {
        return Err(format!("the answer of 127.0.0.1:{port} is over {} MB", BODY_MAX >> 20));
    }
    parse(&raw)
}

pub fn parse(raw: &[u8]) -> Result<Up, String> {
    let at = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("the add-on's answer has no header end")?;
    let head = String::from_utf8_lossy(&raw[..at]).into_owned();
    // a line ends with CRLF only: a bare CR or LF inside a line would split a header (and could push the sandbox header into the body)
    if head.split("\r\n").any(|l| l.contains(['\r', '\n']) || l.bytes().any(|c| (c < 0x20 && c != b'\t') || c == 0x7f)) {
        return Err("the add-on's answer has a control character inside a header line".into());
    }
    let mut lines = head.split("\r\n");
    let status = lines.next().expect("split yields a piece");
    let word = status.split_whitespace().nth(1).filter(|_| status.starts_with("HTTP/")).ok_or_else(|| format!("the add-on's status line {status:?} is not HTTP"))?;
    let code: u16 = word.parse().map_err(|_| format!("the add-on's status line {status:?} has no status code"))?;
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    let mut body = raw[at + 4..].to_vec();
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked")) {
        body = unchunk(&body)?;
    }
    Ok(Up { code, headers, body })
}

fn unchunk(b: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    let mut i = 0;
    loop {
        let eol = b[i..].windows(2).position(|w| w == b"\r\n").ok_or("a chunked answer ends inside a chunk size")? + i;
        let size = usize::from_str_radix(String::from_utf8_lossy(&b[i..eol]).split(';').next().expect("split yields a piece").trim(), 16).map_err(|_| "a chunk size is not hexadecimal".to_string())?;
        i = eol + 2;
        if size == 0 {
            return Ok(out);
        }
        let end = i.checked_add(size).filter(|e| *e <= b.len()).ok_or("a chunked answer ends inside a chunk")?;
        out.extend_from_slice(&b[i..end]);
        i = end + 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_answer() {
        let u = parse(b"HTTP/1.0 201 Created\r\nContent-Type: text/plain\r\nX-A: b\r\n\r\nhello").unwrap();
        assert_eq!((u.code, u.body.as_slice()), (201, &b"hello"[..]));
        assert_eq!(u.headers[0], ("Content-Type".to_string(), "text/plain".to_string()));
        assert!(parse(b"nonsense").is_err());
        assert!(parse(b"FTP/1 200\r\n\r\n").is_err());
    }

    #[test]
    fn a_bare_newline_in_a_header_is_refused() {
        assert!(parse(b"HTTP/1.0 200 OK\r\nContent-Type: text/plain\nX-Evil: 1\n\n<b>\r\n\r\nabc").is_err());
    }

    #[test]
    fn unchunks() {
        let u = parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!(u.body, b"abcde");
        assert!(parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err());
    }

    #[test]
    fn a_closed_port_is_an_error_naming_the_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let e = forward(&Call { port, secret: "s", method: "GET", path: "/api/x", content_type: None, accept: None, body: b"" }, 0.0).err().unwrap();
        assert!(e.contains(&format!("127.0.0.1:{port}")), "{e}");
    }

    #[test]
    fn a_path_with_a_space_or_newline_is_refused() {
        assert!(forward(&Call { port: 1, secret: "s", method: "GET", path: "/a b", content_type: None, accept: None, body: b"" }, 0.0).is_err());
        assert!(forward(&Call { port: 1, secret: "s", method: "GET", path: "/a\r\nX: y", content_type: None, accept: None, body: b"" }, 0.0).is_err());
    }
}
