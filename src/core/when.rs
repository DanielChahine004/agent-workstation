//! Time: job ids, `--since`, `--eta`, local time formatting.

use super::{Error, Result};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::Timestamp;
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch, as Python's `time.time()`.
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("the system clock is before 1970").as_secs_f64()
}

/// The local time zone: `TZ`, else `/etc/localtime`. With neither, UTC, logged once on stderr.
pub fn local_zone() -> TimeZone {
    static NOTE: Once = Once::new();
    let tz_set = std::env::var_os("TZ").is_some_and(|v| !v.is_empty());
    if !tz_set && !std::path::Path::new("/etc/localtime").exists() {
        NOTE.call_once(|| eprintln!("job: no time zone found (TZ unset, no /etc/localtime): using UTC"));
    }
    TimeZone::system()
}

fn timestamp_of(t: f64) -> Result<Timestamp> {
    let secs = t.floor();
    let nanos = ((t - secs) * 1e9) as i32;
    Timestamp::new(secs as i64, nanos).map_err(|e| Error::Parse(format!("time {t} out of range: {e}")))
}

/// `strftime` of unix time `t` in zone `tz`.
pub fn format_in(t: f64, tz: &TimeZone, fmt: &str) -> Result<String> {
    let z = timestamp_of(t)?.to_zoned(tz.clone());
    Ok(z.strftime(fmt).to_string())
}

/// A job id `MMDD-HHMMSS-xxxx` for unix time `t` in zone `tz`, with `rand` as the 4 hex digits.
pub fn job_id_at(t: f64, tz: &TimeZone, rand: [u8; 2]) -> Result<String> {
    Ok(format!("{}{:02x}{:02x}", format_in(t, tz, "%m%d-%H%M%S-")?, rand[0], rand[1]))
}

/// A new job id for now, local time, 2 random bytes from the system.
pub fn new_job_id() -> Result<String> {
    let mut r = [0u8; 2];
    crate::core::random::fill(&mut r)
        .map_err(|e| Error::Other(format!("cannot read random bytes: {e}")))?;
    job_id_at(now(), &local_zone(), r)
}

/// Unix time of a `--since` text, as Python's `parse_since` (job.py:13608): `2h`, `30m`, `1d`, `1w`, `45s` (that long ago),
/// a unix timestamp, an ISO date or date-time (local time unless it carries `Z` or an offset).
pub fn parse_since(s: &str, now: f64, tz: &TimeZone) -> Result<f64> {
    let s = s.trim();
    let bad = || Error::Parse(format!("bad --since {s:?}"));
    if let Some(last) = s.chars().last() {
        let mult = match last {
            's' => Some(1.0),
            'm' => Some(60.0),
            'h' => Some(3600.0),
            'd' => Some(86400.0),
            'w' => Some(604800.0),
            _ => None,
        };
        if let Some(m) = mult {
            let body = s[..s.len() - 1].trim_end();
            if let Some(n) = plain_number(body) {
                return Ok(now - n * m);
            }
        }
    }
    if let Some(n) = plain_number(s) {
        return Ok(n);
    }
    // fallback: a time text without a trailing Z is read as it is
    let iso = s.strip_suffix('Z').map_or_else(|| s.to_string(), |p| format!("{p}+00:00"));
    // fallback: text that is not an ISO timestamp falls to the next form tried below, which errors if none fits
    if let Ok(ts) = iso.parse::<Timestamp>() {
        return Ok(ts.as_second() as f64 + f64::from(ts.subsec_nanosecond()) / 1e9);
    }
    let dt: DateTime = s.parse().map_err(|_| bad())?;
    let z = dt.to_zoned(tz.clone()).map_err(|_| bad())?;
    let ts = z.timestamp();
    Ok(ts.as_second() as f64 + f64::from(ts.subsec_nanosecond()) / 1e9)
}

/// `\d+(\.\d+)?` as a number, else None.
fn plain_number(s: &str) -> Option<f64> {
    // fallback: no point in the text means there is no fraction part
    let (int, frac) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
    let digits = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    if digits(int) && frac.is_none_or(digits) {
        // fallback: text that is not a plain number is None, so the caller tries the next date form
        s.parse().ok()
    } else {
        None
    }
}

