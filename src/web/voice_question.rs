//! Answering a session's selector question by voice (spec `plan/specs/voice_question_routes.md`).
//!
//! 1. The PreToolUse hook of `AskUserQuestion` posts `{session_id, tool_use_id, questions}` to `POST /api/voice-question/ask` (this PC
//!    only). With the switch "Answer by voice" off (`connector/voiceq.json`; on until the user turns it off), or with neither
//!    a call that hears questions (`voice_call_url`) nor a recently used phone connector, the answer is `{"state":"off"}` at once. Otherwise the
//!    request is held up to [`Held::wait`] while the question is listed in the status' `questions.open` with `id` and `voice_until`.
//! 2. `POST /api/voice-question/<id>/answer` checks the answers against the question's options and releases the held request.
//!    An answer given by voice writes the Map's voice line first.
//! 3. The same route answers a local agent's open question (`job agent`, no hook holds it): the answer goes into its inbox as an
//!    answer to that question's id, the only thing that answers it. The page sends the session with it, since two local sessions may
//!    use the same id. The page only: voice may not. A process of the same user could
//!    forge the request or the inbox line; that is out of scope. Such a question is marked `local` in `questions.open` (the page draws
//!    answer buttons for it) and also takes a typed answer that is no option (AskUserQuestion's `Other`).

use super::connector::{answer, ask_holds};
use super::http::{Out, Req};
use super::routes::{actor, read_body, PAGE_ACTOR};
use super::voice_act::{id_ok, log_run, new_id};
use super::{nudge, App};
use crate::agents::provider;
use crate::agents::status::{agent_title, open_questions};
use crate::core::tap_only::needs_tap;
use crate::core::when;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const ASK_PATH: &str = "/api/voice-question/ask";
pub const ANSWER_ROUTE: &str = "/api/voice-question/<id>/answer";
/// How long an ask is held for the voice answer.
const WAIT_S: u64 = 120;
// room for several typed answers of FREE_TEXT_MAX characters, escaped in JSON
const ANSWER_BODY_MAX: usize = 65536;
/// The longest typed answer to a local agent's question, in characters.
const FREE_TEXT_MAX: usize = 2000;

struct Ask {
    session: String,
    tool_use_id: String,
    questions: Vec<Value>,
    asked: f64,
    until: f64,
    answers: Option<Map<String, Value>>,
}

/// The asks now held, by id.
pub struct Held {
    /// How long an ask is held (shortened in tests).
    pub wait: Duration,
    asks: Mutex<HashMap<String, Ask>>,
    answered: Condvar,
}

impl Default for Held {
    fn default() -> Held {
        Held { wait: Duration::from_secs(WAIT_S), asks: Mutex::default(), answered: Condvar::new() }
    }
}

/// The body size of the answer route.
pub fn body_limit(path: &str) -> Option<usize> {
    path.strip_prefix("/api/voice-question/")?.strip_suffix("/answer").map(|_| ANSWER_BODY_MAX)
}

fn no(code: u16, why: &str) -> Out {
    answer(code, json!({"ok": false, "why": why}))
}

fn label_of(option: &Value) -> Option<&str> {
    option.as_str().or_else(|| option.get("label").and_then(Value::as_str))
}

fn text_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// A question the answer route can check: its text, and at least one option, each with a label.
fn question_ok(q: &Value) -> bool {
    text_of(q, "question").is_some() && q.get("options").and_then(Value::as_array).is_some_and(|o| !o.is_empty() && o.iter().all(|o| label_of(o).is_some()))
}

