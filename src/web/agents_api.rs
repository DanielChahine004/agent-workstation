//! The routes of the agents part: the hook endpoint (`POST /api/agent-event`), screenshots (`GET /api/shot/<id>/<hash>`), opening a
//! session link on this PC (`POST /api/open-session/<id>`), and the Go card (`GET /api/session-go`, `POST /api/session/{go,new,dismiss}`)
//! (job.py `H.agent_event`, `open_session_api`, `launch_chrome`, `sg_route`).

use super::http::{host_name, Out, Req};
use crate::agents::project::Places;
use crate::cli::ctx::Ctx;
use crate::core::when;
use crate::gocard::{launch as go_launch, GoPaths, SgError, Store, WinSide};
use regex::Regex;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// The most `POST /api/agent-event` takes.
pub const EVENT_BODY_MAX: usize = 65536;
/// The most `POST /api/session/*` takes.
pub const SESSION_BODY_MAX: usize = 4096;

fn local_host(req: &Req) -> bool {
    matches!(host_name(req.header("Host").unwrap_or("")).as_str(), "localhost" | "127.0.0.1" | "::1") // fallback: a request with no Host header has an empty one, which is not this PC
}

/// Will the server read this request's body? `POST /api/agent-event` from a local process that sent the hook header and no Origin, with
/// a body of the size the route takes. (Called by `routes::wants_body`.)
pub fn wants_event_body(req: &Req) -> bool {
    req.method == "POST" && event_headers_ok(req) && req.content_length.is_some_and(|n| n <= EVENT_BODY_MAX)
}

fn event_headers_ok(req: &Req) -> bool {
    local_host(req) && req.header("X-Requested-By") == Some("claude-hook") && req.header("Origin").is_none_or(str::is_empty)
}

/// Claude Code hook (Notification, PreCompact): `POST /api/agent-event`, this PC only (not the tailnet name).
pub fn agent_event(app: &Arc<super::App>, req: &Req) -> Out {
    if !local_host(req) {
        return Out::text(403, "forbidden host");
    }
    if !event_headers_ok(req) {
        return Out::text(403, "forbidden");
    }
    let Some(n) = req.content_length else { return Out::text(411, "length required") };
    if n > EVENT_BODY_MAX {
        return Out::text(413, "too large");
    }
    match serde_json::from_slice::<Value>(&req.body) {
        Ok(p @ Value::Object(_)) => {
            let known = app.agents.hook(&p);
            app.wake();
            Out::json(200, &json!({"ok": true, "known_session": known}))
        }
        _ => Out::text(400, "bad json"),
    }
}

/// `GET /api/shot/<session id>/<image id>`: one kept screenshot, or 404.
pub fn shot(app: &Arc<super::App>, path: &str) -> Out {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(r"^/api/shot/([0-9a-f-]{8,64})/([0-9a-f]{16})$").expect("fixed pattern"));
    match r.captures(path).and_then(|c| app.agents.shot(&c[1], &c[2])) {
        Some((mt, bytes)) => Out::new(200, bytes, &mt).header("Cache-Control", "private, max-age=604800, immutable"),
        None => Out::text(404, "not found"),
    }
}

/// Python's `urllib.parse.unquote` (no `+` handling): `%XX` runs decoded as UTF-8, bad bytes as U+FFFD.
fn unq(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && b.get(i + 1).is_some_and(u8::is_ascii_hexdigit) && b.get(i + 2).is_some_and(u8::is_ascii_hexdigit) {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).expect("two hex digits"));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `(http code, answer)` for `POST /api/open-session/<agent id>`: opens that agent's own link, never one the caller sent.
pub fn open_session_api(agents: &[Value], agent_id: &str, open: &dyn Fn(&str) -> bool) -> (u16, Value) {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(r"^https://claude\.ai/code/[A-Za-z0-9_-]+$").expect("fixed pattern"));
    let url = agents.iter().find(|a| a.get("id").and_then(Value::as_str) == Some(agent_id)).and_then(|a| a.get("open_url")).and_then(Value::as_str).unwrap_or(""); // fallback: Python does the same: no such agent, or no link, reads as no link
    if url.is_empty() {
        return (404, json!({"ok": false, "why": "no link for this session"}));
    }
    if !r.is_match(url) {
        return (400, json!({"ok": false, "why": "not a Claude session link"}));
    }
    if !open(url) {
        return (502, json!({"ok": false, "why": "Chrome did not start"}));
    }
    (200, json!({"ok": true}))
}

