//! What `job away` adds to the loops: the away span and its end, and the stand-in's ceiling of model calls a day.

use super::{change, load, main_checkout, objective, project_of, record, Loop, Loops};
use crate::core::away::{away_set, local_civil};
use crate::core::config::Config;
use crate::core::state::{create_dir_all, write_atomic, FileLock, Mode};
use crate::core::when;
use serde::{Deserialize, Serialize};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Why a question over the day's ceiling is parked.
pub const BUDGET: &str = "day's stand-in budget used";
/// The `kind` of the record that ends a span, and its `outcome`.
pub const KIND: &str = "away";
pub const ENDED: &str = "away ended";

/// Passes per project per day of a span.
pub const PASSES: u32 = 40;
/// The longest span.
pub const MAX_FOR_S: f64 = 7.0 * 86400.0;
/// The decision records of every switch on or off, of away and of a project's loop: `loop_decisions/_switches.jsonl`.
pub const SWITCHES: &str = "_switches";

/// The last `job away on`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Span {
    pub since: f64,
    pub until: f64,
    /// The projects whose loop it switched on.
    pub switched: Vec<String>,
    /// The end is in each of their records.
    pub ended: bool,
    /// The projects it left out, each with why.
    #[serde(default)]
    pub skipped: Vec<(String, String)>,
    /// By session id: when the dashboard last woke it.
    #[serde(default)]
    pub woken: BTreeMap<String, Woken>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Woken {
    /// The local day of the wake.
    pub day: String,
    /// Sends of that day, three at most.
    pub tries: u8,
    pub state: Sent,
    /// When the last send of the day was made.
    pub at: f64,
}

/// How the last wake of a session stands.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sent {
    /// Being sent; with no send in flight, the server restarted and it is sent again.
    Queued,
    Sent,
    Failed,
}

/// A span that has begun and not ended.
pub fn running(s: &Span, now: f64) -> bool {
    !s.ended && now >= s.since && now < s.until
}