/// Seconds in an `--eta` like `10m`, `1h45m`, `1h 45m`, `40s`, `1.5h`, as Python's `eta_seconds` (job.py:13040). Anything
/// else (`90`, `about 10m`, `0m`, empty) is None: a job without a clear eta is never marked stuck.
pub fn eta_seconds(s: &str) -> Option<f64> {
    let b: Vec<char> = s.trim().chars().collect();
    let (mut i, mut total, mut parts) = (0, 0.0, 0);
    while i < b.len() {
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i < b.len() && b[i] == '.' {
            let dot = i;
            i += 1;
            let f0 = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == f0 || (dot == start && i == f0) {
                return None; // "1." or "."
            }
        }
        if i == start {
            return None;
        }
        let num: String = b[start..i].iter().collect();
        while i < b.len() && b[i].is_whitespace() {
            i += 1;
        }
        let mult = match b.get(i).map(|c| c.to_ascii_lowercase()) {
            Some('d') => 86400.0,
            Some('h') => 3600.0,
            Some('m') => 60.0,
            Some('s') => 1.0,
            _ => return None,
        };
        i += 1;
        while i < b.len() && b[i].is_whitespace() {
            i += 1;
        }
        // fallback: a duration that does not parse is None; the caller reports it
        total += num.parse::<f64>().ok()? * mult;
        parts += 1;
    }
    (parts > 0 && total != 0.0).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz(name: &str) -> TimeZone {
        TimeZone::get(name).unwrap()
    }

    // 2026-12-17 00:00:00 UTC = 1797465600 (days since epoch 20804 x 86400).
    const T: f64 = 1_797_465_600.0;

    #[test]
    fn id_uses_local_time_with_dst() {
        // New York is UTC-5 in December (EST): 19:00:00 on the 16th. London is UTC+0 in winter.
        assert_eq!(job_id_at(T, &tz("America/New_York"), [0xab, 0x05]).unwrap(), "1216-190000-ab05");
        assert_eq!(job_id_at(T, &tz("Europe/London"), [0x00, 0xff]).unwrap(), "1217-000000-00ff");
        // New York in June is UTC-4 (EDT): 2026-06-17 00:00 UTC = 20:00 on the 16th local.
        assert_eq!(job_id_at(T - 183.0 * 86400.0, &tz("America/New_York"), [1, 2]).unwrap(), "0616-200000-0102");
    }

    #[test]
    fn new_ids_have_the_schema_shape() {
        let id = new_job_id().unwrap();
        let b = id.as_bytes();
        assert_eq!(b.len(), 16, "{id}");
        assert!(b[4] == b'-' && b[11] == b'-', "{id}");
        assert!(id[12..].bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)), "{id}");
    }

    #[test]
    fn since_relative() {
        let u = TimeZone::UTC;
        assert_eq!(parse_since("2h", T, &u).unwrap(), T - 7200.0);
        assert_eq!(parse_since("30m", T, &u).unwrap(), T - 1800.0);
        assert_eq!(parse_since("1d", T, &u).unwrap(), T - 86400.0);
        assert_eq!(parse_since("1.5h", T, &u).unwrap(), T - 5400.0);
        assert_eq!(parse_since("2 w", T, &u).unwrap(), T - 1_209_600.0);
        assert_eq!(parse_since("  45s ", T, &u).unwrap(), T - 45.0);
    }

    #[test]
    fn since_absolute() {
        let u = TimeZone::UTC;
        assert_eq!(parse_since("1797465600", T, &u).unwrap(), T);
        assert_eq!(parse_since("1797465600.5", T, &u).unwrap(), T + 0.5);
        assert_eq!(parse_since("2026-12-17", 0.0, &u).unwrap(), T);
        assert_eq!(parse_since("2026-12-17T08:00", 0.0, &u).unwrap(), T + 28800.0);
        assert_eq!(parse_since("2026-12-17 08:00:30", 0.0, &u).unwrap(), T + 28830.0);
        assert_eq!(parse_since("2026-12-17T08:00:00Z", 0.0, &tz("America/New_York")).unwrap(), T + 28800.0);
        assert_eq!(parse_since("2026-12-17T08:00:00+02:00", 0.0, &u).unwrap(), T + 21600.0);
        // A date without offset is local: New York midnight on the 17th is 05:00 UTC.
        assert_eq!(parse_since("2026-12-17", 0.0, &tz("America/New_York")).unwrap(), T + 18000.0);
    }

    #[test]
    fn since_rejects_junk() {
        for s in ["", "soon", "2x", "h", "2026-13-40", "-3h", "1..5h"] {
            assert!(parse_since(s, T, &TimeZone::UTC).is_err(), "{s:?}");
        }
    }

    #[test]
    fn eta_as_python() {
        assert_eq!(eta_seconds("10m"), Some(600.0));
        assert_eq!(eta_seconds("1h45m"), Some(6300.0));
        assert_eq!(eta_seconds("1h 45m"), Some(6300.0));
        assert_eq!(eta_seconds("40s"), Some(40.0));
        assert_eq!(eta_seconds("1.5h"), Some(5400.0));
        assert_eq!(eta_seconds(".5h"), Some(1800.0));
        assert_eq!(eta_seconds("2D"), Some(172_800.0));
        assert_eq!(eta_seconds(" 3m "), Some(180.0));
        for s in ["", "90", "about 10m", "0m", "0.0s", "1.h", "h", "1h x", "10"] {
            assert_eq!(eta_seconds(s), None, "{s:?}");
        }
    }
}
