//! Spec checklists: `~/Code/*/.workstation/spec.toml` (job.py `Projects`). One worker thread runs one check at a time; results live in
//! `state/projects/<name>.json`. Nothing is ever written into a project's repository.

use super::track::{dumps_indent1, persist};
use super::util::{fmt_g, glob_paths, py_dumps, run_limited, sha1_n};
use crate::core::state::Mode;
use crate::core::{fallback, Error};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const TIMEOUT_S: u64 = 300;
const SCAN_S: f64 = 60.0;
const NOTE_CHARS: usize = 400;
const OPS: [&str; 5] = ["<=", "<", ">=", ">", "=="];
const REDUCES: [&str; 4] = ["max", "min", "absmax", "mean"];

#[derive(Clone, Debug, PartialEq)]
enum Check {
    Command,
    Metric,
    Manual,
}

#[derive(Clone, Debug)]
struct Item {
    id: String,
    title: String,
    why: String,
    check: Check,
    slow: bool,
    inferred: bool,
    target: String,
    triggers: Vec<String>,
    question: String,
    run: Option<String>,
    file: Option<String>,
    key: Vec<Value>,
    op: Option<String>,
    /// A TOML number as JSON (a whole number stays whole, as Python's int).
    target_num: Option<Value>,
    reduce: Option<String>,
    hash: String,
}

#[derive(Clone, Debug, PartialEq)]
struct Res {
    h: String,
    status: String,
    value: Option<String>,
    note: String,
    t: f64,
}

impl Res {
    fn to_json(&self) -> Value {
        json!({"h": self.h, "status": self.status, "value": self.value, "note": self.note, "t": self.t})
    }
    fn from_json(v: &Value) -> Option<Res> {
        Some(Res { h: v.get("h")?.as_str()?.into(), status: v.get("status")?.as_str()?.into(), value: v.get("value").and_then(Value::as_str).map(String::from), note: v.get("note").and_then(Value::as_str).unwrap_or("").into(), t: v.get("t")?.as_f64()? }) // fallback: a stored result with no note has an empty one, as Python
    }
}

#[derive(Clone, Debug)]
struct Proj {
    name: String,
    title: String,
    root: String,
    root_name: String,
    spec_mtime: f64,
    items: Vec<Item>,
    results: BTreeMap<String, Res>,
    base: Option<Value>,
    /// `[[item]]` tables that were rejected: `(its id or its place in the file, why)`. Served as items of their own, with the error.
    rejected: Vec<(String, String)>,
}

struct Inner {
    proj: BTreeMap<String, Proj>,
    /// Spec files (or project folders) that could not be read at the last scan: `(path, cause)`. Served as a checklist with an error.
    bad: BTreeMap<String, String>,
    queue: VecDeque<(String, String)>,
    running: Option<(String, String)>,
    last_scan: f64,
}

pub struct Specs {
    roots: Vec<PathBuf>,
    dir: PathBuf,
    jobs_dir: PathBuf,
    inner: Mutex<Inner>,
    wake: (Mutex<bool>, Condvar),
}

fn num_value(v: &toml::Value) -> Option<Value> {
    match v {
        toml::Value::Integer(i) => Some(json!(i)),
        toml::Value::Float(f) if f.is_finite() => Some(json!(f)),
        // fallback: a TOML value that is no number gives no metric value, as Python
        _ => None,
    }
}

fn to_json(v: &toml::Value) -> Value {
    match v {
        toml::Value::String(s) => json!(s),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => json!(b),
        toml::Value::Datetime(d) => json!(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.iter().map(to_json).collect()),
        toml::Value::Table(t) => Value::Object(t.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
    }
}

/// `str(raw.get(k) or "")`.
fn text_of(raw: &toml::Table, k: &str) -> String {
    match raw.get(k) {
        None => String::new(),
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Boolean(false)) => String::new(),
        Some(toml::Value::Integer(0)) => String::new(),
        Some(other) => other.to_string(),
    }
}

/// A validated, normalised item from one `[[item]]` table, or why it is rejected (Python dropped it without a word; here it is served
/// as an item of its own with this reason).
fn pj_item(raw: &toml::Value) -> Result<Item, String> {
    let raw = raw.as_table().ok_or("is not a table")?;
    let id = raw.get("id").and_then(toml::Value::as_str).filter(|s| !s.is_empty()).ok_or("has no id (a non-empty text)")?.to_string();
    let check = match raw.get("check").and_then(toml::Value::as_str) {
        Some("command") => Check::Command,
        Some("metric") => Check::Metric,
        Some("manual") => Check::Manual,
        _ => return Err("check must be \"command\", \"metric\" or \"manual\"".into()),
    };
    // fallback: an item with no title is shown by its id, as Python
    let title = Some(text_of(raw, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| id.clone());
    let mut it = Item {
        id,
        title,
        why: text_of(raw, "why"),
        check: check.clone(),
        slow: raw.get("slow") == Some(&toml::Value::Boolean(true)),
        inferred: raw.get("inferred") == Some(&toml::Value::Boolean(true)),
        target: raw.get("target").and_then(toml::Value::as_str).unwrap_or("").to_string(), // fallback: a target that is not text shows as empty, as Python
        triggers: raw.get("triggers").and_then(toml::Value::as_array).map(|a| a.iter().filter_map(|t| t.as_str().map(String::from)).collect()).unwrap_or_default(), // fallback: no triggers listed means none, as Python
        question: text_of(raw, "question"),
        run: None,
        file: None,
        key: vec![],
        op: None,
        target_num: None,
        reduce: None,
        hash: String::new(),
    };
    match check {
        Check::Command => it.run = Some(raw.get("run").and_then(toml::Value::as_str).filter(|r| !r.trim().is_empty()).ok_or("a command check needs `run` (a non-empty text)")?.to_string()),
        Check::Metric => {
            let op = raw.get("op").and_then(toml::Value::as_str).filter(|o| OPS.contains(o)).ok_or("a metric check needs `op`: one of <=, <, >=, >, ==")?;
            let reduce = match raw.get("reduce") {
                None => None,
                Some(r) => Some(r.as_str().filter(|r| REDUCES.contains(r)).ok_or("`reduce` must be max, min, absmax or mean")?.to_string()),
            };
            it.file = Some(raw.get("file").and_then(toml::Value::as_str).ok_or("a metric check needs `file` (a text)")?.to_string());
            it.key = raw.get("key").and_then(toml::Value::as_array).ok_or("a metric check needs `key` (a list)")?.iter().map(to_json).collect();
            it.op = Some(op.to_string());
            it.target_num = Some(raw.get("target").and_then(num_value).ok_or("a metric check needs `target` (a number)")?);
            it.reduce = reduce;
        }
        Check::Manual => {}
    }
    let hv = json!({
        "check": match it.check { Check::Command => "command", Check::Metric => "metric", Check::Manual => "manual" },
        "run": it.run, "file": it.file, "key": if it.check == Check::Metric { Value::Array(it.key.clone()) } else { Value::Null },
        "op": it.op, "target_num": it.target_num, "reduce": it.reduce,
    });
    it.hash = sha1_n(&py_dumps(&hv, true), 10);
    Ok(it)
}

fn op_words(op: &str) -> &'static str {
    match op {
        "<=" => "at most",
        "<" => "below",
        ">=" => "at least",
        ">" => "above",
        "==" => "exactly",
        other => unreachable!("op {other} was checked when the item was read"),
    }
}

