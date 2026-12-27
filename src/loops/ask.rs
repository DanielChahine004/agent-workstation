//! The PreToolUse hook of `AskUserQuestion`: once a loop applies to the session, every path ends in an answer or a denial that
//! says to park the question; an open selector would stall the loop.

use super::judge::{self, irreversible, label_of, points_elsewhere, question_texts, Case, Outcome, Ruling, SAID_MAX};
use super::{load, project_of, record, record_in};
use crate::core::away::{away_on, away_return, local_civil};
use crate::core::config::Config;
use crate::core::fallback;
use crate::core::when;
use crate::web::connector::voice_holds;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::OnceLock;

/// The project of the question in hand, once known: a park from outside `ask` records it there.
static PROJECT: OnceLock<String> = OnceLock::new();
/// The record file of a parked question whose project is not known.
const NO_PROJECT: &str = "_no_project";

/// Away mode is on by the away file's own rule.
pub fn away_now(file: &Path, now: f64) -> bool {
    let on = away_return(file).map_err(|e| e.to_string()).and_then(|ret| Ok(away_on(ret, local_civil(now).map_err(|e| e.to_string())?)));
    // fallback: a damaged away file reads as off, as the status shows it
    on.unwrap_or_else(|e| {
        fallback::used("away mode", e, "away read as off");
        false
    })
}

/// The park of a question while away is on and the stand-in cannot be asked: recorded, and said to the session.
pub fn park_away(state_dir: Option<&Path>, input: &Result<Value, String>, reason: &str) -> Value {
    // fallback: an input that is not JSON names no question and no session
    let input = input.as_ref().cloned().unwrap_or(Value::Null);
    // fallback: a park before the project is known goes to the file for none
    let project = PROJECT.get().map_or(NO_PROJECT, String::as_str);
    let questions = input["tool_input"]["questions"].as_array().filter(|q| !q.is_empty()).cloned().unwrap_or_else(|| vec![Value::Null]); // fallback: a park of no readable question is still recorded
    for q in &questions {
        let rec = json!({"time": when::now(), "project": PROJECT.get(), "session": input["session_id"], "kind": "question", "outcome": "parked", "reason": reason,
                         "question": q["question"], "header": q["header"], "options": q["options"]});
        match state_dir {
            Some(dir) => {
                if let Err(e) = record_in(dir, project, &rec) {
                    eprintln!("job loop: the park could not be recorded: {e}");
                }
            }
            None => eprintln!("job loop: the park could not be recorded, no state folder is known: {rec}"),
        }
    }
    deny(format!("The loop's stand-in did not answer ({reason}): take a cheap-to-undo default, or {PARK_IT}."))
}

const PARK_IT: &str = "park it as a --wait step (`job step set ID --wait \"...\"`) and take the next work";

/// The outcome of a question sent back to be asked again in full: nothing was decided and nothing waits for the user.
pub const UNCLEAR: &str = "unclear";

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
    let answers = &input["tool_input"]["answers"];
    if input["tool_name"] != "AskUserQuestion" || !(answers.is_null() || answers.as_object().is_some_and(Map::is_empty)) {
        return Ok(None);
    }
    let Some(session) = input["session_id"].as_str() else { return Err("the hook input has no session_id".into()) };
    let Some(cwd) = input["cwd"].as_str() else { return Err("the hook input has no cwd".into()) };
    let loops = load(cfg)?;
    let Some(project) = project_of(cfg, home, &loops, session, Path::new(cwd), when::now())? else {
        return Ok(away_now(&cfg.away_file, when::now()).then(|| park_away(Some(&cfg.state_dir), &Ok(input.clone()), "no loop for this session")));
    };
    PROJECT.get_or_init(|| project.clone());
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
    // voice answering on and a call live: the user answers
    if voice_holds(&cfg.state_dir, cfg.voice_call_url.as_deref())? {
        return Ok(away_now(&cfg.away_file, when::now()).then(|| park_away(Some(&cfg.state_dir), &Ok(input.clone()), "voice call live")));
    }
    let questions = input["tool_input"]["questions"].as_array().filter(|q| !q.is_empty()).ok_or("the hook input has no questions")?;
    let path = input["transcript_path"].as_str().ok_or("the hook input has no transcript_path")?;
    let said = last_said(Path::new(path))?;
    let texts: Vec<&str> = questions.iter().flat_map(question_texts).collect();
    // a question that points elsewhere ("go ahead with the plan above?") hides its act: nobody here can tell how far back it lies
    let points = texts.iter().any(|t| points_elsewhere(t));
    let act = texts.iter().any(|t| irreversible(t)) || (points && irreversible(&said));
    // answers to a multi-select are joined by ", ": a label with a comma cannot be told from two
    let comma = questions.iter().any(|q| q["multiSelect"] == true && q["options"].as_array().into_iter().flatten().filter_map(label_of).any(|l| l.contains(','))); // fallback: a question with no options has no label
    let unasked: Option<(&str, String)> = if act {
        Some(("refused", "it names an act that needs the user's own tap".into()))
    } else if points {
        Some((UNCLEAR, "it points at text said elsewhere".into()))
    } else if comma {
        Some(("parked", "a multiSelect label holds a comma, so its answer would be ambiguous".into()))
    } else {
        super::away::unreachable(cfg, &texts)?.map(|why| ("parked", why))
    };
    let ruling = unasked.is_none().then(|| {
        let case = Case { project, dir, questions, data: vec![("the session's last text before the question", said)] };
        let mut r = judge::judge(cfg, &case);
        if r.outcome == Outcome::Answered {
            // the loop may have been switched off, or run out, while the models thought
            let ended = match load(cfg) {
                Ok(l) if l.projects.get(project).is_some_and(|x| x.active(when::now())) => None,
                Ok(_) => Some("the loop ended during the decision".to_string()),
                Err(e) => Some(e),
            };
            if let Some(why) = ended {
                (r.outcome, r.reason) = (Outcome::Failed, Some(why));
            }
        }
        r
    });
    let time = when::now();
    for (i, q) in questions.iter().enumerate() {
        let mut rec = match &ruling {
            Some(r) => r.record(i, &cfg.loop_challenger),
            None => {
                let (outcome, reason) = unasked.as_ref().expect("no ruling means the question was not put to a model");
                json!({"outcome": outcome, "reason": reason})
            }
        };
        let head = [("time", json!(time)), ("project", json!(project)), ("session", json!(session)), ("kind", json!("question")),
                    ("question", q["question"].clone()), ("header", q["header"].clone()), ("options", q["options"].clone())];
        for (k, v) in head {
            rec[k] = v;
        }
        record(cfg, project, &rec)?;
    }
    let Some(ruling) = ruling else {
        let (outcome, reason) = unasked.expect("no ruling means the question was not put to a model");
        if outcome == UNCLEAR {
            return Ok(Some(deny("Not answered: the question points at something said elsewhere. Ask again with the whole act written in the question and its options.".into())));
        }
        return Ok(Some(deny(if act { format!("This needs the user's own tap: {PARK_IT}.") } else { format!("Not answered ({reason}): {PARK_IT}.") })));
    };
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