/// The answer to the hook. The request has passed the local checks (`routes::post`).
pub fn ask(app: &Arc<App>, req: &Req) -> Out {
    let p: Value = match serde_json::from_slice(&req.body) {
        Ok(p) => p,
        Err(_) => return no(400, "bad json"), // fallback: a body that is not JSON is refused with 400, never read as something else
    };
    let held_for_voice = match ask_holds(app.ctx.state.dir(), app.ctx.cfg.voice_call_url.as_deref(), when::now()) {
        Ok(h) => h,
        Err(e) => return no(500, &e),
    };
    if !held_for_voice {
        return answer(200, json!({"state": "off"}));
    }
    let (Some(session), Some(tool_use_id), Some(questions)) = (text_of(&p, "session_id"), text_of(&p, "tool_use_id"), p.get("questions").and_then(Value::as_array)) else {
        return no(400, "send session_id, tool_use_id and questions");
    };
    if questions.is_empty() || !questions.iter().all(question_ok) {
        return no(400, "each question needs its text and options with labels");
    }
    let id = match new_id() {
        Ok(i) => i,
        Err(e) => return no(500, &e),
    };
    let held = &app.voice_q;
    let asked = when::now();
    let ask = Ask { session: session.into(), tool_use_id: tool_use_id.into(), questions: questions.clone(), asked, until: asked + held.wait.as_secs_f64(), answers: None };
    let mut asks = held.asks.lock().expect("voice question lock");
    asks.insert(id.clone(), ask);
    app.wake();
    let (mut asks, _) = held.answered.wait_timeout_while(asks, held.wait, |a| a[&id].answers.is_none()).expect("voice question lock");
    let done = asks.remove(&id).expect("only this request removes its ask");
    drop(asks);
    app.wake();
    match done.answers {
        Some(a) => answer(200, json!({"state": "answered", "answers": a})),
        None => answer(200, json!({"state": "timeout"})),
    }
}

/// Is `value` one or more of the labels, each at most once, joined by ", "? (A label may itself hold ", ".)
fn joined_from(value: &str, labels: &[&str]) -> bool {
    labels.iter().enumerate().any(|(i, l)| {
        value == *l
            || value.strip_prefix(l).and_then(|rest| rest.strip_prefix(", ")).is_some_and(|rest| {
                let mut others = labels.to_vec();
                others.remove(i);
                joined_from(rest, &others)
            })
    })
}

/// What an answer may be: made of the question's options, or (a local agent's question) any typed text.
#[derive(Clone, Copy, PartialEq)]
enum Takes {
    Options,
    FreeText,
}

/// Every question has exactly one answer, and each answer is what `takes` allows; else why not.
fn check(questions: &[Value], answers: &Map<String, Value>, takes: Takes) -> Result<(), String> {
    let texts: Vec<&str> = questions.iter().filter_map(|q| text_of(q, "question")).collect();
    if let Some(k) = answers.keys().find(|k| !texts.contains(&k.as_str())) {
        return Err(format!("no question {k:?} was asked"));
    }
    for (q, text) in questions.iter().zip(&texts) {
        let Some(v) = answers.get(*text) else { return Err(format!("the question {text:?} has no answer")) };
        let Some(v) = v.as_str() else { return Err(format!("the answer to {text:?} must be a text")) };
        let labels: Vec<&str> = q["options"].as_array().into_iter().flatten().filter_map(label_of).collect(); // fallback: `question_ok` let in only questions with a list of options
        let multi = q.get("multiSelect").and_then(Value::as_bool) == Some(true);
        if labels.contains(&v) || multi && joined_from(v, &labels) {
            continue;
        }
        match takes {
            Takes::Options => return Err(format!("{v:?} is not an option of {text:?}")),
            Takes::FreeText if v.trim().is_empty() => return Err(format!("the answer to {text:?} is empty")),
            Takes::FreeText if v.chars().count() > FREE_TEXT_MAX => return Err(format!("the answer to {text:?} is over {FREE_TEXT_MAX} characters")),
            Takes::FreeText => {}
        }
    }
    Ok(())
}

/// Every text a question shows: itself, its header, and each option's label and description. (An answer is made of the labels.)
fn texts_of(questions: &[Value]) -> Vec<&str> {
    let mut out = vec![];
    for q in questions {
        out.extend(["question", "header"].iter().filter_map(|k| text_of(q, k)));
        for o in q["options"].as_array().into_iter().flatten() { // fallback: `question_ok` let in only questions with a list of options
            out.extend(label_of(o));
            out.extend(text_of(o, "description"));
        }
    }
    out
}