/// The target in plain words, with no commands, paths or keys.
fn plain_target(it: &Item) -> String {
    match it.check {
        Check::Metric => format!("{} {}", op_words(it.op.as_deref().expect("a metric has an op")), fmt_g(it.target_num.as_ref().and_then(Value::as_f64).expect("a metric has a number"), 6)),
        Check::Manual => "Your decision".into(),
        Check::Command => {
            let t = &it.target;
            if t.is_empty() || rx!(r"^exit 0\b").is_match(t) {
                "Check passes".into()
            } else if rx!(r"\bexists?\b").is_match(t) && rx!(r"\S+/\S+|\.\w{2,5}\b").is_match(t) {
                "Result file exists".into()
            } else {
                t.clone()
            }
        }
    }
}

/// Follow `key` (a list of dict keys / list indexes; "*" fans out over a list or dict) and return every number reached.
fn walk_key(data: &Value, key: &[Value]) -> Vec<f64> {
    let mut cur: Vec<&Value> = vec![data];
    for k in key {
        let mut nxt: Vec<&Value> = vec![];
        for d in &cur {
            match (k, d) {
                (Value::String(s), Value::Object(m)) if s == "*" => nxt.extend(m.values()),
                (Value::String(s), Value::Array(a)) if s == "*" => nxt.extend(a.iter()),
                (Value::String(s), Value::Object(m)) => nxt.extend(m.get(s)),
                (Value::Number(n), Value::Array(a)) if n.is_i64() => {
                    let i = n.as_i64().expect("is_i64");
                    let len = a.len() as i64;
                    if -len <= i && i < len {
                        nxt.push(&a[(if i < 0 { i + len } else { i }) as usize]);
                    }
                }
                _ => {}
            }
        }
        cur = nxt;
    }
    cur.iter().filter_map(|v| v.as_f64()).filter(|x| x.is_finite()).collect()
}

/// `(status, value text, note)` for a metric item: met | failing | no_data | error.
fn metric_eval(it: &Item, root: &Path) -> Result<(String, Option<String>, String), Error> {
    let pat = it.file.as_deref().expect("a metric has a file");
    let mut files: Vec<(f64, PathBuf)> = vec![];
    for f in glob_paths(root, pat)? {
        match std::fs::metadata(&f) {
            Ok(m) if m.is_file() => {
                use std::os::unix::fs::MetadataExt;
                files.push((m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9, f));
            }
            Ok(_) => {}
            // a match that vanished between the listing and the stat is not a file any more, as Python's isfile
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("stat", &f, e)),
        }
    }
    let Some((_, f)) = files.iter().max_by(|a, b| a.0.total_cmp(&b.0)) else { return Ok(("no_data".into(), None, "No result file yet".into())) };
    let text = match std::fs::read_to_string(f) {
        Ok(t) => t,
        // an unreadable result file is a status the page shows ("Result file unreadable"), not a crash
        // fallback: an unreadable result file is a no_data status that the page shows, not a crash
        Err(e) if matches!(e.kind(), std::io::ErrorKind::InvalidData | std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) => return Ok(("no_data".into(), None, "Result file unreadable".into())),
        Err(e) => return Err(Error::io("read", f, e)),
    };
    let data: Value = match serde_json::from_str(&crate::core::pyjson::encode_nonfinite(&text)) {
        Ok(d) => d,
        // fallback: a result file that is not JSON is a status the page shows, as Python
        Err(_) => return Ok(("no_data".into(), None, "Result file unreadable".into())),
    };
    let vals = walk_key(&data, &it.key);
    if vals.is_empty() {
        return Ok(("no_data".into(), None, "No such value in the latest result".into()));
    }
    let v = match it.reduce.as_deref() {
        Some("max") => vals.iter().cloned().fold(f64::MIN, f64::max),
        Some("min") => vals.iter().cloned().fold(f64::MAX, f64::min),
        Some("absmax") => vals.iter().map(|x| x.abs()).fold(f64::MIN, f64::max),
        Some("mean") => vals.iter().sum::<f64>() / vals.len() as f64,
        Some(other) => unreachable!("reduce {other} was checked when the item was read"),
        None if vals.len() == 1 => vals[0],
        None => return Ok(("error".into(), None, "Several values and no way to combine them".into())),
    };
    let target = it.target_num.as_ref().and_then(Value::as_f64).expect("a metric has a number");
    let ok = match it.op.as_deref().expect("a metric has an op") {
        "<=" => v <= target,
        "<" => v < target,
        ">=" => v >= target,
        ">" => v > target,
        "==" => v == target,
        other => unreachable!("op {other} was checked when the item was read"),
    };
    Ok((if ok { "met" } else { "failing" }.into(), Some(fmt_g(v, 4)), String::new()))
}

