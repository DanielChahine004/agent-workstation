//! Reading the plan's limits: the `/usage` text of Claude Code (job.py `parse_reset`, `parse_usage`), the plan windows
//! (`plan_windows`) and the week's pace (`plan_pace`). Pure functions of their inputs.

use super::util::{py_round, py_splitlines};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

fn reset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)resets?\s+(?:([A-Za-z]{3})[A-Za-z]*\.?\s+([0-9]{1,2})\s*,?\s*)?([0-9]{1,2})(?::([0-9]{2}))?\s*([ap])\.?m\.?\s*(?:\(([^)]+)\))?").expect("the reset pattern is valid")
    })
}

fn usage_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(Current session|Current week \(all models\))\s*:\s*(<\s*1|[0-9]+(?:\.[0-9]+)?)\s*%\s*used\b(.*)$").expect("the usage pattern is valid"))
}

fn epoch(z: &jiff::Zoned) -> f64 {
    super::util::epoch_of(z.timestamp())
}

/// Epoch of a reset time like "Dec 2, 1:20am (America/Chicago)" or "8pm (America/Chicago)", or None. With no date it is the next
/// such time after `now`; with a date, the year is this one (next one if that is over half a year back). None for every text
/// Python's version cannot read (no zone, an unknown zone, hour 0 or over 12, a month name that is no month, an impossible day).
pub fn parse_reset(txt: &str, now: f64) -> Option<f64> {
    // fallback: a text that names no readable reset time has none, as Python's parse_reset answers None
    reset_time(txt, now).ok()
}

/// Where Python's `zoneinfo` looks for zone files (`zoneinfo.TZPATH` of the production /usr/bin/python3).
const TZPATH: [&str; 4] = ["/usr/share/zoneinfo", "/usr/lib/zoneinfo", "/usr/share/lib/zoneinfo", "/etc/zoneinfo"];

/// The zone named in a /usage line, found as `zoneinfo.ZoneInfo(name)` finds it: by the exact (case-sensitive) name among the zone
/// files of the system database, not jiff's bundled one, which also reads `utc` and `america/chicago` and legacy names the system
/// database leaves out. A name Python's interpreter rejects has no reset time here either.
fn zone_of(name: &str) -> Result<TimeZone, String> {
    if name.is_empty() || name.starts_with('/') || name.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
        return Err(format!("time zone {name:?}: not a zone key"));
    }
    if !TZPATH.iter().any(|d| std::path::Path::new(d).join(name).is_file()) {
        return Err(format!("time zone {name:?}: not in the system time zone database ({})", TZPATH.join(", ")));
    }
    TimeZone::get(name).map_err(|e| format!("time zone {name:?}: {e}"))
}

/// The reset time of `txt`, or why it has none.
fn reset_time(txt: &str, now: f64) -> Result<f64, String> {
    let m = reset_re().captures(txt).ok_or("no reset in the text")?;
    let tz = m.get(6).ok_or("no time zone")?.as_str().trim();
    let zone = zone_of(tz)?;
    let hh: i8 = m[3].parse().map_err(|e| format!("hour: {e}"))?;
    let mm: i8 = match m.get(4) {
        Some(x) => x.as_str().parse().map_err(|e| format!("minute: {e}"))?,
        // fallback: a reset time with no minutes is on the hour, as Python
        None => 0,
    };
    if !(1..=12).contains(&hh) || mm >= 60 {
        return Err(format!("{hh}:{mm} is no time"));
    }
    let hh = hh % 12 + if m[5].eq_ignore_ascii_case("p") { 12 } else { 0 };
    let local = Timestamp::from_second(now.floor() as i64).map_err(|e| e.to_string())?.to_zoned(zone.clone());
    let at = |d: Date| -> Result<jiff::Zoned, String> { d.at(hh, mm, 0, 0).to_zoned(zone.clone()).map_err(|e| e.to_string()) };
    if let Some(mon) = m.get(1) {
        let month = MONTHS.iter().position(|x| *x == mon.as_str().to_lowercase()).ok_or("no such month")? as i8 + 1;
        let day: i8 = m[2].parse().map_err(|e| format!("day: {e}"))?;
        let on = |y: i16| -> Result<jiff::Zoned, String> { at(Date::new(y, month, day).map_err(|e| e.to_string())?) };
        let t = on(local.year())?;
        if epoch(&t) < now - 183.0 * 86400.0 {
            return Ok(epoch(&on(local.year() + 1)?));
        }
        return Ok(epoch(&t));
    }
    let t = at(local.date())?;
    if epoch(&t) <= now {
        return Ok(epoch(&at(local.date().checked_add(1.day()).map_err(|e| e.to_string())?)?));
    }
    Ok(epoch(&t))
}

