//! End to end: the Apps tab and the add-on mechanism (plan/specs/apps_core.md items 1 to 4). `job serve` on an ephemeral port with
//! a scratch state folder, the `posix` back-end (the add-on's command is a child process, no systemd unit) and the sample add-on
//! of `tests/data/apps/sample/`: a page, a command that runs while the app is open, a proxied port, an inject script and a service
//! worker. Every test copies the sample into its own folder and gives it its own free port.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))] // helpers only the Linux-gated tests use
mod common;

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

struct Fx {
    server: Child,
    port: u16,
    dir: common::Tmp,
    env: Vec<(String, String)>,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn copy_sample(to: &Path, port: u16, run: &str) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/apps/sample");
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
    let mut t = std::fs::read_to_string(to.join("app.toml")).unwrap().replace("run = \"while-open\"", &format!("run = \"{run}\""));
    if std::env::var_os("APPS_RED_OLD").is_some() {
        // only to run these tests against the tree before the fixes (that one has `port`, not `api`)
        t = t.replace("api = true", &format!("port = {port}"));
    }
    std::fs::write(to.join("app.toml"), t).unwrap();
}

impl Fx {
    /// `setup(apps_dir, code_dir)` makes the folders before the server starts.
    fn new(name: &str, setup: impl FnOnce(&Path, &Path)) -> Fx {
        Fx::with_backend(name, "posix", setup)
    }

    fn with_backend(name: &str, backend: &str, setup: impl FnOnce(&Path, &Path)) -> Fx {
        let dir = common::tmp(format!("apps/{name}"));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        setup(&dir.join("apps"), &dir.join("Code"));
        std::fs::create_dir_all(dir.join("apps")).unwrap();
        let env: Vec<(String, String)> = [
            ("JOBS_STATE", dir.join("state")),
            ("JOB_CONFIG", dir.join("config.toml")),
            ("JOB_APPS_DIR", dir.join("apps")),
            ("JOB_PROJECT_ROOTS", dir.join("Code")),
            ("JOB_BACKUPS", dir.join("backups")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.display().to_string()))
        .chain([("JOB_BACKEND".to_string(), backend.to_string()), ("JOBRS_TEST_UNITS".to_string(), "1".to_string())])
        .collect();
        let mut server = common::job(&dir).args(["serve", "--port", "0"]).envs(env.clone()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, dir, env }
    }

    fn job(&self, args: &[&str]) -> (bool, String, String) {
        let o = common::job(&self.dir).args(args).envs(self.env.clone()).output().expect("run job");
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    }

    /// `(status, headers, body)` of one request with `Connection: close`.
    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, Vec<(String, String)>, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut r = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("Host")) {
            r += &format!("Host: 127.0.0.1:{}\r\n", self.port);
        }
        for (k, v) in headers {
            r += &format!("{k}: {v}\r\n");
        }
        s.write_all(format!("{r}\r\n{body}").as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        let mut lines = head.split("\r\n");
        let code = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let hs = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        (code, hs, body.to_string())
    }

    fn get(&self, path: &str) -> (u16, Vec<(String, String)>, String) {
        self.req("GET", path, &[], "")
    }

    fn json(&self, path: &str) -> Value {
        let (c, _, b) = self.get(path);
        assert_eq!(c, 200, "{path}: {b}");
        serde_json::from_str(&b).unwrap()
    }

    fn tile(&self, slug: &str) -> Value {
        self.json("/api/apps").as_array().unwrap().iter().find(|t| t["slug"] == slug).unwrap_or_else(|| panic!("no tile {slug}")).clone()
    }

    fn wait<T>(&self, what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
        let t0 = Instant::now();
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(t0.elapsed() < Duration::from_secs(secs), "timed out: {what}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn header<'a>(hs: &'a [(String, String)], k: &str) -> Option<&'a str> {
    hs.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
}

fn alive(pid: i32) -> bool {
    common::pid_alive(pid)
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        // the commands the server started live in their own session and outlast it: end each one that runs in this test's folder
        common::kill_processes_in(&self.dir);
    }
}

fn pid_of(app_dir: &Path) -> Option<i32> {
    std::fs::read_to_string(app_dir.join("started.txt")).ok()?.trim().parse().ok()
}

// ---------------------------------------------------------------- the Apps list and the page

