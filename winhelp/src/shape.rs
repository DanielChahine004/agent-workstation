//! The shape of the VPN client's link (`workstation-helper vpn inspect`, spec_vpn_inspect.md): what the strict link check needs to be
//! filled in (the host, the path's words, the query keys' names and what kind of value each takes), without the link's secrets. The
//! link comes in as `&str` and goes out as a `Shape` that holds no value: a value is a kind and a length. Nothing here writes a file.
//!
//! What may stay literal (spec_vpn_fix4.md, 4a.3 and 4a.5): the scheme; the host only if it is the portal's host or a host the config
//! names; a port only if it is digits; a path segment or key name only if the config's `inspect_words` lists it. Every other text is
//! `<kind,len>`, and every value is `<kind,len>`. A word list is the user's: the shape is for the user to read before it is shared.
//!
//! Also here: the Windows handler of the scheme (only its program's file name, and whether `%1` is in double quotes).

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
    /// Digits only, or `<kind,len>`.
    pub port: Option<Text>,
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

fn name_text(s: &str, words: &[String]) -> Text {
    if words.iter().any(|w| w == s) {
        Text::Lit(s.to_string())
    } else {
        Text::Kind(kind_of(s), s.len())
    }
}

/// The host and the port of a link's authority. The host is literal (lower case) only if it is one of `known_hosts` (lower case, no
/// port); the port only if it is digits. A link with no `//`, or a user part (`@`), has no literal host.
fn host_port(auth: &str, slashes: bool, known_hosts: &[String]) -> (Text, Option<Text>) {
    let (h, port) = match auth.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (auth, None),
    };
    let low = h.to_ascii_lowercase();
    if slashes && !auth.contains('@') && known_hosts.contains(&low) {
        // the port is literal only on a known host, and only as digits
        let port = port.map(|p| if !p.is_empty() && p.len() <= 5 && p.bytes().all(|c| c.is_ascii_digit()) { Text::Lit(p.to_string()) } else { Text::Kind(kind_of(p), p.len()) });
        (Text::Lit(low), port)
    } else {
        (Text::Kind(kind_of(h), h.len()), port.map(|p| Text::Kind(kind_of(p), p.len())))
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

/// The shape of `url`. `known_hosts`: the portal's host and the hosts the config names (lower case, no port): only these are written as
/// hosts. `words`: the config's `inspect_words`: only these are written as path segments or key names.
pub fn shape_of(url: &str, known_hosts: &[String], words: &[String], arrival: Arrival) -> Shape {
    let (scheme, rest, slashes) = match url.split_once("://") {
        Some((a, b)) => (a, b, true),
        None => {
            let (a, b) = url.split_once(':').unwrap_or(("", "")); // fallback: no scheme at all is written as an empty scheme
            (a, b, false)
        }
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
    let (auth, path) = match before.find('/') {
        Some(i) => before.split_at(i),
        None => (before, ""),
    };
    let (host, port) = host_port(auth, slashes, known_hosts);
    let segs: Vec<Text> = if path.len() > 1 { path[1..].split('/').map(|s| name_text(s, words)).collect() } else { Vec::new() };
    let mut pairs = Vec::new();
    let mut shapes: Vec<Result<String, &'static str>> = Vec::new();
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        for part in q.split('&') {
            let (k, v) = match part.split_once('=') {
                Some(p) => p,
                None => (part, ""), // fallback: a part with no `=` is a key with an empty value
            };
            // a value is never written: its kind and length. The pattern's value is the narrowest class with a range around that length.
            let pv = match Class::of(v) {
                Some(c) if !v.starts_with('-') => Ok(format!("[{}:{}-{}]", class_name(c), (v.len() * 3 / 4).max(1), (v.len() * 5 / 4 + 1).min(512))),
                _ => Err("a value is empty, starts with -, or has a character that a pattern cannot hold"),
            };
            shapes.push(pv);
            pairs.push((name_text(k, words), Text::Kind(kind_of(v), v.len())));
        }
    }
    let pattern = suggest(url, &scheme, &host, port.as_ref(), &segs, path, &pairs, &shapes, fragment.is_some());
    Shape { scheme, host, port, path: segs, query: pairs, fragment, arrival, pattern }
}

fn class_name(c: Class) -> &'static str {
    match c {
        Class::Digits => "digits",
        Class::Hex => "hex",
        Class::Alnum => "alnum",
        Class::Token => "token",
    }
}

