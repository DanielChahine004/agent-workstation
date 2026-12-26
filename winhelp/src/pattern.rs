//! `handoff_pattern`: the one shape of link the helper will hand to Windows (spec_vpn_fix3.md, rule 3). The pattern is built, after the
//! user's review, from the one real link that `vpn inspect` reads. It fixes the scheme, the host, the exact path and the exact keys in
//! their order. A link that does not match it whole is refused; with no pattern set, every link is refused.
//!
//! Format, one line (a made-up example):
//!
//! ```text
//! f5-vpn://vpn.example.test/connect/start?server=@vpn.example.test&sid=[hex:20-32]&n=[digits:1-3]&mode=plain
//! ```
//!
//! - `scheme://host[:port]` is literal (the host is compared in lower case). The scheme is the config's `handoff_scheme`.
//! - The path is literal: `/`, or segments of `A-Za-z0-9 . _ ~ -` (no empty, `.` or `..` segment).
//! - The query is optional. `key=value` pairs, `&` between them, in this order, each key once; a missing, extra, repeated or reordered key
//!   does not match. A key is `A-Za-z0-9 . _ -`. A value is one of:
//!   - `@host`: this host, compared in lower case; any `%` is refused (a host value is never decoded);
//!   - `[class:min-max]`: `min` to `max` (1 to 512) characters of one class: `digits` `[0-9]`, `hex` `[0-9a-f]`, `alnum` `[A-Za-z0-9]`,
//!     `token` `[A-Za-z0-9_-]`;
//!   - a literal of `A-Za-z0-9 . _ ~ -`.
//! - None of `& ; = @ # ? /` or `%` can be inside a value, raw or encoded: the classes and literals have none, and the link is matched as
//!   it is, never decoded. A real link whose values need one of them is not covered by this format (the inspect shape then has no pattern).
//! - At most 2048 bytes, and no fragment.

/// The longest link: 2 KB.
pub const MAX_LINK: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Digits,
    Hex,
    Alnum,
    Token,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Class::Digits => "digits",
            Class::Hex => "hex",
            Class::Alnum => "alnum",
            Class::Token => "token",
        }
    }
    fn from_name(s: &str) -> Option<Class> {
        [Class::Digits, Class::Hex, Class::Alnum, Class::Token].into_iter().find(|c| c.name() == s)
    }
    fn has(self, b: u8) -> bool {
        match self {
            Class::Digits => b.is_ascii_digit(),
            Class::Hex => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
            Class::Alnum => b.is_ascii_alphanumeric(),
            Class::Token => b.is_ascii_alphanumeric() || b == b'_' || b == b'-',
        }
    }
    /// The narrowest class that holds every byte of `s` (None for an empty text or one outside all four).
    pub fn of(s: &str) -> Option<Class> {
        if s.is_empty() {
            return None;
        }
        [Class::Digits, Class::Hex, Class::Alnum, Class::Token].into_iter().find(|c| s.bytes().all(|b| c.has(b)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Literal(String),
    Host(String),
    Chars { class: Class, min: usize, max: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    pub scheme: String,
    pub host: String,
    pub path: String,
    pub query: Vec<(String, Value)>,
}

fn word(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_~".contains(&b))
}

fn host_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 253 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-:".contains(&b)) && !s.starts_with(['.', '-', ':'])
}

fn path_ok(p: &str) -> bool {
    p == "/" || (p.starts_with('/') && p[1..].split('/').all(|s| !s.is_empty() && s != "." && s != ".." && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))))
}