/// One limit of the plan: percent used and when it resets.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub pct: f64,
    pub resets: Option<f64>,
}

impl Limit {
    pub fn to_json(&self) -> Value {
        json!({"pct": self.pct, "resets": self.resets})
    }
}

/// The two limits from the `/usage` text. A line that cannot be read gives None for that window (never a guessed 0); anything after
/// the limits (the "What's contributing" part) is not looked at because only the first line of each kind counts.
pub fn parse_usage(text: &str, now: f64) -> (Option<Limit>, Option<Limit>) {
    let (mut five, mut week) = (None, None);
    for line in py_splitlines(text) {
        let Some(m) = usage_line_re().captures(line) else { continue };
        let slot = if m[1].eq_ignore_ascii_case("current session") { &mut five } else { &mut week };
        if slot.is_some() {
            continue;
        }
        let raw: String = m[2].chars().filter(|c| !c.is_whitespace()).collect();
        let pct: f64 = if raw.starts_with('<') { 0.5 } else { raw.parse().expect("the pattern allows digits and one dot") };
        if pct > 100.0 {
            continue;
        }
        *slot = Some(Limit { pct, resets: parse_reset(&m[3], now) });
    }
    (five, week)
}

/// A plan window: from its start to now; `exact` when the reset time says where it began.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub start: f64,
    pub end: f64,
    pub exact: bool,
}

/// The current plan windows from the reset times `/usage` gave (a window starts its length before its reset); with no reset time:
/// the last 5 hours or 7 days, not exact. A reset that has passed is moved on by whole windows (not exact: the 5-hour window really
/// restarts with the next message). `five`, `week`: the reset times as read.
pub fn plan_windows(five: Option<f64>, week: Option<f64>, now: f64) -> (Window, Window) {
    let one = |resets: Option<f64>, span: f64| match resets {
        Some(r) if r - span <= now + 60.0 => {
            let (exact, mut r) = (r > now, r);
            while r <= now {
                r += span;
            }
            Window { start: r - span, end: now, exact }
        }
        _ => Window { start: now - span, end: now, exact: false },
    };
    (one(five, 5.0 * 3600.0), one(week, 7.0 * 86400.0))
}

/// One reading of the plan: `[t, 5-hour pct, its reset, week pct, its reset]` as `plan_usage_history.json` holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub t: f64,
    pub five: Option<Limit>,
    pub week: Option<Limit>,
}

const PACE_BASIS_S: f64 = 24.0 * 3600.0;
const PACE_MIN_S: f64 = 6.0 * 3600.0;