/// The pattern for this link, made only of what the shape already keeps (the scheme, the host, path words and key names that are plain
/// words) and, for each value, a class and a length range: never a value. It is checked against the link itself before it is offered.
#[allow(clippy::too_many_arguments)]
fn suggest(url: &str, scheme: &Text, host: &Text, port: Option<&Text>, segs: &[Text], path: &str, pairs: &[(Text, Text)], shapes: &[Result<String, &'static str>], fragment: bool) -> Result<String, &'static str> {
    let (Text::Lit(scheme), Text::Lit(host)) = (scheme, host) else { return Err("the scheme or the host is not one the config names") };
    if fragment {
        return Err("the link has a fragment");
    }
    if !(path == "/" || path.starts_with('/') && !path.ends_with('/')) {
        return Err("the link's path is empty or ends in /");
    }
    let mut out = format!("{scheme}://{host}");
    match port {
        None => {}
        Some(Text::Lit(p)) => out.push_str(&format!(":{p}")),
        Some(_) => return Err("the port is not digits"),
    }
    if path == "/" {
        out.push('/');
    }
    for seg in segs {
        let Text::Lit(l) = seg else { return Err("a path segment is not in inspect_words") };
        out.push('/');
        out.push_str(l);
    }
    for (i, ((k, _), v)) in pairs.iter().zip(shapes).enumerate() {
        let Text::Lit(k) = k else { return Err("a key name is not in inspect_words") };
        out.push(if i == 0 { '?' } else { '&' });
        out.push_str(k);
        out.push('=');
        out.push_str(v.as_ref().map_err(|e| *e)?);
    }
    let parsed = Pattern::parse(&out, scheme).map_err(|_| "the link does not fit the pattern format")?;
    parsed.check(url).map(|_| ()).map_err(|_| "the link does not fit the pattern format")?;
    Ok(out)
}

/// The Windows handler of the link's scheme, as the file shows it: the program's file name (not its folder) and whether `%1` is in double
/// quotes. The path and the command line are not kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handler {
    pub exe: String,
    /// Every `%1` is inside double quotes.
    pub quoted: bool,
}

/// Reads a handler command line. The program part is the quoted first word, or, for an unquoted path, the text up to `.exe`; the file
/// name after its last backslash is recorded, and nothing if neither is clear (an empty name). `%1` must be there and every one must be
/// inside double quotes (an odd number of quotes before it, and a quote after): else a link could add arguments.
/// What `vpn inspect` records of the sign-in, as yes/no and counts (spec_vpn_fix6.md, Away 1).
#[derive(Clone, Debug, Default)]
pub struct Kept {
    /// The sign-in page asked for a password on this visit.
    pub password_asked: bool,
    pub cookies: crate::cdp::CookieReport,
}

pub fn parse_handler(command: &str) -> Result<Handler, &'static str> {
    let c = command.trim();
    let exe = match c.strip_prefix('"') {
        Some(r) => r.split_once('"').ok_or("the handler's command line has an unterminated quote")?.0,
        None => match c.to_ascii_lowercase().find(".exe") {
            Some(i) => &c[..i + 4],
            None => "", // fallback: no .exe in an unquoted path means no program part is clear, so none is recorded
        },
    };
    let places: Vec<usize> = c.match_indices("%1").map(|(i, _)| i).collect();
    if places.is_empty() {
        return Err("the handler's command line has no %1");
    }
    let quoted = places.iter().all(|&i| c[..i].bytes().filter(|&b| b == b'"').count() % 2 == 1 && c[i + 2..].starts_with('"'));
    let file = exe.rsplit(['\\', '/']).next().unwrap_or_default(); // fallback: rsplit always gives a last part
    Ok(Handler { exe: file.to_string(), quoted })
}

