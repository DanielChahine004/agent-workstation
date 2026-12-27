//! What `job away` adds to the loops: the away span and its end, and the stand-in's ceiling of model calls a day.

use super::{change, load, project_of, record};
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

/// The last `job away on`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Span {
    pub since: f64,
    pub until: f64,
    /// The projects whose loop it switched on.
    pub switched: Vec<String>,
    /// The end is in each of their records.
    pub ended: bool,
    /// By session id: when the dashboard last woke it.
    #[serde(default)]
    pub woken: BTreeMap<String, Woken>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Woken {
    /// The local day of the wake.
    pub day: String,
    /// Sends of that day that failed; a day with a failure is tried again, three times at most.
    pub failed: u8,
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