impl Pattern {
    /// Reads a pattern; `scheme` is the config's `handoff_scheme`, which the pattern must carry.
    pub fn parse(text: &str, scheme: &str) -> Result<Pattern, String> {
        let bad = |why: &str| Err(format!("handoff_pattern: {why}"));
        if text.len() > MAX_LINK {
            return bad("longer than 2048 bytes");
        }
        let Some((s, rest)) = text.split_once("://") else { return bad("it is scheme://host/path?key=value&...") };
        if s != scheme {
            return bad("its scheme is not handoff_scheme");
        }
        let (before, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let (host, path) = match before.find('/') {
            Some(i) => before.split_at(i),
            None => return bad("it has no path (at least `/`)"),
        };
        let host = host.to_string();
        if !host_ok(&host) {
            return bad("the host is lower-case letters, digits, . - and :port");
        }
        if !path_ok(path) {
            return bad("the path is `/` or segments of letters, digits and . _ ~ -");
        }
        let mut pairs: Vec<(String, Value)> = Vec::new();
        if let Some(q) = query {
            for part in q.split('&') {
                let Some((k, v)) = part.split_once('=') else { return bad("a query part is key=value") };
                if !word(k) {
                    return bad("a key is letters, digits and . - _ ~");
                }
                if pairs.iter().any(|(x, _)| x == k) {
                    return bad("a key twice");
                }
                pairs.push((k.to_string(), parse_value(v)?));
            }
        }
        Ok(Pattern { scheme: s.to_string(), host, path: path.to_string(), query: pairs })
    }

    /// The pattern as text (what `parse` reads).
    pub fn show(&self) -> String {
        let mut s = format!("{}://{}{}", self.scheme, self.host, self.path);
        for (i, (k, v)) in self.query.iter().enumerate() {
            s.push(if i == 0 { '?' } else { '&' });
            s.push_str(k);
            s.push('=');
            match v {
                Value::Literal(l) => s.push_str(l),
                Value::Host(h) => {
                    s.push('@');
                    s.push_str(h);
                }
                Value::Chars { class, min, max } => s.push_str(&format!("[{}:{min}-{max}]", class.name())),
            }
        }
        s
    }

    /// Whether the link is this pattern, whole; the link to hand over is returned: the same link with its host (and each `@host` value)
    /// in lower case, the form the check was made on. The reasons are fixed texts (never the link's own).
    pub fn check(&self, url: &str) -> Result<String, &'static str> {
        if url.len() > MAX_LINK {
            return Err("the link is longer than 2048 bytes");
        }
        let prefix = format!("{}://", self.scheme);
        let Some(rest) = url.strip_prefix(&prefix) else { return Err("the link's scheme is not the pattern's") };
        if !rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"._~-:/?&=".contains(&b)) {
            return Err("the link has a character the pattern cannot have");
        }
        let (before, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let (host, path) = match before.find('/') {
            Some(i) => before.split_at(i),
            None => return Err("the link has no path"),
        };
        if !host.eq_ignore_ascii_case(&self.host) {
            return Err("the link's host is not the pattern's");
        }
        if path != self.path {
            return Err("the link's path is not the pattern's");
        }
        let mut out = format!("{prefix}{}{path}", host.to_ascii_lowercase());
        let got: Vec<&str> = match query {
            Some(q) => q.split('&').collect(),
            None => Vec::new(), // fallback: a link with no query has no keys
        };
        if got.len() != self.query.len() {
            return Err("the link's keys are not the pattern's keys");
        }
        for (i, (part, (k, v))) in got.iter().zip(&self.query).enumerate() {
            let Some((gk, gv)) = part.split_once('=') else { return Err("the link's keys are not the pattern's keys") };
            if gk != k {
                return Err("the link's keys are not the pattern's keys");
            }
            // a value that starts with `-` could be read as an option by the program that gets the link: refused in every class
            let ok = match v {
                Value::Literal(l) => gv == l && !gv.starts_with('-'),
                Value::Host(h) => gv.eq_ignore_ascii_case(h) && gv.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b)) && !gv.starts_with('-'),
                Value::Chars { class, min, max } => (*min..=*max).contains(&gv.len()) && gv.bytes().all(|b| class.has(b)) && !gv.starts_with('-'),
            };
            if !ok {
                return Err("a value of the link is not the pattern's");
            }
            out.push(if i == 0 { '?' } else { '&' });
            out.push_str(gk);
            out.push('=');
            if matches!(v, Value::Host(_)) {
                out.push_str(&gv.to_ascii_lowercase());
            } else {
                out.push_str(gv);
            }
        }
        Ok(out)
    }
}