/// The refusal text before a hand-over when the handler does not quote `%1`.
pub const HANDLER_UNQUOTED: &str = "the VPN client's handler does not put %1 in double quotes";

impl Shape {
    /// The shape file's text: one JSON object, written once. `handler`: what Windows will use for the scheme (None: nothing) and where it
    /// was found. `frames`: for each main document from button 1 on, the frames' kinds.
    pub fn to_json(&self, handler: Option<(&Handler, &str)>, frames: &[Vec<crate::cdp::FrameKind>], counts: &crate::cdp::Counts, kept: &Kept) -> String {
        let t = |x: &Text| Json::str(&x.show());
        let h = match handler {
            Some((h, source)) => Json::Obj(vec![("exe".into(), if h.exe.is_empty() { Json::Null } else { Json::str(&h.exe) }), ("percent1_quoted".into(), Json::Bool(h.quoted)), ("found_in".into(), Json::str(source))]),
            None => Json::Null, // fallback: no handler is registered for the scheme; the file says null
        };
        let fr = frames.iter().map(|d| Json::Obj(vec![("frames".into(), Json::int(d.len() as i64)), ("origins".into(), Json::Arr(d.iter().map(|k| Json::str(k.name())).collect()))])).collect();
        Json::Obj(vec![
            ("read_before_sharing".into(), Json::str(READ_FIRST)),
            ("scheme".into(), t(&self.scheme)),
            ("host".into(), t(&self.host)),
            ("port".into(), self.port.as_ref().map_or(Json::Null, t)), // fallback: no port is null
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
            ("documents".into(), Json::Arr(fr)),
            ("password_asked".into(), Json::Bool(kept.password_asked)),
            (
                "cookies".into(),
                Json::Obj(vec![
                    ("session".into(), Json::int(i64::from(kept.cookies.session))),
                    ("dated_total".into(), Json::int(i64::from(kept.cookies.dated_total))),
                    ("dated".into(), Json::Arr(kept.cookies.dated.iter().map(|(d, h)| Json::Obj(vec![("days_left".into(), Json::int(*d)), ("host".into(), Json::str(h.name()))])).collect())),
                ]),
            ),
            (
                "counts".into(),
                Json::Obj(vec![
                    ("links_before_button_1".into(), Json::int(i64::from(counts.links_before_button_1))),
                    ("links_from_frames".into(), Json::int(i64::from(counts.links_from_frames))),
                    ("other_schemes".into(), Json::int(i64::from(counts.other_schemes))),
                    ("downloads".into(), Json::int(i64::from(counts.downloads))),
                    ("cross_site_frames_portal".into(), Json::int(i64::from(counts.cross_site_frames_portal))),
                    ("cross_site_frames_signin".into(), Json::int(i64::from(counts.cross_site_frames_signin))),
                ]),
            ),
        ])
        .write()
    }

    /// A line for the record: counts only.
    pub fn counts(&self) -> String {
        format!("{} path segments, {} query keys, arrived {}", self.path.len(), self.query.len(), self.arrival.name())
    }
}

/// Written first in the shape file, and in the status line's `do`: the words in `inspect_words` are written as they are.
pub const READ_FIRST: &str = "read this file before you share it: the words listed in inspect_words are written as they are";

#[cfg(test)]
mod tests {
    use super::*;

    fn known() -> Vec<String> {
        vec!["portal.example".into(), "vpn.example".into()]
    }
    fn words() -> Vec<String> {
        ["connect", "start", "server", "mode"].map(String::from).to_vec()
    }
    fn sh(u: &str) -> Shape {
        shape_of(u, &known(), &words(), Arrival::Direct)
    }

