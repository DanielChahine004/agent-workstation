//! The routes, status blocks, poller thread and timer of the upstream watch. `routes.rs` and `server.rs` call these in one small
//! block each. Every acting route answers 409 in shadow mode (design section 4).

use crate::core::testrun::{self, Outside};
use super::github::{FRESH_S, POLL_S};
use crate::core::fallback;
use crate::core::state::is_shadow;
use crate::core::when;
use crate::web::http::{Out, Req};
use crate::web::timers::{Schedule, Timer};
use crate::web::App;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::{Arc, OnceLock};

fn name_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[\w.-]+/[\w.-]+$").expect("static pattern"))
}

/// The dashboard's session list as of the latest sample (Python `latest["v"]["agents"]`); empty until the agents block is built.
pub fn agents_of(app: &App) -> Vec<Value> {
    match app.latest() {
        Some(Ok(s)) => match s.v.get("agents") {
            Some(Value::Array(a)) => a.clone(),
            // fallback: a sample whose agents block is not a list has no agents, as Python
            _ => vec![],
        },
        // fallback: no sample yet, or a failed one, has no agents, as Python
        _ => vec![],
    }
}

// ---------------------------------------------------------------- GET

/// `GET /api/bugs`: the ledger, cached; 304 when the page already has this version.
pub fn bugs(app: &Arc<App>, req: &Req) -> Out {
    let (tag, body) = app.upstream.ledger.get();
    let q = format!("\"{tag}\"");
    let hs = [("ETag", q.as_str()), ("Cache-Control", "no-cache")];
    if req.header("If-None-Match") == Some(q.as_str()) {
        let mut o = Out { code: 304, body: vec![], ctype: None, gz: false, encoded: false, headers: vec![], bare: None };
        for (k, v) in hs {
            o = o.header(k, v);
        }
        return o;
    }
    let mut o = Out::new(200, body, "application/json");
    for (k, v) in hs {
        o = o.header(k, v);
    }
    o
}

/// `GET /api/exp-build`.
pub fn exp_build(app: &Arc<App>) -> Out {
    Out::json(200, &super::ledger::exp_build_view(app.upstream.exp_build_file.as_deref())).header("Cache-Control", "no-cache")
}

/// `GET /api/pr-view?repo=owner/name&number=N`: one watched pull request as a picture, from the cache (never from GitHub).
pub fn pr_view(app: &Arc<App>, req: &Req) -> Out {
    // fallback: an absent parameter reads as empty, which the check below refuses with 400
    let (repo, num) = (req.param("repo").unwrap_or_default(), req.param("number").unwrap_or_default());
    if !(name_re().is_match(&repo) && !num.is_empty() && num.len() <= 9 && num.bytes().all(|c| c.is_ascii_digit())) {
        return Out::text(400, "repo must look like owner/name and number must be a whole number");
    }
    let n: i64 = num.parse().expect("1 to 9 digits");
    match app.upstream.gh.view(&repo, n) {
        None => Out::text(404, "not found"),
        Some(mut doc) => {
            // approvals are not part of this build (plan/scope.md): no picture has a next step
            doc["pending"] = Value::Null;
            Out::json(200, &doc).header("Cache-Control", "no-cache")
        }
    }
}

/// The `github`, `github_ver` and `upstream` keys of `/api/status`: the github block only when it differs from the page's copy (`ghave`).
pub fn status_blocks(app: &Arc<App>, req: &Req, v: &mut Map<String, Value>) {
    let (ver, blk) = app.upstream.gh.snapshot();
    if let (Some(b), Some(ver)) = (blk, ver) {
        if req.param("ghave").as_deref() != Some(ver.as_str()) {
            v.insert("github".into(), b);
        }
        v.insert("github_ver".into(), json!(ver));
    }
    v.insert("upstream".into(), upstream_block(&app.upstream.watch));
}

/// The status key `upstream`: the news block, or `{"error": cause}` when the state file cannot be read (null means never polled).
pub fn upstream_block(w: &super::watch::UpstreamWatch) -> Value {
    match w.block() {
        Ok(b) => b,
        Err(e) => {
            crate::core::fallback::used_once("upstream block", "the upstream news block", &e, "the error in place of the news block");
            json!({"error": e})
        }
    }
}

// ---------------------------------------------------------------- POST

const SHADOW_MSG: &str = "shadow mode: use the live dashboard";

fn shadow() -> Out {
    Out::json(409, &json!({"error": SHADOW_MSG}))
}

/// A JSON object body of at most `limit` bytes.
fn body(req: &Req, limit: usize) -> Result<Map<String, Value>, Out> {
    crate::web::routes::read_body(req, limit).map_err(|(c, t)| Out::text(c, t))
}

fn jsend(code: u16, v: &Value) -> Out {
    Out::json(code, v)
}

