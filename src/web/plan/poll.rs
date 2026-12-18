//! The Claude subscription's 5-hour and weekly use from Claude Code's own `/usage` command (job.py `PlanUsage`). The command is local
//! and costs no tokens. It is run on its own thread, only while a page is open, one call at a time, at most every `PLAN_EVERY_S` (the
//! last attempt is saved, so a restart does not shorten that). `snapshot` never waits for a poll. Shadow mode: no call is made and
//! nothing is written; the readings of Python's live server are read from its files instead.

use super::claude::Claude;
use super::usage_text::{parse_usage, plan_pace, Limit, Reading};
use super::util::{py_round, truthy};
use crate::core::state::{is_shadow, write_atomic, Mode};
use super::Clock;
use crate::core::fallback;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// At least this long between attempts (failures, restarts and timeouts included).
pub const PLAN_EVERY_S: f64 = 600.0;
/// Readings kept in `plan_usage_history.json` (the sheet draws the last 7 days).
pub const PLAN_HIST_S: f64 = 8.0 * 86400.0;
/// And never more rows than this.
pub const PLAN_HIST_MAX: usize = 2000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Data {
    pub t: Option<f64>,
    pub five: Option<Limit>,
    pub week: Option<Limit>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Stop {
    t: f64,
    version: Option<String>,
}

struct Inner {
    data: Data,
    attempt: f64,
    stop: Option<Stop>,
    busy: bool,
    /// Shadow mode: the file as last read (modified time and size).
    seen: Option<(SystemTime, u64)>,
}

/// The week pace kept for a plan reading and a minute: `((reading time, minute), pace)`.
type PaceMemo = Option<((Option<f64>, i64), Value)>;

pub struct PlanUsage {
    claude: Arc<dyn Claude>,
    path: PathBuf,
    clock: Clock,
    inner: Mutex<Inner>,
    pace_memo: Mutex<PaceMemo>,
}

fn limit_json(l: &Option<Limit>) -> Value {
    match l {
        Some(l) => l.to_json(),
        None => Value::Null,
    }
}

/// `[pct, resets]` of a limit, both null when there is none.
fn limit_cells(l: &Option<Limit>) -> (Value, Value) {
    match l {
        Some(l) => (json!(l.pct), json!(l.resets)),
        None => (Value::Null, Value::Null),
    }
}

/// An object's field, JSON null where it has none (Python's `dict.get`).
fn field<'a>(o: &'a Map<String, Value>, k: &str) -> &'a Value {
    match o.get(k) {
        Some(v) => v,
        None => &Value::Null,
    }
}

fn limit_of(v: &Value, what: &str) -> Result<Option<Limit>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Object(o) => {
            let pct = o.get("pct").and_then(Value::as_f64).ok_or_else(|| format!("{what}: no number `pct`"))?;
            let resets = match o.get("resets") {
                None | Some(Value::Null) => None,
                Some(r) => Some(r.as_f64().ok_or_else(|| format!("{what}: `resets` is not a number"))?),
            };
            Ok(Some(Limit { pct, resets }))
        }
        _ => Err(format!("{what}: neither null nor an object")),
    }
}

fn opt_f64(o: &Map<String, Value>, k: &str) -> Result<Option<f64>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_f64().map(Some).ok_or_else(|| format!("`{k}` is not a number")),
    }
}

/// What a saved `plan_usage.json` holds: (data, attempt, stop).
fn parse_file(text: &str) -> Result<(Data, f64, Option<Stop>), String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let o = v.as_object().ok_or("not a JSON object")?;
    let data = Data {
        t: opt_f64(o, "t")?,
        five: limit_of(field(o, "five_hour"), "five_hour")?,
        week: limit_of(field(o, "week"), "week")?,
        error: match o.get("error") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err("`error` is not text".into()),
        },
    };
    // fallback: a file without an attempt time records no attempt, as Python reads it
    let attempt = opt_f64(o, "attempt")?.unwrap_or(0.0);
    let stop = match o.get("stop") {
        // fallback: a stop without a time is read as time 0, as Python keeps the dict unread
        Some(Value::Object(s)) => Some(Stop { t: opt_f64(s, "t")?.unwrap_or(0.0), version: s.get("version").and_then(Value::as_str).map(String::from) }),
        // fallback: a file with no stop record has no stop, as Python
        _ => None,
    };
    Ok((data, attempt, stop))
}

