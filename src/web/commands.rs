//! The command cards' routes (`crate::cmdcard`): the list (cards, and the held jobs filed as desk commands), a deletion's files, a card's
//! output, Run and Run all (the page's own request with a one-use token), "I ran it" on a paste-only card, Start of a desk job, and Dismiss.
//! [`tick`] runs the tapped cards whose condition has come to hold.

use super::http::{etag_matches, Out, Req};
use super::{assets::sha1_hex, App};
use crate::cmdcard::{desk, result_message, run, tap, CardError, Store, When};
use crate::core::record::JobRecord;
use crate::core::state::PickCache;
use crate::core::when;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

pub const BODY_MAX: usize = 16 * 1024;
/// The most of a card's output the page gets.
const OUTPUT_MAX: u64 = 1_048_576;
/// The paths [`post`] serves.
pub const POSTS: [&str; 9] = ["/api/command/arm", "/api/command/delete-frozen", "/api/command/run", "/api/command/run-all", "/api/command/ran", "/api/command/start", "/api/command/wait-off", "/api/command/dismiss", "/api/command/job-dismiss"];

/// The ended desk jobs the user dismissed, by id.
pub(super) const HIDDEN_FILE: &str = "desk_jobs_dismissed.json";

/// The job records [`list`] needs, of all there are: those a card may wait for, and the desk commands.
pub fn list_jobs() -> PickCache {
    PickCache::new(|j| j.is_live() || j.contains(desk::KEY))
}

fn out(r: Result<Value, CardError>) -> Out {
    match r {
        Ok(v) => Out::json(200, &v),
        Err(e) => Out::text(e.code, &e.msg),
    }
}

/// `GET /api/commands`, with an ETag: a client whose `If-None-Match` names the answer gets a 304. The answer is made anew at each
/// request, so it is never behind a tap; [`list_jobs`] keeps that cheap.
pub fn list(app: &Arc<App>, req: &Req) -> Out {
    let recs = Store::of(&app.ctx).records(when::now()).and_then(|mut recs| {
        let agents = super::nudge::agents_of(app).map_err(|e| CardError::new(500, e))?;
        // who really hears the result, beside the name the agent gave
        let named = |session: &Value| agents.iter().find(|a| session.is_string() && a["id"] == *session).map(|a| a["name"].clone());
        let store = Store::of(&app.ctx);
        let picked = app.card_jobs.lock().expect("card jobs lock").scan(&app.ctx.state).map_err(|e| CardError::new(500, format!("cannot read the jobs: {e}")))?;
        let live: Vec<JobRecord> = picked.iter().filter(|j| j.is_live()).cloned().collect();
        for r in recs.iter_mut() {
            r["session_name"] = json!(named(&r["session"]));
            // the jobs a card waits for, by the session that runs each
            let when = When::parse(r["when"].as_str().unwrap_or(""))?; // fallback: a card without the field waits for nothing
            // only a ready card waits: an ended one's answer does not change with the jobs, so its version need not
            let blocking = if r["status"] == "ready" { when.blocking(&live) } else { vec![] };
            r["waits_on"] = json!(blocking.iter().map(|j| waiting_job(j, &named)).collect::<Vec<_>>());
            r["has_output"] = json!(run::kept(&store.log(r["id"].as_str().unwrap_or(""))).is_file()); // fallback: a card without an id has no output file
        }
        // the held jobs filed as desk commands, and those that ran in the last day
        let hidden = desk_hidden(&store)?;
        let mut jobs = vec![];
        for j in picked.iter().filter(|j| !hidden.contains(&j.id().to_string())) {
            if let Some(mut v) = desk::view(j, &app.ctx.state, when::now())? {
                v["session_name"] = json!(named(&v["session"]));
                jobs.push(v);
            }
        }
        Ok(json!({"cards": recs, "jobs": jobs}))
    });
    match recs {
        Ok(v) => unless_held(req, Out::json(200, &v)),
        Err(e) => out(Err(e)),
    }
}

/// `full` with the ETag of its body, or a 304 when the client holds that body.
fn unless_held(req: &Req, full: Out) -> Out {
    let etag = sha1_hex(&[b"commands", &full.body])[..16].to_string();
    let tag = format!("\"{etag}\"");
    if etag_matches(req.header("If-None-Match"), &etag) {
        return Out { code: 304, body: vec![], ctype: None, gz: false, encoded: false, headers: vec![("ETag".into(), tag)], bare: None };
    }
    full.header("ETag", &tag)
}

