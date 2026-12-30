//! What the dashboard reads and changes of the loops, and the user's overrules. The core's records are never rewritten: an
//! overrule (or the answer to a parked question) is kept beside them in `<state_dir>/loop_overrules.json`.

use super::ask::UNCLEAR;
use super::judge::{irreversible, points_elsewhere};
use super::{change, load, objective, records, Loop};
use crate::core::config::Config;
use crate::core::state::{create_dir_all, write_atomic, FileLock, Mode};
use crate::core::tap_only::By;
use crate::core::tree;
use crate::core::when;
use serde::{Deserialize, Serialize};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

/// The page's end times are within this; `job loop on` has the same limit.
const MAX_FOR_S: f64 = 24.0 * 3600.0;
/// The default of `job loop on --passes`.
const PASSES: u32 = 40;
pub const TEXT_MAX: usize = 500;
/// An overrule older than this is told to nobody: a loop runs a day at most.
const TELL_FOR_S: f64 = 24.0 * 3600.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Overrule {
    pub time: f64,
    pub text: String,
    /// The question it concerns and the choice overruled (empty for a parked question the user answered).
    question: String,
    choice: String,
    /// The session that asked: only it is told.
    session: String,
    /// It came through the voice connector, not by a tap.
    voice: bool,
    told: bool,
}

/// project -> record id -> overrule
type Overrules = BTreeMap<String, BTreeMap<String, Overrule>>;

fn file(cfg: &Config) -> std::path::PathBuf {
    cfg.state_dir.join("loop_overrules.json")
}

