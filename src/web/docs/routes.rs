//! The routes of the docs part: `GET /api/plan-doc/<p>/file`, `GET /api/plan-doc/<p>/plan/<file>`, `GET /api/plan-doc/<p>/overview`, `GET /api/project-page`,
//! `GET /api/chat`, `POST /api/plan-doc/<p>/seen`, `POST /api/waiting/<id>/done`, `POST /api/aside[/back]`, `POST /api/projects/<name>/run`, the `/api/tree` routes (`tree.rs`, (job.py `H.do_GET`
//! and `H.post`). The caller has already checked Host and CSRF.

use crate::core::tap_only::By;
use super::files::{doc_file, doc_file_headers, doc_headers, doc_image};
use super::util::unquote_strict;
use crate::core::state::is_shadow;
use crate::web::http::{parse_qs, Out, Req};
use crate::web::pyurl::py_int;
use crate::web::routes::read_body;
use crate::web::App;
use serde_json::{json, Value, Map};
use std::collections::HashMap;
use std::sync::Arc;

/// The most `POST /api/plan-doc/<p>/seen` takes (job.py `read_body(..., 65536)`).
const SEEN_BODY_MAX: usize = 65536;

fn fail(what: &str, e: impl std::fmt::Display) -> Out {
    eprintln!("job serve: {what}: {e}");
    Out::text(500, &format!("{what}: {e}"))
}

fn not_found() -> Out {
    Out::text(404, "not found")
}

pub fn owns_get(path: &str) -> bool {
    path.starts_with("/api/plan-doc/") || path.starts_with("/api/tree/") || path.starts_with("/api/loop/") || path == "/api/project-page" || path == "/api/chat"
}

/// The agents list of the latest sample, and its `replaced` map.
fn agents_of(app: &App) -> (Vec<Value>, Option<Value>) {
    match app.latest() {
        Some(Ok(s)) => (s.v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default(), s.v.get("replaced").cloned()), // fallback: a sample with no agents list has none
        // the page's other keys say the sample failed; these routes still answer from the files
        _ => (vec![], None),
    }
}

