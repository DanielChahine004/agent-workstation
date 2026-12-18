//! Python's own readings of what a client sends, so the server answers as `job.py` does: `urllib.parse.urlsplit` (the request
//! path and query), `float()` (the `since` parameter), `BaseHTTPRequestHandler`'s status phrases and error page. Reference
//! interpreter: `/usr/bin/python3` 3.12 (the one the workstation service runs).

/// Python's `http.server` turns a target that starts with `//` into one `/` (gh-87389) before any route sees it.
pub fn normalise_target(target: &str) -> String {
    if target.starts_with("//") {
        format!("/{}", target.trim_start_matches('/'))
    } else {
        target.to_string()
    }
}

/// `urllib.parse.urlsplit(target)`'s `(path, query)`. An error is Python's `ValueError` (an unbalanced `[` or `]` in the netloc).
pub fn split_target(target: &str) -> Result<(String, String), String> {
    // leading control characters and spaces go; tab, CR and LF are removed everywhere
    let url: String = target.trim_start_matches(|c: char| c <= ' ').chars().filter(|c| !matches!(c, '\t' | '\r' | '\n')).collect();
    let mut rest = url.as_str();
    // a scheme: `letters, digits, + - .` before the first colon, starting with a letter
    if let Some(i) = rest.find(':') {
        let scheme = &rest[..i];
        if i > 0 && scheme.starts_with(|c: char| c.is_ascii_alphabetic()) && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) {
            rest = &rest[i + 1..];
        }
    }
    if let Some(after) = rest.strip_prefix("//") {
        // fallback: no delimiter means the netloc runs to the end, as urlsplit
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let netloc = &after[..end];
        if netloc.contains('[') != netloc.contains(']') {
            return Err(format!("invalid IPv6 URL in {target:?}"));
        }
        rest = &after[end..];
    }
    // fallback: no # in the target means there is no fragment to cut
    let rest = rest.split_once('#').map_or(rest, |(a, _)| a);
    Ok(match rest.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (rest.to_string(), String::new()),
    })
}

/// First code point of each run of ten Unicode decimal digits (category Nd, Unicode 15.0 as in Python 3.12).
const DIGIT_RUNS: [u32; 68] = [
    0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66, 0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0,
    0x1A80, 0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10, 0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0,
    0x112F0, 0x11450, 0x114D0, 0x11650, 0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60, 0x16AC0, 0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2,
    0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0, 0x1E950, 0x1FBF0,
];

fn decimal_value(c: char) -> Option<u32> {
    let c = c as u32;
    let i = DIGIT_RUNS.partition_point(|&s| s <= c).checked_sub(1)?;
    (c - DIGIT_RUNS[i] < 10).then(|| c - DIGIT_RUNS[i])
}

/// Python's `int(s)` for a `str`: white space around the number is dropped, one optional sign, Unicode decimal digits read as
/// their value, single underscores between digits. None is Python's `ValueError`. A number beyond `i64` saturates (a length that
/// large is refused by every caller anyway).
pub fn py_int(s: &str) -> Option<i64> {
    let t = s.trim_matches(|c: char| c.is_whitespace() || matches!(c, '\x1c'..='\x1f'));
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'+') => (false, &t[1..]),
        Some(b'-') => (true, &t[1..]),
        _ => (false, t),
    };
    let cs: Vec<char> = digits.chars().collect();
    if cs.is_empty() {
        return None;
    }
    let mut n: i128 = 0;
    for (i, &c) in cs.iter().enumerate() {
        if c == '_' {
            // only between two digits
            let before = i > 0 && decimal_value(cs[i - 1]).is_some();
            let after = cs.get(i + 1).is_some_and(|&d| decimal_value(d).is_some());
            if !(before && after) {
                return None;
            }
        } else {
            n = (n * 10 + i128::from(decimal_value(c)?)).min(i128::from(i64::MAX));
        }
    }
    let n = i64::try_from(n).expect("clamped to i64::MAX");
    Some(if neg { -n } else { n })
}

/// Python's `float(s)` for a `str`: Unicode digits and white space are read as ASCII, white space around the number is dropped,
/// underscores are allowed between digits only, `inf`, `infinity` and `nan` (any case, any sign) are numbers, and a number too
/// large for a float is `inf`. None is Python's `ValueError`.
pub fn py_float(s: &str) -> Option<f64> {
    let mut t = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            t.push(c); // ASCII is left as it is
        } else if c.is_whitespace() {
            t.push(' ');
        } else {
            // any other non-ASCII character becomes `?` in Python, which no number holds
            t.push(char::from_digit(decimal_value(c)?, 10).expect("a decimal digit"));
        }
    }
    let t = t.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r'));
    let b = t.as_bytes();
    let mut clean = String::with_capacity(t.len());
    for (i, &c) in b.iter().enumerate() {
        if c == b'_' {
            // only between two digits
            let before = i > 0 && b[i - 1].is_ascii_digit();
            let after = b.get(i + 1).is_some_and(u8::is_ascii_digit);
            if !(before && after) {
                return None;
            }
        } else {
            clean.push(c as char);
        }
    }
    // Rust and Python read the same text grammar (sign, digits with one point, exponent, inf, infinity, nan)
    // fallback: text that is not a float is None, as Python's ValueError that each caller handles
    clean.parse::<f64>().ok()
}

