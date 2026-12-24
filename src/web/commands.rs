//! The command cards' routes (`crate::cmdcard`): the list, a deletion's files, Run (the page's own request with a one-use token) and Dismiss.

use super::http::{Out, Req};
use super::App;
use crate::cmdcard::{result_message, run, tap, CardError, Store};
use crate::core::when;
use serde_json::{json, Value};
use std::sync::Arc;

pub const BODY_MAX: usize = 4096;

fn out(r: Result<Value, CardError>) -> Out {
    match r {
        Ok(v) => Out::json(200, &v),
        Err(e) => Out::text(e.code, &e.msg),
    }
}

/// `GET /api/commands`
pub fn list(app: &Arc<App>) -> Out {
    out(Store::of(&app.ctx).records(when::now()).map(|r| json!({"cards": r})))
}

/// `GET /api/command-files/<id>`
pub fn files(app: &Arc<App>, id: &str) -> Out {
    out(Store::of(&app.ctx).files(id))
}

/// `POST /api/command/{run,dismiss}` (the Host and CSRF checks are the caller's).
pub fn post(app: &Arc<App>, req: &Req, path: &str) -> Out {
    let body = match super::routes::read_body(req, BODY_MAX) {
        Ok(b) => b,
        Err((c, t)) => return Out::text(c, t),
    };
    let word = |k: &str| body.get(k).and_then(Value::as_str);
    let store = Store::of(&app.ctx);
    let r = if path == "/api/command/dismiss" {
        word("id").ok_or_else(|| CardError::new(400, "id must be text")).and_then(|id| store.dismiss(id, when::now()))
    } else {
        tap(req.header("Sec-Fetch-Site"), req.header("X-Page-Token"), &app.tokens, when::now()).and_then(|()| {
            let (Some(id), Some(shown)) = (word("id"), word("shown")) else { return Err(CardError::new(400, "id and shown must be text")) };
            let (rec, job) = store.claim(id, shown, when::now())?;
            start(app, store, id.to_string(), job)?;
            Ok(rec)
        })
    };
    app.wake();
    out(r)
}

fn start(app: &Arc<App>, store: Store, id: String, job: run::Job) -> Result<(), CardError> {
    let (app, kept, rid) = (app.clone(), store.clone(), id.clone());
    let work = move || {
        let e = run::run(&job, run::LIMIT_S).unwrap_or_else(|e| run::Ended { ok: false, result: format!("It did not run: {e}."), out: String::new() }); // fallback: a run that could not start is a failed card that names the cause
        match store.finish(&id, &e, when::now()) {
            Ok(r) => tell(&app, &store, &r),
            Err(e) => eprintln!("command card {id}: its result could not be stored: {e}"),
        }
        app.wake();
    };
    match std::thread::Builder::new().name("command-card".into()).spawn(work) {
        Ok(_) => Ok(()),
        Err(e) => {
            let end = run::Ended { ok: false, result: format!("It did not run: no thread: {e}."), out: String::new() };
            kept.finish(&rid, &end, when::now())?;
            Err(CardError::new(500, end.result))
        }
    }
}

/// Give the session that asked the result, the way a chat reply goes. A send that fails is logged, and the card does not claim it.
fn tell(app: &Arc<App>, store: &Store, r: &Value) {
    let id = r["id"].as_str().unwrap_or("?").to_string(); // fallback: only the log line uses it
    let Some(session) = r["session"].as_str() else { return };
    let sent = super::nudge::agents_of(app).and_then(|agents| {
        let m = result_message(r).map_err(|e| e.to_string())?;
        let (store, id) = (store.clone(), id.clone());
        let done = Box::new(move |ok: &[String], bad: &[Value]| {
            if ok.is_empty() {
                eprintln!("command card {id}: the session was not told: {bad:?}");
            } else if let Err(e) = store.told(&id) {
                eprintln!("command card {id}: {e}");
            }
        });
        let (code, v) = super::nudge::say_request_with(app, &agents, Some(&json!(session)), Some(&json!(m)), when::now(), "The user tapped Run in the dashboard:", "chat", Some(done));
        if code == 200 { Ok(()) } else { Err(v.to_string()) }
    });
    if let Err(e) = sent {
        eprintln!("command card {id}: the session was not told: {e}");
    }
}