pub fn get(app: &Arc<App>, req: &Req) -> Out {
    let path = req.path();
    let docs = &app.docs;
    if let Some(m) = rx!(r"^/api/loop/([^/]+)/decisions$").captures(&path) {
        let (name, dir) = match loop_project(app, &m[1]) {
            Ok(p) => p,
            Err(o) => return o,
        };
        return match crate::loops::web::decisions(&app.ctx.cfg, &name, &dir) {
            Ok(r) => Out::json(200, &json!({"records": r})).header("Cache-Control", "no-cache"),
            Err(e) => fail("loop decisions", e),
        };
    }
    if path.starts_with("/api/loop/") {
        return not_found();
    }
    if path.starts_with("/api/plan-doc/") {
        if rx!(r"^/api/plan-doc/[^/]+/file$").is_match(&path) {
            // `u.path.split("/")[3]`
            let name = unquote_strict(path.split('/').nth(3).expect("the pattern has four parts"));
            let rel = req.param("path");
            let d = match name.as_deref().map(|n| docs.roots.doc_dir(n)).transpose() {
                Ok(d) => d.and_then(|x| x),
                Err(e) => return fail("plan file", e),
            };
            return match doc_file(d.as_deref(), rel.as_deref()) {
                Err(e) => Out::new(e.code, e.msg, "text/plain; charset=utf-8"),
                Ok((mime, body)) => {
                    let q = parse_qs(&req.query());
                    let flag = |name: &str| q.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str()).collect::<Vec<_>>() == ["1"];
                    let download = flag("dl");
                    let rel_t = rel.as_deref().expect("a served file had a path").trim();
                    // `page=1`: an .html file as a sandboxed page (the file viewer's frame), whatever its size
                    if flag("page") && !download && mime.starts_with("text/plain") && rx!(r"(?i)\.html?$").is_match(rel_t) {
                        let mut out = Out::new(200, body, "text/html; charset=utf-8");
                        for (k, v) in [
                            ("X-Content-Type-Options", "nosniff"),
                            ("Cache-Control", "private, no-store"),
                            ("Cross-Origin-Resource-Policy", "same-origin"),
                            ("Referrer-Policy", "no-referrer"),
                            ("Content-Security-Policy", super::files::DOC_FILE_PAGE_CSP),
                        ] {
                            out = out.header(k, v);
                        }
                        return out;
                    }
                    let mut out = Out::new(200, body, &mime);
                    for (k, v) in doc_file_headers(&mime, rel.as_deref().expect("a served file had a path").trim(), download) {
                        out = out.header(&k, &v);
                    }
                    out
                }
            };
        }
        if let Some(m) = rx!(r"^/api/plan-doc/([^/]+)/overview$").captures(&path) {
            return match unquote_strict(&m[1]).map(|n| docs.roots.doc_dir(&n)).transpose() {
                Ok(Some(Some(d))) => super::overview::serve(&d),
                Ok(_) => Out::new(404, "There is no such project.", "text/plain; charset=utf-8"),
                Err(e) => fail("overview page", e),
            };
        }
        let Some(m) = rx!(r"^/api/plan-doc/([^/]+)/plan/([^/]+)$").captures(&path) else { return not_found() };
        let (name, file) = (unquote_strict(&m[1]), unquote_strict(&m[2]));
        let d = match name.as_deref().map(|n| docs.roots.doc_dir(n)).transpose() {
            Ok(d) => d.and_then(|x| x),
            Err(e) => return fail("plan photo", e),
        };
        return match doc_image(d.as_deref(), file.as_deref()) {
            Ok(Some((mime, body))) => {
                let mut out = Out::new(200, body, mime);
                for (k, v) in doc_headers(mime) {
                    out = out.header(&k, &v);
                }
                // a sampler of this page runs only while the page is open (job.py `note_doc_view`)
                if let (Some(n), Some(f)) = (&name, &file) {
                    crate::web::cluster::note_doc_view(app.ctx.state.dir(), n, f);
                }
                out
            }
            Ok(None) => not_found(),
            Err(e) => fail("plan photo", e),
        };
    }
    if path.starts_with("/api/tree/") {
        return super::tree::get(app, docs, &path);
    }
    if path == "/api/project-page" {
        let Some(name) = req.param("project") else {
            let names = docs.roots.names().0;
            let which = if names.is_empty() { "there is none yet".to_string() } else { format!("one of {}", names.join(", ")) };
            return Out::text(400, &format!("send project, a project's name: {which}"));
        };
        let (agents, replaced) = agents_of(app);
        return match docs.project_page(&name, &agents, replaced.as_ref()) {
            Ok(Some(v)) => Out::json(200, &v).header("Cache-Control", "no-cache"),
            Ok(None) => not_found(),
            Err(e) => fail("project page", e),
        };
    }
    // /api/chat
    let since = match req.param("since") {
        None => 0,
        Some(s) => match py_int(&s) {
            Some(n) => n,
            None => return Out::text(400, "bad query"),
        },
    };
    let thread = req.param("thread").unwrap_or_else(|| "all".into()); // fallback: no thread parameter means every thread, as Python
    Out::json(200, &docs.chat().view(&thread, since)).gz()
}

/// The body limit of a docs POST route (the body is read only when the route takes one).
pub fn body_limit(path: &str) -> Option<usize> {
    if rx!(r"^/api/loop/[^/]+(/overrule)?$").is_match(path) {
        return Some(LOOP_BODY_MAX);
    }
    if rx!(r"^/api/tree/[^/]+/step/[^/]+/answer$").is_match(path) {
        return Some(super::tree::ANSWER_BODY_MAX);
    }
    if path == "/api/tree/approve-batch" {
        return Some(super::tree::BATCH_BODY_MAX);
    }
    if rx!(r"^/api/tree/[^/]+/step/[^/]+/approve$").is_match(path) {
        return Some(super::tree::ANSWER_BODY_MAX); // the list's row sends the step it drew
    }
    rx!(r"^/api/plan-doc/[^/]+/seen$").is_match(path).then_some(SEEN_BODY_MAX)
}

