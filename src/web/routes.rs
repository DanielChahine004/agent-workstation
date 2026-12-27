//! The route table of `job serve` (design section 6; Python `H.do_GET` and `H.post`). `handle` is a pure function of the
//! request and the app, so every route is tested without a socket. A kept route whose stage is not built answers the
//! fallthrough 404 until its stage lands.

use super::http::{asset_reply, csrf_ok, host_ok, Out, Req};
use super::pyurl::{py_float, py_int, py_repr, split_target};
use super::{assets::sha1_hex, App};
use crate::cli::ctx::{describe, Fail};
use crate::run::diskwarn;
use crate::run::gpuidle;
use crate::cli::held::{again_job, auto_held_get, auto_held_set, auto_held_set_rush, cancel_job, Again, Force, rerun_then, set_needs_ok, start_job_for, without_dead};
use crate::agents::status::{agents_ver, open_questions};
use crate::cli::status::log_progress;
use crate::core::record::{is_job_id, JobRecord, LIVE};
use crate::core::state::all_jobs;
use crate::core::when;
use crate::run::control::{not_ours, pause_job, resume_job, stop_job};
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// "Start now" lasts at most this long.
const RUSH_S: f64 = 12.0 * 3600.0;
/// A running job this old with no PROGRESS or tqdm line in its log gets one line in the job news.
const NO_PROGRESS_S: f64 = 600.0;
/// Parts of the status that change rarely: the page sends the version it holds (`shave`) and gets them only when they differ.
const SLOW_KEYS: [&str; 9] = ["replaced", "auto_held", "agent_collisions", "away", "nudge", "wait_pill", "waiting", "upstream", "cli_auth"];

/// The header a route run by voice carries; only `voice_act` sets it, and a request from outside that has it is refused.
pub const VOICE_HEADER: &str = "X-Voice-Run";
/// Who acted, for a record that has a "by" field, when the page's own button was pressed.
pub const PAGE_ACTOR: &str = "the dashboard";

/// Who acted: the page, or voice (`voice` on the spoken yes, or `voice, approved on the dashboard page` for an act the user tapped).
pub fn actor(req: &Req) -> &str {
    req.header(VOICE_HEADER).unwrap_or(PAGE_ACTOR) // fallback: a request without the voice mark is the page's own
}

pub fn handle(app: &Arc<App>, req: &Req) -> Out {
    // the voice mark is set inside this server (`voice_act::execute`); a request that brings it is a forgery
    if req.header(VOICE_HEADER).is_some() {
        return Out::text(403, "forbidden");
    }
    dispatch(app, req)
}

/// [`handle`] for a request `voice_act` built itself: it may carry the voice mark.
pub fn handle_voice(app: &Arc<App>, req: &Req) -> Out {
    dispatch(app, req)
}

fn dispatch(app: &Arc<App>, req: &Req) -> Out {
    match req.method.as_str() {
        "GET" => get(app, req),
        "POST" => post(app, req),
        // the preflight of an app page's POST to its own add-on API: the only OPTIONS the server answers
        "OPTIONS" if split_target(&req.target).is_ok_and(|(p, _)| p.starts_with("/apps/")) => super::apps::serve::post(app, req),
        // Python has no `do_<METHOD>` for the rest: `send_error(501)` comes before the Host check and any route
        other => {
            let out = Out::error_page(501, &format!("Unsupported method ({})", py_repr(other)));
            if req.target.starts_with(super::vpn_view::PATH) {
                out.header("Cache-Control", "no-store")
            } else {
                out
            }
        }
    }
}

/// Is this the hook's held ask, which the server answers on its own socket (`voice_question::ask`)?
pub fn is_hook_ask(req: &Req) -> bool {
    req.method == "POST" && !crate::core::state::is_shadow() && bad_target(req).is_none() && req.path() == super::voice_question::ASK_PATH && local_hook(req) && req.header(VOICE_HEADER).is_none()
}

/// Is this the wait for the next held question, which the server answers on its own socket (`voice_question::next`), so that a
/// caller that goes away is seen? The Host rule is that of every GET, the status' among them.
pub fn is_next_wait(req: &Req) -> bool {
    req.method == "GET" && bad_target(req).is_none() && req.path() == super::voice_question::NEXT_PATH && host_ok(req.header("Host").unwrap_or("")) && req.header(VOICE_HEADER).is_none() // fallback: a request with no Host header has an empty one, which is refused
}

/// Does the server read this request's body? Only a POST that passed the Host and CSRF checks and holds a body of the size its
/// route takes: a client that stalls its body is never waited for by a request that would be refused (job.py `post`: the checks
/// come before `read_body`). The body of any other request is left unread and the connection closes after the answer.
pub fn wants_body(req: &Req) -> bool {
    if req.method != "POST" {
        return false;
    }
    let Ok((path, _)) = split_target(&req.target) else { return false }; // fallback: a target that cannot be split takes no body, and the router answers 400 for it
    // the hook endpoint has its own checks (job.py `agent_event`): this PC only, the hook's own header, no Origin
    if path == "/api/agent-event" {
        return super::agents_api::wants_event_body(req);
    }
    if path == super::voice_question::ASK_PATH {
        return local_hook(req) && req.content_length.is_some_and(|n| n <= super::agents_api::EVENT_BODY_MAX);
    }
    // an add-on's API has its own origin rule: an app page's origin is the opaque `null`
    if path.starts_with("/apps/") {
        return super::apps::serve::wants_body(req);
    }
    // fallback: a request with no Host header has an empty one; the Host check then refuses it
    host_ok(req.header("Host").unwrap_or(""))
        && csrf_ok(req.header("Host"), req.header("Origin"), req.header("X-Requested-By"))
        && route_body_limit(&path).is_some_and(|l| req.content_length.is_some_and(|n| n <= l))
}

