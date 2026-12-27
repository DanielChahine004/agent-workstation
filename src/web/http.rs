//! What the HTTP layer decides without a socket: the request and answer types, the Host and CSRF rules, security headers,
//! ETag matching, gzip, query parsing (job.py `ServeMixin`, `asset_reply`, `security_headers`, `csrf_ok`, `host_ok`).

use super::pyurl::split_target;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;
use std::io::Write;

/// One request, already read from the socket.
pub struct Req {
    pub method: String,
    /// The request target as sent: path and query.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The `Content-Length` header, if any (the body was read up to it).
    pub content_length: Option<usize>,
    /// Who sent it and which port of this server it reached; `None` for a request that was not read from a socket. Only the
    /// connector's loopback routes read it.
    pub peer: Option<Peer>,
}

/// The other end of a connection and the local port it connected to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Peer {
    pub addr: std::net::IpAddr,
    pub server_port: u16,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The path of the target as `urllib.parse.urlsplit(target).path` reads it (an absolute-form target gives its path). The
    /// route functions run only after `split_target` accepted the target, so a failure here is a bug.
    pub fn path(&self) -> String {
        split_target(&self.target).expect("the router checked the request target").0
    }

    /// The query of the target as `urlsplit(target).query` reads it.
    pub fn query(&self) -> String {
        split_target(&self.target).expect("the router checked the request target").1
    }

    /// The first value of a query parameter; blank values count as absent (Python's `parse_qs`).
    pub fn param(&self, name: &str) -> Option<String> {
        parse_qs(&self.query()).into_iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    pub fn accepts_gzip(&self) -> bool {
        self.header("Accept-Encoding").is_some_and(|v| v.contains("gzip"))
    }

    /// Host without its port, lower case, brackets of an IPv6 literal removed (job.py `host_ok`).
    pub fn host_name(&self) -> String {
        // fallback: a request with no Host header has an empty one; the Host check then refuses it
        host_name(self.header("Host").unwrap_or(""))
    }
}

pub fn host_name(host: &str) -> String {
    // fallback: a Host with no colon is the host name alone
    let h = host.rsplit_once(':').map_or(host, |(a, _)| a);
    h.trim_matches(|c| c == '[' || c == ']').to_lowercase()
}

/// This PC's own names, or the Tailscale name (`tailscale serve` shows the page on the phone); anything else is a
/// DNS-rebinding page.
pub fn host_ok(host_header: &str) -> bool {
    let h = host_name(host_header);
    matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1") || h.ends_with(".ts.net")
}

/// The dashboard POST rule: the custom header, and a same-host Origin when the browser sends one.
pub fn csrf_ok(host: Option<&str>, origin: Option<&str>, requested_by: Option<&str>) -> bool {
    if requested_by != Some("jobs-dashboard") {
        return false;
    }
    match origin {
        // fallback: a request with no Host header has an empty one; the Host check then refuses it
        Some(o) if !o.is_empty() => netloc(o).to_lowercase() == host.unwrap_or("").to_lowercase(),
        _ => true,
    }
}

/// `urlsplit(url).netloc`.
pub fn netloc(url: &str) -> &str {
    let rest = match url.find("//") {
        Some(i) if url[..i].is_empty() || (url[..i].ends_with(':') && url[..i - 1].chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))) => &url[i + 2..],
        _ => return "",
    };
    // fallback: a split always yields a first piece; the default is never used
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

/// Python's `urllib.parse.unquote` for one query part: `%XX` and `+` as space; bad UTF-8 becomes U+FFFD.
fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && b.get(i + 1).is_some_and(u8::is_ascii_hexdigit) && b.get(i + 2).is_some_and(u8::is_ascii_hexdigit) => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).expect("two hex digits"));
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `parse_qs`: `(name, value)` pairs in order; a pair with a blank value is dropped.
pub fn parse_qs(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            let (k, v) = (unquote(k), unquote(v));
            (!v.is_empty()).then_some((k, v))
        })
        .collect()
}

/// What a route hands back, before the common headers, gzip and length are added.
pub struct Out {
    pub code: u16,
    pub body: Vec<u8>,
    /// None only for a 304.
    pub ctype: Option<String>,
    /// Compress when the client accepts and the body is over 1 kB.
    pub gz: bool,
    /// The body is already gzip.
    pub encoded: bool,
    pub headers: Vec<(String, String)>,
    /// Python's `send_error` page: the status text is this message; no cache or hardening headers; the connection closes after it.
    pub bare: Option<String>,
}

impl Out {
    pub fn new(code: u16, body: impl Into<Vec<u8>>, ctype: &str) -> Out {
        Out { code, body: body.into(), ctype: Some(ctype.to_string()), gz: false, encoded: false, headers: vec![], bare: None }
    }

