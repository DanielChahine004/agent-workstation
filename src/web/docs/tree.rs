//! `GET /api/tree/<p>`, `GET /api/tree/<p>/step/<id>`, `POST /api/tree/<p>/step/<id>/approve|answer`, `POST /api/tree/approve-batch`,
//! `POST /api/wait-item/<p>/<id>/done`: the decision tree of a
//! project (`core/tree.rs`). The caller has already checked Host and, for a POST, CSRF (the page's own header): `ok` and
//! `reply` are written only here. Voice may do both (the user, 25 Dec 2026), and the step says so (`via`); with the config key
//! `voice_acts_need_tap`, `approve` is `never` and `core/tap_only.rs` says which answers need the tap.

use super::files::doc_file;
use crate::cli::facts;
use crate::cli::step::unproven;
use super::util::{quote_all, unquote_strict};
use super::Docs;
use crate::core::aside::{Aside, Change, Condition};
use crate::core::batch::Rev;
use crate::core::tap_only::By;
use crate::core::tree::{self, Step, TreeError};
use crate::core::waititem;
use crate::web::http::{Out, Req};
use crate::web::routes::{actor, read_body, PAGE_ACTOR};
use crate::web::App;
use serde_json::{json, Map, Value};
use std::path::PathBuf;

/// `REPLY_MAX` characters, each at worst a 12-byte escaped surrogate pair, and the JSON around them.
pub const ANSWER_BODY_MAX: usize = tree::REPLY_MAX * 12 + 100;

fn refuse(e: TreeError) -> Out {
    let code = match &e {
        TreeError::NoFile | TreeError::NoStep(_) => 404,
        TreeError::Invalid(_) => 422,
        TreeError::Refused(_) => 409,
        TreeError::Io(cause) => {
            eprintln!("job serve: tree: {cause}");
            500
        }
    };
    Out::text(code, &e.to_string())
}

/// The folder of project `seg`, once its tree file passed the checks of `/api/plan-doc/<p>/file` (no link out of the project).
fn folder(docs: &Docs, seg: &str) -> Result<(String, PathBuf), Out> {
    let none = || Out::text(404, "There is no such project.");
    let name = unquote_strict(seg).ok_or_else(none)?;
    let dir = docs.roots.doc_dir(&name).map_err(|e| refuse(TreeError::Io(e)))?.ok_or_else(none)?;
    doc_file(Some(&dir), Some(tree::FILE)).map_err(|e| Out::text(e.code, &e.msg))?;
    Ok((name, dir))
}

fn fig_base(name: &str) -> String {
    format!("/api/plan-doc/{}/file?path=", quote_all(name))
}

fn reply(v: &Value) -> Out {
    Out::json(200, v).header("Cache-Control", "no-cache")
}

pub fn get(app: &App, docs: &Docs, path: &str) -> Out {
    let ctx = &app.ctx;
    let parts: Vec<&str> = path.split('/').skip(3).collect();
    let (seg, id) = match parts.as_slice() {
        [p] => (p, None),
        [p, "step", id] => (p, Some(*id)),
        _ => return Out::text(404, "not found"),
    };
    let (name, dir) = match folder(docs, seg) {
        Ok(x) => x,
        Err(o) => return o,
    };
    let t = match tree::load(&dir) {
        Ok(t) => t,
        Err(e) => return refuse(e),
    };
    let failed = |e: crate::cli::ctx::Fail| refuse(TreeError::Io(crate::core::Error::Other(crate::cli::ctx::describe(&e))));
    // a read: the records are not reconciled here (the status poll does that)
    let found = match app.records() {
        Ok(scan) => facts::Records::of(scan),
        Err(e) => return failed(e.into()),
    };
    let steps: Vec<&Step> = t.steps.iter().collect();
    let (facts, bad) = match facts::step_facts(ctx, &dir, &t, &found.jobs).and_then(|f| Ok((f, unproven(ctx, &dir, &steps, &found)?))) {
        Ok(x) => x,
        Err(e) => return failed(e),
    };
    let with_facts = |s: &Step| {
        let mut o = s.obj.clone();
        if let Some(f) = facts.get(s.id()) {
            o.insert("facts".into(), f.json());
        }
        if let Some(why) = bad.get(s.id()) {
            o.insert("unproven".into(), json!(why));
        }
        o
    };
    let Some(id) = id else {
        let steps: Vec<Value> = t.steps.iter().map(|s| Value::Object(with_facts(s))).collect();
        let mut all = json!({"steps": steps, "fig_base": fig_base(&name)});
        if let Some(bad) = found.json() {
            all["bad_records"] = bad;
        }
        return reply(&all);
    };
    let id = unquote_strict(id);
    let Some(step) = id.as_deref().and_then(|i| t.step(i)) else { return Out::text(404, "no such step") };
    let mut v = with_facts(step);
    let by: Vec<&str> = t.revised_by(step.id()).collect();
    if !by.is_empty() {
        v.insert("revised_by".into(), json!(by));
    }
    if let Some(bad) = found.json() {
        v.insert("bad_records".into(), bad);
    }
    // what voice sends back to approve this plan: the version it read (`core::batch::rev` of the step as written)
    v.insert("rev".into(), json!(crate::core::batch::rev(&step.obj).0));
    let parent_short = step.parent().and_then(|p| t.step(p)).and_then(|p| p.text("short"));
    v.insert("parent_short".into(), json!(parent_short));
    v.insert("kids".into(), t.steps.iter().filter(|s| s.parent() == Some(step.id())).map(Step::id).collect());
    let urls: Vec<String> = step.obj.get("figs").and_then(Value::as_array).into_iter().flatten().map(|f| format!("{}{}", fig_base(&name), quote_all(f["path"].as_str().expect("a parsed fig has a path")))).collect(); // fallback: a step with no figs has no picture links
    v.insert("fig_urls".into(), json!(urls));
    reply(&Value::Object(v))
}

