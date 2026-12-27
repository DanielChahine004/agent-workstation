//! A small JSON reader and writer: for the VPN state file and for Chrome's DevTools messages. No crates, so no `serde`.
//! Numbers are kept as `f64` (the integers used here are far below 2^53). Reading fails loudly on anything that is not JSON.

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    /// Keys in the order written.
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn str(s: &str) -> Json {
        Json::Str(s.to_string())
    }

    pub fn int(n: i64) -> Json {
        Json::Num(n as f64)
    }

    /// The member `key` of an object; None if this is no object or has no such key.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    /// A whole number (a fraction or an out-of-range value gives None).
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Json::Num(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Some(*n as i64),
            _ => None,
        }
    }

    /// Any number (JSON has one kind).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) if n.is_finite() => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }

    /// One line of JSON text.
    pub fn write(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out);
        out
    }

    fn write_to(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    out.push_str(&(*n as i64).to_string());
                } else {
                    out.push_str(&n.to_string());
                }
            }
            Json::Str(s) => write_str(s, out),
            Json::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write_to(out);
                }
                out.push(']');
            }
            Json::Obj(m) => {
                out.push('{');
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_str(k, out);
                    out.push(':');
                    v.write_to(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Reads one JSON value; text after it (but spaces) is an error.
pub fn parse(text: &str) -> Result<Json, String> {
    parse_with(text, false)
}

/// As `parse`, but a lone surrogate in a string (`\ud800` with no partner) becomes U+FFFD instead of an error: for text a page chose
/// (a frame's name), which no rule reads.
pub fn parse_lossy(text: &str) -> Result<Json, String> {
    parse_with(text, true)
}

fn parse_with(text: &str, lossy: bool) -> Result<Json, String> {
    let mut p = Parser { b: text.as_bytes(), i: 0, lossy };
    let v = p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return Err(format!("JSON: unexpected text after the value, at byte {}", p.i));
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    /// A lone surrogate is U+FFFD, not an error.
    lossy: bool,
}

const MAX_DEPTH: usize = 64;

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn err<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("JSON: {what} at byte {}", self.i))
    }

    fn eat(&mut self, lit: &str) -> bool {
        if self.b[self.i..].starts_with(lit.as_bytes()) {
            self.i += lit.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_DEPTH {
            return self.err("nesting is too deep");
        }
        self.ws();
        let Some(&c) = self.b.get(self.i) else { return self.err("the text ends early") };
        match c {
            b'n' if self.eat("null") => Ok(Json::Null),
            b't' if self.eat("true") => Ok(Json::Bool(true)),
            b'f' if self.eat("false") => Ok(Json::Bool(false)),
            b'"' => Ok(Json::Str(self.string()?)),
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.eat("]") {
                    return Ok(Json::Arr(a));
                }
                loop {
                    a.push(self.value(depth + 1)?);
                    self.ws();
                    if self.eat(",") {
                        continue;
                    }
                    if self.eat("]") {
                        return Ok(Json::Arr(a));
                    }
                    return self.err("expected , or ]");
                }
            }
            b'{' => {
                self.i += 1;
                let mut m = Vec::new();
                self.ws();
                if self.eat("}") {
                    return Ok(Json::Obj(m));
                }
                loop {
                    self.ws();
                    if self.b.get(self.i) != Some(&b'"') {
                        return self.err("expected a key");
                    }
                    let k = self.string()?;
                    self.ws();
                    if !self.eat(":") {
                        return self.err("expected :");
                    }
                    m.push((k, self.value(depth + 1)?));
                    self.ws();
                    if self.eat(",") {
                        continue;
                    }
                    if self.eat("}") {
                        return Ok(Json::Obj(m));
                    }
                    return self.err("expected , or }");
                }
            }
            b'-' | b'0'..=b'9' => {
                let s = self.i;
                while self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    self.i += 1;
                }
                let t = std::str::from_utf8(&self.b[s..self.i]).expect("digits are ASCII");
                match t.parse::<f64>() {
                    Ok(n) => Ok(Json::Num(n)),
                    Err(e) => Err(format!("JSON: number {t:?}: {e}")),
                }
            }
            _ => self.err("unexpected character"),
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let Some(h) = self.b.get(self.i..self.i + 4) else { return self.err("a \\u escape ends early") };
        let h = std::str::from_utf8(h).map_err(|e| format!("JSON: bad \\u escape: {e}"))?;
        let n = u32::from_str_radix(h, 16).map_err(|e| format!("JSON: bad \\u escape {h:?}: {e}"))?;
        self.i += 4;
        Ok(n)
    }

    fn string(&mut self) -> Result<String, String> {
        self.i += 1; // the opening quote
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(&c) = self.b.get(self.i) else { return self.err("a string ends early") };
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).map_err(|e| format!("JSON: a string is not UTF-8: {e}")),
                b'\\' => {
                    let Some(&e) = self.b.get(self.i) else { return self.err("an escape ends early") };
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                let at = self.i;
                                let lo = if self.eat("\\u") { Some(self.hex4()?) } else { None };
                                match lo {
                                    Some(lo) if (0xDC00..0xE000).contains(&lo) => 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00),
                                    _ if self.lossy => {
                                        self.i = at; // the next escape (if any) is read on its own
                                        0xFFFD
                                    }
                                    None => return self.err("a high surrogate with no low one"),
                                    Some(_) => return self.err("a high surrogate followed by a non-low one"),
                                }
                            } else if (0xDC00..0xE000).contains(&hi) && self.lossy {
                                0xFFFD
                            } else {
                                hi
                            };
                            match char::from_u32(cp) {
                                Some(c) => c,
                                None => return self.err("a \\u escape is not a character"),
                            }
                        }
                        _ => return self.err("unknown escape"),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                c if c < 0x20 => return self.err("a control character in a string"),
                c => out.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_escapes() {
        let v = Json::Obj(vec![("a".into(), Json::int(-3)), ("b".into(), Json::str("x\"y\\z\n\u{1}é")), ("c".into(), Json::Null), ("d".into(), Json::Arr(vec![Json::Bool(true), Json::Num(1.5)]))]);
        let t = v.write();
        assert_eq!(parse(&t).unwrap(), v);
        assert_eq!(t, r#"{"a":-3,"b":"x\"y\\z\n\u0001é","c":null,"d":[true,1.5]}"#);
    }

    #[test]
    fn parse_lossy_replaces_a_lone_surrogate_and_parse_refuses_it() {
        for bad in [r#"{"n":"a\ud800b"}"#, r#"{"n":"a\udc00b"}"#, r#"{"n":"a\ud800\u0041b"}"#, r#"{"n":"a\ud800"}"#] {
            assert!(parse(bad).is_err(), "{bad}");
            let v = parse_lossy(bad).unwrap();
            assert!(v.get("n").unwrap().as_str().unwrap().contains('\u{fffd}'), "{bad}");
        }
        assert_eq!(parse_lossy(r#"{"n":"a\ud800\u0041b"}"#).unwrap().get("n").unwrap().as_str(), Some("a\u{fffd}Ab"), "the next escape is read on its own");
        assert_eq!(parse_lossy(r#"{"n":"\ud83d\ude00"}"#).unwrap().get("n").unwrap().as_str(), Some("😀"), "a pair is still a pair");
    }

    #[test]
    fn reads_unicode_escapes_and_whitespace() {
        assert_eq!(parse(" { \"k\" : \"\\u00e9\\ud83d\\ude00\" } ").unwrap().get("k").unwrap().as_str(), Some("é😀"));
    }

    #[test]
    fn bad_input_is_an_error() {
        for bad in ["", "{", "[1,]", "{\"a\"}", "tru", "\"x", "1 2", "{\"a\":1}x", "\"\\ud800\"", "\"\\q\"", "[\"a\nb\"]"] {
            assert!(parse(bad).is_err(), "{bad:?} should not parse");
        }
        assert!(parse(&"[".repeat(100)).is_err(), "nesting limit");
    }

    #[test]
    fn integers() {
        assert_eq!(parse("1700000000").unwrap().as_i64(), Some(1_700_000_000));
        assert_eq!(parse("1.5").unwrap().as_i64(), None);
    }
}