#[test]
fn a_folder_app_is_a_tile_under_workstation_and_a_project_app_under_its_project() {
    let fx = Fx::new("tiles", |apps, code| {
        copy_sample(&apps.join("sample"), free_port(), "while-open");
        std::fs::create_dir_all(code.join("proj/apps/notes")).unwrap();
        std::fs::write(code.join("proj/apps/notes/index.html"), "<p>notes</p>").unwrap();
        std::fs::write(code.join("proj/apps/notes/app.toml"), "page = \"index.html\"\nnote = \"a note\"\n").unwrap();
        // a git worktree of a project (its .git is a file) is a build copy: its apps show no tile
        std::fs::create_dir_all(code.join("proj-wt/apps/wtonly")).unwrap();
        std::fs::write(code.join("proj-wt/.git"), "gitdir: elsewhere\n").unwrap();
        std::fs::write(code.join("proj-wt/apps/wtonly/index.html"), "<p>x</p>").unwrap();
        std::fs::write(code.join("proj-wt/apps/wtonly/app.toml"), "page = \"index.html\"\n").unwrap();
        // the workstation's own source (its apps/ holds .install-source) is where `job app install` copies from: no tile, even when edited
        std::fs::create_dir_all(code.join("src-repo/apps/srconly")).unwrap();
        std::fs::write(code.join("src-repo/apps/.install-source"), "").unwrap();
        std::fs::write(code.join("src-repo/apps/srconly/index.html"), "<p>x</p>").unwrap();
        std::fs::write(code.join("src-repo/apps/srconly/app.toml"), "page = \"index.html\"\n").unwrap();
    });
    assert!(fx.json("/api/apps").as_array().unwrap().iter().all(|t| t["slug"] != "wtonly"), "a worktree's app has no tile");
    assert!(fx.json("/api/apps").as_array().unwrap().iter().all(|t| t["slug"] != "srconly"), "the install source's app has no tile");
    let s = fx.tile("sample");
    assert_eq!((s["name"].as_str(), s["group"].as_str(), s["url"].as_str(), s["embed"].as_bool(), s["folder"].as_bool()), (Some("Sample add-on"), Some("Samples"), Some("/apps/sample/"), Some(true), Some(true)));
    assert_eq!(s["addon"]["parts"], serde_json::json!(["page", "command", "api", "inject", "service_worker"]));
    let n = fx.tile("notes");
    assert_eq!((n["group"].as_str(), n["project"].as_str(), n["name"].as_str(), n["icon"].as_str()), (Some("proj"), Some("proj"), Some("notes"), Some("app")));
}

#[test]
fn a_broken_or_missing_app_toml_shows_its_tile_with_the_error_and_hides_nothing() {
    let fx = Fx::new("broken", |apps, _| {
        copy_sample(&apps.join("good"), free_port(), "while-open");
        std::fs::create_dir_all(apps.join("nofile")).unwrap();
        std::fs::create_dir_all(apps.join("typo")).unwrap();
        std::fs::write(apps.join("typo/app.toml"), "pgae = \"x.html\"\n").unwrap();
        std::fs::create_dir_all(apps.join("outside")).unwrap();
        std::fs::write(apps.join("outside/app.toml"), "page = \"../good/index.html\"\n").unwrap();
        std::fs::create_dir_all(apps.join("Bad Name")).unwrap();
    });
    assert!(fx.tile("good")["error"].is_null());
    assert!(fx.tile("nofile")["error"].as_str().unwrap().contains("app.toml is missing"));
    assert!(fx.tile("typo")["error"].as_str().unwrap().contains("unknown key `pgae`"));
    assert!(fx.tile("outside")["error"].as_str().unwrap().contains("no `..`"));
    assert!(fx.tile("Bad Name")["error"].as_str().unwrap().contains("not an app name"));
    // a broken app serves nothing, and says why
    let (c, _, b) = fx.get("/apps/typo/");
    assert_eq!(c, 500);
    assert!(b.contains("unknown key `pgae`"), "{b}");
    assert_eq!(fx.get("/apps/nope/").0, 404);
}