/// A hook's POST from this PC: a local Host, a loopback peer, no forwarding header, and no Origin (a browser sends one with every
/// POST from another site, so no web page can pass).
fn local_hook(req: &Req) -> bool {
    // fallback: a request with no Host header has an empty one, which is not this PC
    matches!(super::http::host_name(req.header("Host").unwrap_or("")).as_str(), "localhost" | "127.0.0.1" | "::1")
        && req.peer.is_some_and(|p| p.addr.is_loopback())
        && req.header("Origin").is_none()
        && !super::connector::forwarded(req)
}

/// The most `POST /api/auto-held` takes (job.py `read_body(..., 4096)`).
const AUTO_HELD_BODY_MAX: usize = 4096;
/// The most `POST /api/cli-auth/code` takes (job.py `cli_auth_post`: 2048).
const CLI_AUTH_BODY_MAX: usize = 2048;

/// The body size a POST route takes; None for a route that reads no body.
fn route_body_limit(path: &str) -> Option<usize> {
    match path {
        "/api/auto-held" | "/api/pr-seen" | "/api/upstream/tell" => Some(AUTO_HELD_BODY_MAX),
        "/api/cli-auth/code" => Some(CLI_AUTH_BODY_MAX),
        "/api/vpn/view/input" => Some(super::vpn_view::BODY_MAX),
        "/api/aside" | "/api/aside/back" => Some(super::docs::tree::ASIDE_BODY_MAX),
        "/api/setup/install" => Some(super::setup::BODY_MAX),
        "/api/setup/phone" => Some(super::setup::BODY_MAX),
        "/api/setup/machine" => Some(super::add_machine::BODY_MAX),
        "/api/versions/use" | "/api/versions/mode" | "/api/versions/fork" => Some(super::versions::BODY_MAX),
        p if super::commands::POSTS.contains(&p) => Some(super::commands::BODY_MAX),
        "/api/session/go" | "/api/session/new" | "/api/session/dismiss" => Some(super::agents_api::SESSION_BODY_MAX),
        p => super::nudge::body_limit(p).or_else(|| super::docs::routes::body_limit(p)).or_else(|| super::connector::body_limit(p)).or_else(|| super::voice_act::body_limit(p)).or_else(|| super::voice_question::body_limit(p)),
    }
}

/// 400 for a target `urlsplit` rejects (Python raises `ValueError` there and closes the connection without an answer).
fn bad_target(req: &Req) -> Option<Out> {
    split_target(&req.target).err().map(|e| Out::text(400, &format!("bad request target: {e}")))
}

fn fail(what: &str, f: Fail) -> Out {
    let m = describe(&f);
    eprintln!("job serve: {what}: {m}");
    Out::text(500, &format!("{what}: {m}"))
}

// ---------------------------------------------------------------- GET

fn get(app: &Arc<App>, req: &Req) -> Out {
    // fallback: a request with no Host header has an empty one; the Host check then refuses it
    if !host_ok(req.header("Host").unwrap_or("")) {
        return Out::text(403, "forbidden host");
    }
    if let Some(o) = bad_target(req) {
        return o;
    }
    let path = req.path();
    let a = &app.assets;
    if super::apps::serve::owns(&path) {
        return super::apps::serve::get(app, req);
    }
    match path.as_str() {
        "/" | "/index.html" => asset_reply(req, &a.index.body, &a.index.etag, "text/html; charset=utf-8", "no-cache", true, &[]),
        super::vpn_view::PAGE_PATH => super::vpn_view::page(app, req),
        "/manifest.webmanifest" => Out::new(200, a.manifest.clone(), "application/manifest+json"),
        "/map.js" => asset_reply(req, &a.map_js.body, &a.map_js.etag, "text/javascript; charset=utf-8", "no-cache", true, &[]),
        "/sw.js" => asset_reply(req, &a.sw_js.body, &a.sw_js.etag, "text/javascript; charset=utf-8", "no-cache", true, &[("Service-Worker-Allowed", "/")]),
        "/api/status" => status(app, req),
        super::voice_question::NEXT_PATH => {
            let mut caller = super::voice_question::Captured::default();
            match super::voice_question::next(app, req, &mut caller) {
                Ok(()) => caller.0.expect("a caller that stays is always answered"),
                Err(e) => Out::text(500, &format!("the reply could not be kept: {e}")),
            }
        }
        "/api/voice-acts" => super::voice_act::list(app, req), // the acts voice waits to run: the Map's card
        p if p.starts_with("/api/connector/pending/") => super::voice_act::pending_route(app, req, p), // the connector's guard, not the page's
        "/api/routes" => Out::json(200, &super::route_list::to_json_for(app.ctx.cfg.voice_acts_need_tap)).header("Cache-Control", "no-cache"),
        "/api/setup" => super::setup::get(app),
        "/api/versions" => super::versions::get(app),
        "/api/commands" => super::commands::list(app),
        "/api/session-go" => super::agents_api::session_go_get(app), // the Go card's records
        "/api/say-all" => super::nudge::say_all_status(app, when::now()),
        "/api/nudge-template" => super::nudge::template_route(app, when::now()),
        "/api/away/standin" => super::nudge::standin_route(app, when::now()),
        "/api/away/report" => super::nudge::report_route(app),
        "/api/job-news" => job_news(app, req),
        p if p.starts_with("/api/shot/") => super::agents_api::shot(app, p),
        p if super::cluster::owns_get(p) => super::cluster::get(app, p, req.param("k").as_deref()), // the cluster status page and its live numbers
        p if super::docs::routes::owns_get(p) => super::docs::routes::get(app, req),
        p if super::jobviz::owns_get(p) => super::jobviz::get(app, req), // an opened job card's live curves and picture
        "/api/bugs" => super::upstream::handlers::bugs(app, req),
        "/api/exp-build" => super::upstream::handlers::exp_build(app),
        "/api/pr-view" => super::upstream::handlers::pr_view(app, req),
        "/api/usage" => Out::json(200, &app.plan.spend.report(30)).header("Cache-Control", "no-cache"),
        "/api/tokens" => gauge_tokens(app),
        "/api/usage-breakdown" => gauge_breakdown(app, req),
        "/api/vpn/reconnect" => super::vpn_reconnect::get(app),
        super::vpn_view::PATH => super::vpn_view::get(app, req),
        "/api/workspaces" => workspaces(app),
        "/api/claude-files" => match app.claude_files.get(app) {
            Ok(v) => Out::json(200, &v).header("Cache-Control", "no-cache"),
            Err(e) => fail("claude files", crate::cli::ctx::Fail::Msg(e)),
        },
        "/api/repos" => Out::json(200, &app.repos.info(app)).header("Cache-Control", "no-cache"),
        "/api/disk-tree" => disk_tree(app, req),
        "/api/skills" => super::skills::get(app),
        p if p.starts_with("/api/command-files/") => super::commands::files(app, &p["/api/command-files/".len()..]),
        p if p.starts_with("/api/command-output/") => super::commands::output(app, &p["/api/command-output/".len()..]),
        p if p.starts_with("/api/log/") => log(app, req),
        p if p.starts_with("/api/local-chat/") => super::local_chat::get(app, p),
        p if p.starts_with("/fonts/") && font_name(p) => match a.fonts.get(&p[1..]) {
            Some(f) => asset_reply(req, &f.body, &f.etag, "font/woff2", "public, max-age=31536000, immutable", false, &[]),
            None => Out::text(404, "not found"),
        },
        p => match a.icons.iter().find(|(f, ..)| p.strip_prefix('/') == Some(f)) {
            Some((_, bytes, ..)) => Out::new(200, *bytes, "image/png").header("Cache-Control", "max-age=86400"),
            None => Out::text(404, "not found"),
        },
    }
}