fn item_status(it: &Item, res: Option<&Res>) -> String {
    if it.check == Check::Manual {
        return "needs_you".into();
    }
    if it.slow {
        return "by_hand".into();
    }
    match res {
        Some(r) if r.h == it.hash => r.status.clone(),
        _ => "pending".into(),
    }
}

fn stamp(root: &str, pat: &str) -> Result<f64, Error> {
    use std::os::unix::fs::MetadataExt;
    let mut best = 0.0f64;
    for f in glob_paths(Path::new(root), pat)? {
        match std::fs::metadata(&f) {
            Ok(m) => best = best.max(m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9),
            // a match that vanished between the listing and the stat has no time, as Python
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("stat", &f, e)),
        }
    }
    Ok(best)
}

fn head_of(root: &str) -> Result<Option<String>, Error> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-C", root, "rev-parse", "HEAD"]);
    match run_limited(cmd, Duration::from_secs(10), false) {
        Ok(Some(r)) if r.code == Some(0) => Ok(Some(String::from_utf8_lossy(&r.stdout).trim().to_string())),
        // not a repository (or git said no): no head to compare, as Python
        Ok(Some(_)) => Ok(None),
        Ok(None) => Err(Error::Other(format!("git rev-parse HEAD in {root} took over 10 s"))),
        Err(e) => Err(Error::Other(format!("cannot run git in {root}: {e}"))),
    }
}

impl Specs {
    pub fn new(roots: Vec<PathBuf>, state: &Path) -> Specs {
        Specs { roots, dir: state.join("projects"), jobs_dir: state.join("jobs"), inner: Mutex::new(Inner { proj: BTreeMap::new(), bad: BTreeMap::new(), queue: VecDeque::new(), running: None, last_scan: 0.0 }), wake: (Mutex::new(false), Condvar::new()) }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{}.json", rx!(r"[^A-Za-z0-9._-]").replace_all(name, "_")))
    }

    fn save(&self, p: &Proj) {
        let v = json!({"results": Value::Object(p.results.iter().map(|(k, r)| (k.clone(), r.to_json())).collect()), "base": p.base});
        // a failed save is named and counted; the checks go on in memory, as Python (it logged and went on)
        if let Err(e) = persist(&self.file(&p.name), &dumps_indent1(&v), Mode::Secret) {
            fallback::used("spec results save", e, "the results in memory only");
        }
    }

    fn queue(g: &mut Inner, name: &str, iid: &str) {
        let k = (name.to_string(), iid.to_string());
        if !g.queue.contains(&k) && g.running.as_ref() != Some(&k) {
            g.queue.push_back(k);
        }
    }

    fn auto(it: &Item) -> bool {
        it.check != Check::Manual && !it.slow
    }

    fn baseline(&self, p: &Proj, now: f64) -> Result<Value, Error> {
        let globs: std::collections::BTreeSet<&str> = p.items.iter().flat_map(|i| i.triggers.iter()).filter_map(|t| t.strip_prefix("file:")).collect();
        let mut files = Map::new();
        for g in globs {
            files.insert(g.into(), json!(stamp(&p.root, g)?));
        }
        Ok(json!({"head": head_of(&p.root)?, "files": files, "job_t": now}))
    }

    /// Discover the spec files and read the ones that are new or changed.
    pub fn rescan(&self, now: f64) -> Result<(), Error> {
        // the next scan is a minute away even when this one fails, so a broken folder is not tried every two seconds
        self.inner.lock().expect("specs lock").last_scan = now;
        let mut found: BTreeMap<String, (PathBuf, f64)> = BTreeMap::new();
        let mut bad: BTreeMap<String, String> = BTreeMap::new(); // what could not be read this scan: served, not only logged
        for root in &self.roots {
            let rd = match std::fs::read_dir(root) {
                Ok(r) => r,
                // a project folder that does not exist has no checklists
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                // one folder that cannot be listed must not stop the checklists of the other folders: named and counted
                Err(e) => {
                    let why = Error::io("list", root, e).to_string();
                    fallback::used_once(&root.display().to_string(), "spec folder", &why, "leaving that folder's checklists out, served with its error");
                    bad.insert(root.display().to_string(), why);
                    continue;
                }
            };
            let mut names: Vec<PathBuf> = vec![];
            for e in rd {
                match e {
                    Ok(e) => names.push(e.path()),
                    Err(e) => {
                        let why = Error::io("list", root, e).to_string();
                        fallback::used_once(&root.display().to_string(), "spec folder", &why, "leaving one entry out, served with its error");
                        bad.insert(root.display().to_string(), why);
                    }
                }
            }
            names.sort();
            for d in names {
                let sp = d.join(".workstation").join("spec.toml");
                match std::fs::metadata(&sp) {
                    Ok(m) => {
                        use std::os::unix::fs::MetadataExt;
                        found.insert(sp.display().to_string(), (sp, m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9));
                    }
                    // fallback: a project with no spec file has no checklist, which is not a failure
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                    // one folder that cannot be looked at must not stop the other checklists: named and counted, tried again next scan
                    Err(e) => {
                        let why = format!("cannot stat {}: {e}", sp.display());
                        fallback::used_once(&sp.display().to_string(), "spec file", &why, "leaving that checklist out, served with its error");
                        bad.insert(sp.display().to_string(), why);
                    }
                }
            }
        }
        let mut g = self.inner.lock().expect("specs lock");
        g.last_scan = now;
        g.proj.retain(|k, _| found.contains_key(k));
        for (key, (sp, mt)) in found {
            // one checklist that cannot be read or started must not stop the others: named, counted and served with its error, tried
            // again at the next scan (an older reading of the same file is dropped: it no longer matches the file)
            if let Err(e) = self.scan_one(&mut g, key.clone(), &sp, mt, now) {
                fallback::used_once(&sp.display().to_string(), "spec file", e.to_string(), "leaving that checklist out until the next scan, served with its error");
                g.proj.remove(&key);
                bad.insert(sp.display().to_string(), e.to_string());
            }
        }
        g.bad = bad;
        Ok(())
    }

