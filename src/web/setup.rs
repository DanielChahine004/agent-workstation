//! The Setup page's two routes: `GET /api/setup` (is each program the workstation can use installed, and which version) and
//! `POST /api/setup/install` (install Claude Code with Anthropic's official installer, as a job, so its log can be read).

use super::http::Out;
use super::App;
use crate::cli::args::{parse, RUN};
use crate::cli::ctx::{describe, Fail};
use crate::cli::register::register;
use crate::core::config::real_env;
use crate::core::record::JobRecord;
use crate::run::launch::launch;
use crate::run::proc;
use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Anthropic's official installer for macOS and Linux.
pub const CLAUDE_INSTALLER_URL: &str = "https://claude.ai/install.sh";
/// The `by` name of the install job; the page finds its latest install job by it.
const BY: &str = "Setup page";
/// How long one `--version` check may take.
const CHECK_S: u64 = 10;
/// The macOS app of Tailscale holds its command line program inside.
/// Where Tailscale lives outside PATH: the macOS app, and under WSL the Windows program (Tailscale runs on the Windows side there).
const TAILSCALE_APPS: &[&str] = &["/Applications/Tailscale.app/Contents/MacOS/Tailscale", "/mnt/c/Program Files/Tailscale/tailscale.exe"];
/// The most `POST /api/setup/install` takes: `{"item":"claude"}`.
pub const BODY_MAX: usize = 1024;

/// The command the install button runs: the installer, piped to bash, nothing from the request.
/// A test server (`JOBRS_TEST_UNITS` set) may name another installer address in `JOB_SETUP_INSTALLER_URL`; a real one never does.
pub fn installer_command() -> String {
    let url = if std::env::var_os(crate::cli::ctx::TEST_ENV).is_some() { real_env("JOB_SETUP_INSTALLER_URL") } else { None };
    // fallback: no test installer address means the official one, the only address outside tests
    format!("curl -fsSL {} | bash", url.as_deref().unwrap_or(CLAUDE_INSTALLER_URL))
}

/// Before [`installer_command`] is run: a test downloads only from the installer address it named, never the official one.
pub fn installer_may_run() -> Result<(), String> {
    if crate::core::testrun::under_test() && installer_command().contains(CLAUDE_INSTALLER_URL) {
        return Err("a test starts no real installer: name one with JOB_SETUP_INSTALLER_URL".into());
    }
    Ok(())
}

/// One program the page lists: the file to look for and the arguments that print its version.
struct Item {
    id: &'static str,
    program: &'static str,
    args: &'static [&'static str],
}

const ITEMS: [Item; 3] = [
    Item { id: "claude", program: "claude", args: &["--version"] },
    Item { id: "tailscale", program: "tailscale", args: &["version"] },
    Item { id: "python", program: "python3", args: &["--version"] },
];

/// Where to look: the folders of PATH, then the usual install places, then (Tailscale only) the macOS app.
pub struct Search {
    pub dirs: Vec<PathBuf>,
    pub tailscale_apps: Vec<PathBuf>,
}

impl Search {
    pub fn system(home: &Path) -> Search {
        let mut dirs: Vec<PathBuf> = real_env("PATH").map(|p| std::env::split_paths(&p).filter(|d| !d.as_os_str().is_empty()).collect()).unwrap_or_default(); // fallback: no PATH means only the usual places below are searched
        dirs.extend([home.join(".local/bin"), home.join(".claude/local"), "/usr/local/bin".into(), "/opt/homebrew/bin".into()]);
        Search { dirs, tailscale_apps: TAILSCALE_APPS.iter().map(PathBuf::from).collect() }
    }

    /// Where the `tailscale` program is (PATH, the usual places, the macOS app, the Windows one from WSL).
    pub fn tailscale(&self) -> Option<PathBuf> {
        self.find(&ITEMS[1])
    }

    /// Where the `claude` program is, as the Setup page's Claude Code card finds it.
    pub fn claude(&self) -> Option<PathBuf> {
        self.find(&ITEMS[0])
    }