/// The body of a tap only the user may make (an approval, an item of the People page), which only the dashboard page may give: it carries a one-use token from `GET /api/nudge-template` in a
/// request the browser marks as the page's own. A bare request with the CSRF header approves nothing.
pub(crate) fn page_body(app: &App, req: &Req, limit: usize) -> Result<Map<String, Value>, Out> {
    let no = || Out::text(403, "Only the dashboard page can do this. Reload the page and try again.");
    let body = match read_body(req, limit) {
        Ok(b) => b,
        Err((411, _)) => return Err(no()), // no body holds no token
        Err((code, text)) => return Err(Out::text(code, text)),
    };
    let same_origin = req.header("Sec-Fetch-Site").is_some_and(|v| v.trim().eq_ignore_ascii_case("same-origin"));
    if !same_origin || app.tokens.take(body.get("token").and_then(Value::as_str), crate::core::when::now()).is_none() {
        return Err(no());
    }
    Ok(body)
}

fn shadow_refusal() -> Out {
    Out::json(409, &json!({"error": "shadow mode: use the live dashboard"}))
}

/// The most a loop POST takes: an overrule's one line.
const LOOP_BODY_MAX: usize = 8192;

/// `(loop name, folder)` of a card's project, or the refusal.
fn loop_project(app: &Arc<App>, part: &str) -> Result<(String, std::path::PathBuf), Out> {
    let name = unquote_strict(part);
    let d = match name.as_deref().map(|n| app.docs.roots.doc_dir(n)).transpose() {
        Ok(d) => d.and_then(|x| x),
        Err(e) => return Err(fail("loop", e)),
    };
    let Some(d) = d else { return Err(Out::json(404, &json!({"ok": false, "why": "no such project"}))) };
    crate::loops::web::project_dir(&d).map_err(|e| fail("loop", e))
}

fn loop_post(app: &Arc<App>, req: &Req, part: &str, overrule: bool) -> Out {
    let refuse = |code: u16, why: &str| Out::json(code, &json!({"ok": false, "why": why}));
    let body = match read_body(req, LOOP_BODY_MAX) {
        Ok(b) => b,
        Err((code, text)) => return refuse(code, text),
    };
    let (name, dir) = match loop_project(app, part) {
        Ok(p) => p,
        Err(o) => return o,
    };
    let cfg = &app.ctx.cfg;
    if !overrule {
        let Some(on) = body.get("on").and_then(Value::as_bool) else { return refuse(400, "`on` must be true or false") };
        return match crate::loops::web::set(cfg, &name, &dir, on, body.get("until").and_then(Value::as_f64)) {
            Ok(started) => {
                let now = crate::core::when::now();
                let until = body.get("until").and_then(Value::as_f64).filter(|_| on);
                if let Err(e) = crate::loops::away::switched(cfg, &format!("loop {name}"), on, until, &crate::web::nudge::switch_who(req), now) {
                    return refuse(500, &format!("the loop is switched, but this could not be recorded: {e}"));
                }
                app.wake();
                if !started {
                    return Out::json(200, &json!({"ok": true}));
                }
                let until = body.get("until").and_then(Value::as_f64).expect("a loop starts only with an end time");
                match crate::loops::web::start_message(&name, &dir, until) {
                    Ok(m) => Out::json(200, &json!({"ok": true, "told_now": tell_idle(app, req, &own_sessions(app, &name, &dir), "Loop", &m)})),
                    Err(e) => refuse(500, &e),
                }
            }
            Err(e) => refuse(400, &e),
        };
    }
    let Some(id) = body.get("id").and_then(Value::as_str) else { return refuse(400, "`id` must be text") };
    let said = match body.get("text") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s,
        _ => return refuse(400, "`text` must be text"),
    };
    let by = if crate::web::routes::actor(req) == crate::web::routes::PAGE_ACTOR { By::Tap } else { By::Voice };
    match crate::loops::web::overrule(cfg, &name, &dir, id, said, by, cfg.voice_acts_need_tap) {
        Ok((message, session)) => {
            app.wake();
            Out::json(200, &json!({"ok": true, "told_now": tell_idle(app, req, &[session], "Overrule", &message)}))
        }
        Err(e) => refuse(if e == crate::loops::web::NEEDS_TAP { 409 } else { 400 }, &e),
    }
}