#[test]
fn the_page_is_served_sandboxed_and_files_stay_in_the_folder() {
    let fx = Fx::new("page", |apps, _| copy_sample(&apps.join("sample"), free_port(), "while-open"));
    let (c, h, b) = fx.get("/apps/sample/");
    assert_eq!(c, 200);
    assert!(b.contains("Sample add-on page"));
    let csp = header(&h, "Content-Security-Policy").unwrap();
    assert!(csp.starts_with("sandbox allow-scripts") && !csp.contains("allow-same-origin"), "{csp}");
    assert!(csp.contains("frame-ancestors 'self'"), "{csp}");
    assert_eq!(header(&h, "Referrer-Policy"), Some("no-referrer"));
    assert_eq!(fx.get("/apps/sample").0, 301);
    assert_eq!(fx.get("/apps/sample/inject.js").0, 200);
    assert_eq!(header(&fx.get("/apps/sample/inject.js").1, "Content-Type"), Some("text/javascript; charset=utf-8"));
    for bad in ["/apps/sample/app.toml", "/apps/sample/../../etc/passwd", "/apps/sample/%2e%2e/sample/server.py", "/apps/sample/.hidden", "/apps/sample/sub/..%2Fapp.toml", "/apps/sample/missing.html"] {
        let c = fx.get(bad).0;
        assert!(c == 404 || c == 400, "{bad}: {c}");
    }
    // a link out of the folder
    std::os::unix::fs::symlink("/etc/hostname", fx.dir.join("apps/sample/leak.txt")).unwrap();
    assert_eq!(fx.get("/apps/sample/leak.txt").0, 404);
    // a foreign Host is refused like every route
    assert_eq!(fx.req("GET", "/apps/sample/", &[("Host", "evil.example")], "").0, 403);
}

#[test]
fn the_service_worker_is_served_at_sw_js() {
    let fx = Fx::new("sw", |apps, _| copy_sample(&apps.join("sample"), free_port(), "while-open"));
    let (c, h, b) = fx.get("/apps/sample/sw.js");
    assert_eq!(c, 200);
    assert!(b.contains("the sample's service worker"));
    assert_eq!(header(&h, "Content-Type"), Some("text/javascript; charset=utf-8"));
}

#[test]
fn a_new_folder_shows_without_a_restart_and_a_removed_one_vanishes() {
    let fx = Fx::new("live", |_, _| {});
    assert!(fx.json("/api/apps").as_array().unwrap().is_empty());
    let (ok, out, err) = fx.job(&["app", "new", "fresh", "--note", "made by the test"]);
    assert!(ok, "{err}");
    assert!(out.contains("made "), "{out}");
    fx.wait("the new app appears", 10, || fx.json("/api/apps").as_array().unwrap().iter().any(|t| t["slug"] == "fresh").then_some(()));
    assert_eq!(fx.get("/apps/fresh/").0, 200);
    std::fs::remove_dir_all(fx.dir.join("apps/fresh")).unwrap();
    fx.wait("the removed app vanishes", 10, || (!fx.json("/api/apps").as_array().unwrap().iter().any(|t| t["slug"] == "fresh")).then_some(()));
}

// ---------------------------------------------------------------- the command, the port proxy

#[test]
fn a_while_open_command_starts_on_a_view_and_its_api_answers_through_the_proxy() {
    let fx = Fx::new("proxy", |apps, _| copy_sample(&apps.join("sample"), free_port(), "while-open"));
    let app_dir = fx.dir.join("apps/sample");
    std::thread::sleep(Duration::from_secs(4)); // two loop passes: nothing is open, so nothing runs
    assert!(pid_of(&app_dir).is_none(), "the command ran with no view");
    let (c, _, _) = fx.get("/apps/sample/_open");
    assert_eq!(c, 204);
    // the first API call waits for the command that the view started
    let (c, h, b) = fx.get("/apps/sample/api/ping?x=1");
    assert_eq!(c, 200, "{b}");
    let j: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((j["name"].as_str(), j["path"].as_str()), (Some("sample"), Some("/api/ping?x=1")));
    assert_eq!(header(&h, "Content-Type"), Some("application/json"));
    assert_eq!(j["cwd"].as_str().map(|p| Path::new(p).canonicalize().unwrap()), Some(app_dir.canonicalize().unwrap()), "the command runs in the app folder");
    assert_eq!(j["pid"].as_i64(), pid_of(&app_dir).map(i64::from));
    // a POST body and its type reach the server; the dashboard's own CSRF header is not needed, a same-origin one is fine
    let (c, _, b) = fx.req("POST", "/apps/sample/api/save", &[("Content-Type", "text/plain")], "hello add-on");
    assert_eq!(c, 200, "{b}");
    let j: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((j["echo"].as_str(), j["type"].as_str(), j["path"].as_str()), (Some("hello add-on"), Some("text/plain"), Some("/api/save")));
    assert!(fx.tile("sample")["addon"]["error"].is_null());
}