    #[test]
    fn only_listed_words_and_known_hosts_stay_and_every_value_is_a_kind() {
        let s = sh("f5-vpn://vpn.example/connect/start?server=vpn.example&sid=0123456789abcdef0123&n=42&mode=plain&p=/a/b");
        assert_eq!(s.scheme.show(), "f5-vpn");
        assert_eq!(s.host.show(), "vpn.example");
        assert_eq!(s.path.iter().map(Text::show).collect::<Vec<_>>(), ["connect", "start"]);
        let q: Vec<(String, String)> = s.query.iter().map(|(k, v)| (k.show(), v.show())).collect();
        assert_eq!(q[0], ("server".to_string(), "<hostname,11>".to_string()), "a value is never written, even the portal's own host");
        assert_eq!(q[1], ("<other,3>".to_string(), "<hex,20>".to_string()), "an unlisted key name");
        assert_eq!(q[2], ("<other,1>".to_string(), "<digits,2>".to_string()));
        assert_eq!(q[3], ("mode".to_string(), "<other,5>".to_string()));
        assert_eq!(q[4], ("<other,1>".to_string(), "<path,4>".to_string()));
    }

    /// 4a.5: a word is written only if the config lists it; the guard is the list, not a guess about what looks like a word.
    #[test]
    fn a_word_that_looks_harmless_but_is_not_listed_is_not_written() {
        // a 12-character lower-case secret that a word heuristic would keep
        let s = sh("f5-vpn://vpn.example/connect/hunterlonger/start?server=1&hunterlonger=2");
        let j = s.to_json(None, &[], &Default::default(), &Default::default());
        assert!(!j.contains("hunter"), "{j}");
        assert_eq!(s.path[1].show(), "<base64ish,12>");
        assert_eq!(s.query[1].0.show(), "<base64ish,12>");
        // and the same word, listed, is written
        let w = vec!["hunterlonger".to_string()];
        let j = shape_of("f5-vpn://vpn.example/hunterlonger/x", &known(), &w, Arrival::Direct).to_json(None, &[], &Default::default(), &Default::default());
        assert!(j.contains("hunterlonger"), "{j}");
    }

    /// 4a.3: the host is written only if the portal's or one the config names; a port only as digits; no `//`, no literal host.
    #[test]
    fn the_host_is_literal_only_when_known_the_port_only_as_digits() {
        let host = |u: &str| {
            let s = sh(u);
            (s.host.show(), s.port.map(|p| p.show()))
        };
        assert_eq!(host("f5://Vpn.Example/a"), ("vpn.example".into(), None));
        assert_eq!(host("f5://vpn.example:8443/a"), ("vpn.example".into(), Some("8443".into())));
        assert_eq!(host("f5://vpn.example:84a3/a").1, Some("<hex,4>".into()), "a port that is not digits is a kind");
        // the port of a host that is not known is a kind, even as digits
        assert_eq!(host("f5://other.example:8443/a").1, Some("<digits,4>".into()));
        // a host that is not known, as a secret in the host position
        let secret = "SECRETx7Q9abcdefghijklmnopqrstuZ.example";
        let (h, _) = host(&format!("f5://{secret}/a"));
        assert!(h.starts_with("<hostname,") && !h.contains("SECRET"), "{h}");
        let s = sh(&format!("f5://{secret}:443/a?k=1"));
        assert!(!s.to_json(None, &[], &Default::default(), &Default::default()).contains("SECRET"));
        // no `//`: the text after the scheme is not a host
        let s = sh("f5:vpn.example/a");
        assert!(s.host.show().starts_with('<'), "{}", s.host.show());
        // a user part is never a host
        assert!(sh("f5://user@vpn.example/a").host.show().starts_with('<'));
    }