/// `/fonts/[a-z0-9-]+\.woff2`
fn font_name(p: &str) -> bool {
    p.strip_prefix("/fonts/").and_then(|n| n.strip_suffix(".woff2")).is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'))
}

fn status(app: &Arc<App>, req: &Req) -> Out {
    // an add-on that only reads the status (push alerts) says so: it is not someone looking, so it must not keep the sampler fast
    if req.header("X-Not-A-Viewer").is_none() && app.viewer_seen(when::now()) {
        app.wake();
        app.upstream.wake_gh();
    }
    let sample = match app.latest() {
        Some(Ok(s)) => s,
        Some(Err(e)) => return Out::text(500, &format!("the latest sample failed: {e}")),
        None => return Out::text(503, "no sample yet"),
    };
    let mut v = sample.v.clone();
    // the low-disk warnings, read before `machine.disks` may be left out below: they are items of the `waiting` list
    let disk_warned = match diskwarn::raised_in(v["machine"].get("disks")) {
        Ok(w) => w,
        Err(e) => return Out::text(500, &e.to_string()),
    };
    // away mode and the nudge: read now, so the wait seconds and the parked ages are current
    // fallback: no agents block yet means no sessions, as Python
    let agents: Vec<Value> = v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default();
    let (away, nudge) = super::nudge::status_blocks(app, &agents, when::now());
    v.insert("away".into(), away);
    v.insert("nudge".into(), nudge);
    app.plan.status_parts(&mut v); // `cli_auth` and `plan_usage` (stage 5, part F)
    // Python: `float(...)`, and a ValueError means 0 (no filter); `nan` is no filter either; `inf` filters out every sample
    // fallback: a bad `since` means no filter, as Python (item 4 of plan/specs/stage3_fix.md)
    let since = req.param("since").and_then(|s| py_float(&s)).unwrap_or(0.0);
    if since > 0.0 {
        // the page keeps its own history; send only what is new
        // fallback: a history point with no time falls outside the window
        let h: Vec<Value> = v["history"].as_array().expect("history is a list").iter().filter(|h| h["t"].as_f64().unwrap_or(0.0) > since).cloned().collect();
        v.insert("history".into(), Value::Array(h));
        v.insert("history_since".into(), json!(since)); // an infinite `since` is null here; the body below says `Infinity`, as Python's `json.dumps`
    }
    // Finished jobs and disks rarely change: send them only when they differ from what the page has.
    let jobs = v["jobs"].as_array().expect("jobs is a list").clone();
    // fallback: a record with no state is not live
    let live = |j: &Value| LIVE.contains(&j["state"].as_str().unwrap_or(""));
    let done: Vec<&Value> = jobs.iter().filter(|j| !live(j)).collect();
    // fallback: an absent key or reading shows as JSON null, as Python dict.get returns None
    let disks = v["machine"].get("disks").cloned().unwrap_or(Value::Null);
    let key = sha1_hex(&[serde_json::to_string(&json!([done, disks])).expect("JSON serialises").as_bytes()])[..12].to_string();
    if req.param("have").as_deref() == Some(key.as_str()) {
        v.insert("jobs".into(), Value::Array(jobs.iter().filter(|j| live(j)).cloned().collect()));
        if let Some(m) = v.get_mut("machine").and_then(Value::as_object_mut) {
            if m.contains_key("disks") {
                m.insert("disks".into(), Value::Null);
            }
        }
        v.insert("static_same".into(), json!(true));
    }
    v.insert("static".into(), json!(key));
    super::upstream::handlers::status_blocks(app, req, &mut v);
    v.insert("web_ver".into(), json!(app.assets.web_ver));
    v.insert("server_started".into(), json!(app.started));
    // the project docs: plans, Waiting items, spec checklists, chat (each left out when the page holds its version); read the agents
    // before the page's `ahave` leaves them out
    if let Err(e) = app.docs.add_status(&mut v, req.param("pdv").as_deref(), req.param("phave").as_deref()) {
        return fail("status", crate::cli::ctx::Fail::Core(e));
    }
    // the agents: the open selector questions are made per request; the list is left out when the page holds this version (?ahave=)
    let agents: Vec<Value> = v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default(); // fallback: a sample with no agent list has none
    let mut open = open_questions(&agents);
    let answered = super::voice_question::add_open(app, &mut open, &agents);
    // a session whose tapped answer is on its way no longer needs the user: its card and the headline's counts say so
    if let Some(list) = v.get_mut("agents").and_then(Value::as_array_mut) {
        let n = super::voice_question::mark_answered(app, list) as i64;
        if n > 0 {
            let head = &mut v["headline"];
            let (Some(needs), Some(working)) = (head["needs_you"].as_i64(), head["working"].as_i64()) else { return Out::text(500, "the sample's headline has no needs_you and working counts") };
            head["needs_you"] = json!(needs - n);
            head["working"] = json!(working + n);
        }
    }
    // the one list of what waits on the user, and each session's share of it
    let waiting = match app.docs.waiting_list(&app.ctx, &v, &disk_warned, &open) {
        Ok(w) => w,
        Err(e) => return fail("status", crate::cli::ctx::Fail::Core(e)),
    };
    if let Some(list) = v.get_mut("agents").and_then(Value::as_array_mut) {
        super::waiting::mark_agents(list, &waiting);
    }
    v.insert("waiting".into(), Value::Array(waiting));
    let mut questions = json!({"open": open});
    if !answered.is_empty() {
        questions["answered"] = Value::Array(answered);
    }
    v.insert("questions".into(), questions);
    if v.get("agents").is_some_and(Value::is_array) {
        let av = agents_ver(v["agents"].as_array().expect("agents is a list"));
        v.insert("agents_ver".into(), json!(av));
        if req.param("ahave").as_deref() == Some(av.as_str()) {
            v.remove("agents");
        }
    }
    // the slow parts: left out when the page already holds them
    let slow: Map<String, Value> = SLOW_KEYS.iter().filter_map(|k| v.get(*k).map(|x| (k.to_string(), x.clone()))).collect();
    let sv = sha1_hex(&[serde_json::to_string(&slow).expect("JSON serialises").as_bytes()])[..12].to_string();
    let mut keys: Vec<&String> = slow.keys().collect();
    keys.sort();
    v.insert("slow_keys".into(), json!(keys));
    v.insert("slow_ver".into(), json!(sv));
    if req.param("shave").as_deref() == Some(sv.as_str()) {
        for k in slow.keys() {
            v.remove(k);
        }
    }
    let mut out = Out::json(200, &Value::Object(v)).gz();
    if since == f64::INFINITY {
        out.body = replace_once(&out.body, b"\"history_since\":null", b"\"history_since\":Infinity");
    }
    out
}

