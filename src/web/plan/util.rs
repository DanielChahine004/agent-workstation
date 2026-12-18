//! Python behaviours the gauges' numbers depend on: `round`, `sum` of floats (compensated since Python 3.12), string whitespace
//! and `splitlines`, truth of a JSON value, a time as `datetime.fromisoformat` reads it.

use serde_json::Value;

/// Python's `round(x, nd)`: the decimal text of the exact binary value, rounded half to even, read back.
pub fn py_round(x: f64, nd: usize) -> f64 {
    format!("{x:.nd$}").parse().expect("a formatted float parses")
}

/// Python 3.12 `sum()` of floats: Neumaier compensation, so the last digits equal Python's. An empty list gives 0.0; callers that
/// must show Python's integer 0 for an empty `sum` use [`sum_value`].
pub fn py_sum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let (mut f, mut c) = (0.0f64, 0.0f64);
    for x in xs {
        let t = f + x;
        if f.abs() >= x.abs() {
            c += (f - t) + x;
        } else {
            c += (x - t) + f;
        }
        f = t;
    }
    if c != 0.0 && c.is_finite() {
        f += c;
    }
    f
}

/// `sum(xs)` as JSON: Python's integer `0` for an empty list, else the float.
pub fn sum_value(xs: &[f64]) -> Value {
    if xs.is_empty() {
        Value::from(0)
    } else {
        Value::from(py_sum(xs.iter().copied()))
    }
}

/// `round(sum(xs), nd)` as JSON (integer 0 for an empty list).
pub fn rounded_sum_value(xs: &[f64], nd: usize) -> Value {
    if xs.is_empty() {
        Value::from(0)
    } else {
        Value::from(py_round(py_sum(xs.iter().copied()), nd))
    }
}

/// Python's `bool(value)` of a decoded JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_none_or(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str.isspace` of one character: Unicode white space, and the separators U+001C to U+001F.
pub fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `str.splitlines()`: line ends at \n, \r, \r\n, \v, \f, U+001C to U+001E, U+0085, U+2028 and U+2029, none kept.
pub fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = vec![];
    let (mut start, mut chars) = (0, s.char_indices().peekable());
    while let Some((i, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
                chars.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// The epoch seconds of a transcript time stamp, as `datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()` reads it (a time
/// with no offset is local time). `None` where Python raises: a text that is not a time stamp.
pub fn parse_iso_ts(s: &str, zone: &jiff::tz::TimeZone) -> Option<f64> {
    let s = s.replace('Z', "+00:00");
    let read = || -> Result<f64, jiff::Error> {
        let first = match s.parse::<jiff::Timestamp>() {
            Ok(t) => return Ok(epoch_of(t)),
            Err(e) => e,
        };
        // a time without an offset is local time, as Python reads it
        let dt = s.parse::<jiff::civil::DateTime>().map_err(|_| first)?;
        Ok(epoch_of(dt.to_zoned(zone.clone())?.timestamp()))
    };
    // fallback: a text that is no time stamp gives None, as Python's ValueError does
    read().ok()
}

/// Epoch seconds as Python's `datetime.timestamp()` computes them: whole microseconds over 1e6.
pub fn epoch_of(t: jiff::Timestamp) -> f64 {
    (t.as_nanosecond() / 1000) as f64 / 1e6
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_is_python_round() {
        // values from CPython 3.12: round(0.285, 2) = 0.28 (the double is below the tie), round(2.675, 2) = 2.67, round(0.5, 0) = 0, round(1.5, 0) = 2, round(2.5, 0) = 2, round(0.12345, 4) = 0.1235 (double above), round(1e22, 2) = 1e22, round(-0.00004, 4) = -0.0
        for (x, nd, want) in [(0.285, 2, 0.28), (2.675, 2, 2.67), (0.5, 0, 0.0), (1.5, 0, 2.0), (2.5, 0, 2.0), (0.12345, 4, 0.1235), (1e22, 2, 1e22), (-0.00004, 4, -0.0)] {
            assert_eq!(py_round(x, nd), want, "round({x}, {nd})");
        }
    }

    #[test]
    fn sum_is_compensated_like_python_3_12() {
        // CPython 3.12: sum([0.1] * 10) == 1.0 (a naive loop gives 0.9999999999999999); sum([1e100, 1.0, -1e100]) == 1.0
        assert_eq!(py_sum([0.1; 10]), 1.0);
        assert_eq!(py_sum([1e100, 1.0, -1e100]), 1.0);
        assert_eq!(py_sum([]), 0.0);
        assert_eq!(sum_value(&[]).to_string(), "0");
        assert_eq!(sum_value(&[0.5, 0.25]).to_string(), "0.75");
    }

    #[test]
    fn splitlines_as_python() {
        // "a\r\nb\rc\n\nd\x0be ".splitlines() == ['a', 'b', 'c', '', 'd', 'e']; no trailing empty piece
        assert_eq!(py_splitlines("a\r\nb\rc\n\nd\x0be\u{2028}"), ["a", "b", "c", "", "d", "e"]);
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(py_splitlines("x"), ["x"]);
    }

    #[test]
    fn iso_time_stamps() {
        let utc = jiff::tz::TimeZone::UTC;
        // datetime.fromisoformat("2025-12-06T06:26:40.123+00:00").timestamp() == 1765002400.123
        assert_eq!(parse_iso_ts("2025-12-06T06:26:40.123Z", &utc), Some(1765002400.123));
        assert_eq!(parse_iso_ts("2025-12-06T16:26:40+10:00", &utc), Some(1765002400.0));
        assert_eq!(parse_iso_ts("2025-12-06T06:26:40", &utc), Some(1765002400.0));
        assert_eq!(parse_iso_ts("yesterday", &utc), None);
        assert_eq!(parse_iso_ts("", &utc), None);
    }

    #[test]
    fn truth_of_json() {
        use serde_json::json;
        for (v, t) in [(json!(null), false), (json!(0), false), (json!(0.0), false), (json!(2), true), (json!(""), false), (json!("x"), true), (json!([]), false), (json!({}), false), (json!({"a": 1}), true)] {
            assert_eq!(truthy(&v), t, "{v}");
        }
    }
}
