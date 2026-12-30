//! Where the plan went: estimated use per project and session (job.py `usage_breakdown`, `UsageBreakdown`).
//!
//! Claude Code writes every assistant message's token counts and model to its session files. Weighting each message's tokens by API
//! list prices gives an estimate of how much of the plan each project and session used: the plan meters use in its own units, so the page
//! shows shares of this PC's estimated use, never plan percent.

use super::ledger::{Ledger, Msg, Sess, BG_SID};
use super::poll::row_json;
use super::projects::Projects;
use super::usage_text::{plan_windows, Reading};
use super::util::{py_round, py_sum, rounded_sum_value};
use crate::web::assets::sha1_hex;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

/// Projects shown by name; the rest are one "Other projects" bar.
pub const TOKEN_TOP: usize = 6;
/// Sessions shown by name inside a project bar.
pub const TOKEN_TOP_SESS: usize = 4;
/// The refreshed answer is kept this long (and the ledger is read again no sooner), seconds.
pub const TOKEN_REFRESH_S: f64 = 60.0;

/// US dollars per million tokens: (input, output, 5-minute cache write, 1-hour cache write, cache read). Anthropic's API price list as
/// the claude-api skill gave it (cached 2026-11-03); job.py `TOKEN_PRICES`. Fast mode costs 2x.
const PRICES: [(&str, [f64; 5]); 4] = [
    ("claude-fable-5-2", [8.0, 40.0, 10.0, 16.0, 0.20]),
    ("claude-opus-5-5", [4.0, 20.0, 5.0, 8.0, 0.20]),
    ("claude-sonnet-5-5", [2.0, 10.0, 2.5, 4.0, 0.10]),
    ("claude-haiku-5-5", [0.10, 0.50, 0.125, 0.20, 0.01]),
];
/// A model not listed is weighed with this row and named in the answer's `unknown_models`.
const PRICE_FALLBACK: &str = "claude-opus-5-5";

/// `(prices, known)` for a model id; a dated or `[1m]` id finds its base row; an unknown model gets the Opus 5.5 row and false.
pub fn price_row(model: &str) -> ([f64; 5], bool) {
    let m = model.split('[').next().expect("a split has a first piece").trim().to_lowercase();
    if m.starts_with(&format!("{}/", crate::agents::provider::LOCAL)) {
        return ([0.0; 5], true); // a local model (`job agent`) costs no plan share; its tokens still count
    }
    static DATE_END: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let undated = DATE_END.get_or_init(|| Regex::new(r"-[0-9]{8}$").expect("pattern is valid")).replace(&m, "").into_owned();
    for k in [m.as_str(), undated.as_str()] {
        if let Some((_, p)) = PRICES.iter().find(|(n, _)| *n == k) {
            return (*p, true);
        }
    }
    // fallback: an unlisted model is weighed with the Opus 5.5 prices and named in `unknown_models`, as Python does
    (PRICES.iter().find(|(n, _)| *n == PRICE_FALLBACK).expect("the fallback row exists").1, false)
}

/// Estimated API-price weight (US dollars) of one message, and whether its model is priced.
pub fn usage_weight(m: &Msg) -> (f64, bool) {
    let (p, known) = price_row(&m.model);
    let w = (m.v[0] as f64 * p[0] + m.v[1] as f64 * p[1] + m.v[2] as f64 * p[2] + m.v[3] as f64 * p[3] + m.v[4] as f64 * p[4]) / 1e6;
    (w * if m.fast != 0 { 2.0 } else { 1.0 }, known)
}

fn share(x: f64, tot: f64) -> f64 {
    if tot > 0.0 { py_round(x / tot, 4) } else { 0.0 }
}

/// Keys from the largest weight down (equal weights by their text): the first `top`, and the rest (all of them if only one would be
/// left).
fn ranked<K: Clone>(by: &[(K, f64)], text: impl Fn(&K) -> String, top: usize) -> (Vec<K>, Vec<K>) {
    let mut order: Vec<&(K, f64)> = by.iter().collect();
    order.sort_by(|a, b| (-a.1).partial_cmp(&(-b.1)).expect("weights are numbers").then_with(|| text(&a.0).cmp(&text(&b.0))));
    let keys: Vec<K> = order.into_iter().map(|(k, _)| k.clone()).collect();
    if keys.len() <= top + 1 {
        (keys, vec![])
    } else {
        (keys[..top].to_vec(), keys[top..].to_vec())
    }
}

