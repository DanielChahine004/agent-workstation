//! Python `json` compatibility for the state files: `ensure_ascii` output, and `NaN`, `Infinity` and `-Infinity` (which
//! Python's `json.loads` reads and `json.dumps` writes, and JSON does not allow).
//!
//! A non-finite value is read as a placeholder number that no job record holds (`1.0e+9999991` and so on) and written back as
//! its Python token, so a record that holds one survives a read and write unchanged. `JobRecord::f64` reads the placeholder
//! as "not a number" (serde_json refuses a non-finite float), so a reader treats it like a missing value.

const NAN: &str = "1.0e+9999991";
const INF: &str = "1.0e+9999992";
const NEG_INF: &str = "-1.0e+9999992";

/// Python's `json.dumps` default (`ensure_ascii=True`): every character above U+007F becomes `\uXXXX` (lower-case hex, a
/// surrogate pair above U+FFFF). `json` is serde_json output, where such characters occur only inside strings.
pub fn ascii_escape(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

/// Copy `text`, passing each token outside a string to `f(text, index) -> Option<(skip, replacement)>`.
fn map_outside_strings(text: &str, f: impl Fn(&str) -> Option<(usize, &'static str)>) -> String {
    let b = text.as_bytes();
    let (mut out, mut i, mut in_str) = (String::with_capacity(text.len()), 0, false);
    while i < b.len() {
        if in_str {
            let start = i;
            while i < b.len() && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            let end = (i + 1).min(b.len());
            out.push_str(&text[start..end]);
            i = end;
            in_str = false;
        } else if b[i] == b'"' {
            out.push('"');
            i += 1;
            in_str = true;
        } else if let Some((skip, rep)) = f(&text[i..]) {
            out.push_str(rep);
            i += skip;
        } else {
            // copy one whole character
            // fallback: the text ends here, so the step is one byte
            let n = text[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&text[i..i + n]);
            i += n;
        }
    }
    out
}

/// Python's non-finite tokens -> placeholder numbers, so serde_json can read the text.
pub fn encode_nonfinite(text: &str) -> String {
    if !(text.contains("NaN") || text.contains("Infinity")) {
        return text.to_string();
    }
    map_outside_strings(text, |s| {
        let token = |t: &'static str, rep: &'static str| s.starts_with(t).then_some((t.len(), rep));
        token("NaN", NAN).or_else(|| token("-Infinity", NEG_INF)).or_else(|| token("Infinity", INF))
    })
}

/// Placeholder numbers -> Python's tokens.
pub fn decode_nonfinite(text: &str) -> String {
    if !text.contains("e+99999") {
        return text.to_string();
    }
    map_outside_strings(text, |s| {
        let n = s.bytes().take_while(|c| matches!(c, b'-' | b'+' | b'.' | b'0'..=b'9' | b'e' | b'E')).count();
        match &s[..n] {
            x if x == NAN => Some((n, "NaN")),
            x if x == INF => Some((n, "Infinity")),
            x if x == NEG_INF => Some((n, "-Infinity")),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_escape_matches_python() {
        // Python 3: json.dumps({"why": "caf\u00e9 \u00fcn\u00ef \u65e5\u672c \U0001f600"}) writes the text below.
        let input = "{\"why\": \"caf\u{e9} \u{fc}n\u{ef} \u{65e5}\u{672c} \u{1f600}\"}";
        let expect = "{\"why\": \"caf\\u00e9 \\u00fcn\\u00ef \\u65e5\\u672c \\ud83d\\ude00\"}";
        assert_eq!(ascii_escape(input), expect);
        assert_eq!(ascii_escape("plain \\n"), "plain \\n");
    }

    #[test]
    fn nonfinite_tokens_round_trip_and_strings_are_left_alone() {
        let t = r#"{"a": NaN, "b": [Infinity, -Infinity], "s": "NaN and \"Infinity\"", "k": 1.5}"#;
        let enc = encode_nonfinite(t);
        assert!(!enc.contains("NaN,") && enc.contains("\"NaN and \\\"Infinity\\\"\""), "{enc}");
        assert_eq!(decode_nonfinite(&enc), t);
    }
}