    /// `BaseHTTPRequestHandler.send_error(code, message)`: the HTML error page, answered with the message as the status text.
    pub fn error_page(code: u16, message: &str) -> Out {
        Out { bare: Some(message.to_string()), ..Out::new(code, super::pyurl::error_page(code, message), "text/html;charset=utf-8") }
    }

    pub fn text(code: u16, body: &str) -> Out {
        Out::new(code, body, "text/plain")
    }

    pub fn json(code: u16, v: &Value) -> Out {
        Out::new(code, serde_json::to_vec(v).expect("a JSON value always serialises"), "application/json")
    }

    pub fn gz(mut self) -> Out {
        self.gz = true;
        self
    }

    pub fn header(mut self, k: &str, v: &str) -> Out {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }
}

/// An answer ready to write.
pub struct Resp {
    pub code: u16,
    /// The status text when it is not the code's usual phrase.
    pub text: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The connection must close after this answer.
    pub close: bool,
}

pub fn gzip(b: &[u8], level: u32) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), Compression::new(level));
    e.write_all(b).expect("writing to a Vec cannot fail");
    e.finish().expect("finishing a gzip stream into a Vec cannot fail")
}

/// Add what every answer carries (job.py `ServeMixin.send`, `security_headers`).
pub fn finish(mut o: Out, req: &Req) -> Resp {
    if let Some(text) = o.bare.take() {
        let mut h = vec![
            ("Connection".to_string(), "close".to_string()),
            // fallback: a reply with no content type sends none
            ("Content-Type".into(), o.ctype.unwrap_or_default()),
            ("Content-Length".into(), o.body.len().to_string()),
        ];
        h.extend(o.headers);
        let body = if req.method == "HEAD" { vec![] } else { o.body };
        return Resp { code: o.code, text: Some(text), headers: h, body, close: true };
    }
    let mut body = std::mem::take(&mut o.body);
    // fallback: a reply with no content type sends none
    let ctype = o.ctype.clone().unwrap_or_default();
    // text answers over 1 KiB go compressed (JSON, scripts, HTML, SVG): on a phone link the bytes, not the server, set the wait
    let text_like = ctype.starts_with("application/json") || ctype.starts_with("text/") || ctype.contains("javascript") || ctype.starts_with("image/svg");
    // not an event stream (read as it arrives) and not an answer that already names its encoding (a proxied app answer)
    let named = o.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("Content-Encoding"));
    let zippable = (o.gz || (text_like && !ctype.starts_with("text/event-stream"))) && !o.encoded && !named;
    // a cache must key such an answer on Accept-Encoding, whether this client asked for gzip or not
    let varies = zippable && body.len() > 1024;
    let zipped = varies && req.accepts_gzip();
    if zipped {
        body = gzip(&body, 5);
    }
    let mut h: Vec<(String, String)> = vec![];
    if o.code != 304 {
        h.push(("Content-Type".into(), ctype.clone()));
    }
    if zipped || o.encoded {
        h.push(("Content-Encoding".into(), "gzip".into()));
    }
    let has = |hs: &[(String, String)], k: &str| hs.iter().any(|(n, _)| n.eq_ignore_ascii_case(k));
    if !has(&o.headers, "Cache-Control") {
        h.push(("Cache-Control".into(), "no-store".into()));
    }
    let mut extra = o.headers;
    if varies && !has(&extra, "Vary") {
        extra.push(("Vary".into(), "Accept-Encoding".into()));
    }
    // hardening: nosniff everywhere; the page itself is never framed; HTML and /api/* may be framed by the same origin only
    if !has(&extra, "X-Content-Type-Options") {
        extra.push(("X-Content-Type-Options".into(), "nosniff".into()));
    }
    let find = |hs: &[(String, String)], k: &str| hs.iter().position(|(n, _)| n.eq_ignore_ascii_case(k));
    let target = req.target.as_str();
    if target == "/" || target == "/index.html" {
        let csp = match find(&extra, "Content-Security-Policy") {
            Some(i) => format!("{}; frame-ancestors 'none'", extra.remove(i).1),
            None => "frame-ancestors 'none'".to_string(),
        };
        extra.push(("Content-Security-Policy".into(), csp));
        extra.push(("X-Frame-Options".into(), "DENY".into()));
    }
    if ctype.starts_with("text/html") || target.starts_with("/api/") {
        match find(&extra, "Content-Security-Policy") {
            None => extra.push(("Content-Security-Policy".into(), "frame-ancestors 'self'".into())),
            Some(i) if !extra[i].1.contains("frame-ancestors") => extra[i].1 = format!("{}; frame-ancestors 'self'", extra[i].1),
            Some(_) => {}
        }
        if !has(&extra, "X-Frame-Options") {
            extra.push(("X-Frame-Options".into(), "SAMEORIGIN".into()));
        }
    }
    h.extend(extra);
    if o.code != 304 {
        h.push(("Content-Length".into(), body.len().to_string()));
    } else {
        body.clear();
    }
    Resp { code: o.code, text: None, headers: h, body, close: false }
}