type Proj = Option<String>;

struct Kit<'a> {
    projects: &'a Projects,
    sess: &'a IndexMap<String, Sess>,
    names: &'a HashMap<String, Option<String>>,
    homes: &'a HashMap<String, Vec<String>>,
    pcache: HashMap<String, Proj>,
    tcache: HashMap<String, String>,
    home_name: String,
}

impl Kit<'_> {
    /// The project a session worked for: its heading in a correspondence.md, else the project its tools touched most, else its start
    /// folder (not a bare Code/home folder); None if none. Worktrees count for their main project.
    fn proj(&mut self, sid: &str) -> Result<Proj, String> {
        if let Some(p) = self.pcache.get(sid) {
            return Ok(p.clone());
        }
        let p = self.proj_of(sid)?;
        self.pcache.insert(sid.to_string(), p.clone());
        Ok(p)
    }

    fn proj_of(&self, sid: &str) -> Result<Proj, String> {
        if sid == BG_SID {
            return Ok(Some(BG_SID.into()));
        }
        let empty = Sess::default();
        let s = match self.sess.get(sid) {
            Some(s) => s,
            None => &empty,
        };
        let mut pc: Vec<(String, i64)> = vec![];
        for (p, n) in &s.p {
            let m = self.projects.main_project(p)?;
            match pc.iter_mut().find(|(k, _)| *k == m) {
                Some(e) => e.1 += n,
                None => pc.push((m, *n)),
            }
        }
        let count = |p: &str| match pc.iter().find(|(k, _)| k == p) {
            Some((_, n)) => *n,
            // fallback: a project with no sessions in the table counts zero, as Python's dict get
            None => 0,
        };
        let mut h: Vec<String> = vec![];
        if let Some(list) = self.homes.get(sid) {
            for p in list {
                h.push(self.projects.main_project(p)?);
            }
        }
        if !h.is_empty() {
            let mut best = &h[0];
            for p in &h[1..] {
                if count(p) > count(best) {
                    best = p;
                }
            }
            return Ok(Some(best.clone()));
        }
        if !pc.is_empty() {
            let mut best = &pc[0];
            for e in &pc[1..] {
                if e.1 > best.1 {
                    best = e;
                }
            }
            return Ok(Some(best.0.clone()));
        }
        let cwd = match &s.cwd {
            Some(c) => c.replace('\\', "/"),
            // fallback: a session with no working folder has an empty one, as Python
            None => String::new(),
        };
        let name = cwd.trim_end_matches('/').rsplit('/').next().expect("a split has a last piece").to_string();
        static DATED: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let dated = DATED.get_or_init(|| Regex::new(r"[0-9]{4}[-_][0-9]{2}[-_][0-9]{2}").expect("pattern is valid"));
        if !name.is_empty() && ![self.home_name.as_str(), "Code", "Desktop", "workstation-qm"].contains(&name.as_str()) && !dated.is_match(&name) {
            return Ok(Some(self.projects.main_project(&name)?));
        }
        Ok(None)
    }

    fn label(&self, p: &Proj) -> Result<Value, String> {
        match p {
            Some(p) if p == BG_SID => Ok(json!("Workstation background calls")),
            Some(p) => Ok(match self.projects.project_label(p)? {
                Some(l) => Value::from(l),
                None => Value::Null,
            }),
            None => Ok(json!("No single project")),
        }
    }

    fn title(&mut self, sid: &str) -> String {
        if let Some(t) = self.tcache.get(sid) {
            return t.clone();
        }
        let s = self.sess.get(sid);
        static HEX8: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let hex8 = HEX8.get_or_init(|| Regex::new(r"^[0-9a-f]{8}$").expect("pattern is valid"));
        let named = match self.names.get(sid) {
            Some(Some(n)) if !n.is_empty() && !hex8.is_match(n) => Some(n.clone()),
            // fallback: a session with no usable title has no name, as Python
            _ => None,
        };
        let t = if sid == BG_SID {
            "Plan usage checks".to_string()
        } else if let Some(n) = named {
            n
        } else if let Some(c) = s.and_then(|s| s.ct.clone()).filter(|c| !c.is_empty()) {
            c
        } else if let Some(a) = s.and_then(|s| s.an.clone()).filter(|a| !a.is_empty()) {
            a
        } else {
            format!("Untitled session {}", sid.chars().take(8).collect::<String>())
        };
        self.tcache.insert(sid.to_string(), t.clone());
        t
    }

    /// Shares of the series' own total per project per bin: the top `TOKEN_TOP` then "Other projects".
    fn series(&mut self, rows: &[&(f64, String, f64)], t0: f64, step: f64, n: usize) -> Result<Value, String> {
        let mut cells: Vec<(Proj, Vec<f64>)> = vec![];
        for (t, sid, wt) in rows.iter().map(|r| (r.0, &r.1, r.2)) {
            let i = ((t - t0) / step).floor();
            if i >= 0.0 && (i as usize) < n {
                let p = self.proj(sid)?;
                let at = match cells.iter().position(|(k, _)| *k == p) {
                    Some(at) => at,
                    None => {
                        cells.push((p, vec![0.0; n]));
                        cells.len() - 1
                    }
                };
                cells[at].1[i as usize] += wt;
            }
        }
        let tot = py_sum(cells.iter().map(|(_, v)| py_sum(v.iter().copied())));
        let by: Vec<(Proj, f64)> = cells.iter().map(|(k, v)| (k.clone(), py_sum(v.iter().copied()))).collect();
        let (top, rest) = ranked(&by, py_none_str, TOKEN_TOP);
        let vals = |p: &Proj| cells.iter().find(|(k, _)| k == p).expect("a ranked project has cells").1.clone();
        let mut out = vec![];
        for p in &top {
            out.push(json!({"key": key_text(p), "label": self.label(p)?, "vals": vals(p).iter().map(|x| share(*x, tot)).collect::<Vec<_>>()}));
        }
        if !rest.is_empty() {
            let v: Vec<f64> = (0..n).map(|i| share(py_sum(rest.iter().map(|k| vals(k)[i])), tot)).collect();
            out.push(json!({"key": "*other", "label": format!("Other projects ({})", rest.len()), "vals": v}));
        }
        Ok(json!({"t0": t0, "step": 3600, "n": n, "rows": out}))
    }
}