    fn find(&self, item: &Item) -> Option<PathBuf> {
        let mut places: Vec<PathBuf> = self.dirs.iter().map(|d| d.join(item.program)).collect();
        if item.id == "tailscale" {
            places.extend(self.tailscale_apps.iter().cloned());
        }
        places.into_iter().find(|p| is_program(p))
    }
}

fn is_program(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    // fallback: a path that cannot be read is not a program found there
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The first dotted number of a `--version` answer ("2.1.5 (Claude Code)", "Python 3.12.3", "1.78.1\n  tailscale commit: ...").
fn version_in(text: &str) -> Option<String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)+").expect("fixed pattern"));
    re.find(text).map(|m| m.as_str().to_string())
}

/// `{id, found, version, path, error}` for one item. Not found is `found: false`. A program that is there but whose version
/// check fails (cannot start, times out, exits with an error, prints no number) is `found: true`, `version: null` and an
/// `error` with the reason, so the page shows why and never an error page.
fn check(s: &Search, item: &Item) -> Value {
    let Some(path) = s.find(item) else { return json!({"id": item.id, "found": false, "version": null, "path": null, "error": null}) };
    let shown = path.display().to_string();
    let allowed = if item.id == "claude" { crate::core::testrun::claude_program(&shown) } else { crate::core::testrun::program(&path) };
    if let Err(e) = allowed {
        return json!({"id": item.id, "found": true, "version": null, "path": shown, "error": e});
    }
    let mut cmd = std::process::Command::new(&path);
    cmd.args(item.args);
    let (version, error) = match proc::run(&mut cmd, Some(Duration::from_secs(CHECK_S))) {
        Err(e) => (None, Some(e.to_string())),
        // fallback: a program that printed nothing shows a fixed message in the reason
        Ok(o) if !o.succeeded() => (None, Some(format!("{shown} {} exited with {}: {}", item.args.join(" "), o.code.map_or("a signal".to_string(), |c| c.to_string()), o.stderr.trim().lines().next().unwrap_or("no message")))),
        Ok(o) => match version_in(&o.stdout).or_else(|| version_in(&o.stderr)) {
            Some(v) => (Some(v), None),
            None => (None, Some(format!("{shown} {} printed no version number", item.args.join(" ")))),
        },
    };
    json!({"id": item.id, "found": true, "version": version, "path": shown, "error": error})
}

pub fn detect(s: &Search) -> Vec<Value> {
    ITEMS.iter().map(|i| check(s, i)).collect()
}

/// The newest install job of this page: its state and, when it ended, the last line of its log.
fn install_job(app: &App) -> Result<Value, String> {
    let want = installer_command();
    let scan = app.records().map_err(|e| format!("cannot read the jobs: {e}"))?;
    let Some(j) = scan.jobs.iter().filter(|j| j.str("by") == Some(BY) && j.str("cmd") == Some(want.as_str())).max_by(|a, b| a.submitted().total_cmp(&b.submitted())) else {
        return Ok(Value::Null);
    };
    // fallback: a record with no log path gives an empty path that last_line rejects with an error
    let last = if j.is_live() { None } else { Some(last_line(j.str("log").unwrap_or(""))?) };
    Ok(json!({"job": j.id(), "state": j.state(), "live": j.is_live(), "last_line": last}))
}

/// The last non-empty line of a log file that is not the runner's own `### ... done (exit 0)` footer; a log that cannot be read is an error naming the file.
fn last_line(log: &str) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};
    if log.is_empty() {
        return Err("the install job has no log path".into());
    }
    let mut f = std::fs::File::open(log).map_err(|e| format!("cannot open {log}: {e}"))?;
    let size = f.seek(SeekFrom::End(0)).map_err(|e| format!("cannot read {log}: {e}"))?;
    f.seek(SeekFrom::Start(size.saturating_sub(8192))).map_err(|e| format!("cannot read {log}: {e}"))?;
    let mut b = Vec::new();
    f.read_to_end(&mut b).map_err(|e| format!("cannot read {log}: {e}"))?;
    // fallback: a log with no readable line gives an empty last line
    Ok(String::from_utf8_lossy(&b).lines().rev().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("### ")).unwrap_or("").to_string())
}