    /// The suggested pattern: listed words stay, a value becomes a class and a length range; it matches the link it came from and holds no
    /// value.
    #[test]
    fn the_suggested_pattern_matches_its_link_and_holds_no_value() {
        let link = "f5-vpn://vpn.example/connect/start?server=abc123&mode=Abc9";
        let s = sh(link);
        let want = "f5-vpn://vpn.example/connect/start?server=[hex:4-8]&mode=[alnum:3-6]";
        assert_eq!(s.pattern.as_deref(), Ok(want));
        assert!(Pattern::parse(want, "f5-vpn").unwrap().check(link).is_ok());
        let j = s.to_json(None, &[], &Default::default(), &Default::default());
        assert!(j.contains(&format!("\"pattern\":\"{want}\"")) && j.contains("\"pattern_note\":null"), "{j}");
        assert!(!j.contains("abc123") && !j.contains("Abc9"), "{j}");
        let with_port = sh("f5-vpn://vpn.example:8443/connect?mode=1");
        assert_eq!(with_port.pattern.as_deref(), Ok("f5-vpn://vpn.example:8443/connect?mode=[digits:1-2]"));
        for (u, why) in [
            ("f5-vpn://vpn.example/SECRETx7Q9abcdefghijklmnopqrstuZ?mode=1", "not in inspect_words"),
            ("f5-vpn://vpn.example/connect?SECRETx7Q9abcdefghijklmnopqrstuZ=1", "not in inspect_words"),
            ("f5-vpn://vpn.example/connect?mode=a+b", "a pattern cannot hold"),
            ("f5-vpn://vpn.example/connect?mode=", "a pattern cannot hold"),
            ("f5-vpn://vpn.example/connect?mode=-x", "starts with -"),
            ("f5-vpn://vpn.example/connect?mode=1&mode=2", "does not fit"),
            ("f5-vpn://vpn.example/connect/?mode=1", "ends in /"),
            ("f5-vpn://vpn.example/connect?mode=1#f", "fragment"),
            ("f5-vpn://vpn.example?mode=1", "empty"),
            ("f5-vpn://other.example/connect?mode=1", "not one the config names"),
        ] {
            let p = sh(u).pattern;
            assert!(p.clone().unwrap_err().contains(why), "{u}: {p:?}");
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
        let s = sh(&format!("f5-vpn://vpn.example/{secret}/start?{secret}=1&mode={secret}"));
        let j = s.to_json(None, &[], &Default::default(), &Default::default());
        assert!(!j.contains("SECRET") && !j.contains("x7Q9"), "{j}");
        assert_eq!(s.path[0].show(), "<base64ish,32>");
        assert_eq!(s.path[1].show(), "start");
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
            let j = sh(&u).to_json(None, &[], &Default::default(), &Default::default());
            for bad in ["\\\"", "%22", "%00", "%24", "injected", "arg two", "AAAAA", "\u{e9}", "\u{1f600}"] {
                assert!(!j.contains(bad), "{bad:?} in {j} for {u:?}");
            }
            assert!(crate::json::parse(&j).is_ok(), "{j}");
            assert!(j.len() < 3000, "{} bytes for a link of {}", j.len(), u.len());
        }
    }

    #[test]
    fn odd_keys_repeated_keys_and_order() {
        let w = ["b", "a", "k"].map(String::from).to_vec();
        let s = shape_of("f5://h/?b=1&a=2&b=3&n%20x=4&k", &known(), &w, Arrival::Direct);
        let keys: Vec<String> = s.query.iter().map(|(k, _)| k.show()).collect();
        assert_eq!(keys, ["b", "a", "b", "<other,5>", "k"]);
        assert_eq!(s.query[4].1.show(), "<other,0>");
        assert_eq!(s.fragment, None);
        assert_eq!(sh("f5://h/#abcdef12").fragment.unwrap().show(), "<hex,8>");
        assert_eq!(host_of_origin("https://Portal.example:8443"), "Portal.example");
        assert_eq!(host_of_origin("http://127.0.0.1:9"), "127.0.0.1");
    }

    #[test]
    fn arrival_is_kept() {
        for a in [Arrival::Direct, Arrival::Redirect, Arrival::NewTarget] {
            assert!(shape_of("f5://h/", &[], &[], a).to_json(None, &[], &Default::default(), &Default::default()).contains(&format!("\"arrival\":\"{}\"", a.name())));
        }
    }

    /// Review 6a.6: a path with forward slashes is cut at the last one too (the folder is never kept).
    #[test]
    fn a_handler_path_is_cut_at_the_last_slash_of_either_kind() {
        for c in [r#""C:/Users/someone/AppData/f5vpn.exe" "%1""#, r#""C:\Users\someone/AppData\f5vpn.exe" "%1""#, r#""/opt/someone/f5vpn.exe" "%1""#] {
            let h = parse_handler(c).unwrap();
            assert_eq!(h.exe, "f5vpn.exe", "{c}");
        }
    }