/// The project folders: the direct subfolders of the project roots, hidden and `_` ones left out.
pub fn folders(cfg: &Config) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = vec![];
    for root in &cfg.project_roots {
        let cannot = |e: std::io::Error| format!("cannot list {}: {e}", root.display());
        for entry in std::fs::read_dir(root).map_err(cannot)? {
            let path = entry.map_err(cannot)?.path();
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| format!("{} has no name", path.display()))?;
            if path.is_dir() && !name.starts_with(['.', '_']) {
                let dir = std::fs::canonicalize(&path).map_err(|e| format!("cannot resolve {}: {e}", path.display()))?;
                out.push((name, dir));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// What a switch on now would take and leave out.
pub struct Plan {
    pub chosen: BTreeMap<String, PathBuf>,
    pub skipped: Vec<(String, String)>,
}

pub fn plan(cfg: &Config, now: f64) -> Result<Plan, String> {
    let on = load(cfg)?.projects;
    let (mut chosen, mut skipped) = (BTreeMap::new(), vec![]);
    for (name, dir) in folders(cfg)? {
        if dir.join(".git").is_file() {
            let main = main_checkout(&dir)?;
            let why = if main == dir { "its .git is a file, so it is part of another repository".to_string() } else { format!("a worktree of {}", main.display()) };
            skipped.push((name, why));
            continue;
        }
        match objective(&dir) {
            Err(why) => skipped.push((name, why)),
            Ok(_) if chosen.contains_key(&name) => skipped.push((name, format!("{} has the name of another project", dir.display()))),
            Ok(_) => match on.get(&name).filter(|x| x.active(now) && x.dir != dir) {
                Some(other) => skipped.push((name, format!("a loop of this name is on for {}", other.dir.display()))),
                None => {
                    chosen.insert(name, dir);
                }
            },
        }
    }
    Ok(Plan { chosen, skipped })
}

/// Write the away file with `until` as its return time.
fn away_file(cfg: &Config, until: f64, note: &str, now: f64) -> Result<(), (u16, String)> {
    let back = local_civil(until).map_err(|e| (500, e.to_string()))?.strftime("%Y-%m-%d %H:%M").to_string();
    let body = json!({"on": true, "return": back, "note": note});
    let (code, why) = away_set(&cfg.away_file, body.as_object().expect("built as an object"), now);
    if code != 200 {
        return Err((code, why));
    }
    Ok(())
}

/// The projects a span switched on, and those it left out with why.
pub struct Switched {
    pub on: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

/// The one switch of `job away on` and the page's: loops on for every project of [`plan`] until `until`. With no such project
/// `job away on` refuses (`need_project`); the page's switch still turns away mode on, and says it is on for 0 projects. The
/// error carries the page's HTTP code.
pub fn switch_on(cfg: &Config, until: f64, note: &str, need_project: bool, now: f64) -> Result<Switched, (u16, String)> {
    let io = |e: String| (500, e);
    end_due(cfg, now).map_err(io)?;
    let Plan { chosen, skipped } = plan(cfg, now).map_err(io)?;
    if need_project && chosen.is_empty() {
        return Err((400, "no project has a full Objective: nothing is switched on".into()));
    }
    let day = day_of(now).map_err(io)?;
    let mut code = 500;
    let switched = change(cfg, |l: &mut Loops| {
        if l.away.as_ref().is_some_and(|s| !s.ended) {
            code = 400;
            return Err("away is on already: `job away off` first".into());
        }
        let mut switched = vec![];
        for (name, dir) in &chosen {
            let new = Loop { dir: dir.clone(), on: true, since: now, until, passes: PASSES, used: 0, by: None, sessions: Default::default(), day: Some(day.clone()) };
            l.projects.insert(name.clone(), new);
            switched.push(name.clone());
        }
        // the away file is written last, under the lock: if it cannot be, no loop is saved as on
        away_file(cfg, until, note, now).map_err(|(c, why)| {
            code = c;
            why
        })?;
        l.away = Some(Span { since: now, until, switched: switched.clone(), ended: false, skipped: skipped.clone(), woken: Default::default() });
        Ok(switched)
    })
    .map_err(|why| (code, why))?;
    start_calls(cfg).map_err(io)?;
    Ok(Switched { on: switched, skipped })
}

/// A new return time for the running span: the loops it switched on end with it.
pub fn extend(cfg: &Config, until: f64, note: &str, now: f64) -> Result<(), (u16, String)> {
    let mut code = 500;
    change(cfg, |l| {
        let Some(span) = l.away.as_mut().filter(|s| !s.ended) else { return Err("away is not on".into()) };
        span.until = until;
        for name in &span.switched {
            // a loop the user has switched since (`job loop on`, `off`) has no day or is off, and stays as it is
            if let Some(x) = l.projects.get_mut(name).filter(|x| x.on && x.day.is_some()) {
                x.until = until;
            }
        }
        away_file(cfg, until, note, now).map_err(|(c, why)| {
            code = c;
            why
        })
    })
    .map_err(|why| (code, why))
}

/// One record of a switch; `who` says how it was made (`how`: cli or route) and by what.
pub fn switched(cfg: &Config, what: &str, on: bool, until: Option<f64>, who: &Value, now: f64) -> Result<(), String> {
    let mut rec = json!({"time": now, "kind": "switch", "what": what, "on": on, "until": until});
    let fields = rec.as_object_mut().expect("built as an object");
    fields.extend(who.as_object().ok_or("who switched must be an object")?.clone());
    record(cfg, SWITCHES, &rec)
}

/// Today's decisions of every project: (answered, parked, unreadable lines).
pub fn today_counts(cfg: &Config, now: f64) -> Result<(usize, usize, usize), String> {
    let today = day_of(now)?;
    let folder = cfg.state_dir.join("loop_decisions");
    let cannot = |e: std::io::Error| format!("cannot read {}: {e}", folder.display());
    let entries = match std::fs::read_dir(&folder) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0, 0)),
        Err(e) => return Err(cannot(e)),
    };
    let (mut decided, mut parked, mut bad) = (0, 0, 0);
    for entry in entries {
        let text = std::fs::read_to_string(entry.map_err(cannot)?.path()).map_err(cannot)?;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            // fallback: a damaged line is counted as unreadable, which the sheet shows
            let Some((r, t)) = serde_json::from_str::<Value>(line).ok().and_then(|r| r["time"].as_f64().map(|t| (r, t))) else {
                bad += 1;
                continue;
            };
            if r["kind"] == KIND || r["kind"] == "switch" || r["outcome"] == super::ask::UNCLEAR || day_of(t)? != today {
                continue;
            }
            if matches!(r["outcome"].as_str(), Some("answered" | "approved" | "declined")) {
                decided += 1;
            } else {
                parked += 1;
            }
        }
    }
    Ok((decided, parked, bad))
}

