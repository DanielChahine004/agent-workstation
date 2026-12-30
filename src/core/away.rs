//! Away mode (design section 11, question 2): the rule natively, so a public build needs no Python hook.
//!
//! Away mode is ON only while the away file exists and its first line `Return: YYYY-MM-DD HH:MM` (local time) lies in the future;
//! past the return time it is OFF even if the file remains. A file that exists with no readable `Return:` first line is an error
//! that names the file. `tests/away_rule.rs` runs the machine's `away.py` and this code on the same inputs and requires equal
//! answers. Differences from `away.py`: digits other than ASCII 0-9 in the return time are refused (Python's `\d` takes any Unicode
//! decimal digit); the hour `24` and a year `0000` are refused, as `strptime` does.

use super::state::{remove_file, write_atomic, Mode};
use super::{when, Error, Result};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

/// The longest away note, in characters.
pub const NOTE_MAX: usize = 300;
/// The farthest return time `POST /api/away` takes.
pub const MAX_DAYS: f64 = 60.0;

/// The away file exists but has no readable `Return:` first line, or cannot be read.
#[derive(Debug, Clone, PartialEq)]
pub struct AwayFileError(pub String);

impl std::fmt::Display for AwayFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Python's `str.strip()` whitespace: Unicode `White_Space` plus the separators U+001C to U+001F.
pub fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn return_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\AReturn:[\s\x1c-\x1f]*([0-9]{4})-([0-9]{2})-([0-9]{2})[ T]([0-9]{1,2}):([0-9]{2})\z").expect("the return pattern is valid"))
}

/// The bytes without a leading UTF-8 byte order mark (`utf-8-sig`).
fn drop_bom(b: &[u8]) -> &[u8] {
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &b[3..]
    } else {
        b
    }
}

/// The first line of the text as Python's `readline().strip()` reads it (universal newlines, a leading BOM dropped).
fn first_line(bytes: &[u8]) -> String {
    let bytes = drop_bom(bytes);
    let text = String::from_utf8_lossy(bytes);
    // fallback: a text with no line end is one line
    let end = text.find(['\n', '\r']).unwrap_or(text.len());
    text[..end].trim_matches(py_space).to_string()
}

/// The return time in the first line of the file's content.
pub fn parse_return(bytes: &[u8], path: &Path) -> std::result::Result<DateTime, AwayFileError> {
    let first = first_line(bytes);
    let bad = || AwayFileError(format!("away file {} has no readable first line `Return: YYYY-MM-DD HH:MM` (found {})", path.display(), crate::cli::ctx::py_repr(&first.chars().take(80).collect::<String>())));
    let c = return_re().captures(&first).ok_or_else(bad)?;
    // the pattern admits only ASCII digits of the right length, so these parses cannot fail
    let n = |i: usize| c[i].parse::<i16>().expect("digits");
    let (y, mo, d, h, mi) = (n(1), n(2), n(3), n(4), n(5));
    if y < 1 || !(0..=23).contains(&h) || !(0..=59).contains(&mi) {
        return Err(bad());
    }
    DateTime::new(y, mo as i8, d as i8, h as i8, mi as i8, 0, 0).map_err(|_| bad())
}

/// The return time, or None when the away file does not exist.
pub fn away_return(path: &Path) -> std::result::Result<Option<DateTime>, AwayFileError> {
    match std::fs::read(path) {
        Ok(b) => parse_return(&b, path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            let s = e.to_string();
            let why = s.split(" (os error").next().expect("a split yields a first piece").to_string();
            Err(AwayFileError(format!("away file {} exists but cannot be read: {why}", path.display())))
        }
    }
}

/// On while a return time exists and lies after `now` (naive local time).
pub fn away_on(ret: Option<DateTime>, now: DateTime) -> bool {
    ret.is_some_and(|r| now < r)
}

/// Local naive time of unix time `t`.
pub fn local_civil(t: f64) -> Result<DateTime> {
    let ts = jiff::Timestamp::from_second(t.floor() as i64).map_err(|e| Error::Other(format!("time {t}: {e}")))?;
    Ok(ts.to_zoned(when::local_zone()).datetime())
}

