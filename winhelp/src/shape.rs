//! The shape of the VPN client's link (`workstation-helper vpn inspect`, spec_vpn_inspect.md): what the strict link check needs to be
//! filled in (the host, the path's words, the query keys' names and what kind of value each takes), without the link's secrets. The
//! link comes in as `&str` and goes out as a `Shape` that holds no value: a value is a kind and a length. Nothing here writes a file.
//!
//! What may stay literal, because a secret could be one of them (a 32-character code in the path or in a key name must not be kept):
//! the scheme, the host (it names the VPN server), a path segment or a key name only if it looks like a word (see `wordlike`), and a
//! value only if it is a host name equal to the portal's or the link's own.
//!
//! Also here: the Windows handler's command line (`%1` must be in double quotes, or a link could add arguments to it).

use crate::json::Json;
use crate::pattern::{Class, Pattern};

/// How the link reached the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// Chrome was asked to navigate to it (after the Start button).
    Direct,
    /// The main frame's request was redirected to it (a 302).
    Redirect,
    /// A new window was opened with it.
    NewTarget,
}

impl Arrival {
    pub fn name(self) -> &'static str {
        match self {
            Arrival::Direct => "direct",
            Arrival::Redirect => "redirect",
            Arrival::NewTarget => "new_target",
        }
    }
}

/// A link as caught: the only holder of the raw text, handed on and dropped by whoever uses it. Its `Debug` shows no text, so a
/// `{:?}` cannot put it in a message.
#[derive(PartialEq, Eq)]
pub struct Caught {
    pub url: String,
    pub how: Arrival,
}

impl std::fmt::Debug for Caught {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Caught({} bytes, {})", self.url.len(), self.how.name())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Digits,
    Hex,
    Base64ish,
    Hostname,
    Path,
    Other,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Digits => "digits",
            Kind::Hex => "hex",
            Kind::Base64ish => "base64ish",
            Kind::Hostname => "hostname",
            Kind::Path => "path",
            Kind::Other => "other",
        }
    }
}

/// What a text is called in the shape: itself, or its kind and length (in bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Text {
    Lit(String),
    Kind(Kind, usize),
}

