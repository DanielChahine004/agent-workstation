//! `job serve --shadow`: the preview server reads a state folder and changes nothing.
//!
//! Safety (live PC): the state is a scratch copy under the crate's target folder, the port is chosen by the system, units would be
//! named `jobrs-test-`. The in-process tests set the process-wide shadow flag, which cannot be cleared: they only use `std::fs`
//! to build fixtures, never the `state` writers.

mod common;
use job::core::config::Config;
use job::core::record::JobRecord;
use job::core::state::{self, Mode};
use job::core::Error;
use job::run::backend::{Backend, LaunchError};
use job::run::systemd::Systemd;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

const HELD: &str = "0101-000001-aaaa";
const RUNNING: &str = "0101-000002-bbbb";
const DONE: &str = "0101-000003-cccc";

fn scratch(name: &str) -> common::Tmp {
    let d = common::tmp(format!("shadow_serve/{name}"));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A state folder as the Python tool leaves it: a held, a running (unit gone, so a normal server would mark it lost and note
/// its quiet log) and a done job, a log, an env file, the auto-held switch.
fn fixture(state: &Path) {
    for d in ["jobs", "logs", "env"] {
        std::fs::create_dir_all(state.join(d)).unwrap();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let rec = |id: &str, extra: &str| {
        format!(
            r#"{{"id":"{id}","name":"n{id}","project":"p","by":"s","why":"fixture","cmd":"true","cwd":"/tmp","gpu":false,"threads":2,"nice":0,"session":"s1","submitted":{},"log":"{}/logs/{id}.log","slice":"jobs-p.slice",{extra}}}"#,
            now - 4000.0,
            state.display()
        )
    };
    let files = [
        (HELD, rec(HELD, r#""state":"held""#)),
        (RUNNING, rec(RUNNING, &format!(r#""state":"running","started":{},"unit_prefix":"jobrs-test-","cgroup":"/gone.slice/jobrs-test-x.service""#, now - 3600.0))),
        (DONE, rec(DONE, &format!(r#""state":"done","exit":0,"ended":{},"started":{}"#, now - 100.0, now - 200.0))),
    ];
    for (id, text) in files {
        std::fs::write(state.join("jobs").join(format!("{id}.json")), text).unwrap();
        std::fs::write(state.join("logs").join(format!("{id}.log")), "starting\nno progress here\n").unwrap();
    }
    std::fs::write(state.join("env").join(format!("{HELD}.json")), "{}").unwrap();
    std::fs::write(state.join("auto_held.json"), r#"{"on":true,"by":"fixture","t":1.0}"#).unwrap();
}

/// Every file under `dir`: relative path -> bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, d: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.insert(p.strip_prefix(root).unwrap().display().to_string(), std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Units whose names start with the test prefix (any state).
fn test_units() -> String {
    let o = job::core::userbus::command("systemctl").args(["--user", "list-units", "jobrs-test-*", "--all", "--plain", "--no-legend"]).output().expect("systemctl runs");
    assert!(o.status.success(), "systemctl list-units: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

struct Server {
    child: Child,
    port: u16,
    stderr_path: PathBuf,
}

impl Server {
    fn start(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Server {
        let stderr_path = dir.join("server.err");
        let mut c = common::job(dir);
        c.args(["serve", "--port", "0"]).args(args);
        c.env("JOBS_STATE", dir.join("state")).env("JOB_CONFIG", dir.join("config.toml")).env("JOBRS_TEST_UNITS", "1").env("JOB_BACKUPS", dir.join("backups"));
        c.envs(extra_env.iter().copied());
        let mut child = c.stdout(Stdio::piped()).stderr(std::fs::File::create(&stderr_path).unwrap()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}; stderr: {}", std::fs::read_to_string(&stderr_path).unwrap_or_default()));
        assert!(![8765, 8766, 8767, 8790].contains(&port), "never a live port");
        Server { child, port, stderr_path }
    }

    /// `(status, headers+body text, body bytes)`.
    fn http(&self, method: &str, path: &str, body: &str) -> (u16, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", self.port, body.len());
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let at = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a response with headers");
        let head = String::from_utf8_lossy(&raw[..at]).into_owned();
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), raw[at + 4..].to_vec())
    }

    fn text(&self, path: &str) -> String {
        let (code, body) = self.http("GET", path, "");
        assert_eq!(code, 200, "GET {path}");
        String::from_utf8(body).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// glibc arena heaps of process `pid`: runs of adjacent unnamed mappings that start on a 64 MB boundary and add up to 64 MB.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn arena_heaps(pid: u32) -> usize {
    const HEAP: u64 = 64 << 20;
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let unnamed: Vec<(u64, u64)> = maps
        .lines()
        .filter(|l| l.split_whitespace().count() == 5)
        .map(|l| {
            let (a, b) = l.split_whitespace().next().unwrap().split_once('-').unwrap();
            (u64::from_str_radix(a, 16).unwrap(), u64::from_str_radix(b, 16).unwrap())
        })
        .collect();
    (0..unnamed.len())
        .filter(|&i| {
            let (start, mut end) = unnamed[i];
            let mut j = i + 1;
            while end - start < HEAP && j < unnamed.len() && unnamed[j].0 == end {
                end = unnamed[j].1;
                j += 1;
            }
            start % HEAP == 0 && end - start == HEAP
        })
        .count()
}

/// Every connection has its own thread; without the cap glibc gives each one an arena of its own.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn connections_held_at_once_share_a_few_malloc_arenas() {
    const HELD_OPEN: usize = 32;
    let dir = scratch("arenas");
    fixture(&dir.join("state"));
    let srv = Server::start(&dir, &["--shadow"], &[]);
    let held: Vec<TcpStream> = (0..HELD_OPEN)
        .map(|_| {
            let mut s = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
            s.write_all(b"G").unwrap(); // a request begun and not finished: the thread stays, its read buffer allocated
            s
        })
        .collect();
    let threads = || {
        let status = std::fs::read_to_string(format!("/proc/{}/status", srv.child.id())).unwrap();
        status.lines().find_map(|l| l.strip_prefix("Threads:")).unwrap().trim().parse::<usize>().unwrap()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while threads() <= HELD_OPEN {
        assert!(std::time::Instant::now() < deadline, "only {} threads for {HELD_OPEN} connections", threads());
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let heaps = arena_heaps(srv.child.id());
    drop(held);
    // the cap of 4 counts the main arena, which is the [heap] mapping and not one of these
    assert!(heaps <= 3, "{heaps} malloc arena heaps for {HELD_OPEN} connections");
}

#[test]
fn the_preview_server_answers_every_route_and_changes_nothing() {
    if common::skip_without_systemd("the_preview_server_answers_every_route_and_changes_nothing") {
        return;
    }
    let dir = scratch("serve");
    fixture(&dir.join("state"));
    let before = snapshot(&dir.join("state"));
    let srv = Server::start(&dir, &["--shadow"], &[]);

    // GET: every kept route
    let gets = [
        "/".to_string(),
        "/index.html".into(),
        "/manifest.webmanifest".into(),
        "/map.js".into(),
        "/api/status".into(),
        "/api/status?since=1&have=x&shave=y".into(),
        format!("/api/log/{RUNNING}?n=5"),
        // the quiet running job would get its news line written by a normal server
        "/api/job-news?session=s1&since=0".into(),
        // the page token for Go and New: kept in memory, nothing written
        "/api/nudge-template".into(),
        "/api/session-go".into(),
        "/icon-192.png".into(),
        "/icon-512.png".into(),
        "/icon-maskable-512.png".into(),
    ];
    for g in &gets {
        let (code, _) = srv.http("GET", g, "");
        assert_eq!(code, 200, "GET {g}");
    }
    // stage 5: the docs, upstream, gauges and storage routes read what is there (some answer 404 or an error text for a state folder
    // that holds none of their files, which is still an answer); reading them writes nothing
    for (g, want) in [
        ("/api/chat?thread=all&since=0", 200),
        ("/api/bugs", 200),
        ("/api/exp-build", 200),
        ("/api/usage", 200),
        ("/api/tokens", 200),
        ("/api/usage-breakdown", 200),
        ("/api/workspaces", 200),
        ("/api/disk-tree?d=C:", 404),
        ("/api/project-page?project=nope", 404),
        ("/api/plan-doc/nope/file?path=correspondence.md", 404),
    ] {
        let (code, _) = srv.http("GET", g, "");
        assert_eq!(code, want, "GET {g}");
    }
    let news: serde_json::Value = serde_json::from_str(&srv.text("/api/job-news?session=s1&since=0")).unwrap();
    assert!(news["jobs"].as_array().unwrap().iter().any(|j| j["id"] == RUNNING), "job-news answers normally: {news}");
    let status: serde_json::Value = serde_json::from_str(&srv.text("/api/status")).unwrap();
    let running = status["jobs"].as_array().unwrap().iter().find(|j| j["id"] == RUNNING).expect("the running job shows");
    assert_eq!(running["state"], "running", "the preview marks no job lost");
    assert_eq!(status["auto_held"]["on"], true, "the auto_held block still shows");

    // POST: every action route, and routes that do not exist
    let id = |a: &str| format!("/api/{a}/{HELD}");
    let mut posts: Vec<(String, &str)> = ["start", "stop", "pause", "resume", "again", "hold-ok", "needs-ok"].iter().flat_map(|a| [(id(a), ""), (format!("/api/{a}/{RUNNING}"), ""), (format!("/api/{a}/0101-999999-ffff"), "")]).collect();
    for b in [r#"{"on":true}"#, r#"{"on":false}"#, r#"{"rush":true}"#, r#"{"rush":false}"#, "not json", ""] {
        posts.push(("/api/auto-held".into(), b));
    }
    // stage 4: the away switch, the nudge and chat reply, the hook endpoint, opening a link, and the Go card's three routes
    for p in ["/api/away", "/api/nudge", "/api/say", "/api/agent-event", "/api/open-session/s1", "/api/session/go", "/api/session/new", "/api/session/dismiss", "/api/memguard", "/api/anything", "/"] {
        posts.push((p.into(), "{}"));
    }
    // stage 5: the Done and Seen taps, the checklist run, the PR Seen tap, the upstream check and Tell, the sign-in, the drive rescan
    for p in ["/api/waiting/0123456789ab/done", "/api/plan-doc/alpha/seen", "/api/projects/alpha/run", "/api/pr-seen", "/api/upstream/check", "/api/upstream/tell", "/api/upstream/0123456789ab/seen", "/api/cli-auth/start", "/api/cli-auth/code", "/api/du/rescan", "/api/du/rescan?d=C:"] {
        posts.push((p.into(), "{}"));
    }
    posts.push(("/api/pr-seen".into(), r#"{"repo":"o/r","number":1}"#));
    posts.push(("/api/upstream/tell".into(), r#"{"token":"t"}"#));
    posts.push(("/api/cli-auth/code".into(), r#"{"code":"made-up-code-1234"}"#));
    posts.push(("/api/session/go".into(), r#"{"id":"abcd1234","shown":"x"}"#));
    posts.push(("/api/session/new".into(), r#"{"place":"wsl","dir":"/tmp","model":"claude-opus-5-5"}"#));
    posts.push(("/api/nudge".into(), r#"{"message":"hello","token":"t"}"#));
    posts.push(("/api/say".into(), r#"{"session":"a","message":"hello","token":"t"}"#));
    posts.push(("/api/away".into(), r#"{"on":true,"return":"2099-01-01 00:00"}"#));
    for (p, b) in &posts {
        let (code, body) = srv.http("POST", p, b);
        assert_eq!(code, 403, "POST {p} {b:?}");
        assert_eq!(String::from_utf8_lossy(&body), "preview: read only", "POST {p}");
    }

    // let the sampler and the timers have their turns, then compare
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(snapshot(&dir.join("state")), before, "the state folder changed (see {})", srv.stderr_path.display());
    // other sessions run `jobrs-test-` units too: look only for units of this fixture's jobs
    let mine: Vec<String> = test_units().lines().filter(|l| [HELD, RUNNING, DONE].iter().any(|id| l.contains(id))).map(String::from).collect();
    assert!(mine.is_empty(), "a unit of a fixture job exists: {mine:?}");
}

#[test]
fn the_memory_guard_refuses_to_run_in_shadow_mode() {
    let dir = scratch("memguard");
    fixture(&dir.join("state"));
    let before = snapshot(&dir.join("state"));
    let o = common::job(&dir)
        .arg("memguard")
        .env("JOB_SHADOW", "1")
        .env("JOBS_STATE", dir.join("state"))
        .env("JOB_CONFIG", dir.join("config.toml"))
        .env("JOBRS_TEST_UNITS", "1")
        .output()
        .expect("run job memguard");
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("refused in shadow mode"), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(snapshot(&dir.join("state")), before);
}

#[test]
fn the_preview_is_labelled_and_installs_as_its_own_app() {
    if common::skip_without_systemd("the_preview_is_labelled_and_installs_as_its_own_app") {
        return;
    }
    let dir = scratch("label");
    fixture(&dir.join("state"));
    let srv = Server::start(&dir, &[], &[("JOB_SHADOW", "1")]); // the environment switch
    let page = srv.text("/");
    assert!(page.contains("Rust preview: read only, not the real dashboard"), "banner");
    assert!(page.contains("position:fixed"), "the banner is fixed");
    assert!(page.contains("<title>Preview \u{b7} Workstation Jobs</title>"), "title prefix");
    let m: serde_json::Value = serde_json::from_str(&srv.text("/manifest.webmanifest")).unwrap();
    assert_eq!(m["name"], "Workstation (Rust preview)");
    assert_eq!(m["short_name"], "Workstation (Rust preview)");
    let (_, icon) = srv.http("GET", "/icon-192.png", "");
    assert_eq!(icon, std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons/preview-192.png")).unwrap());
    assert_ne!(icon, std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons/icon-192.png")).unwrap());
}

#[test]
fn without_shadow_the_page_is_the_real_one() {
    if common::skip_without_systemd("without_shadow_the_page_is_the_real_one") {
        return;
    }
    let dir = scratch("real");
    fixture(&dir.join("state"));
    let srv = Server::start(&dir, &[], &[]);
    assert!(!srv.text("/").contains("Rust preview"));
    let m: serde_json::Value = serde_json::from_str(&srv.text("/manifest.webmanifest")).unwrap();
    assert_eq!(m["name"], "Workstation");
}

/// In-process: the process-wide flag is set here and stays set, so this test is the only one that sets it.
#[test]
fn in_shadow_a_planted_write_and_every_unit_action_of_the_back_end_are_refused() {
    let dir = scratch("inproc");
    fixture(&dir.join("state"));
    let before = snapshot(&dir);
    let env = |n: &str| match n {
        "HOME" => Some(dir.display().to_string()),
        "JOBS_STATE" => Some(dir.join("state").display().to_string()),
        _ => None,
    };
    let cfg = Config::parse(None, "test", &env).unwrap();
    let be = Systemd::new(cfg, dir.join("config.toml"), PathBuf::from("/x/job"), "jobrs-test-", "jobrs.slice");
    let rec = JobRecord::parse(&std::fs::read_to_string(dir.join("state/jobs").join(format!("{HELD}.json"))).unwrap()).unwrap();

    state::set_shadow();

    // the planted write
    let planted = dir.join("state").join("planted.json");
    assert!(matches!(state::write_atomic(&planted, b"x", Mode::Default), Err(Error::Shadow { .. })));
    assert!(!planted.exists());
    // the back-end refuses by itself, whatever the caller checked
    assert!(matches!(be.launch(&rec), Err(LaunchError::Other(Error::Shadow { .. }))), "launch");
    for (name, r) in [("stop", be.stop(RUNNING, Duration::from_secs(1))), ("freeze", be.freeze(RUNNING)), ("thaw", be.thaw(RUNNING))] {
        match r {
            Err(Error::Shadow { op, .. }) => assert_eq!(op, name),
            other => panic!("{name}: expected a shadow refusal, got {other:?}"),
        }
    }
    assert_eq!(snapshot(&dir), before);
}
