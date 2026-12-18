//! Who used the machine, per hour (job.py `Usage`): `usage.json`, behind `GET /api/usage` and the CPU and GPU sheets' "spend by project".
//! Buckets are keyed by the unix hour start; each holds, per owner (project or `(outside)`), `cpu` = core-seconds, `gpu` = GPU
//! busy-seconds (utilisation x time) and `gpu_held` = seconds a managed job of that project held the GPU. Hours before the first live
//! sample are estimated once from the job records (`cpu_sec` spread over each job's run; GPU jobs add their wall time to `gpu_held`) and
//! carry `est` = 1. Shadow mode: nothing is added or written; Python's file is read again when it changes.

use super::util::py_round;
use super::Clock;
use crate::core::fallback;
use crate::core::state::{is_shadow, write_atomic, Mode};
use indexmap::IndexMap;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

/// A longer gap between samples (a restart, a stalled sampler) is not counted.
pub const MAX_DT: f64 = 10.0;
/// The file is written at most this often.
pub const SAVE_EVERY: f64 = 60.0;
/// Buckets older than this are dropped when saving.
pub const KEEP_S: f64 = 40.0 * 86400.0;
/// The owner of load that is not a managed job (the page draws it as grey).
pub const OUTSIDE: &str = "(outside)";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Cell {
    #[serde(default)]
    cpu: f64,
    #[serde(default)]
    gpu: f64,
    #[serde(default)]
    gpu_held: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Bucket {
    #[serde(default)]
    by: IndexMap<String, Cell>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Data {
    buckets: IndexMap<String, Bucket>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// A finished job as the estimate for the hours before the first live sample needs it.
pub struct Finished {
    pub started: f64,
    pub ended: f64,
    pub project: Option<String>,
    pub cpu_sec: f64,
    pub gpu: bool,
}

struct Inner {
    d: Data,
    last_t: Option<f64>,
    last_save: f64,
    last_hour: Option<i64>,
    seen: Option<(SystemTime, u64)>,
}

pub struct Spend {
    path: PathBuf,
    clock: Clock,
    zone: TimeZone,
    inner: Mutex<Inner>,
}

fn hour_of(t: f64) -> i64 {
    (t / 3600.0).floor() as i64 * 3600
}

fn stamp(p: &std::path::Path) -> Result<Option<(SystemTime, u64)>, String> {
    match std::fs::metadata(p) {
        Ok(m) => Ok(Some((m.modified().map_err(|e| format!("{}: {e}", p.display()))?, m.len()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot stat {}: {e}", p.display())),
    }
}

impl Spend {
    /// Read `path`. A first run (no file) makes the estimate for earlier hours from `finished()` and marks it done, unless in shadow
    /// mode. A damaged file is logged, counted and replaced by an empty ledger.
    pub fn new(path: PathBuf, clock: Clock, zone: TimeZone, finished: impl FnOnce() -> Result<Vec<Finished>, String>) -> Spend {
        let s = Spend { path, clock, zone, inner: Mutex::new(Inner { d: Data::default(), last_t: None, last_save: 0.0, last_hour: None, seen: None }) };
        let (d, seen) = s.read_file();
        let mut i = s.inner.lock().expect("spend lock");
        (i.d, i.seen) = (d, seen);
        if !is_shadow() && i.d.rest.get("backfilled").is_none_or(|b| !super::util::truthy(b)) {
            let now = (s.clock)();
            i.d.rest.entry("live_since").or_insert_with(|| json!(now));
            match finished() {
                Ok(recs) => backfill(&mut i.d, &recs),
                Err(e) => {
                    fallback::used("usage estimate", e, "no estimate for the hours before the first sample");
                }
            }
            i.d.rest.insert("backfilled".into(), json!(true));
            s.save(&mut i, now);
        }
        drop(i);
        s
    }

    fn read_file(&self) -> (Data, Option<(SystemTime, u64)>) {
        let seen = match stamp(&self.path) {
            Ok(s) => s,
            Err(e) => {
                fallback::used("usage file", e, "an empty usage ledger");
                return (Data::default(), None);
            }
        };
        if seen.is_none() {
            return (Data::default(), None);
        }
        let parsed = std::fs::read_to_string(&self.path).map_err(|e| format!("cannot read {}: {e}", self.path.display())).and_then(|t| serde_json::from_str::<Data>(&t).map_err(|e| format!("{}: {e}", self.path.display())));
        // fallback: a bucket key that is no hour number is named as the damage, not skipped
        let checked = parsed.and_then(|d| match d.buckets.keys().find(|k| k.parse::<i64>().is_err()) {
            Some(k) => Err(format!("{}: bucket key {k:?} is no unix hour", self.path.display())),
            None => Ok(d),
        });
        match checked {
            Ok(d) => (d, seen),
            Err(e) => {
                fallback::used("usage file", e, "an empty usage ledger");
                (Data::default(), seen)
            }
        }
    }

    fn save(&self, i: &mut Inner, now: f64) {
        i.d.buckets.retain(|k, _| k.parse::<f64>().is_ok_and(|h| h >= now - KEEP_S));
        i.last_save = now;
        let body = serde_json::to_vec(&i.d).expect("the usage ledger serialises");
        if let Err(e) = write_atomic(&self.path, &body, Mode::Secret) {
            fallback::used("usage save", e, "the usage kept in memory only");
        }
    }

    /// One sample: `cpu_by` {owner: cores} and `gpu_by` {owner: percent} as the sampler's owner breakdown gives them, and the project of
    /// each running job that holds the GPU.
    pub fn add(&self, cpu_by: &[(String, f64)], gpu_by: &[(String, f64)], gpu_holders: &[Option<String>]) {
        if is_shadow() {
            return;
        }
        let now = (self.clock)();
        let mut i = self.inner.lock().expect("spend lock");
        let last = i.last_t.replace(now);
        let hour = hour_of(now);
        let dt = match last {
            Some(l) => (now - l).min(MAX_DT),
            // fallback: the first sample has no earlier one, so no time passed, as Python
            None => 0.0,
        };
        if dt > 0.0 {
            let bump = |d: &mut Data, o: &str, f: &dyn Fn(&mut Cell)| f(d.buckets.entry(hour.to_string()).or_default().by.entry(o.to_string()).or_default());
            for (o, cores) in cpu_by {
                bump(&mut i.d, o, &|c| c.cpu += cores * dt);
            }
            for (o, util) in gpu_by {
                bump(&mut i.d, o, &|c| c.gpu += util / 100.0 * dt);
            }
            let mut owners: Vec<String> = vec![];
            for p in gpu_holders {
                let o = match p {
                    Some(p) if !p.is_empty() => p.clone(),
                    _ => OUTSIDE.to_string(),
                };
                if !owners.contains(&o) {
                    owners.push(o);
                }
            }
            for o in owners {
                bump(&mut i.d, &o, &|c| c.gpu_held += dt);
            }
        }
        if now - i.last_save >= SAVE_EVERY || i.last_hour.is_some_and(|h| h != hour) {
            self.save(&mut i, now);
        }
        i.last_hour = Some(hour);
    }

    #[cfg(test)]
    fn peek(&self, hour: i64, owner: &str) -> (f64, f64, f64) {
        let i = self.inner.lock().expect("spend lock");
        match i.d.buckets.get(&hour.to_string()).and_then(|b| b.by.get(owner)) {
            Some(c) => (c.cpu, c.gpu, c.gpu_held),
            None => (0.0, 0.0, 0.0),
        }
    }

    /// The `add` of one sample of the server: the owner breakdown is in the sample's last history point, the jobs in its job list.
    pub fn add_sample(&self, sample: &Map<String, Value>) {
        let by = |k: &str| -> Vec<(String, f64)> {
            match sample["history"].as_array().and_then(|h| h.last()).and_then(|p| p.get(k)).and_then(Value::as_object) {
                Some(o) => o.iter().filter_map(|(k, v)| v.as_f64().map(|x| (k.clone(), x))).collect(),
                // fallback: a sample with no history point has no per-project figures, as Python
                None => vec![],
            }
        };
        let holders: Vec<Option<String>> = match sample["jobs"].as_array() {
            Some(jobs) => jobs.iter().filter(|j| j["gpu"] == true && j["state"] == "running").map(|j| j["project"].as_str().map(String::from)).collect(),
            // fallback: a sample with no jobs list has no GPU holders, as Python
            None => vec![],
        };
        self.add(&by("cpu_by"), &by("gpu_by"), &holders);
    }

    /// Per local day (oldest first) and totals, in hours: `by` = {owner: {cpu: core-hours, gpu: GPU hours, gpu_held: hours}}.
    pub fn report(&self, days: usize) -> Value {
        if is_shadow() {
            let known = self.inner.lock().expect("spend lock").seen;
            if !matches!(stamp(&self.path), Ok(s) if s == known) {
                let (d, seen) = self.read_file();
                let mut i = self.inner.lock().expect("spend lock");
                (i.d, i.seen) = (d, seen);
            }
        }
        let now = (self.clock)();
        let date_of = |t: i64| Timestamp::from_second(t).expect("a bucket time is in range").to_zoned(self.zone.clone()).date();
        let today = Timestamp::from_second(now.floor() as i64).expect("now is in range").to_zoned(self.zone.clone()).date();
        let i = self.inner.lock().expect("spend lock");
        let mut per: IndexMap<String, IndexMap<String, [f64; 3]>> = IndexMap::new();
        let mut hours: Vec<i64> = vec![];
        for (k, b) in &i.d.buckets {
            let h: i64 = k.parse().expect("read_file checked the bucket keys");
            hours.push(h);
            let tot = per.entry(date_of(h).to_string()).or_default();
            for (o, c) in &b.by {
                let t = tot.entry(o.clone()).or_insert([0.0; 3]);
                t[0] += c.cpu;
                t[1] += c.gpu;
                t[2] += c.gpu_held;
            }
        }
        hours.sort();
        let live_since = match i.d.rest.get("live_since") {
            Some(v) => v.clone(),
            None => Value::Null,
        };
        drop(i);
        let pack = |tot: &IndexMap<String, [f64; 3]>| -> Value {
            let mut items: Vec<(&String, &[f64; 3])> = tot.iter().collect();
            items.sort_by(|a, b| (-a.1[0]).partial_cmp(&(-b.1[0])).expect("numbers"));
            let mut out = Map::new();
            for (o, [c, g, h]) in items {
                let v = [py_round(c / 3600.0, 2), py_round(g / 3600.0, 2), py_round(h / 3600.0, 2)];
                if v.iter().any(|x| *x != 0.0) {
                    out.insert(o.clone(), json!({"cpu": v[0], "gpu": v[1], "gpu_held": v[2]}));
                }
            }
            Value::Object(out)
        };
        let names: Vec<String> = (0..days).rev().map(|n| today.checked_sub((n as i64).days()).expect("a day in range").to_string()).collect();
        let empty = IndexMap::new();
        let of_day = |d: &String| match per.get(d) {
            Some(m) => m,
            None => &empty,
        };
        let mut week: IndexMap<String, [f64; 3]> = IndexMap::new();
        for day in &names[names.len().saturating_sub(7)..] {
            for (o, v) in of_day(day) {
                let t = week.entry(o.clone()).or_insert([0.0; 3]);
                for k in 0..3 {
                    t[k] += v[k];
                }
            }
        }
        let day_by = |d: &String| pack(of_day(d));
        json!({"now": now, "since": hours.first(), "live_since": live_since,
               "days": names.iter().map(|d| json!({"day": d, "by": day_by(d)})).collect::<Vec<_>>(),
               "today": {"day": names.last().expect("at least one day"), "by": day_by(names.last().expect("at least one day"))},
               "week": {"by": pack(&week)}})
    }
}

fn backfill(d: &mut Data, recs: &[Finished]) {
    let cutoff = hour_of(d.rest.get("live_since").and_then(Value::as_f64).expect("live_since was just set"));
    for r in recs {
        let (a, b) = (r.started, r.ended.max(r.started));
        let proj = match &r.project {
            Some(p) if !p.is_empty() => p.clone(),
            _ => OUTSIDE.to_string(),
        };
        let wall = b - a;
        let mut h = hour_of(a);
        while h < cutoff && h as f64 <= b {
            let (lo, hi) = (a.max(h as f64), b.min(h as f64 + 3600.0));
            let share = if wall > 0.0 { (hi - lo) / wall } else { 1.0 };
            if share > 0.0 || wall == 0.0 {
                let bk = d.buckets.entry(h.to_string()).or_default();
                bk.rest.insert("est".into(), json!(1));
                let c = bk.by.entry(proj.clone()).or_default();
                c.cpu += r.cpu_sec * share;
                if r.gpu {
                    c.gpu_held += hi - lo;
                }
            }
            h += 3600;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{load, same};
    use super::*;
    use std::sync::Arc;

    const NOW: f64 = 1_765_000_000.0;

    /// The zone the reference was made in (`TZ=Pacific/Auckland`, compat/plan/make_reference.py).
    fn auckland() -> TimeZone {
        TimeZone::get("Pacific/Auckland").unwrap()
    }

    fn clock(t: &Arc<Mutex<f64>>) -> Clock {
        let t = Arc::clone(t);
        Arc::new(move || *t.lock().unwrap())
    }

    fn from_reference(name: &str) -> Spend {
        let d = crate::core::testutil::scratch(&format!("plan-spend-{name}"));
        std::fs::write(d.join("usage.json"), load("usage_buckets.json").to_string()).unwrap();
        Spend::new(d.join("usage.json"), Arc::new(|| NOW), auckland(), || Ok(vec![]))
    }

    #[test]
    fn the_report_equals_the_python_reference() {
        let s = from_reference("report");
        same(&s.report(30), &load("usage_report.json"), "30 days");
        same(&s.report(7), &load("usage_report_7.json"), "7 days");
    }

    #[test]
    fn samples_add_up_as_python_adds_them() {
        let d = crate::core::testutil::scratch("plan-spend-add");
        let t = Arc::new(Mutex::new(NOW));
        let s = Spend::new(d.join("usage.json"), clock(&t), auckland(), || Ok(vec![]));
        let cpu = [("alpha".to_string(), 2.5), (OUTSIDE.to_string(), 1.0)];
        let gpu = [(OUTSIDE.to_string(), 40.0)];
        let holders = [Some("alpha".to_string()), Some("alpha".to_string()), None];
        for step in [0.0, 2.0, 30.0, 0.5] {
            *t.lock().unwrap() += step;
            s.add(&cpu, &gpu, &holders);
        }
        let want = load("usage_add.json");
        assert_eq!(*t.lock().unwrap(), want["now"].as_f64().unwrap());
        // the ledger as Python's, which reads it back: the report of the same three days
        let mut got = s.report(3);
        let mut exp = want["report"].clone();
        got["live_since"] = Value::Null;
        exp["live_since"] = Value::Null;
        same(&got, &exp, "report after samples");
        // the file was written (the first sample saves: the last save was long ago) and holds the buckets Python holds
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(d.join("usage.json")).unwrap()).unwrap();
        assert!(saved["buckets"].is_object() && saved["backfilled"] == true);
    }

    #[test]
    fn a_first_run_estimates_the_hours_before_the_first_sample_from_the_job_records() {
        let d = crate::core::testutil::scratch("plan-spend-backfill");
        let t = Arc::new(Mutex::new(NOW));
        let job = |a: f64, b: f64, p: Option<&str>, cpu: f64, gpu: bool| Finished { started: a, ended: b, project: p.map(String::from), cpu_sec: cpu, gpu };
        // a job that ran two hours (7200 s) from 100 s before an hour start with 7200 core-seconds: each hour gets its share by time;
        // by hand: the hours are 100 s, 3600 s and 3500 s long, so 100, 3600 and 3500 core-seconds
        let h0 = (NOW as i64 / 3600 * 3600 - 7 * 3600) as f64;
        let recs = vec![job(h0 - 100.0, h0 + 7100.0, Some("alpha"), 7200.0, true), job(h0, h0, None, 5.0, false)];
        let s = Spend::new(d.join("usage.json"), clock(&t), auckland(), || Ok(recs));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(d.join("usage.json")).unwrap()).unwrap();
        let cell = |hour: f64, o: &str| saved["buckets"][format!("{}", hour as i64)]["by"][o].clone();
        assert!((cell(h0 - 3600.0, "alpha")["cpu"].as_f64().unwrap() - 100.0).abs() < 1e-6);
        assert!((cell(h0, "alpha")["cpu"].as_f64().unwrap() - 3600.0).abs() < 1e-6);
        assert!((cell(h0 + 3600.0, "alpha")["cpu"].as_f64().unwrap() - 3500.0).abs() < 1e-6);
        assert_eq!(cell(h0, "alpha")["gpu_held"], json!(3600.0));
        assert_eq!(saved["buckets"][format!("{}", h0 as i64)]["est"], 1);
        assert_eq!(cell(h0, OUTSIDE)["cpu"], json!(5.0), "a zero-length job lands whole in its hour, under (outside)");
        assert_eq!(saved["backfilled"], true);
        assert_eq!(saved["live_since"].as_f64().unwrap(), NOW);
        drop(s);
        // a second start does not estimate again
        let s2 = Spend::new(d.join("usage.json"), clock(&t), auckland(), || panic!("estimated twice"));
        assert!(s2.report(1)["since"].is_i64());
    }

    #[test]
    fn a_damaged_file_is_reported_and_starts_empty() {
        let d = crate::core::testutil::scratch("plan-spend-damaged");
        std::fs::write(d.join("usage.json"), "not json").unwrap();
        let before = fallback::count();
        let s = Spend::new(d.join("usage.json"), Arc::new(|| NOW), auckland(), || Ok(vec![]));
        assert!(fallback::count() > before);
        assert_eq!(s.report(1)["since"], Value::Null);
    }

    #[test]
    fn a_bucket_key_that_is_no_hour_is_reported_and_starts_empty() {
        let d = crate::core::testutil::scratch("plan-spend-badkey");
        std::fs::write(d.join("usage.json"), r#"{"buckets": {"yesterday": {"by": {}}}}"#).unwrap();
        let before = fallback::count();
        let s = Spend::new(d.join("usage.json"), Arc::new(|| NOW), auckland(), || Ok(vec![]));
        assert!(fallback::count() > before);
        assert_eq!(s.report(1)["since"], Value::Null);
    }

    #[test]
    fn add_sample_reads_the_owner_breakdown_and_the_gpu_jobs_of_a_sample() {
        let d = crate::core::testutil::scratch("plan-spend-sample");
        let t = Arc::new(Mutex::new(NOW));
        let s = Spend::new(d.join("usage.json"), clock(&t), auckland(), || Ok(vec![]));
        let sample = json!({"history": [{"cpu_by": {"old": 9.0}}, {"cpu_by": {"alpha": 2.0}, "gpu_by": {"(outside)": 50.0}}],
                            "jobs": [{"gpu": true, "state": "running", "project": "alpha"}, {"gpu": true, "state": "queued", "project": "beta"}, {"gpu": false, "state": "running", "project": "gamma"}]});
        let m = sample.as_object().unwrap();
        s.add_sample(m);
        *t.lock().unwrap() += 4.0;
        s.add_sample(m);
        // 4 s at 2.0 cores = 8 core-seconds; the GPU at 50 % for 4 s = 2 busy-seconds; alpha held the GPU 4 s; the first sample counts no time
        let hour = hour_of(NOW);
        assert_eq!(s.peek(hour, "alpha"), (8.0, 0.0, 4.0));
        assert_eq!(s.peek(hour, OUTSIDE), (0.0, 2.0, 0.0));
        assert_eq!(s.peek(hour, "beta"), (0.0, 0.0, 0.0), "a queued job holds no GPU");
        assert_eq!(s.peek(hour, "gamma"), (0.0, 0.0, 0.0), "a job without a GPU holds none");
    }
}