/// The sessions the loop will hold: those that this project alone names (one that two projects name gets no loop).
pub(crate) fn own_sessions(app: &Arc<App>, name: &str, dir: &std::path::Path) -> Vec<String> {
    let claims = crate::loops::claims(&app.ctx.cfg, &app.ctx.home, &[(name, dir)], crate::core::when::now());
    claims.into_iter().filter(|(_, by)| by.len() == 1 && by.contains(name)).map(|(s, _)| s).collect()
}

/// The sessions among `sessions` that are open and between turns, by the agents list.
pub(crate) fn idle_of<'a>(agents: &[Value], sessions: &'a [String]) -> Vec<&'a String> {
    sessions.iter().filter(|s| agents.iter().any(|a| a["id"] == s.as_str() && a["status"] == "idle" && a["closed"] != true)).collect()
}

/// Hand an overrule, or the start of a loop, to the project's idle sessions the way a chat reply goes; the others hear it from their next hook. Returns
/// each idle session's answer.
fn tell_idle(app: &Arc<App>, req: &Req, sessions: &[String], button: &str, message: &str) -> Vec<Value> {
    let agents = match crate::web::nudge::agents_of(app) {
        Ok(a) => a,
        Err(e) => return vec![json!({"ok": false, "why": e})],
    };
    let prefix = if crate::web::routes::actor(req) == crate::web::routes::PAGE_ACTOR { format!("Tapped {button} in the dashboard:") } else { crate::web::connector::VOICE_PREFIX.to_string() };
    idle_of(&agents, sessions)
        .into_iter()
        .map(|s| crate::web::nudge::say_request_with(app, &agents, Some(&json!(s)), Some(&json!(message)), crate::core::when::now(), &prefix, "chat", None).1)
        .collect()
}

/// Put aside or bring back; an item put aside until an event tells the project's open sessions what to look for.
fn aside_post(app: &Arc<App>, req: &Req, back: bool) -> Out {
    let body = match read_body(req, super::tree::ASIDE_BODY_MAX) {
        Ok(b) => b,
        Err((code, text)) => return Out::text(code, text),
    };
    let done = match super::tree::aside(&app.docs, &body, back) {
        Ok(d) => d,
        Err(o) => return o,
    };
    app.wake();
    let Some(event) = done.record.when.as_deref() else { return Out::json(200, &json!({"ok": true})) };
    let sessions = match crate::loops::web::project_dir(&done.dir) {
        Ok((name, dir)) => {
            let claims = crate::loops::claims(&app.ctx.cfg, &app.ctx.home, &[(&name, &dir)], crate::core::when::now());
            claims.into_iter().filter(|(_, by)| by.contains(&name)).map(|(s, _)| s).collect::<Vec<_>>()
        }
        Err(e) => return Out::json(200, &json!({"ok": true, "told": [{"ok": false, "why": e}]})),
    };
    let job = if done.kind == "step" { "job step" } else { "job wait-item" };
    let (id, dir) = (&done.id, done.dir.display());
    let message = format!(
        "The user put this aside until something happens. Item ({}): {}\nWaiting for: {event}\nWhen you see it happen, run: {job} set {id} --aside-back \"reported by the session\" --project {dir}\n\
         If you can watch for it yourself, say so: {job} set {id} --watch session --project {dir}\nElse do nothing.",
        done.name, done.what
    );
    let told = match crate::web::nudge::agents_of(app) {
        Ok(agents) => {
            let prefix = if crate::web::routes::actor(req) == crate::web::routes::PAGE_ACTOR { "Tapped Put aside in the dashboard:".to_string() } else { crate::web::connector::VOICE_PREFIX.to_string() };
            sessions
                .iter()
                .filter(|s| agents.iter().any(|a| a["id"] == s.as_str() && a["closed"] != true))
                .map(|s| crate::web::nudge::say_gapped(app, &agents, Some(&json!(s)), Some(&json!(message)), crate::core::when::now(), &prefix, "chat", 0.0, None).1)
                .collect()
        }
        Err(e) => vec![json!({"ok": false, "why": e})],
    };
    Out::json(200, &json!({"ok": true, "told": told}))
}