fn step_of(docs: &Docs, seg: &str, id: &str) -> Result<(PathBuf, String), Out> {
    let (_, dir) = folder(docs, seg)?;
    let id = unquote_strict(id).ok_or_else(|| Out::text(404, "no such step"))?;
    Ok((dir, id))
}

fn written(done: Result<(), TreeError>) -> Out {
    match done {
        Ok(()) => Out::json(200, &json!({"ok": true})),
        Err(e) => refuse(e),
    }
}

fn by_of(req: &Req) -> By {
    if actor(req) == PAGE_ACTOR { By::Tap } else { By::Voice }
}

/// The user's answer to a step (the route also serves voice, so it takes no page token).
pub fn answer(docs: &Docs, req: &Req, seg: &str, id: &str) -> Out {
    let (dir, id) = match step_of(docs, seg, id) {
        Ok(x) => x,
        Err(o) => return o,
    };
    let body = match read_body(req, ANSWER_BODY_MAX) {
        Ok(b) => b,
        Err((code, text)) => return Out::text(code, text),
    };
    let text = body.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty() && t.chars().count() <= tree::REPLY_MAX);
    let Some(text) = text else { return Out::text(400, &format!("send {{\"text\": ...}} of 1 to {} characters", tree::REPLY_MAX)) };
    let by = by_of(req);
    written(tree::answer(&dir, &id, text, by, docs.config().voice_acts_need_tap))
}

/// The Approve tap on one step. `body` passed the page-token check; the list's row also sends `rev`, the step it drew.
pub fn approve(docs: &Docs, req: &Req, body: &Map<String, Value>, seg: &str, id: &str) -> Out {
    let (dir, id) = match step_of(docs, seg, id) {
        Ok(x) => x,
        Err(o) => return o,
    };
    written(match body.get("rev") {
        // voice names the version it read back: none is read as a changed one
        None if by_of(req) == By::Voice => tree::approve_seen(&dir, &id, &Rev(String::new()), By::Voice),
        None => tree::approve(&dir, &id, by_of(req)),
        Some(Value::String(r)) => tree::approve_seen(&dir, &id, &Rev(r.clone()), by_of(req)),
        Some(_) => return Out::text(400, "\"rev\" must be a string"),
    })
}

/// The most plans one batch tap approves, and its body's size.
const BATCH_MAX: usize = 100;
pub const BATCH_BODY_MAX: usize = BATCH_MAX * 700;

/// `POST /api/tree/approve-batch` `{"steps": [{"project", "id", "rev"}]}`: each step is judged again as it is written now; the
/// eligible ones are approved, the others come back with why.
pub fn batch(docs: &Docs, req: &Req, body: &Map<String, Value>) -> Out {
    let asked: Option<Vec<(&str, &str, &str)>> = body.get("steps").and_then(Value::as_array).filter(|a| (1..=BATCH_MAX).contains(&a.len()))
        // voice names each version it read back: none is read as a changed one (refused step by step, with why)
        .and_then(|a| a.iter().map(|s| Some((s.get("project")?.as_str()?, s.get("id")?.as_str()?, match s.get("rev") {
            None if by_of(req) == By::Voice => "",
            rev => rev?.as_str()?,
        }))).collect());
    let Some(asked) = asked else { return Out::text(400, &format!("send {{\"steps\": [{{\"project\", \"id\", \"rev\"}}]}} of 1 to {BATCH_MAX} steps")) };
    let (mut approved, mut refused) = (vec![], vec![]);
    for (project, id, rev) in asked {
        let done = folder(docs, &quote_all(project))
            .map_err(|o| String::from_utf8_lossy(&o.body).into_owned())
            .and_then(|(_, dir)| tree::approve_batch(&dir, id, &Rev(rev.to_string()), by_of(req)).map_err(|e| e.to_string()));
        match done {
            Ok(()) => approved.push(json!({"project": project, "id": id})),
            Err(why) => refused.push(json!({"project": project, "id": id, "why": why})),
        }
    }
    reply(&json!({"approved": approved, "refused": refused}))
}

