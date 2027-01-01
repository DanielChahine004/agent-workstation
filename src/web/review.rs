//! The routes of the pull-request review page (`crate::review`): the list of review files, one file with its items, hashes and
//! decisions, and the user's taps: a decision on an item, the go, and the second tap a force push needs. A tap is the user's yes to
//! something that reaches other people, so each POST is taken only from the dashboard page: a same-origin request with a one-use
//! page token, as the tree's approvals are. Voice cannot run them (`route_list`: `never`). Nothing here posts or pushes.

use super::docs::routes::page_body;
use super::http::{Out, Req};
use super::App;
use crate::core::when;
use crate::review::store::Store;
use crate::review::ReviewError;
use serde_json::{json, Value};

/// The most a tap's body holds: an edited text (a pull request's whole description) and its note.
pub const BODY_MAX: usize = 262_144;

const LIST: &str = "/api/reviews";
const ONE: &str = "/api/review/";

/// `(name, what follows it)` of a path below `/api/review/`.
fn split(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix(ONE)?;
    let (name, tail) = rest.split_once('/').unwrap_or((rest, "")); // fallback: a path with nothing after the name asks for the file itself
    (!name.is_empty()).then_some((name, tail))
}

pub fn owns_get(path: &str) -> bool {
    path == LIST || split(path).is_some_and(|(_, tail)| tail.is_empty())
}

/// The body limit of a review POST route.
pub fn body_limit(path: &str) -> Option<usize> {
    split(path).is_some_and(|(_, tail)| matches!(tail, "decide" | "go" | "go/force")).then_some(BODY_MAX)
}

fn refusal(name: Option<&str>, e: &ReviewError) -> Out {
    // 422: the file itself is refused, and the page shows the reason in place of its cards
    let v = if e.code == 422 { json!({"ok": false, "name": name, "refused": e.msg, "why": e.msg}) } else { json!({"ok": false, "why": e.msg}) };
    Out::json(e.code, &v)
}

fn answer(name: Option<&str>, r: Result<Value, ReviewError>) -> Out {
    match r {
        Ok(v) => Out::json(200, &v).header("Cache-Control", "no-cache"),
        Err(e) => refusal(name, &e),
    }
}

/// `GET /api/reviews` and `GET /api/review/<name>`.
pub fn get(app: &App, path: &str) -> Out {
    let store = Store::of(&app.ctx);
    match split(path) {
        None => answer(None, store.list()),
        Some((name, _)) => answer(Some(name), store.view(name)),
    }
}

/// `POST /api/review/<name>/decide`, `/go` and `/go/force`; None when `path` is not one of them.
pub fn post(app: &App, req: &Req, path: &str) -> Option<Out> {
    let (name, tail) = split(path)?;
    if !matches!(tail, "decide" | "go" | "go/force") {
        return None;
    }
    // only the page's own tap: the token is taken before anything is read or written
    let body = match page_body(app, req, BODY_MAX) {
        Ok(b) => b,
        Err(o) => return Some(o),
    };
    let store = Store::of(&app.ctx);
    let now = when::now();
    let shown = body.get("shown").and_then(Value::as_str);
    Some(answer(Some(name), match tail {
        "decide" => store.decide(name, &body, now),
        "go" => store.go(name, shown, now),
        _ => store.confirm_force(name, shown, now),
    }))
}