/// `body` with the one `from` replaced by `to`; a body without exactly one `from` is a bug.
fn replace_once(body: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at: Vec<usize> = (0..=body.len().saturating_sub(from.len())).filter(|&i| body[i..].starts_with(from)).collect();
    assert_eq!(at.len(), 1, "expected one {:?} in the status body", String::from_utf8_lossy(from));
    [&body[..at[0]], to, &body[at[0] + from.len()..]].concat()
}

fn log(app: &Arc<App>, req: &Req) -> Out {
    let path = req.path();
    // fallback: a split always yields a first piece; the default is never used
    let jid = path.rsplit('/').next().unwrap_or("");
    if jid.is_empty() || !jid.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c) || c == b'-') {
        return Out::text(400, "bad id");
    }
    // Python `int()` reads n (`1_0`, Unicode digits, any size: clamped to 1..=5000). A missing or blank n is 200 lines; one `int()` refuses
    // is 200 lines too, as Python, and is logged and counted each time.
    let n = match req.param("n").filter(|s| !s.is_empty()) {
        None => 200,
        Some(s) => match py_int(&s) {
            Some(n) => n.clamp(1, 5000),
            None => {
                crate::core::fallback::used("log length", format!("n={s:?} is not a number"), "200 lines, as Python");
                200
            }
        },
    } as usize;
    let text = crate::run::reason::tail_text(&app.ctx.state.log_path(jid), n);
    Out::new(200, text, "text/plain; charset=utf-8")
}