    /// The handler is recorded as its file name and a flag: no folder, no command line. The documents list the frames of each page.
    #[test]
    fn the_handler_and_the_frames_are_recorded_as_shapes() {
        let ok = |c: &str| parse_handler(c).unwrap();
        let h = ok(r#""C:\Users\someone\Program Files\F5\f5vpn.exe" "%1" --secret-flag"#);
        assert_eq!((h.exe.as_str(), h.quoted), ("f5vpn.exe", true));
        let frames = vec![vec![], vec![crate::cdp::FrameKind::Same, crate::cdp::FrameKind::SignIn, crate::cdp::FrameKind::Other]];
        let j = sh("f5://h/").to_json(Some((&h, "UserChoice")), &frames, &Default::default(), &Default::default());
        assert!(!j.contains("someone") && !j.contains("Program Files") && !j.contains("secret-flag") && !j.contains("C:"), "{j}");
        let v = crate::json::parse(&j).unwrap();
        assert_eq!(v.get("handler").unwrap().get("exe").unwrap().as_str(), Some("f5vpn.exe"));
        assert_eq!(v.get("handler").unwrap().get("found_in").unwrap().as_str(), Some("UserChoice"));
        let docs = v.get("documents").unwrap().write();
        assert_eq!(docs, r#"[{"frames":0,"origins":[]},{"frames":3,"origins":["same-origin","signin","<other>"]}]"#);
        assert!(v.get("read_before_sharing").unwrap().as_str().unwrap().contains("inspect_words"));
    }

    #[test]
    fn the_handler_must_quote_percent_1() {
        let ok = |c: &str| parse_handler(c).unwrap();
        assert!(ok(r#"C:\f5\f5vpn.exe "%1""#).quoted);
        assert!(ok(r#""C:\f5\f5vpn.exe" --url="%1" --x"#).quoted);
        assert!(!ok(r#""C:\f5\f5vpn.exe" %1"#).quoted);
        assert!(!ok(r#"C:\f5\f5vpn.exe %1"#).quoted);
        assert!(!ok(r#""C:\f5\f5vpn.exe" "%1" %1"#).quoted, "one unquoted among the quoted");
        assert!(!ok(r#""C:\f5\f5vpn.exe" "a" %1 "b""#).quoted, "quotes elsewhere do not count");
        assert!(!ok(r#""C:\f5\f5vpn.exe" "%1"%1"#).quoted);
        assert!(parse_handler(r#""C:\f5\f5vpn.exe""#).is_err());
        assert!(parse_handler("").is_err());
        // the program part: a quoted first word, or an unquoted path up to .exe (a path with a space); else nothing is recorded
        assert_eq!(ok(r#"C:\Program Files\F5 VPN\f5vpn.exe "%1""#).exe, "f5vpn.exe");
        assert_eq!(ok(r#"C:\Program Files\F5 VPN\F5VPN.EXE --x "%1""#).exe, "F5VPN.EXE");
        assert_eq!(ok(r#""C:\a\b c\tool.bat" "%1""#).exe, "tool.bat");
        assert_eq!(ok(r#"cmd /c something "%1""#).exe, "", "no .exe: nothing is recorded");
        assert_eq!(ok(r#""%1""#).exe, "%1", "a quoted first word is the program part, whatever it is");
        let j = sh("f5://h/").to_json(Some((&ok(r#"start "%1""#), "HKCR")), &[], &Default::default(), &Default::default());
        assert!(j.contains("\"exe\":null"), "{j}");
        assert!(parse_handler(r#""C:\f5\f5vpn.exe %1"#).is_err(), "an unterminated quote");
        let j = sh("f5://h/").to_json(Some((&ok(r#""C:\f5\f5vpn.exe" %1"#), "HKCR")), &[], &Default::default(), &Default::default());
        assert!(j.contains("\"percent1_quoted\":false") && j.contains("f5vpn.exe"), "{j}");
    }
}
