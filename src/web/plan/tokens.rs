//! Token use this week (`GET /api/tokens`, the Week card's sheet): the plan's week window and the standing token log's weekly SQLite
//! files (read-only) give weighted spend by session and by process, the three watch numbers, the log's state, and the week's pace.
//! The sums are those of `tools/tokenlog.py` (`read_rows`, `watch`, `group_cost`, `log_status`), which the Python server calls.

use super::usage_text::{plan_pace, plan_windows, Limit, Reading};
use super::util::{py_sum, sum_value};
use super::Clock;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Sessions and processes listed by name; the rest is one "others" line.
pub const TOKENS_TOP: usize = 8;
/// The answer is kept this long.
pub const TOKENS_TTL_S: f64 = 60.0;
/// A log whose last run is older than this is "stale".
pub const STALE_S: f64 = 3.0 * 3600.0;
const BIG_CTX: i64 = 200_000;
const WAKE_KINDS: [&str; 2] = ["message from another session", "message from own background agent"];

/// One row of the log: the columns `tokenlog.py` reads as `ROW_COLS`.
#[derive(Debug, Clone)]
pub struct Row {
    pub sid: Option<String>,
    pub model: Option<String>,
    pub proc_: Option<String>,
    pub proj: Option<String>,
    pub sub: bool,
    pub trig: Option<String>,
    pub turn: Option<String>,
    pub w: f64,
    pub ctx: i64,
}

/// `(state, reason, last run)`: "missing" (no directory, weekly file or state file), "problems" (a non-empty `problems` file), "stale"
/// (last run older than `STALE_S`), else "ok". The last run is the state file's modification time.
pub fn log_status(logdir: &Path, now: f64) -> Result<(&'static str, String, Option<f64>), String> {
    let meta = |p: &Path| -> Result<Option<std::fs::Metadata>, String> {
        match std::fs::metadata(p) {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot stat {}: {e}", p.display())),
        }
    };
    if !meta(logdir)?.is_some_and(|m| m.is_dir()) {
        return Ok(("missing", format!("log directory {} does not exist", logdir.display()), None));
    }
    if week_files(logdir)?.is_empty() {
        return Ok(("missing", "the log has no weekly files yet".into(), None));
    }
    let sp = logdir.join("state.json");
    let Some(sm) = meta(&sp)? else { return Ok(("missing", "the log has no state file, so its last run is unknown".into(), None)) };
    let last = sm.modified().map_err(|e| format!("{}: {e}", sp.display()))?.duration_since(std::time::UNIX_EPOCH).map_err(|e| format!("{}: {e}", sp.display()))?.as_secs_f64();
    let pp = logdir.join("problems");
    if meta(&pp)?.is_some_and(|m| m.len() > 0) {
        let text = std::fs::read_to_string(&pp).map_err(|e| format!("cannot read {}: {e}", pp.display()))?;
        let n = text.matches('\n').count() + usize::from(!text.is_empty() && !text.ends_with('\n'));
        return Ok(("problems", format!("the log's problems file holds {n} line(s): some transcript lines could not be read"), Some(last)));
    }
    if now - last > STALE_S {
        return Ok(("stale", format!("the log last ran {:.1} h ago (limit {} h)", (now - last) / 3600.0, STALE_S as i64 / 3600), Some(last)));
    }
    Ok(("ok", String::new(), Some(last)))
}

/// The weekly files `calls-*.sqlite`, sorted by name.
pub fn week_files(logdir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = vec![];
    for e in std::fs::read_dir(logdir).map_err(|e| format!("cannot list {}: {e}", logdir.display()))? {
        let e = e.map_err(|e| format!("cannot list {}: {e}", logdir.display()))?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("calls-") && name.ends_with(".sqlite") {
            out.push(e.path());
        }
    }
    out.sort();
    Ok(out)
}

/// `(path, cause)` of a weekly file that could not be read.
pub type SkippedFile = (String, String);