/// A project's `key` in the answer: the name, empty for no project (Python's `p or ""`).
fn key_text(p: &Proj) -> String {
    match p {
        Some(s) => s.clone(),
        // fallback: an absent text shows as empty, as Python
        None => String::new(),
    }
}

/// `str(k)` of a project key, as Python sorts them: None is "None".
fn py_none_str(k: &Proj) -> String {
    match k {
        Some(s) => s.clone(),
        None => "None".into(),
    }
}

/// What `usage_breakdown` sums.
#[derive(Clone, Copy)]
pub struct Basis<'a> {
    pub msgs: &'a IndexMap<String, Msg>,
    pub sess: &'a IndexMap<String, Sess>,
    pub plan: Option<&'a Value>,
    pub names: &'a HashMap<String, Option<String>>,
    pub homes: &'a HashMap<String, Vec<String>>,
    pub now: f64,
    pub projects: &'a Projects,
    /// The user's home folder name: a session started there belongs to no project.
    pub home_name: &'a str,
}

/// The sheet's numbers. `msgs`, `sess`: the ledger; `plan`: the plan-usage snapshot; `names`: session id -> title from the agents list;
/// `homes`: session id -> projects from correspondence.md headings. For each plan window: the window's total weight, projects (top
/// `TOKEN_TOP`, then "other") each with its sessions, every figure a share of this PC's estimated use in that window; and a series by
/// project (5 hours: per hour over the last 24 h; week: per hour from the plan week's start, which the page adds up into days).
pub fn usage_breakdown(b: &Basis) -> Result<Value, String> {
    let Basis { msgs, sess, plan, names, homes, now, projects, home_name } = *b;
    let mut kit = Kit { projects, sess, names, homes, pcache: HashMap::new(), tcache: HashMap::new(), home_name: home_name.to_string() };
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    let mut rows: Vec<(f64, String, f64)> = vec![];
    for m in msgs.values() {
        let (wt, known) = usage_weight(m);
        if !known {
            unknown.insert(m.model.clone());
        }
        rows.push((m.t, m.sid.clone(), wt));
    }
    let reset = |k: &str| plan.and_then(|p| p[k]["resets"].as_f64());
    let (five, week) = plan_windows(reset("five_hour"), reset("week"), now);
    let mut windows = Map::new();
    for (key, w) in [("five_hour", five), ("week", week)] {
        let (a, b) = (w.start, w.end);
        let inw: Vec<&(f64, String, f64)> = rows.iter().filter(|x| a <= x.0 && x.0 <= b).collect();
        let wts: Vec<f64> = inw.iter().map(|x| x.2).collect();
        let tot = py_sum(wts.iter().copied());
        // project -> session title -> weight, in the order first seen; (project, title) -> the first session id seen with it
        let mut by: Vec<(Proj, Vec<(String, f64)>)> = vec![];
        let mut first: HashMap<(Proj, String), String> = HashMap::new();
        for (_, sid, wt) in inw.iter().map(|r| (r.0, &r.1, r.2)) {
            let (p, ti) = (kit.proj(sid)?, kit.title(sid));
            let at = match by.iter().position(|(k, _)| *k == p) {
                Some(at) => at,
                None => {
                    by.push((p.clone(), vec![]));
                    by.len() - 1
                }
            };
            match by[at].1.iter_mut().find(|(t, _)| *t == ti) {
                Some(e) => e.1 += wt,
                None => by[at].1.push((ti.clone(), wt)),
            }
            first.entry((p, ti)).or_insert_with(|| sid.clone());
        }
        let ptot: Vec<(Proj, f64)> = by.iter().map(|(p, c)| (p.clone(), py_sum(c.iter().map(|x| x.1)))).collect();
        let weight = |p: &Proj| ptot.iter().find(|(k, _)| k == p).expect("every project has a total").1;
        let (top, rest) = ranked(&ptot, py_none_str, TOKEN_TOP);
        let mut projects_json = vec![];
        for p in &top {
            let sessions = &by.iter().find(|(k, _)| k == p).expect("project").1;
            let (st, srest) = ranked(sessions, |t| t.clone(), TOKEN_TOP_SESS);
            let w_of = |t: &String| sessions.iter().find(|(k, _)| k == t).expect("session title").1;
            projects_json.push(json!({
                "key": key_text(p), "label": kit.label(p)?, "share": share(weight(p), tot), "n": sessions.len(),
                "sessions": st.iter().map(|s| json!({"id": first[&(p.clone(), s.clone())], "title": s, "share": share(w_of(s), tot)})).collect::<Vec<_>>(),
                "rest": share(py_sum(srest.iter().map(&w_of)), tot), "n_rest": srest.len(),
            }));
        }
        let other = if rest.is_empty() { Value::Null } else { json!({"share": share(py_sum(rest.iter().map(&weight)), tot), "n": rest.len()}) };
        let series = if key == "five_hour" {
            let t0 = (now / 3600.0).floor() * 3600.0 - 23.0 * 3600.0; // local hours (whole-hour time zones)
            let recent: Vec<&(f64, String, f64)> = rows.iter().filter(|x| x.0 >= t0).collect();
            kit.series(&recent, t0, 3600.0, 24)?
        } else {
            // hourly here too: the page adds the hours up into local calendar days (it knows the viewer's time zone)
            let t0 = (a / 3600.0).floor() * 3600.0;
            kit.series(&inw, t0, 3600.0, (((now - t0) / 3600.0).ceil() as i64).max(1) as usize)?
        };
        windows.insert(
            key.into(),
            json!({"start": py_round(a, 1), "end": py_round(b, 1), "exact": w.exact, "total": rounded_sum_value(&wts, 4), "n": inw.len(),
                   "projects": projects_json, "other": other, "series": series}),
        );
    }
    Ok(json!({"t": py_round(now, 1), "windows": windows, "unknown_models": unknown.into_iter().collect::<Vec<_>>(), "msgs": msgs.len()}))
}

