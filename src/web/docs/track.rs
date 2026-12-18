//! What changed in each project's correspondence.md, per section, and what the reader has seen (job.py `DocTrack`, kept in
//! `state/doc_track.json`), and the Waiting items the user ticked off (`state/waiting_done.json`).

use super::text::{doc_body, doc_lines, doc_sections, doc_waiting, is_now_line, session_marker, Section};
use crate::core::state::{is_shadow, write_atomic, Mode};
use crate::core::{fallback, Error};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A section gone from a correspondence.md keeps its record this long (seconds), at most this many per file.
const GONE_KEEP: (f64, usize) = (30.0 * 86400.0, 200);
/// Ids of ticked-off Waiting items kept.
const WAITING_DONE_MAX: usize = 500;

/// `json.dumps(v, indent=1)`.
pub fn dumps_indent1(v: &Value) -> String {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, serde_json::ser::PrettyFormatter::with_indent(b" "));
    v.serialize(&mut ser).expect("a JSON value always serialises");
    crate::core::pyjson::ascii_escape(&String::from_utf8(out).expect("serde_json writes UTF-8"))
}

/// Write a derived file of the state folder. In shadow mode nothing is written: derived data stays in memory (design section 4).
pub fn persist(path: &Path, text: &str, mode: Mode) -> Result<(), Error> {
    if is_shadow() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        crate::core::state::create_dir_all(dir)?;
    }
    write_atomic(path, text.as_bytes(), mode)
}

// ---------------------------------------------------------------- Done taps

/// `(inode, mtime ns, size)` of a file.
type FileKey = (u64, i64, u64);
/// The done file's key when it was read, and its ids.
type DoneCache = (Option<FileKey>, std::collections::HashSet<String>);

/// The ids of the "waiting on you" items the user ticked off with Done, oldest first.
pub struct WaitingDone {
    path: PathBuf,
    lock: Mutex<()>,
    /// `(file key, ids)` as last read: the file is read again only when its key changes.
    cache: Mutex<DoneCache>,
}

impl WaitingDone {
    pub fn new(state: &Path) -> Self {
        WaitingDone { path: state.join("waiting_done.json"), lock: Mutex::new(()), cache: Mutex::new((None, Default::default())) }
    }

    fn key(&self) -> Result<Option<FileKey>, Error> {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(&self.path) {
            Ok(m) => Ok(Some((m.ino(), m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.len()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("stat", &self.path, e)),
        }
    }

    /// What changes when the done file changes.
    pub fn version(&self) -> Result<String, Error> {
        Ok(format!("{:?}", self.key()?))
    }

    /// The ids in file order. A file that is damaged (not JSON, no list `ids`) or cannot be read reads as no ids, named and counted
    /// (job.py `_wd_read`): every item then shows, the status and the pages stay up, and the next Done tap writes the file anew.
    fn read(&self) -> Result<Vec<String>, Error> {
        let damaged = |why: String| {
            fallback::used_once(&format!("{}\0{why}", self.path.display()), "waiting_done.json", why, "no ticked items; the next Done tap rewrites the file");
            Ok(vec![])
        };
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return damaged(Error::io("read", &self.path, e).to_string()),
        };
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => return damaged(format!("{} is not JSON: {e}", self.path.display())),
        };
        let Some(ids) = v.get("ids").and_then(Value::as_array) else { return damaged(format!("{} has no list `ids`", self.path.display())) };
        // fallback: an entry that is not text is not an item id, so it ticks off nothing (Python skips it too)
        Ok(ids.iter().filter_map(|x| x.as_str().map(String::from)).collect())
    }

    fn write(&self, ids: &[String]) -> Result<(), Error> {
        let keep = &ids[ids.len().saturating_sub(WAITING_DONE_MAX)..];
        persist(&self.path, &json!({"ids": keep}).to_string(), Mode::Default)
    }

