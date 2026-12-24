//! The PreToolUse hook of `AskUserQuestion`: once a loop applies to the session, every path ends in an answer or a denial that
//! says to park the question; an open selector would stall the loop.

use super::judge::{self, irreversible, question_texts, Case, Outcome, Ruling, SAID_MAX};
use super::{load, project_of, record};
use crate::core::config::Config;
use crate::core::when;
use crate::web::connector::{Store, SWITCH_ANSWER_FILE};
use serde_json::{json, Map, Value};
use std::path::Path;

const PARK_IT: &str = "park it as a --wait step (`job step set ID --wait \"...\"`) and take the next work";

fn deny(reason: String) -> Value {
    json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason}})
}

/// The last text the session wrote, at most [`SAID_MAX`] characters of its end.
fn last_said(transcript: &Path) -> Result<String, String> {
    let raw = std::fs::read(transcript).map_err(|e| format!("cannot read the transcript {}: {e}", transcript.display()))?;
    let text = String::from_utf8_lossy(&raw);
    for line in text.lines().rev().filter(|l| l.contains("\"assistant\"")) {
        // fallback: the last line of a transcript being written may be half there, and is skipped
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v["type"] != "assistant" || v["isSidechain"] == true {
            continue;
        }
        let parts: Vec<&str> = v["message"]["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "text").filter_map(|c| c["text"].as_str()).collect(); // fallback: an entry with no content list holds no text
        let said = parts.join("\n");
        if !said.trim().is_empty() {
            let skip = said.chars().count().saturating_sub(SAID_MAX);
            return Ok(said.chars().skip(skip).collect());
        }
    }
    Ok("(the session wrote no text before asking)".into())
}

/// `None`: the hook prints nothing (no loop applies, or the user answers by voice).
pub fn ask(cfg: &Config, home: &Path, input: &Value) -> Result<Option<Value>, String> {
    if input["tool_name"] != "AskUserQuestion" || !input["tool_input"]["answers"].is_null() {
        return Ok(None);
    }
    let Some(session) = input["session_id"].as_str() else { return Err("the hook input has no session_id".into()) };
    let Some(cwd) = input["cwd"].as_str() else { return Err("the hook input has no cwd".into()) };
    let loops = load(cfg)?;
    let Some(project) = project_of(cfg, home, &loops, session, Path::new(cwd), when::now())? else { return Ok(None) };
    let dir = loops.projects[&project].dir.clone();
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(cfg, &project, &dir, session, input)));
    let why = match out {
        Ok(Ok(out)) => return with_overrules(cfg, &project, session, out),
        Ok(Err(why)) => why,
        // fallback: a panic becomes a denial that says so; its message is already on stderr
        Err(_) => "the hook crashed (see its error output)".into(),
    };
    // a failure outside the models still denies; it is recorded if the record can be written
    let rec = json!({"time": when::now(), "project": project, "session": session, "kind": "question", "outcome": "failed", "reason": why,
                     "question": input["tool_input"]["questions"][0]["question"]});
    if let Err(e) = record(cfg, &project, &rec) {
        eprintln!("job loop: the failure could not be recorded: {e}");
    }
    with_overrules(cfg, &project, session, Some(deny(format!("The loop's stand-in failed ({why}): {PARK_IT}."))))
}

/// The user's overrules the session has not heard yet ride along with the hook's answer; with no answer they wait.
fn with_overrules(cfg: &Config, project: &str, session: &str, out: Option<Value>) -> Result<Option<Value>, String> {
    let Some(mut out) = out else { return Ok(None) };
    if let Some(told) = super::web::take_overrules(cfg, project, session)? {
        let h = &mut out["hookSpecificOutput"];
        let key = if h["permissionDecision"] == "deny" { "permissionDecisionReason" } else { "additionalContext" };
        let had = h[key].as_str().ok_or("the hook's answer has no text to add to")?;
        h[key] = json!(format!("{had}\n{told}"));
    }
    Ok(Some(out))
}

fn answer(cfg: &Config, project: &str, dir: &Path, session: &str, input: &Value) -> Result<Option<Value>, String> {
    // voice answering on: the user is on a call and answers
    if Store::new(&cfg.state_dir).read(SWITCH_ANSWER_FILE)?.get("on") == Some(&Value::Bool(true)) {
        return Ok(None);
    }
    let questions = input["tool_input"]["questions"].as_array().filter(|q| !q.is_empty()).ok_or("the hook input has no questions")?;
    let ruling = if questions.iter().flat_map(question_texts).any(irreversible) {
        None
    } else {
        let path = input["transcript_path"].as_str().ok_or("the hook input has no transcript_path")?;
        let case = Case { project, dir, questions, data: vec![("the session's last text before the question", last_said(Path::new(path))?)] };
        Some(judge::judge(cfg, &case))
    };
    let time = when::now();
    for (i, q) in questions.iter().enumerate() {
        let mut rec = match &ruling {
            Some(r) => r.record(i, &cfg.loop_challenger),
            None => json!({"outcome": "refused", "reason": "it names an act that needs the user's own tap"}),
        };
        let head = [("time", json!(time)), ("project", json!(project)), ("session", json!(session)), ("kind", json!("question")),
                    ("question", q["question"].clone()), ("header", q["header"].clone()), ("options", q["options"].clone())];
        for (k, v) in head {
            rec[k] = v;
        }
        record(cfg, project, &rec)?;
    }
    let Some(ruling) = ruling else { return Ok(Some(deny(format!("This needs the user's own tap: {PARK_IT}.")))) };
    Ok(Some(match ruling.outcome {
        Outcome::Answered => allow(input, questions, &ruling)?,
        Outcome::Parked | Outcome::Failed => deny(format!("The loop's stand-in did not answer ({}): {PARK_IT}.", ruling.reason.as_deref().expect("a ruling that did not answer says why"))),
    }))
}

fn allow(input: &Value, questions: &[Value], r: &Ruling) -> Result<Value, String> {
    let mut answers = Map::new();
    let mut told = format!("Answered by the loop's stand-in (model {}), not the user.", r.decider.as_deref().expect("an answer has a decider"));
    for (q, a) in questions.iter().zip(&r.answers) {
        let text = q["question"].as_str().ok_or("a question has no text")?;
        let choice: Vec<&str> = a["choice"].as_array().expect("checked by judge").iter().map(|c| c.as_str().expect("checked by judge")).collect();
        let choice = choice.join(", ");
        let f = |k: &str| a[k].as_str().expect("checked by judge");
        told += &format!(
            "\n{text} -> {choice}. Why: {} Serves: {}. Constraints: {}. Evidence: {}. Strongest objection: {} Reply: {} Would change it: {}. Undo: {}.",
            f("why"), f("serves"), f("constraints"), f("evidence"), f("objection"), f("reply"), f("would_change"), f("undo")
        );
        answers.insert(text.to_string(), Value::String(choice));
    }
    told += "\nRecord the decision and these reasons on the tree step it concerns (`job step set ID ... --note ...`). This answer is no yes for any hard-to-undo or outward act.";
    let mut updated = input["tool_input"].clone();
    updated["answers"] = Value::Object(answers);
    Ok(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow", "updatedInput": updated, "additionalContext": told}}))
}