#[test]
fn an_always_command_runs_with_no_view_and_stops_when_its_folder_goes() {
    let fx = Fx::new("always", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let app_dir = fx.dir.join("apps/sample");
    let pid = fx.wait("the always command starts", 15, || pid_of(&app_dir));
    assert!(alive(pid));
    std::fs::remove_dir_all(&app_dir).unwrap();
    fx.wait("the command of the removed app stops", 15, || (!alive(pid)).then_some(()));
}

#[test]
fn an_api_call_to_a_command_that_is_not_running_is_a_502_that_says_why_and_an_app_with_no_api_is_a_404() {
    let fx = Fx::new("dead", |apps, _| {
        std::fs::create_dir_all(apps.join("crashy")).unwrap();
        std::fs::write(apps.join("crashy/app.toml"), "command = \"sh c.sh\"\nrun = \"always\"\napi = true\n").unwrap();
        std::fs::write(apps.join("crashy/c.sh"), "echo boom-from-crashy; exit 3\n").unwrap();
        std::fs::create_dir_all(apps.join("noapi")).unwrap();
        std::fs::write(apps.join("noapi/app.toml"), "page = \"i.html\"\n").unwrap();
        std::fs::write(apps.join("noapi/i.html"), "x").unwrap();
    });
    let (c, _, b) = fx.get("/apps/crashy/api/x");
    assert_eq!(c, 502, "{b}");
    assert!(b.contains("not running"), "{b}");
    let (c, _, b) = fx.get("/apps/noapi/api/x");
    assert_eq!(c, 404);
    assert!(b.contains("declares no `api`"), "{b}");
}

#[test]
fn the_proxy_answers_the_app_page_and_the_dashboard_but_no_other_site() {
    let fx = Fx::new("origin", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let api = "/apps/sample/api/ping";
    fx.wait("the command listens", 15, || (fx.get(api).0 == 200).then_some(()));
    // the page carries the token of its app, put there by the server; the script that sends it is at the page's start
    let (_, _, page) = fx.get("/apps/sample/");
    let at = page.find("T=\"").expect("the page holds its token") + 3;
    let token = &page[at..at + 32];
    assert!(page.contains("window.JOB_APP=") && page.find("<script>(function(){var N=").unwrap() < page.find("<title>").unwrap(), "the script comes first, inside <head>");
    assert_eq!(fx.get("/apps/sample/inject.js").2.matches("JOB_APP").count(), 0, "only HTML pages get the script");
    // another site's page: refused, before the add-on sees anything
    assert_eq!(fx.req("GET", api, &[("Origin", "https://evil.example")], "").0, 403);
    assert_eq!(fx.req("POST", "/apps/sample/api/x", &[("Origin", "https://evil.example"), ("Content-Type", "text/plain")], "x").0, 403);
    // a sandboxed frame of some other site: opaque origin, no token (or a wrong one)
    assert_eq!(fx.req("GET", api, &[("Origin", "null")], "").0, 403);
    assert_eq!(fx.req("GET", api, &[("Origin", "null"), ("X-App-Token", &"0".repeat(32))], "").0, 403);
    // an image or script tag of another site: no Origin, but cross-site
    assert_eq!(fx.req("GET", api, &[("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Mode", "no-cors")], "").0, 403);
    // the token of one app does not open another app's API
    let (c, _, _) = fx.req("GET", "/apps/nope/api/ping", &[("Origin", "null"), ("X-App-Token", token)], "");
    assert_eq!(c, 404);
    // the app's own page: opaque origin and its token: answered, and readable by that page only
    let (c, h, _) = fx.req("GET", api, &[("Origin", "null"), ("X-App-Token", token), ("Sec-Fetch-Site", "cross-site")], "");
    assert_eq!((c, header(&h, "Access-Control-Allow-Origin")), (200, Some("null")));
    let (c, h, b) = fx.req("POST", "/apps/sample/api/save", &[("Origin", "null"), ("X-App-Token", token), ("Content-Type", "application/json")], "{\"a\":1}");
    assert_eq!((c, header(&h, "Access-Control-Allow-Origin")), (200, Some("null")), "{b}");
    assert!(b.contains("{\\\"a\\\":1}"), "{b}");
    // the preflight of that POST carries nothing secret and is answered for an opaque origin only
    let (c, h, _) = fx.req("OPTIONS", "/apps/sample/api/save", &[("Origin", "null"), ("Access-Control-Request-Method", "POST"), ("Access-Control-Request-Headers", "content-type,x-app-token")], "");
    assert_eq!((c, header(&h, "Access-Control-Allow-Origin"), header(&h, "Access-Control-Allow-Headers")), (204, Some("null"), Some("content-type,x-app-token")));
    assert_eq!(fx.req("OPTIONS", "/apps/sample/api/save", &[("Origin", "https://evil.example")], "").0, 403);
    // the dashboard's own routes still refuse an opaque origin, token or not
    assert_eq!(fx.req("POST", "/api/auto-held", &[("Origin", "null"), ("X-App-Token", token), ("X-Requested-By", "jobs-dashboard")], "{}").0, 403);
}

// ---------------------------------------------------------------- inject

#[test]
fn the_inject_script_is_listed_with_a_version_and_served_and_vanishes_with_the_folder() {
    let fx = Fx::new("inject", |apps, _| copy_sample(&apps.join("sample"), free_port(), "while-open"));
    let l = fx.json("/api/addons");
    let a = l.as_array().unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0]["name"], "sample");
    let url = a[0]["inject"].as_str().unwrap();
    assert!(url.starts_with("/apps/sample/inject.js?v="), "{url}");
    let (c, _, b) = fx.get(url);
    assert_eq!(c, 200);
    assert!(b.contains("sample-addon-mark"));
    std::fs::remove_dir_all(fx.dir.join("apps/sample")).unwrap();
    fx.wait("the add-on list is empty", 10, || fx.json("/api/addons").as_array().unwrap().is_empty().then_some(()));
}