/// Jobs a session registered that ended since `since`, oldest first: what the job-news hook tells the session at the start of
/// its next turn. A held job that could not start (`blocked`) counts too.
fn job_news(app: &Arc<App>, req: &Req) -> Out {
    let since = match req.param("since") {
        None => 0.0,
        Some(s) => match py_float(&s) {
            Some(x) => x,
            None => return Out::text(400, "bad query"),
        },
    };
    // The news line of a quiet job is written into the job record once (`no_progress_noted`). Any web page can send this GET,
    // so only a request the browser marks same-origin, or one with no such mark (the hook, curl), writes.
    let may_note = !crate::core::state::is_shadow() && matches!(req.header("Sec-Fetch-Site").map(|v| v.trim().to_lowercase()).as_deref(), None | Some("same-origin"));
    // fallback: no session parameter means an empty session, as Python
    let session = req.param("session").unwrap_or_default();
    let now = when::now();
    let out = (|| -> Result<Vec<Value>, Fail> {
        if session.is_empty() {
            return Ok(vec![]);
        }
        let scan = all_jobs(&app.ctx.state)?;
        let mut out = vec![];
        let mine = |r: &JobRecord| r.str("session") == Some(session.as_str());
        for r in scan.jobs.iter().filter(|r| mine(r)) {
            // fallback: a record with no end time counts as 0, as Python
            let ended = r.f64("ended").unwrap_or(0.0);
            if r.state() == "held" {
                let blocked = r.get("blocked").is_some_and(|b| !b.is_null() && b.as_str() != Some(""));
                // fallback: a record with no blocked or submit time counts as 0, as Python
                let at = r.f64("blocked_t").filter(|x| *x != 0.0).or_else(|| r.f64("submitted").filter(|x| *x != 0.0)).unwrap_or(0.0);
                if !blocked || at < since {
                    continue;
                }
            } else if r.is_live() || ended < since {
                continue;
            }
            let mut m = Map::new();
            for k in ["id", "name", "state", "exit", "ended", "started", "reason", "blocked", "log", "out"] {
                // fallback: an absent key or reading shows as JSON null, as Python dict.get returns None
                m.insert(k.into(), r.get(k).cloned().unwrap_or(Value::Null));
            }
            let exists = r.str("out").is_some_and(|o| !o.is_empty() && std::path::Path::new(o).exists());
            m.insert("out_exists".into(), json!(exists));
            out.push(Value::Object(m));
        }
        // one line per running job, once, when it has run over NO_PROGRESS_S with no progress line in its log
        for r in scan.jobs.iter().filter(|r| mine(r) && r.state() == "running" && !truthy(r.get("no_progress_noted"))) {
            let (Some(started), Some(log)) = (r.f64("started").filter(|x| *x != 0.0), r.str("log").filter(|l| !l.is_empty())) else { continue };
            if now - started < NO_PROGRESS_S || log_progress(log).is_some() {
                continue;
            }
            if may_note {
                app.ctx.state.update_job(r.id(), |x| x.set("no_progress_noted", now))?;
            }
            out.push(json!({"id": r.id(), "name": r.get("name"), "state": "running", "exit": null, "ended": null, "started": started, "log": log,
                            "out": r.get("out"), "out_exists": false,
                            "reason": format!("over {} min with no PROGRESS line in its log, so the dashboard shows no progress bar", NO_PROGRESS_S as i64 / 60)}));
        }
        // one line per --gpu job, once, when its runner marked it as holding the GPU unused while another job waited
        for r in scan.jobs.iter().filter(|r| mine(r) && !truthy(r.get(gpuidle::NOTED_KEY))) {
            let Some(reason) = gpuidle::news_reason(r)? else { continue };
            if may_note {
                app.ctx.state.update_job(r.id(), |x| x.set(gpuidle::NOTED_KEY, now))?;
            }
            // a job that has ended reads `ran`: the line is still news to a session that was away
            let state = if r.is_live() { r.state() } else { "ran" };
            out.push(json!({"id": r.id(), "name": r.get("name"), "state": state, "exit": null, "ended": r.get("ended"), "started": r.get("started"),
                            "log": r.get("log"), "out": r.get("out"), "out_exists": false, "reason": reason}));
        }
        Ok(out)
    })();
    match out {
        Ok(jobs) => {
            let mut v = json!({"t": now, "jobs": jobs});
            // only the upstream owner's session gets this key (the unread upstream news); the agent list is the sampler's last scan. Python
            // answers "" when the text cannot be made; here the cause is named, logged and counted, and the owner's session reads it
            let agents = super::upstream::handlers::agents_of(app);
            match super::upstream::watch::turn_text(&app.upstream.watch, &session, &agents, &app.upstream.owner, now) {
                Ok(t) if t.is_empty() => {}
                Ok(t) => v["upstream"] = json!(t),
                Err(e) => {
                    crate::core::fallback::used_once(&format!("job-news upstream\0{e}"), "upstream news text", &e, "a line that says the news could not be read");
                    v["upstream"] = json!(format!("Upstream news could not be read: {e}"));
                }
            }
            Out::json(200, &v)
        }
        Err(f) => fail("job news", f),
    }
}

/// What lives in each code folder and in the shared builds folder (cached scans; empty roots while the first runs).
fn workspaces(app: &Arc<App>) -> Out {
    match app.storage.workspaces() {
        Ok(v) => Out::json(200, &v).header("Cache-Control", "no-cache"),
        Err(e) => fail("workspaces", e.into()),
    }
}

/// `GET /api/disk-tree?d=C:`: a Windows drive's saved scan, with the Linux tree in the WSL disk image.
fn disk_tree(app: &Arc<App>, req: &Req) -> Out {
    // fallback: no drive parameter is an empty name, which is no drive and answers not measured, as Python
    let d = req.param("d").unwrap_or_default().to_uppercase();
    let valid = d.len() == 2 && d.as_bytes()[0].is_ascii_uppercase() && d.ends_with(':');
    if !valid {
        return Out::text(404, "not measured yet");
    }
    match app.storage.disk_tree(&d) {
        Ok(Some(v)) => Out::json(200, &v).header("Cache-Control", "no-cache"),
        Ok(None) => Out::text(404, "not measured yet"),
        Err(e) => fail("disk tree", e.into()),
    }
}

