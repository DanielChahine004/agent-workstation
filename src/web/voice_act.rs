//! Voice actions, the dashboard's side (spec `plan/specs/voice_act_dashboard.md`). The phone connector asks `POST /api/connector/run`
//! to press a button of the app; this server alone decides, from its own route list (`route_list::ROUTES`), what happens:
//! 1. the guard (loopback peer, Host, `X-Connector-Secret`) as for `deliver`; a failed check runs nothing;
//! 2. the "Voice may act" switch (`act.json`; on until stored off) must be on;
//! 3. the route must be in the list with kind `action` and a weight other than `never` (`route_list::weight`);
//! 4. `light`: the route runs now. `weighty`: the act is recorded under `<state>/connector/pending/` and runs now too, on the
//!    read-back and spoken yes the voice server owns (the user, 25 Dec 2026), except where `route_list::waits_for_tap` says it
//!    waits up to 5 minutes for the user's tap on the Map card (`GET /api/voice-acts`, `POST /api/voice-acts/<id>/approve|refuse`;
//!    page rules plus a page token, and never the connector secret): sign-in and new devices, and every weighty act with the
//!    config key `voice_acts_need_tap`.
//!
//! A route runs through the router's own handler with a request built here: the Host and CSRF header of the page, the same-origin mark,
//! a page token minted here when the route lists a `token` key (a `token` or `typed` the connector sent is dropped), and the header
//! `X-Voice-Run`, which only this module may set (`routes::handle` refuses it from outside). A route that records who acted reads it
//! with `routes::actor` ("voice", or "voice, approved on the dashboard page").

use super::connector::{act_switch, answer, guard_checks, odd_chars, voice_text, Store};
use super::docs::util::unquote_strict;
use super::http::{Out, Req};
use super::route_list::{waits_for_tap, weight, Route, ROUTES};
use super::routes::{read_body, VOICE_HEADER};
use super::App;
use crate::core::state::{remove_file, write_atomic, Mode};
use crate::core::{tree, waititem};
use crate::core::when;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

/// The routes that read a page token from the header `X-Page-Token`.
const TOKEN_HEADER_ROUTES: [&str; 2] = ["/api/session/go", "/api/session/new"];
/// The routes that read a page token from the body: the server mints one for a run it builds itself.
const TOKEN_ROUTES: [&str; 7] = ["/api/say", "/api/say-all", "/api/upstream/tell", "/api/connector/act", "/api/connector/answer-by-voice", "/api/tree/<project>/step/<id>/approve", "/api/tree/approve-batch"];
/// How long a weighty act waits for the tap.
pub const TTL_S: f64 = 300.0;
/// Finished or expired acts are kept this long, then removed.
const KEEP_S: f64 = 86_400.0;
const BODY_MAX: usize = 4096;
const ID_LEN: usize = 16;

/// The body size of the page routes of this module.
pub fn body_limit(path: &str) -> Option<usize> {
    let rest = path.strip_prefix("/api/voice-acts/")?;
    (rest.ends_with("/approve") || rest.ends_with("/refuse")).then_some(BODY_MAX)
}

fn refused(code: u16, why: &str) -> Out {
    answer(code, json!({"state": "refused", "why": why}))
}

// ---------------------------------------------------------------- the route list

fn is_name_part(p: &str) -> bool {
    p.len() > 2 && p.starts_with('<') && p.ends_with('>')
}

/// One path segment a `<name>` part may stand for: no separator, no escape, no dot segment, no blank or control character.
fn segment_ok(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.chars().any(|c| c.is_control() || c.is_whitespace() || "/?#%\\".contains(c))
}

fn pattern_matches(pattern: &str, path: &str) -> bool {
    let (p, s): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), path.split('/').collect());
    p.len() == s.len() && p.iter().zip(&s).all(|(p, s)| if is_name_part(p) { segment_ok(s) } else { !p.contains('<') && p == s })
}

/// The route a request names, else why not. Every list entry that matches must be an action that is not `never` (a path two entries
/// share is judged by the stricter one).
fn classify(method: &str, target: &str, need_tap: bool) -> Result<&'static Route, String> {
    if !target.starts_with('/') || target.contains('#') || target.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("no route {method} {target}"));
    }
    let path = target.split('?').next().expect("a split has a first piece");
    let hits: Vec<&Route> = ROUTES.iter().filter(|r| r.method == method && pattern_matches(r.path, path)).collect();
    let Some(first) = hits.first() else { return Err(format!("no route {method} {path}")) };
    if let Some(r) = hits.iter().find(|r| r.kind != "action") {
        return Err(format!("{method} {} is not an action ({}), so voice cannot run it", r.path, r.kind));
    }
    if let Some(r) = hits.iter().find(|r| weight(r, need_tap) == "never") {
        return Err(format!("{method} {} is weight never: voice may not run it", r.path));
    }
    let route = hits.iter().find(|r| r.weight == "weighty").unwrap_or(first); // fallback: no weighty entry among the matches: the first entry (all are actions that are not never)
    if let Some((k, _)) = query_pairs(target)?.into_iter().find(|(k, _)| !route.query.contains(&k.as_str())) {
        return Err(format!("the query key {k:?} is not one of the route's query keys"));
    }
    Ok(route)
}