/// Rows of the calls with `a <= t < b`, from the weekly files, opened read-only, and the files that could not be read, each as
/// `(path, cause)`: one damaged file never hides the rows of the others. No file at all is an error.
pub fn read_rows(logdir: &Path, a: f64, b: f64) -> Result<(Vec<Row>, Vec<SkippedFile>), String> {
    let files = week_files(logdir)?;
    if files.is_empty() {
        return Err(format!("no log files in {}", logdir.display()));
    }
    let mut rows = vec![];
    let mut skipped = vec![];
    for f in files {
        match read_file(&f, a, b) {
            Ok(r) => rows.extend(r),
            Err(e) => {
                crate::core::fallback::used_once(&f.display().to_string(), "token log file", &e, "the rows of the other files are served and the file is listed in files_skipped");
                skipped.push((f.display().to_string(), e));
            }
        }
    }
    Ok((rows, skipped))
}

fn read_file(f: &Path, a: f64, b: f64) -> Result<Vec<Row>, String> {
    let at = |e: rusqlite::Error| e.to_string();
    let db = Connection::open_with_flags(f, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(at)?;
    let mut q = db.prepare("SELECT sid, model, proc, proj, sub, trig, turn, w, ctx FROM calls WHERE t>=?1 AND t<?2").map_err(at)?;
    let it = q
        .query_map([a, b], |r| {
            Ok(Row { sid: r.get(0)?, model: r.get(1)?, proc_: r.get(2)?, proj: r.get(3)?, sub: r.get::<_, i64>(4)? != 0, trig: r.get(5)?, turn: r.get(6)?, w: r.get(7)?, ctx: r.get(8)? })
        })
        .map_err(at)?;
    it.map(|r| r.map_err(at)).collect()
}

/// The three watch numbers of `tokenlog.py sum`, over rows of the period `[a, b)`.
pub struct Watch {
    pub total: Value,
    pub sub_total: Value,
    pub opus_sub: Value,
    pub big_sub: Value,
    pub big_all: Value,
    totals: [f64; 5],
    pub wakeups: usize,
    pub sessions: usize,
    pub days: f64,
    pub wake_busiest_per_day: f64,
}

fn ratio(x: f64, y: f64) -> f64 {
    if y != 0.0 { x / y } else { 0.0 }
}

pub fn watch(rows: &[Row], a: f64, b: f64) -> Watch {
    let sum_of = |f: &dyn Fn(&Row) -> bool| -> Vec<f64> { rows.iter().filter(|r| f(r)).map(|r| r.w).collect() };
    let all = sum_of(&|_| true);
    let sub = sum_of(&|r| r.sub);
    let opus = sum_of(&|r| r.sub && r.model.as_deref().is_some_and(|m| m.contains("opus")));
    let big_sub = sum_of(&|r| r.sub && r.ctx > BIG_CTX);
    let big_all = sum_of(&|r| r.ctx > BIG_CTX);
    let mut wakes: Vec<(Option<&str>, Option<&str>)> = vec![];
    for r in rows.iter().filter(|r| !r.sub && r.trig.as_deref().is_some_and(|t| WAKE_KINDS.contains(&t))) {
        let k = (r.sid.as_deref(), r.turn.as_deref());
        if !wakes.contains(&k) {
            wakes.push(k);
        }
    }
    let mut sessions: Vec<Option<&str>> = vec![];
    for r in rows.iter().filter(|r| !r.sub) {
        if !sessions.contains(&r.sid.as_deref()) {
            sessions.push(r.sid.as_deref());
        }
    }
    let days = (b - a) / 86400.0;
    let mut per: Vec<(Option<&str>, usize)> = vec![];
    for (s, _) in &wakes {
        match per.iter_mut().find(|(k, _)| k == s) {
            Some(e) => e.1 += 1,
            None => per.push((*s, 1)),
        }
    }
    let top = per.iter().map(|(_, n)| *n).max();
    let t = |v: &Vec<f64>| py_sum(v.iter().copied());
    Watch {
        total: sum_value(&all),
        sub_total: sum_value(&sub),
        opus_sub: sum_value(&opus),
        big_sub: sum_value(&big_sub),
        big_all: sum_value(&big_all),
        totals: [t(&all), t(&sub), t(&opus), t(&big_sub), t(&big_all)],
        wakeups: wakes.len(),
        sessions: sessions.len(),
        days,
        wake_busiest_per_day: match top {
            Some(n) => n as f64 / days,
            // fallback: no busy day means a rate of zero, as Python
            None => 0.0,
        },
    }
}

impl Watch {
    fn opus_of_total(&self) -> f64 {
        ratio(self.totals[2], self.totals[0])
    }
    fn opus_of_sub(&self) -> f64 {
        ratio(self.totals[2], self.totals[1])
    }
    fn big_sub_of_sub(&self) -> f64 {
        ratio(self.totals[3], self.totals[1])
    }
    fn big_of_all(&self) -> f64 {
        ratio(self.totals[4], self.totals[0])
    }
    fn wake_per_session_day(&self) -> f64 {
        ratio(self.wakeups as f64, self.sessions as f64) / self.days
    }
}

/// `(key, summed weight, calls)` by session, process, model, project or task, largest first (equal weights keep the order in which
/// each key first appeared), and for sessions each one's most weighty project title.
pub type Group = (Option<String>, f64, usize);

pub fn group_cost(rows: &[Row], by: &str) -> (Vec<Group>, HashMap<Option<String>, Option<String>>) {
    let key = |r: &Row| -> Option<String> {
        match by {
            "session" => r.sid.clone(),
            "model" => r.model.clone(),
            "process" => r.proc_.clone(),
            "project" => r.proj.clone(),
            other => unreachable!("group_cost by {other}: only the keys the gauge asks for"),
        }
    };
    let mut g: Vec<Group> = vec![];
    let mut at: HashMap<Option<String>, usize> = HashMap::new();
    let mut titles: HashMap<Option<String>, Vec<(Option<String>, f64)>> = HashMap::new();
    let mut title_order: Vec<Option<String>> = vec![];
    for r in rows {
        let k = key(r);
        let i = *at.entry(k.clone()).or_insert_with(|| {
            g.push((k.clone(), 0.0, 0));
            g.len() - 1
        });
        g[i].1 += r.w;
        g[i].2 += 1;
        if by == "session" {
            let t = titles.entry(r.sid.clone()).or_insert_with(|| {
                title_order.push(r.sid.clone());
                vec![]
            });
            match t.iter_mut().find(|(p, _)| *p == r.proj) {
                Some(e) => e.1 += r.w,
                None => t.push((r.proj.clone(), r.w)),
            }
        }
    }
    g.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable: equal weights stay in first-seen order, as Counter.most_common
    let labels = titles
        .into_iter()
        .map(|(sid, t)| {
            let best = t.iter().fold(None::<&(Option<String>, f64)>, |m, x| if m.is_none_or(|m| x.1 > m.1) { Some(x) } else { m });
            (sid, best.expect("a session has a project weight").0.clone())
        })
        .collect();
    (g, labels)
}

fn text_or_null(s: &Option<String>) -> Value {
    match s {
        Some(s) => json!(s),
        None => Value::Null,
    }
}

/// The `/api/tokens` answer (uncached). `plan` = the plan snapshot (`{week: {pct, resets}, t, ...}`) and `hist` = the plan readings.
pub fn tokens_view(logdir: &Path, plan: Option<&Value>, hist: &[Reading], now: f64) -> Result<Value, String> {
    let week_limit: Option<Limit> = match plan.map(|p| &p["week"]) {
        Some(w) if w.is_object() => Some(Limit { pct: w["pct"].as_f64().ok_or("the plan week has no percent")?, resets: w["resets"].as_f64() }),
        // fallback: a plan reading with no week window has no week limit, as Python
        _ => None,
    };
    let plan_t = plan.and_then(|p| p["t"].as_f64());
    let (_, w) = plan_windows(plan.and_then(|p| p["five_hour"]["resets"].as_f64()), week_limit.as_ref().and_then(|l| l.resets), now);
    let mut out = Map::new();
    out.insert("t".into(), json!(now));
    out.insert("week".into(), json!({"start": w.start, "end": now, "exact": w.exact, "resets": week_limit.as_ref().and_then(|l| l.resets)}));
    out.insert("pace".into(), plan_pace(hist, week_limit.as_ref(), plan_t));
    out.insert("last_run".into(), Value::Null);
    let (state, why, last) = log_status(logdir, now)?;
    out.insert("state".into(), json!(state));
    out.insert("why".into(), json!(why));
    out.insert("last_run".into(), json!(last));
    if state == "missing" {
        return Ok(Value::Object(out));
    }
    let (rows, skipped) = read_rows(logdir, w.start, now + 1.0)?;
    let wt = watch(&rows, w.start, now + 1.0);
    let tot = py_sum(rows.iter().map(|r| r.w));
    let ranked = |by: &str| -> Value {
        let (groups, labels) = group_cost(&rows, by);
        let name = |k: &Option<String>| match labels.get(k) {
            Some(title) if by == "session" => text_or_null(title),
            _ => text_or_null(k),
        };
        let items: Vec<(Value, f64, usize)> = groups.iter().map(|(k, v, n)| (name(k), *v, *n)).collect();
        let share = |x: f64| if tot != 0.0 { x / tot } else { 0.0 };
        let mut top: Vec<Value> = items.iter().take(TOKENS_TOP).map(|(n, v, c)| json!({"name": n, "w": v, "share": share(*v), "calls": c})).collect();
        let rest = &items[items.len().min(TOKENS_TOP)..];
        if !rest.is_empty() {
            let r = py_sum(rest.iter().map(|i| i.1));
            top.push(json!({"name": format!("others ({})", rest.len()), "w": r, "share": share(r), "calls": rest.iter().map(|i| i.2).sum::<usize>(), "others": true}));
        }
        Value::Array(top)
    };
    out.insert("total".into(), wt.total.clone());
    out.insert("calls".into(), json!(rows.len()));
    if !skipped.is_empty() {
        out.insert("files_skipped".into(), json!(skipped.iter().map(|(f, e)| json!({"file": f, "error": e})).collect::<Vec<_>>()));
    }
    out.insert("by_session".into(), ranked("session"));
    out.insert("by_process".into(), ranked("process"));
    out.insert(
        "watch".into(),
        json!({"a": {"share": wt.opus_of_total(), "second": wt.opus_of_sub(), "num": wt.opus_sub, "den": wt.total, "second_den": wt.sub_total},
               "b": {"share": wt.big_sub_of_sub(), "second": wt.big_of_all(), "num": wt.big_sub, "den": wt.sub_total, "second_num": wt.big_all, "second_den": wt.total},
               "c": {"per_session_day": wt.wake_per_session_day(), "wakeups": wt.wakeups, "sessions": wt.sessions, "days": wt.days, "busiest_per_day": wt.wake_busiest_per_day}}),
    );
    Ok(Value::Object(out))
}

/// `GET /api/tokens`: `tokens_view` kept for `ttl` seconds. A failure is returned to the route (500 with the reason), never turned
/// into an empty answer.
pub struct TokenPanel {
    logdir: PathBuf,
    ttl: f64,
    clock: Clock,
    cache: Mutex<Option<(f64, Vec<u8>)>>,
}

impl TokenPanel {
    pub fn new(logdir: PathBuf, clock: Clock) -> TokenPanel {
        TokenPanel { logdir, ttl: TOKENS_TTL_S, clock, cache: Mutex::new(None) }
    }

    /// The answer's JSON text; `ctx()` gives the plan snapshot and its readings when a fresh answer is needed.
    pub fn get(&self, ctx: impl FnOnce() -> Result<(Option<Value>, Vec<Reading>), String>) -> Result<Vec<u8>, String> {
        let mut c = self.cache.lock().expect("token panel lock");
        let now = (self.clock)();
        if let Some((t, body)) = c.as_ref() {
            if now - t < self.ttl {
                return Ok(body.clone());
            }
        }
        let (plan, hist) = ctx()?;
        let body = serde_json::to_vec(&tokens_view(&self.logdir, plan.as_ref(), &hist, now)?).expect("a JSON value serialises");
        *c = Some((now, body.clone()));
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{load, reference_dir, same};
    use super::*;
    use std::sync::Arc;

    const NOW: f64 = 1_765_000_000.0;

    /// The reference log directories hold files git does not date: the state file's age is set here (the reference was made with
    /// 600 s, 5 h and no state file).
    fn log_copy(tag: &str, name: &str, state_age: Option<f64>) -> PathBuf {
        let d = crate::core::testutil::scratch(&format!("plan-tokens-{tag}-{name}"));
        for e in std::fs::read_dir(reference_dir().join(name)).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), d.join(e.file_name())).unwrap();
        }
        if let Some(age) = state_age {
            let f = std::fs::OpenOptions::new().write(true).open(d.join("state.json")).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(NOW - age)).unwrap();
        }
        d
    }

    fn hist_of(v: &Value) -> Vec<Reading> {
        let lim = |p: &Value, r: &Value| p.as_f64().map(|pct| Limit { pct, resets: r.as_f64() });
        v.as_array().unwrap().iter().map(|r| Reading { t: r[0].as_f64().unwrap(), five: lim(&r[1], &r[2]), week: lim(&r[3], &r[4]) }).collect()
    }

    #[test]
    fn every_view_equals_the_python_reference() {
        let want = load("tokens_view.json");
        for (name, age) in [("tokenlog_ok", Some(600.0)), ("tokenlog_stale", Some(5.0 * 3600.0)), ("tokenlog_problems", Some(600.0)), ("tokenlog_nostate", None), ("tokenlog_empty_week", Some(600.0))] {
            let d = log_copy("views", name, age);
            let c = &want[name];
            let plan = if c["plan"].is_null() { None } else { Some(&c["plan"]) };
            let got = tokens_view(&d, plan, &hist_of(&c["hist"]), NOW).unwrap();
            let mut exp = c["view"].clone();
            // the reference's own paths and file dates differ from this scratch copy: compared by what they say
            for k in ["why", "last_run"] {
                let (g, e) = (got[k].clone(), exp[k].clone());
                if k == "why" {
                    assert_eq!(g.as_str().unwrap().split(" in /").next(), e.as_str().unwrap().split(" in /").next(), "{name}");
                }
                exp[k] = g;
            }
            same(&got, &exp, name);
        }
        // no weekly file: the reference's own text names the Python path; the state is "missing" with the log directory's name
        let d = crate::core::testutil::scratch("plan-tokens-none");
        let got = tokens_view(&d, None, &[], NOW).unwrap();
        assert_eq!(got["state"], "missing");
        assert_eq!(got["why"], "the log has no weekly files yet");
        let got = tokens_view(&d.join("absent"), None, &[], NOW).unwrap();
        assert_eq!(got["why"], format!("log directory {} does not exist", d.join("absent").display()));
    }

    #[test]
    fn the_view_without_a_plan_equals_the_python_reference() {
        let d = log_copy("noplan", "tokenlog_ok", Some(600.0));
        let mut got = tokens_view(&d, None, &[], NOW).unwrap();
        let mut want = load("tokens_view_as_called.json")["tokenlog_ok_noplan"].clone();
        want["last_run"] = got["last_run"].clone();
        got["why"] = want["why"].clone();
        same(&got, &want, "no plan");
    }

    #[test]
    fn one_damaged_weekly_file_is_listed_and_the_others_are_served() {
        let d = log_copy("damaged", "tokenlog_ok", Some(600.0));
        let good = tokens_view(&d, None, &[], NOW).unwrap();
        assert!(good.get("files_skipped").is_none());
        let bad = d.join("calls-2026-W51.sqlite");
        std::fs::write(&bad, "not a database at all, just text, longer than a sqlite header").unwrap();
        let got = tokens_view(&d, None, &[], NOW).unwrap();
        assert_eq!(got["calls"], good["calls"], "the good files still count");
        let sk = got["files_skipped"].as_array().expect("the damaged file is listed");
        assert_eq!(sk.len(), 1);
        assert_eq!(sk[0]["file"], bad.display().to_string());
        assert!(sk[0]["error"].as_str().unwrap().contains("not a database"), "{}", sk[0]);
    }

    #[test]
    fn a_log_with_no_files_is_an_error_in_the_read() {
        let d = crate::core::testutil::scratch("plan-tokens-nofiles");
        let e = read_rows(&d, 0.0, 1.0).unwrap_err();
        assert!(e.starts_with("no log files in "), "{e}");
    }

    #[test]
    fn the_panel_keeps_its_answer_for_a_minute_and_passes_errors_on() {
        let d = log_copy("panel", "tokenlog_ok", Some(600.0));
        let t = Arc::new(Mutex::new(NOW));
        let t2 = Arc::clone(&t);
        let p = TokenPanel::new(d.clone(), Arc::new(move || *t2.lock().unwrap()));
        let first = p.get(|| Ok((None, vec![]))).unwrap();
        *t.lock().unwrap() = NOW + 59.0;
        assert_eq!(p.get(|| Err("must not be asked".into())).unwrap(), first);
        *t.lock().unwrap() = NOW + 61.0;
        assert_eq!(p.get(|| Err("the plan history is damaged".into())).unwrap_err(), "the plan history is damaged");
        std::fs::remove_file(d.join("state.json")).unwrap();
        let v: Value = serde_json::from_slice(&p.get(|| Ok((None, vec![]))).unwrap()).unwrap();
        assert_eq!(v["state"], "missing");
    }
}