#[test]
fn the_dashboard_page_has_the_apps_tab_and_loads_add_ons() {
    let fx = Fx::new("pagehtml", |_, _| {});
    let (c, _, b) = fx.get("/");
    assert_eq!(c, 200);
    for want in ["data-go=\"apps\"", "id=\"appgrid\"", "id=\"appview\"", "/api/addons", "function renderApps()", "/_open"] {
        assert!(b.contains(want), "the page lacks {want}");
    }
}

// ---------------------------------------------------------------- job app new / ls

#[test]
fn job_app_new_and_ls() {
    let fx = Fx::new("cli", |_, code| std::fs::create_dir_all(code.join("proj")).unwrap());
    let (ok, out, err) = fx.job(&["app", "new", "alpha"]);
    assert!(ok, "{err}");
    assert!(out.starts_with(&format!("made {}", fx.dir.join("apps/alpha").display())), "{out}");
    let toml = std::fs::read_to_string(fx.dir.join("apps/alpha/app.toml")).unwrap();
    assert!(toml.contains("page = \"index.html\"") && toml.contains("name = \"alpha\""), "{toml}");
    assert!(std::fs::read_to_string(fx.dir.join("apps/alpha/index.html")).unwrap().contains("<h1>alpha</h1>"));
    let (ok, _, _) = fx.job(&["app", "new", "beta", "--project", "proj"]);
    assert!(ok);
    assert!(fx.dir.join("Code/proj/apps/beta/app.toml").is_file());
    let (ok, _, _) = fx.job(&["app", "new", "gamma", "--url", "https://example.com/x"]);
    assert!(ok);
    assert!(!fx.dir.join("apps/gamma/index.html").exists());
    assert!(std::fs::read_to_string(fx.dir.join("apps/gamma/app.toml")).unwrap().contains("url = \"https://example.com/x\""));
    // refusals say why, and make nothing
    for (args, why) in [
        (vec!["app", "new", "alpha"], "already used"),
        (vec!["app", "new", "beta"], "already used"),
        (vec!["app", "new", "Bad_Name"], "lower-case"),
        (vec!["app", "new", "x", "--project", "nope"], "no project folder"),
        (vec!["app", "new", "x", "--url", "http://insecure"], "https://"),
        (vec!["app", "new"], "NAME"),
    ] {
        let (ok, _, err) = fx.job(&args);
        assert!(!ok && err.contains(why), "{args:?}: {err}");
    }
    assert!(!fx.dir.join("apps/x").exists());
    std::fs::write(fx.dir.join("apps/alpha/app.toml"), "bogus = 1\n").unwrap();
    let (ok, out, _) = fx.job(&["app", "ls"]);
    assert!(ok);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(lines[0].starts_with("alpha") && lines[0].contains("ERROR app.toml: unknown key `bogus`"), "{out}");
    assert!(lines[1].starts_with("gamma") && lines[1].trim_end().ends_with("url"), "{out}");
    assert!(lines[2].starts_with("beta") && lines[2].contains("proj") && lines[2].trim_end().ends_with("page"), "{out}");
    let (ok, out, _) = fx.job(&["app", "ls", "--json"]);
    assert!(ok);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 3);
    // the server lists the new apps at once
    assert_eq!(fx.tile("beta")["group"], "proj");
}

// ---------------------------------------------------------------- the systemd runner

fn unit_active(unit: &str) -> bool {
    job::core::userbus::command("systemctl").args(["--user", "is-active", "--quiet", unit]).status().unwrap().success()
}