/// `%XX` and `+` decoded as the handlers do; bad UTF-8 or a bad escape is an error (a value is shown as the handler reads it).
fn pct_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3).filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit())).ok_or_else(|| format!("the query holds a bad %-escape in {s:?}"))?;
                out.push(u8::from_str_radix(hex, 16).expect("two hex digits"));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| format!("the query value {s:?} is not valid UTF-8"))
}

/// The decoded `key=value` pieces of the target's query (a piece with no `=` has an empty value); a piece that cannot be decoded, or
/// that decodes to odd characters, is an error.
fn query_pairs(target: &str) -> Result<Vec<(String, String)>, String> {
    let Some((_, q)) = target.split_once('?') else { return Ok(vec![]) }; // fallback: no query is no query keys
    let mut out = vec![];
    for p in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = p.split_once('=').unwrap_or((p, "")); // fallback: a piece with no equals sign has an empty value
        let (k, v) = (pct_decode(k)?, pct_decode(v)?);
        if odd_chars(&k) || odd_chars(&v) {
            return Err(format!("the query holds control, invisible or unknown characters in {p:?}"));
        }
        out.push((k, v));
    }
    Ok(out)
}

/// The longest text the card may show for one act (2,000 at the user's word, 20 Dec 2026: the card scrolls and still shows every word).
const SHOWN_MAX: usize = 2000;

/// Everything the act carries, as the card shows it: every body key in the route list's order, then the query; never cut.
fn shown(r: &Route, body: &Map<String, Value>, target: &str) -> String {
    let mut parts: Vec<String> = r.body.iter().filter_map(|(n, _, _)| body.get(*n).map(|v| format!("{n}: {}", v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))).collect(); // fallback: a value that is not text is shown as JSON text
    // classify decoded the query once without error, so it decodes again
    parts.extend(query_pairs(target).expect("a classified target has a decodable query").into_iter().map(|(k, v)| format!("?{k}={v}")));
    parts.join(", ")
}

/// The card's title: the route's purpose in a few words, with the on or off the body asks for.
fn title_for(path: &str, purpose: &str, body: &Map<String, Value>) -> String {
    let flag = |k: &str| body.get(k).and_then(Value::as_bool);
    match (path, flag("on"), flag("rush")) {
        ("/api/away", Some(true), _) => "turn away mode on".into(),
        ("/api/away", Some(false), _) => "turn away mode off".into(),
        ("/api/connector/act", Some(true), _) => "turn voice actions on".into(),
        ("/api/connector/act", Some(false), _) => "turn voice actions off".into(),
        ("/api/auto-held", _, Some(true)) => "start eligible held jobs now".into(),
        ("/api/auto-held", _, Some(false)) => "end the start-now period for held jobs".into(),
        ("/api/auto-held", Some(true), _) => "turn the automatic start of held jobs on".into(),
        ("/api/auto-held", Some(false), _) => "turn the automatic start of held jobs off".into(),
        _ => short(purpose),
    }
}

/// The project's name and what the page calls the thing `id` of it (`find` reads that from the project's folder); the path's segments
/// as the route decodes them. An error, with the cause, for a project or thing that is not there: the route then refuses the act.
fn named(app: &Arc<App>, project: &str, id: &str, find: fn(&std::path::Path, &str) -> Result<String, String>) -> Result<(String, String), String> {
    let (Some(project), Some(id)) = (unquote_strict(project), unquote_strict(id)) else { return Err("the path cannot be decoded".into()) };
    let dir = app.docs.roots.doc_dir(&project).map_err(|e| e.to_string())?.ok_or_else(|| format!("there is no project {project:?}"))?;
    let name = find(&dir, &id)?;
    Ok((project, name))
}

fn step_name(dir: &std::path::Path, id: &str) -> Result<String, String> {
    let t = tree::load(dir).map_err(|e| e.to_string())?;
    t.step(id).and_then(|s| tree::label(&s.obj)).map(str::to_string).ok_or_else(|| format!("there is no step {id:?} with a label"))
}

fn item_name(dir: &std::path::Path, id: &str) -> Result<String, String> {
    waititem::load(dir)?.into_iter().find(|i| i.id == id).map(|i| i.title).ok_or_else(|| format!("there is no item {id:?}"))
}

/// The card's title for an act now: `title_for`; a held job named by a stop reads "cancel a held job", and a step or waiting item
/// is named.
fn card_title(app: &Arc<App>, target: &str, purpose: &str, body: &Map<String, Value>) -> String {
    let path = target.split('?').next().expect("a split has a first piece");
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["", "api", "tree", project, "step", id, "approve"] => {
            return match named(app, project, id, step_name) {
                Ok((pj, label)) => format!("approve the plan \u{201c}{label}\u{201d} of {pj}"),
                Err(why) => {
                    crate::core::fallback::used("voice act title", why, "the project and step id");
                    format!("approve the plan {project}/{id}")
                }
            }
        }
        ["", "api", "wait-item", project, id, "done"] => {
            return match named(app, project, id, item_name) {
                Ok((pj, title)) => format!("mark \u{201c}{title}\u{201d} of {pj} done"),
                Err(why) => {
                    crate::core::fallback::used("voice act title", why, "the project and item id");
                    format!("mark {project}/{id} done")
                }
            }
        }
        _ => {}
    }
    if path.starts_with("/api/stop/") {
        if let Some(id) = path.rsplit('/').next().filter(|i| crate::core::record::is_job_id(i)) {
            if matches!(app.ctx.state.read_job_opt(id), Ok(Some(j)) if j.state() == "held") {
                return "cancel a held job".into();
            }
        }
    }
    title_for(path, purpose, body)
}

