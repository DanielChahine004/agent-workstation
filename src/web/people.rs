//! `GET /api/people` and `POST /api/people/item`: the People page (`core/people.rs`). The status carries the answer's version
//! (`people_ver`) and the open count (`people_open`), never a name. Marking an item is the user's tap alone, checked as the
//! Approve tap is: a one-use page token in a request the browser marks as the page's own.

use super::docs::routes::page_body;
use super::http::{Out, Req};
use super::routes::actor;
use super::App;
use crate::core::people::{self, Book, ItemId, ItemState, PersonId};
use crate::core::state::is_shadow;
use crate::core::when;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub const ITEM_PATH: &str = "/api/people/item";
pub const BODY_MAX: usize = 1024;

/// The route's answer: the book, each item with its project's shown name, and the open count.
pub fn answer(book: &Book) -> Value {
    let mut v = serde_json::to_value(book).expect("a book is JSON");
    for (p, person) in book.people.iter().enumerate() {
        for (i, item) in person.items.iter().enumerate() {
            if let Some(label) = super::labels::project_label(item.project.as_deref()) {
                v["people"][p]["items"][i]["project_label"] = json!(label);
            }
        }
    }
    v["open"] = json!(book.open_count());
    v
}

pub fn get(app: &Arc<App>) -> Out {
    match people::load(app.ctx.state.dir()) {
        Ok(book) => Out::json(200, &answer(&book)).header("Cache-Control", "no-store"),
        Err(e) => {
            eprintln!("job serve: people: {e}");
            Out::text(500, &e)
        }
    }
}

#[derive(Deserialize)]
struct Tap {
    person: PersonId,
    item: ItemId,
    state: ItemState,
}

pub fn post_item(app: &Arc<App>, req: &Req) -> Out {
    if is_shadow() {
        return Out::json(409, &json!({"error": "shadow mode: use the live dashboard"}));
    }
    let body = match page_body(app, req, BODY_MAX) {
        Ok(b) => b,
        Err(o) => return o,
    };
    let tap: Tap = match serde_json::from_value(Value::Object(body)) {
        Ok(t) => t,
        Err(e) => return Out::text(400, &format!("send person, item and state (open, raised or dropped): {e}")),
    };
    match people::write(app.ctx.state.dir(), |b| b.set_state(&tap.person, &tap.item, tap.state, actor(req), when::now())) {
        Ok(()) => {
            app.wake();
            Out::json(200, &json!({"ok": true}))
        }
        Err(e) => Out::text(400, &e),
    }
}