/// One job a card waits for, as the card names it.
fn waiting_job(j: &JobRecord, named: &dyn Fn(&Value) -> Option<Value>) -> Value {
    let s = |k: &str| j.str(k).unwrap_or(""); // fallback: a record without the field shows it empty
    let what = [s("why"), s("name")].into_iter().find(|t| !t.is_empty());
    json!({"id": j.id(), "by": s("by"), "session_name": named(&json!(j.str("session"))), "project": s("project"), "what": what, "state": j.state()})
}

/// The ended desk jobs the user dismissed from the view (the job records themselves stay).
fn desk_hidden(store: &Store) -> Result<Vec<String>, CardError> {
    let p = store.state.dir().join(HIDDEN_FILE);
    match std::fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| CardError::new(500, format!("{} is not a list of job IDs: {e}", p.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(CardError::new(500, format!("cannot read {}: {e}", p.display()))),
    }
}

/// `GET /api/command-output/<id>`: all a card's command printed, or for a deletion every path that went.
pub fn output(app: &Arc<App>, id: &str) -> Out {
    match Store::of(&app.ctx).output(id, OUTPUT_MAX) {
        Ok(t) => Out::new(200, t, "text/plain; charset=utf-8").header("Cache-Control", "no-store"),
        Err(e) => Out::text(e.code, &e.msg),
    }
}

/// `GET /api/command-files/<id>`
pub fn files(app: &Arc<App>, id: &str) -> Out {
    out(Store::of(&app.ctx).files(id))
}

/// `POST /api/command/...` (the Host and CSRF checks are the caller's). Whatever runs or starts something, or speaks for the user, takes the
/// page's own tap: a same-origin request with a one-use page token, and never voice.
pub fn post(app: &Arc<App>, req: &Req, path: &str) -> Out {
    let body = match super::routes::read_body(req, BODY_MAX) {
        Ok(b) => b,
        Err((c, t)) => return Out::text(c, t),
    };
    let word = |k: &str| body.get(k).and_then(Value::as_str);
    let id = || word("id").ok_or_else(|| CardError::new(400, "id must be text"));
    let store = Store::of(&app.ctx);
    let now = when::now();
    let tapped = || {
        if super::routes::actor(req) != super::routes::PAGE_ACTOR {
            return Err(CardError::new(403, "Voice never runs a command card: only a tap on the dashboard page can."));
        }
        tap(req.header("Sec-Fetch-Site"), req.header("X-Page-Token"), &app.tokens, now)
    };
    let r = match path {
        "/api/command/dismiss" => id().and_then(|id| store.dismiss(id, now)),
        "/api/command/wait-off" => id().and_then(|id| store.disarm(id, None)),
        "/api/command/job-dismiss" => id().and_then(|id| job_dismiss(app, &store, id)),
        "/api/command/ran" => tapped().and_then(|()| {
            let r = store.ran(id()?, now)?;
            let (app, store, rec) = (app.clone(), store.clone(), r.clone());
            // fallback: with no thread the filer is not told, and the card says so
            if let Err(e) = std::thread::Builder::new().name("command-card".into()).spawn(move || tell(&app, &store, &rec)) {
                eprintln!("command card: no thread to tell the filer: {e}");
            }
            Ok(r)
        }),
        "/api/command/start" => tapped().and_then(|()| {
            let (Some(id), Some(shown)) = (word("id"), word("shown")) else { return Err(CardError::new(400, "id and shown must be text")) };
            start_desk(app, id, shown)
        }),
        "/api/command/run-all" => tapped().and_then(|()| run_all(app, &store, &body, now)),
        // a delete in a frozen folder: two taps on two routes, each with its own one-use token
        "/api/command/arm" | "/api/command/delete-frozen" => tapped().and_then(|()| {
            let (Some(id), Some(shown)) = (word("id"), word("shown")) else { return Err(CardError::new(400, "id and shown must be text")) };
            if path == "/api/command/arm" {
                return store.arm_frozen(id, shown, now);
            }
            let (rec, job) = store.claim_frozen(id, shown, now)?;
            start(app, store.clone(), id.to_string(), job)?;
            Ok(rec)
        }),
        _ => tapped().and_then(|()| {
            let (Some(id), Some(shown)) = (word("id"), word("shown")) else { return Err(CardError::new(400, "id and shown must be text")) };
            // a card that waits for a condition which does not hold takes the tap and runs later, if it is then still what was shown
            if !blocking(&store, id, now)?.is_empty() {
                // only a page that drew the wait and its jobs sends `wait`: no tap arms a run the user was not told about
                if body.get("wait") != Some(&Value::Bool(true)) {
                    return Err(CardError::new(409, "Nothing ran: this card waits for jobs to end. Read it again."));
                }
                return store.arm(id, shown, now);
            }
            let (rec, job) = store.claim(id, shown, now)?;
            start(app, store.clone(), id.to_string(), job)?;
            Ok(rec)
        }),
    };
    app.wake();
    out(r)
}

/// The IDs of the jobs the card `id` waits for now; none for a card with no condition.
fn blocking(store: &Store, id: &str, now: f64) -> Result<Vec<String>, CardError> {
    let recs = store.records(now)?;
    let r = recs.iter().find(|r| r["id"] == id).ok_or_else(|| CardError::new(404, format!("no command card {id}")))?;
    let when = When::parse(r["when"].as_str().unwrap_or(""))?; // fallback: a card without the field waits for nothing
    if when == When::Now {
        return Ok(vec![]);
    }
    Ok(when.blocking(&store.live_jobs()?).iter().map(|j| j.id().to_string()).collect())
}

/// The tap on a desk job's card: start that held job, if its command and scripts are still what the card showed.
fn start_desk(app: &Arc<App>, id: &str, shown: &str) -> Result<Value, CardError> {
    let ctx = &app.ctx;
    let bad = |e: crate::core::Error| CardError::new(500, e.to_string());
    let rec = ctx.state.read_job_opt(id).map_err(bad)?.ok_or_else(|| CardError::new(404, format!("no job {id}")))?;
    let v = desk::view(&rec, &ctx.state, when::now())?.ok_or_else(|| CardError::new(404, format!("{id} is no desk command")))?;
    if v["status"] != "ready" {
        return Err(CardError::new(409, format!("{id} is {}, not waiting", rec.state())));
    }
    if let Some(e) = v["error"].as_str() {
        return Err(CardError::new(409, format!("Nothing started: {e}")));
    }
    if v["shown"] != shown || shown.is_empty() {
        return Err(CardError::new(409, "Nothing started: the command or a script it names changed after the card was shown. Read it again."));
    }
    // what the tap saw goes on the record: the runner compares it once more just before the command runs
    ctx.state.update_job(id, |r| {
        if let Some(mut d) = r.get(desk::KEY).cloned() {
            d[desk::TAPPED] = json!(shown);
            r.set(desk::KEY, d);
        }
    }).map_err(bad)?;
    match crate::cli::held::start_job_desk(ctx, id, super::routes::PAGE_ACTOR) {
        Ok((true, _)) => Ok(v),
        Ok((false, why)) => Err(CardError::new(409, format!("Nothing started: {why}"))),
        Err(f) => Err(CardError::new(500, format!("Nothing started: {}", crate::cli::ctx::describe(&f)))),
    }
}

/// Take an ended desk job out of the view; its record stays.
fn job_dismiss(app: &Arc<App>, store: &Store, id: &str) -> Result<Value, CardError> {
    let rec = app.ctx.state.read_job_opt(id).map_err(|e| CardError::new(500, e.to_string()))?.ok_or_else(|| CardError::new(404, format!("no job {id}")))?;
    if !rec.contains(desk::KEY) || rec.state() == "held" || rec.is_live() {
        return Err(CardError::new(409, "only a desk command that has ended can be dismissed here; cancel a waiting one as any held job"));
    }
    let mut ids = desk_hidden(store)?;
    ids.retain(|i| app.ctx.state.job_path(i).exists());
    ids.push(id.to_string());
    let t = serde_json::to_string(&ids).expect("JSON serialises");
    crate::core::state::write_atomic(&store.state.dir().join(HIDDEN_FILE), t.as_bytes(), crate::core::state::Mode::Default).map_err(|e| CardError::new(500, e.to_string()))?;
    Ok(json!({"id": id}))
}

/// "Run all": the cards named, in the order given, one after the other; the first that fails or cannot start ends it. Everything is checked
/// before anything runs: a paste-only card, a card that waits for a condition, or one the user did not see as it is, refuses the whole tap.
fn run_all(app: &Arc<App>, store: &Store, body: &serde_json::Map<String, Value>, now: f64) -> Result<Value, CardError> {
    let list = body.get("cards").and_then(Value::as_array).filter(|a| !a.is_empty() && a.len() <= 50).ok_or_else(|| CardError::new(400, "cards must be a list of 1 to 50 {id, shown}"))?;
    let mut todo: Vec<(String, String)> = vec![];
    for c in list {
        let (Some(id), Some(shown)) = (c["id"].as_str(), c["shown"].as_str()) else { return Err(CardError::new(400, "each card needs id and shown as text")) };
        if todo.iter().any(|(i, _)| i == id) {
            return Err(CardError::new(400, format!("card {id} is named twice")));
        }
        todo.push((id.to_string(), shown.to_string()));
    }
    let recs = store.records(now)?;
    let live = store.live_jobs()?;
    for (id, shown) in &todo {
        let r = recs.iter().find(|r| r["id"] == id.as_str()).ok_or_else(|| CardError::new(404, format!("no command card {id}")))?;
        let title = r["title"].as_str().unwrap_or(id); // fallback: a card without a title goes by its id
        if r["kind"] == "paste" {
            return Err(CardError::new(400, format!("Nothing ran: \"{title}\" is paste-only, and Run all never includes one.")));
        }
        if r["frozen"] == true {
            return Err(CardError::new(409, format!("Nothing ran: \"{title}\" deletes in a frozen folder, and Run all never includes one.")));
        }
        if r["status"] != "ready" || r["armed"].is_object() {
            return Err(CardError::new(409, format!("Nothing ran: \"{title}\" is not ready to run.")));
        }
        if !When::parse(r["when"].as_str().unwrap_or(""))?.blocking(&live).is_empty() { // fallback: a card without the field waits for nothing
            return Err(CardError::new(409, format!("Nothing ran: \"{title}\" waits for jobs to end.")));
        }
        if crate::cmdcard::shown_hash(r)? != *shown {
            return Err(CardError::new(409, format!("Nothing ran: \"{title}\" changed after it was shown. Read it again.")));
        }
    }
    let n = todo.len();
    let (app2, store2) = (app.clone(), store.clone());
    let work = move || {
        let mut stopped: Option<String> = None;
        for (id, shown) in todo {
            if let Some(at) = &stopped {
                // fallback: a note that cannot be stored leaves the card as it was, ready
                if let Err(e) = store2.disarm(&id, Some(&format!("Not run: Run all stopped at \"{at}\"."))) {
                    eprintln!("command card {id}: {e}");
                }
                continue;
            }
            let ok = match store2.claim(&id, &shown, when::now()) {
                Ok((rec, job)) => {
                    app2.wake();
                    let ok = run_one(&app2, &store2, &id, &job);
                    (ok, rec["title"].as_str().unwrap_or(&id).to_string()) // fallback: a card without a title goes by its id
                }
                Err(e) => {
                    // fallback: a note that cannot be stored leaves the card as it was; the log line says why it did not run
                    if let Err(e2) = store2.disarm(&id, Some(&format!("Run all stopped here: {e}"))) {
                        eprintln!("command card {id}: {e2}");
                    }
                    eprintln!("command card {id}: Run all stopped: {e}");
                    (false, id.clone())
                }
            };
            if !ok.0 {
                stopped = Some(ok.1);
            }
            app2.wake();
        }
    };
    std::thread::Builder::new().name("command-cards".into()).spawn(work).map_err(|e| CardError::new(500, format!("Nothing ran: no thread: {e}")))?;
    Ok(json!({"started": n}))
}

/// Run a claimed card to its end, store the result and tell its filer. True when it ran and succeeded.
fn run_one(app: &Arc<App>, store: &Store, id: &str, job: &run::Job) -> bool {
    let e = run::run(job, run::LIMIT_S).unwrap_or_else(|e| run::Ended::not_run(format!("It did not run: {e}."))); // fallback: a run that could not start is a failed card that names the cause
    match store.finish(id, &e, when::now()) {
        Ok(r) => {
            app.wake();
            tell(app, store, &r);
        }
        Err(e) => eprintln!("command card {id}: its result could not be stored: {e}"),
    }
    app.wake();
    e.ok
}

fn start(app: &Arc<App>, store: Store, id: String, job: run::Job) -> Result<(), CardError> {
    let (app, kept, rid) = (app.clone(), store.clone(), id.clone());
    let work = move || {
        run_one(&app, &store, &id, &job);
    };
    match std::thread::Builder::new().name("command-card".into()).spawn(work) {
        Ok(_) => Ok(()),
        Err(e) => {
            let end = run::Ended::not_run(format!("It did not run: no thread: {e}."));
            kept.finish(&rid, &end, when::now())?;
            Err(CardError::new(500, end.result))
        }
    }
}

/// Run the tapped cards whose condition holds now. Called with every sample of the server; a card that is no longer what the user tapped
/// loses the tap and says why.
pub fn tick(app: &Arc<App>) {
    let store = Store::of(&app.ctx);
    let due = match store.due(when::now()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("command cards: the waiting cards could not be checked: {e}");
            return;
        }
    };
    for (id, shown) in due {
        let started = store.claim(&id, &shown, when::now()).and_then(|(_, job)| start(app, store.clone(), id.clone(), job));
        if let Err(e) = started {
            // fallback: a note that cannot be stored leaves the tap in place, and the next sample tries again
            if let Err(e2) = store.disarm(&id, Some(&format!("It did not run when the jobs ended: {e} Tap again."))) {
                eprintln!("command card {id}: {e2}");
            }
        }
        app.wake();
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