/// `POST /api/open-session/<id>`: this PC only: the phone's Host is the Tailscale name, and the link would open on the PC.
pub fn open_session(app: &Arc<super::App>, req: &Req, id: &str) -> Out {
    // the preview opens nothing on the PC, whoever calls (the routes already refuse every POST in shadow mode)
    if crate::core::state::is_shadow() {
        return Out::json(409, &json!({"ok": false, "why": "shadow mode (read only): no link is opened"}));
    }
    if !local_host(req) {
        return Out::text(403, "this PC only");
    }
    let agents: Vec<Value> = match app.latest() {
        Some(Ok(s)) => s.v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default(), // fallback: Python does the same: no sample yet has no agents
        _ => vec![], // fallback: a failed or missing sample has no agents to list
    };
    let (code, ans) = open_session_api(&agents, &unq(id), &*app.opener);
    Out::json(code, &ans)
}

/// Opens a URL in Windows Chrome from WSL: cmd.exe's `start` finds chrome through Windows' App Paths. An argument list, no shell.
pub fn browser_opener(places: &Places) -> Box<dyn Fn(&str) -> bool + Send + Sync> {
    let cmd: Option<PathBuf> = places.claude_homes.iter().find(|(h, _)| h == "windows").and_then(|(_, p)| WinSide::from_claude_home(p).ok()).map(|w| w.cmd); // fallback: a Windows side that cannot be built leaves no command, and every open says so
    Box::new(move |url| {
        let Some(cmd) = &cmd else {
            eprintln!("job serve: open-session: no Windows side is configured, so there is no browser to open {url} in");
            return false;
        };
        let cwd = cmd.parent().and_then(|d| d.parent()).and_then(|d| d.parent()).map(PathBuf::from).unwrap_or_else(|| "/".into()); // fallback: a command with no drive folder starts from the root
        start_browser(cmd, &cwd.join("Windows"), url, OPEN_LIMIT)
    })
}

/// How long `cmd.exe` may take to hand the link to Chrome (Python `launch_chrome`: `timeout=15`).
const OPEN_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// Runs `cmd /c start "" chrome URL` in `cwd`; false (logged) when it cannot start, exits with an error or is still running at `limit`
/// (it is killed, so a hung `cmd.exe` cannot hold the request thread).
fn start_browser(cmd: &std::path::Path, cwd: &std::path::Path, url: &str, limit: std::time::Duration) -> bool {
    run_opener(cmd, &["/c", "start", "", "chrome", url], cwd, limit)
}

fn run_opener(cmd: &std::path::Path, args: &[&str], cwd: &std::path::Path, limit: std::time::Duration) -> bool {
    use std::process::Stdio;
    // no pipes: a grandchild that keeps a pipe open cannot hold this thread after the kill
    let found = match crate::core::testrun::program(cmd) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("job serve: open-session: {e}");
            return false;
        }
    };
    let mut child = match std::process::Command::new(found).args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("job serve: open-session: cannot start {}: {e}", cmd.display());
            return false;
        }
    };
    let t0 = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if t0.elapsed() < limit => std::thread::sleep(std::time::Duration::from_millis(10)),
            Ok(None) => {
                eprintln!("job serve: open-session: {} still running after {} s: killed", cmd.display(), limit.as_secs_f64());
                if let Err(e) = child.kill().and_then(|()| child.wait().map(|_| ())) {
                    eprintln!("job serve: open-session: cannot stop {}: {e}", cmd.display());
                }
                return false;
            }
            Err(e) => {
                eprintln!("job serve: open-session: cannot wait for {}: {e}", cmd.display());
                return false;
            }
        }
    }
}

/// The Go card's folders from the config: the Claude binary folder and transcripts of the WSL side, the Windows side if one is
/// configured, and the first project root for a blank session.
pub fn go_paths(ctx: &Ctx, places: &Places) -> GoPaths {
    let wsl_home = places.claude_homes.iter().find(|(h, _)| h == "wsl").map(|(_, p)| p.clone()).unwrap_or_else(|| ctx.home.join(".claude")); // fallback: with no WSL Claude folder configured the default one is looked at
    let win = places.claude_homes.iter().find(|(h, _)| h == "windows").and_then(|(_, p)| match WinSide::from_claude_home(p) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("job serve: the Go card has no Windows side: {e}");
            None
        }
    });
    GoPaths {
        state: ctx.state.clone(),
        cli_dir: std::env::var_os("JOB_GO_CLI_DIR").filter(|v| !v.is_empty()).map_or_else(|| wsl_home.join("remote/ccd-cli"), PathBuf::from), // fallback: no JOB_GO_CLI_DIR means the Claude folder's ccd-cli
        wsl_projects: wsl_home.join("projects"),
        win,
        new_dir: places.code.to_string_lossy().into_owned(),
    }
}

fn sg_fail(e: SgError) -> Out {
    Out::text(e.code, &e.msg)
}