// Linux only: systemd
#[cfg(target_os = "linux")]
#[test]
fn an_always_command_is_a_systemd_user_unit_that_goes_with_its_folder() {
    // the unit is named `jobrs-test-app-<name>` in a test run (JOBRS_TEST_UNITS), so the live PC's `jobapp-*` units are never touched
    let fx = Fx::with_backend("systemd", "systemd", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let unit = format!("{}sample.service", job::web::apps::run::unit_prefix(&fx.dir.join("state/apps")).replace("jobapp-", "jobrs-test-app-"));
    let unit = unit.as_str();
    fx.wait("the unit is active", 20, || unit_active(unit).then_some(()));
    let (c, _, b) = fx.get("/apps/sample/api/ping");
    assert_eq!(c, 200, "{b}");
    let show = job::core::userbus::command("systemctl").args(["--user", "show", "-p", "Slice", "-p", "WorkingDirectory", unit]).output().unwrap();
    let show = String::from_utf8_lossy(&show.stdout).into_owned();
    assert!(!show.contains("jobs-proj.slice") && !show.contains("jobs.slice"), "no slice of the jobs' own: {show}");
    assert!(show.contains("WorkingDirectory=") && show.contains("apps/sample"), "{show}");
    std::fs::remove_dir_all(fx.dir.join("apps/sample")).unwrap();
    fx.wait("the unit of the removed app stops", 20, || (!unit_active(unit)).then_some(()));
}

#[test]
fn a_link_tile_from_apps_json_serves_its_preview_picture() {
    let fx = Fx::new("linkpreview", |apps, _code| {
        let d = apps.parent().unwrap();
        std::fs::create_dir_all(d.join("previews")).unwrap();
        std::fs::write(d.join("previews/site.jpg"), b"\xff\xd8\xff\xe0jpeg").unwrap();
        std::fs::write(d.join("apps.json"), r#"{"apps": [{"name": "Site", "url": "https://example.org/", "group": "Sites"}]}"#).unwrap();
        std::fs::write(d.join("config.toml"), format!("apps_json = {:?}\napp_previews_dir = {:?}\n", d.join("apps.json"), d.join("previews"))).unwrap();
    });
    let t = fx.tile("site");
    let img = t["img"].as_str().unwrap_or_else(|| panic!("no img in {t}"));
    let (code, _, body) = fx.get(img);
    assert_eq!((code, body.ends_with("jpeg")), (200, true), "the preview of a link tile is served");
}

// ---------------------------------------------------------------- an owner's own file as a tile (apps.json "file")

/// A server whose `apps.json` holds `entries`; `@DIR@` in them is the test's folder, which `setup` fills.
fn file_apps(name: &str, entries: &str, setup: impl FnOnce(&Path)) -> Fx {
    Fx::new(name, |apps, _code| {
        let d = apps.parent().unwrap();
        setup(d);
        let entries = entries.replace("@DIR@", &d.display().to_string());
        std::fs::write(d.join("apps.json"), format!("{{\"apps\": [{entries}]}}")).unwrap();
        std::fs::write(d.join("config.toml"), format!("apps_json = {:?}\n", d.join("apps.json"))).unwrap();
    })
}

const GUIDE: &str = "<!doctype html><title>guide</title><p>first edition</p>";

#[test]
fn a_file_entry_is_a_tile_that_names_no_path() {
    let fx = file_apps("filetile", r#"{"name": "Field guide", "group": "Reading", "file": "@DIR@/guide.html", "offline": true}"#, |d| std::fs::write(d.join("guide.html"), GUIDE).unwrap());
    let t = fx.tile("field-guide");
    assert_eq!((&t["name"], &t["group"], &t["url"]), (&Value::from("Field guide"), &Value::from("Reading"), &Value::from("/app-file/field-guide")), "{t}");
    assert_eq!((&t["file"], &t["offline"]), (&Value::Bool(true), &Value::Bool(true)), "{t}");
    assert!(t.get("error").is_none() && !t.to_string().contains("guide.html"), "the tile names no path: {t}");
}

#[test]
fn a_file_is_served_with_a_content_etag_and_a_policy_that_runs_nothing() {
    let fx = file_apps("fileserve", r#"{"name": "Field guide", "file": "@DIR@/guide.html", "offline": true}, {"name": "Online", "file": "@DIR@/guide.html", "offline": false}"#, |d| std::fs::write(d.join("guide.html"), GUIDE).unwrap());
    let (code, h, body) = fx.get("/app-file/field-guide");
    assert_eq!((code, body.as_str()), (200, GUIDE));
    assert_eq!(header(&h, "Content-Type"), Some("text/html; charset=utf-8"));
    assert_eq!(header(&h, "Cache-Control"), Some("no-cache"));
    assert_eq!(header(&h, "X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(header(&h, "X-Offline-File"), Some("1"), "the phone keeps it");
    assert_eq!(header(&fx.get("/app-file/online").1, "X-Offline-File"), None, "an entry with offline false is not kept");
    let csp = header(&h, "Content-Security-Policy").expect("a policy");
    let rules: Vec<&str> = csp.split(';').map(str::trim).collect();
    for want in ["default-src 'none'", "style-src 'unsafe-inline'", "img-src data:", "font-src data:"] {
        assert!(rules.contains(&want), "{want} not in {csp}");
    }
    let sandbox = rules.iter().find(|r| r.starts_with("sandbox")).expect("sandboxed like every app answer");
    assert!(!sandbox.contains("allow-same-origin") && !csp.contains("script-src") && !csp.contains("connect-src") && !sandbox.contains("allow-scripts"), "{csp}");
    let etag = header(&h, "ETag").expect("an ETag").to_string();
    let (code, _, body) = fx.req("GET", "/app-file/field-guide", &[("If-None-Match", &etag)], "");
    assert_eq!((code, body.as_str()), (304, ""), "an unchanged file is not sent again");
    std::fs::write(fx.dir.join("guide.html"), GUIDE.replace("first", "later")).unwrap();
    let (code, h, body) = fx.req("GET", "/app-file/field-guide", &[("If-None-Match", &etag)], "");
    assert!(code == 200 && body.contains("later edition"), "{code} {body}");
    assert_ne!(header(&h, "ETag"), Some(etag.as_str()), "the ETag follows the content, not the size or name");
}

#[test]
fn a_file_is_behind_the_dashboards_host_rule_and_only_a_named_file_is_served() {
    let fx = file_apps("filehost", r#"{"name": "Field guide", "file": "@DIR@/guide.html", "offline": true}"#, |d| std::fs::write(d.join("guide.html"), GUIDE).unwrap());
    assert_eq!(fx.req("GET", "/app-file/field-guide", &[("Host", "evil.example")], "").0, 403);
    assert_eq!(fx.req("GET", "/app-file/field-guide", &[("Host", "pc.tail1234.ts.net")], "").0, 200, "the phone's name is let in, as on every page");
    for p in ["/app-file/none", "/app-file/", "/app-file/field-guide/x", "/app-file/..%2Fapps.json"] {
        assert_eq!(fx.get(p).0, 404, "{p}");
    }
}

#[test]
fn each_allowed_extension_has_its_content_type() {
    let kinds = [("pdf", "application/pdf"), ("png", "image/png"), ("jpg", "image/jpeg"), ("svg", "image/svg+xml"), ("txt", "text/plain; charset=utf-8")];
    let entries: Vec<String> = kinds.iter().map(|(x, _)| format!(r#"{{"name": "{x}", "file": "@DIR@/a.{x}", "offline": true}}"#)).collect();
    let fx = file_apps("filetypes", &entries.join(","), |d| kinds.iter().for_each(|(x, _)| std::fs::write(d.join(format!("a.{x}")), "x").unwrap()));
    for (x, ct) in kinds {
        let (code, h, _) = fx.get(&format!("/app-file/{x}"));
        assert_eq!((code, header(&h, "Content-Type")), (200, Some(ct)), "{x}");
        let csp = header(&h, "Content-Security-Policy").expect("a policy");
        // Chrome shows no PDF from a sandboxed answer
        assert_eq!(csp.contains("sandbox"), x != "pdf", "{x}: {csp}");
    }
}

#[test]
fn a_bad_file_entry_is_an_error_tile_that_says_why_and_is_not_served() {
    let cases: [(&str, &str, &str); 8] = [
        ("missing", r#""file": "@DIR@/gone.html", "offline": true"#, "file not found: gone.html"),
        ("folder", r#""file": "@DIR@/folder.html", "offline": true"#, "is a directory"),
        ("special", r#""file": "@DIR@/null.html", "offline": true"#, "not a regular file"),
        ("big", r#""file": "@DIR@/big.html", "offline": true"#, "over 20 MB"),
        ("kind", r#""file": "@DIR@/tool.exe", "offline": true"#, "html, pdf, png, jpg, svg, txt"),
        ("relative", r#""file": "guide.html", "offline": true"#, "not an absolute path"),
        ("both", r#""file": "@DIR@/guide.html", "offline": true, "url": "https://example.org/""#, "url"),
        ("nofile", r#""offline": true, "url": "https://example.org/""#, "file"),
    ];
    let entries: Vec<String> = cases.iter().map(|(n, rest, _)| format!(r#"{{"name": "{n}", {rest}}}"#)).collect();
    let fx = file_apps("filebad", &entries.join(","), |d| {
        std::fs::write(d.join("guide.html"), GUIDE).unwrap();
        std::fs::write(d.join("tool.exe"), "x").unwrap();
        std::fs::create_dir_all(d.join("folder.html")).unwrap();
        std::os::unix::fs::symlink("/dev/null", d.join("null.html")).unwrap();
        std::fs::File::create(d.join("big.html")).unwrap().set_len(20 * 1024 * 1024 + 1).unwrap();
    });
    for (n, _, why) in cases {
        let t = fx.tile(n);
        assert!(t["error"].as_str().is_some_and(|e| e.contains(why)), "{n}: {t}");
        let (code, _, body) = fx.get(&format!("/app-file/{n}"));
        // a file that is gone has its own status: the phone then opens its copy
        assert!(code == if n == "missing" { 410 } else { 422 } && body.contains(why), "{n}: {code} {body}");
    }
}

#[test]
fn a_file_entry_without_offline_is_served_and_not_kept() {
    let fx = file_apps("filedefault", r#"{"name": "Field guide", "file": "@DIR@/guide.html"}"#, |d| std::fs::write(d.join("guide.html"), GUIDE).unwrap());
    let t = fx.tile("field-guide");
    assert!(t.get("error").is_none(), "offline may be left out: {t}");
    assert_eq!(t["offline"], Value::Bool(false), "{t}");
    let (code, h, _) = fx.get("/app-file/field-guide");
    assert_eq!((code, header(&h, "X-Offline-File")), (200, None));
}

#[test]
fn an_html_file_that_holds_a_script_is_marked_as_run_without_it() {
    // name, extension, content, whether a script or an inline handler is in it
    let cases: [(&str, &str, &str, bool); 7] = [
        ("tag", "html", "<!doctype html><SCRIPT>go()</SCRIPT>", true),
        ("handler", "html", r#"<button class="a>b" onclick="go()">Go</button>"#, true),
        ("unquoted", "html", "<body onload=go()>", true),
        ("plain", "html", "<!doctype html><p>Turn on=off, then click online.</p>", false),
        ("value", "html", r#"<a href="x?onsale=1" title="the onclick= attribute">x</a>"#, false),
        ("comment", "html", "<!-- <script>go()</script> --><p>x</p>", false),
        ("text", "txt", "<script>go()</script>", false),
    ];
    let entries: Vec<String> = cases.iter().map(|(n, x, _, _)| format!(r#"{{"name": "{n}", "file": "@DIR@/{n}.{x}", "offline": true}}"#)).collect();
    let fx = file_apps("filescripts", &entries.join(","), |d| cases.iter().for_each(|(n, x, body, _)| std::fs::write(d.join(format!("{n}.{x}")), body).unwrap()));
    for (n, _, _, scripted) in cases {
        let t = fx.tile(n);
        assert_eq!(t.get("scripts_off") == Some(&Value::Bool(true)), scripted, "{n}: {t}");
    }
}

#[test]
fn a_refused_file_entry_puts_the_cause_first() {
    let fx = file_apps(
        "filecause",
        r#"{"name": "typo", "file": "@DIR@/guide.html", "ofline": true}, {"name": "nofile", "offline": true}, {"name": "gone", "file": "@DIR@/gone.html", "offline": true}"#,
        |d| std::fs::write(d.join("guide.html"), GUIDE).unwrap(),
    );
    for (n, want) in [("typo", "unknown field ofline"), ("nofile", "missing field file"), ("gone", "file not found: gone.html")] {
        assert_eq!(fx.tile(n)["error"], Value::from(want), "{n}");
    }
}

#[test]
fn only_a_file_that_is_gone_is_marked_missing() {
    let fx = file_apps("filegone", r#"{"name": "gone", "file": "@DIR@/gone.html", "offline": true}, {"name": "kind", "file": "@DIR@/tool.exe", "offline": true}"#, |d| std::fs::write(d.join("tool.exe"), "x").unwrap());
    assert_eq!(fx.tile("gone")["missing"], Value::Bool(true));
    assert!(fx.tile("kind").get("missing").is_none(), "a refused file is there");
}