/// Unix time of a naive local time (`time.mktime`): in the repeated hour when summer time ends, the later one (glibc's pick).
pub fn local_epoch(d: DateTime) -> Result<f64> {
    epoch_in(&when::local_zone(), d)
}

/// `local_epoch` in a given zone. A time too far ahead for the time stamp range (about the year 9999) is worked out from its UTC
/// reading and the zone's offset at the last day the range holds; that is logged and counted.
fn epoch_in(tz: &TimeZone, d: DateTime) -> Result<f64> {
    match tz.to_ambiguous_zoned(d).later() {
        Ok(z) => Ok(z.timestamp().as_second() as f64),
        Err(e) => {
            let last = Timestamp::MAX.checked_sub(SignedDuration::from_hours(24)).map_err(|x| Error::Other(format!("time stamp range: {x}")))?;
            let offset = tz.to_offset(last).seconds();
            let utc = d.duration_since(DateTime::constant(1970, 1, 1, 0, 0, 0, 0)).as_secs();
            super::fallback::used_once("far", "far-future local time", format!("local time {d}: {e}"), "its UTC reading less the zone's offset on the last day the range holds");
            Ok((utc - i64::from(offset)) as f64)
        }
    }
}

/// `YYYY-MM-DD HH:MM`.
fn minute_text(d: DateTime) -> String {
    d.strftime("%Y-%m-%d %H:%M").to_string()
}