/// Where the plan week ends up at the rate of the last 24 hours (job.py `plan_pace`). `week` is as read at `read_t`; `hist` holds the
/// earlier readings. `known` is false, with the reason, when there is no week reading, the week is at 100 %, or the readings cover
/// under six hours; no number is then guessed.
pub fn plan_pace(hist: &[Reading], week: Option<&Limit>, read_t: Option<f64>) -> Value {
    let unk = |why: &str| json!({"known": false, "why": why, "at_risk": false});
    let (Some(w), Some(read_t)) = (week, read_t) else { return unk("no reading of the week") };
    let Some(resets) = w.resets.filter(|r| *r != 0.0) else { return unk("no reading of the week") };
    let pct = w.pct;
    if resets <= read_t {
        return unk("the reading is from before the reset");
    }
    if pct >= 100.0 {
        return unk("the week's limit is reached");
    }
    let start = resets - 7.0 * 86400.0;
    let (mut t1, mut p1) = (start, 0.0);
    if read_t - start > PACE_BASIS_S {
        let cand = hist.iter().find(|r| {
            r.t >= read_t - PACE_BASIS_S && r.t < read_t && r.week.as_ref().is_some_and(|k| k.resets.is_some_and(|x| x != 0.0 && (x - resets).abs() < 3600.0))
        });
        let Some(c) = cand else { return unk("no reading of the week in the last 24 hours before this one") };
        (t1, p1) = (c.t, c.week.as_ref().expect("checked in the filter").pct);
    }
    let span = read_t - t1;
    if span < PACE_MIN_S {
        return unk(&format!("only {:.1} h of readings to take the rate from (needs {} h)", span / 3600.0, PACE_MIN_S as i64 / 3600));
    }
    let rate = ((pct - p1) / span).max(0.0); // percent points per second; a lower reading than before is no negative rate
    let mut out = json!({"known": true, "why": "", "at_risk": false, "rate_per_h": py_round(rate * 3600.0, 3), "basis_h": py_round(span / 3600.0, 1),
                         "at_reset": pct + rate * (resets - read_t)});
    if rate > 0.0 {
        let full = read_t + (100.0 - pct) / rate;
        if full < resets {
            out["at_risk"] = json!(true);
            out["full"] = json!(full);
            out["early_s"] = json!(resets - full);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{load, same};
    use super::*;

    fn num(v: &Value) -> Option<f64> {
        v.as_f64()
    }

    #[test]
    fn reset_times_equal_the_python_reference() {
        for row in load("parse_reset.json").as_array().unwrap() {
            let (txt, now, want) = (row[0].as_str().unwrap(), num(&row[1]).unwrap(), num(&row[2]));
            // the reference was taken on a PC whose tz database lacks the legacy `US/...` links (Python: None); where the
            // zone file exists, the time resolves, so such a row only holds where the zone is missing too
            let zone = txt.rsplit_once('(').map(|(_, z)| z.trim_end_matches(')'));
            if want.is_none() && zone.is_some_and(|z| std::path::Path::new("/usr/share/zoneinfo").join(z).exists()) {
                eprintln!("skipped {txt:?}: its zone exists here, the reference PC lacked it");
                continue;
            }
            assert_eq!(parse_reset(txt, now), want, "{txt:?}");
        }
    }

    #[test]
    fn usage_text_equals_the_python_reference() {
        for row in load("parse_usage.json").as_array().unwrap() {
            let (txt, now) = (row[0].as_str().unwrap(), num(&row[1]).unwrap());
            let (five, week) = parse_usage(txt, now);
            let got = json!({"five_hour": five.map(|l| l.to_json()), "week": week.map(|l| l.to_json())});
            same(&got, &row[2], &format!("{txt:?}"));
        }
    }

    #[test]
    fn windows_equal_the_python_reference() {
        for row in load("plan_windows.json").as_array().unwrap() {
            let (plan, now) = (&row[0], num(&row[1]).unwrap());
            let reset = |k: &str| plan.get(k).and_then(|w| w.get("resets")).and_then(Value::as_f64);
            let (five, week) = plan_windows(reset("five_hour"), reset("week"), now);
            let w = |w: Window| json!([w.start, w.end, w.exact]);
            same(&json!({"five_hour": w(five), "week": w(week)}), &row[2], &format!("{plan}"));
        }
    }

    fn hist_of(v: &Value) -> Vec<Reading> {
        let lim = |p: &Value, r: &Value| p.as_f64().map(|pct| Limit { pct, resets: r.as_f64() });
        v.as_array().unwrap().iter().map(|r| Reading { t: r[0].as_f64().unwrap(), five: lim(&r[1], &r[2]), week: lim(&r[3], &r[4]) }).collect()
    }

    #[test]
    fn pace_equals_the_python_reference() {
        for row in load("plan_pace.json").as_array().unwrap() {
            let name = row[0].as_str().unwrap();
            let week = row[1].as_object().map(|w| Limit { pct: w["pct"].as_f64().unwrap(), resets: w["resets"].as_f64() });
            let got = plan_pace(&hist_of(&row[3]), week.as_ref(), row[2].as_f64());
            same(&got, &row[4], name);
        }
    }
}