/// End the span now and switch off the loops it switched on; their names. No span: nothing to do. The caller removes the away
/// file.
pub fn switch_off(cfg: &Config, now: f64) -> Result<Vec<String>, String> {
    end_due(cfg, now)?;
    if load(cfg)?.away.is_none() {
        return Ok(vec![]);
    }
    change(cfg, |l| {
        let mut off = vec![];
        let Some(span) = l.away.as_mut() else { return Ok(off) };
        for name in &span.switched {
            // a loop the user has switched on anew since (`job loop on`) has no day, and stays
            if let Some(x) = l.projects.get_mut(name).filter(|x| x.on && x.day.is_some()) {
                x.on = false;
                off.push(name.clone());
            }
        }
        if !span.ended {
            end(cfg, span, now)?;
        }
        Ok(off)
    })
}

/// The local day of a time, `YYYY-MM-DD`: a day ends at local midnight.
pub fn day_of(t: f64) -> Result<String, String> {
    when::format_in(t, &when::local_zone(), "%Y-%m-%d").map_err(|e| e.to_string())
}

/// Write "away ended" at time `at` into the record of every project the span switched, and mark the span ended. Called under
/// the loops' lock, so it happens once.
pub fn end(cfg: &Config, span: &mut Span, at: f64) -> Result<(), String> {
    for name in &span.switched {
        record(cfg, name, &json!({"time": at, "project": name, "kind": KIND, "outcome": ENDED}))?;
    }
    span.until = at;
    span.ended = true;
    Ok(())
}

/// A span that ran out is recorded by the first hook or `job away` command after it: nothing runs at the moment itself.
pub fn end_due(cfg: &Config, now: f64) -> Result<(), String> {
    let due = |s: &Span| !s.ended && now >= s.until;
    if !load(cfg)?.away.as_ref().is_some_and(due) {
        return Ok(());
    }
    change(cfg, |l| match l.away.as_mut().filter(|s| due(s)) {
        Some(s) => {
            let at = s.until;
            end(cfg, s, at)
        }
        None => Ok(()),
    })
}

/// The stand-in's model calls by local day, as the file has them.
pub fn calls(cfg: &Config) -> Result<BTreeMap<String, u32>, String> {
    let path = cfg.state_dir.join("loop_calls.json");
    match std::fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{} is damaged: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn calls_file(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("loop_calls.json")
}

/// The model calls of `day` as the decision records show them: the least there can have been.
fn recorded_calls(cfg: &Config, day: &str) -> Result<u32, String> {
    let folder = cfg.state_dir.join("loop_decisions");
    let cannot = |e: std::io::Error| format!("cannot read {}: {e}", folder.display());
    let entries = match std::fs::read_dir(&folder) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(cannot(e)),
    };
    // the questions of one ruling share its calls
    let mut rulings = BTreeMap::new();
    for entry in entries {
        let text = std::fs::read_to_string(entry.map_err(cannot)?.path()).map_err(cannot)?;
        // fallback: a damaged line cannot be counted here; `job away report` names it
        for r in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
            let Some(t) = r["time"].as_f64() else { continue };
            if day_of(t)? != day {
                continue;
            }
            let len = |k: &str| r[k].as_array().map_or(0, Vec::len); // fallback: a record without the list made no such call
            let challenged = len("challenger");
            let n = len("fallbacks") + challenged + challenged.max(usize::from(r["decider"].is_string()));
            rulings.insert((t.to_bits(), r["session"].to_string()), u32::try_from(n).map_err(|e| e.to_string())?);
        }
    }
    Ok(rulings.values().sum())
}