const RUNS_FILE: &str = "voice_runs.json";
/// The Map line lists acts run by voice this long.
const RECENT_S: f64 = 900.0;
const RUNS_KEEP: usize = 50;

/// Body keys that no finished record keeps.
const SECRET_KEYS: [&str; 1] = ["password"];

fn drop_secrets(body: &mut Map<String, Value>) {
    for k in SECRET_KEYS {
        body.remove(k);
    }
}

/// The body as the card and its list show it: a secret reads "given". Only the waiting record on disk holds the value.
fn mask_secrets(body: &mut Map<String, Value>) {
    for k in SECRET_KEYS {
        if let Some(v) = body.get_mut(k) {
            *v = json!("given");
        }
    }
}

/// Records one act run by voice: its card title and the time (the Map line), the path it acted on, what it carried, and that voice
/// did it. Written before the route runs, so a failed write stops the act.
pub(super) fn log_run(app: &Arc<App>, title: &str, path: &str, body: &Map<String, Value>, via: super::voice_question::Via, now: f64) -> Result<(), String> {
    let s = Store::new(app.ctx.state.dir());
    let _lock = s.lock()?;
    let mut f = s.read(RUNS_FILE)?;
    let mut runs: Vec<Value> = f.get("runs").and_then(Value::as_array).cloned().unwrap_or_default(); // fallback: no log yet has no runs
    let mut body = body.clone();
    drop_secrets(&mut body);
    let mut run = json!({"title": title, "t": now, "path": path, "by": via.name()});
    if !body.is_empty() {
        run["body"] = Value::Object(body);
    }
    runs.push(run);
    let keep = runs.len().saturating_sub(RUNS_KEEP);
    f.insert("runs".into(), Value::Array(runs.split_off(keep)));
    s.write(RUNS_FILE, &f)
}

/// The acts run by voice in the last 15 minutes, newest first.
fn recent_runs(app: &Arc<App>, now: f64) -> Result<Vec<Value>, String> {
    let s = Store::new(app.ctx.state.dir());
    let _lock = s.lock()?;
    Ok(recent_of(stored_runs(&s)?, now))
}

/// The runs log as stored.
pub(super) fn stored_runs(s: &Store) -> Result<Vec<Value>, String> {
    Ok(s.read(RUNS_FILE)?.get("runs").and_then(Value::as_array).cloned().unwrap_or_default()) // fallback: no log yet has no runs
}

/// Of the logged runs, those of the last [`RECENT_S`], newest first.
pub(super) fn recent_of(runs: Vec<Value>, now: f64) -> Vec<Value> {
    let mut runs: Vec<Value> = runs.into_iter().filter(|r| r["t"].as_f64().is_some_and(|t| now - t <= RECENT_S)).collect();
    runs.sort_by(|a, b| b["t"].as_f64().unwrap_or(0.0).total_cmp(&a["t"].as_f64().unwrap_or(0.0))); // fallback: an entry without a time was filtered out above, so none is missing
    runs
}

pub(super) fn runs_file(s: &Store) -> PathBuf {
    s.dir().join(RUNS_FILE)
}

pub(super) fn pending_dir(s: &Store) -> PathBuf {
    Acts { s }.dir()
}

/// Is any stored act waiting for a tap or running? Reads only: nothing is marked expired or removed.
pub(super) fn any_live(s: &Store) -> Result<bool, String> {
    let dir = pending_dir(s);
    let rd = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{} cannot be read: {e}", dir.display())),
    };
    for e in rd {
        let p = e.map_err(|e| e.to_string())?.path();
        let Some(id) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).filter(|i| id_ok(i)) else { continue };
        let rec = Acts { s }.read(id)?;
        if rec.is_some_and(|r| matches!(state_of(&r), "waiting" | "running")) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The body for the route: no `token`, `typed` or `secret` from the connector; unknown keys and missing required keys refused.