/// The POST routes of part E; None when `path` is not one of them.
pub fn post(app: &Arc<App>, req: &Req, path: &str) -> Option<Out> {
    static SEEN: OnceLock<Regex> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Regex::new(r"^/api/upstream/([0-9a-f]{12})/seen$").expect("static pattern"));
    let up = &app.upstream;
    let out = match path {
        "/api/pr-seen" => {
            if is_shadow() {
                return Some(shadow());
            }
            let p = match body(req, 4096) {
                Ok(p) => p,
                Err(o) => return Some(o),
            };
            let repo = p.get("repo").and_then(Value::as_str).filter(|r| name_re().is_match(r));
            let number = p.get("number").and_then(super::jv::int);
            let (Some(repo), Some(number)) = (repo, number) else {
                return Some(Out::text(400, "repo must look like owner/name and number must be a whole number"));
            };
            let (code, msg) = up.gh.mark_seen(repo, number, when::now());
            if code == 200 {
                jsend(200, &json!({"ok": true}))
            } else {
                Out::text(code, &msg)
            }
        }
        "/api/upstream/check" => {
            if is_shadow() {
                return Some(shadow());
            }
            let (code, ans) = up.watch.check_now(when::now(), &agents_of(app));
            jsend(code, &ans)
        }
        "/api/upstream/tell" => {
            if is_shadow() {
                return Some(shadow());
            }
            let p = match crate::web::routes::read_body(req, 4096) {
                Ok(p) => p,
                Err((c, t)) => return Some(jsend(c, &json!({"ok": false, "why": t}))),
            };
            // from GET /api/nudge-template: only the page can send, never the command line (job.py `post`, as /api/say)
            let tok = p.get("token").and_then(Value::as_str);
            let same_origin = req.header("Sec-Fetch-Site").is_some_and(|v| v.trim().eq_ignore_ascii_case("same-origin"));
            let tok_t = if same_origin { app.tokens.take(tok, when::now()) } else { None };
            let Some(tok_t) = tok_t else {
                return Some(jsend(403, &json!({"ok": false, "why": "Only the dashboard page can send this. Tap the button again."})));
            };
            let (code, ans) = up.watch.tell(&agents_of(app), when::now(), &up.last_tell);
            if (400..500).contains(&code) {
                if let Some(k) = tok {
                    app.tokens.put(k, tok_t); // refused: the token can be used again
                }
            }
            jsend(code, &ans)
        }
        _ => {
            let m = seen.captures(path)?;
            if is_shadow() {
                return Some(shadow());
            }
            match up.watch.mark_seen(&m[1]) {
                Ok(true) => jsend(200, &json!({"ok": true})),
                Ok(false) => Out::text(404, "no such news item"),
                Err(e) => Out::text(500, &format!("upstream seen: {e}")),
            }
        }
    };
    Some(out)
}

// ---------------------------------------------------------------- the pollers

/// The GitHub poller thread: a first poll at once, then every 3 minutes, and once more when a page opens and the data is over a minute
/// old (Python waits one second before the first poll; polling at once lets the first page load show GitHub's answer). Not in shadow mode.
pub fn start_threads(app: &Arc<App>) -> std::io::Result<()> {
    if is_shadow() || !testrun::allowed(Outside::GitHub) {
        return Ok(());
    }
    let app = Arc::clone(app);
    std::thread::Builder::new().name("github".into()).spawn(move || {
        let mut first = true;
        loop {
            let up = &app.upstream;
            let woke = if first { false } else { up.wait_gh((up.gh.attempt() + POLL_S - when::now()).max(1.0)) };
            let now = when::now();
            let since = now - up.gh.attempt();
            if first || since >= POLL_S || (woke && since >= FRESH_S) {
                first = false;
                if up.gh.poll(now) {
                    up.gh.refresh_views(now, 3);
                }
            }
        }
    })?;
    Ok(())
}

/// The upstream poll timer: every 15 minutes at :00, :15, :30, :45, also late after downtime (Persistent). Not in shadow mode, and
/// not without a ledger command (the watch list comes from it).
pub fn timers(app: &Arc<App>) -> Vec<Timer> {
    if is_shadow() || !testrun::allowed(Outside::GitHub) {
        return vec![];
    }
    if !app.upstream.ledger_set {
        // the watch list comes from the ledger command: without it no poll is scheduled, and that is said once instead of staying quiet
        // (Python falls back to its default ledger path; here no machine path is built in)
        fallback::used_once("upstream timer", "upstream timer", "no `bugs_ledger_cmd` is configured, so the watch list is unknown", "no 15-minute upstream poll (the Check now button still reports it)");
        return vec![];
    }
    let app = Arc::clone(app);
    vec![Timer {
        name: "upstream",
        schedule: Schedule::Every { minutes: 15 },
        persistent: true,
        action: Box::new(move || {
            let (watched, new, errors, woke) = app.upstream.watch.poll(when::now(), &agents_of(&app))?;
            Ok(format!("{watched} watched, {new} new, {} errors; {woke}", errors.len()))
        }),
    }]
}