fn stamp(p: &Path) -> Result<Option<(SystemTime, u64)>, String> {
    match std::fs::metadata(p) {
        Ok(m) => Ok(Some((m.modified().map_err(|e| format!("{}: {e}", p.display()))?, m.len()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot stat {}: {e}", p.display())),
    }
}

impl PlanUsage {
    /// Read `path` (a missing file is a first run; a damaged one is named in the reading's `error` and logged).
    pub fn new(claude: Arc<dyn Claude>, path: PathBuf, clock: Clock) -> PlanUsage {
        let p = PlanUsage { claude, path, clock, inner: Mutex::new(Inner { data: Data::default(), attempt: 0.0, stop: None, busy: false, seen: None }), pace_memo: Mutex::new(None) };
        let (data, attempt, stop, seen) = p.read_file();
        {
            let mut i = p.inner.lock().expect("plan usage lock");
            (i.data, i.attempt, i.stop, i.seen) = (data, attempt, stop, seen);
        }
        p.drop_stale_stop();
        p
    }

    fn read_file(&self) -> (Data, f64, Option<Stop>, Option<(SystemTime, u64)>) {
        let name = self.path.file_name().expect("the plan usage file has a name").to_string_lossy().into_owned();
        let damaged = |why: String| {
            let why = why.replace(&self.path.display().to_string(), &name);
            eprintln!("plan usage: {why}");
            (Data { error: Some(why.chars().take(80).collect()), ..Data::default() }, 0.0, None, None)
        };
        let seen = match stamp(&self.path) {
            Ok(s) => s,
            Err(e) => return damaged(e),
        };
        if seen.is_none() {
            return (Data::default(), 0.0, None, None);
        }
        match std::fs::read_to_string(&self.path).map_err(|e| format!("cannot read {}: {e}", self.path.display())).and_then(|t| parse_file(&t).map_err(|e| format!("{}: {e}", self.path.display()))) {
            Ok((d, a, s)) => (d, a, s, seen),
            Err(e) => damaged(e),
        }
    }

    /// A stop holds for one Claude Code version only: an update may behave differently.
    fn drop_stale_stop(&self) {
        if is_shadow() {
            return;
        }
        let stop = self.inner.lock().expect("plan usage lock").stop.clone();
        let Some(stop) = stop else { return };
        match self.claude.version() {
            Ok(v) if Some(&v) != stop.version.as_ref() => {
                let mut i = self.inner.lock().expect("plan usage lock");
                i.stop = None;
                self.save(&i);
            }
            Ok(_) => {}
            Err(e) => eprintln!("plan usage: cannot read the Claude Code version, so the stop stays: {e}"),
        }
    }

    fn save(&self, i: &Inner) {
        let body = json!({"t": i.data.t, "five_hour": limit_json(&i.data.five), "week": limit_json(&i.data.week), "error": i.data.error, "attempt": i.attempt,
                          "stop": i.stop.as_ref().map(|s| json!({"t": s.t, "version": s.version}))});
        if let Err(e) = write_atomic(&self.path, body.to_string().as_bytes(), Mode::Secret) {
            fallback::used("plan usage save", e, "the reading kept in memory only");
        }
    }

    /// The last reading: `{t, five_hour, week, error}`, or None before any reading or error. In shadow mode the file is read again
    /// when it changed (Python's live server writes it).
    pub fn snapshot(&self) -> Option<Value> {
        if is_shadow() {
            let now_seen = stamp(&self.path);
            let known = self.inner.lock().expect("plan usage lock").seen;
            if !matches!(&now_seen, Ok(s) if *s == known) {
                let (d, a, s, seen) = self.read_file();
                let mut i = self.inner.lock().expect("plan usage lock");
                (i.data, i.attempt, i.stop, i.seen) = (d, a, s, seen);
            }
        }
        let i = self.inner.lock().expect("plan usage lock");
        let d = &i.data;
        if d.t.is_none() && d.error.is_none() {
            return None;
        }
        Some(json!({"t": d.t, "five_hour": limit_json(&d.five), "week": limit_json(&d.week), "error": d.error}))
    }

    /// The readings of the last 8 days. A missing file is no readings; an unreadable or damaged one is an error naming the cause.
    pub fn history(&self) -> Result<Vec<Reading>, String> {
        let p = hist_path(&self.path);
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(format!("cannot read {}: {e}", p.display())),
        };
        let rows: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
        let mut out = vec![];
        for (n, r) in rows.iter().enumerate() {
            let Some(a) = r.as_array().filter(|a| a.len() == 5 && a[0].is_number()) else { continue }; // as Python: another shape is not a reading
            let lim = |pct: &Value, resets: &Value| -> Result<Option<Limit>, String> {
                match pct {
                    Value::Null => Ok(None),
                    v => Ok(Some(Limit { pct: v.as_f64().ok_or_else(|| format!("{}: row {n}: a percent that is no number", p.display()))?, resets: resets.as_f64() })),
                }
            };
            out.push(Reading { t: a[0].as_f64().expect("checked above"), five: lim(&a[1], &a[2])?, week: lim(&a[3], &a[4])? });
        }
        Ok(out)
    }

    /// Poll if a page is being viewed and the last attempt is old enough. Returns whether it polled.
    pub fn tick(&self, viewing: bool) -> bool {
        if is_shadow() {
            return false;
        }
        {
            let mut i = self.inner.lock().expect("plan usage lock");
            if i.stop.is_some() || i.busy || !viewing || (self.clock)() - i.attempt < PLAN_EVERY_S {
                return false;
            }
            i.busy = true;
            i.attempt = (self.clock)();
            self.save(&i);
        }
        self.poll();
        self.inner.lock().expect("plan usage lock").busy = false;
        true
    }

    fn fail(&self, why: &str) {
        eprintln!("plan usage: {why}");
        let mut i = self.inner.lock().expect("plan usage lock");
        i.data.error = Some(why.chars().take(80).collect());
        self.save(&i);
    }

    fn poll(&self) {
        let out = match self.claude.usage() {
            Ok(o) => o,
            Err(e) => {
                let head = if e.contains("no answer") { "timed out" } else { "couldn't run" };
                return self.fail(&format!("{head}{}", format!(": {e}").chars().take(60).collect::<String>()));
            }
        };
        let d: Value = match serde_json::from_str(&out) {
            Ok(d) => d,
            Err(e) => return self.fail(&format!("couldn't run{}", format!(": {e}").chars().take(60).collect::<String>())),
        };
        let Some(d) = d.as_object() else { return self.fail("unexpected reply") };
        let get = |k: &str| field(d, k);
        let empty = Map::new();
        let u = match get("usage").as_object() {
            Some(o) => o,
            None => &empty,
        };
        let tokens = ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].iter().any(|k| truthy(field(u, k)));
        if truthy(get("num_turns")) || truthy(get("total_cost_usd")) || truthy(get("modelUsage")) || tokens {
            // /usage was handled as a prompt (it costs tokens): discard the reply and stop until Claude Code changes
            let version = match self.claude.version() {
                Ok(v) => Some(v),
                Err(e) => {
                    eprintln!("plan usage: cannot read the Claude Code version for the stop: {e}");
                    None
                }
            };
            let mut i = self.inner.lock().expect("plan usage lock");
            i.stop = Some(Stop { t: (self.clock)(), version });
            i.data.error = Some("stopped: /usage was sent to the model".into());
            self.save(&i);
            eprintln!("plan usage: reply shows tokens or cost; polling stopped");
            return;
        }
        if truthy(get("is_error")) || !get("result").is_string() {
            return self.fail("Claude reported an error");
        }
        let now = (self.clock)();
        let (five, week) = parse_usage(get("result").as_str().expect("checked above"), now);
        if five.is_none() && week.is_none() {
            return self.fail("couldn't read the usage text");
        }
        let mut i = self.inner.lock().expect("plan usage lock");
        i.data = Data { t: Some(now), five: five.clone(), week: week.clone(), error: None };
        self.save(&i);
        if let Err(e) = self.add_history(now, &five, &week) {
            fallback::used("plan usage history", e, "the reading without a history row");
        }
    }

    fn add_history(&self, now: f64, five: &Option<Limit>, week: &Option<Limit>) -> Result<(), String> {
        let mut rows: Vec<Value> = self.history()?.iter().filter(|r| r.t >= now - PLAN_HIST_S).map(row_json).collect();
        let (f, w) = (limit_cells(five), limit_cells(week));
        rows.push(json!([py_round(now, 1), f.0, f.1, w.0, w.1]));
        let keep = rows.split_off(rows.len().saturating_sub(PLAN_HIST_MAX));
        write_atomic(&hist_path(&self.path), Value::Array(keep).to_string().as_bytes(), Mode::Secret).map_err(|e| e.to_string())
    }

    /// The Week card's pace (`plan_pace`), kept for a plan reading and a minute (the status poll asks every second).
    pub fn week_pace(&self, snapshot: &Value) -> Value {
        let t = snapshot["t"].as_f64();
        let key = (t, ((self.clock)() / 60.0).floor() as i64);
        let mut memo = self.pace_memo.lock().expect("pace lock");
        if let Some((k, v)) = memo.as_ref() {
            if *k == key {
                return v.clone();
            }
        }
        let week = limit_of(&snapshot["week"], "week").expect("a snapshot holds a valid week");
        let v = match self.history() {
            Ok(h) => plan_pace(&h, week.as_ref(), t),
            Err(e) => {
                eprintln!("plan usage: pace: {e}");
                json!({"known": false, "why": format!("the readings cannot be read: {e}"), "at_risk": false})
            }
        };
        *memo = Some((key, v.clone()));
        v
    }
}

fn hist_path(p: &Path) -> PathBuf {
    let stem = p.file_stem().and_then(|s| s.to_str()).expect("the plan usage file has a name");
    p.with_file_name(format!("{stem}_history.json"))
}

pub fn row_json(r: &Reading) -> Value {
    let (f, w) = (limit_cells(&r.five), limit_cells(&r.week));
    json!([r.t, f.0, f.1, w.0, w.1])
}

#[cfg(test)]
mod tests {
    use super::super::claude::Login;
    use super::super::testutil::{load, same};
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A runner that answers from a script; counts its calls.
    struct Fake {
        usage: Mutex<Vec<Result<String, String>>>,
        version: Mutex<Result<String, String>>,
        calls: AtomicU64,
    }

    impl Claude for Fake {
        fn usage(&self) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.usage.lock().unwrap().remove(0)
        }
        fn version(&self) -> Result<String, String> {
            self.version.lock().unwrap().clone()
        }
        fn auth_status(&self) -> Result<String, String> {
            Err("not used".into())
        }
        fn login(&self) -> Result<Login, String> {
            Err("not used".into())
        }
    }

    fn fake(usage: Vec<Result<String, String>>, version: Result<String, String>) -> Arc<Fake> {
        Arc::new(Fake { usage: Mutex::new(usage), version: Mutex::new(version), calls: AtomicU64::new(0) })
    }

    fn dir(name: &str) -> PathBuf {
        crate::core::testutil::scratch(&format!("plan-poll-{name}"))
    }

    fn clock(t: &Arc<Mutex<f64>>) -> Clock {
        let t = Arc::clone(t);
        Arc::new(move || *t.lock().unwrap())
    }

    const NOW: f64 = 1_765_000_000.0;
    const GOOD: &str = r#"{"result": "Current session: 12% used (resets 8pm (UTC))\nCurrent week (all models): 3.5% used (resets Dec 9, 1:20am (UTC))\n", "is_error": false}"#;

    #[test]
    fn a_poll_reads_the_usage_text_saves_it_and_adds_a_history_row() {
        let d = dir("good");
        let t = Arc::new(Mutex::new(NOW));
        let f = fake(vec![Ok(GOOD.into())], Ok("2.0.0".into()));
        let p = PlanUsage::new(f.clone(), d.join("plan_usage.json"), clock(&t));
        assert!(p.snapshot().is_none(), "no reading yet");
        assert!(!p.tick(false), "nobody is viewing");
        assert!(p.tick(true));
        // expected values: Python's parse_usage/parse_reset on this text (compat/plan/reference/parse_usage.json, same text shape), dates by hand:
        // 2025-12-06 00:00 UTC = 1764979200, so 8pm that day = 1765051200 and Dec 9 01:20 UTC = 1764979200 + 3 * 86400 + 4800 = 1765243200
        let snap = p.snapshot().unwrap();
        same(&snap, &json!({"t": NOW, "five_hour": {"pct": 12.0, "resets": 1765051200.0}, "week": {"pct": 3.5, "resets": 1765243200.0}, "error": null}), "snapshot");
        let h = p.history().unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].t, NOW);
        assert_eq!(h[0].week.as_ref().unwrap().pct, 3.5);
        // a second poll inside the attempt gap does nothing; after it, one more row
        *t.lock().unwrap() = NOW + 599.0;
        assert!(!p.tick(true));
        *t.lock().unwrap() = NOW + 601.0;
        f.usage.lock().unwrap().push(Ok(GOOD.into()));
        assert!(p.tick(true));
        assert_eq!(p.history().unwrap().len(), 2);
        // a restart keeps the reading and the attempt time
        let p2 = PlanUsage::new(f.clone(), d.join("plan_usage.json"), clock(&t));
        assert_eq!(p2.snapshot(), p.snapshot());
        assert!(!p2.tick(true), "the saved attempt time still holds");
        assert_eq!(f.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failed_poll_keeps_the_last_reading_and_names_the_cause() {
        let d = dir("fail");
        let t = Arc::new(Mutex::new(NOW));
        let f = fake(vec![Ok(GOOD.into()), Err("no answer in 180 s".into()), Ok("not json".into()), Ok(r#"{"is_error": true, "result": "x"}"#.into()), Ok(r#"{"result": "nothing useful"}"#.into()), Ok("[1]".into())], Ok("2.0.0".into()));
        let p = PlanUsage::new(f.clone(), d.join("plan_usage.json"), clock(&t));
        assert!(p.tick(true));
        for (n, want) in ["timed out: no answer in 180 s", "couldn't run: expected ident at line 1 column 2", "Claude reported an error", "couldn't read the usage text", "unexpected reply"].iter().enumerate() {
            *t.lock().unwrap() = NOW + 1000.0 * (n as f64 + 1.0);
            assert!(p.tick(true));
            let s = p.snapshot().unwrap();
            assert_eq!(s["error"], *want);
            assert_eq!(s["t"], NOW, "the last good reading stays");
            assert_eq!(s["week"]["pct"], 3.5);
        }
    }

    #[test]
    fn a_reply_that_cost_tokens_stops_polling_until_claude_code_changes() {
        let d = dir("stop");
        let t = Arc::new(Mutex::new(NOW));
        let f = fake(vec![Ok(r#"{"result": "x", "num_turns": 1}"#.into())], Ok("2.0.0".into()));
        let p = PlanUsage::new(f.clone(), d.join("plan_usage.json"), clock(&t));
        assert!(p.tick(true));
        assert_eq!(p.snapshot().unwrap()["error"], "stopped: /usage was sent to the model");
        *t.lock().unwrap() = NOW + 5000.0;
        assert!(!p.tick(true), "stopped");
        // the same version after a restart: still stopped; a new version: polling resumes
        assert!(!PlanUsage::new(f.clone(), d.join("plan_usage.json"), clock(&t)).tick(true));
        *f.version.lock().unwrap() = Ok("2.0.1".into());
        f.usage.lock().unwrap().push(Ok(GOOD.into()));
        assert!(PlanUsage::new(f.clone(), d.join("plan_usage.json"), clock(&t)).tick(true));
        assert_eq!(f.calls.load(Ordering::SeqCst), 2);
        // every sign of a prompt counts: tokens in `usage`, a cost, a model usage
        for body in [r#"{"usage": {"output_tokens": 3}, "result": "x"}"#, r#"{"total_cost_usd": 0.01, "result": "x"}"#, r#"{"modelUsage": {"m": {}}, "result": "x"}"#] {
            let d = dir("stop2");
            let f = fake(vec![Ok(body.into())], Ok("v".into()));
            let p = PlanUsage::new(f, d.join("plan_usage.json"), clock(&t));
            assert!(p.tick(true));
            assert!(!p.tick(true), "{body}");
        }
    }

    #[test]
    fn a_damaged_file_is_named_in_the_reading() {
        let d = dir("damaged");
        std::fs::write(d.join("plan_usage.json"), "{ not json").unwrap();
        let t = Arc::new(Mutex::new(NOW));
        let p = PlanUsage::new(fake(vec![], Ok("v".into())), d.join("plan_usage.json"), clock(&t));
        let e = p.snapshot().unwrap()["error"].as_str().unwrap().to_string();
        assert!(e.contains("plan_usage.json"), "{e}");
        std::fs::write(d.join("plan_usage_history.json"), "oops").unwrap();
        assert!(p.history().unwrap_err().contains("plan_usage_history.json"));
        let week = json!({"pct": 5.0, "resets": NOW + 86400.0});
        let pace = p.week_pace(&json!({"t": NOW, "week": week}));
        assert_eq!(pace["known"], false);
        assert!(pace["why"].as_str().unwrap().contains("cannot be read"));
    }

    #[test]
    fn the_pace_is_the_python_pace_and_kept_for_a_minute() {
        let d = dir("pace");
        let t = Arc::new(Mutex::new(NOW));
        let p = PlanUsage::new(fake(vec![], Ok("v".into())), d.join("plan_usage.json"), clock(&t));
        let case = &load("plan_pace.json")[1]; // "rate from history, at risk"
        std::fs::write(d.join("plan_usage_history.json"), case[3].to_string()).unwrap();
        let snap = json!({"t": case[2], "week": case[1]});
        same(&p.week_pace(&snap), &case[4], "pace");
        std::fs::write(d.join("plan_usage_history.json"), "[]").unwrap();
        same(&p.week_pace(&snap), &case[4], "kept for the minute");
        *t.lock().unwrap() = NOW + 61.0;
        assert_eq!(p.week_pace(&snap)["known"], false, "a new minute reads the history again");
    }
}