fn clean_body(r: &Route, raw: &Value) -> Result<Map<String, Value>, String> {
    let mut b = match raw {
        Value::Object(m) => m.clone(),
        Value::Null => Map::new(),
        _ => return Err("the body must be a JSON object".into()),
    };
    for k in ["token", "typed", "secret"] {
        b.remove(k);
    }
    if let Some(k) = b.keys().find(|k| !r.body.iter().any(|(n, _, _)| n == k)) {
        return Err(format!("the body key {k:?} is not one of the route's keys"));
    }
    if let Some((n, _, _)) = r.body.iter().find(|(n, _, req)| *req && !b.contains_key(*n)) {
        return Err(format!("the body needs the key {n:?}"));
    }
    for (n, t, _) in r.body {
        let Some(v) = b.get(*n) else { continue };
        if !type_ok(t, v) {
            return Err(format!("the body key {n:?} must be a {t}"));
        }
        if has_odd_text(v) {
            return Err(format!("the body key {n:?} holds control, invisible or unknown characters (such as line breaks)"));
        }
    }
    // a text that goes to a session follows the delivery's text rules, and is sent as `deliver` would send it (NFKC, trimmed)
    if ["/api/say", "/api/say-all", "/api/nudge"].contains(&r.path) {
        if let Some(Value::String(m)) = b.get("message") {
            let t = voice_text(m)?;
            b.insert("message".into(), json!(t));
        }
    }
    Ok(b)
}

/// Does the value (a string, or any string inside an object or list) hold odd characters?
fn has_odd_text(v: &Value) -> bool {
    match v {
        Value::String(s) => odd_chars(s),
        Value::Array(a) => a.iter().any(has_odd_text),
        Value::Object(o) => o.iter().any(|(k, v)| odd_chars(k) || has_odd_text(v)),
        _ => false,
    }
}

/// Is the value of the JSON type the route list names for the key?
fn type_ok(t: &str, v: &Value) -> bool {
    match t {
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64(),
        "object" => v.is_object(),
        "array" => v.is_array(),
        other => panic!("the route list names a key type {other:?} that voice_act does not check"),
    }
}

// ---------------------------------------------------------------- running a route

/// Runs the route through the router's handler as the page would: its Host, CSRF header, same-origin mark, a page token minted
/// here if the route lists one, and the voice mark `how` ("voice" or "voice, approved on the dashboard page"). Returns the route's status and answer.
fn execute(app: &Arc<App>, r: &Route, target: &str, mut body: Map<String, Value>, how: &str, port: u16) -> (u16, Value) {
    if TOKEN_ROUTES.contains(&r.path) { // the routes that only the page may call: they take a one-use page token (not listed in the route list)
        body.insert("token".into(), json!(app.tokens.issue_now()));
    }
    let bytes = (!body.is_empty() || r.body.iter().any(|(_, _, req)| *req)).then(|| Value::Object(body).to_string().into_bytes());
    let mut headers: Vec<(String, String)> = vec![
        ("Host".into(), format!("127.0.0.1:{port}")),
        ("X-Requested-By".into(), "jobs-dashboard".into()),
        ("Sec-Fetch-Site".into(), "same-origin".into()),
        (VOICE_HEADER.into(), how.into()),
    ];
    if TOKEN_HEADER_ROUTES.contains(&r.path) {
        headers.push(("X-Page-Token".into(), app.tokens.issue_now()));
    }
    if let Some(b) = &bytes {
        headers.push(("Content-Type".into(), "application/json".into()));
        headers.push(("Content-Length".into(), b.len().to_string()));
    }
    let req = Req { method: "POST".into(), target: target.into(), headers, content_length: bytes.as_ref().map(Vec::len), body: bytes.unwrap_or_default(), peer: None }; // fallback: a route that takes no body gets none
    let out = super::routes::handle_voice(app, &req);
    eprintln!("job serve: voice act: {} {} ({how}) -> {}", r.method, target.split('?').next().expect("a first piece"), out.code);
    // the route's own JSON answer; a route that answers plain text gives that text as a JSON string
    let result = serde_json::from_slice::<Value>(&out.body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out.body).into_owned())); // fallback: a route that answers plain text gives that text as a JSON string
    (out.code, result)
}

// ---------------------------------------------------------------- the stored acts

struct Acts<'a> {
    s: &'a Store,
}

impl Acts<'_> {
    fn dir(&self) -> PathBuf {
        self.s.dir().join("pending")
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir().join(format!("{id}.json"))
    }

    fn write(&self, id: &str, rec: &Map<String, Value>) -> Result<(), String> {
        crate::core::state::create_dir_all(&self.dir()).map_err(|e| e.to_string())?;
        let mut rec = rec.clone();
        // only an act that still waits needs its secrets: once it ran, was refused or expired the file drops them
        if state_of(&rec) != "waiting" {
            if let Some(Value::Object(body)) = rec.get_mut("body") {
                drop_secrets(body);
            }
        }
        write_atomic(&self.file(id), &serde_json::to_vec(&rec).expect("a JSON object serialises"), Mode::Secret).map_err(|e| e.to_string())
    }

    /// One act as an object; None when there is none. A file that is not a JSON object is an error naming it.
    fn read(&self, id: &str) -> Result<Option<Map<String, Value>>, String> {
        let p = self.file(id);
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{} cannot be read: {e}", p.display())),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => Ok(Some(m)),
            Ok(_) => Err(format!("{} is not a JSON object", p.display())),
            Err(e) => Err(format!("{} is damaged: {e}", p.display())),
        }
    }

    /// Every stored act; those past their time and still waiting are marked expired and stored so; acts older than a day are removed.
    fn all(&self, now: f64, boot: f64) -> Result<Vec<Map<String, Value>>, String> {
        let rd = match std::fs::read_dir(self.dir()) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(format!("{} cannot be read: {e}", self.dir().display())),
        };
        let mut out = vec![];
        for e in rd {
            let p = e.map_err(|e| e.to_string())?.path();
            let Some(id) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).filter(|i| id_ok(i)).map(str::to_string) else { continue };
            let Some(mut rec) = self.read(&id)? else { continue };
            if rec.get("expires").and_then(Value::as_f64).is_some_and(|x| now - x > KEEP_S) {
                remove_file(&p).map_err(|e| e.to_string())?;
                continue;
            }
            if mark_expired(&mut rec, now, boot) {
                self.write(&id, &rec)?;
            }
            out.push(rec);
        }
        out.sort_by(|a, b| num(a, "created").total_cmp(&num(b, "created")));
        Ok(out)
    }
}