/// What the answer needs besides the ledger, at the time of a refresh.
pub struct BreakdownCtx {
    pub plan: Option<Value>,
    pub history: Vec<Reading>,
    pub names: HashMap<String, Option<String>>,
    pub homes: HashMap<String, Vec<String>>,
    /// `(path, cause)` of each project folder the session homes could not read.
    pub homes_skipped: Vec<(String, String)>,
}

pub type CtxFn = Arc<dyn Fn() -> Result<BreakdownCtx, String> + Send + Sync>;

struct State {
    body: Option<Vec<u8>>,
    etag: Option<String>,
    t: Option<f64>,
    running: bool,
    error: Option<String>,
    /// When the last good refresh finished (the body above is from then).
    ok_t: Option<f64>,
}

/// `GET /api/usage-breakdown`: the ledger refreshed and summed on its own thread, at most every `ttl` seconds and only when the page asks
/// (the sheet is open). `get` never waits and returns `(etag, body)`; the first answers say `ready: false` with the read progress.
pub struct Breakdown {
    ledger: Arc<Mutex<Ledger>>,
    progress: Arc<Mutex<Option<[u64; 2]>>>,
    projects: Arc<Projects>,
    home_name: String,
    ttl: f64,
    clock: super::Clock,
    now: super::Clock,
    st: Mutex<State>,
}