/// Does an If-None-Match header (a list of entity tags, maybe weak, or `*`) name `etag`?
pub fn etag_matches(header: Option<&str>, etag: &str) -> bool {
    let Some(h) = header else { return false };
    if h.is_empty() || etag.is_empty() {
        return false;
    }
    h.trim() == "*" || h.split(',').any(|t| t.trim().trim_start_matches("W/").trim_matches('"') == etag)
}

/// A static page file's answer (job.py `asset_reply`): a matching If-None-Match gives 304, the body is gzipped when the
/// client accepts it, and the validator differs per encoding.
pub fn asset_reply(req: &Req, body: &[u8], etag: &str, ctype: &str, cache: &str, may_gzip: bool, extra: &[(&str, &str)]) -> Out {
    let gz_ok = may_gzip && req.accepts_gzip();
    let tag = if gz_ok { format!("{etag}-gz") } else { etag.to_string() };
    let mut h = vec![("Cache-Control".to_string(), cache.to_string()), ("Vary".into(), "Accept-Encoding".into()), ("ETag".into(), format!("\"{tag}\""))];
    h.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    if etag_matches(req.header("If-None-Match"), &tag) {
        return Out { code: 304, body: vec![], ctype: None, gz: false, encoded: false, headers: h, bare: None };
    }
    let (body, encoded) = if gz_ok && body.len() > 1024 { (gzip(body, 9), true) } else { (body.to_vec(), false) };
    Out { code: 200, body, ctype: Some(ctype.to_string()), gz: false, encoded, headers: h, bare: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(target: &str, hs: &[(&str, &str)]) -> Req {
        Req { method: "GET".into(), target: target.into(), headers: hs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(), body: vec![], content_length: None, peer: None }
    }

    #[test]
    fn text_answers_over_1_kib_go_compressed_and_streams_and_encoded_answers_do_not() {
        // 19 Dec 2026: /api/bugs (64 KB), /api/exp-build and the apps' scripts went to the phone uncompressed
        let gz = [("Accept-Encoding", "gzip, deflate")];
        let big = "x".repeat(4000);
        let enc = |r: &Resp| r.headers.iter().find(|(n, _)| n == "Content-Encoding").map(|(_, v)| v.clone());
        for ct in ["application/json", "text/javascript; charset=utf-8", "text/css", "image/svg+xml"] {
            let r = finish(Out::new(200, big.clone(), ct), &req("/api/bugs", &gz));
            assert_eq!(enc(&r).as_deref(), Some("gzip"), "{ct}");
            assert!(r.body.len() < 200, "{ct}: {} bytes", r.body.len());
            assert!(r.headers.iter().any(|(n, v)| n == "Vary" && v == "Accept-Encoding"), "{ct}");
        }
        assert_eq!(enc(&finish(Out::new(200, big.clone(), "application/json"), &req("/api/bugs", &[]))), None, "a client that does not ask");
        assert_eq!(enc(&finish(Out::new(200, "{}", "application/json"), &req("/api/bugs", &gz))), None, "under 1 KiB");
        assert_eq!(enc(&finish(Out::new(200, big.clone(), "text/event-stream"), &req("/api/x", &gz))), None, "an event stream");
        assert_eq!(enc(&finish(Out::new(200, big.clone(), "image/png"), &req("/x.png", &gz))), None, "a picture");
        let r = finish(Out::new(200, big.clone(), "text/html").header("Content-Encoding", "br"), &req("/apps/x/", &gz));
        assert_eq!(r.body.len(), 4000, "an answer that names its own encoding is sent as it is");
    }

    #[test]
    fn host_rule_as_python() {
        for (h, ok) in [
            ("localhost:8765", true),
            ("127.0.0.1:1", true),
            ("[::1]:8765", true),
            ("::1", false), // Python cuts the text after the last colon, so a bare ::1 has no host left
            ("LOCALHOST", true),
            ("pc.tail1234.ts.net", true),
            ("pc.tail1234.ts.net:443", true),
            ("evil.example", false),
            ("evil.example:8765", false),
            ("localhost.evil.example", false),
            ("evil.ts.net.example", false),
            ("", false),
        ] {
            assert_eq!(host_ok(h), ok, "{h}");
        }
    }

    #[test]
    fn csrf_rule_as_python() {
        let h = Some("127.0.0.1:5");
        assert!(csrf_ok(h, None, Some("jobs-dashboard")));
        assert!(csrf_ok(h, Some("http://127.0.0.1:5"), Some("jobs-dashboard")));
        assert!(csrf_ok(h, Some("HTTP://127.0.0.1:5/x"), Some("jobs-dashboard")));
        assert!(!csrf_ok(h, Some("https://evil.example"), Some("jobs-dashboard")));
        assert!(!csrf_ok(h, Some("null"), Some("jobs-dashboard")));
        assert!(!csrf_ok(h, None, None));
        assert!(!csrf_ok(h, None, Some("other")));
    }

    #[test]
    fn query_as_parse_qs() {
        assert_eq!(parse_qs("n=2&n=3&x=&y=a%20b+c"), [("n".into(), "2".into()), ("n".into(), "3".into()), ("y".into(), "a b c".into())]);
        assert_eq!(req("/a?since=1.5&session=", &[]).param("since").as_deref(), Some("1.5"));
        assert_eq!(req("/a?session=", &[]).param("session"), None);
        assert_eq!(unquote("%e2%82%ac%zz"), "€%zz");
    }

    #[test]
    fn path_and_query_as_urlsplit() {
        let r = req("http://example.invalid/api/job-news?since=1_0&session=a", &[]);
        assert_eq!((r.path().as_str(), r.query().as_str()), ("/api/job-news", "since=1_0&session=a"));
        assert_eq!(r.param("since").as_deref(), Some("1_0"));
        assert_eq!(req("/a?b#c", &[]).path(), "/a");
        assert_eq!(req("/a#c?b", &[]).query(), "");
    }

    #[test]
    fn a_send_error_page_carries_only_pythons_headers_and_closes() {
        let r = finish(Out::error_page(501, "Unsupported method ('PUT')"), &req("/", &[]));
        assert_eq!((r.code, r.text.as_deref(), r.close), (501, Some("Unsupported method ('PUT')"), true));
        let names: Vec<&str> = r.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["Connection", "Content-Type", "Content-Length"]);
        assert_eq!(r.headers[1].1, "text/html;charset=utf-8");
        assert_eq!(r.headers[2].1, r.body.len().to_string());
        // a HEAD request gets the length of the page and no page
        let h = finish(Out::error_page(501, "x"), &Req { method: "HEAD".into(), ..req("/", &[]) });
        assert!(h.body.is_empty() && h.headers[2].1 != "0");
    }

    #[test]
    fn etag_list_weak_and_star() {
        assert!(etag_matches(Some("\"a\", W/\"b\""), "b"));
        assert!(etag_matches(Some("*"), "x"));
        assert!(!etag_matches(Some("\"a\""), "b"));
        assert!(!etag_matches(None, "b"));
    }

    #[test]
    fn security_headers_by_path_and_type() {
        let get = |t: &str, ct: &str| {
            let r = finish(Out::new(200, "x", ct), &req(t, &[]));
            let h = |k: &str| r.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
            (h("Content-Security-Policy"), h("X-Frame-Options"), h("Cache-Control"), h("X-Content-Type-Options"))
        };
        assert_eq!(get("/", "text/html; charset=utf-8"), (Some("frame-ancestors 'none'".into()), Some("DENY".into()), Some("no-store".into()), Some("nosniff".into())));
        assert_eq!(get("/api/log/x", "text/plain").0.as_deref(), Some("frame-ancestors 'self'"));
        assert_eq!(get("/api/log/x", "text/plain").1.as_deref(), Some("SAMEORIGIN"));
        assert_eq!(get("/map.js", "text/javascript").0, None);
        // a 304 carries no type and no length
        let r = finish(Out { code: 304, body: vec![], ctype: None, gz: false, encoded: false, headers: vec![], bare: None }, &req("/map.js", &[]));
        assert!(r.headers.iter().all(|(k, _)| k != "Content-Type" && k != "Content-Length"));
    }

    #[test]
    fn asset_gzip_tags_and_304() {
        let big = vec![b'a'; 5000];
        let r = req("/map.js", &[("Accept-Encoding", "gzip")]);
        let o = asset_reply(&r, &big, "abc", "text/javascript", "no-cache", true, &[]);
        assert!(o.encoded && o.code == 200 && o.body.len() < 200);
        assert!(o.headers.contains(&("ETag".into(), "\"abc-gz\"".into())));
        let r2 = req("/map.js", &[("Accept-Encoding", "gzip"), ("If-None-Match", "\"abc-gz\"")]);
        assert_eq!(asset_reply(&r2, &big, "abc", "text/javascript", "no-cache", true, &[]).code, 304);
        let r3 = req("/map.js", &[("If-None-Match", "\"abc-gz\"")]); // the other encoding's tag does not match
        assert_eq!(asset_reply(&r3, &big, "abc", "text/javascript", "no-cache", true, &[]).code, 200);
    }
}