/// `POST /api/du/rescan[?d=C:]`: measure the Windows drives again now (one drive, or all).
fn du_rescan(app: &Arc<App>, req: &Req) -> Out {
    if crate::core::state::is_shadow() {
        return Out::json(409, &json!({"error": "shadow mode: use the live dashboard"}));
    }
    // fallback: no drive parameter means all drives, as Python
    let d = req.param("d").unwrap_or_default().to_uppercase();
    let names: Vec<String> = match app.storage.disks() {
        Ok(di) => di.volumes.iter().map(|v| v.name.clone()).collect(),
        Err(e) => return fail("disk rescan", e.into()),
    };
    if !d.is_empty() && !names.contains(&d) {
        return Out::text(404, "no such drive");
    }
    eprintln!("du rescan requested: {}", if d.is_empty() { "all drives" } else { d.as_str() });
    match app.storage.request_windu((!d.is_empty()).then(|| vec![d])) {
        Ok(()) => Out::json(200, &json!({"ok": true})),
        Err(e) => fail("disk rescan", e.into()),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null) | Some(Value::Bool(false))) && v.and_then(Value::as_str) != Some("")
}

// ---------------------------------------------------------------- POST

fn post(app: &Arc<App>, req: &Req) -> Out {
    if crate::core::state::is_shadow() {
        return Out::text(403, "preview: read only");
    }
    // the hook endpoint comes before the page's Host and CSRF rules: it has its own (job.py `post`)
    if let Some(o) = bad_target(req) {
        return o;
    }
    if req.path() == "/api/agent-event" {
        return super::agents_api::agent_event(app, req);
    }
    // the question hook sends plain JSON with no header of its own, so it too comes before the page's rules
    if req.path() == super::voice_question::ASK_PATH {
        if !local_hook(req) {
            return Out::text(403, "forbidden");
        }
        let mut caller = super::voice_question::Captured::default();
        return match super::voice_question::ask(app, req, &mut caller) {
            Ok(()) => caller.0.expect("an in-process ask is always answered"),
            Err(e) => Out::text(500, &format!("the reply could not be kept: {e}")),
        };
    }
    if req.path().starts_with("/apps/") {
        return super::apps::serve::post(app, req);
    }
    // fallback: a request with no Host header has an empty one; the Host check then refuses it
    if !host_ok(req.header("Host").unwrap_or("")) {
        return Out::text(403, "forbidden host");
    }
    // CSRF: another site cannot add a custom header without a CORS preflight, which this server never grants; and when the
    // browser sends Origin it must be this same host.
    if !csrf_ok(req.header("Host"), req.header("Origin"), req.header("X-Requested-By")) {
        return Out::text(403, "forbidden");
    }
    if let Some(o) = bad_target(req) {
        return o;
    }
    let path = req.path();
    // first, so that no other module sees a body with what the user typed
    if let Some(o) = super::vpn_view::post(app, req, &path) {
        return o;
    }
    if let Some(id) = path.strip_prefix("/api/open-session/").filter(|i| !i.is_empty() && !i.contains('/')) {
        return super::agents_api::open_session(app, req, id);
    }
    if super::commands::POSTS.contains(&path.as_str()) {
        return super::commands::post(app, req, &path);
    }
    if matches!(path.as_str(), "/api/session/go" | "/api/session/new" | "/api/session/dismiss") {
        return super::agents_api::session_post(app, req, &path);
    }
    if let Some(o) = super::voice_question::answer_route(app, req, &path).or_else(|| super::voice_question::release_route(app, req, &path)) {
        app.wake();
        return o;
    }
    if let Some(o) = super::voice_act::decide_route(app, req, &path) {
        app.wake();
        return o;
    }
    if let Some(o) = super::connector::post(app, req, &path) {
        if o.code == 200 {
            app.wake(); // as Python: the page shows the new sign-in state at once
        }
        return o;
    }
    if let Some(o) = super::local_chat::post(app, &path) {
        return o;
    }
    if let Some(o) = super::nudge::post(app, req, &path) {
        app.wake();
        return o;
    }
    if path == "/api/auto-held" {
        let r = auto_held_api(app, req);
        app.wake();
        return r;
    }
    if let Some(r) = super::docs::routes::post(app, req) {
        return r;
    }
    if let Some(o) = super::upstream::handlers::post(app, req, &path) {
        app.wake();
        return o;
    }
    if path == "/api/cli-auth/start" || path == "/api/cli-auth/code" {
        return cli_auth_post(app, req, path.ends_with("/start"));
    }
    if path == "/api/setup/phone" {
        return super::setup::post_phone(app);
    }
    if path == "/api/setup/machine" {
        return super::add_machine::post(app, req);
    }
    if path == "/api/setup/install" {
        return super::setup::post_install(app, req);
    }
    match path.as_str() {
        "/api/versions/use" => return super::versions::post_use(app, req),
        "/api/versions/mode" => return super::versions::post_mode(app, req),
        "/api/versions/fork" => return super::versions::post_fork(app, req),
        _ => {}
    }
    if path == "/api/du/rescan" {
        return du_rescan(app, req);
    }
    if path == "/api/vpn/reconnect" {
        return super::vpn_reconnect::post(app);
    }
    let Some((action, id)) = job_action(&path) else { return Out::text(404, "no such job") };
    if !app.ctx.state.job_path(id).exists() {
        return Out::text(404, "no such job");
    }
    // fallback: the failure answer is built from the error, so the caller sees the cause
    let r = job_button(app, req, action, id).unwrap_or_else(|f| fail(&format!("{action} {id}"), f));
    app.wake(); // sample again at once so the page shows the new state
    r
}

