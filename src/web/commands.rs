//! The command cards' routes (`crate::cmdcard`): the list, a deletion's files, Run (the page's own request with a one-use token) and Dismiss.

use super::http::{Out, Req};
use super::App;
use crate::cmdcard::{result_message, run, tap, CardError, Store};
use crate::core::when;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

pub const BODY_MAX: usize = 4096;

fn out(r: Result<Value, CardError>) -> Out {
    match r {
        Ok(v) => Out::json(200, &v),
        Err(e) => Out::text(e.code, &e.msg),
    }
}

/// `GET /api/commands`
pub fn list(app: &Arc<App>) -> Out {
    let recs = Store::of(&app.ctx).records(when::now()).and_then(|mut recs| {
        let agents = super::nudge::agents_of(app).map_err(|e| CardError::new(500, e))?;
        for r in recs.iter_mut() {
            // who really hears the result, beside the name the agent gave
            let name = agents.iter().find(|a| r["session"].is_string() && a["id"] == r["session"]).map(|a| a["name"].clone());
            r["session_name"] = json!(name);
        }
        Ok(json!({"cards": recs}))
    });
    out(recs)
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
            Ok(r) => {
                app.wake();
                tell(&app, &store, &r);
            }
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

/// Give the session that asked the result, the way a chat reply goes: again after the send gap when another message just went. The card then says
/// whether it was told.
fn tell(app: &Arc<App>, store: &Store, r: &Value) {
    let id = r["id"].as_str().unwrap_or("?").to_string(); // fallback: only the log line uses it
    let Some(session) = r["session"].as_str() else { return };
    let send = || -> Result<bool, String> {
        let m = result_message(r).map_err(|e| e.to_string())?;
        for _ in 0..4 {
            let agents = super::nudge::agents_of(app)?;
            let (tx, rx) = std::sync::mpsc::channel();
            let done = Box::new(move |ok: &[String], bad: &[Value]| {
                // fallback: a receiver that gave up waiting is no error for the send
                let _ = tx.send(if ok.is_empty() { Err(format!("{bad:?}")) } else { Ok(true) });
            });
            let (code, v) = super::nudge::say_request_with(app, &agents, Some(&json!(session)), Some(&json!(m)), when::now(), "Message from the workstation:", "chat", Some(done));
            match code {
                200 => return rx.recv_timeout(Duration::from_secs(300)).map_err(|_| "no answer in 5 minutes".to_string())?,
                429 => std::thread::sleep(Duration::from_secs(21)),
                _ => return Err(v.to_string()),
            }
        }
        Err("other messages kept the line busy".into())
    };
    // fallback: a send that fails is logged, and the card says that the session was not told
    let told = send().unwrap_or_else(|e| {
        eprintln!("command card {id}: the session was not told: {e}");
        false
    });
    if let Err(e) = store.told(&id, told) {
        eprintln!("command card {id}: {e}");
    }
}
