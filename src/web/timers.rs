//! In-server timers (design sections 1 and 4): a table of named jobs with a schedule and a Persistent flag, and
//! `state/timers.json` holding when each last ran. Replaces systemd's `.timer` units.
//!
//! Rules (systemd's): a timer fires when its latest scheduled time is newer than its last run. A Persistent timer also fires late
//! (the server was down at the scheduled time); a timer that is not Persistent fires only within `GRACE_S` of its time. A timer with
//! no entry yet gets one stamped now and does not fire (there is no earlier run to catch up on). A failed action is written to
//! the entry (`failed`, `error`), logged, and tried again after `RETRY_S`.

use crate::core::state::{write_atomic, Mode};
use crate::core::{when, Error, Result};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Seconds between looks at the table.
pub const TICK_S: f64 = 30.0;
/// A timer that is not Persistent fires only this long after its scheduled time.
pub const GRACE_S: f64 = 120.0;
/// A failed action is tried again after this long.
pub const RETRY_S: f64 = 600.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Schedule {
    /// Every day at this local time.
    Daily { hour: i8, minute: i8 },
    /// Every hour at this local minute.
    Hourly { minute: i8 },
    /// Every `minutes` minutes of the hour (`minutes` divides 60): at :00, :05, :10, ... for 5.
    Every { minutes: i8 },
}

impl Schedule {
    /// The latest scheduled time at or before `now`, as unix seconds.
    pub fn prev_fire(self, now: f64, tz: &TimeZone) -> Result<f64> {
        let bad = |e: jiff::Error| Error::Other(format!("timer schedule {self:?} at {now}: {e}"));
        let z = Timestamp::from_second(now.floor() as i64).map_err(bad)?.to_zoned(tz.clone());
        let t = match self {
            Schedule::Daily { hour, minute } => {
                let at = |d: jiff::civil::Date| d.at(hour, minute, 0, 0).to_zoned(tz.clone());
                let today = at(z.date()).map_err(bad)?;
                if today > z {
                    at(z.date().yesterday().map_err(bad)?).map_err(bad)?
                } else {
                    today
                }
            }
            Schedule::Every { minutes } => {
                if minutes <= 0 || 60 % minutes != 0 {
                    return Err(Error::Other(format!("timer schedule {self:?}: the step must divide 60")));
                }
                z.with().minute(z.minute() - z.minute() % minutes).second(0).subsec_nanosecond(0).build().map_err(bad)?
            }
            Schedule::Hourly { minute } => {
                let this = z.with().minute(minute).second(0).subsec_nanosecond(0).build().map_err(bad)?;
                if this > z {
                    this.checked_sub(1.hour()).map_err(bad)?
                } else {
                    this
                }
            }
        };
        Ok(t.timestamp().as_second() as f64)
    }
}

/// Whether the timer fires now. `last` None: no entry yet (the caller stamps it).
pub fn due(s: Schedule, persistent: bool, last: Option<f64>, failed: Option<f64>, now: f64, tz: &TimeZone) -> Result<bool> {
    let Some(last) = last else { return Ok(false) };
    if failed.is_some_and(|f| now - f < RETRY_S) {
        return Ok(false);
    }
    let p = s.prev_fire(now, tz)?;
    Ok(last < p && (persistent || now - p < GRACE_S))
}

pub struct Timer {
    pub name: &'static str,
    pub schedule: Schedule,
    pub persistent: bool,
    /// Does the work; `Ok` is a one-line account for the log.
    pub action: Box<dyn Fn() -> std::result::Result<String, String> + Send + Sync>,
}

pub struct Timers {
    path: PathBuf,
    table: Vec<Timer>,
    tz: TimeZone,
}

impl Timers {
    pub fn new(state_dir: &Path, table: Vec<Timer>) -> Timers {
        Timers { path: state_dir.join("timers.json"), table, tz: when::local_zone() }
    }