/// The session's name as the status shows it; a session the last sample does not list is named by its id.
fn name_of(agents: &[Value], session: &str) -> String {
    match agents.iter().find(|a| a["id"].as_str() == Some(session)) {
        Some(a) => agent_title(a),
        None => format!("session {}", session.chars().take(8).collect::<String>()),
    }
}

fn sampled_agents(app: &App) -> Vec<Value> {
    match app.latest() {
        Some(Ok(s)) => s.v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default(), // fallback: no agents block means no sessions, so names come from the ids
        _ => vec![], // fallback: before the first sample, or after a failed one, sessions are named by their ids
    }
}

/// The Map line of a voice answer: the session, then each question's header (else its text) and the chosen label.
fn title(app: &App, ask: &Ask, answers: &Map<String, Value>) -> String {
    let parts: Vec<String> = ask
        .questions
        .iter()
        .filter_map(|q| {
            let text = text_of(q, "question")?;
            let head = text_of(q, "header").unwrap_or(text); // fallback: a question with no header is named by its text
            Some(format!("{head}: {}", answers.get(text)?.as_str()?))
        })
        .collect();
    format!("answer to {}, {}", name_of(&sampled_agents(app), &ask.session), parts.join("; "))
}

/// `POST /api/voice-question/<id>/answer`, or None for another path.
pub fn answer_route(app: &Arc<App>, req: &Req, path: &str) -> Option<Out> {
    let id = path.strip_prefix("/api/voice-question/")?.strip_suffix("/answer")?;
    Some(give(app, req, id))
}

fn give(app: &Arc<App>, req: &Req, id: &str) -> Out {
    let body = match read_body(req, ANSWER_BODY_MAX) {
        Ok(b) => b,
        Err((c, why)) => return no(c, why),
    };
    let held = &app.voice_q;
    let mut asks = held.asks.lock().expect("voice question lock");
    let now = when::now();
    let Some(ask) = asks.get_mut(id).filter(|a| id_ok(id) && a.answers.is_none() && a.until > now) else {
        drop(asks);
        return give_local(app, req, id, &body, now);
    };
    let Some(answers) = body.get("answers").and_then(Value::as_object) else { return no(422, "send {\"answers\": {question: label}}") };
    if let Err(why) = check(&ask.questions, answers, Takes::Options) {
        return no(422, &why);
    }
    // with `voice_acts_need_tap` the ask stays held for the tap; else the spoken yes answers it and the Map line marks it
    let cannot_be_undone = actor(req) != PAGE_ACTOR && needs_tap(&texts_of(&ask.questions));
    if cannot_be_undone && app.ctx.cfg.voice_acts_need_tap {
        return no(409, "this question needs a tap in the app: it names something hard to undo, so voice may not answer it");
    }
    // written before the held request is released, so a failed write gives the session no answer
    if actor(req) != PAGE_ACTOR {
        let mark = if cannot_be_undone { " (cannot be undone)" } else { "" };
        if let Err(e) = log_run(app, &format!("{}{mark}", title(app, ask, answers)), &req.path(), &Map::new(), now) {
            return no(500, &e);
        }
    }
    ask.answers = Some(answers.clone());
    held.answered.notify_all();
    answer(200, json!({"ok": true}))
}

const NO_QUESTION: &str = "no such question waits (unknown, answered or expired)";
/// A Claude question that is still open but no longer held: only a tap in the app answers it.
pub const LAPSED: &str = "this question is still open, but its voice window has passed (no voice_until, or voice_until is past): the user answers it with a tap in the app";

