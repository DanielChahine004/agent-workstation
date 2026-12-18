//! Reading JSON the way Python's `d.get(k) or default` does: GitHub, the ledger and the state files are read tolerantly, so a
//! key that is missing or of another type reads as a named empty value. Each helper names that one substitution.

use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

static NULL: Value = Value::Null;
static EMPTY: Vec<Value> = Vec::new();

/// `v[k]`, or JSON null where `v` has no such key (Python `dict.get(k)`).
pub fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    match v.get(k) {
        Some(x) => x,
        None => &NULL,
    }
}

/// A string value; any other value reads as "" (Python `x or ""` on the strings the callers expect).
pub fn s(v: &Value) -> &str {
    match v {
        Value::String(t) => t,
        _ => "",
    }
}

/// The list of a JSON array; any other value reads as an empty list.
pub fn list(v: &Value) -> &[Value] {
    match v {
        Value::Array(a) => a,
        _ => &EMPTY,
    }
}

/// A whole number that is not a bool (Python `isinstance(x, int) and not isinstance(x, bool)`).
pub fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// A whole number, 0 where there is none (Python `x.get(k) or 0`).
pub fn int0(v: &Value) -> i64 {
    // fallback: a missing or non-numeric value reads as 0, as Python `x or 0`
    int(v).unwrap_or(0)
}

/// A number as a float, 0.0 where there is none.
pub fn num0(v: &Value) -> f64 {
    // fallback: a missing or non-numeric value reads as 0, as Python `x or 0`
    num(v).unwrap_or(0.0)
}

/// A number that is not a bool, as a float.
pub fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Python truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(t) => !t.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `v` as an object, or an empty object (Python `x or {}`).
pub fn obj(v: &Value) -> &Map<String, Value> {
    static E: OnceLock<Map<String, Value>> = OnceLock::new();
    match v {
        Value::Object(m) => m,
        _ => E.get_or_init(Map::new),
    }
}

/// The first `n` characters (Python `s[:n]`).
pub fn cut(t: &str, n: usize) -> String {
    t.chars().take(n).collect()
}

/// A Value as Python's `str()` shows the ids GitHub sends: a whole number as digits, anything else as "None".
pub fn py_id(v: &Value) -> String {
    match int(v) {
        Some(i) => i.to_string(),
        None => "None".to_string(),
    }
}

/// `x[0]` of a node list, or an empty object.
pub fn first(v: &Value) -> &Value {
    match list(v).first() {
        Some(x) => x,
        None => &NULL,
    }
}

/// `s.split()` joined by one space, then cut (Python `" ".join(s.split())[:n]`).
pub fn snippet(t: &str, n: usize) -> String {
    cut(&t.split_whitespace().collect::<Vec<_>>().join(" "), n)
}

fn ts_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})Z$").expect("static regex"))
}

/// A GitHub time `YYYY-MM-DDTHH:MM:SSZ` as epoch seconds; anything else is 0.0 (job.py `_gh_ts`; an absent time is "not known").
pub fn gh_ts(v: &Value) -> f64 {
    // fallback: a time that is not in GitHub's form is not known and reads zero, as Python
    let Some(c) = ts_re().captures(s(v)) else { return 0.0 };
    let p = |i: usize| c[i].parse::<i16>().expect("two or four digits");
    match jiff::civil::DateTime::new(p(1), p(2) as i8, p(3) as i8, p(4) as i8, p(5) as i8, p(6) as i8, 0) {
        Ok(d) => match d.to_zoned(jiff::tz::TimeZone::UTC) {
            Ok(z) => z.timestamp().as_second() as f64,
            // fallback: a time that does not exist reads as not known, as Python's strptime error did
            Err(_) => 0.0,
        },
        // fallback: a time that does not exist reads as not known, as Python's strptime error did
        Err(_) => 0.0,
    }
}

/// Text of an io error as C's `strerror` gives it (Python `OSError.strerror`): Rust adds " (os error N)".
pub fn strerror(e: &std::io::Error) -> String {
    let t = e.to_string();
    match t.rfind(" (os error ") {
        Some(i) => t[..i].to_string(),
        None => t,
    }
}

/// The last non-empty line of a text, cut to `n` characters (Python `(text.strip().splitlines() or [default])[-1][:n]`).
pub fn last_line(text: &str, default: &str, n: usize) -> String {
    match text.trim().lines().last() {
        Some(l) => cut(l, n),
        None => cut(default, n),
    }
}

/// JSON text as Python's `json.dumps(obj, indent=1)` lays it out (one space per level), for the state files Python also reads.
pub fn pretty(v: &Value) -> String {
    use serde::Serialize;
    let mut buf = Vec::new();
    let f = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, f);
    v.serialize(&mut ser).expect("a JSON value always serialises");
    String::from_utf8(buf).expect("JSON is UTF-8")
}