/// The note under the first line of the file, and the last 5 driver lines of the log, newest first, with the log's change time.
/// A file that exists but cannot be read is an error that names it.
fn note_and_log(file: &Path, log: &Path) -> Result<(String, Vec<String>, Option<f64>)> {
    let note = match std::fs::read(file) {
        Ok(b) => {
            let t = String::from_utf8_lossy(drop_bom(&b)).replace("\r\n", "\n").replace('\r', "\n");
            let rest = t.split_once('\n').map_or("", |x| x.1); // fallback: an away file with only a first line has an empty note
            rest.trim_matches(py_space).chars().take(NOTE_MAX).collect()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(Error::io("read", file, e)),
    };
    // Python's `\d` takes any Unicode decimal digit, as the regex crate's does
    static SKIP: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let skip = SKIP.get_or_init(|| Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d (chat reply|upstream wake) ").expect("valid"));
    match std::fs::read(log) {
        Ok(b) => {
            let t = String::from_utf8_lossy(drop_bom(&b)).into_owned();
            // chat replies and upstream wake-ups are no driver runs
            let lines: Vec<&str> = py_splitlines(&t).into_iter().map(|l| l.trim_matches(py_space)).filter(|l| !l.is_empty() && !skip.is_match(l)).collect();
            let keep = lines.iter().rev().take(5).map(|l| l.chars().take(300).collect::<String>()).collect();
            Ok((note, keep, log_change_time(log)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((note, vec![], None)),
        Err(e) => {
            // the log only informs: Python ignores an unreadable one (job.py `_away_read` catches OSError), and away mode stays as the file says
            super::fallback::used_once(&log.display().to_string(), "away log", format!("{}: {e}", log.display()), "an empty log, as Python");
            Ok((note, vec![], None))
        }
    }
}

/// When the log last changed; None, logged and counted, when that cannot be read (as Python, which ignores the error).
fn log_change_time(log: &Path) -> Option<f64> {
    let read = || -> std::io::Result<f64> {
        let mt = std::fs::metadata(log)?.modified()?;
        mt.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).map_err(std::io::Error::other)
    };
    match read() {
        Ok(t) => Some(t),
        Err(e) => {
            super::fallback::used_once(&log.display().to_string(), "away log change time", format!("{}: {e}", log.display()), "no change time, as Python");
            None
        }
    }
}

/// Python's `str.splitlines()`: lines end at \n, \r, \r\n, \x0b, \x0c, \x1c-\x1e, \x85, U+2028 and U+2029; a final empty piece is not a line.
pub fn py_splitlines(t: &str) -> Vec<&str> {
    let mut out = vec![];
    let (mut start, mut chars) = (0, t.char_indices().peekable());
    while let Some((i, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&t[start..i]);
            start = i + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
                chars.next();
                start += 1;
            }
        }
    }
    if start < t.len() {
        out.push(&t[start..]);
    }
    out
}

/// The `away` block of the status. `passed`: the file exists and its return time has passed (away mode is off). `bad` and `error`:
/// the file has no readable `Return:` line or cannot be read (away mode is off; the error names the file). Does not fail: every
/// failure is reported in `bad` and `error`.
pub fn away_state(file: &Path, log: &Path, now: f64) -> Value {
    let mut d = json!({"on": false, "return": null, "return_t": null, "passed": false, "note": "", "bad": false, "error": null, "log": [], "log_t": null});
    let set = |d: &mut Value, k: &str, v: Value| d[k] = v;
    let bad = |d: &mut Value, msg: String| {
        d["bad"] = json!(true);
        d["error"] = json!(msg);
    };
    match note_and_log(file, log) {
        Ok((note, lines, t)) => {
            set(&mut d, "note", json!(note));
            set(&mut d, "log", json!(lines));
            set(&mut d, "log_t", json!(t));
        }
        Err(e) => {
            bad(&mut d, format!("away state unreadable: {e}"));
            return d;
        }
    }
    let ret = match away_return(file) {
        Ok(r) => r,
        Err(e) => {
            bad(&mut d, e.0);
            return d;
        }
    };
    let (Ok(nowc), Some(r)) = (local_civil(now), ret) else {
        return d;
    };
    // on or off is decided on the civil times alone, as Python's `away_on`; the unix time only fills `return_t`
    let on = away_on(Some(r), nowc);
    d["on"] = json!(on);
    d["passed"] = json!(!on);
    set(&mut d, "return", json!(minute_text(r)));
    match local_epoch(r) {
        Ok(t) => set(&mut d, "return_t", json!(t)),
        Err(e) => {
            // the answer is the file's own: on or off stays, and the error names what could not be converted
            bad(&mut d, format!("away state unreadable: {e}"));
        }
    }
    d
}

/// The time a typed return (`2026-12-09 18:00`, local) stands for, else why it is refused.
pub fn return_epoch(ret: Option<&str>, file: &Path) -> std::result::Result<f64, String> {
    let ok_shape = |s: &str| {
        let b = s.as_bytes();
        b.len() == 16 && b.iter().enumerate().all(|(i, c)| if [4, 7].contains(&i) { *c == b'-' } else if i == 10 { *c == b' ' } else if i == 13 { *c == b':' } else { c.is_ascii_digit() })
    };
    let ret = ret.filter(|s| ok_shape(s)).ok_or("return time must look like 2026-12-09 18:00")?;
    let parsed = parse_return(format!("Return: {ret}").as_bytes(), file).and_then(|d| local_epoch(d).map_err(|e| AwayFileError(e.to_string())));
    parsed.map_err(|_| "return time is not a real date".to_string())
}

/// Apply a `POST /api/away` body: `(200, "ok")` or `(400 or 500, reason)`. Writes or removes only the away file.
pub fn away_set(file: &Path, p: &serde_json::Map<String, Value>, now: f64) -> (u16, String) {
    let Some(on) = p.get("on").and_then(Value::as_bool) else { return (400, "on must be true or false".into()) };
    if !on {
        return match remove_file(file) {
            Ok(_) => (200, "ok".into()),
            Err(e) => (500, format!("could not turn away mode off: {e}")),
        };
    }
    let ret = p.get("return").and_then(Value::as_str);
    let t = match return_epoch(ret, file) {
        Ok(t) => t,
        Err(why) => return (400, why),
    };
    let ret = ret.expect("a return time that was read is there");
    if t <= now {
        return (400, "return time must be in the future".into());
    }
    if t > now + MAX_DAYS * 86400.0 {
        return (400, format!("return time must be within {} days", MAX_DAYS as i64));
    }
    let note = match p.get("note") {
        None => "",
        Some(Value::String(s)) if s.chars().count() <= NOTE_MAX => s.as_str(),
        _ => return (400, format!("note must be text of at most {NOTE_MAX} characters")),
    };
    let note = note.trim_matches(py_space);
    let text = format!("Return: {ret}\n{}", if note.is_empty() { String::new() } else { format!("\n{note}\n") });
    if let Some(dir) = file.parent() {
        if let Err(e) = super::state::create_dir_all(dir) {
            return (500, format!("could not turn away mode on: {e}"));
        }
    }
    match write_atomic(file, text.as_bytes(), Mode::Default) {
        Ok(()) => (200, "ok".into()),
        Err(e) => (500, format!("could not turn away mode on: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ret(text: &str) -> std::result::Result<DateTime, AwayFileError> {
        parse_return(text.as_bytes(), Path::new("/x/away-mode.md"))
    }

    #[test]
    fn the_first_line_decides() {
        assert_eq!(ret("Return: 2026-12-09 18:00\nnote\n").unwrap().to_string(), "2026-12-09T18:00:00");
        assert_eq!(ret("\u{feff}Return:2026-12-09T7:05\r\nx").unwrap().to_string(), "2026-12-09T07:05:00");
        for bad in ["", "Return: 2026-12-09", "return: 2026-12-09 18:00", "Return: 2026-12-09 24:00", "Return: 2026-13-09 18:00", "Return: 2026-02-30 18:00",
                    "Return: 0000-01-01 00:00", "\nReturn: 2026-12-09 18:00", "Return: 2026-12-09 18:00 x", "Return: 2026-12-09 18:60"] {
            let e = ret(bad).unwrap_err();
            assert!(e.0.starts_with("away file /x/away-mode.md has no readable first line `Return: YYYY-MM-DD HH:MM` (found "), "{bad:?}: {e}");
        }
    }

    #[test]
    fn on_only_before_the_return_time() {
        let r = ret("Return: 2026-12-09 18:00").unwrap();
        let at = |s: &str| s.parse::<DateTime>().unwrap();
        assert!(away_on(Some(r), at("2026-12-09T17:59:59")));
        assert!(!away_on(Some(r), at("2026-12-09T18:00:00")));
        assert!(!away_on(None, at("2000-01-01T00:00:00")));
    }

    fn files(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let d = crate::core::testutil::scratch(name);
        (d.join("away-mode.md"), d.join("away-log.md"))
    }

    #[test]
    fn state_block_for_each_case() {
        let (f, l) = files("away_state");
        let now = 1_797_508_800.0; // 2026-12-17 12:00 UTC
        let s = away_state(&f, &l, now);
        assert_eq!((s["on"].as_bool(), s["bad"].as_bool(), s["return"].is_null()), (Some(false), Some(false), true));
        std::fs::write(&f, "Return: 2099-01-01 00:00\n\n made-up note \n").unwrap();
        std::fs::write(&l, "2026-12-09 10:00 nudge a (auto): x\n2026-12-09 10:01 chat reply b: x\n\n2026-12-09 10:02 upstream wake c: y\n2026-12-09 10:03 nudge d: z\n").unwrap();
        let s = away_state(&f, &l, now);
        assert_eq!(s["on"], json!(true));
        assert_eq!(s["return"], json!("2099-01-01 00:00"));
        assert_eq!(s["note"], json!("made-up note"));
        assert_eq!(s["log"], json!(["2026-12-09 10:03 nudge d: z", "2026-12-09 10:00 nudge a (auto): x"]));
        assert!(s["log_t"].as_f64().unwrap() > 1.7e9);
        std::fs::write(&f, "Return: 2001-01-01 00:00\n").unwrap();
        let s = away_state(&f, &l, now);
        assert_eq!((s["on"].as_bool(), s["passed"].as_bool()), (Some(false), Some(true)));
        std::fs::write(&f, "junk\n").unwrap();
        let s = away_state(&f, &l, now);
        assert_eq!((s["bad"].as_bool(), s["on"].as_bool()), (Some(true), Some(false)));
        assert!(s["error"].as_str().unwrap().contains("has no readable first line"));
    }

    // Expected values below: Python 3 on the same inputs (`splitlines`, `time.mktime` with TZ=America/New_York, `away_state` of job.py).
    #[test]
    fn an_unreadable_log_leaves_away_mode_as_the_file_says() {
        let (f, l) = files("away_log_dir");
        std::fs::write(&f, "Return: 2099-01-01 00:00\n").unwrap();
        std::fs::create_dir(&l).unwrap(); // the log is a directory: read fails with EISDIR
        let s = away_state(&f, &l, 1_797_508_800.0);
        assert_eq!((s["on"].as_bool(), s["bad"].as_bool(), s["return"].as_str()), (Some(true), Some(false), Some("2099-01-01 00:00")));
        assert_eq!((s["log"].clone(), s["log_t"].clone()), (json!([]), Value::Null));
    }

    #[test]
    fn the_log_is_split_into_lines_as_pythons_splitlines() {
        // Python: "a\rb\r".splitlines() == ["a", "b"]; "a\x0cb\x1dc\u2028d\x85e\r\nf".splitlines() == ["a", "b", "c", "d", "e", "f"]
        assert_eq!(py_splitlines("a\rb\r"), ["a", "b"]);
        assert_eq!(py_splitlines("a\x0cb\x1dc\u{2028}d\u{85}e\r\nf"), ["a", "b", "c", "d", "e", "f"]);
        assert_eq!(py_splitlines("x\n\ny\n"), ["x", "", "y"]);
        let (f, l) = files("away_splitlines");
        std::fs::write(&f, "Return: 2099-01-01 00:00\n").unwrap();
        std::fs::write(&l, "2026-12-09 10:00 nudge a: x\r2026-12-09 10:01 nudge b: y\r\x0c٢026-12-09 10:02 chat reply b: z").unwrap();
        // Python's `\d` takes the Arabic-Indic digit, so the last line is a chat reply and is filtered out
        assert_eq!(away_state(&f, &l, 1_797_508_800.0)["log"], json!(["2026-12-09 10:01 nudge b: y", "2026-12-09 10:00 nudge a: x"]));
    }

    #[test]
    fn a_return_time_far_ahead_is_on_and_gets_its_unix_time() {
        let (f, l) = files("away_far");
        std::fs::write(&f, "Return: 9999-12-31 23:59\n").unwrap();
        let s = away_state(&f, &l, 1_797_508_800.0);
        // Python: on True, return_t 253402261140.0 under UTC; any zone is within a day of it
        assert_eq!((s["on"].as_bool(), s["bad"].as_bool()), (Some(true), Some(false)), "{s}");
        assert!((s["return_t"].as_f64().unwrap() - 253_402_261_140.0).abs() <= 86_400.0);
    }

    #[test]
    fn the_repeated_hour_takes_the_later_time_as_mktime_does() {
        let ny = TimeZone::get("America/New_York").unwrap();
        // 2027-11-07 01:30 happens twice in New York; Python's time.mktime gives 1825569000.0 (standard time, the later one)
        assert_eq!(epoch_in(&ny, "2027-11-07T01:30:00".parse().unwrap()).unwrap(), 1_825_569_000.0);
    }

    #[test]
    fn set_rules() {
        let (f, _) = files("away_set");
        let now = 1_797_508_800.0;
        let body = |v: Value| v.as_object().unwrap().clone();
        let at = |days: f64| local_civil(now + days * 86400.0).unwrap().strftime("%Y-%m-%d %H:%M").to_string();
        assert_eq!(away_set(&f, &body(json!({"on": "yes"})), now), (400, "on must be true or false".into()));
        assert_eq!(away_set(&f, &body(json!({"on": true})), now).0, 400);
        assert_eq!(away_set(&f, &body(json!({"on": true, "return": "2001-01-01 00:00"})), now), (400, "return time must be in the future".into()));
        assert_eq!(away_set(&f, &body(json!({"on": true, "return": "2026-02-30 00:00"})), now), (400, "return time is not a real date".into()));
        assert_eq!(away_set(&f, &body(json!({"on": true, "return": at(61.0)})), now), (400, "return time must be within 60 days".into()));
        assert_eq!(away_set(&f, &body(json!({"on": true, "return": at(2.0), "note": "x".repeat(301)})), now).0, 400);
        assert_eq!(away_set(&f, &body(json!({"on": true, "return": at(2.0), "note": 5})), now).0, 400);
        assert!(!f.exists());
        assert_eq!(away_set(&f, &body(json!({"on": true, "return": at(2.0), "note": " hi "})), now), (200, "ok".into()));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), format!("Return: {}\n\nhi\n", at(2.0)));
        assert_eq!(away_set(&f, &body(json!({"on": false})), now), (200, "ok".into()));
        assert!(!f.exists());
        assert_eq!(away_set(&f, &body(json!({"on": false})), now), (200, "ok".into()), "off twice is fine");
    }
}