/// `/api/(stop|pause|resume|start|again|hold-ok|needs-ok|rerun-dep|without-dep)/<job id>`
fn job_action(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/api/")?;
    let (action, id) = rest.split_once('/')?;
    (["stop", "pause", "resume", "start", "again", "hold-ok", "needs-ok", "rerun-dep", "without-dep"].contains(&action) && is_job_id(id)).then_some((action, id))
}

fn job_button(app: &Arc<App>, req: &Req, action: &str, id: &str) -> Result<Out, Fail> {
    let ctx = &app.ctx;
    fn be(app: &App) -> Result<&dyn crate::run::backend::Backend, Fail> {
        Ok(app.ctx.be()?)
    }
    let (ok, msg) = match action {
        "stop" => {
            let state = ctx.state.read_job(id)?;
            if state.state() == "held" {
                // never started: cancel it
                cancel_job(ctx, id, actor(req))?
            } else if !state.is_live() {
                return Ok(Out::text(409, &format!("{id} already finished")));
            } else {
                let be = be(app)?;
                if !be.owns(&state) {
                    // another implementation's job: refused, and the caller is told why
                    return Ok(Out::text(409, &not_ours(be, &state)));
                }
                // The answer comes from the real result, so a failed stop is a 500 with its cause, not a "stopping" nobody checks.
                // (This request's thread waits up to the stop grace; the other requests have their own threads.)
                stop_job(&ctx.state, be, id, Some(actor(req)))?;
                (true, format!("stopping {id}"))
            }
        }
        "start" => start_job_for(ctx, id, actor(req), Force::default(), true)?,
        "again" => {
            let mut notes = vec![];
            let (ok, msg) = again_job(ctx, id, Again::Rerun, &mut notes)?;
            let mut lines = vec![msg];
            lines.extend(notes);
            (ok, lines.join("\n"))
        }
        // JSON: the page watches the new runs too, so one that fails at once is said
        "rerun-dep" | "without-dep" => {
            let d = if action == "rerun-dep" {
                rerun_then(ctx, id, actor(req))?
            } else {
                let (ok, msg) = without_dead(ctx, id, actor(req))?;
                crate::cli::held::Rerun { ok, msg, reruns: vec![], job: id.to_string() }
            };
            return Ok(Out::json(if d.ok { 200 } else { 409 }, &json!({"ok": d.ok, "msg": d.msg, "reruns": d.reruns, "job": d.job})));
        }
        "hold-ok" | "needs-ok" => set_needs_ok(ctx, id, action == "needs-ok")?,
        "pause" => pause_job(&ctx.state, be(app)?, id, None)?,
        "resume" => resume_job(&ctx.state, be(app)?, id)?,
        other => unreachable!("job_action admits only the nine buttons, not {other}"),
    };
    Ok(Out::text(if ok { 200 } else { 409 }, &msg))
}

// ---------------------------------------------------------------- the Claude plan gauges (stage 5, part F)

/// `GET /api/tokens`: the Week card's sheet; a failure is a 500 with the reason, which the sheet shows.
fn gauge_tokens(app: &Arc<App>) -> Out {
    match app.plan.tokens_body() {
        Ok(body) => Out::new(200, body, "application/json").header("Cache-Control", "no-cache"),
        Err(e) => Out::json(500, &json!({"error": format!("Error: {e}")})).header("Cache-Control", "no-cache"),
    }
}

/// `GET /api/usage-breakdown`: where the plan went; 304 when the page already has this version (the exact tag, as Python compares).
fn gauge_breakdown(app: &Arc<App>, req: &Req) -> Out {
    let (tag, body) = app.plan.breakdown_answer(app);
    let etag = format!("\"{tag}\"");
    if req.header("If-None-Match") == Some(etag.as_str()) {
        let mut o = Out::new(304, vec![], "application/json").header("ETag", &etag).header("Cache-Control", "no-cache");
        o.ctype = None;
        return o;
    }
    Out::new(200, body, "application/json").header("ETag", &etag).header("Cache-Control", "no-cache").gz()
}

/// `POST /api/cli-auth/start` and `/api/cli-auth/code {"code": text}` (job.py `cli_auth_post`).
fn cli_auth_post(app: &Arc<App>, req: &Req, start: bool) -> Out {
    let auth = &app.plan.auth;
    if start {
        return match auth.start() {
            Ok(()) => Out::json(200, &json!({"ok": true})),
            Err(e) if e == super::plan::auth::SHADOW_REFUSAL => Out::json(409, &json!({"error": e})),
            Err(e) => fail("cli-auth start", Fail::Msg(e)),
        };
    }
    if !req.content_length.is_some_and(|n| n <= CLI_AUTH_BODY_MAX) {
        return Out::text(400, "bad length");
    }
    let body = match serde_json::from_slice::<Value>(&req.body) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("job serve: cli-auth code: the body is no JSON: {e}");
            return Out::text(400, "bad json");
        }
    };
    // a body that is no object, or has no `code`, is a code of None, which the shape check refuses (Python: `p.get("code") if isinstance(p, dict) else None`)
    let code = match body.get("code") {
        Some(c) => c.clone(),
        None => Value::Null,
    };
    let (status, msg) = auth.submit(&code);
    if status == 200 {
        app.wake();
    }
    Out::json(status, &json!({"ok": status == 200, "msg": msg}))
}