impl Text {
    /// `abc`, or `<hex,32>`. A literal never holds `<`, so the two cannot be mixed up.
    pub fn show(&self) -> String {
        match self {
            Text::Lit(s) => s.clone(),
            Text::Kind(k, n) => format!("<{},{n}>", k.name()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shape {
    pub scheme: Text,
    pub host: Text,
    pub path: Vec<Text>,
    /// In the order they came; a key that repeats is listed each time.
    pub query: Vec<(Text, Text)>,
    pub fragment: Option<Text>,
    pub arrival: Arrival,
    /// A `handoff_pattern` that this very link matches, for the user to review (never taken by itself); or why there is none.
    pub pattern: Result<String, &'static str>,
}

/// The kind of a text, by its characters only. Digits, then hex, then a host name (dotted labels), then a path (has `/`), then
/// base64-like (8 or more of `A-Za-z0-9+/=_-`), else other (an empty text too).
pub fn kind_of(s: &str) -> Kind {
    let b = s.as_bytes();
    if !b.is_empty() && b.iter().all(u8::is_ascii_digit) {
        return Kind::Digits;
    }
    if !b.is_empty() && b.iter().all(u8::is_ascii_hexdigit) {
        return Kind::Hex;
    }
    let label_ok = |l: &str| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
    if s.contains('.') && s.split('.').all(label_ok) {
        return Kind::Hostname;
    }
    if s.contains('/') && b.iter().all(|c| c.is_ascii_alphanumeric() || b"._~/%-".contains(c)) {
        return Kind::Path;
    }
    if b.len() >= 8 && b.iter().all(|c| c.is_ascii_alphanumeric() || b"+/=_-".contains(c)) {
        return Kind::Base64ish;
    }
    Kind::Other
}

/// Whether a path segment or key name may be written as it is: in `[A-Za-z0-9._-]{1,32}` (a key name: `[A-Za-z0-9_]{1,32}`), not all
/// digits or hex when it is 8 characters or more, with at most 2 digits, and not a mix of upper case, lower case and digits. So a code such as `SECRETx7Q9...` is
/// written as `<kind,len>`, which the spec's plain charset rule would have kept (a stricter rule than the spec's, on purpose).
fn wordlike(s: &str, key: bool) -> bool {
    let b = s.as_bytes();
    let charset = |c: &u8| c.is_ascii_alphanumeric() || if key { *c == b'_' } else { b"._-".contains(c) };
    if b.is_empty() || b.len() > 32 || !b.iter().all(charset) {
        return false;
    }
    let digits = b.iter().filter(|c| c.is_ascii_digit()).count();
    let (upper, lower) = (b.iter().any(u8::is_ascii_uppercase), b.iter().any(u8::is_ascii_lowercase));
    // a short digit or hex word (`a`, `b2`) is a plain key; from 8 characters it could be a code
    !(b.len() >= 8 && matches!(kind_of(s), Kind::Digits | Kind::Hex)) && digits <= 2 && !(upper && lower && digits > 0)
}

fn name_text(s: &str, key: bool) -> Text {
    if wordlike(s, key) {
        Text::Lit(s.to_string())
    } else {
        Text::Kind(kind_of(s), s.len())
    }
}

fn host_text(s: &str) -> Text {
    if !s.is_empty() && s.len() <= 253 && s.bytes().all(|c| c.is_ascii_alphanumeric() || b".-:".contains(&c)) {
        Text::Lit(s.to_ascii_lowercase())
    } else {
        Text::Kind(kind_of(s), s.len())
    }
}

fn strip_port(h: &str) -> &str {
    match h.rsplit_once(':') {
        Some((a, p)) if p.bytes().all(|c| c.is_ascii_digit()) => a,
        _ => h,
    }
}

/// The host of an origin (`https://host:port` -> `host`).
pub fn host_of_origin(origin: &str) -> &str {
    match origin.split_once("://") {
        Some((_, r)) => strip_port(r),
        None => strip_port(origin),
    }
}

/// The shape of `url`. `portal_host`: a value equal to it (or to the link's own host), if it is a host name, is kept as it is.
pub fn shape_of(url: &str, portal_host: &str, arrival: Arrival) -> Shape {
    let (scheme, rest) = match url.split_once("://") {
        Some(p) => p,
        None => url.split_once(':').unwrap_or(("", "")), // fallback: no scheme at all is written as an empty scheme
    };
    let scheme = if !scheme.is_empty() && scheme.len() <= 32 && scheme.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"+.-".contains(&c)) { Text::Lit(scheme.to_string()) } else { Text::Kind(kind_of(scheme), scheme.len()) };
    let (rest, fragment) = match rest.split_once('#') {
        Some((a, f)) => (a, Some(Text::Kind(kind_of(f), f.len()))),
        None => (rest, None),
    };
    let (before, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let (host, path) = match before.find('/') {
        Some(i) => before.split_at(i),
        None => (before, ""),
    };
    let own_host = strip_port(host).to_ascii_lowercase();
    let segs: Vec<Text> = if path.len() > 1 { path[1..].split('/').map(|s| name_text(s, false)).collect() } else { Vec::new() };
    let mut pairs = Vec::new();
    let mut shapes: Vec<Result<String, &'static str>> = Vec::new();
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        for part in q.split('&') {
            let (k, v) = match part.split_once('=') {
                Some(p) => p,
                None => (part, ""), // fallback: a part with no `=` is a key with an empty value
            };
            let same = v.eq_ignore_ascii_case(portal_host) || v.eq_ignore_ascii_case(&own_host) || v.eq_ignore_ascii_case(host);
            let val = if kind_of(v) == Kind::Hostname && same { Text::Lit(v.to_ascii_lowercase()) } else { Text::Kind(kind_of(v), v.len()) };
            // the pattern's value: the host itself, or the narrowest class with a length range around the one seen
            let pv = if matches!(val, Text::Lit(_)) && host_ok_for_pattern(v) {
                Ok(format!("@{}", v.to_ascii_lowercase()))
            } else {
                match Class::of(v) {
                    Some(c) => Ok(format!("[{}:{}-{}]", class_name(c), (v.len() * 3 / 4).max(1), (v.len() * 5 / 4 + 1).min(512))),
                    None => Err("a value is empty or has a character that a pattern cannot hold"),
                }
            };
            shapes.push(pv);
            pairs.push((name_text(k, true), val));
        }
    }
    let pattern = suggest(url, &scheme, &host_text(host), &segs, path, &pairs, &shapes, fragment.is_some());
    Shape { scheme, host: host_text(host), path: segs, query: pairs, fragment, arrival, pattern }
}

fn class_name(c: Class) -> &'static str {
    match c {
        Class::Digits => "digits",
        Class::Hex => "hex",
        Class::Alnum => "alnum",
        Class::Token => "token",
    }
}

fn host_ok_for_pattern(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
}

/// The pattern for this link, made only of what the shape already keeps (the scheme, the host, path words and key names that are plain
/// words) and, for each value, a class and a length range: never a value. It is checked against the link itself before it is offered.
#[allow(clippy::too_many_arguments)]
fn suggest(url: &str, scheme: &Text, host: &Text, segs: &[Text], path: &str, pairs: &[(Text, Text)], shapes: &[Result<String, &'static str>], fragment: bool) -> Result<String, &'static str> {
    let (Text::Lit(scheme), Text::Lit(host)) = (scheme, host) else { return Err("the scheme or the host is not plain text") };
    if fragment {
        return Err("the link has a fragment");
    }
    if !(path == "/" || path.starts_with('/') && !path.ends_with('/')) {
        return Err("the link's path is empty or ends in /");
    }
    let mut out = format!("{scheme}://{host}");
    if path == "/" {
        out.push('/');
    }
    for seg in segs {
        let Text::Lit(l) = seg else { return Err("a path segment is not a plain word") };
        out.push('/');
        out.push_str(l);
    }
    for (i, ((k, _), v)) in pairs.iter().zip(shapes).enumerate() {
        let Text::Lit(k) = k else { return Err("a key name is not a plain word") };
        out.push(if i == 0 { '?' } else { '&' });
        out.push_str(k);
        out.push('=');
        out.push_str(v.as_ref().map_err(|e| *e)?);
    }
    let parsed = Pattern::parse(&out, scheme).map_err(|_| "the link does not fit the pattern format")?;
    parsed.check(url).map_err(|_| "the link does not fit the pattern format")?;
    Ok(out)
}

/// The Windows handler of the link's scheme: `HKCR\<scheme>\shell\open\command`, default value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handler {
    pub exe: String,
    /// Every `%1` is inside double quotes.
    pub quoted: bool,
    pub command: String,
}

/// Reads a handler command line. Its executable is the quoted first word or the text up to the first space. `%1` must be there and
/// every one must be inside double quotes (an odd number of quotes before it, and a quote after): else a link could add arguments.
pub fn parse_handler(command: &str) -> Result<Handler, &'static str> {
    let c = command.trim();
    let exe = match c.strip_prefix('"') {
        Some(r) => r.split_once('"').ok_or("the handler's command line has an unterminated quote")?.0,
        None => c.split_once(' ').map_or(c, |p| p.0), // fallback: a command with no space is all program name
    };
    if exe.is_empty() {
        return Err("the handler's command line has no program");
    }
    let places: Vec<usize> = c.match_indices("%1").map(|(i, _)| i).collect();
    if places.is_empty() {
        return Err("the handler's command line has no %1");
    }
    let quoted = places.iter().all(|&i| c[..i].bytes().filter(|&b| b == b'"').count() % 2 == 1 && c[i + 2..].starts_with('"'));
    Ok(Handler { exe: exe.to_string(), quoted, command: command.to_string() })
}

/// The refusal text before a hand-over when the handler does not quote `%1`.
pub const HANDLER_UNQUOTED: &str = "the VPN client's handler does not put %1 in double quotes";

impl Shape {
    /// The shape file's text: one JSON object, written once. `handler`: what the registry holds for the scheme (None: nothing).
    pub fn to_json(&self, handler: Option<&Handler>) -> String {
        let t = |x: &Text| Json::str(&x.show());
        let h = match handler {
            Some(h) => Json::Obj(vec![("exe".into(), Json::str(&h.exe)), ("percent1_quoted".into(), Json::Bool(h.quoted)), ("command".into(), Json::str(&h.command))]),
            None => Json::Null, // fallback: no handler is registered for the scheme; the file says null
        };
        Json::Obj(vec![
            ("scheme".into(), t(&self.scheme)),
            ("host".into(), t(&self.host)),
            ("path".into(), Json::Arr(self.path.iter().map(t).collect())),
            ("query".into(), Json::Arr(self.query.iter().map(|(k, v)| Json::Obj(vec![("key".into(), t(k)), ("value".into(), t(v))])).collect())),
            ("fragment".into(), self.fragment.as_ref().map_or(Json::Null, t)), // fallback: no fragment is null
            ("arrival".into(), Json::str(self.arrival.name())),
            ("pattern".into(), match &self.pattern {
                Ok(p) => Json::str(p),
                Err(_) => Json::Null, // fallback: no pattern could be made; `pattern_note` says why
            }),
            ("pattern_note".into(), match &self.pattern {
                Ok(_) => Json::Null, // fallback: a pattern was made, so there is no note
                Err(why) => Json::str(why),
            }),
            ("handler".into(), h),
        ])
        .write()
    }

    /// A line for the record: counts only.
    pub fn counts(&self) -> String {
        format!("{} path segments, {} query keys, arrived {}", self.path.len(), self.query.len(), self.arrival.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(u: &str) -> Shape {
        shape_of(u, "portal.example", Arrival::Direct)
    }

    #[test]
    fn a_typical_link_keeps_words_and_hosts_and_drops_every_value() {
        let s = sh("f5-vpn://vpn.example/connect/start?server=vpn.example&sid=0123456789abcdef0123&n=42&r=portal.example&x=other.example&p=/a/b");
        assert_eq!(s.scheme.show(), "f5-vpn");
        assert_eq!(s.host.show(), "vpn.example");
        assert_eq!(s.path.iter().map(Text::show).collect::<Vec<_>>(), ["connect", "start"]);
        let q: Vec<(String, String)> = s.query.iter().map(|(k, v)| (k.show(), v.show())).collect();
        let want = [("server", "vpn.example"), ("sid", "<hex,20>"), ("n", "<digits,2>"), ("r", "portal.example"), ("x", "<hostname,13>"), ("p", "<path,4>")];
        assert_eq!(q, want.map(|(a, b)| (a.to_string(), b.to_string())));
        assert_eq!(s.arrival, Arrival::Direct);
    }

    /// The suggested pattern: plain words stay, a value becomes a class and a length range, the host value becomes `@host`; it matches the
    /// link it came from, and holds none of its values.
    #[test]
    fn the_suggested_pattern_matches_its_link_and_holds_no_value() {
        let link = "f5-vpn://vpn.example/connect/start?server=vpn.example&sid=0123456789abcdef0123&n=42&mode=Abc9";
        let s = sh(link);
        let want = "f5-vpn://vpn.example/connect/start?server=@vpn.example&sid=[hex:15-26]&n=[digits:1-3]&mode=[alnum:3-6]";
        assert_eq!(s.pattern.as_deref(), Ok(want));
        assert!(Pattern::parse(want, "f5-vpn").unwrap().check(link).is_ok());
        let j = s.to_json(None);
        assert!(j.contains(&format!("\"pattern\":\"{want}\"")) && j.contains("\"pattern_note\":null"), "{j}");
        assert!(!j.contains("0123456789") && !j.contains("Abc9"), "{j}");
        for (u, why) in [
            ("f5-vpn://vpn.example/SECRETx7Q9abcdefghijklmnopqrstuZ?a=1", "a path segment is not a plain word"),
            ("f5-vpn://vpn.example/a?SECRETx7Q9abcdefghijklmnopqrstuZ=1", "a key name is not a plain word"),
            ("f5-vpn://vpn.example/a?k=a+b", "a pattern cannot hold"),
            ("f5-vpn://vpn.example/a?k=", "a pattern cannot hold"),
            ("f5-vpn://vpn.example/a?k=1&k=2", "does not fit"),
            ("f5-vpn://vpn.example/a/?k=1", "ends in /"),
            ("f5-vpn://vpn.example/a?k=1#f", "fragment"),
            ("f5-vpn://vpn.example?k=1", "empty"),
            ("f5-vpn://Vpn.Example/a?k=1", "plain"),
        ] {
            let p = sh(u).pattern;
            if u.contains("Vpn.Example") {
                assert!(p.is_ok(), "a host is lower-cased: {p:?}");
            } else {
                assert!(p.clone().unwrap_err().contains(why), "{u}: {p:?}");
            }
        }
    }

    #[test]
    fn kinds() {
        for (v, k) in [("12345", Kind::Digits), ("deadBEEF01", Kind::Hex), ("a.b-c.example", Kind::Hostname), ("/x/y", Kind::Path), ("QWxhZGRpbg==", Kind::Base64ish), ("ab+cd/ef=gh", Kind::Base64ish), ("hello world", Kind::Other), ("", Kind::Other), ("a\"b", Kind::Other), ("ab", Kind::Hex), ("zz", Kind::Other)] {
            assert_eq!(kind_of(v), k, "{v:?}");
        }
    }

    /// A 32-character code in a path segment, a key name or a value is never written.
    #[test]
    fn a_32_character_code_in_the_path_a_key_or_a_value_is_dropped() {
        let secret = "SECRETx7Q9abcdefghijklmnopqrstuZ";
        assert_eq!(secret.len(), 32);
        let s = sh(&format!("f5-vpn://vpn.example/{secret}/go?{secret}=1&k={secret}"));
        let j = s.to_json(None);
        assert!(!j.contains("SECRET") && !j.contains("x7Q9"), "{j}");
        assert_eq!(s.path[0].show(), "<base64ish,32>");
        assert_eq!(s.path[1].show(), "go");
        assert_eq!(s.query[0].0.show(), "<base64ish,32>");
        assert_eq!(s.query[1].1.show(), "<base64ish,32>");
    }

    #[test]
    fn hostile_links_give_shapes_without_quotes_percent_escapes_or_long_values() {
        let long = "A".repeat(5000);
        for u in [
            "x\" /injected \"arg two".to_string(),
            "f5://h/%22%20%24%25/a?b=%22&c=%00&%22=1".to_string(),
            format!("f5://h/{long}?k={long}&{long}=v"),
            "f5://h/?&&=&=x&k=&k=&k".to_string(),
            "f5://h/??a=b#frag".to_string(),
            "://".to_string(),
            String::new(),
            "f5:".to_string(),
            "f5://h:99/..//./x?a=b=c".to_string(),
            "f5://us\u{e9}r@h/\u{1f600}?\u{e9}=\u{e9}".to_string(),
        ] {
            let j = sh(&u).to_json(None);
            for bad in ["\\\"", "%22", "%00", "%24", "injected", "arg two", "AAAAA", "\u{e9}", "\u{1f600}"] {
                assert!(!j.contains(bad), "{bad:?} in {j} for {u:?}");
            }
            assert!(crate::json::parse(&j).is_ok(), "{j}");
            assert!(j.len() < 3000, "{} bytes for a link of {}", j.len(), u.len());
        }
    }

    #[test]
    fn odd_keys_repeated_keys_and_order() {
        let s = sh("f5://h/?b=1&a=2&b=3&n%20x=4&k");
        let keys: Vec<String> = s.query.iter().map(|(k, _)| k.show()).collect();
        assert_eq!(keys, ["b", "a", "b", "<other,5>", "k"]);
        assert_eq!(s.query[4].1.show(), "<other,0>");
        assert_eq!(s.fragment, None);
        assert_eq!(sh("f5://h/#abcdef12").fragment.unwrap().show(), "<hex,8>");
    }

    #[test]
    fn a_host_value_is_literal_only_when_it_is_the_portals_or_the_links_own() {
        let s = sh("f5://Own.example:8443/?a=own.example&b=PORTAL.example&c=own.example:8443&d=third.example");
        let v: Vec<String> = s.query.iter().map(|(_, v)| v.show()).collect();
        assert_eq!(v, ["own.example", "portal.example", "<other,16>", "<hostname,13>"]);
        assert_eq!(host_of_origin("https://Portal.example:8443"), "Portal.example");
        assert_eq!(host_of_origin("http://127.0.0.1:9"), "127.0.0.1");
    }

    #[test]
    fn arrival_is_kept() {
        for a in [Arrival::Direct, Arrival::Redirect, Arrival::NewTarget] {
            assert!(shape_of("f5://h/", "p", a).to_json(None).contains(&format!("\"arrival\":\"{}\"", a.name())));
        }
    }

    #[test]
    fn the_handler_must_quote_percent_1() {
        let ok = |c: &str| parse_handler(c).unwrap();
        let h = ok(r#""C:\Program Files\F5\f5vpn.exe" "%1""#);
        assert_eq!((h.exe.as_str(), h.quoted), (r"C:\Program Files\F5\f5vpn.exe", true));
        assert!(ok(r#"C:\f5\f5vpn.exe "%1""#).quoted);
        assert!(ok(r#""C:\f5\f5vpn.exe" --url="%1" --x"#).quoted);
        assert!(!ok(r#""C:\f5\f5vpn.exe" %1"#).quoted);
        assert!(!ok(r#"C:\f5\f5vpn.exe %1"#).quoted);
        assert!(!ok(r#""C:\f5\f5vpn.exe" "%1" %1"#).quoted, "one unquoted among the quoted");
        assert!(!ok(r#""C:\f5\f5vpn.exe" "a" %1 "b""#).quoted, "quotes elsewhere do not count");
        assert!(!ok(r#""C:\f5\f5vpn.exe" "%1"%1"#).quoted);
        assert_eq!(ok(r#""C:\a b\x.exe" %1"#).command, r#""C:\a b\x.exe" %1"#);
        assert!(parse_handler(r#""C:\f5\f5vpn.exe""#).is_err());
        assert!(parse_handler("").is_err());
        assert!(parse_handler(r#""C:\f5\f5vpn.exe %1"#).is_err(), "an unterminated quote");
        let j = sh("f5://h/").to_json(Some(&ok(r#""C:\f5\f5vpn.exe" %1"#)));
        assert!(j.contains("\"percent1_quoted\":false") && j.contains("f5vpn.exe"), "{j}");
    }
}