/// The calls by day, and what to say when the file is lost while a span runs: today's count is then the records'.
pub fn calls_now(cfg: &Config, now: f64) -> Result<(BTreeMap<String, u32>, Option<String>), String> {
    let mut all = calls(cfg)?;
    let running = load(cfg)?.away.is_some_and(|s| !s.ended && now < s.until);
    if !running || calls_file(cfg).exists() {
        return Ok((all, None));
    }
    let today = day_of(now)?;
    let n = recorded_calls(cfg, &today)?;
    all.insert(today, n);
    Ok((all, Some(format!("ERROR: loop_calls.json is missing while away is on; today's count is rebuilt from the decision records: {n}"))))
}

fn write_calls(cfg: &Config, change: impl FnOnce(&mut BTreeMap<String, u32>) -> bool) -> Result<bool, String> {
    create_dir_all(&cfg.state_dir).map_err(|e| e.to_string())?;
    let _lock = FileLock::acquire(&cfg.state_dir.join("loop_calls.lock")).map_err(|e| e.to_string())?;
    let (mut all, lost) = calls_now(cfg, when::now())?;
    if let Some(lost) = lost {
        eprintln!("job loop: {lost}");
    }
    let out = change(&mut all);
    let text = serde_json::to_string(&all).map_err(|e| format!("cannot write the call counts: {e}"))?;
    write_atomic(&calls_file(cfg), text.as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The file of counts exists from the start of a span, so that a missing one is a loss.
pub fn start_calls(cfg: &Config) -> Result<(), String> {
    write_calls(cfg, |_| true).map(|_| ())
}

/// Count one model call against today's ceiling; false when the ceiling is reached.
pub fn take_call(cfg: &Config) -> Result<bool, String> {
    let today = day_of(when::now())?;
    write_calls(cfg, |all| {
        let n = all.entry(today).or_default();
        let room = *n < cfg.loop_day_calls;
        if room {
            *n += 1;
        }
        room
    })
}

/// Why a text that needs a cluster machine is parked, by the last reading of the cluster sampler (`cluster_nodes.json`): it
/// names a host of `cluster_nodes` that did not answer, or says cluster or VPN while one did not. No reading, no park; nothing
/// is probed here. A name of two letters or fewer is a word too: it counts only beside `ssh`, `on`, `node`, `host` or `machine`.
pub fn unreachable(cfg: &Config, texts: &[&str]) -> Result<Option<String>, String> {
    let path = cfg.state_dir.join("cluster_nodes.json");
    let reading: Value = match std::fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{} is damaged: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let down: Vec<&String> = cfg.cluster_nodes.iter().filter(|n| reading["nodes"][n.as_str()]["ok"] == false).collect();
    if down.is_empty() {
        return Ok(None);
    }
    let text = texts.join("\n").to_lowercase();
    // compiles-each-call: host names from the config, on a loop's question
    let says = |pattern: String| Regex::new(&pattern).map(|r| r.is_match(&text)).map_err(|e| format!("bad host name: {e}"));
    for name in &down {
        let n = regex::escape(&name.to_lowercase());
        let pattern = if name.len() > 2 { format!(r"\b{n}\b") } else { format!(r"\b(?:ssh|on|node|host|machine)\s+{n}\b|\b{n}\s+(?:node|host|machine)\b") };
        if says(pattern)? {
            return Ok(Some(format!("it needs {name}, which was unreachable at the last reading")));
        }
    }
    if says(r"\b(?:cluster\w*|vpn)\b".into())? {
        return Ok(Some(format!("it needs the cluster, and {} was unreachable at the last reading", down.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", "))));
    }
    Ok(None)
}

/// One line for each Stop or ask hook run while away is on: what shows, in the report, that sessions were running.
pub fn activity_file(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("loop_activity.jsonl")
}

pub fn beat(cfg: &Config, home: &Path, input: &Value) -> Result<(), String> {
    let now = when::now();
    let session = input["session_id"].as_str();
    let project = match (session, input["cwd"].as_str()) {
        (Some(s), Some(cwd)) => project_of(cfg, home, &load(cfg)?, s, Path::new(cwd), now)?,
        // fallback: an input that names no session or folder still shows that a hook ran
        _ => None,
    };
    create_dir_all(&cfg.state_dir).map_err(|e| e.to_string())?;
    let line = json!({"time": now, "project": project, "session": session});
    crate::core::state::append(&activity_file(cfg), format!("{line}\n").as_bytes()).map_err(|e| e.to_string())
}