fn num(r: &Map<String, Value>, k: &str) -> f64 {
    // a stored act always holds its times; a missing one reads as 0, which counts as long expired
    r.get(k).and_then(Value::as_f64).unwrap_or(0.0) // fallback: a stored act without a time reads as 0, long expired, so it never runs
}

fn state_of(r: &Map<String, Value>) -> &str {
    r.get("state").and_then(Value::as_str).unwrap_or("") // fallback: a stored act without a state is not waiting, so it never runs
}

const LOST_WHY: &str = "the dashboard stopped while it ran; check the result yourself";

/// A waiting act past its time becomes expired. A running act whose run another server run started (`run_server` is not this server's
/// start time `boot`) becomes failed with `LOST_WHY`: that server stopped while it ran. An act this server is running stays running, however
/// long. True when the act changed.
fn mark_expired(rec: &mut Map<String, Value>, now: f64, boot: f64) -> bool {
    if state_of(rec) == "waiting" && num(rec, "expires") <= now {
        rec.insert("state".into(), json!("expired"));
        return true;
    }
    if state_of(rec) == "running" && rec.get("run_server").and_then(Value::as_f64) != Some(boot) {
        rec.insert("state".into(), json!("failed"));
        rec.insert("why".into(), json!(LOST_WHY));
        return true;
    }
    false
}