/// `POST /api/auto-held {"on": bool}` or `{"rush": bool}`. `{"rush": true}` turns the switch on and starts eligible held jobs now
/// instead of after an idle hour; `{"rush": false}` goes back to the idle wait.
fn auto_held_api(app: &Arc<App>, req: &Req) -> Out {
    let body = match read_body(req, 4096) {
        Ok(b) => b,
        Err((code, text)) => return Out::text(code, text),
    };
    let ctx = &app.ctx;
    let by = actor(req);
    let written = if let Some(rush) = body.get("rush").and_then(Value::as_bool) {
        if rush {
            auto_held_set_rush(ctx, true, by, Some(when::now() + RUSH_S))
        } else {
            match auto_held_get(ctx) {
                Ok(cur) => auto_held_set(ctx, cur.on, by),
                Err(f) => Err(f),
            }
        }
    } else if let Some(on) = body.get("on").and_then(Value::as_bool) {
        auto_held_set(ctx, on, by)
    } else {
        return Out::text(400, "send {\"on\": true}, {\"on\": false}, {\"rush\": true} or {\"rush\": false}");
    };
    match written {
        Ok(d) => Out::json(200, &d),
        Err(f) => fail("auto-held", f),
    }
}

/// A JSON object body of at most `limit` bytes, else `(http code, text)`.
pub(crate) fn read_body(req: &Req, limit: usize) -> Result<Map<String, Value>, (u16, &'static str)> {
    let Some(n) = req.content_length else { return Err((411, "length required")) };
    if n > limit {
        return Err((413, "too large"));
    }
    match serde_json::from_slice::<Value>(&req.body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err((400, "bad json")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_is_read_only_after_the_host_and_csrf_checks() {
        let req = |host: &str, by: Option<&str>, len: Option<usize>, target: &str| Req {
            method: "POST".into(),
            target: target.into(),
            headers: [("Host", host), ("X-Requested-By", by.unwrap_or(""))].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            body: vec![],
            content_length: len,
            peer: None,
        };
        assert!(wants_body(&req("127.0.0.1:1", Some("jobs-dashboard"), Some(10), "/api/auto-held")));
        assert!(wants_body(&req("127.0.0.1:1", Some("jobs-dashboard"), Some(4096), "http://x.invalid/api/auto-held?a=1")));
        assert!(!wants_body(&req("evil.example", Some("jobs-dashboard"), Some(10), "/api/auto-held"))); // foreign Host
        assert!(!wants_body(&req("127.0.0.1:1", None, Some(10), "/api/auto-held"))); // no CSRF header
        assert!(!wants_body(&req("127.0.0.1:1", Some("jobs-dashboard"), Some(4097), "/api/auto-held"))); // over the limit: 413 without reading
        assert!(!wants_body(&req("127.0.0.1:1", Some("jobs-dashboard"), None, "/api/auto-held")));
        assert!(!wants_body(&req("127.0.0.1:1", Some("jobs-dashboard"), Some(10), "/api/stop/0101-100000-aaa1"))); // no route reads a body here
    }

    #[test]
    fn one_replacement_exactly() {
        assert_eq!(replace_once(b"{\"a\":null,\"b\":1}", b"\"a\":null", b"\"a\":Infinity"), b"{\"a\":Infinity,\"b\":1}");
        assert!(std::panic::catch_unwind(|| replace_once(b"{}", b"\"a\":null", b"x")).is_err());
    }

    #[test]
    fn job_action_paths() {
        assert_eq!(job_action("/api/stop/0101-100000-aaa1"), Some(("stop", "0101-100000-aaa1")));
        assert_eq!(job_action("/api/hold-ok/0101-100000-aaa1"), Some(("hold-ok", "0101-100000-aaa1")));
        assert_eq!(job_action("/api/rerun-dep/0101-100000-aaa1"), Some(("rerun-dep", "0101-100000-aaa1")));
        assert_eq!(job_action("/api/without-dep/0101-100000-aaa1"), Some(("without-dep", "0101-100000-aaa1")));
        for bad in ["/api/stop/0101-100000-aaa", "/api/stop/0101-100000-aaa1/x", "/api/kill/0101-100000-aaa1", "/api/stop/0101-100000-AAA1", "/api/stop/"] {
            assert_eq!(job_action(bad), None, "{bad}");
        }
    }

    #[test]
    fn font_names() {
        assert!(font_name("/fonts/ibm-plex-mono-400-latin.woff2"));
        for bad in ["/fonts/.woff2", "/fonts/A.woff2", "/fonts/a/b.woff2", "/fonts/a.woff", "/fonts/a_b.woff2"] {
            assert!(!font_name(bad), "{bad}");
        }
    }

    #[test]
    fn body_rules() {
        let req = |len: Option<usize>, body: &str| Req { method: "POST".into(), target: "/".into(), headers: vec![], body: body.as_bytes().to_vec(), content_length: len, peer: None };
        assert_eq!(read_body(&req(None, ""), 10).unwrap_err(), (411, "length required"));
        assert_eq!(read_body(&req(Some(11), "{}"), 10).unwrap_err(), (413, "too large"));
        assert_eq!(read_body(&req(Some(1), "x"), 10).unwrap_err(), (400, "bad json"));
        assert_eq!(read_body(&req(Some(2), "[]"), 10).unwrap_err(), (400, "bad json"));
        assert!(read_body(&req(Some(8), "{\"on\":1}"), 10).is_ok());
    }
}