pub fn get(app: &App) -> Out {
    let install = match install_job(app) {
        Ok(v) => v,
        Err(e) => return Out::text(500, &format!("setup: {e}")),
    };
    let os = if cfg!(target_os = "macos") { "macos" } else { "linux" };
    let search = Search::system(&app.ctx.home);
    // fallback: the page asks only whether the button may show, the reason comes from the install request
    let mut body = json!({"os": os, "can_install": can_install().is_ok(), "items": detect(&search), "install": install, "phone": phone(&search, app.ctx.cfg.port), "account": account(&search)});
    // the machines listed for `job run --on` (a machine list that cannot be read is `machines_error`, shown in its row)
    if let (Some(b), Value::Object(m)) = (body.as_object_mut(), super::add_machine::machines_view(app)) {
        b.extend(m);
    }
    Out::json(200, &body).header("Cache-Control", "no-store")
}

/// The Claude account this computer is signed in to, from Claude Code's own `claude auth status` (JSON): `{signed_in, email, plan}`,
/// `{state: "no_claude"}`, or `{error}`. Only these three fields leave: no token, org id or other detail.
pub fn account(s: &Search) -> Value {
    let Some(c) = s.claude() else { return json!({"state": "no_claude"}) };
    let c = match crate::core::testrun::claude_program(&c.display().to_string()) {
        Ok(c) => c,
        Err(e) => return json!({"error": e}),
    };
    let o = match proc::run(std::process::Command::new(&c).args(["auth", "status"]), Some(Duration::from_secs(CHECK_S))) {
        Ok(o) => o,
        Err(e) => return json!({"error": format!("claude auth status: {e}")}),
    };
    let v: Value = match serde_json::from_str(o.stdout.trim()) {
        Ok(v) => v,
        // fallback: the last line it printed is quoted as the reason; one that printed nothing gets a fixed text
        Err(_) => return json!({"error": format!("claude auth status gave no account (this Claude Code may be too old): {}", o.stderr.trim().lines().last().or_else(|| o.stdout.trim().lines().last()).unwrap_or("no output"))}),
    };
    let plan = v.get("planTier").or_else(|| v.get("subscriptionType")).cloned().unwrap_or(Value::Null); // fallback: a missing plan is shown as no plan
    json!({"signed_in": v.get("loggedIn") == Some(&Value::Bool(true)), "email": v.get("email"), "plan": plan})
}

/// Where `tailscale serve` sends the phone: the HTTPS address `https://<this machine>.<tailnet>.ts.net/` (port 443, tailnet only).
/// `{state, url, qr_svg, detail}`: state is `no_tailscale` (not found), `off` (Tailscale not running or not signed in), `ready`
/// (443 serves this dashboard: url and qr_svg set), `free` (443 serves nothing: the button can add it) or `taken` (443 serves
/// something else: never replaced; detail names it).
pub fn phone(s: &Search, port: u16) -> Value {
    let Some(ts) = s.tailscale() else { return json!({"state": "no_tailscale"}) };
    let run = |args: &[&str]| -> Result<Value, String> {
        let ts = crate::core::testrun::program(&ts)?;
        let o = proc::run(std::process::Command::new(&ts).args(args), Some(Duration::from_secs(CHECK_S))).map_err(|e| e.to_string())?;
        if !o.succeeded() {
            // fallback: a tailscale that printed nothing gets a fixed reason
            return Err(o.stderr.trim().lines().last().or_else(|| o.stdout.trim().lines().last()).unwrap_or("tailscale gave no message").to_string());
        }
        // fallback: `serve status --json` prints nothing at all when nothing is served
        if o.stdout.trim().is_empty() { return Ok(json!({})); }
        serde_json::from_str(&o.stdout).map_err(|e| format!("tailscale {} is not JSON: {e}", args.join(" ")))
    };
    let st = match run(&["status", "--json"]) {
        Ok(v) => v,
        Err(e) => return json!({"state": "off", "detail": e}),
    };
    // fallback: a status without these keys is a Tailscale that is not up
    let host = st["Self"]["DNSName"].as_str().unwrap_or("").trim_end_matches('.').to_string();
    if st["BackendState"].as_str() != Some("Running") || host.is_empty() {
        // fallback: a status with no state is shown as not running
        return json!({"state": "off", "detail": st["BackendState"].as_str().unwrap_or("not running")});
    }
    let serve = match run(&["serve", "status", "--json"]) {
        Ok(v) => v,
        Err(e) => return json!({"state": "off", "detail": e}),
    };
    let url = format!("https://{host}/");
    match served_443(&serve, &host) {
        None => json!({"state": "free", "url": url}),
        Some(target) if proxies_to(&target, port) => json!({"state": "ready", "url": url, "qr_svg": qr_svg(&url)}),
        Some(target) => json!({"state": "taken", "url": url, "detail": format!("{url} already serves {target}")}),
    }
}