    /// The file's entries. A file that does not parse is moved aside (so its stamps are kept for a person to read) and the
    /// timers start from nothing, loudly.
    fn read(&self, now: f64) -> Result<Map<String, Value>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(Error::io("read", &self.path, e)),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => Ok(m),
            other => {
                let aside = self.path.with_file_name(format!("timers.json.bad-{}", now as i64));
                crate::core::state::rename(&self.path, &aside)?; // refused in shadow mode, like every write
                let why = match other {
                    Err(e) => e.to_string(),
                    Ok(_) => "a different JSON value".to_string(),
                };
                eprintln!("job serve: timers.json is not a JSON object ({why}): moved to {}; every timer starts from nothing", aside.display());
                Ok(Map::new())
            }
        }
    }

    fn write(&self, m: &Map<String, Value>) -> Result<()> {
        let text = serde_json::to_string(m).expect("a JSON object always serialises");
        write_atomic(&self.path, text.as_bytes(), Mode::Default)
    }

    /// One look at the table: stamp new timers, run the due ones. Returns the names that ran.
    pub fn tick(&self, now: f64) -> Result<Vec<&'static str>> {
        let mut entries = self.read(now)?;
        let mut ran = vec![];
        let mut changed = false;
        for t in &self.table {
            let e = entries.get(t.name).and_then(Value::as_object);
            let last = e.and_then(|e| e.get("last")).and_then(Value::as_f64);
            let failed = e.and_then(|e| e.get("failed")).and_then(Value::as_f64);
            if e.is_none() {
                entries.insert(t.name.into(), json!({"last": now}));
                changed = true;
                continue;
            }
            if !due(t.schedule, t.persistent, last, failed, now, &self.tz)? {
                continue;
            }
            let entry = match (t.action)() {
                Ok(msg) => {
                    eprintln!("job serve: timer {}: {msg}", t.name);
                    json!({"last": now})
                }
                Err(err) => {
                    eprintln!("job serve: timer {} failed: {err}", t.name);
                    json!({"last": last, "failed": now, "error": err})
                }
            };
            entries.insert(t.name.into(), entry);
            ran.push(t.name);
            changed = true;
        }
        if changed {
            self.write(&entries)?;
        }
        Ok(ran)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // 2026-12-17 12:00:00 UTC, Thursday. Epochs from `date -u -d '... ' +%s`.
    const NOON: f64 = 1_797_508_800.0;

    #[test]
    fn daily_prev_fire_before_and_after_the_time() {
        let s = Schedule::Daily { hour: 3, minute: 30 };
        // noon: today's 03:30 UTC, 8.5 h earlier
        assert_eq!(s.prev_fire(NOON, &TimeZone::UTC).unwrap(), NOON - 8.5 * 3600.0);
        // 01:00 the same day: yesterday's 03:30, 21.5 h earlier
        let one = NOON - 11.0 * 3600.0;
        assert_eq!(s.prev_fire(one, &TimeZone::UTC).unwrap(), one - 21.5 * 3600.0);
        // exactly at 03:30: that moment
        let at = NOON - 8.5 * 3600.0;
        assert_eq!(s.prev_fire(at, &TimeZone::UTC).unwrap(), at);
    }

    #[test]
    fn daily_prev_fire_in_a_zone_with_an_offset() {
        // 03:30 in UTC+5:30 (Asia/Kolkata) is 22:00 UTC the day before
        let tz = TimeZone::get("Asia/Kolkata").unwrap();
        let s = Schedule::Daily { hour: 3, minute: 30 };
        assert_eq!(s.prev_fire(NOON, &tz).unwrap(), NOON - 14.0 * 3600.0); // 22:00 UTC on the 16th
    }

    #[test]
    fn hourly_prev_fire() {
        let s = Schedule::Hourly { minute: 24 };
        assert_eq!(s.prev_fire(NOON, &TimeZone::UTC).unwrap(), NOON - 36.0 * 60.0); // 11:24
        assert_eq!(s.prev_fire(NOON + 25.0 * 60.0, &TimeZone::UTC).unwrap(), NOON + 24.0 * 60.0); // 12:24
    }

    #[test]
    fn every_five_minutes_prev_fire() {
        let s = Schedule::Every { minutes: 5 };
        assert_eq!(s.prev_fire(NOON + 4.0 * 60.0 + 59.0, &TimeZone::UTC).unwrap(), NOON); // 12:04:59 -> 12:00
        assert_eq!(s.prev_fire(NOON + 5.0 * 60.0, &TimeZone::UTC).unwrap(), NOON + 300.0); // 12:05:00 -> itself
        assert_eq!(s.prev_fire(NOON + 59.0 * 60.0, &TimeZone::UTC).unwrap(), NOON + 55.0 * 60.0);
        assert!(Schedule::Every { minutes: 7 }.prev_fire(NOON, &TimeZone::UTC).is_err());
    }

    #[test]
    fn due_rules() {
        let s = Schedule::Daily { hour: 3, minute: 30 };
        let p = NOON - 8.5 * 3600.0; // today's 03:30
        let tz = TimeZone::UTC;
        assert!(!due(s, true, None, None, NOON, &tz).unwrap(), "no entry: stamped, not run");
        assert!(due(s, true, Some(p - 3600.0), None, NOON, &tz).unwrap(), "persistent: late is fine");
        assert!(!due(s, false, Some(p - 3600.0), None, NOON, &tz).unwrap(), "not persistent: 8.5 h late is missed");
        assert!(due(s, false, Some(p - 3600.0), None, p + 60.0, &tz).unwrap(), "not persistent: within the grace");
        assert!(!due(s, true, Some(p + 1.0), None, NOON, &tz).unwrap(), "already ran since the scheduled time");
        assert!(!due(s, true, Some(p - 3600.0), Some(NOON - 60.0), NOON, &tz).unwrap(), "a failure just now waits");
        assert!(due(s, true, Some(p - 3600.0), Some(NOON - RETRY_S - 1.0), NOON, &tz).unwrap(), "a failure long ago is retried");
    }

    fn timers(name: &str, count: &Arc<AtomicUsize>, fail: bool) -> (Timers, PathBuf) {
        let dir = crate::core::testutil::scratch(&format!("timers_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let c = Arc::clone(count);
        let t = Timer {
            name: "t",
            schedule: Schedule::Hourly { minute: 24 },
            persistent: true,
            action: Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
                if fail {
                    Err("disk full".into())
                } else {
                    Ok("ok".into())
                }
            }),
        };
        let mut ts = Timers::new(&dir, vec![t]);
        ts.tz = TimeZone::UTC;
        (ts, dir.join("timers.json"))
    }

    #[test]
    fn a_new_timer_is_stamped_then_runs_once_per_scheduled_time() {
        let n = Arc::new(AtomicUsize::new(0));
        let (ts, file) = timers("once", &n, false);
        assert!(ts.tick(NOON).unwrap().is_empty());
        assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(&file).unwrap()).unwrap(), json!({"t": {"last": NOON}}));
        assert!(ts.tick(NOON + 600.0).unwrap().is_empty()); // 12:10, before 12:24
        assert_eq!(ts.tick(NOON + 25.0 * 60.0).unwrap(), ["t"]); // 12:25
        assert!(ts.tick(NOON + 26.0 * 60.0).unwrap().is_empty()); // not twice for 12:24
        assert_eq!(ts.tick(NOON + 3600.0 + 25.0 * 60.0).unwrap(), ["t"]); // 13:25
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failed_action_is_recorded_and_retried_after_the_wait() {
        let n = Arc::new(AtomicUsize::new(0));
        let (ts, file) = timers("fail", &n, true);
        ts.tick(NOON).unwrap();
        let t = NOON + 25.0 * 60.0;
        assert_eq!(ts.tick(t).unwrap(), ["t"]);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["t"], json!({"last": NOON, "failed": t, "error": "disk full"}));
        assert!(ts.tick(t + 60.0).unwrap().is_empty());
        assert_eq!(ts.tick(t + RETRY_S + 1.0).unwrap(), ["t"]);
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_file_that_does_not_parse_is_moved_aside_not_overwritten() {
        let n = Arc::new(AtomicUsize::new(0));
        let (ts, file) = timers("bad", &n, false);
        std::fs::write(&file, "{ not json").unwrap();
        assert!(ts.tick(NOON).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(file.with_file_name(format!("timers.json.bad-{}", NOON as i64))).unwrap(), "{ not json");
        assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(&file).unwrap()).unwrap(), json!({"t": {"last": NOON}}));
    }
}