fn etag_of(text: &str) -> String {
    sha1_hex(&[text.as_bytes()])[..16].to_string()
}

impl Breakdown {
    /// `clock` is a steady clock for the refresh interval, `now` the wall clock.
    pub fn new(ledger: Ledger, projects: Arc<Projects>, home_name: &str, clock: super::Clock, now: super::Clock) -> Breakdown {
        let progress = Arc::clone(&ledger.progress);
        Breakdown { ledger: Arc::new(Mutex::new(ledger)), progress, projects, home_name: home_name.into(), ttl: TOKEN_REFRESH_S, clock, now, st: Mutex::new(State { body: None, etag: None, t: None, running: false, error: None, ok_t: None }) }
    }

    /// One refresh, here and now (the thread of `get` runs this).
    pub fn run(&self, ctx: &CtxFn) {
        let done = (|| -> Result<(String, Vec<u8>), String> {
            let (msgs, sess, stats, skipped) = {
                let mut l = self.ledger.lock().expect("ledger lock");
                l.refresh();
                (l.msgs.clone(), l.sess.clone(), l.stats.clone(), l.skipped.clone())
            };
            let c = ctx()?;
            let t0 = std::time::Instant::now();
            let basis = Basis { msgs: &msgs, sess: &sess, plan: c.plan.as_ref(), names: &c.names, homes: &c.homes, now: (self.now)(), projects: &self.projects, home_name: &self.home_name };
            let mut d = usage_breakdown(&basis)?;
            let o = d.as_object_mut().expect("a breakdown is an object");
            let sum_ms = py_round(t0.elapsed().as_secs_f64() * 1000.0, 1);
            o.insert("ready".into(), json!(true));
            // inputs that could not be read: named, so a total that leaves them out says so
            let named = |v: &[(String, String)], k: &str| v.iter().map(|(p, e)| json!({k: p, "error": e})).collect::<Vec<_>>();
            // (the keys exist only when something was skipped: Python's body has neither)
            if !skipped.is_empty() {
                o.insert("skipped".into(), json!(named(&skipped, "file")));
            }
            if !c.homes_skipped.is_empty() {
                o.insert("homes_skipped".into(), json!(named(&c.homes_skipped, "path")));
            }
            o.insert("plan".into(), match &c.plan {
                Some(p) => p.clone(),
                None => Value::Null,
            });
            o.insert("history".into(), Value::Array(c.history.iter().map(row_json).collect()));
            o.insert("perf".into(), json!({"refresh_ms": stats.refresh_ms, "read_mb": stats.read_mb, "files": stats.files, "sum_ms": sum_ms}));
            let body = serde_json::to_vec(&d).map_err(|e| e.to_string())?;
            // "now" alone is no change
            let mut same = d.clone();
            let so = same.as_object_mut().expect("an object");
            so.insert("t".into(), Value::Null);
            so.insert("perf".into(), Value::Null);
            for w in so["windows"].as_object_mut().expect("windows").values_mut() {
                w["end"] = Value::Null;
            }
            Ok((etag_of(&same.to_string()), body))
        })();
        let mut st = self.st.lock().expect("breakdown lock");
        match done {
            Ok((etag, body)) => (st.body, st.etag, st.error, st.ok_t) = (Some(body), Some(etag), None, Some((self.now)())), // the last good answer stays on a failure
            Err(e) => {
                eprintln!("usage breakdown: {e}");
                st.error = Some(if e.is_empty() { "Error".into() } else { e });
            }
        }
        st.running = false;
    }