/// `GET /api/session-go`: the Go card's records (prompt text included), expired ones dropped, the Claude version a WSL start would run, and the
/// folder a blank session starts in.
pub fn session_go_get(app: &Arc<super::App>) -> Out {
    let store = Store { paths: &app.go_paths };
    match store.records(when::now()) {
        Ok(records) => Out::json(200, &json!({"records": records, "wsl_cli": go_launch::wsl_cli(&app.go_paths.cli_dir), "new_dir": app.go_paths.new_dir})),
        Err(e) => sg_fail(e),
    }
}

/// Starts the sessions `job session propose` marked to start by themselves; nothing with the config key `session_needs_go`.
pub fn auto_sessions(app: &Arc<super::App>) -> Result<(), SgError> {
    if app.ctx.cfg.session_needs_go {
        return Ok(());
    }
    let store = Store { paths: &app.go_paths };
    if store.start_auto(app.ctx.cfg.session_auto_per_hour, &app.go_hooks, &when::now)? {
        app.wake();
    }
    Ok(())
}

/// How often the server looks for a session to start.
const AUTO_SESSION_S: u64 = 2;

/// The thread of `job serve` that runs [`auto_sessions`].
pub fn auto_sessions_loop(app: Arc<super::App>) {
    let mut said = String::new();
    loop {
        match auto_sessions(&app) {
            Ok(()) => said.clear(),
            // said once, not every round
            Err(e) if e.msg != said => {
                eprintln!("job serve: starting a proposed session: {e}");
                said = e.msg;
            }
            Err(_) => {} // fallback: the same error as the last one logged is not logged again
        }
        std::thread::sleep(std::time::Duration::from_secs(AUTO_SESSION_S));
    }
}

/// `POST /api/session/{go,new,dismiss}` (the Host and CSRF checks are the caller's).
pub fn session_post(app: &Arc<super::App>, req: &Req, path: &str) -> Out {
    let Some(n) = req.content_length else { return Out::text(411, "length required") };
    if n > SESSION_BODY_MAX {
        return Out::text(413, "too large");
    }
    let body = match serde_json::from_slice::<Value>(&req.body) {
        Ok(Value::Object(m)) => m,
        _ => return Out::text(400, "bad json"),
    };
    let store = Store { paths: &app.go_paths };
    let (code, text) = crate::gocard::route(path, &body, req.header("Sec-Fetch-Site"), req.header("X-Page-Token"), &app.tokens, &store, &app.go_hooks, &when::now);
    if code == 200 {
        app.wake();
        Out::new(200, text, "application/json")
    } else {
        Out::text(code, &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding_as_python_unquote() {
        assert_eq!(unq("a%20b%2Fc"), "a b/c");
        assert_eq!(unq("a+b"), "a+b");
        assert_eq!(unq("100%"), "100%");
        assert_eq!(unq("%zz%4"), "%zz%4");
        assert_eq!(unq("%e2%82%ac"), "€");
    }

    #[test]
    fn a_hung_cmd_exe_is_killed_at_the_limit_and_reported_as_a_failure() {
        let d = crate::core::testutil::scratch("open_browser");
        let sh = std::path::Path::new("/bin/sh");
        let limit = std::time::Duration::from_millis(300);
        let t0 = std::time::Instant::now();
        assert!(!run_opener(sh, &["-c", "sleep 20"], &d, limit), "a hung command is a failure");
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "it was killed at the limit, not waited for");
        let long = std::time::Duration::from_secs(30); // a loaded machine may start a shell slowly
        assert!(run_opener(sh, &["-c", "exit 0"], &d, long));
        assert!(!run_opener(sh, &["-c", "exit 3"], &d, long));
        assert!(!start_browser(&d.join("missing"), &d, "https://claude.ai/code/session_x", limit));
    }

    #[test]
    fn open_session_answers_as_python() {
        let agents = vec![json!({"id": "s1", "open_url": "https://claude.ai/code/session_abc"}), json!({"id": "s2", "open_url": null}), json!({"id": "s3", "open_url": "https://evil.example/x"})];
        let opened = std::sync::Mutex::new(vec![]);
        let open = |u: &str| {
            opened.lock().unwrap().push(u.to_string());
            true
        };
        assert_eq!(open_session_api(&agents, "s1", &open), (200, json!({"ok": true})));
        assert_eq!(open_session_api(&agents, "s2", &open), (404, json!({"ok": false, "why": "no link for this session"})));
        assert_eq!(open_session_api(&agents, "nope", &open), (404, json!({"ok": false, "why": "no link for this session"})));
        assert_eq!(open_session_api(&agents, "s3", &open), (400, json!({"ok": false, "why": "not a Claude session link"})));
        assert_eq!(*opened.lock().unwrap(), ["https://claude.ai/code/session_abc"], "only an agent's own link is opened");
        assert_eq!(open_session_api(&agents, "s1", &|_| false), (502, json!({"ok": false, "why": "Chrome did not start"})));
    }
}