fn overrules(cfg: &Config) -> Result<Overrules, String> {
    let path = file(cfg);
    match std::fs::read_to_string(&path) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{} is damaged: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Overrules::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn change_overrules<T>(cfg: &Config, f: impl FnOnce(&mut Overrules) -> Result<T, String>) -> Result<T, String> {
    create_dir_all(&cfg.state_dir).map_err(|e| e.to_string())?;
    let _lock = FileLock::acquire(&cfg.state_dir.join("loop_overrules.lock")).map_err(|e| e.to_string())?;
    let mut all = overrules(cfg)?;
    let out = f(&mut all)?;
    let text = serde_json::to_string_pretty(&all).map_err(|e| format!("cannot write the overrules: {e}"))?;
    write_atomic(&file(cfg), text.as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    Ok(out)
}

/// A value of a record as text: a list is joined; a field the record does not have is empty.
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(text).collect::<Vec<_>>().join(", "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The project's tree; None when it has no tree file.
fn tree_of(dir: &Path) -> Result<Option<tree::Tree>, String> {
    if !dir.join(tree::FILE).is_file() {
        return Ok(None);
    }
    tree::load(dir).map(Some).map_err(|e| e.to_string())
}

/// The times of the user's replies on the steps of the project's tree, cleared ones (`replied_at`) included.
fn reply_times(t: Option<&tree::Tree>) -> Result<Vec<f64>, String> {
    t.into_iter()
        .flat_map(|t| &t.steps)
        .flat_map(|s| {
            let cleared = s.obj.get("replied_at").and_then(|v| v.as_array()).into_iter().flatten(); // fallback: a step with no cleared reply adds no time
            s.obj.get("reply").map(|r| &r["at"]).into_iter().chain(cleared)
        })
        .map(|at| {
            let at = at.as_str().ok_or("a reply in the tree has no time")?;
            let t: jiff::Timestamp = at.parse().map_err(|e| format!("bad reply time {at:?} in the tree: {e}"))?;
            Ok(t.as_millisecond() as f64 / 1000.0)
        })
        .collect()
}

/// A picture of a tree step.
#[derive(Debug, Clone, Serialize)]
pub struct StepPicture {
    pub step: String,
    pub path: String,
    pub caption: String,
}

/// What a file name in a question stands for.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Picture {
    Found(StepPicture),
    /// No step of the tree has a picture of this name.
    Missing { missing: String },
}

/// The pictures the question names, in the order it names them: those of the tree whose file name is the named one (each path
/// once).
fn pictures(t: Option<&tree::Tree>, question: &str) -> Vec<Picture> {
    static NAMED: OnceLock<Regex> = OnceLock::new(); // once: this runs for every record at every status build
    let named = NAMED.get_or_init(|| Regex::new(r"[\w.-]+\.(?:png|jpg|jpeg|svg|webp)\b").expect("fixed pattern"));
    let mut names: Vec<&str> = vec![];
    for m in named.find_iter(question) {
        if !names.contains(&m.as_str()) {
            names.push(m.as_str());
        }
    }
    let mut out = vec![];
    for name in names {
        let mut paths: Vec<&str> = vec![];
        for s in t.into_iter().flat_map(|t| &t.steps) {
            for f in s.obj.get("figs").and_then(Value::as_array).into_iter().flatten() { // fallback: a step with no figs has no pictures
                let path = f["path"].as_str().expect("a parsed step's figs have paths");
                if Path::new(path).file_name().is_some_and(|n| n == name) && !paths.contains(&path) {
                    paths.push(path);
                    out.push(Picture::Found(StepPicture { step: s.id().to_string(), path: path.to_string(), caption: text(&f["caption"]) }));
                }
            }
        }
        if paths.is_empty() {
            out.push(Picture::Missing { missing: name.to_string() });
        }
    }
    out
}

/// The records the page lists: every question's latest one. The parked ones the user has not answered come first, then what the
/// stand-in decided, newest first. A parked question counts as answered once the user answered it here, or replied on a step of
/// the tree after it was parked (no record names its step).
pub fn decisions(cfg: &Config, project: &str, dir: &Path) -> Result<Vec<Value>, String> {
    decisions_of(cfg, project, dir, &records(cfg, project)?)
}

/// [`decisions`] of records already read; a null stands for a line that could not be read.
pub fn decisions_of(cfg: &Config, project: &str, dir: &Path, recs: &[Value]) -> Result<Vec<Value>, String> {
    let all = overrules(cfg)?.remove(project).unwrap_or_default(); // fallback: a project with no overrules has none
    let tree = tree_of(dir)?;
    let replies = reply_times(tree.as_ref())?;
    let mut seen = std::collections::HashSet::new();
    let (mut parked, mut decided) = (vec![], vec![]);
    for (i, r) in recs.iter().enumerate().rev() {
        if r.is_null() || r["outcome"] == UNCLEAR || r["kind"] == super::away::KIND {
            continue; // sent back to be asked in full, or the end of an away span: nothing was decided
        }
        let time = r["time"].as_f64().ok_or("a loop record has no time")?;
        let step = text(&r["step"]);
        let question = if step.is_empty() { text(&r["question"]) } else { format!("Run the planned step {step}?") };
        if !seen.insert(question.clone()) {
            continue;
        }
        let is_parked = !matches!(r["outcome"].as_str(), Some("answered" | "approved" | "declined"));
        let id = format!("d{i}");
        let over = all.get(&id);
        if is_parked && over.is_none() && replies.iter().any(|t| *t > time) {
            continue;
        }
        let objected = r["challenger"].as_array().and_then(|v| v.iter().find(|c| c["holds"] == false));
        let objection = text(&r["objection"]);
        let against = match objected {
            Some(c) => format!("The challenger objected first: {} {objection}", text(&c["fault"])),
            None => objection,
        };
        let why = if is_parked { text(&r["reason"]) } else { text(&r["why"]) };
        let out = json!({"id": id, "time": time, "session": r["session"], "parked": is_parked, "question": question, "pictures": pictures(tree.as_ref(), &question),
            "choice": if is_parked { String::new() } else { text(&r["choice"]) }, "why": why, "serves": text(&r["serves"]),
            "evidence": text(&r["evidence"]), "against": against.trim(), "reply": text(&r["reply"]), "changes_if": text(&r["would_change"]),
            "undo": text(&r["undo"]), "overruled": over.map(|o| json!({"time": o.time, "text": o.text}))});
        if is_parked { parked.push(out) } else { decided.push(out) }
    }
    parked.extend(decided);
    Ok(parked)
}

/// A project's folder as the loops name and hold it: `(folder name, canonical path)`.
pub fn project_dir(dir: &Path) -> Result<(String, std::path::PathBuf), String> {
    let dir = std::fs::canonicalize(dir).map_err(|e| format!("cannot resolve {}: {e}", dir.display()))?;
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| format!("{} has no folder name", dir.display()))?;
    Ok((name, dir))
}

/// The `loop` of a project's card; None when the project never had one.
pub fn card(cfg: &Config, project: &str, dir: &Path) -> Result<Option<Value>, String> {
    let mut loops = load(cfg)?;
    let Some(l) = loops.projects.remove(project) else { return Ok(None) };
    let now = when::now();
    let since: Vec<Value> = decisions(cfg, project, dir)?.into_iter().filter(|r| r["time"].as_f64().is_some_and(|t| t >= l.since)).collect();
    let parked: Vec<&Value> = since.iter().filter(|r| r["parked"] == true && r["overruled"].is_null()).collect();
    let decided = since.iter().filter(|r| r["parked"] == false).count();
    let rests: Vec<&super::Rest> = l.sessions.keys().filter_map(|s| loops.rests.get(s)).collect();
    let why = if !l.active(now) {
        None
    } else if l.used_now(now)? >= l.passes {
        Some(format!("Stopped: all {} passes used", l.passes))
    } else if !l.sessions.is_empty() && rests.len() == l.sessions.len() {
        rests.iter().max_by(|a, b| a.at.total_cmp(&b.at)).map(|r| format!("Resting: {}", r.why))
    } else {
        None
    };
    let mut out = json!({"on": l.active(now), "until": l.until, "since": l.since, "used": l.used, "passes": l.passes, "decided": decided, "parked": parked.len()});
    if let Some(why) = why {
        out["why"] = json!(why);
    }
    if let Some(p) = parked.first() {
        out["item"] = json!({"text": p["question"]});
    }
    Ok(Some(out))
}

/// The page's switch: on (or a new end time for a loop that is on, which keeps its counts) or off. True when it started a loop:
/// the hook speaks only at the end of a turn, so the project's idle sessions must then be told to begin ([`start_message`]).
pub fn set(cfg: &Config, project: &str, dir: &Path, on: bool, until: Option<f64>) -> Result<bool, String> {
    let now = when::now();
    if !on {
        return change(cfg, |l| {
            l.projects.get_mut(project).ok_or_else(|| format!("no loop for {project}"))?.on = false;
            Ok(false)
        });
    }
    let until = until.ok_or("no end time")?;
    if !(until > now && until <= now + MAX_FOR_S + 60.0) {
        return Err("a loop ends after more than 0 and at most 24h".into());
    }
    objective(dir)?;
    change(cfg, |l| {
        match l.projects.get_mut(project) {
            Some(x) if x.active(now) && x.dir != dir => Err(format!("a loop named {project} is on for {}", x.dir.display())),
            Some(x) if x.active(now) => {
                x.until = until;
                Ok(false)
            }
            _ => {
                l.projects.insert(project.to_string(), Loop { dir: dir.to_path_buf(), on: true, since: now, until, passes: PASSES, used: 0, by: None, sessions: Default::default(), day: None });
                Ok(true)
            }
        }
    })
}

/// What an idle session of a project hears when its loop is switched on.
pub fn start_message(project: &str, dir: &Path, until: f64) -> Result<String, String> {
    let until = when::format_in(until, &when::local_zone(), "%a %H:%M").map_err(|e| e.to_string())?;
    Ok(format!(
        "The loop is on for {project} until {until}. Work on without waiting: take the next step that best serves a measure of the objective \
         (`job step list --project {}`). Ask decisions with the question selector; a stand-in answers them. Merges, deletions, posts, sealed data \
         and the objective stay the user's. `job loop status` shows the loop; `job loop rest --why \"...\"` when nothing useful is left.",
        dir.display()
    ))
}

/// Mark a record overruled (a parked one: answered). Returns what to tell the session that asked, and
/// that session. With `voice_needs_tap`, what names a hard-to-undo act (or hides what it is about) is refused to voice with
/// [`NEEDS_TAP`].
pub fn overrule(cfg: &Config, project: &str, dir: &Path, id: &str, said: &str, by: By, voice_needs_tap: bool) -> Result<(String, String), String> {
    let said = said.trim();
    if said.chars().count() > TEXT_MAX {
        return Err(format!("at most {TEXT_MAX} characters"));
    }
    let r = decisions(cfg, project, dir)?.into_iter().find(|r| r["id"] == id).ok_or_else(|| format!("no decision {id} for {project}"))?;
    let (question, choice) = (text(&r["question"]), text(&r["choice"]));
    if r["parked"] == true && said.is_empty() {
        return Err("write your answer: an empty one could be read as a yes".into());
    }
    if voice_needs_tap && by == By::Voice && [question.as_str(), choice.as_str(), said].iter().any(|t| irreversible(t) || points_elsewhere(t)) {
        return Err(NEEDS_TAP.into());
    }
    let session = r["session"].as_str().ok_or("the decision names no session")?.to_string();
    let o = Overrule { time: when::now(), text: said.to_string(), question, choice, session: session.clone(), voice: by == By::Voice, told: false };
    let message = sentence(&o);
    change_overrules(cfg, |all| {
        if all.entry(project.to_string()).or_default().insert(id.to_string(), o).is_some() {
            return Err("already overruled".into());
        }
        Ok(())
    })?;
    Ok((message, session))
}

/// The refusal of a voice answer that only a tap may give.
pub const NEEDS_TAP: &str = "this needs a tap in the app: it names something hard to undo, so voice may not answer it";

fn sentence(o: &Overrule) -> String {
    let user = if o.voice { "The user, by voice," } else { "The user" };
    let said = if o.text.is_empty() { String::new() } else { format!(" The user says: {}", o.text) };
    if o.choice.is_empty() {
        format!("{user} answered the parked question \"{}\".{said}", o.question)
    } else {
        format!("{user} OVERRULED the stand-in's decision \"{}\" -> \"{}\". Redo or undo what rests on it.{said}", o.question, o.choice)
    }
}

/// The overrules this session has not been told yet, marked told; None when there is none.
pub fn take_overrules(cfg: &Config, project: &str, session: &str) -> Result<Option<String>, String> {
    let now = when::now();
    let untold = |o: &Overrule| !o.told && o.session == session && now - o.time < TELL_FOR_S;
    if !overrules(cfg)?.get(project).is_some_and(|p| p.values().any(untold)) {
        return Ok(None);
    }
    change_overrules(cfg, |all| {
        let mut out = vec![];
        for o in all.get_mut(project).into_iter().flat_map(|p| p.values_mut()).filter(|o| untold(o)) {
            out.push(sentence(o));
            o.told = true;
        }
        Ok((!out.is_empty()).then(|| out.join("\n")))
    })
}

/// A project's records with their overrules laid over them, for `job loop log`.
pub fn with_overrules(cfg: &Config, project: &str, mut recs: Vec<Value>) -> Result<Vec<Value>, String> {
    let all = overrules(cfg)?.remove(project).unwrap_or_default(); // fallback: a project with no overrules has none
    for (i, r) in recs.iter_mut().enumerate() {
        if let Some(o) = all.get(&format!("d{i}")) {
            r["overruled"] = json!(format!("by the user: {}", o.text));
        }
    }
    Ok(recs)
}