/// The status phrase `BaseHTTPRequestHandler.send_response` writes (`http.HTTPStatus` of Python 3.12). A code Python does not
/// know gets an empty phrase, as in Python.
pub fn reason(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        101 => "Switching Protocols",
        102 => "Processing",
        103 => "Early Hints",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        226 => "IM Used",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Request Entity Too Large",
        414 => "Request-URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Requested Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a Teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Entity",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "",
    }
}

/// The one-line explanation `send_error` prints under the codes this server sends itself.
fn explain(code: u16) -> &'static str {
    match code {
        400 => "Bad request syntax or unsupported method",
        414 => "URI is too long",
        431 => "The server is unwilling to process the request because its header fields are too large",
        501 => "Server does not support this operation",
        505 => "Cannot fulfill request",
        other => unreachable!("no error page for {other}"),
    }
}

/// `repr()` of a short ASCII-ish string, as Python prints a method or a request line in a message.
pub fn py_repr(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

/// The page `BaseHTTPRequestHandler.send_error(code, message)` sends.
pub fn error_page(code: u16, message: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: {code}</p>\n        <p>Message: {}.</p>\n        <p>Error code explanation: {code} - {}.</p>\n    </body>\n</html>\n",
        esc(message),
        esc(explain(code))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // expected values: Python 3.12.3 (`/usr/bin/python3`), run by hand on the same inputs
    #[test]
    fn urlsplit_as_python() {
        let sp = |t: &str| split_target(t).unwrap();
        assert_eq!(sp("/api/status?a=1"), ("/api/status".into(), "a=1".into()));
        assert_eq!(sp("http://h/api/status?since=1"), ("/api/status".into(), "since=1".into()));
        assert_eq!(sp("HTTP://h:5/a?b#frag"), ("/a".into(), "b".into()));
        assert_eq!(sp("/a#frag?x"), ("/a".into(), String::new()));
        assert_eq!(sp("/a?b?c"), ("/a".into(), "b?c".into()));
        assert_eq!(sp("*"), ("*".into(), String::new()));
        assert_eq!(sp("//h/p"), ("/p".into(), String::new())); // as urlsplit alone reads it: host `h`
        assert_eq!(sp("//h"), (String::new(), String::new()));
        assert_eq!(sp("/a\tb"), ("/ab".into(), String::new()));
        assert!(split_target("http://[::1/x").is_err());
        assert!(split_target("http://::1]/x").is_err());
    }

    #[test]
    fn double_slash_target_as_http_server() {
        assert_eq!(normalise_target("//api/status?a=1"), "/api/status?a=1");
        assert_eq!(normalise_target("///x//y"), "/x//y");
        assert_eq!(normalise_target("//h/p"), "/h/p");
        assert_eq!(normalise_target("/a//b"), "/a//b");
    }

    #[test]
    fn float_as_python() {
        for (s, want) in [
            ("1_000", Some(1000.0)),
            ("1_0", Some(10.0)),
            (" 12.5 ", Some(12.5)),
            ("\t1e3\n", Some(1000.0)),
            ("1_0.5_5", Some(10.55)),
            ("1e1_0", Some(1e10)),
            (".5", Some(0.5)),
            ("5.", Some(5.0)),
            ("+7", Some(7.0)),
            ("1e999", Some(f64::INFINITY)),
            ("-INF", Some(f64::NEG_INFINITY)),
            ("Infinity", Some(f64::INFINITY)),
            ("\u{660}\u{661}", Some(1.0)), // Arabic-Indic digits 0 and 1
            ("\u{a0}3\u{3000}", Some(3.0)),
            ("\x1f3", None), // ASCII control characters are not white space to float()
            ("_1", None),
            ("1_", None),
            ("1__0", None),
            ("1_.5", None),
            ("1._5", None),
            ("x", None),
            ("", None),
            ("  ", None),
            ("1 2", None),
            ("0x10", None),
            ("1,5", None),
            ("\u{e9}", None),
            ("in_f", None),
        ] {
            let got = py_float(s);
            assert_eq!(got, want, "{s:?}");
        }
        assert!(py_float("nan").unwrap().is_nan());
        assert!(py_float("-NaN").unwrap().is_nan());
        assert!(py_float(" +nan ").unwrap().is_nan());
    }

    #[test]
    fn phrases_and_error_page_as_python() {
        assert_eq!(reason(413), "Request Entity Too Large");
        assert_eq!(reason(501), "Not Implemented");
        assert_eq!(reason(799), "");
        assert_eq!(py_repr("PUT"), "'PUT'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        let page = error_page(501, &format!("Unsupported method ({})", py_repr("PUT")));
        assert_eq!(page.len(), 356); // Content-Length Python sent
        assert!(page.contains("<p>Message: Unsupported method ('PUT').</p>"));
        assert!(page.contains("<p>Error code explanation: 501 - Server does not support this operation.</p>"));
    }

    #[test]
    fn py_int_accepts_what_python_int_accepts() {
        // expected values from Python 3.14: int(" +15 "), int("1_5"), int("-7"), int("\u0661\u0662"), and the ValueError cases
        for (text, want) in [("15", Some(15)), (" +15 ", Some(15)), ("1_5", Some(15)), ("-7", Some(-7)), ("-0", Some(0)), ("\u{661}\u{662}", Some(12)), ("007", Some(7)), ("99999999999999999999999", Some(i64::MAX))] {
            assert_eq!(py_int(text), want, "{text:?}");
        }
        for text in ["", "+", "-", "abc", "1.5", "0x10", "--1", "1__5", "_15", "15_", "1 5", "15kb", "+-1", "1_", "\u{b2}"] {
            assert_eq!(py_int(text), None, "{text:?}");
        }
    }
}