/// The answer to a docs POST, or None when the path is not one of these routes.
pub fn post(app: &Arc<App>, req: &Req) -> Option<Out> {
    let path = req.path();
    let docs = &app.docs;
    if let Some(m) = rx!(r"^/api/loop/([^/]+?)(/overrule)?$").captures(&path) {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        return Some(loop_post(app, req, &m[1], m.get(2).is_some()));
    }
    if let Some(m) = rx!(r"^/api/plan-doc/([^/]+)/seen$").captures(&path) {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        let body = match read_body(req, SEEN_BODY_MAX) {
            Ok(b) => b,
            Err((code, text)) => return Some(Out::text(code, text)),
        };
        let want = body.get("keys").or_else(|| body.get("all"));
        let want: Option<HashMap<String, String>> = want.and_then(Value::as_object).and_then(|o| o.iter().map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect());
        let Some(want) = want else { return Some(Out::text(400, "bad request")) };
        let name = unquote_strict(&m[1]);
        let d = match name.as_deref().map(|n| docs.roots.doc_dir(n)).transpose() {
            Ok(d) => d.and_then(|x| x),
            Err(e) => return Some(fail("seen", e)),
        };
        let (Some(name), Some(d)) = (name, d) else { return Some(Out::text(404, "no such project")) };
        let text = match super::files::doc_read(&d) {
            Ok((_, t, _)) => t,
            Err(e) => return Some(Out::text(e.code, &e.msg)),
        };
        return Some(Out::json(200, &json!({"ok": true, "marked": docs.track().mark_seen(&name, &text, Some(&want))})));
    }
    if path == "/api/tree/approve-batch" {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        let body = match page_body(app, req, super::tree::BATCH_BODY_MAX) {
            Ok(b) => b,
            Err(o) => return Some(o),
        };
        let out = super::tree::batch(docs, req, &body);
        app.wake();
        return Some(out);
    }
    if path == "/api/aside" || path == "/api/aside/back" {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        return Some(aside_post(app, req, path == "/api/aside/back"));
    }
    if let Some(m) = rx!(r"^/api/wait-item/([^/]+)/([^/]+)/done$").captures(&path) {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        let out = super::tree::item_done(docs, &m[1], &m[2]);
        app.wake();
        return Some(out);
    }
    if let Some(m) = rx!(r"^/api/tree/([^/]+)/step/([^/]+)/(approve|answer)$").captures(&path) {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        if &m[3] == "answer" {
            return Some(super::tree::answer(docs, req, &m[1], &m[2]));
        }
        return Some(match page_body(app, req, super::tree::ANSWER_BODY_MAX) {
            Ok(body) => super::tree::approve(docs, req, &body, &m[1], &m[2]),
            Err(o) => o,
        });
    }
    if let Some(m) = rx!(r"^/api/waiting/([0-9a-f]{12})/done$").captures(&path) {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        return Some(match docs.done().add(&m[1]) {
            Ok(()) => {
                app.wake();
                Out::json(200, &json!({"ok": true}))
            }
            Err(e) => fail("waiting done", e),
        });
    }
    if let Some(m) = rx!(r"^/api/projects/([A-Za-z0-9._-]{1,80})/run$").captures(&path) {
        if is_shadow() {
            return Some(shadow_refusal());
        }
        return Some(match docs.specs().request_run(&m[1]) {
            Some(n) => Out::json(200, &json!({"ok": true, "queued": n})),
            None => Out::text(404, "no such project"),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_open_sessions_between_turns_are_idle() {
        // the rows of the agents list carry `status`; a first version read `state`, which no row has, so a busy session counted as idle
        let agents = [json!({"id": "a", "status": "idle", "closed": false}), json!({"id": "b", "status": "busy", "closed": false}), json!({"id": "c", "status": "idle", "closed": true}), json!({"id": "d", "status": "shell"})];
        let all: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
        assert_eq!(idle_of(&agents, &all), ["a"]);
    }
}