pub(super) fn id_ok(id: &str) -> bool {
    id.len() == ID_LEN && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn new_id() -> Result<String, String> {
    let mut b = [0u8; ID_LEN / 2];
    crate::core::random::fill(&mut b).map_err(|e| format!("cannot read random bytes: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn broken(what: &str, e: &str) -> Out {
    eprintln!("job serve: voice act: {what}: {e}");
    refused(500, &format!("{what}: {e}"))
}

/// An act that ran and whose outcome could not be written: it is never answered "refused" (a retry would repeat it). The outcome is
/// kept in memory for `pending`, and the answer carries this warning.
fn unsaved(app: &Arc<App>, id: &str, mut rec: Map<String, Value>, error: &str) -> String {
    let warning = format!("the act ran, but its record could not be written: {error}; do not repeat it");
    eprintln!("job serve: voice act: {id}: {warning}");
    if let Some(Value::Object(body)) = rec.get_mut("body") {
        drop_secrets(body);
    }
    rec.insert("warning".into(), json!(warning));
    app.voice_unsaved.lock().expect("voice unsaved lock").insert(id.into(), rec);
    warning
}

// ---------------------------------------------------------------- POST /api/connector/run

pub fn run(app: &Arc<App>, req: &Req) -> Out {
    let p = match guard_checks(app, req).and_then(|()| read_body(req, 8192).map_err(|(c, t)| (c, t.to_string()))) {
        Ok(p) => p,
        Err((c, why)) => return refused(c, &why),
    };
    let port = req.peer.expect("the guard checked the peer").server_port;
    decide(app, &p, port, when::now()).unwrap_or_else(|e| broken("voice act", &e)) // fallback: the answer is the refusal that names the cause
}

fn decide(app: &Arc<App>, p: &Map<String, Value>, port: u16, now: f64) -> Result<Out, String> {
    let s = Store::new(app.ctx.state.dir());
    if !act_switch(app.ctx.state.dir())? {
        return Ok(refused(200, "voice actions are off"));
    }
    let (Some(method), Some(target)) = (p.get("method").and_then(Value::as_str), p.get("path").and_then(Value::as_str)) else {
        return Ok(refused(400, "send method and path as text"));
    };
    let need_tap = app.ctx.cfg.voice_acts_need_tap;
    let route = match classify(method, target, need_tap) {
        Ok(r) => r,
        Err(why) => return Ok(refused(200, &why)),
    };
    let body = match clean_body(route, p.get("body").unwrap_or(&Value::Null)) { // fallback: no body is an empty body
        Ok(b) => b,
        Err(why) => return Ok(refused(200, &why)),
    };
    let text = shown(route, &body, target);
    if text.chars().count() > SHOWN_MAX {
        return Ok(refused(200, &format!("what the act carries is {} characters; the card shows at most {SHOWN_MAX}, so voice cannot ask for it", text.chars().count())));
    }
    if route.weight == "light" {
        // a voice answer's line names the session, question and label, which only its route knows: it writes the line itself
        if route.path != super::voice_question::ANSWER_ROUTE {
            log_run(app, &card_title(app, target, route.purpose, &body), target, &body, super::voice_question::Via::Voice, now)?;
        }
        let (status, result) = execute(app, route, target, body, "voice", port);
        app.wake();
        return Ok(answer(200, json!({"state": "done", "status": status, "result": result})));
    }
    let id = new_id()?;
    let expires = now + TTL_S;
    let rec = json!({"id": id, "method": method, "path": target, "body": body, "created": now, "expires": expires, "state": "waiting",
                     "by": "voice", "port": port, "status": null, "result": null, "why": null});
    let Value::Object(mut rec) = rec else { unreachable!("a JSON object literal") };
    if !waits_for_tap(route, need_tap) {
        // the spoken yes is the approval: the same record, written as running before the route runs so a failed write stops it
        rec.insert("state".into(), json!("running"));
        rec.insert("run_started".into(), json!(now));
        rec.insert("run_server".into(), json!(app.started));
        let write = |rec: &Map<String, Value>| s.lock().and_then(|_lock| Acts { s: &s }.write(&id, rec));
        write(&rec)?;
        if let Err(e) = log_run(app, &card_title(app, target, route.purpose, &body), target, &body, super::voice_question::Via::Voice, now) {
            rec.insert("state".into(), json!("refused"));
            rec.insert("why".into(), json!(format!("the run could not be recorded, so it did not run: {e}")));
            write(&rec)?;
            return Err(e);
        }
        let (status, result) = execute(app, route, target, body, "voice", port);
        app.wake();
        rec.insert("state".into(), json!("done"));
        rec.insert("status".into(), json!(status));
        rec.insert("result".into(), result.clone());
        let mut out = json!({"state": "done", "id": id, "status": status, "result": result});
        if let Err(e) = write(&rec) {
            out["warning"] = json!(unsaved(app, &id, rec, &e));
        }
        return Ok(answer(200, out));
    }
    let _lock = s.lock()?;
    Acts { s: &s }.write(&id, &rec)?;
    eprintln!("job serve: voice act: {method} {} waits for a tap", target.split('?').next().expect("a first piece"));
    Ok(answer(200, json!({"state": "pending", "id": id, "expires": expires})))
}

// ---------------------------------------------------------------- GET /api/connector/pending/<id>

/// What the connector may read of an act: `{"state": waiting | done | refused | expired, "status", "result", "why"}`.
fn view(rec: &Map<String, Value>) -> Value {
    let st = match state_of(rec) {
        "running" => "waiting", // the tap was given and the route is still running
        "failed" => "refused", // the dashboard stopped while it ran
        s => s,
    };
    let f = |k: &str| rec.get(k).cloned().unwrap_or(Value::Null); // a field the state does not set is null // fallback: a field the state does not set is null, as the contract says
    let mut v = json!({"state": st, "status": f("status"), "result": f("result"), "why": f("why")});
    if let Some(w) = rec.get("warning") {
        v["warning"] = w.clone();
    }
    v
}

pub fn pending_route(app: &Arc<App>, req: &Req, path: &str) -> Out {
    if let Err((c, why)) = guard_checks(app, req) {
        return refused(c, &why);
    }
    let id = path.strip_prefix("/api/connector/pending/").unwrap_or(""); // fallback: no id fails the id check just below and answers 404
    if !id_ok(id) {
        return refused(404, "no such voice act");
    }
    if let Some(rec) = app.voice_unsaved.lock().expect("voice unsaved lock").get(id) {
        return answer(200, view(rec));
    }
    let s = Store::new(app.ctx.state.dir());
    let r = (|| {
        let _lock = s.lock()?;
        let a = Acts { s: &s };
        let Some(mut rec) = a.read(id)? else { return Ok(None) };
        if mark_expired(&mut rec, when::now(), app.started) {
            a.write(id, &rec)?;
        }
        Ok::<_, String>(Some(rec))
    })();
    match r {
        Ok(Some(rec)) => answer(200, view(&rec)),
        Ok(None) => refused(404, "no such voice act"),
        Err(e) => broken("voice act", &e),
    }
}

// ---------------------------------------------------------------- the page: the card

/// The first clause of the route's purpose, in lower case: "stop a running job".
fn short(purpose: &str) -> String {
    let head = purpose.split([',', '.', '(']).next().unwrap_or(purpose).trim(); // a purpose always has a first piece // fallback: a split always has a first piece
    let mut c = head.chars();
    c.next().map(|f| f.to_lowercase().chain(c).collect()).unwrap_or_default() // fallback: an empty purpose has no short form
}

/// What the act touches: the job's name and project when the path holds a job id, else what the act carries. `shown` is always
/// everything the act carries (body keys and query), whatever else the line says.
fn touches(app: &Arc<App>, rec: &Map<String, Value>, text: &str, now: f64) -> Value {
    let path = rec.get("path").and_then(Value::as_str).unwrap_or(""); // fallback: a stored act always holds its path; without one nothing names a job
    if let Some(id) = path.split('?').next().unwrap_or("").split('/').find(|s| crate::core::record::is_job_id(s)) { // fallback: a split always has a first piece
        return match app.ctx.state.read_job_opt(id) {
            Ok(Some(j)) => {
                let name = j.str("name").unwrap_or(id); // fallback: a job record without a name is shown by its id
                let started = j.f64("started").filter(|_| j.state() == "running");
                let detail = [j.str("project").map(str::to_string), Some(match started {
                    Some(t) => format!("running {} min", ((now - t) / 60.0).max(0.0).round() as i64),
                    None => j.state().to_string(),
                })];
                json!({"name": name, "detail": detail.into_iter().flatten().collect::<Vec<_>>().join(" · "), "job": id, "state": j.state(), "shown": text}) // fallback: a list of parts joined
            }
            Ok(None) => json!({"name": id, "detail": "no such job record", "job": id, "shown": text}),
            Err(e) => json!({"name": id, "detail": format!("job record unreadable: {e}"), "job": id, "shown": text}),
        };
    }
    json!({"name": if text.is_empty() { path.to_string() } else { text.to_string() }, "detail": "", "shown": text})
}

/// `GET /api/voice-acts`: the acts waiting for a tap.
pub fn list(app: &Arc<App>, req: &Req) -> Out {
    if req.header("X-Connector-Secret").is_some() {
        return refused(403, "forbidden");
    }
    let s = Store::new(app.ctx.state.dir());
    let now = when::now();
    let all = match (|| {
        let _lock = s.lock()?;
        Acts { s: &s }.all(now, app.started)
    })() {
        Ok(a) => a,
        Err(e) => return broken("voice acts", &e),
    };
    let acts: Vec<Value> = all
        .iter()
        .filter(|r| matches!(state_of(r), "waiting" | "running"))
        // one that ran but could not be written still reads "running" on disk
        .filter(|r| !r.get("id").and_then(Value::as_str).is_some_and(|id| app.voice_unsaved.lock().expect("voice unsaved lock").contains_key(id)))
        .map(|r| {
            let (method, path) = (r.get("method").and_then(Value::as_str).unwrap_or(""), r.get("path").and_then(Value::as_str).unwrap_or("")); // fallback: a stored act always holds its method and path; the route is looked up again just below
            let route = classify(method, path, app.ctx.cfg.voice_acts_need_tap).ok(); // fallback: an act whose route is no longer listed shows no purpose
            let purpose = route.map(|r| r.purpose).unwrap_or(""); // fallback: an act whose route is no longer listed shows no purpose
            let mut body = r.get("body").and_then(Value::as_object).cloned().unwrap_or_default(); // fallback: a stored act without a body shows none
            mask_secrets(&mut body);
            let text = route.map(|rt| shown(rt, &body, path)).unwrap_or_default(); // fallback: an act whose route is no longer listed shows no text
            let t = touches(app, r, &text, now);
            let title = card_title(app, path, purpose, &body); // follows the body (on or off) and the job (a held job is cancelled, not stopped)
            json!({"id": r["id"], "method": method, "path": path, "body": body, "purpose": purpose,
                   "title": title, "touches": t, "created": num(r, "created"), "expires": num(r, "expires"),
                   "left": (num(r, "expires") - now).max(0.0), "running": state_of(r) == "running"})
        })
        .collect();
    let recent = match recent_runs(app, now) {
        Ok(r) => r,
        Err(e) => return broken("voice acts", &e),
    };
    Out::json(200, &json!({"acts": acts, "recent": recent, "now": now})).header("Cache-Control", "no-cache")
}

// ---------------------------------------------------------------- the page: approve and refuse

/// `POST /api/voice-acts/<id>/approve|refuse`. The page sends a one-use token from `GET /api/nudge-template` and the same-origin
/// mark; the connector's secret never passes (a connector fault cannot approve its own act).
pub fn decide_route(app: &Arc<App>, req: &Req, path: &str) -> Option<Out> {
    let rest = path.strip_prefix("/api/voice-acts/")?;
    let (id, action) = rest.split_once('/')?;
    if !["approve", "refuse"].contains(&action) || !id_ok(id) {
        return Some(Out::text(404, "no such voice act"));
    }
    if req.header("X-Connector-Secret").is_some() {
        return Some(refused(403, "forbidden"));
    }
    let now = when::now();
    let p = match read_body(req, BODY_MAX) {
        Ok(p) => p,
        Err((411, _)) => Map::new(), // no body holds no token: refused just below, as for a wrong one
        Err((c, t)) => return Some(refused(c, t)),
    };
    let same_origin = req.header("Sec-Fetch-Site").is_some_and(|v| v.trim().eq_ignore_ascii_case("same-origin"));
    let tok = p.get("token").and_then(Value::as_str);
    let tok_t = if same_origin { app.tokens.take(tok, now) } else { None };
    let Some(tok_t) = tok_t else { return Some(refused(403, "Only the dashboard page can answer this. Reload the page and try again.")) };
    let out = answer_act(app, id, action == "approve", now);
    if (400..500).contains(&out.code) {
        if let Some(k) = tok {
            app.tokens.put(k, tok_t); // refused: the token can be used again
        }
    }
    Some(out)
}

fn answer_act(app: &Arc<App>, id: &str, approve: bool, now: f64) -> Out {
    let s = Store::new(app.ctx.state.dir());
    let a = Acts { s: &s };
    if approve {
        match act_switch(app.ctx.state.dir()) {
            Ok(true) => {}
            Ok(false) => return refused(409, "voice actions are off"), // turning voice off stops everything voice started
            Err(e) => return broken("voice act", &e),
        }
    }
    // 1. under the lock: the act must still wait; mark it running or refused
    let taken = (|| {
        let _lock = s.lock()?;
        let Some(mut rec) = a.read(id)? else { return Ok::<_, String>(Err(refused(404, "no such voice act"))) };
        if mark_expired(&mut rec, now, app.started) {
            a.write(id, &rec)?;
        }
        if state_of(&rec) != "waiting" {
            let why = match state_of(&rec) {
                "expired" => "That act has expired (it waited more than 5 minutes).".to_string(),
                st => format!("That act is already {}.", if st == "running" { "running" } else { st }),
            };
            return Ok(Err(refused(409, &why)));
        }
        rec.insert("state".into(), json!(if approve { "running" } else { "refused" }));
        rec.insert("run_started".into(), json!(now));
        rec.insert("run_server".into(), json!(app.started)); // which server run started it: a later run finds an act this one left running
        if !approve {
            rec.insert("why".into(), json!("refused by you in the app"));
        }
        a.write(id, &rec)?;
        Ok(Ok(rec))
    })();
    let rec = match taken {
        Ok(Ok(r)) => r,
        Ok(Err(o)) => return o,
        Err(e) => return broken("voice act", &e),
    };
    if !approve {
        eprintln!("job serve: voice act: {} {} refused by the user", id, rec["path"]);
        return answer(200, json!({"ok": true, "state": "refused"}));
    }
    // 2. outside the lock (the route may write the connector's files itself): run it, then store the outcome
    let (method, target) = (rec["method"].as_str().unwrap_or(""), rec["path"].as_str().unwrap_or("")); // fallback: an act without method or path fails classify just below and is refused with the cause
    let route = match classify(method, target, app.ctx.cfg.voice_acts_need_tap) {
        Ok(r) => r,
        Err(why) => return store_outcome(app, &s, id, rec, "refused", None, None, Some(&why), 409),
    };
    let body = match clean_body(route, rec.get("body").unwrap_or(&Value::Null)) { // fallback: no body is an empty body
        Ok(b) => b,
        Err(why) => return store_outcome(app, &s, id, rec, "refused", None, None, Some(&why), 409),
    };
    let port = match rec.get("port").and_then(Value::as_u64).map(u16::try_from) {
        Some(Ok(p)) => p,
        _ => return broken("voice act", "the stored act holds no port"),
    };
    if let Err(e) = log_run(app, &card_title(app, target, route.purpose, &body), target, &body, super::voice_question::Via::Voice, now) {
        return store_outcome(app, &s, id, rec.clone(), "refused", None, None, Some(&format!("the run could not be recorded, so it did not run: {e}")), 500);
    }
    let (status, result) = execute(app, route, target, body, "voice, approved on the dashboard page", port);
    app.wake();
    store_outcome(app, &s, id, rec.clone(), "done", Some(status), Some(result), None, 200)
}

#[allow(clippy::too_many_arguments)]
fn store_outcome(app: &Arc<App>, s: &Store, id: &str, mut rec: Map<String, Value>, state: &str, status: Option<u16>, result: Option<Value>, why: Option<&str>, code: u16) -> Out {
    rec.insert("state".into(), json!(state));
    rec.insert("status".into(), json!(status));
    rec.insert("result".into(), result.clone().unwrap_or(Value::Null)); // fallback: an act that did not run has no result
    rec.insert("why".into(), json!(why));
    let w = (|| {
        let _lock = s.lock()?;
        Acts { s }.write(id, &rec)
    })();
    if let Err(e) = w {
        if state == "done" {
            let warning = unsaved(app, id, rec, &e);
            return answer(code, json!({"ok": true, "state": state, "status": status, "result": result, "warning": warning}));
        }
        return broken("voice act", &e);
    }
    if state == "refused" {
        return refused(code, why.unwrap_or("")); // fallback: a refusal without a reason gives an empty one
    }
    answer(code, json!({"ok": true, "state": state, "status": status, "result": result}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_is_shown_decoded() {
        let r = ROUTES.iter().find(|r| r.path == "/api/du/rescan").unwrap();
        // python3 -c "from urllib.parse import unquote_plus; print(unquote_plus('C%3A%20x%C3%A9+y'))" -> C: xé y
        assert_eq!(shown(r, &Map::new(), "/api/du/rescan?d=C%3A%20x%C3%A9+y"), "?d=C: xé y");
        assert!(pct_decode("%ff").unwrap_err().contains("UTF-8"));
        assert!(pct_decode("%zz").is_err());
    }
}