/// The answer to a local agent's open question.
fn give_local(app: &Arc<App>, req: &Req, id: &str, body: &Map<String, Value>, now: f64) -> Out {
    let agents = match nudge::agents_of(app) {
        Ok(a) => a,
        Err(e) => return no(500, &e),
    };
    let home = provider::local_home(app.ctx.state.dir());
    let open = open_questions(&agents);
    let same_id: Vec<&Value> = open.iter().filter(|q| q["id"].as_str() == Some(id)).collect();
    if same_id.is_empty() {
        return no(404, NO_QUESTION);
    }
    let is_local = |q: &&Value| q["session"].as_str().is_some_and(|s| provider::is_local(&home, s));
    let Some(&first_local) = same_id.iter().find(|q| is_local(q)) else {
        // a Claude question listed by its tool use id: no hook holds it (its voice_until passed, or it was never held)
        return no(409, LAPSED);
    };
    // a model may reuse its tool call ids, so the page names the session too; voice may answer none of these and is refused below
    let q = if actor(req) == PAGE_ACTOR {
        let Some(session) = body.get("session").and_then(Value::as_str) else { return no(422, "send the question's session with the answer") };
        let Some(&q) = same_id.iter().find(|q| is_local(q) && q["session"].as_str() == Some(session)) else { return no(404, "that session has no such question waiting") };
        q
    } else {
        first_local
    };
    let Some(answers) = body.get("answers").and_then(Value::as_object) else { return no(422, "send {\"answers\": {question: label}}") };
    let Some(questions) = q["questions"].as_array() else { return no(500, "the open question has no list of questions") };
    if let Err(why) = check(questions, answers, Takes::FreeText) {
        return no(422, &why);
    }
    if actor(req) != PAGE_ACTOR {
        return no(409, "a local agent's question is answered in the app only");
    }
    let text = questions.iter().filter_map(|x| answers.get(text_of(x, "question")?)?.as_str()).collect::<Vec<_>>().join("\n");
    let session = q["session"].as_str().expect("found by it");
    let kind = provider::Inbox::Answer { question: id };
    if let Err(e) = provider::deliver(&home, session, provider::DASHBOARD, kind, &text, now) {
        return no(500, &e.to_string());
    }
    app.wake();
    answer(200, json!({"ok": true}))
}

/// The question as the page draws it (`agents::text::ask_brief`'s shape), with nothing clipped: voice answers with these texts.
fn shaped(q: &Value) -> Value {
    let options: Vec<Value> = q["options"]
        .as_array()
        .into_iter()
        .flatten() // fallback: `question_ok` let in only questions with a list of options
        .filter_map(|o| Some(json!({"label": label_of(o)?, "description": text_of(o, "description").unwrap_or("")}))) // fallback: an option with no description has none
        .collect();
    json!({"question": q["question"], "header": text_of(q, "header").unwrap_or(""), "multi": q.get("multiSelect").and_then(Value::as_bool) == Some(true), "options": options}) // fallback: a question with no header has none
}

/// Adds the held asks to the status' open questions, each in place of the scanned entry of the same tool use, and marks the entries
/// of local sessions.
pub fn add_open(app: &App, open: &mut Vec<Value>, agents: &[Value]) {
    let asks = app.voice_q.asks.lock().expect("voice question lock");
    for (id, a) in asks.iter().filter(|(_, a)| a.answers.is_none()) {
        open.retain(|e| !(e["session"].as_str() == Some(a.session.as_str()) && e["id"].as_str() == Some(a.tool_use_id.as_str())));
        let url = agents.iter().find(|x| x["id"].as_str() == Some(a.session.as_str())).and_then(|x| x.get("open_url")).cloned().unwrap_or(Value::Null); // fallback: a session with no link shows null, as the other entries
        open.push(json!({"id": id, "session": a.session, "agent": name_of(agents, &a.session), "open_url": url, "t": a.asked,
                         "questions": a.questions.iter().map(shaped).collect::<Vec<_>>(), "voice_until": a.until}));
    }
    // a local agent has no app: the page draws answer buttons for its questions
    let home = provider::local_home(app.ctx.state.dir());
    for e in open.iter_mut() {
        if e["session"].as_str().is_some_and(|s| provider::is_local(&home, s)) {
            e["local"] = json!(true);
        }
    }
    open.sort_by(|a, b| a["t"].as_f64().unwrap_or(0.0).total_cmp(&b["t"].as_f64().unwrap_or(0.0))); // fallback: a question always has a time
}