    /// Reads one spec file that is new or changed and starts its project. An error is for this file only.
    fn scan_one(&self, g: &mut Inner, key: String, sp: &Path, mt: f64, now: f64) -> Result<(), Error> {
        let cur = g.proj.get(&key).cloned();
        if cur.as_ref().is_some_and(|c| c.spec_mtime == mt) {
            return Ok(());
        }
        let text = std::fs::read_to_string(sp).map_err(|e| Error::io("read", sp, e))?;
        let spec: toml::Table = match text.parse() {
            Ok(s) => s,
            // a spec file that is not valid TOML is named; the other checklists still show (Python logged and went on)
            Err(e) => {
                fallback::used("spec file", format!("{}: {e}", sp.display()), "leaving that checklist out, served with its error");
                return Err(Error::Other(format!("{}: not valid TOML ({})", sp.display(), e.message())));
            }
        };
        let pr = spec.get("project").and_then(toml::Value::as_table).cloned().unwrap_or_default(); // fallback: no [project] table means every default, as Python
        let mut items: Vec<Item> = vec![];
        let mut rejected: Vec<(String, String)> = vec![];
        for (n, raw) in spec.get("item").and_then(toml::Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]).iter().enumerate() { // fallback: no [[item]] tables means no items, as Python
            // fallback: an item with no id is named by its place in the file, and the error served with it says why
            let place = raw.get("id").and_then(toml::Value::as_str).filter(|s| !s.is_empty()).map_or_else(|| format!("item {}", n + 1), String::from);
            match pj_item(raw) {
                Ok(it) if items.iter().any(|x| x.id == it.id) => rejected.push((place, format!("{}: item {} repeats the id \"{}\"; the first one counts", sp.display(), n + 1, it.id))),
                Ok(it) => items.push(it),
                Err(why) => rejected.push((place, format!("{}: item {} {why}", sp.display(), n + 1))),
            }
        }
        let folder = sp.parent().and_then(Path::parent).expect("a spec file lies two folders down");
        let root = text_of(&pr, "root");
        let root = if root.is_empty() { folder.display().to_string() } else { root };
        // fallback: a spec with no name takes its folder name, as Python
        let name = Some(text_of(&pr, "name")).filter(|n| !n.is_empty()).unwrap_or_else(|| folder.file_name().expect("a project folder has a name").to_string_lossy().into_owned());
        let mut p = Proj {
            // fallback: a spec with no title takes its name, as Python
            title: Some(text_of(&pr, "title")).filter(|n| !n.is_empty()).unwrap_or_else(|| name.clone()),
            root_name: Path::new(&root).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), // fallback: a root with no last part has an empty name, as Python's Path("/").name
            name,
            root,
            spec_mtime: mt,
            items,
            results: BTreeMap::new(),
            base: None,
            rejected,
        };
        match &cur {
            Some(c) => {
                p.results = c.results.clone();
                p.base = c.base.clone();
            }
            None => match std::fs::read_to_string(self.file(&p.name)) {
                Ok(t) => match serde_json::from_str::<Value>(&t) {
                    Ok(d) => {
                        if let Some(r) = d.get("results").and_then(Value::as_object) {
                            p.results = r.iter().filter_map(|(k, v)| Res::from_json(v).map(|r| (k.clone(), r))).collect();
                        }
                        p.base = d.get("base").filter(|b| !b.is_null()).cloned();
                    }
                    // a damaged result file is read as no results, so the checks run again
                    Err(e) => {
                        fallback::used("spec results", format!("{}: {e}", self.file(&p.name).display()), "no earlier results");
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io("read", &self.file(&p.name), e)),
            },
        }
        let ids: Vec<&String> = p.items.iter().map(|i| &i.id).collect();
        p.results.retain(|k, _| ids.contains(&k));
        for it in &p.items {
            // no result yet, or the check changed: run it
            if Self::auto(it) && p.results.get(&it.id).map(|r| r.h.as_str()) != Some(it.hash.as_str()) {
                Self::queue(g, &p.name, &it.id);
            }
        }
        if !p.base.as_ref().is_some_and(Value::is_object) {
            p.base = Some(self.baseline(&p, now)?);
        }
        self.save(&p);
        g.proj.insert(key, p);
        Ok(())
    }

    /// Triggers that fired since the last look ("commit", "job_end", "file:<glob>"); the baseline moves on.
    fn fired(&self, p: &mut Proj, now: f64) -> Result<std::collections::BTreeSet<String>, Error> {
        let mut out = std::collections::BTreeSet::new();
        let used: std::collections::BTreeSet<&String> = p.items.iter().flat_map(|i| i.triggers.iter()).collect();
        let base = p.base.get_or_insert_with(|| json!({})).as_object_mut().expect("the baseline is an object");
        base.entry("files").or_insert_with(|| json!({}));
        if used.iter().any(|t| *t == "commit") {
            let h = head_of(&p.root)?;
            if let Some(h) = h {
                if base.get("head").and_then(Value::as_str).is_some_and(|old| old != h) {
                    out.insert("commit".to_string());
                }
                base.insert("head".into(), json!(h));
            }
        }
        for t in &used {
            if let Some(g) = t.strip_prefix("file:") {
                let s = stamp(&p.root, g)?;
                let old = base["files"].get(g).and_then(Value::as_f64);
                if old.is_some_and(|o| o != s) {
                    out.insert((*t).clone());
                }
                base["files"].as_object_mut().expect("files is an object").insert(g.into(), json!(s));
            }
        }
        if used.iter().any(|t| *t == "job_end") {
            let root = p.root.trim_end_matches('/').to_string();
            let since = base.get("job_t").and_then(Value::as_f64).filter(|t| *t != 0.0).unwrap_or(now); // fallback: no earlier look counts from now, as Python
            let mut newest = since;
            for j in self.jobs_since(since)? {
                let cwd = j.get("cwd").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string(); // fallback: a record with no cwd lies in no project
                let end = j.get("ended").and_then(Value::as_f64).unwrap_or(0.0); // fallback: a record with no end time has not ended
                let live = crate::core::record::LIVE.contains(&j.get("state").and_then(Value::as_str).unwrap_or("")); // fallback: a record with no state is not live
                if !live && end > since && (cwd == root || cwd.starts_with(&format!("{root}/"))) {
                    out.insert("job_end".into());
                    newest = newest.max(end);
                }
            }
            base.insert("job_t".into(), json!(newest));
        }
        Ok(out)
    }

    /// Job records touched since `t` (reading only recently modified files).
    fn jobs_since(&self, t: f64) -> Result<Vec<Value>, Error> {
        let rd = match std::fs::read_dir(&self.jobs_dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Error::io("list", &self.jobs_dir, e)),
        };
        let mut out = vec![];
        for e in rd {
            let e = e.map_err(|e| Error::io("list", &self.jobs_dir, e))?;
            if !e.file_name().to_string_lossy().ends_with(".json") {
                continue;
            }
            let m = match e.metadata() {
                Ok(m) => m,
                // a record deleted while the folder was listed
                Err(x) if x.kind() == std::io::ErrorKind::NotFound => continue,
                Err(x) => return Err(Error::io("stat", &e.path(), x)),
            };
            use std::os::unix::fs::MetadataExt;
            if (m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9) >= t - 5.0 {
                let text = match std::fs::read_to_string(e.path()) {
                    Ok(t) => t,
                    Err(x) if x.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(x) => return Err(Error::io("read", &e.path(), x)),
                };
                match serde_json::from_str::<Value>(&text) {
                    Ok(v) => out.push(v),
                    // a record caught half-written is read at the next look
                    Err(x) => {
                        fallback::used("spec job_end trigger", format!("{}: {x}", e.path().display()), "skipping that record this time");
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn check_triggers(&self, now: f64) -> Result<(), Error> {
        let mut g = self.inner.lock().expect("specs lock");
        let keys: Vec<String> = g.proj.keys().cloned().collect();
        for k in keys {
            let mut p = g.proj.get(&k).expect("the key was just listed").clone();
            // one project whose trigger cannot be read (git failed, a stat failed) must not stop the others: named and counted
            let fired = match self.fired(&mut p, now) {
                Ok(f) => f,
                Err(e) => {
                    fallback::used_once(&format!("{k}\0{e}"), "spec trigger", e, "no trigger fired for that project this time");
                    continue;
                }
            };
            for it in &p.items {
                if Self::auto(it) && it.triggers.iter().any(|t| fired.contains(t)) {
                    Self::queue(&mut g, &p.name, &it.id);
                }
            }
            self.save(&p);
            g.proj.insert(k, p);
        }
        Ok(())
    }

    /// Queue every automatic item of a project. Returns how many, or None for an unknown project.
    pub fn request_run(&self, name: &str) -> Option<usize> {
        let mut g = self.inner.lock().expect("specs lock");
        let p = g.proj.values().find(|p| p.name == name)?.clone();
        let mut n = 0;
        for it in &p.items {
            if Self::auto(it) {
                Self::queue(&mut g, name, &it.id);
                n += 1;
            }
        }
        drop(g);
        *self.wake.0.lock().expect("wake lock") = true;
        self.wake.1.notify_all();
        Some(n)
    }

    /// Run one check (no locks held).
    fn execute(&self, p: &Proj, it: &Item, now: f64) -> Res {
        let mut res = Res { h: it.hash.clone(), status: "error".into(), value: None, note: String::new(), t: now };
        if it.check == Check::Metric {
            match metric_eval(it, Path::new(&p.root)) {
                Ok((s, v, n)) => (res.status, res.value, res.note) = (s, v, n),
                Err(e) => res.note = e.to_string().chars().take(NOTE_CHARS).collect(),
            }
            return res;
        }
        let run = it.run.as_deref().expect("a command item has a command");
        let mut cmd = std::process::Command::new("nice");
        cmd.args(["-n", "10", "bash", "-c", &format!("exec 2>&1\n{run}")]).current_dir(&p.root).env("PYTHONDONTWRITEBYTECODE", "1");
        let addopts = std::env::var("PYTEST_ADDOPTS").unwrap_or_default(); // fallback: no pytest options set means none to keep
        cmd.env("PYTEST_ADDOPTS", format!("{addopts} -p no:cacheprovider").trim());
        if let Some(home) = std::env::var_os("HOME") {
            let pixi = PathBuf::from(home).join(".pixi/bin");
            let path = std::env::var("PATH").unwrap_or_default(); // fallback: no PATH set means only the pixi folder is added
            if !path.split(':').any(|x| Path::new(x) == pixi) {
                cmd.env("PATH", format!("{}:{path}", pixi.display()));
            }
        }
        let ran = match run_limited(cmd, Duration::from_secs(TIMEOUT_S), true) {
            Ok(Some(r)) => r,
            Ok(None) => {
                res.note = format!("Took longer than {} minutes and was stopped", TIMEOUT_S / 60);
                return res;
            }
            Err(e) => {
                res.note = format!("Could not start: {}", super::util::strerror(&e)).chars().take(NOTE_CHARS).collect();
                return res;
            }
        };
        let text = rx!(r"\x1b\[[0-9;?]*[A-Za-z]").replace_all(&String::from_utf8_lossy(&ran.stdout), "").into_owned();
        res.value = rx!(r"(?m)^VALUE[ \t]+(\S+)[ \t]*$").captures_iter(&text).last().map(|c| c[1].to_string());
        res.status = if ran.code == Some(0) { "met" } else { "failing" }.into();
        if ran.code != Some(0) {
            let stripped = rx!(r"(?m)^VALUE[ \t]+(\S+)[ \t]*$").replace_all(&text, "");
            let t = stripped.trim();
            let n = t.chars().count();
            res.note = t.chars().skip(n.saturating_sub(NOTE_CHARS)).collect();
        }
        res
    }

    /// Take the next queued check and run it. False when the queue is empty.
    pub fn run_one(&self, now: &dyn Fn() -> f64) -> Result<bool, Error> {
        let (p, it) = {
            let mut g = self.inner.lock().expect("specs lock");
            let mut got = None;
            while let Some((name, iid)) = g.queue.pop_front() {
                let p = g.proj.values().find(|p| p.name == name).cloned();
                let it = p.as_ref().and_then(|p| p.items.iter().find(|i| i.id == iid).cloned());
                if let (Some(p), Some(it)) = (p, it) {
                    if Self::auto(&it) {
                        g.running = Some((name, iid));
                        got = Some((p, it));
                        break;
                    }
                }
            }
            match got {
                Some(x) => x,
                None => return Ok(false),
            }
        };
        let res = self.execute(&p, &it, now());
        let mut g = self.inner.lock().expect("specs lock");
        g.running = None;
        if let Some(pp) = g.proj.values_mut().find(|x| x.name == p.name) {
            pp.results.insert(it.id.clone(), res);
            let pp = pp.clone();
            self.save(&pp);
        }
        Ok(true)
    }

    pub fn tick(&self, now: &dyn Fn() -> f64) -> Result<bool, Error> {
        let t = now();
        let due = t - self.inner.lock().expect("specs lock").last_scan >= SCAN_S;
        if due {
            self.rescan(t)?;
            self.check_triggers(t)?;
        }
        self.run_one(now)
    }

    /// The worker: scan every minute and run one check at a time. In shadow mode checks are never run (they start commands) and
    /// only the scan goes on.
    pub fn run_forever(&self, shadow: bool) {
        loop {
            let busy = if shadow {
                let t = crate::core::when::now();
                let due = t - self.inner.lock().expect("specs lock").last_scan >= SCAN_S;
                if due { self.rescan(t).map(|_| false) } else { Ok(false) }
            } else {
                self.tick(&crate::core::when::now)
            };
            let busy = match busy {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("job serve: spec checklists: {e}");
                    false
                }
            };
            if !busy {
                let g = self.wake.0.lock().expect("wake lock");
                let (mut g, _) = self.wake.1.wait_timeout_while(g, Duration::from_secs(2), |w| !*w).expect("wake lock");
                *g = false;
            }
        }
    }

    /// `(version, block)` for the status keys `spec_projects` and `spec_projects_ver`.
    pub fn snapshot(&self) -> (String, Value) {
        let g = self.inner.lock().expect("specs lock");
        let mut ps: Vec<&Proj> = g.proj.values().collect();
        ps.sort_by_key(|p| p.title.to_lowercase());
        let mut out = vec![];
        // a spec file (or a folder of them) that could not be read is a checklist of its own with the cause; the others are served
        for (path, why) in &g.bad {
            // fallback: a spec path with no project folder above it is shown by the whole path
            let folder = Path::new(path).parent().and_then(Path::parent).and_then(Path::file_name).map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
            out.push(json!({
                "name": folder, "title": folder, "root_name": folder, "path": path, "error": why,
                "counts": {"met": 0, "failing": 0, "needs_you": 0, "no_data": 0, "by_hand": 0}, "total": 0,
                "running_item": null, "queued": 0, "checked_t": null, "items": [],
            }));
        }
        for p in ps {
            let mut items = vec![];
            let mut cnt = BTreeMap::from([("met", 0), ("failing", 0), ("needs_you", 0), ("no_data", 0), ("by_hand", 0)]);
            // a rejected `[[item]]` is an item of its own, failing, with the reason (path and cause)
            for (id, why) in &p.rejected {
                *cnt.get_mut("failing").expect("counted") += 1;
                items.push(json!({"id": id, "title": id, "why": "", "target": "", "status": "error", "value": null, "checked_t": null, "inferred": false, "question": "", "note": why, "error": why}));
            }
            for it in &p.items {
                let res = p.results.get(&it.id);
                let st = item_status(it, res);
                if st != "pending" {
                    *cnt.get_mut(if st == "error" { "failing" } else { st.as_str() }).expect("a status is one of the counted words") += 1;
                }
                let fresh = res.filter(|r| r.h == it.hash && st != "by_hand" && st != "needs_you");
                items.push(json!({
                    "id": it.id, "title": it.title, "why": it.why, "target": plain_target(it), "status": st,
                    "value": fresh.filter(|_| st == "met" || st == "failing").and_then(|r| r.value.clone()),
                    "checked_t": fresh.map(|r| r.t),
                    "inferred": it.inferred, "question": if it.check == Check::Manual { it.question.clone() } else { String::new() },
                    // fallback: a result with no note shows an empty note, as Python
                    "note": fresh.filter(|_| ["failing", "error", "no_data"].contains(&st.as_str())).map_or(String::new(), |r| r.note.clone()),
                }));
            }
            let ri = p.items.iter().find(|i| g.running.as_ref() == Some(&(p.name.clone(), i.id.clone()))).map(|i| i.title.clone());
            let ts: Vec<f64> = items.iter().filter_map(|i| i["checked_t"].as_f64()).filter(|t| *t != 0.0).collect();
            out.push(json!({
                "name": p.name, "title": p.title, "root_name": p.root_name, "counts": cnt, "total": p.items.len() + p.rejected.len(),
                "running_item": ri, "queued": g.queue.iter().filter(|q| q.0 == p.name).count(),
                "checked_t": ts.iter().cloned().reduce(f64::max), "items": items,
            }));
        }
        let ver = sha1_n(&serde_json::to_string(&out).expect("JSON serialises"), 12);
        (ver, Value::Array(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    fn setup(name: &str, spec: &str) -> (Specs, PathBuf, PathBuf) {
        let root = scratch(name);
        let state = scratch(&format!("{name}-state"));
        std::fs::create_dir_all(root.join("alpha/.workstation")).unwrap();
        std::fs::create_dir_all(root.join("alpha/plan")).unwrap();
        std::fs::write(root.join("alpha/.workstation/spec.toml"), spec).unwrap();
        std::fs::write(root.join("alpha/plan/metric.json"), r#"{"error": 3, "runs": [{"e": -7}, {"e": 2}]}"#).unwrap();
        (Specs::new(vec![root.clone()], &state), root, state)
    }

    const SPEC: &str = r#"
[project]
name = "alpha"
title = "Alpha (made up)"

[[item]]
id = "widget-error"
title = "Widget error below 5"
check = "metric"
file = "plan/metric.json"
key = ["error"]
op = "<="
target = 5

[[item]]
id = "design-ok"
check = "manual"
question = "Is the made-up design approved?"

[[item]]
id = "cmd-ok"
check = "command"
run = "echo VALUE 4.5; echo noise >&2"
target = "exit 0 and a thing"

[[item]]
id = "cmd-bad"
check = "command"
run = "echo VALUE 9; echo broke 'it'; exit 3"
target = "the result file exists in out/x.json"

[[item]]
id = "wild"
check = "metric"
file = "plan/*.json"
key = ["runs", "*", "e"]
op = ">"
target = -8.5
reduce = "absmax"

[[item]]
id = "slow-one"
check = "command"
run = "sleep 100"
slow = true

[[item]]
id = "bad-metric"
check = "metric"
file = "plan/metric.json"
key = ["error"]
op = "<>"
target = 5
"#;

    #[test]
    fn items_are_checked_and_the_block_has_pythons_shape() {
        // expected values from running job.py's Projects on this same spec (commit 366f830): statuses, values, targets, counts
        let (s, _root, _state) = setup("specs-run", SPEC);
        s.rescan(1000.0).unwrap();
        let mut n = 0;
        while s.run_one(&|| 2000.0).unwrap() {
            n += 1;
        }
        assert_eq!(n, 4, "metric, two commands and the wildcard metric; the manual, the slow and the invalid item never run");
        let (ver, b) = s.snapshot();
        assert_eq!(ver.len(), 12);
        let p = &b[0];
        assert_eq!((p["name"].clone(), p["title"].clone(), p["root_name"].clone(), p["total"].clone(), p["queued"].clone()), (json!("alpha"), json!("Alpha (made up)"), json!("alpha"), json!(7), json!(0))); // the six valid items and the rejected `bad-metric`
        assert_eq!(p["counts"], json!({"met": 3, "failing": 2, "needs_you": 1, "no_data": 0, "by_hand": 1}));
        let it = |id: &str| p["items"].as_array().unwrap().iter().find(|i| i["id"] == id).unwrap().clone();
        assert_eq!((it("widget-error")["status"].clone(), it("widget-error")["value"].clone(), it("widget-error")["target"].clone()), (json!("met"), json!("3"), json!("at most 5")));
        assert_eq!((it("cmd-ok")["status"].clone(), it("cmd-ok")["value"].clone(), it("cmd-ok")["target"].clone()), (json!("met"), json!("4.5"), json!("Check passes")));
        assert_eq!((it("cmd-bad")["status"].clone(), it("cmd-bad")["value"].clone(), it("cmd-bad")["target"].clone(), it("cmd-bad")["note"].clone()), (json!("failing"), json!("9"), json!("Result file exists"), json!("broke it")));
        assert_eq!((it("wild")["status"].clone(), it("wild")["value"].clone(), it("wild")["target"].clone()), (json!("met"), json!("7"), json!("above -8.5")));
        assert_eq!((it("design-ok")["status"].clone(), it("design-ok")["target"].clone(), it("design-ok")["question"].clone()), (json!("needs_you"), json!("Your decision"), json!("Is the made-up design approved?")));
        assert_eq!(it("slow-one")["status"], "by_hand");
        assert_eq!(p["checked_t"], 2000.0);
    }

    #[test]
    fn results_persist_and_a_changed_check_runs_again() {
        let (s, root, state) = setup("specs-persist", SPEC);
        s.rescan(1000.0).unwrap();
        while s.run_one(&|| 2000.0).unwrap() {}
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(state.join("projects/alpha.json")).unwrap()).unwrap();
        assert_eq!(saved["results"]["widget-error"]["status"], "met");
        assert!(saved["base"].is_object());
        // a second server reads the results and queues nothing for an unchanged check
        let s2 = Specs::new(vec![root.clone()], &state);
        s2.rescan(3000.0).unwrap();
        assert_eq!(s2.snapshot().1[0]["queued"], 0);
        // a changed target changes the item's hash: that item is queued again
        std::fs::write(root.join("alpha/.workstation/spec.toml"), SPEC.replace("target = 5\n", "target = 2\n")).unwrap();
        let s3 = Specs::new(vec![root], &state);
        s3.rescan(4000.0).unwrap();
        assert_eq!(s3.snapshot().1[0]["queued"], 1);
        assert_eq!(s3.request_run("alpha"), Some(4));
        assert_eq!(s3.request_run("nope"), None);
    }

    #[test]
    fn a_trigger_queues_the_item_once() {
        let spec = "[[item]]\nid = \"t\"\ncheck = \"command\"\nrun = \"true\"\ntriggers = [\"file:plan/*.json\", \"job_end\"]\n";
        let (s, root, state) = setup("specs-trigger", spec);
        s.rescan(1000.0).unwrap();
        while s.run_one(&|| 1001.0).unwrap() {}
        s.check_triggers(1002.0).unwrap();
        assert_eq!(s.snapshot().1[0]["queued"], 0, "nothing changed");
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(root.join("alpha/plan/new.json"), "{}").unwrap();
        s.check_triggers(1003.0).unwrap();
        assert_eq!(s.snapshot().1[0]["queued"], 1, "a file under the pattern changed");
        while s.run_one(&|| 1004.0).unwrap() {}
        // a job that ended in the project's folder fires job_end
        std::fs::create_dir_all(state.join("jobs")).unwrap();
        let cwd = root.join("alpha").display().to_string();
        std::fs::write(state.join("jobs/0101-100000-aaa1.json"), json!({"id": "0101-100000-aaa1", "state": "done", "cwd": cwd, "ended": 1_000_000_000_000.0}).to_string()).unwrap();
        s.check_triggers(1_000_000_000_001.0).unwrap();
        assert_eq!(s.snapshot().1[0]["queued"], 1);
    }

    #[test]
    fn a_timeout_and_a_missing_command_are_notes_not_hangs() {
        let it = Item { id: "x".into(), title: "x".into(), why: "".into(), check: Check::Command, slow: false, inferred: false, target: "".into(), triggers: vec![], question: "".into(), run: Some("exit 7".into()), file: None, key: vec![], op: None, target_num: None, reduce: None, hash: "h".into() };
        let (s, root, _) = setup("specs-exec", "");
        let p = Proj { name: "a".into(), title: "a".into(), root: root.join("alpha").display().to_string(), root_name: "alpha".into(), spec_mtime: 0.0, items: vec![], results: BTreeMap::new(), base: None, rejected: vec![] };
        let r = s.execute(&p, &it, 5.0);
        assert_eq!((r.status.as_str(), r.value, r.note.as_str(), r.t), ("failing", None, "", 5.0));
        let p2 = Proj { root: "/no/such/folder".into(), ..p };
        assert!(s.execute(&p2, &it, 5.0).note.starts_with("Could not start"));
    }

    #[test]
    fn a_damaged_spec_is_served_as_a_checklist_with_its_error_and_logged() {
        let (s, root, _state) = setup("specs-bad", "[[item\nnope");
        let before = fallback::count();
        s.rescan(1000.0).unwrap();
        let b = s.snapshot().1;
        assert_eq!(b.as_array().unwrap().len(), 1);
        assert_eq!(b[0]["name"], "alpha");
        let e = b[0]["error"].as_str().unwrap();
        assert!(e.contains(&root.join("alpha/.workstation/spec.toml").display().to_string()) && e.contains("not valid TOML"), "{e}");
        assert!(fallback::count() > before);
    }

    #[test]
    fn a_rejected_item_is_served_as_an_item_with_its_reason_and_the_good_items_stay() {
        // stage 5 merge review 2: the items below were dropped without a word, so a typo in a spec shrank the checklist silently
        let spec = "[project]\nname = \"alpha\"\n\n[[item]]\nid = \"m1\"\ncheck = \"manual\"\n\n[[item]]\nid = \"m2\"\ncheck = \"bogus\"\n\n[[item]]\nid = \"m3\"\ncheck = \"metric\"\nkey = [\"a\"]\nop = \"<=\"\ntarget = 1\n\n[[item]]\ncheck = \"manual\"\n\n[[item]]\nid = \"m1\"\ncheck = \"manual\"\n";
        let (s, root, _state) = setup("specs-rejected", spec);
        s.rescan(1000.0).unwrap();
        let b = s.snapshot().1;
        let p = &b[0];
        assert_eq!((p["total"].clone(), p["counts"]["failing"].clone()), (json!(5), json!(4)), "{p}");
        let items = p["items"].as_array().unwrap();
        let by = |id: &str| items.iter().find(|i| i["id"] == id).unwrap_or_else(|| panic!("no item {id}: {p}"));
        let at = root.join("alpha/.workstation/spec.toml").display().to_string();
        assert!(by("m2")["error"].as_str().unwrap().starts_with(&at) && by("m2")["error"].as_str().unwrap().contains("check must be"), "{}", by("m2"));
        assert!(by("m3")["error"].as_str().unwrap().contains("`file`"), "{}", by("m3"));
        assert!(by("item 4")["error"].as_str().unwrap().contains("has no id"), "{p}");
        assert!(items.iter().filter(|i| i["id"] == "m1").any(|i| i["error"].as_str().is_some_and(|e| e.contains("repeats the id"))), "{p}");
        assert!(items.iter().any(|i| i["id"] == "m1" && i["error"].is_null()), "the first m1 stays: {p}");
    }

    #[test]
    fn one_unreadable_spec_leaves_the_other_checklists_up() {
        // one bad file among good ones (job.py Projects.rescan logs an OSError or ValueError per file and goes on)
        let (s, root, _state) = setup("specs-unreadable", SPEC);
        std::fs::create_dir_all(root.join("aaa/.workstation")).unwrap();
        std::fs::write(root.join("aaa/.workstation/spec.toml"), [0xffu8, 0xfe, b'x']).unwrap(); // not UTF-8
        std::fs::create_dir_all(root.join("aab/.workstation")).unwrap();
        let denied = root.join("aab/.workstation/spec.toml");
        std::fs::write(&denied, "[[item]]\nid = \"x\"\ncheck = \"manual\"\n").unwrap();
        std::fs::set_permissions(&denied, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        let before = fallback::count();
        s.rescan(1000.0).unwrap();
        let (_, b) = s.snapshot();
        let names: Vec<&str> = b.as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        // the readable-as-root case: a process that may read the denied file shows it too, which is no failure of this test
        assert!(names.contains(&"alpha"), "{names:?}");
        // the bad file is a checklist of its own with the cause, not a silent gap
        let aaa = b.as_array().unwrap().iter().find(|p| p["name"] == "aaa").expect("the unreadable spec is served");
        assert!(aaa["error"].as_str().unwrap().contains("aaa/.workstation/spec.toml"), "{aaa}");
        assert_eq!(s.request_run("alpha"), Some(4));
        assert!(fallback::count() > before, "the unreadable file is counted");
        std::fs::set_permissions(&denied, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    }
}