/// What `/` on port 443 of `host` serves, from `tailscale serve status --json` (`Web["<host>:443"].Handlers["/"]`): its Proxy
/// target, or its other handler as JSON. None when 443 serves nothing.
fn served_443(serve: &Value, host: &str) -> Option<String> {
    let h = &serve["Web"][format!("{host}:443")]["Handlers"]["/"];
    if h.is_null() { return None; }
    // fallback: a handler that is not a proxy (a folder, a text) is named by its JSON
    Some(h["Proxy"].as_str().map_or_else(|| h.to_string(), str::to_string))
}

fn proxies_to(target: &str, port: u16) -> bool {
    let t = target.trim_end_matches('/');
    [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}"), format!("127.0.0.1:{port}"), format!("localhost:{port}"), port.to_string()].iter().any(|x| t == x)
}

fn qr_svg(url: &str) -> Option<String> {
    use qrcode::render::svg;
    // fallback: an address too long for a QR code shows the address alone (the page writes it out too)
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    Some(code.render::<svg::Color>().min_dimensions(200, 200).dark_color(svg::Color("#000")).light_color(svg::Color("#fff")).build())
}

/// `POST /api/setup/phone` (no body): `tailscale serve --bg --https=443 http://127.0.0.1:<port>`, tailnet only (never Funnel).
/// Refused when 443 already serves something else, so an existing Tailscale setup is never replaced.
pub fn post_phone(app: &App) -> Out {
    let s = Search::system(&app.ctx.home);
    let port = app.ctx.cfg.port;
    let now = phone(&s, port);
    match now["state"].as_str() {
        Some("ready") => return Out::json(200, &now),
        Some("free") => {}
        // fallback: every state has a detail or none, and none shows the state alone
        _ => return Out::text(409, &format!("cannot add the phone address: {} {}", now["state"].as_str().unwrap_or("?"), now["detail"].as_str().unwrap_or(""))),
    }
    let Some(ts) = s.tailscale() else { return Out::text(409, "Tailscale is not installed") };
    let target = format!("http://127.0.0.1:{port}");
    let ts = match crate::core::testrun::program(&ts) {
        Ok(p) => p,
        Err(e) => return Out::text(409, &e),
    };
    match proc::run(std::process::Command::new(&ts).args(["serve", "--bg", "--https=443", &target]), Some(Duration::from_secs(30))) {
        Ok(o) if o.succeeded() => Out::json(200, &phone(&s, port)),
        // fallback: a tailscale that printed nothing gets a fixed reason
        Ok(o) => {
            let said: String = o.stderr.lines().chain(o.stdout.lines()).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ").chars().take(400).collect();
            // fallback: a tailscale that printed nothing gets a fixed reason
            Out::text(409, &format!("tailscale serve said: {}", if said.is_empty() { "no message" } else { &said }))
        }
        Err(e) => Out::text(500, &format!("cannot run tailscale serve: {e}")),
    }
}

/// The install button is refused on Windows itself (the workstation runs in WSL there, where this is Linux).
fn can_install() -> Result<(), &'static str> {
    if cfg!(windows) {
        return Err("Claude Code is installed inside WSL on Windows: open your WSL terminal and run the installer there");
    }
    Ok(())
}