/// `POST /api/wait-item/<project>/<id>/done`: the Done button of an outside item removes its line.
pub fn item_done(docs: &Docs, seg: &str, id: &str) -> Out {
    let none = || Out::text(404, "There is no such project.");
    let Some(name) = unquote_strict(seg) else { return none() };
    let dir = match docs.roots.doc_dir(&name) {
        Ok(Some(d)) => d,
        Ok(None) => return none(),
        Err(e) => return refuse(TreeError::Io(e)),
    };
    if let Err(e) = doc_file(Some(&dir), Some(waititem::FILE)) {
        return Out::text(e.code, &e.msg);
    }
    let Some(id) = unquote_strict(id) else { return Out::text(404, "no such item") };
    match waititem::done(&dir, &id) {
        Ok(()) => reply(&json!({"ok": true})),
        Err(e @ waititem::ItemError::NoItem(_)) => Out::text(404, &e.to_string()),
        Err(e @ waititem::ItemError::Invalid(_)) => Out::text(422, &e.to_string()),
        Err(waititem::ItemError::Io(cause)) => {
            eprintln!("job serve: wait-item: {cause}");
            Out::text(500, &cause.to_string())
        }
    }
}

pub const ASIDE_BODY_MAX: usize = 2048;
/// What the page's two buttons say of an item they bring back; a session says its own through `job`.
const BACK_REASONS: [&str; 2] = ["you said it happened", "brought back"];

fn aside_refused(e: waititem::ItemError) -> Out {
    match e {
        waititem::ItemError::NoItem(_) => Out::text(404, &e.to_string()),
        waititem::ItemError::Invalid(m) => Out::text(409, &m),
        waititem::ItemError::Io(cause) => {
            eprintln!("job serve: aside: {cause}");
            Out::text(500, &cause.to_string())
        }
    }
}

/// An item put aside or brought back: where it is, and the words a message to its session needs.
pub struct Asided {
    pub name: String,
    pub dir: PathBuf,
    /// "step" (a tree step) or "item" (a line of plan/waiting.jsonl).
    pub kind: &'static str,
    pub id: String,
    pub what: String,
    pub record: Aside,
}

/// `POST /api/aside` `{"project", "kind", "id", "until" | "when"}` and `POST /api/aside/back` `{"project", "kind", "id", "reason"}`.
pub fn aside(docs: &Docs, body: &Map<String, Value>, back: bool) -> Result<Asided, Out> {
    let text = |k: &str| match body.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(Out::text(400, &format!("\"{k}\" must be text"))),
    };
    let bad = || Out::text(400, "send {\"project\", \"kind\": \"step\" or \"item\", \"id\"} and the condition or reason");
    let (Some(project), Some(kind), Some(id)) = (text("project")?, text("kind")?, text("id")?) else { return Err(bad()) };
    let kind = match kind {
        "step" => "step",
        "item" => "item",
        _ => return Err(bad()),
    };
    let change = if back {
        let why = text("reason")?.filter(|r| BACK_REASONS.contains(r)).ok_or_else(|| Out::text(400, &format!("\"reason\" must be one of {BACK_REASONS:?}")))?;
        Change::Back(why.to_string())
    } else {
        Change::Put(Condition::from_parts(text("until")?, text("when")?).map_err(|e| Out::text(400, &e))?, None)
    };
    let none = || Out::text(404, "There is no such project.");
    let dir = docs.roots.doc_dir(project).map_err(|e| refuse(TreeError::Io(e)))?.ok_or_else(none)?;
    let file = if kind == "step" { tree::FILE } else { waititem::FILE };
    doc_file(Some(&dir), Some(file)).map_err(|e| Out::text(e.code, &e.msg))?;
    let now = crate::core::when::now();
    let (record, what) = if kind == "step" {
        let record = tree::set_aside(&dir, id, change, now).map_err(refuse)?;
        let t = tree::load(&dir).map_err(refuse)?;
        let what = t.step(id).and_then(|s| s.text("question").or_else(|| s.text("title"))).unwrap_or(id).to_string(); // fallback: a step that went since the write is named by its id
        (record, what)
    } else {
        let record = waititem::set_aside(&dir, id, change, now).map_err(aside_refused)?;
        let items = waititem::load(&dir).map_err(|e| Out::text(422, &e))?;
        let what = items.into_iter().find(|i| i.id == id).map_or_else(|| id.to_string(), |i| i.title); // fallback: an item removed since the write is named by its id
        (record, what)
    };
    Ok(Asided { name: project.to_string(), dir, kind, id: id.to_string(), what, record })
}