    /// The answer now: the last one, and a refresh started on its own thread when it is due.
    pub fn get(self: &Arc<Self>, ctx: CtxFn) -> (String, Vec<u8>) {
        let mut st = self.st.lock().expect("breakdown lock");
        let now = (self.clock)();
        if st.t.is_none_or(|t| now - t >= self.ttl) && !st.running {
            st.t = Some(now);
            st.running = true;
            let me = Arc::clone(self);
            if let Err(e) = std::thread::Builder::new().name("usage-breakdown".into()).spawn(move || me.run(&ctx)) {
                st.running = false;
                st.error = Some(format!("cannot start a thread: {e}"));
            }
        }
        if let (Some(b), Some(t)) = (&st.body, &st.etag) {
            // a refresh that failed after a good one is told in the body, so the sheet can say its numbers are old (Python serves the old
            // body as if it were new, job.py 11668): the cause and when the numbers were made
            if let Some(e) = &st.error {
                let mut d: Value = serde_json::from_slice(b).expect("the stored body is JSON");
                d["error"] = json!(e);
                d["stale_since"] = json!(st.ok_t);
                let text = d.to_string();
                return (etag_of(&format!("{t}\0{text}")), text.into_bytes());
            }
            return (t.clone(), b.clone());
        }
        let progress = *self.progress.lock().expect("progress lock");
        let d = json!({"ready": false, "progress": progress, "error": st.error});
        let text = d.to_string();
        (etag_of(&text), text.into_bytes())
    }