    pub fn ids(&self) -> Result<std::collections::HashSet<String>, Error> {
        let key = self.key()?;
        let mut c = self.cache.lock().expect("done cache lock");
        if c.0 != key || key.is_none() {
            c.1 = self.read()?.into_iter().collect();
            c.0 = key;
        }
        Ok(c.1.clone())
    }

    pub fn add(&self, id: &str) -> Result<(), Error> {
        let _g = self.lock.lock().expect("done lock");
        let mut ids: Vec<String> = self.read()?.into_iter().filter(|x| x != id).collect();
        ids.push(id.to_string());
        self.write(&ids)
    }

    /// Forget the done ids that are in no correspondence file any more (`live`: every id the files hold now).
    pub fn prune(&self, live: &BTreeSet<String>) -> Result<(), Error> {
        if self.ids()?.iter().all(|i| live.contains(i)) {
            return Ok(());
        }
        let _g = self.lock.lock().expect("done lock");
        let ids = self.read()?;
        let keep: Vec<String> = ids.iter().filter(|x| live.contains(*x)).cloned().collect();
        if keep != ids {
            self.write(&keep)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- git blame

/// `{0-based line: commit time}` of `d/correspondence.md` from `git blame`; lines not committed yet get `mtime`. None if git cannot
/// say (a folder that is no repository, or a file git does not know): the caller then dates every section by the file's mtime.
pub fn doc_blame_times(d: &Path, mtime: f64) -> Option<HashMap<usize, f64>> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(d).args(["blame", "--line-porcelain", "--", "correspondence.md"]);
    let r = match super::util::run_limited(cmd, std::time::Duration::from_secs(10), false) {
        Ok(Some(r)) => r,
        Ok(None) => {
            fallback::used_once(&d.display().to_string(), "git blame", "took over 10 s", "the file's modification time for every section");
            return None;
        }
        Err(e) => {
            fallback::used_once("spawn", "git blame", format!("cannot run git: {e}"), "the file's modification time for every section");
            return None;
        }
    };
    // a non-zero exit is git saying "not a repository" or "no such path": the documented reason to date by mtime
    if r.code != Some(0) {
        return None;
    }
    let mut out = HashMap::new();
    let (mut sha, mut final_line, mut t): (Option<String>, Option<usize>, Option<f64>) = (None, None, None);
    for ln in String::from_utf8_lossy(&r.stdout).split('\n') {
        if ln.starts_with('\t') {
            if let Some(f) = final_line {
                let uncommitted = sha.as_deref().is_some_and(|s| s.chars().all(|c| c == '0'));
                // an uncommitted line, or one with no commit time, takes the file's time
                // fallback: a line with no commit time takes the file time, as Python
                out.insert(f - 1, if uncommitted { mtime } else { t.unwrap_or(mtime) });
            }
            (sha, final_line, t) = (None, None, None);
        } else if sha.is_none() {
            if let Some(c) = rx!(r"^([0-9a-f]{40}) \d+ (\d+)").captures(ln) {
                sha = Some(c[1].to_string());
                final_line = Some(c[2].parse().expect("digits from the pattern"));
            }
        } else if let Some(rest) = ln.strip_prefix("committer-time ") {
            // fallback: a committer time that is not a number leaves the line with the file's time
            t = rest.split_whitespace().next().and_then(|x| x.parse().ok());
        }
    }
    Some(out)
}

// ---------------------------------------------------------------- the tracker

#[derive(Debug, Clone, PartialEq)]
pub struct SecRec {
    pub h: String,
    pub t: f64,
    pub hn: Option<String>,
    pub tt: Option<f64>,
    pub g: Option<f64>,
}

impl SecRec {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("h".into(), json!(self.h));
        m.insert("t".into(), json!(self.t));
        if let Some(x) = &self.hn {
            m.insert("hn".into(), json!(x));
        }
        if let Some(x) = self.tt {
            m.insert("tt".into(), json!(x));
        }
        if let Some(x) = self.g {
            m.insert("g".into(), json!(x));
        }
        Value::Object(m)
    }

    fn from_json(k: &str, v: &Value) -> Result<SecRec, Error> {
        let bad = |what: &str| Error::Other(format!("doc_track.json: section {k:?} {what}"));
        let num = |key: &str| v.get(key).map(|x| x.as_f64().ok_or_else(|| bad(&format!("has a non-number `{key}`")))).transpose();
        Ok(SecRec {
            h: v.get("h").and_then(Value::as_str).ok_or_else(|| bad("has no `h`"))?.to_string(),
            t: num("t")?.ok_or_else(|| bad("has no `t`"))?,
            hn: v.get("hn").map(|x| x.as_str().map(String::from).ok_or_else(|| bad("has a non-text `hn`"))).transpose()?,
            tt: num("tt")?,
            g: num("g")?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rec {
    pub secs: BTreeMap<String, SecRec>,
    pub seen: BTreeMap<String, Vec<String>>,
    pub wait: BTreeMap<String, f64>,
}

impl Rec {
    fn to_json(&self) -> Value {
        json!({
            "secs": Value::Object(self.secs.iter().map(|(k, v)| (k.clone(), v.to_json())).collect()),
            "seen": Value::Object(self.seen.iter().map(|(k, v)| (k.clone(), json!(v))).collect()),
            "wait": Value::Object(self.wait.iter().map(|(k, v)| (k.clone(), json!(v))).collect()),
        })
    }

    fn from_json(name: &str, v: &Value) -> Result<Option<Rec>, Error> {
        // Python drops an entry whose `secs` and `seen` are not both objects
        let (Some(secs), Some(seen)) = (v.get("secs").and_then(Value::as_object), v.get("seen").and_then(Value::as_object)) else { return Ok(None) };
        let mut r = Rec::default();
        for (k, s) in secs {
            r.secs.insert(k.clone(), SecRec::from_json(k, s)?);
        }
        for (k, b) in seen {
            let lines = b.as_array().ok_or_else(|| Error::Other(format!("doc_track.json: {name:?} seen {k:?} is not a list")))?;
            r.seen.insert(k.clone(), lines.iter().map(|x| x.as_str().map(String::from).ok_or_else(|| Error::Other(format!("doc_track.json: {name:?} seen {k:?} holds a non-text line")))).collect::<Result<_, _>>()?);
        }
        if let Some(w) = v.get("wait").and_then(Value::as_object) {
            for (k, t) in w {
                r.wait.insert(k.clone(), t.as_f64().ok_or_else(|| Error::Other(format!("doc_track.json: {name:?} wait {k:?} is not a number")))?);
            }
        }
        Ok(Some(r))
    }
}

/// One section row of the page's view: where it is, when it changed, whether the reader has not seen it.
pub struct Viewed {
    pub rows: Vec<Value>,
    pub chg: Vec<usize>,
}

struct Inner {
    vers: HashMap<String, u64>,
    data: BTreeMap<String, Rec>,
}

pub struct DocTrack {
    path: PathBuf,
    inner: Mutex<Inner>,
}

/// `{section key: (problem count, first three problems)}` for each agent heading.
pub type Visual = BTreeMap<String, (usize, Vec<String>)>;

impl DocTrack {
    pub fn load(state: &Path) -> Result<DocTrack, Error> {
        let path = state.join("doc_track.json");
        let mut data = BTreeMap::new();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                // a file that is not an object starts the tracking again, and a project record of the wrong shape is dropped: each is named
                // and counted (Python kept the records it could read), so the dashboard still starts
                let damaged = |why: String| {
                    fallback::used("doc_track.json", why, "no earlier tracking for the damaged part (its sections show as new)");
                };
                match serde_json::from_str::<Value>(&crate::core::pyjson::encode_nonfinite(&text)) {
                    Err(e) => damaged(format!("{} is not JSON: {e}", path.display())),
                    Ok(Value::Object(o)) => {
                        for (n, r) in &o {
                            match Rec::from_json(n, r) {
                                Ok(Some(rec)) => {
                                    data.insert(n.clone(), rec);
                                }
                                Ok(None) => {}
                                Err(e) => damaged(e.to_string()),
                            }
                        }
                    }
                    Ok(_) => damaged(format!("{} is not an object", path.display())),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("read", &path, e)),
        }
        Ok(DocTrack { path, inner: Mutex::new(Inner { vers: HashMap::new(), data }) })
    }

    pub fn version(&self, name: &str) -> u64 {
        // fallback: a project never changed has version 0
        *self.inner.lock().expect("track lock").vers.get(name).unwrap_or(&0)
    }

    /// Every Waiting item id the files hold now, all projects.
    pub fn wait_ids(&self) -> BTreeSet<String> {
        self.inner.lock().expect("track lock").data.values().flat_map(|r| r.wait.keys().cloned()).collect()
    }

    pub fn known(&self) -> Vec<String> {
        self.inner.lock().expect("track lock").data.keys().cloned().collect()
    }

    fn save(&self, g: &mut Inner, name: &str) {
        *g.vers.entry(name.to_string()).or_insert(0) += 1;
        let v = Value::Object(g.data.iter().map(|(k, r)| (k.clone(), r.to_json())).collect());
        // a failed save is named and counted, and the tracking goes on in memory, as Python (it printed and went on)
        if let Err(e) = persist(&self.path, &dumps_indent1(&v), Mode::Secret) {
            fallback::used("doc_track save", e, "the tracking in memory only");
        }
    }

    /// Forget the projects named in `gone` (their folder no longer exists).
    pub fn prune(&self, gone: &[String]) -> Vec<String> {
        let mut g = self.inner.lock().expect("track lock");
        let drop: Vec<String> = gone.iter().filter(|n| g.data.contains_key(*n)).cloned().collect();
        for n in &drop {
            g.data.remove(n);
        }
        if let Some(n) = drop.first() {
            let n = n.clone();
            self.save(&mut g, &n);
        }
        drop
    }

    /// Called when a new version of the file was read.
    pub fn update(&self, name: &str, d: Option<&Path>, text: &str, mtime: f64, now: f64) {
        let l = doc_lines(text);
        let secs = doc_sections(&l);
        let known = self.inner.lock().expect("track lock").data.contains_key(name);
        if !known {
            let bt = d.and_then(|d| doc_blame_times(d, mtime));
            let mut rec = Rec { wait: doc_waiting(name, &l, &secs).iter().map(|w| (w["id"].as_str().expect("id is text").to_string(), mtime)).collect(), ..Rec::default() };
            for s in &secs {
                let t = match &bt {
                    // fallback: a line git did not list is dated by the file time, as Python
                    Some(bt) => (s.line..s.end).map(|i| *bt.get(&i).unwrap_or(&mtime)).fold(f64::MIN, f64::max),
                    None => mtime,
                };
                rec.secs.insert(s.key.clone(), SecRec { h: s.h.clone(), t, hn: Some(s.hn.clone()), tt: Some(t), g: None });
                rec.seen.insert(s.key.clone(), doc_body(&l, s));
            }
            let mut g = self.inner.lock().expect("track lock");
            if !g.data.contains_key(name) {
                g.data.insert(name.to_string(), rec);
                self.save(&mut g, name);
                return;
            }
        }
        let old = self.inner.lock().expect("track lock").data[name].secs.values().any(|v| v.hn.is_none());
        // records saved before `tt` existed: seed it from git blame once (outside the lock), so a Now-line edit made before is counted
        let bt = if old { d.and_then(|d| doc_blame_times(d, mtime)) } else { None };
        let mut g = self.inner.lock().expect("track lock");
        let rec = g.data.get(name).expect("the record exists").clone();
        let mut seen = rec.seen.clone();
        let cur: BTreeSet<&str> = secs.iter().map(|s| s.key.as_str()).collect();
        // sections no longer in the file keep their record a while (`g`: when they went), so one that comes back is not news again, and
        // a renamed heading takes over the record of the gone one with the same body
        let mut gone: BTreeMap<String, SecRec> = rec.secs.iter().filter(|(k, _)| !cur.contains(k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut new_secs: BTreeMap<String, SecRec> = BTreeMap::new();
        for s in &secs {
            let mut was = rec.secs.get(&s.key).cloned();
            if was.is_none() {
                if let Some(k0) = gone.iter().find(|(_, v)| v.h == s.h).map(|(k, _)| k.clone()) {
                    was = gone.remove(&k0);
                    if let Some(b) = seen.remove(&k0) {
                        seen.insert(s.key.clone(), b);
                    }
                }
            }
            // t: the last change that is news (the Now line left out); tt: the last change of any line, Now line included
            let same = was.as_ref().is_some_and(|w| w.h == s.h);
            let t = if same { was.as_ref().expect("same implies was").t } else { now };
            let mut tt = match &was {
                Some(w) if same => {
                    if w.hn.as_deref().is_none_or(|x| x == s.hn) {
                        // fallback: a record from before tt existed uses its t, as Python
                        w.tt.unwrap_or(w.t)
                    } else {
                        now
                    }
                }
                _ => now,
            };
            if let (Some(w), Some(bt)) = (&was, &bt) {
                if w.hn.is_none() {
                    // fallback: a line git did not list counts as time 0, as Python
                    tt = (s.line..s.end).map(|i| *bt.get(&i).unwrap_or(&0.0)).fold(tt, f64::max);
                }
            }
            new_secs.insert(s.key.clone(), SecRec { h: s.h.clone(), t, hn: Some(s.hn.clone()), tt: Some(tt), g: None });
        }
        // fallback: a gone section with no stamp counts as gone now, as Python
        let mut keep: Vec<&String> = gone.iter().filter(|(_, v)| now - v.g.unwrap_or(now) < GONE_KEEP.0).map(|(k, _)| k).collect();
        // fallback: a gone section with no stamp counts as gone now, as Python
        keep.sort_by(|a, b| gone[*b].g.unwrap_or(now).total_cmp(&gone[*a].g.unwrap_or(now)));
        for k in keep.into_iter().take(GONE_KEEP.1) {
            let v = &gone[k];
            // fallback: a gone section with no stamp counts as gone now, as Python
            new_secs.insert(k.clone(), SecRec { g: Some(v.g.unwrap_or(now)), ..v.clone() });
        }
        let new_seen: BTreeMap<String, Vec<String>> = seen.into_iter().filter(|(k, _)| new_secs.contains_key(k)).collect();
        let wait: BTreeMap<String, f64> = doc_waiting(name, &l, &secs).iter().map(|w| {
            let id = w["id"].as_str().expect("id is text");
            // fallback: an item new to the tracker is first seen now, as Python
            (id.to_string(), *rec.wait.get(id).unwrap_or(&now))
        }).collect();
        if new_secs != rec.secs || new_seen != rec.seen || wait != rec.wait {
            let r = g.data.get_mut(name).expect("the record exists");
            (r.secs, r.seen, r.wait) = (new_secs, new_seen, wait);
            self.save(&mut g, name);
        }
    }

    /// `doc_waiting` with `project_label` and `t` (when each item was first seen; 0 for one the tracker has not read yet); items the
    /// user ticked off are left out.
    pub fn waiting(&self, name: &str, label: &str, text: &str, done: &std::collections::HashSet<String>) -> Vec<Value> {
        // fallback: a project not tracked yet has no first-seen times
        let w = self.inner.lock().expect("track lock").data.get(name).map(|r| r.wait.clone()).unwrap_or_default();
        let l = doc_lines(text);
        doc_waiting(name, &l, &doc_sections(&l))
            .into_iter()
            .filter(|i| !done.contains(i["id"].as_str().expect("id is text")))
            .map(|mut i| {
                i.insert("project_label".into(), json!(label));
                let id = i["id"].as_str().expect("id is text").to_string();
                match w.get(&id) {
                    Some(t) => i.insert("t".into(), json!(t)),
                    None => i.insert("t".into(), json!(0)),
                };
                Value::Object(i)
            })
            .collect()
    }

    /// `want`: `{key: h}` (None = every section). The sections whose current hash is `h` count as read. Returns how many.
    pub fn mark_seen(&self, name: &str, text: &str, want: Option<&HashMap<String, String>>) -> usize {
        let l = doc_lines(text);
        let mut n = 0;
        let mut g = self.inner.lock().expect("track lock");
        // fallback: a project with no tracking record has no section changes to count
        let Some(rec) = g.data.get_mut(name) else { return 0 };
        let mut changed = false;
        for s in doc_sections(&l) {
            if want.is_some_and(|w| w.get(&s.key) != Some(&s.h)) {
                continue;
            }
            n += 1;
            let b = doc_body(&l, &s);
            if seen_body(rec.seen.get(&s.key)).as_ref() != Some(&b) {
                rec.seen.insert(s.key.clone(), b);
                changed = true;
            }
        }
        if changed {
            self.save(&mut g, name);
        }
        n
    }

    /// The rows of the page's section list in file order, and the sorted line numbers of the changed lines inside the sections that
    /// are new.
    pub fn view(&self, name: &str, text: &str, vis: &Visual) -> Viewed {
        let l = doc_lines(text);
        let (secs_rec, seen) = {
            let g = self.inner.lock().expect("track lock");
            match g.data.get(name) {
                Some(r) => (r.secs.clone(), r.seen.clone()),
                None => return Viewed { rows: vec![], chg: vec![] },
            }
        };
        let all = doc_sections(&l);
        // fallback: a section with no record has time 0, as Python
        let t_of = |k: &str| secs_rec.get(k).map_or(0.0, |v| v.t);
        // fallback: a section with no record has time 0, as Python
        let tt_of = |k: &str| secs_rec.get(k).map_or(0.0, |v| v.tt.unwrap_or(v.t));
        let mut rows = vec![];
        let mut chg: Vec<usize> = vec![];
        for s in &all {
            let body = doc_body(&l, s);
            let seen_b = seen_body(seen.get(&s.key));
            // the title's text and an empty heading are not shown
            let new = s.level > 1 && !body.is_empty() && seen_b.as_ref() != Some(&body);
            let mut row = Map::new();
            row.insert("key".into(), json!(s.key));
            row.insert("line".into(), json!(s.line));
            // a section with no record has time 0: a whole number, as Python's default
            row.insert("t".into(), if secs_rec.contains_key(&s.key) { json!(t_of(&s.key)) } else { json!(0) });
            row.insert("h".into(), json!(s.h));
            row.insert("new".into(), json!(new));
            let under = |x: &Section| x.key == s.key || x.key.starts_with(&format!("{} \u{203a} ", s.key));
            // fallback: the newest time of a section tree, none when it has no record
            let ts = all.iter().filter(|x| under(x)).map(|x| t_of(&x.key)).fold(None, |a: Option<f64>, v| Some(a.map_or(v, |a| a.max(v))));
            // fallback: the newest time of a section tree, none when it has no record
            row.insert("ts".into(), ts.map_or(json!(0), |v| json!(v)));
            if let Some(sid) = l[s.line + 1..s.end].iter().find_map(|x| session_marker(x)) {
                // the agent that owns this heading: the page marks it when the agent worked after tt
                row.insert("sid".into(), json!(sid));
                // fallback: the newest time of a section tree, none when it has no record
                let tt = all.iter().filter(|x| under(x)).map(|x| tt_of(&x.key)).fold(None, |a: Option<f64>, v| Some(a.map_or(v, |a| a.max(v))));
                // fallback: the newest time of a section tree, none when it has no record
                row.insert("tt".into(), tt.map_or(json!(0), |v| json!(v)));
            }
            if let Some((n, p)) = vis.get(&s.key) {
                row.insert("vn".into(), json!(n));
                row.insert("vp".into(), json!(p));
            }
            rows.push(Value::Object(row));
            if new {
                // fallback: a section never read has no seen lines
                let old: std::collections::HashSet<String> = seen_b.unwrap_or_default().iter().map(|x| x.trim().to_string()).collect();
                for (i, line) in l.iter().enumerate().take(s.end).skip(s.line + 1) {
                    let x = line.trim();
                    if !x.is_empty() && session_marker(line).is_none() && !is_now_line(line) && !old.contains(x) {
                        chg.push(i);
                    }
                }
            }
        }
        chg.sort_unstable();
        Viewed { rows, chg }
    }

    /// Time of the last change (any line, the Now line included) of a section, and the section's hash record, for the heading list of
    /// `who` (job.py `who_headings` reads `tt`, else `t`).
    pub fn section_time(&self, name: &str, key: &str) -> Option<f64> {
        let g = self.inner.lock().expect("track lock");
        // fallback: a record from before tt existed uses its t, as Python
        g.data.get(name).and_then(|r| r.secs.get(key)).map(|v| v.tt.unwrap_or(v.t))
    }

    /// A field of a section's record: `tt` or `t` (job.py `Chat._sec_t`); 0 for a section with no record.
    pub fn sec_t(&self, name: &str, key: &str, field: &str) -> f64 {
        let g = self.inner.lock().expect("track lock");
        match g.data.get(name).and_then(|r| r.secs.get(key)) {
            // fallback: a record from before tt existed uses its t, as Python
            Some(v) if field == "tt" => v.tt.unwrap_or(v.t),
            Some(v) => v.t,
            // fallback: a section with no record has time zero, as Python
            None => 0.0,
        }
    }
}

/// A stored read body, read as `doc_body` would make it today (bodies saved before the Now line was left out still have it).
fn seen_body(b: Option<&Vec<String>>) -> Option<Vec<String>> {
    b.map(|b| b.iter().filter(|x| !is_now_line(x)).cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;

    const T0: &str = "# P\n\n## A\n<!-- session: s1 -->\nNow: one\n\ntext a\n\n### Waiting on you\n\n- ask x\n";

    fn track(name: &str) -> (DocTrack, PathBuf) {
        let d = scratch(name);
        (DocTrack::load(&d).unwrap(), d)
    }

    #[test]
    fn a_first_look_marks_everything_seen_and_dates_by_mtime() {
        let (t, _d) = track("track-first");
        t.update("p", None, T0, 1000.0, 5000.0);
        let v = t.view("p", T0, &Visual::new());
        assert!(v.rows.iter().all(|r| r["new"] == false && r["t"].as_f64() == Some(1000.0)), "{:?}", v.rows);
        assert!(v.chg.is_empty());
        assert_eq!(t.wait_ids().len(), 1);
    }

    #[test]
    fn an_edited_section_is_new_until_marked_seen_and_a_now_line_edit_is_not_news() {
        let (t, _d) = track("track-edit");
        t.update("p", None, T0, 1000.0, 5000.0);
        // only the Now line changes: not news (`t` stays), but `tt` moves
        let t1 = T0.replace("Now: one", "Now: two");
        t.update("p", None, &t1, 1001.0, 6000.0);
        let v = t.view("p", &t1, &Visual::new());
        let a = &v.rows[1];
        assert_eq!((a["t"].as_f64(), a["tt"].as_f64(), a["new"].clone()), (Some(1000.0), Some(6000.0), json!(false)));
        // a body line changes: news, with its line number
        let t2 = t1.replace("text a", "text b");
        t.update("p", None, &t2, 1002.0, 7000.0);
        let v = t.view("p", &t2, &Visual::new());
        assert_eq!((v.rows[1]["t"].as_f64(), v.rows[1]["new"].clone(), v.chg.clone()), (Some(7000.0), json!(true), vec![6]));
        // the reader marks the section seen with its current hash
        let want: HashMap<String, String> = [("P \u{203a} A".to_string(), v.rows[1]["h"].as_str().unwrap().to_string())].into();
        assert_eq!(t.mark_seen("p", &t2, Some(&want)), 1);
        assert_eq!(t.view("p", &t2, &Visual::new()).rows[1]["new"], false);
        // a hash that is not the current one marks nothing
        let stale: HashMap<String, String> = [("P \u{203a} A".to_string(), "0000".to_string())].into();
        assert_eq!(t.mark_seen("p", &t2, Some(&stale)), 0);
    }

    #[test]
    fn a_renamed_heading_keeps_the_record_of_the_gone_one_and_a_gone_section_is_kept() {
        let (t, d) = track("track-rename");
        t.update("p", None, T0, 1000.0, 5000.0);
        let t1 = T0.replace("## A", "## B");
        t.update("p", None, &t1, 1001.0, 9000.0);
        let v = t.view("p", &t1, &Visual::new());
        // the section under the renamed heading has the same body hash, so it takes over the old record and its time stays
        assert_eq!(v.rows[1]["key"], "P \u{203a} B");
        assert_eq!(v.rows[1]["t"].as_f64(), Some(1000.0));
        // a section that is simply removed keeps its record, marked with the time it went
        let t2 = t1.split("### Waiting on you").next().unwrap().to_string();
        t.update("p", None, &t2, 1002.0, 9500.0);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(d.join("doc_track.json")).unwrap()).unwrap();
        let gone = &saved["p"]["secs"]["P \u{203a} B \u{203a} Waiting on you"];
        assert_eq!(gone["g"].as_f64(), Some(9500.0));
        // it comes back (a move made as two edits): not news again
        t.update("p", None, &t1, 1003.0, 9600.0);
        let v = t.view("p", &t1, &Visual::new());
        assert_eq!(v.rows[2]["t"].as_f64(), Some(1000.0));
        // the state file is what Python reads back
        let t3 = DocTrack::load(&d).unwrap();
        assert_eq!(t3.wait_ids(), t.wait_ids());
    }

    #[test]
    fn done_taps_are_kept_in_order_pruned_and_the_oldest_dropped() {
        let d = scratch("track-done");
        let w = WaitingDone::new(&d);
        assert!(w.ids().unwrap().is_empty());
        w.add("a").unwrap();
        w.add("b").unwrap();
        w.add("a").unwrap();
        assert_eq!(w.read().unwrap(), ["b", "a"]);
        assert_eq!(w.ids().unwrap().len(), 2);
        w.prune(&["a".to_string()].into_iter().collect()).unwrap();
        assert_eq!(w.read().unwrap(), ["a"]);
        for i in 0..600 {
            w.add(&format!("{i:012}")).unwrap();
        }
        assert_eq!(w.read().unwrap().len(), 500);
        assert_eq!(w.read().unwrap()[499], "000000000599");
    }

    #[test]
    fn a_damaged_done_file_reads_as_no_ids_and_the_next_tap_rewrites_it() {
        // job.py `_wd_read` read a file that was empty or the wrong shape as []; `waiting_done_add` then wrote the list afresh
        for (i, bad) in ["", "not json", "{\"ids\": 3}", "[]"].into_iter().enumerate() {
            let d = scratch(&format!("track-done-bad-{i}"));
            let w = WaitingDone::new(&d);
            std::fs::write(d.join("waiting_done.json"), bad).unwrap();
            let before = fallback::count();
            assert!(w.ids().unwrap().is_empty(), "{bad:?}");
            assert!(fallback::count() > before, "the damage is counted: {bad:?}");
            w.add("x").unwrap();
            assert_eq!(w.read().unwrap(), ["x"], "{bad:?}");
        }
    }

    #[test]
    fn a_damaged_tracking_record_is_dropped_and_the_good_ones_load() {
        let d = scratch("track-bad");
        std::fs::write(d.join("doc_track.json"), "{\"bad\": {\"secs\": {\"k\": {\"h\": 3}}, \"seen\": {}}, \"good\": {\"secs\": {\"k\": {\"h\": \"x\", \"t\": 5}}, \"seen\": {}}}").unwrap();
        let before = fallback::count();
        let t = DocTrack::load(&d).unwrap();
        assert!(fallback::count() > before);
        assert_eq!(t.section_time("good", "k"), Some(5.0));
        assert_eq!(t.section_time("bad", "k"), None);
    }
}
