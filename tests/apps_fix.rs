//! End to end: one test per finding of the Apps review (plan/apps/review_findings.md) that a request or a process can show. Each starts
//! `job serve` on an ephemeral port with a scratch state folder (`tests/apps.rs` has the same harness) and the sample add-on.

mod common;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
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
        Fx::with_server(name, backend, setup, |_| {})
    }

    /// `prep` changes the server's `Command` before it is spawned.
    fn with_server(name: &str, backend: &str, setup: impl FnOnce(&Path, &Path), prep: impl FnOnce(&mut Command)) -> Fx {
        let dir = common::tmp(format!("apps_fix/{name}"));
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
        let mut command = common::job(&dir);
        command.args(["serve", "--port", "0"]).envs(env.clone()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        prep(&mut command);
        let mut server = command.spawn().expect("start job serve");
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
        if let Err(e) = s.read_to_end(&mut raw) {
            // what had arrived tells a server that did not answer from one whose answer's connection was never closed
            panic!("{method} {path}: {e}, after {} bytes of the answer: {:?}", raw.len(), String::from_utf8_lossy(&raw));
        }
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

// ---------------------------------------------------------------- security

/// Security 1: an SVG (or any non-HTML file, or a proxied answer) of an app runs sandboxed like its page.
#[test]
fn every_answer_of_an_app_is_sandboxed_except_its_inject_script_and_worker() {
    let fx = Fx::new("csp", |apps, _| {
        copy_sample(&apps.join("sample"), free_port(), "always");
        std::fs::write(apps.join("sample/x.svg"), "<svg xmlns='http://www.w3.org/2000/svg'><script>1</script></svg>").unwrap();
        std::fs::write(apps.join("sample/data.json"), "{}").unwrap();
    });
    let sandboxed = |h: &[(String, String)]| header(h, "Content-Security-Policy").is_some_and(|c| c.starts_with("sandbox allow-scripts") && !c.contains("allow-same-origin"));
    fx.wait("the command listens", 20, || (fx.get("/apps/sample/api/ping").0 == 200).then_some(()));
    for p in ["/apps/sample/", "/apps/sample/x.svg", "/apps/sample/data.json", "/apps/sample/api/ping", "/apps/sample/api/html"] {
        let (c, h, _) = fx.get(p);
        assert!(c == 200 && sandboxed(&h), "{p}: {c} {:?}", header(&h, "Content-Security-Policy"));
    }
    for p in ["/apps/sample/inject.js", "/apps/sample/sw.js"] {
        let (c, h, _) = fx.get(p);
        assert!(c == 200 && header(&h, "Content-Security-Policy").is_none(), "{p} runs in the dashboard's origin and takes no sandbox");
    }
}

/// Security 1 (second half): the viewer's frame for a folder app has no `allow-same-origin`; the one for a link tile keeps it.
#[test]
fn the_viewer_frames_folder_apps_without_allow_same_origin() {
    let fx = Fx::new("viewer", |_, _| {});
    let (_, _, page) = fx.get("/");
    let flags = |name: &str| -> String {
        let at = page.find(&format!("{name} = \"")).unwrap_or_else(|| panic!("the page has no {name}")) + name.len() + 4;
        page[at..at + page[at..].find('"').unwrap()].to_string()
    };
    assert!(!flags("AV_SANDBOX_APP").contains("allow-same-origin"), "{}", flags("AV_SANDBOX_APP"));
    assert!(flags("AV_SANDBOX").contains("allow-same-origin"), "a link tile's site keeps its own origin");
    assert!(page.contains("setAttribute(\"sandbox\", a.folder === true ? AV_SANDBOX_APP : AV_SANDBOX)"), "the frame takes the folder app's flags for a folder app");
}

/// Security 2 and behaviour 6: the core gives each command its own port and secret and sends the secret with every call.
#[test]
fn the_proxy_reaches_the_commands_own_port_with_its_secret() {
    let a = Fx::new("secret_a", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let b = Fx::new("secret_b", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let mut seen = vec![];
    for fx in [&a, &b] {
        let j: Value = fx.wait("the command answers", 20, || {
            let (c, _, body) = fx.get("/apps/sample/api/ping");
            (c == 200).then(|| serde_json::from_str(&body).unwrap())
        });
        let own = pid_of(&fx.dir.join("apps/sample")).expect("this server started its own command");
        assert_eq!(j["pid"].as_i64(), Some(i64::from(own)), "the answer comes from this server's own command, not another instance's");
        let (sent, env) = (j["secret_sent"].as_str().unwrap_or(""), j["secret_env"].as_str().unwrap_or(""));
        assert!(sent.len() == 32 && sent == env, "the proxy sends the command's $JOB_APP_SECRET: sent {sent:?}, env {env:?}");
        seen.push((j["port"].as_str().unwrap().to_string(), sent.to_string()));
    }
    assert!(seen[0].0 != seen[1].0 && seen[0].1 != seen[1].1, "a port and a secret per start: {seen:?}");
    // a client cannot choose the secret
    let (c, _, body) = a.req("GET", "/apps/sample/api/ping", &[("X-Job-App-Secret", "mine")], "");
    assert_eq!(c, 200);
    assert_ne!(serde_json::from_str::<Value>(&body).unwrap()["secret_sent"].as_str(), Some("mine"));
}

/// Security 3: `port` is not a key; an app cannot name the dashboard's own port.
#[test]
fn an_app_cannot_name_a_port() {
    let fx = Fx::new("noport", |apps, _| {
        std::fs::create_dir_all(apps.join("rd")).unwrap();
        std::fs::write(apps.join("rd/app.toml"), "page = \"index.html\"\nport = 8765\n").unwrap();
        std::fs::write(apps.join("rd/index.html"), "x").unwrap();
    });
    let t = fx.tile("rd");
    assert!(t["error"].as_str().is_some_and(|e| e.contains("the core picks the port")), "{t}");
    let (c, _, b) = fx.get("/apps/rd/api/status");
    assert_eq!(c, 500, "{b}");
}

/// Security 6: a request from another site does not start a `while-open` command.
#[test]
fn a_cross_site_request_does_not_start_a_while_open_command() {
    let fx = Fx::new("cross", |apps, _| copy_sample(&apps.join("sample"), free_port(), "while-open"));
    let app_dir = fx.dir.join("apps/sample");
    for _ in 0..3 {
        let (c, _, _) = fx.req("GET", "/apps/sample/_open", &[("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Mode", "no-cors")], "");
        assert_eq!(c, 204);
        let (c, _, _) = fx.req("GET", "/apps/sample/", &[("Sec-Fetch-Site", "cross-site"), ("Origin", "https://evil.example")], "");
        assert_eq!(c, 200);
        std::thread::sleep(Duration::from_millis(1500));
    }
    assert!(pid_of(&app_dir).is_none(), "a cross-site request started the command");
    assert_eq!(fx.get("/apps/sample/_open").0, 204);
    fx.wait("the dashboard's own request starts it", 10, || pid_of(&app_dir));
}

// ---------------------------------------------------------------- behaviour

/// Behaviour 2: a server stops only the units it started (the unit prefix holds an id of its state folder).
// Linux only: systemd
#[cfg(target_os = "linux")]
#[test]
fn a_second_server_does_not_stop_the_first_servers_command() {
    let a = Fx::with_backend("units_a", "systemd", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let unit = format!("{}sample.service", job::web::apps::run::unit_prefix(&a.dir.join("state/apps")).replace("jobapp-", "jobrs-test-app-"));
    let active = |u: &str| job::core::userbus::command("systemctl").args(["--user", "is-active", "--quiet", u]).status().unwrap().success();
    a.wait("the first server's unit is active", 20, || active(&unit).then_some(()));
    let _b = Fx::with_backend("units_b", "systemd", |_, _| {}); // empty apps folder, its own state
    std::thread::sleep(Duration::from_secs(9)); // three passes of the second server's loop
    assert!(active(&unit), "the second server stopped the first server's unit");
    std::fs::remove_dir_all(a.dir.join("apps/sample")).unwrap();
    a.wait("the first server still stops its own unit", 20, || (!active(&unit)).then_some(()));
}

/// Behaviour 3: the status read of an add-on is not someone looking, so it must not keep the sampler fast.
#[test]
fn an_add_ons_status_read_is_not_a_viewer() {
    let fx = Fx::new("viewer_quiet", |_, _| {});
    let mut ts = std::collections::BTreeSet::new();
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(8) {
        let (c, _, b) = fx.req("GET", "/api/status", &[("X-Not-A-Viewer", "1")], "");
        if c == 200 {
            ts.insert(serde_json::from_str::<Value>(&b).unwrap()["t"].to_string());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(ts.len() <= 4, "the sampler ran fast for a reader that is not a viewer: {} samples in 8 s", ts.len());
}

/// Behaviour 4: a command that exits keeps its cause; a tile with no page is not hidden then.
#[test]
fn a_command_that_crashes_is_reported_with_its_last_words() {
    let fx = Fx::new("crash", |apps, _| {
        std::fs::create_dir_all(apps.join("crashy")).unwrap();
        std::fs::write(apps.join("crashy/app.toml"), "command = \"sh c.sh\"\nrun = \"always\"\ninject = \"i.js\"\n").unwrap();
        std::fs::write(apps.join("crashy/c.sh"), "echo boom-from-crashy; exit 3\n").unwrap();
        std::fs::write(apps.join("crashy/i.js"), "1").unwrap();
    });
    let t = fx.wait("the exit is reported", 20, || Some(fx.tile("crashy")).filter(|t| t["error"].is_string() || t["addon"]["error"].is_string()));
    let e = t["error"].as_str().or(t["addon"]["error"].as_str()).unwrap();
    assert!(e.contains("boom-from-crashy"), "{t}");
    assert!(t["tile"] != Value::Bool(false) && t["error"].is_string(), "the tile of an app with no page shows its error: {t}");
}

/// Behaviour 5: an edit of `command` in app.toml restarts the running command.
#[test]
fn editing_app_toml_restarts_the_command() {
    let fx = Fx::new("edit", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let d = fx.dir.join("apps/sample");
    let first = fx.wait("it starts", 20, || pid_of(&d));
    let t = std::fs::read_to_string(d.join("app.toml")).unwrap().replace("python3 server.py", "python3 ./server.py");
    std::fs::write(d.join("app.toml"), t).unwrap();
    fx.wait("the old command stops", 20, || (!alive(first)).then_some(()));
    let second = fx.wait("a new one starts", 40, || pid_of(&d).filter(|p| *p != first && alive(*p)));
    let (c, _, b) = fx.get("/apps/sample/api/ping");
    assert_eq!(c, 200, "{b}");
    assert_eq!(serde_json::from_str::<Value>(&b).unwrap()["pid"].as_i64(), Some(i64::from(second)));
}

/// Behaviour 7: a name-only app.toml is an error tile, and a stray folder does not take a working app's name or its slug.
#[test]
fn a_name_only_app_toml_is_an_error_and_a_stray_folder_does_not_shadow_a_working_app() {
    let fx = Fx::new("names", |apps, code| {
        std::fs::create_dir_all(apps.join("pa")).unwrap(); // stray, empty
        std::fs::create_dir_all(apps.join("noml")).unwrap();
        std::fs::write(apps.join("noml/app.toml"), "name = \"x\"\n").unwrap();
        std::fs::create_dir_all(code.join("proj/apps/pa")).unwrap();
        std::fs::write(code.join("proj/apps/pa/app.toml"), "page = \"i.html\"\n").unwrap();
        std::fs::write(code.join("proj/apps/pa/i.html"), "the real pa").unwrap();
    });
    let list = fx.json("/api/apps");
    let slugs: Vec<&str> = list.as_array().unwrap().iter().map(|t| t["slug"].as_str().unwrap()).collect();
    let mut uniq = slugs.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), slugs.len(), "slugs are unique: {slugs:?}");
    assert!(fx.tile("noml")["error"].as_str().unwrap().contains("declares no page"));
    let (c, _, b) = fx.get("/apps/pa/");
    assert!(c == 200 && b.ends_with("the real pa"), "{c} {b}");
    let real = list.as_array().unwrap().iter().find(|t| t["slug"] == "pa").unwrap();
    assert!(real["error"].is_null() && real["project"] == "proj", "the slug `pa` is the working app: {real}");
}

/// Behaviour 7 (side issue): on the posix back-end a command ends with its server, however the server ends.
#[test]
fn a_posix_command_ends_with_its_server() {
    let mut fx = Fx::new("posix_exit", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    let pid = fx.wait("it starts", 20, || pid_of(&fx.dir.join("apps/sample")));
    assert!(alive(pid));
    fx.server.kill().unwrap(); // SIGKILL: no clean-up code of the server runs
    fx.server.wait().unwrap();
    fx.wait("the command ends with the server", 10, || (!alive(pid)).then_some(()));
}

/// An add-on's command gets no descriptor of the server but the standard three. One that holds a client's connection keeps it open
/// after the server has answered and closed it, so the client never reads the end (macOS has no `accept4`: a command started
/// between `accept` and the close-on-exec flag inherits the connection). Here the server holds a descriptor without that flag.
#[test]
fn an_add_ons_command_inherits_no_descriptor_of_the_server() {
    const FD: i32 = 200;
    let held = std::fs::File::open("/dev/null").unwrap();
    let from = held.as_raw_fd();
    let fx = Fx::with_server(
        "fds",
        "posix",
        |apps, _| {
            let a = apps.join("fds");
            std::fs::create_dir_all(&a).unwrap();
            std::fs::write(a.join("app.toml"), "name = \"Fds\"\ngroup = \"Samples\"\nnote = \"says which descriptors it got\"\nicon = \"app\"\ncommand = \"python3 fds.py\"\nrun = \"always\"\n").unwrap();
            std::fs::write(a.join("fds.py"), format!("import os, time\ntry:\n    os.fstat({FD})\n    got = 'open'\nexcept OSError:\n    got = 'closed'\nwith open('fd.part', 'w') as f:\n    f.write(got)\nos.rename('fd.part', 'fd.txt')\ntime.sleep(600)\n")).unwrap();
        },
        |server| {
            // SAFETY: the closure only calls dup2, which is async-signal-safe; the copy it makes has no close-on-exec flag
            unsafe {
                server.pre_exec(move || if libc::dup2(from, FD) == FD { Ok(()) } else { Err(std::io::Error::last_os_error()) });
            }
        },
    );
    let got = fx.wait("the command reports", 20, || std::fs::read_to_string(fx.dir.join("apps/fds/fd.txt")).ok());
    assert_eq!(got, "closed", "the command holds descriptor {FD} of the server");
}

// ---------------------------------------------------------------- the security re-check

/// Re-check 2: a bare newline in an add-on's header value does not end the head early.
#[test]
fn a_header_with_a_bare_newline_from_an_add_on_is_refused() {
    let fx = Fx::new("split", |apps, _| copy_sample(&apps.join("sample"), free_port(), "always"));
    fx.wait("the command listens", 20, || (fx.get("/apps/sample/api/ping").0 == 200).then_some(()));
    let (c, h, b) = fx.get("/apps/sample/api/split");
    assert_eq!(c, 502, "{b}");
    assert!(!b.contains("<script>") && header(&h, "X-Evil").is_none(), "{h:?} {b}");
}

/// Re-check, unchecked note: a second server on a state folder that a server already uses refuses to start.
#[test]
fn a_second_server_on_the_same_state_is_refused() {
    let fx = Fx::new("twice", |_, _| {});
    let mut second = common::job(&fx.dir).args(["serve", "--port", "0"]).envs(fx.env.clone()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let t0 = Instant::now();
    let status = loop {
        if let Some(st) = second.try_wait().unwrap() {
            break Some(st);
        }
        if t0.elapsed() > Duration::from_secs(15) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let Some(status) = status else {
        let _ = second.kill();
        let _ = second.wait();
        panic!("the second server on the same state folder kept running");
    };
    let mut err = String::new();
    second.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert!(!status.success() && err.contains("already runs on this state folder"), "{status} {err}");
}

fn app_in(code: &Path, project: &str, name: &str, toml: &str, files: &[(&str, &str)]) {
    // an empty project means `code` is the system apps folder itself
    let d = if project.is_empty() { code.join(name) } else { code.join(project).join("apps").join(name) };
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("app.toml"), toml).unwrap();
    for (f, c) in files {
        std::fs::write(d.join(f), c).unwrap();
    }
}


/// Re-check 6: a project app only shows a page; code runs from the user's own apps folder.
#[test]
fn a_project_app_can_only_show_a_page_and_trust_is_gone() {
    let fx = Fx::new("pageonly", |_, code| {
        app_in(code, "proj", "runs", "command = \"sh t.sh\"\nrun = \"always\"\n", &[("t.sh", "sleep 600\n")]);
        app_in(code, "proj", "inj", "page = \"i.html\"\ninject = \"x.js\"\n", &[("i.html", "x"), ("x.js", "1")]);
        app_in(code, "proj", "worker", "page = \"i.html\"\nservice_worker = \"w.js\"\n", &[("i.html", "x"), ("w.js", "1")]);
        app_in(code, "proj", "api", "page = \"i.html\"\ncommand = \"sh t.sh\"\nrun = \"always\"\napi = true\n", &[("i.html", "x"), ("t.sh", "1")]);
        app_in(code, "proj", "plain", "page = \"i.html\"\n", &[("i.html", "<p>hi</p>")]);
    });
    for n in ["runs", "inj", "worker", "api"] {
        let t = fx.tile(n);
        assert!(t["error"].as_str().is_some_and(|e| e.contains("a project app can only show a page") && e.contains("job app install PATH")), "{n}: {t}");
    }
    assert!(fx.tile("plain")["error"].is_null());
    assert_eq!(fx.get("/apps/plain/").0, 200);
    assert!(fx.json("/api/addons").as_array().unwrap().is_empty());
    let (ok, _, err) = fx.job(&["app", "trust", "runs"]);
    assert!(!ok && err.contains("removed: install the app instead"), "{err}");
}

/// Re-check 7: the command of a system app is an argument list of files of its own folder, with no word that can turn into code.
#[test]
fn a_command_runs_only_a_file_of_its_own_folder_as_an_argument_list() {
    let fx = Fx::new("cmdshape", |apps, _| {
        let outside = apps.join("x.sh");
        let bad: Vec<(&str, String)> = vec![
            ("cdup", "cd ..; cd ..; sh tools/x.sh; sleep 1000".to_string()),
            ("absolute", format!("sh {}", outside.display())),
            ("expand", "sh ${PWD%/apps/*}/x.sh".to_string()),
            ("updir", "sh ../x.sh".to_string()),
            ("missing", "python3 nothere.py".to_string()),
            ("chain", "sh t.sh && id".to_string()),
            ("anyprog", "curl t.sh".to_string()),
            ("dashc", "python3 -c t.sh".to_string()),
            ("uv", "uv run t.sh".to_string()),
            ("deno", "deno run t.sh".to_string()),
            ("colon", "python3 t.sh https://evil.example/x".to_string()),
        ];
        for (n, c) in &bad {
            app_in(apps, "", n, &format!("command = {c:?}\nrun = \"always\"\n"), &[("t.sh", "1"), ("-c", "1")]);
        }
        app_in(apps, "", "spaced", "command = [\"sh\", \" /tmp/x.sh\"]\nrun = \"always\"\n", &[("t.sh", "1")]);
        app_in(apps, "", "dashfile", "command = [\"python3\", \"-c\"]\nrun = \"always\"\n", &[("-c", "exec(1)")]);
        app_in(apps, "", "arr", "command = [\"python3\", \"s.py\"]\nrun = \"always\"\n", &[("s.py", "import time; time.sleep(600)")]);
        app_in(apps, "", "direct", "command = \"./go.sh\"\nrun = \"always\"\n", &[("go.sh", "#!/bin/sh\nsleep 600\n")]);
    });
    for n in ["cdup", "absolute", "expand", "updir", "missing", "chain", "anyprog", "dashc", "spaced", "dashfile", "uv", "deno", "colon"] {
        assert!(fx.tile(n)["error"].is_string(), "{n} must be refused: {}", fx.tile(n));
    }
    for n in ["arr", "direct"] {
        assert!(fx.tile(n)["error"].is_null(), "{n}: {}", fx.tile(n));
    }
}

/// `job app install` says what it will run.
#[test]
fn install_prints_the_command_it_will_run() {
    let fx = Fx::new("installshows", |_, _| {});
    let src = fx.dir.join("srcapp");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("app.toml"), "command = \"python3 s.py\"\nrun = \"always\"\n").unwrap();
    std::fs::write(src.join("s.py"), "import time; time.sleep(600)").unwrap();
    let (ok, out, err) = fx.job(&["app", "install", src.to_str().unwrap()]);
    assert!(ok && out.contains("\"s.py\"") && out.lines().any(|l| l.starts_with("command: \"/") && l.contains("python3")), "{out}{err}");
}

fn gone_within(pid: i32, secs: u64) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs) {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// A command that starts its own child (a grandchild of the server) leaves no process behind when the server ends or the app goes.
fn grandchild_app(apps: &Path) {
    app_in(apps, "", "gc", "command = \"sh gc.sh\"\nrun = \"always\"\n", &[("gc.sh", "sleep 600 &\necho $! > \"$JOB_APP_STATE/gc.pid\"\nwait\n")]);
}

fn gc_pid(fx: &Fx) -> Option<i32> {
    std::fs::read_to_string(fx.dir.join("state/apps-data/gc/gc.pid")).ok()?.trim().parse().ok()
}

#[test]
fn a_posix_commands_children_end_with_the_server() {
    let mut fx = Fx::new("gc_server", |apps, _| grandchild_app(apps));
    let pid = fx.wait("the grandchild runs", 20, || gc_pid(&fx));
    assert!(alive(pid));
    fx.server.kill().unwrap(); // SIGKILL: no clean-up code of the server runs
    fx.server.wait().unwrap();
    assert!(gone_within(pid, 15), "the grandchild outlived the server");
}

#[test]
fn a_posix_commands_children_end_when_its_app_goes() {
    let fx = Fx::new("gc_stop", |apps, _| grandchild_app(apps));
    let pid = fx.wait("the grandchild runs", 20, || gc_pid(&fx));
    std::fs::remove_dir_all(fx.dir.join("apps/gc")).unwrap();
    assert!(gone_within(pid, 20), "the grandchild outlived its app's stop");
}

// Linux only: needs the subreaper or systemd (README apps, macOS limits)
#[cfg(target_os = "linux")]
#[test]
fn a_stopped_systemd_unit_ends_its_children() {
    let fx = Fx::with_backend("gc_systemd", "systemd", |apps, _| grandchild_app(apps));
    let pid = fx.wait("the grandchild runs", 30, || gc_pid(&fx));
    std::fs::remove_dir_all(fx.dir.join("apps/gc")).unwrap();
    assert!(gone_within(pid, 30), "the grandchild outlived the unit");
}

fn pid_file(fx: &Fx, app: &str, f: &str) -> Option<i32> {
    std::fs::read_to_string(fx.dir.join("state/apps-data").join(app).join(f)).ok()?.trim().parse().ok()
}

/// Re-check 8: a command that exits by itself leaves nothing behind.
#[test]
fn children_of_a_command_that_exits_by_itself_are_ended() {
    let fx = Fx::new("exitkids", |apps, _| {
        app_in(apps, "", "ex", "command = \"sh ex.sh\"\nrun = \"always\"\n", &[("ex.sh", "sleep 611 &\necho $! > \"$JOB_APP_STATE/k.pid\"\nexit 0\n")]);
    });
    let pid = fx.wait("the child exists", 20, || pid_file(&fx, "ex", "k.pid"));
    assert!(gone_within(pid, 15), "the child of a command that exited stayed");
}

/// Re-check 9: a child that left the process group with setsid is ended with the app and with the server.
// Linux only: needs the subreaper or systemd (README apps, macOS limits)
#[cfg(target_os = "linux")]
#[test]
fn a_setsid_child_ends_with_the_app_and_with_the_server() {
    let mut fx = Fx::new("setsid", |apps, _| {
        for n in ["sa", "sb"] {
            app_in(apps, "", n, "command = \"sh sd.sh\"\nrun = \"always\"\n", &[("sd.sh", "setsid sleep 622 &\necho $! > \"$JOB_APP_STATE/k.pid\"\nwait\n")]);
        }
    });
    let a = fx.wait("child a", 20, || pid_file(&fx, "sa", "k.pid"));
    let b = fx.wait("child b", 20, || pid_file(&fx, "sb", "k.pid"));
    assert!(alive(a) && alive(b));
    std::fs::remove_dir_all(fx.dir.join("apps/sa")).unwrap();
    assert!(gone_within(a, 20), "the setsid child outlived its app");
    fx.server.kill().unwrap();
    fx.server.wait().unwrap();
    assert!(gone_within(b, 20), "the setsid child outlived the server");
}

/// Re-check 10: a page token is bound to its own folder: the token a project page holds never opens a system app's API of the same name.
#[test]
fn a_project_pages_token_never_opens_a_system_apps_api() {
    let fx = Fx::new("tokbind", |apps, code| {
        copy_sample(&apps.join("tok"), free_port(), "always");
        let toml = std::fs::read_to_string(apps.join("tok/app.toml")).unwrap();
        std::fs::write(apps.join("tok/app.toml.good"), &toml).unwrap();
        std::fs::write(apps.join("tok/app.toml"), format!("{toml}bogus = 1\n")).unwrap(); // broken: the name looks free
        app_in(code, "proj", "tok", "page = \"i.html\"\n", &[("i.html", "<title>p</title>")]);
    });
    let (_, _, page) = fx.get("/apps/tok/");
    assert!(page.contains("<title>p</title>"), "the project page answers while the system app is broken");
    let at = page.find("T=\"").expect("the page holds its token") + 3;
    let token = page[at..at + 32].to_string();
    let apps = fx.dir.join("apps/tok");
    std::fs::rename(apps.join("app.toml.good"), apps.join("app.toml")).unwrap(); // repaired: the system app owns the name again
    fx.wait("the system app answers", 20, || (fx.req("GET", "/apps/tok/api/ping", &[], "").0 == 200).then_some(()));
    let (c, _, b) = fx.req("POST", "/apps/tok/api/do", &[("Origin", "null"), ("X-App-Token", &token), ("Content-Type", "application/json")], "{}");
    assert_eq!(c, 403, "{b}");
}

/// Re-check 11: install works from a folder that is also a project app of the same name (the repo's apps/voice).
#[test]
fn install_works_from_a_folder_that_is_also_a_project_app() {
    let fx = Fx::new("installrepo", |_, code| {
        app_in(code, "proj", "voicey", "page = \"i.html\"\n", &[("i.html", "x")]);
    });
    let src = fx.dir.join("Code/proj/apps/voicey");
    let (ok, out, err) = fx.job(&["app", "install", src.to_str().unwrap()]);
    assert!(ok, "{out}{err}");
    assert!(fx.dir.join("apps/voicey/app.toml").is_file());
}

/// Re-check 12, systemd back-end (test units only, `jobrs-test-app-*`): a killed server takes its units with it (the supervisor in each unit watches the server).
// Linux only: needs the subreaper or systemd (README apps, macOS limits)
#[cfg(target_os = "linux")]
#[test]
fn a_killed_server_takes_its_systemd_units_with_it() {
    let mut fx = Fx::with_backend("units_left", "systemd", |apps, _| grandchild_app(apps));
    let unit = format!("{}gc.service", job::web::apps::run::unit_prefix(&fx.dir.join("state/apps")).replace("jobapp-", "jobrs-test-app-"));
    assert!(unit.starts_with("jobrs-test-app-"), "test units only: {unit}");
    let active = |u: &str| job::core::userbus::command("systemctl").args(["--user", "is-active", "--quiet", u]).status().unwrap().success();
    fx.wait("the unit runs", 30, || active(&unit).then_some(()));
    let pid = fx.wait("the grandchild runs", 30, || gc_pid(&fx));
    fx.server.kill().unwrap();
    fx.server.wait().unwrap();
    let ended = (0..40).any(|_| {
        std::thread::sleep(Duration::from_millis(500));
        !active(&unit)
    });
    // clean up first: these are this test's own units
    let _ = job::core::userbus::command("systemctl").args(["--user", "stop", &unit]).status();
    assert!(ended, "the unit outlived its killed server");
    assert!(gone_within(pid, 15), "the grandchild outlived the unit");
}

/// Re-check 13: a half-copied app is never visible under its final name (the copy goes into a dot folder and is renamed into place).
#[test]
fn install_never_shows_a_half_copied_app_under_its_name() {
    let fx = Fx::new("halfcopy", |_, _| {});
    let src = fx.dir.join("halfcopy");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("app.toml"), "page = \"i.html\"\n").unwrap();
    std::fs::write(src.join("i.html"), "x").unwrap();
    for n in 0..4000 {
        std::fs::write(src.join(format!("f{n}.txt")), "x").unwrap();
    }
    std::os::unix::fs::symlink("/etc/hostname", src.join("zlink")).unwrap(); // the copy refuses a link: the install fails
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (s2, st2, final_dir) = (seen.clone(), stop.clone(), fx.dir.join("apps/halfcopy"));
    let watcher = std::thread::spawn(move || {
        while !st2.load(std::sync::atomic::Ordering::SeqCst) {
            if final_dir.exists() {
                s2.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    });
    let (ok, out, err) = fx.job(&["app", "install", src.to_str().unwrap()]);
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    watcher.join().unwrap();
    assert!(!ok, "the link must fail the install: {out}{err}");
    assert!(!seen.load(std::sync::atomic::Ordering::SeqCst), "the half-made copy was visible under apps/halfcopy");
    assert!(!fx.dir.join("apps/halfcopy").exists());
}

/// Re-check 14: only plain ASCII words; the printed command quotes each word and names the program's full path.
#[test]
fn command_words_are_plain_ascii_and_install_prints_them_quoted_with_the_program_path() {
    let fx = Fx::new("words", |apps, _| {
        app_in(apps, "", "zw", "command = [\"python3\", \"run.py\\u200b\"]\nrun = \"always\"\n", &[("run.py", "1")]);
        app_in(apps, "", "rlo", "command = [\"python3\", \"run\\u202e.py\"]\nrun = \"always\"\n", &[("run.py", "1")]);
        app_in(apps, "", "acc", "command = [\"python3\", \"rün.py\"]\nrun = \"always\"\n", &[("run.py", "1")]);
    });
    for n in ["zw", "rlo", "acc"] {
        assert!(fx.tile(n)["error"].as_str().is_some_and(|e| e.contains("plain ASCII")), "{n}: {}", fx.tile(n));
    }
    let src = fx.dir.join("okapp");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("app.toml"), "command = \"python3 server.py\"\nrun = \"always\"\n").unwrap();
    std::fs::write(src.join("server.py"), "1").unwrap();
    let (ok, out, err) = fx.job(&["app", "install", src.to_str().unwrap()]);
    assert!(ok, "{out}{err}");
    let line = out.lines().find(|l| l.starts_with("command:")).expect("a command line");
    assert!(line.contains("\"server.py\"") && line.starts_with("command: \"/") && line.contains("python3"), "{line}");
}

/// Re-check 15: a posix command ends when its supervisor is SIGKILLed (the command has its own parent-death signal).
// Linux only: macOS gives the command no parent-death signal (plan/specs/apps_core.md, README apps)
#[cfg(target_os = "linux")]
#[test]
fn a_posix_command_ends_when_its_supervisor_is_killed() {
    let fx = Fx::new("supkill", |apps, _| {
        app_in(apps, "", "sk", "command = \"sh sl.sh\"\nrun = \"always\"\n", &[("sl.sh", "echo $$ > \"$JOB_APP_STATE/c.pid\"\nexec sleep 600\n")]);
    });
    let pid = fx.wait("the command runs", 20, || pid_file(&fx, "sk", "c.pid"));
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let ppid: i32 = stat[stat.rfind(')').unwrap() + 1..].split_whitespace().nth(1).unwrap().parse().unwrap();
    unsafe { libc::kill(ppid, libc::SIGKILL) };
    assert!(gone_within(pid, 10), "the command outlived its killed supervisor");
}

/// Re-check 16: a fork-and-exit hopper in the command's group is ended when the command exits.
// Linux only: reads the working folder of every process from /proc
#[cfg(target_os = "linux")]
#[test]
fn a_hopper_that_ignores_term_is_ended_when_its_command_exits() {
    let fx = Fx::new("hopper", |apps, _| {
        app_in(apps, "", "hop", "command = \"sh hop.sh\"\nrun = \"always\"\n", &[("hop.sh", "( trap '' TERM; while :; do sh -c 'sleep 700 & echo $! > \"$JOB_APP_STATE/h.pid\"; exit'; sleep 0.02; done ) &\nsleep 1\nexit 0\n")]);
    });
    fx.wait("a hop happened", 20, || pid_file(&fx, "hop", "h.pid"));
    std::thread::sleep(Duration::from_secs(8));
    let left = std::fs::read_dir("/proc").unwrap().flatten().filter(|e| e.file_name().to_string_lossy().parse::<i32>().is_ok()).filter(|e| std::fs::read_link(e.path().join("cwd")).is_ok_and(|c| c.starts_with(fx.dir.join("apps/hop")))).count();
    assert_eq!(left, 0, "{left} process(es) of the hopper still run in the app folder");
}

/// Voice and push are installed from the repo's folders, which are also project apps, and a clone or worktree of the repo holds them too:
/// no warning tile for a project folder with the same content as the installed app.
#[test]
fn a_project_folder_that_is_the_install_source_shows_no_tile_unless_it_changed() {
    let fx = Fx::new("srcdup", |_, code| {
        app_in(code, "proj", "dup", "page = \"i.html\"\n", &[("i.html", "one")]);
        app_in(code, "proj", "other", "page = \"i.html\"\n", &[("i.html", "x")]);
    });
    let src = fx.dir.join("Code/proj/apps/dup");
    let (ok, out, err) = fx.job(&["app", "install", src.to_str().unwrap()]);
    assert!(ok, "{out}{err}");
    let names = |fx: &Fx| -> Vec<(String, bool)> { fx.json("/api/apps").as_array().unwrap().iter().map(|t| (t["slug"].as_str().unwrap().to_string(), t["error"].is_string())).collect() };
    fx.wait("the installed app shows", 10, || names(&fx).iter().any(|t| t.0 == "dup").then_some(()));
    let n = names(&fx);
    assert_eq!(n.iter().filter(|t| t.0.starts_with("dup")).count(), 1, "one tile for dup, no warning: {n:?}");
    assert!(n.contains(&("dup".to_string(), false)));
    // an identical copy in another project (a clone or worktree of the source repo) is the same app: still one tile
    std::fs::create_dir_all(fx.dir.join("Code/proj-wt/apps/dup")).unwrap();
    std::fs::write(fx.dir.join("Code/proj-wt/apps/dup/app.toml"), "page = \"i.html\"\n").unwrap();
    std::fs::write(fx.dir.join("Code/proj-wt/apps/dup/i.html"), "one").unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let n = names(&fx);
    assert_eq!(n.iter().filter(|t| t.0.starts_with("dup")).count(), 1, "the copy makes no tile: {n:?}");
    std::fs::remove_dir_all(fx.dir.join("Code/proj-wt")).unwrap();
    // the source changes after the install: now a real collision
    std::fs::write(src.join("i.html"), "two").unwrap();
    fx.wait("the warning appears", 10, || names(&fx).iter().any(|t| t.0.starts_with("dup-error") && t.1).then_some(()));
    // another folder of a taken name is a collision as before
    std::fs::create_dir_all(fx.dir.join("Code/proj2/apps/other")).unwrap();
    std::fs::write(fx.dir.join("Code/proj2/apps/other/app.toml"), "page = \"i.html\"\n").unwrap();
    std::fs::write(fx.dir.join("Code/proj2/apps/other/i.html"), "y").unwrap();
    fx.wait("the other collision warns", 10, || fx.json("/api/apps").as_array().unwrap().iter().any(|t| t["error"].as_str().is_some_and(|e| e.contains("also used by"))).then_some(()));
}