    #[cfg(test)]
    pub fn ledger(&self) -> &Arc<Mutex<Ledger>> {
        &self.ledger
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{load, reference_home, same};
    use super::*;
    const NOW: f64 = 1_765_000_000.0;

    fn kit() -> Projects {
        let d = crate::core::testutil::scratch("plan-breakdown-projects");
        Projects::new(vec![d.join("Code")], d.join("opt"), None, &reference_home())
    }

    fn msgs_of(v: &Value) -> IndexMap<String, Msg> {
        v.as_object().unwrap().iter().map(|(k, m)| (k.clone(), Msg::from_json(m).unwrap())).collect()
    }

    fn sess_of(v: &Value) -> IndexMap<String, Sess> {
        v.as_object().unwrap().iter().map(|(k, s)| (k.clone(), Sess::from_json(s).unwrap())).collect()
    }

    fn strmap<T: Clone>(v: &Value, f: impl Fn(&Value) -> T) -> HashMap<String, T> {
        v.as_object().map_or_else(HashMap::new, |o| o.iter().map(|(k, x)| (k.clone(), f(x))).collect())
    }

    fn check(file: &str) {
        let c = load(file);
        let r = &c["result"];
        // the reference ledger, as the Python ledger saved it
        let (msgs, sess) = if c.get("msgs").is_some() { (msgs_of(&c["msgs"]), sess_of(&c["sess"])) } else { reference_ledger() };
        let names = strmap(&c["names"], |x| x.as_str().map(String::from));
        let homes = strmap(&c["homes"], |x| x.as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect());
        let plan = if c["plan"].is_null() { None } else { Some(&c["plan"]) };
        let projects = kit();
        let got = usage_breakdown(&Basis { msgs: &msgs, sess: &sess, plan, names: &names, homes: &homes, now: c["now"].as_f64().unwrap_or(NOW), projects: &projects, home_name: "h" }).unwrap();
        same(&got, r, file);
    }

    fn reference_ledger() -> (IndexMap<String, Msg>, IndexMap<String, Sess>) {
        let l = load("ledger.json");
        (msgs_of(&l["msgs"]), sess_of(&l["sess"]))
    }

    #[test]
    fn the_breakdown_equals_the_python_reference() {
        check("breakdown.json");
        check("breakdown_noplan.json");
        check("breakdown_big.json");
    }

    #[test]
    fn a_local_model_is_priced_at_nothing_and_counts_as_known() {
        assert_eq!(price_row("local/lfm2.5-1.2b-instruct"), ([0.0; 5], true));
    }

    #[test]
    fn prices_equal_the_python_reference() {
        for row in load("weights.json").as_array().unwrap() {
            let model = row[0].as_str().unwrap_or("");
            let (p, known) = price_row(model);
            assert_eq!(known, row[1].as_bool().unwrap(), "{model:?}");
            assert_eq!(p.to_vec(), row[2].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect::<Vec<_>>(), "{model:?}");
            let m = |fast| Msg { t: NOW, sid: "s".into(), model: model.into(), v: [1000, 2000, 3000, 4000, 5000], fast };
            assert_eq!(usage_weight(&m(0)).0, row[3].as_f64().unwrap(), "{model:?}");
            assert_eq!(usage_weight(&m(1)).0, row[4].as_f64().unwrap(), "{model:?} fast");
        }
    }

    #[test]
    fn the_answer_is_built_off_the_request_thread_and_kept() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let d = crate::core::testutil::scratch("plan-breakdown-get");
        let t = crate::core::testutil::scratch("plan-breakdown-get-empty");
        let ledger = Ledger::new(d.join("l.json"), vec![t.clone()], Arc::new(|| NOW), jiff::tz::TimeZone::UTC, Arc::new(kit()));
        let steady = Arc::new(Mutex::new(0.0f64));
        let s2 = Arc::clone(&steady);
        let b = Arc::new(Breakdown::new(ledger, Arc::new(kit()), "h", Arc::new(move || *s2.lock().unwrap()), Arc::new(|| NOW)));
        let asked = Arc::new(AtomicU64::new(0));
        let a2 = Arc::clone(&asked);
        let ctx: CtxFn = Arc::new(move || {
            a2.fetch_add(1, Ordering::SeqCst);
            Ok(BreakdownCtx { plan: None, history: vec![], names: HashMap::new(), homes: HashMap::new(), homes_skipped: vec![] })
        });
        let (tag0, body0) = b.get(ctx.clone());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let (tag, body) = loop {
            let (tag, body) = b.get(ctx.clone());
            if serde_json::from_slice::<Value>(&body).unwrap()["ready"] == true {
                break (tag, body);
            }
            assert!(std::time::Instant::now() < end, "never ready");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let _ = (tag0, body0);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["msgs"], 0);
        assert_eq!(v["perf"]["files"], 0);
        assert_eq!(asked.load(Ordering::SeqCst), 1, "one refresh for the first requests");
        // within the minute: the same answer, no new refresh; after it: a refresh, and "now" alone changes no etag
        assert_eq!(b.get(ctx.clone()).0, tag);
        *steady.lock().unwrap() = 61.0;
        b.get(ctx.clone());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while asked.load(Ordering::SeqCst) < 2 {
            assert!(std::time::Instant::now() < end, "no second refresh");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(b.get(ctx).0, tag);
        let _ = b.ledger();
    }

    #[test]
    fn what_could_not_be_read_is_named_in_the_body_and_absent_when_all_was_read() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::core::testutil::scratch("plan-breakdown-skipped");
        let t = crate::core::testutil::scratch("plan-breakdown-skipped-root");
        std::fs::create_dir_all(t.join("p")).unwrap();
        let bad = t.join("p/s2.jsonl");
        std::fs::write(&bad, "{}\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = std::fs::File::open(&bad).is_ok(); // root may read any file
        let ledger = Ledger::new(d.join("l.json"), vec![t.clone()], Arc::new(|| NOW), jiff::tz::TimeZone::UTC, Arc::new(kit()));
        let b = Arc::new(Breakdown::new(ledger, Arc::new(kit()), "h", Arc::new(|| 0.0), Arc::new(|| NOW)));
        let skipped = vec![("/c/baddir".to_string(), "cannot stat: denied".to_string())];
        let ctx: CtxFn = Arc::new(move || Ok(BreakdownCtx { plan: None, history: vec![], names: HashMap::new(), homes: HashMap::new(), homes_skipped: skipped.clone() }));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let v: Value = loop {
            let v: Value = serde_json::from_slice(&b.get(ctx.clone()).1).unwrap();
            if v["ready"] == true {
                break v;
            }
            assert!(std::time::Instant::now() < end, "never ready");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(v["homes_skipped"], json!([{"path": "/c/baddir", "error": "cannot stat: denied"}]));
        if !readable_anyway {
            let sk = v["skipped"].as_array().expect("the unreadable transcript is named in the body");
            assert!(sk.len() == 1 && sk[0]["file"].as_str().unwrap().ends_with("p/s2.jsonl") && sk[0]["error"].as_str().unwrap().contains("Permission denied"), "{sk:?}");
        }
        b.run(&ctx); // readable now: the next body has no `skipped` (the first refresh is over, so `get` starts no other)
        let v: Value = serde_json::from_slice(&b.get(ctx).1).unwrap();
        assert!(v.get("skipped").is_none(), "{v}");
    }

    #[test]
    fn a_failed_refresh_keeps_the_last_answer_and_says_why_before_the_first() {
        let d = crate::core::testutil::scratch("plan-breakdown-fail");
        let t = crate::core::testutil::scratch("plan-breakdown-fail-empty");
        let ledger = Ledger::new(d.join("l.json"), vec![t.clone()], Arc::new(|| NOW), jiff::tz::TimeZone::UTC, Arc::new(kit()));
        let b = Arc::new(Breakdown::new(ledger, Arc::new(kit()), "h", Arc::new(|| 0.0), Arc::new(|| NOW)));
        let bad: CtxFn = Arc::new(|| Err("the plan history is damaged".into()));
        b.run(&bad);
        let v: Value = serde_json::from_slice(&b.get(bad.clone()).1).unwrap();
        assert_eq!((v["ready"].clone(), v["error"].clone()), (json!(false), json!("the plan history is damaged")));
    }

    #[test]
    fn a_failed_refresh_after_a_good_one_is_told_in_the_served_body() {
        // the reviewer's run: the old body, ETag and `ready: true` were served with no sign of the failure
        let d = crate::core::testutil::scratch("plan-breakdown-stale");
        let t = crate::core::testutil::scratch("plan-breakdown-stale-empty");
        let ledger = Ledger::new(d.join("l.json"), vec![t.clone()], Arc::new(|| NOW), jiff::tz::TimeZone::UTC, Arc::new(kit()));
        let b = Arc::new(Breakdown::new(ledger, Arc::new(kit()), "h", Arc::new(|| 0.0), Arc::new(|| NOW)));
        let good: CtxFn = Arc::new(|| Ok(BreakdownCtx { plan: None, history: vec![], names: HashMap::new(), homes: HashMap::new(), homes_skipped: vec![] }));
        b.run(&good);
        let (etag1, body1) = b.get(good.clone());
        let v1: Value = serde_json::from_slice(&body1).unwrap();
        assert_eq!(v1["ready"], json!(true));
        assert!(v1.get("error").is_none() && v1.get("stale_since").is_none());
        let bad: CtxFn = Arc::new(|| Err("the plan history is damaged".into()));
        b.run(&bad);
        let (etag2, body2) = b.get(bad.clone());
        let v2: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!((v2["ready"].clone(), v2["error"].clone(), v2["stale_since"].clone()), (json!(true), json!("the plan history is damaged"), json!(NOW)));
        assert_ne!(etag1, etag2, "the page must fetch the answer that says the numbers are old");
        b.run(&good);
        let (etag3, body3) = b.get(good);
        assert_eq!(etag3, etag1);
        assert!(serde_json::from_slice::<Value>(&body3).unwrap().get("error").is_none());
    }
}