/// `POST /api/setup/install` with `{"item":"claude"}`. The Host and CSRF checks have passed (routes.rs). Only that one item, and
/// the command is fixed: no argument of the request reaches the job.
pub fn post_install(app: &App, req: &super::http::Req) -> Out {
    let v: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(e) => return Out::text(400, &format!("bad JSON: {e}")),
    };
    if v.as_object().is_none_or(|o| o.len() != 1) || v["item"].as_str() != Some("claude") {
        return Out::text(400, "only {\"item\":\"claude\"} can be installed here");
    }
    if let Err(why) = can_install() {
        return Out::text(409, why);
    }
    match start_install(app) {
        Ok(id) => {
            app.wake();
            Out::json(200, &json!({"job": id}))
        }
        Err(f) => {
            let m = describe(&f);
            eprintln!("job serve: setup install: {m}");
            Out::text(409, &m)
        }
    }
}

/// The `job run` request that installs Claude Code.
fn install_argv(home: &Path) -> Vec<String> {
    [
        "--why", "Installing Claude Code from the Setup page",
        "--step", "none",
        "--by", BY,
        "--name", "install Claude Code",
        "--cwd", &home.display().to_string(),
        "--eta", "3m",
        "--mem", "1G",
        "--retry",
        "--",
        &installer_command(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn start_install(app: &App) -> Result<String, Fail> {
    installer_may_run().map_err(Fail::Msg)?;
    let ctx = &app.ctx;
    let argv = install_argv(&ctx.home);
    let threads = crate::run::platform::budget_here(ctx.cfg.reserve_threads, ctx.cfg.host_reserve)?;
    let p = parse(&RUN, &argv, threads).map_err(|_| Fail::Msg("setup: the fixed install command was not accepted by `job run`".into()))?;
    let (rec, _): (JobRecord, _) = register(ctx, &p)?;
    launch(&ctx.state, ctx.be()?, &rec)?;
    Ok(rec.id().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn stub(dir: &Path, name: &str, script: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        crate::core::exe::write_exe(&p, format!("#!/bin/sh\n{script}\n"), 0o755).unwrap();
    }

    fn search(dirs: &[&Path], app: &Path) -> Search {
        Search { dirs: dirs.iter().map(|d| d.to_path_buf()).collect(), tailscale_apps: vec![app.to_path_buf()] }
    }

    fn by_id(v: &[Value], id: &str) -> Value {
        v.iter().find(|x| x["id"] == id).unwrap().clone()
    }

    #[test]
    fn the_install_job_is_the_pages_own_and_a_second_request_parses_no_record() {
        let dir = crate::core::testutil::scratch("setup_install_job");
        let home = dir.display().to_string();
        let cfg = format!("state_dir = \"{home}/state\"\naway_file = \"{home}/away-mode.md\"\naway_log = \"{home}/away-log.md\"\nroster = \"{home}/roster.md\"\nproject_roots = [\"{home}/code\"]\n");
        let cfg = crate::core::config::Config::parse(Some(&cfg), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
        let app = App::new(crate::cli::ctx::Ctx::with_config(cfg, dir.to_path_buf()));
        app.ctx.state.ensure_dirs().unwrap();
        app.jobs.settle_at_once();
        let put = |id: &str, submitted: u32, by: &str| {
            let r = json!({"id": id, "state": "running", "submitted": submitted, "by": by, "cmd": installer_command()});
            std::fs::write(app.ctx.state.job_path(id), r.to_string()).unwrap();
        };
        put("0101-000000-aaaa", 1, BY);
        put("0101-000000-bbbb", 2, "someone else");
        assert_eq!(install_job(&app).unwrap()["job"], json!("0101-000000-aaaa"));
        assert_eq!(app.jobs.parses(), 2);
        assert_eq!(install_job(&app).unwrap()["job"], json!("0101-000000-aaaa"));
        assert_eq!(app.jobs.parses(), 2);
    }

    // Expected values: the records and the log written here.
    #[test]
    fn a_record_changed_between_two_requests_shows_in_the_second() {
        let dir = crate::core::testutil::scratch("setup_install_fresh");
        let home = dir.display().to_string();
        let cfg = format!("state_dir = \"{home}/state\"\naway_file = \"{home}/away-mode.md\"\naway_log = \"{home}/away-log.md\"\nroster = \"{home}/roster.md\"\nproject_roots = [\"{home}/code\"]\n");
        let cfg = crate::core::config::Config::parse(Some(&cfg), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
        let app = App::new(crate::cli::ctx::Ctx::with_config(cfg, dir.to_path_buf()));
        app.ctx.state.ensure_dirs().unwrap();
        let log = dir.join("install.log");
        std::fs::write(&log, "installed\n").unwrap();
        let put = |state: &str| {
            let r = json!({"id": "0101-000000-aaaa", "state": state, "submitted": 1, "by": BY, "cmd": installer_command(), "log": log.display().to_string()});
            std::fs::write(app.ctx.state.job_path("0101-000000-aaaa"), r.to_string()).unwrap();
        };
        put("running");
        assert_eq!(install_job(&app).unwrap()["state"], json!("running"));
        put("done");
        let second = install_job(&app).unwrap();
        assert_eq!((second["state"].clone(), second["last_line"].clone()), (json!("done"), json!("installed")));
    }

    #[test]
    fn versions_are_read_from_each_programs_own_wording() {
        let d = crate::core::testutil::scratch("setup_versions");
        let bin = d.join("bin");
        stub(&bin, "claude", "echo '2.1.5 (Claude Code)'");
        stub(&bin, "tailscale", "echo 1.78.1; echo '  tailscale commit: abc'");
        stub(&bin, "python3", "echo 'Python 3.12.3'");
        let r = detect(&search(&[&bin], &d.join("none")));
        assert_eq!(r.len(), 3);
        assert_eq!((by_id(&r, "claude")["found"].clone(), by_id(&r, "claude")["version"].clone()), (json!(true), json!("2.1.5")));
        assert_eq!(by_id(&r, "tailscale")["version"], json!("1.78.1"));
        assert_eq!(by_id(&r, "python")["version"], json!("3.12.3"));
        assert_eq!(by_id(&r, "claude")["path"], json!(bin.join("claude").display().to_string()));
    }

    #[test]
    fn a_missing_program_is_not_found_and_not_an_error() {
        let d = crate::core::testutil::scratch("setup_missing");
        let empty = d.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        for r in detect(&search(&[&empty, &d.join("no_such_folder")], &d.join("none"))) {
            assert_eq!((r["found"].clone(), r["version"].clone(), r["error"].clone()), (json!(false), Value::Null, Value::Null), "{r}");
        }
    }

    #[test]
    fn the_usual_install_places_are_searched_after_path_and_path_wins() {
        let d = crate::core::testutil::scratch("setup_places");
        let (first, second) = (d.join("first"), d.join("second"));
        stub(&first, "claude", "echo 1.0.0");
        stub(&second, "claude", "echo 2.0.0");
        let r = detect(&search(&[&first, &second], &d.join("none")));
        assert_eq!(by_id(&r, "claude")["version"], json!("1.0.0"));
        let r = detect(&search(&[&second], &d.join("none")));
        assert_eq!(by_id(&r, "claude")["version"], json!("2.0.0"));
        // the real search list ends with the places named in the spec
        let s = Search::system(Path::new("/h"));
        let tail: Vec<String> = s.dirs.iter().rev().take(4).rev().map(|p| p.display().to_string()).collect();
        assert_eq!(tail, ["/h/.local/bin", "/h/.claude/local", "/usr/local/bin", "/opt/homebrew/bin"]);
    }

    #[test]
    fn the_macos_tailscale_app_is_found() {
        let d = crate::core::testutil::scratch("setup_mac_app");
        let app = d.join("Tailscale.app/Contents/MacOS");
        stub(&app, "Tailscale", "echo 1.80.0");
        let r = detect(&search(&[], &app.join("Tailscale")));
        assert_eq!((by_id(&r, "tailscale")["found"].clone(), by_id(&r, "tailscale")["version"].clone()), (json!(true), json!("1.80.0")));
        assert_eq!(by_id(&r, "claude")["found"], json!(false));
    }

    #[test]
    fn a_program_that_fails_is_found_with_its_reason() {
        let d = crate::core::testutil::scratch("setup_fails");
        let bin = d.join("bin");
        stub(&bin, "claude", "echo 'broken install' >&2; exit 3");
        stub(&bin, "python3", "echo 'no number here'");
        stub(&bin, "tailscale", "echo 1.2.3");
        let r = detect(&search(&[&bin], &d.join("none")));
        let c = by_id(&r, "claude");
        assert_eq!((c["found"].clone(), c["version"].clone()), (json!(true), Value::Null));
        assert!(c["error"].as_str().unwrap().contains("exited with 3: broken install"), "{c}");
        assert!(by_id(&r, "python")["error"].as_str().unwrap().contains("printed no version number"));
        assert_eq!(by_id(&r, "tailscale")["error"], Value::Null);
    }

    #[test]
    fn a_file_that_is_not_executable_is_not_a_program() {
        let d = crate::core::testutil::scratch("setup_not_exec");
        let bin = d.join("bin");
        stub(&bin, "claude", "echo 1.0.0");
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(by_id(&detect(&search(&[&bin], &d.join("none"))), "claude")["found"], json!(false));
    }

    #[test]
    fn the_last_line_of_a_log_skips_blank_lines() {
        let d = crate::core::testutil::scratch("setup_lastline");
        let f = d.join("log");
        std::fs::write(&f, "one\ncurl: (6) Could not resolve host\n\n  \n### 2026-12-18 13:32:52 failed (exit 6) after 0s\n").unwrap();
        assert_eq!(last_line(&f.display().to_string()).unwrap(), "curl: (6) Could not resolve host");
        assert!(last_line(&d.join("nope").display().to_string()).unwrap_err().contains("cannot open"));
    }

    #[test]
    fn the_install_request_names_a_step_and_an_eta() {
        // `job run` refuses a request without them, and nothing else runs this request in a test (it would install)
        let p = parse(&RUN, &install_argv(Path::new("/h")), 1).ok().expect("accepted by the parser");
        assert_eq!((p.val("step"), p.val("eta")), (Some("none"), Some("3m")));
    }

    #[test]
    fn the_installer_command_is_the_official_one() {
        assert_eq!(installer_command(), "curl -fsSL https://claude.ai/install.sh | bash");
    }

    fn ts_stub(dir: &Path, status: &str, serve: &str) -> Search {
        let bin = dir.join("bin");
        let script = format!("case \"$1 $2\" in\n  'status --json') cat <<'E'\n{status}\nE\n;;\n  'serve status') cat <<'E'\n{serve}\nE\n;;\n  *) echo \"$@\" > {log}; exit 0;;\nesac", log = dir.join("served").display());
        stub(&bin, "tailscale", &script);
        Search { dirs: vec![bin], tailscale_apps: vec![] }
    }

    #[test]
    fn the_phone_card_says_where_the_phone_goes_and_never_takes_a_port_443_that_serves_something_else() {
        // 20 Dec 2026: a fresh install had no step that put the dashboard on the phone
        let d = crate::core::testutil::scratch("setup-phone");
        let up = r#"{"BackendState":"Running","Self":{"DNSName":"box.tail1.ts.net."}}"#;
        assert_eq!(phone(&Search { dirs: vec![d.join("none")], tailscale_apps: vec![] }, 8765)["state"], "no_tailscale");
        assert_eq!(phone(&ts_stub(&d.join("a"), r#"{"BackendState":"Stopped","Self":{"DNSName":""}}"#, ""), 8765)["state"], "off");
        let free = phone(&ts_stub(&d.join("b"), up, ""), 8765);
        assert_eq!((free["state"].as_str(), free["url"].as_str()), (Some("free"), Some("https://box.tail1.ts.net/")));
        let mine = r#"{"Web":{"box.tail1.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8765"}}}}}"#;
        let ready = phone(&ts_stub(&d.join("c"), up, mine), 8765);
        assert_eq!(ready["state"], "ready");
        assert!(ready["qr_svg"].as_str().is_some_and(|q| q.contains("<svg")), "{ready}");
        let other = phone(&ts_stub(&d.join("e"), up, mine), 8767);
        assert_eq!(other["state"], "taken", "443 serves another port: never replaced");
        assert!(other["detail"].as_str().unwrap().contains("127.0.0.1:8765"));
    }

}