fn parse_value(v: &str) -> Result<Value, String> {
    let bad = |why: &str| Err(format!("handoff_pattern: {why}"));
    if let Some(h) = v.strip_prefix('@') {
        if !host_ok(h) {
            return bad("an @host value is a lower-case host");
        }
        return Ok(Value::Host(h.to_string()));
    }
    if let Some(inner) = v.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        let Some((c, range)) = inner.split_once(':') else { return bad("a value shape is [class:min-max]") };
        let Some(class) = Class::from_name(c) else { return bad("a class is digits, hex, alnum or token") };
        let Some((a, b)) = range.split_once('-') else { return bad("a value shape is [class:min-max]") };
        let (Ok(min), Ok(max)) = (a.parse::<usize>(), b.parse::<usize>()) else { return bad("a length is a number") };
        if min == 0 || max < min || max > 512 {
            return bad("a length range is 1 to 512, min at most max");
        }
        return Ok(Value::Chars { class, min, max });
    }
    if !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b)) {
        return Ok(Value::Literal(v.to_string()));
    }
    bad("a value is @host, [class:min-max] or a literal of letters, digits and . _ ~ -")
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "f5-vpn-test://vpn.test/connect/start?server=@vpn.test&sid=[hex:8-16]&n=[digits:1-3]&mode=plain&t=[token:4-8]";

    fn pat() -> Pattern {
        Pattern::parse(P, "f5-vpn-test").unwrap()
    }

    #[test]
    fn a_pattern_reads_and_shows_the_same_text() {
        assert_eq!(pat().show(), P);
        assert_eq!(Pattern::parse("f5://h/", "f5").unwrap().show(), "f5://h/");
    }

    #[test]
    fn the_matching_link_is_accepted_and_host_case_does_not_matter() {
        let p = pat();
        let low = "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1";
        assert_eq!(p.check(low).as_deref(), Ok(low));
        // the link handed over is the lower-cased one: the form that was checked (the other values keep their case)
        let up = "f5-vpn-test://VPN.Test/connect/start?server=VPN.TEST&sid=0123abcd&n=42&mode=plain&t=A_b-1";
        assert_eq!(p.check(up).as_deref(), Ok("f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=A_b-1"));
    }

    /// Review 4: a value that starts with `-` could be read as an option by the program that gets the link: refused in every class.
    #[test]
    fn a_value_with_a_leading_dash_is_refused_in_every_class() {
        let p = Pattern::parse("f5-vpn-test://vpn.test/a?k=[token:1-8]&h=@vpn.test&l=-x", "f5-vpn-test");
        assert!(p.is_err() || p.unwrap().check("f5-vpn-test://vpn.test/a?k=-abc&h=vpn.test&l=-x").is_err());
        for (pat, link) in [
            ("f5-vpn-test://vpn.test/a?k=[token:1-8]", "f5-vpn-test://vpn.test/a?k=-abc"),
            ("f5-vpn-test://vpn.test/a?k=[alnum:1-8]", "f5-vpn-test://vpn.test/a?k=-abc"),
            ("f5-vpn-test://vpn.test/a?k=@-vpn.test", "f5-vpn-test://vpn.test/a?k=-vpn.test"),
        ] {
            if let Ok(p) = Pattern::parse(pat, "f5-vpn-test") {
                assert_eq!(p.check(link), Err("a value of the link is not the pattern's"), "{link}");
            }
        }
        let t = Pattern::parse("f5-vpn-test://vpn.test/a?k=[token:1-8]", "f5-vpn-test").unwrap();
        assert!(t.check("f5-vpn-test://vpn.test/a?k=a-bc").is_ok(), "a dash inside is fine");
        assert!(t.check("f5-vpn-test://vpn.test/a?k=-abc").is_err());
    }

    /// Each probe is one way a link can differ; every one is refused with a fixed text that holds nothing of the link.
    #[test]
    fn every_difference_is_refused() {
        let p = pat();
        let ok = "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1";
        assert_eq!(p.check(ok).as_deref(), Ok(ok));
        let long = format!("{ok}&x={}", "a".repeat(MAX_LINK));
        for bad in [
            "f5-vpn://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://other.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test:8443/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start/?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start",
            "f5-vpn-test://vpn.test/connect/start?",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1&extra=1",
            "f5-vpn-test://vpn.test/connect/start?sid=0123abcd&server=vpn.test&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&server=vpn.test&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=attacker.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test%2e&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123ABCD&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abc&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123456789abcdef0&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=4x&mode=plain&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=other&t=a_b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a%22b",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a/b-1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a;b",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a@b1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a=b1",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=ab12#x",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=\"ab12\"",
            "f5-vpn-test://vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a b1",
            "f5-vpn-test://vpn.test/conn%65ct/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test://user@vpn.test/connect/start?server=vpn.test&sid=0123abcd&n=42&mode=plain&t=a_b-1",
            "f5-vpn-test:vpn.test/connect/start",
            "",
            &long,
        ] {
            let why = p.check(bad).unwrap_err();
            assert!(!why.contains("attacker") && !why.contains("0123"), "{why}");
        }
    }

    #[test]
    fn the_pattern_itself_is_checked() {
        for (text, why) in [
            ("f5://h/?a=1", "scheme"),
            ("f5-vpn-test://h", "path"),
            ("f5-vpn-test://H/", "host"),
            ("f5-vpn-test://h/../x", "path"),
            ("f5-vpn-test://h//x", "path"),
            ("f5-vpn-test://h/?a", "key=value"),
            ("f5-vpn-test://h/?a=1&a=2", "twice"),
            ("f5-vpn-test://h/?a=[hex:0-4]", "range"),
            ("f5-vpn-test://h/?a=[hex:5-4]", "range"),
            ("f5-vpn-test://h/?a=[hex:1-513]", "range"),
            ("f5-vpn-test://h/?a=[b64:1-4]", "class"),
            ("f5-vpn-test://h/?a=x%20y", "value"),
            ("f5-vpn-test://h/?a=x/y", "value"),
            ("f5-vpn-test://h/?a=x;y", "value"),
            ("f5-vpn-test://h/?a=@H", "host"),
            ("f5-vpn-test://h/?a=", "value"),
            ("f5-vpn-test://h/?a=1#f", "value"),
        ] {
            let e = Pattern::parse(text, "f5-vpn-test").unwrap_err();
            assert!(e.starts_with("handoff_pattern: ") && e.contains(why), "{text}: {e}");
        }
    }

    #[test]
    fn classes_are_found_narrowest_first() {
        assert_eq!(Class::of("0123"), Some(Class::Digits));
        assert_eq!(Class::of("0a1f"), Some(Class::Hex));
        assert_eq!(Class::of("0A1f"), Some(Class::Alnum));
        assert_eq!(Class::of("a_b-1"), Some(Class::Token));
        assert_eq!(Class::of("a+b"), None);
        assert_eq!(Class::of(""), None);
    }
}
