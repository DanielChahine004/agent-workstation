//! `job loop approve STEP_ID`: the stand-in approves a planned step of a looped project.

use super::judge::{self, irreversible, Case, Outcome};
use super::{change, inside, load, project_of, record};
use crate::core::config::Config;
use crate::core::tree;
use crate::core::when;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const YES: &str = "Approve";
const NO: &str = "Do not approve";
/// The fields of a step that say what running it does.
const TEXTS: [&str; 11] = ["short", "title", "question", "plan", "decides", "result", "tried", "found", "wait", "note", "options"];

/// The texts of a field: itself, or those of its list.
fn strings(v: &Value) -> Vec<&str> {
    match v {
        Value::String(s) => vec![s],
        Value::Array(a) => a.iter().flat_map(strings).collect(),
        _ => vec![],
    }
}

/// The most of a note the models are given; a longer one is the user's to approve, since a cut would hide what it says.
const NOTE_MAX: usize = 20_000;

/// The whole text of the file a step's `note` names (`path` or `path#heading`), which may say what running the step does.
fn read_note(dir: &Path, note: &str) -> Result<String, String> {
    let rel = note.split('#').next().expect("a split has a first piece");
    let path = std::fs::canonicalize(dir.join(rel)).map_err(|e| format!("cannot read the step's note {rel}: {e}; only the user approves"))?;
    if !path.starts_with(dir) {
        return Err(format!("the step's note {rel} lies outside the project: only the user approves"));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read the step's note {rel}: {e}; only the user approves"))?;
    if text.chars().count() > NOTE_MAX {
        return Err(format!("the step's note {rel} is over {NOTE_MAX} characters: point to a shorter one, or let the user approve"));
    }
    Ok(text)
}

/// `Ok`: approved, with what to tell the session. `Err`: not approved, and why.
pub fn approve(cfg: &Config, home: &Path, session: &str, at: &Path, project_dir: Option<&Path>, id: &str) -> Result<String, String> {
    let now = when::now();
    let loops = load(cfg)?;
    // the project is the session's own (its heading, else the folder it runs in); `--project` may only confirm it
    let project = project_of(cfg, home, &loops, session, at, now)?.ok_or("no loop is on for this session's project (`job loop status`): only the user approves")?;
    let dir = loops.projects[&project].dir.clone();
    if let Some(p) = project_dir {
        let p: PathBuf = std::fs::canonicalize(p).map_err(|e| format!("cannot resolve --project {}: {e}", p.display()))?;
        if !inside(&p, &dir)? {
            return Err(format!("--project {} is not the looped project of this session ({})", p.display(), dir.display()));
        }
    }
    let t = tree::load(&dir).map_err(|e| e.to_string())?;
    let step = t.step(id).ok_or_else(|| format!("no step \"{id}\" in {}", tree::FILE))?;
    if step.text("state") != Some("planned") {
        return Err(format!("step \"{id}\" is not planned: there is nothing to approve"));
    }
    if step.obj.contains_key("ok") {
        return Err(format!("step \"{id}\" is approved already"));
    }
    let park = format!("park it (`job step set {id} --wait \"...\"`) and take the next work");
    let question = json!({"question": format!("Run the planned step {id} now? Approve only if running it serves a stated measure and breaks no constraint."),
                          "header": "Approve step", "options": [{"label": YES}, {"label": NO}]});
    let note = step.text("note").map(|n| read_note(&dir, n)).transpose()?;
    let mut texts: Vec<&str> = TEXTS.iter().filter_map(|k| step.obj.get(*k)).flat_map(strings).collect();
    texts.extend(note.as_deref());
    let refused = step.waiting() || texts.iter().any(|t| irreversible(t));
    let down = if refused { None } else { super::away::unreachable(cfg, &texts)? };
    let ruling = if refused || down.is_some() {
        None
    } else {
        let mut data = vec![("the planned step", Value::Object(step.obj.clone()).to_string())];
        data.extend(note.clone().map(|n| ("the note the step points to", n)));
        let case = Case { project: &project, dir: &dir, questions: std::slice::from_ref(&question), data };
        Some(judge::judge(cfg, &case))
    };
    let (mut rec, mut outcome) = match &ruling {
        Some(r) => (r.record(0, &cfg.loop_challenger), r.outcome.word()),
        None => match &down {
            Some(why) => (json!({"reason": why}), "parked"),
            None => (json!({"reason": "it waits for the user, or names an act that needs the user's own tap"}), "refused"),
        },
    };
    let yes = ruling.as_ref().is_some_and(|r| r.outcome == Outcome::Answered && r.answers[0]["choice"] == json!([YES]));
    // the step is written first: a record never says "approved" of a step that could not be written
    // the loop is checked and the step written under the loops' lock, so a `loop off` cannot fall between them
    let written = if yes {
        change(cfg, |l| {
            if !l.projects.get(&project).is_some_and(|x| x.active(when::now())) {
                return Err("the loop ended during the decision: only the user approves now".into());
            }
            tree::approve_by_standin(&dir, id, &step.obj).map_err(|e| e.to_string())
        })
    } else {
        Ok(())
    };
    if yes {
        // fallback: a failed write is recorded as failed and then returned as the error
        outcome = if written.is_ok() { "approved" } else { "failed" };
    } else if outcome == "answered" {
        outcome = "declined";
    }
    if let Err(e) = &written {
        rec["reason"] = json!(e);
    }
    let head = [("time", json!(when::now())), ("project", json!(project)), ("session", json!(session)), ("kind", json!("step")), ("step", json!(id)),
                ("outcome", json!(outcome)), ("question", question["question"].clone()), ("header", question["header"].clone()), ("options", question["options"].clone())];
    for (k, v) in head {
        rec[k] = v;
    }
    record(cfg, &project, &rec)?;
    written?;
    let why = rec["why"].as_str().or_else(|| rec["reason"].as_str()).unwrap_or("no reason given"); // fallback: a refusal has a reason, a decision has a why
    match outcome {
        "approved" => Ok(format!("approved by the stand-in, not the user: run step {id}. Why: {why} This is no yes for any hard-to-undo or outward act.")),
        "declined" => Err(format!("the stand-in does not approve step {id}: {why} Take other work, or {park}.")),
        _ => Err(format!("step {id} is not approved ({}): {park}.", rec["reason"].as_str().unwrap_or(why))), // fallback: a parked decision without a reason shows its why
    }
}
