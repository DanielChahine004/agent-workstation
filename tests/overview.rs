//! A project's `plan/overview.html`: the flag the page shows its button from, the sandbox headers it is served under, and every
//! refusal. The file is other sessions' output: this route is security code.
//!
//! Safety: the port is chosen by the system (never 8765); state, projects and backups are under the crate's target folder.

mod common;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CSP: &str = "sandbox; default-src 'none'; img-src data:; style-src 'unsafe-inline'; frame-ancestors 'self'";
const PAGE: &str = "<!doctype html><title>Made up</title><p>made-up overview</p>\n";

struct Fx {
    server: Child,
    port: u16,
    dir: common::Tmp,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

impl Fx {
    fn new(name: &str) -> Fx {
        let dir = common::tmp(format!("overview/{name}"));
        std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
        let a = dir.join("code/alpha");
        std::fs::create_dir_all(a.join("plan")).unwrap();
        std::fs::write(a.join("correspondence.md"), "# Alpha\n").unwrap();
        let mut server = common::job(&dir)
            .args(["serve", "--port", "0"])
            .envs([("JOBS_STATE", dir.join("state")), ("JOB_CONFIG", dir.join("config.toml")), ("JOB_PROJECT_ROOTS", dir.join("code")), ("JOBS_OPT", dir.join("opt")), ("JOB_BACKUPS", dir.join("backups"))])
            .env("JOBRS_TEST_UNITS", "1")
            .env_remove("JOBS_WIN_CODE")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, dir }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("code/alpha/plan/overview.html")
    }

    fn raw(&self, path: &str, host: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let host = if host.is_empty() { format!("127.0.0.1:{}", self.port) } else { host.to_string() };
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let at = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("a response with headers");
        let head = String::from_utf8_lossy(&raw[..at]).into_owned();
        let mut lines = head.split("\r\n");
        let code = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let hs = lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_lowercase(), v.to_string())).collect();
        (code, hs, raw[at + 4..].to_vec())
    }

    fn text(&self, path: &str) -> (u16, String) {
        let (c, _, b) = self.raw(path, "");
        (c, String::from_utf8_lossy(&b).into_owned())
    }

    fn json(&self, path: &str) -> Value {
        let (c, b) = self.text(path);
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    }
}

const URL: &str = "/api/plan-doc/alpha/overview";

fn put(p: &Path, body: &[u8]) {
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn the_project_page_data_says_whether_the_overview_exists_and_when_it_changed() {
    let fx = Fx::new("flag");
    assert!(fx.json("/api/project-page?project=alpha").get("overview").is_none());
    let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    put(&fx.file(), PAGE.as_bytes());
    let t = fx.json("/api/project-page?project=alpha")["overview"]["t"].as_f64().expect("the modified time");
    assert!((t - before).abs() < 5.0, "{t} {before}");
    std::fs::remove_file(fx.file()).unwrap();
    assert!(fx.json("/api/project-page?project=alpha").get("overview").is_none());
}

#[test]
fn the_status_row_carries_the_flag_the_card_button_is_shown_from() {
    if common::skip_without_systemd("the_status_row_carries_the_flag_the_card_button_is_shown_from") {
        return;
    }
    let fx = Fx::new("row");
    let until = |what: &str, f: &dyn Fn(&Value) -> bool| {
        let t0 = Instant::now();
        loop {
            let s = fx.json("/api/status");
            if f(&s["plan_docs"][0]) {
                return;
            }
            assert!(t0.elapsed() < Duration::from_secs(40), "never saw {what}: {}", s["plan_docs"]);
            std::thread::sleep(Duration::from_millis(300));
        }
    };
    until("a row without the flag", &|r| r["name"] == "alpha" && r.get("overview").is_none());
    put(&fx.file(), PAGE.as_bytes());
    until("the flag", &|r| r["overview"]["t"].is_f64());
    std::fs::remove_file(fx.file()).unwrap();
    until("no flag", &|r| r["name"] == "alpha" && r.get("overview").is_none());
}

#[test]
fn the_overview_is_served_sandboxed_with_no_script_and_no_web_load() {
    let fx = Fx::new("headers");
    put(&fx.file(), PAGE.as_bytes());
    let (c, h, b) = fx.raw(URL, "");
    assert_eq!((c, String::from_utf8_lossy(&b).into_owned()), (200, PAGE.to_string()));
    let hd = |k: &str| h.iter().filter(|(n, _)| n == k).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
    assert_eq!(hd("content-security-policy"), [CSP]);
    assert_eq!(hd("x-content-type-options"), ["nosniff"]);
    assert_eq!(hd("content-type"), ["text/html; charset=utf-8"]);
    assert_eq!(hd("cache-control"), ["private, no-store"]);
    assert_eq!(hd("cross-origin-resource-policy"), ["same-origin"]);
    assert_eq!(hd("referrer-policy"), ["no-referrer"]);
    assert_eq!(hd("x-frame-options"), ["SAMEORIGIN"]);
    // the same access rule as the other read routes: a foreign Host name is turned away
    let (c, _, b) = fx.raw(URL, "evil.example");
    assert!(c != 200 && !String::from_utf8_lossy(&b).contains("made-up overview"), "{c}");
}

#[test]
fn the_overview_refuses_links_oversize_and_unknown_projects_and_names_the_cause() {
    let fx = Fx::new("refuse");
    assert_eq!(fx.text(URL), (404, "This project has no plan/overview.html.".into()));
    assert_eq!(fx.text("/api/plan-doc/nope/overview"), (404, "There is no such project.".into()));
    assert_eq!(fx.text("/api/plan-doc/%2e%2e/overview").0, 404);
    let a = fx.dir.join("code/alpha");
    // a link, to a file inside the project and to one outside it
    put(&a.join("inside.html"), PAGE.as_bytes());
    put(&fx.dir.join("outside.html"), PAGE.as_bytes());
    for target in [a.join("inside.html"), fx.dir.join("outside.html")] {
        symlink(&target, fx.file()).unwrap();
        assert_eq!(fx.text(URL), (403, "plan/overview.html is a link; only a plain file is served.".into()), "{target:?}");
        std::fs::remove_file(fx.file()).unwrap();
    }
    // a hard link is a link too
    std::fs::hard_link(a.join("inside.html"), fx.file()).unwrap();
    assert_eq!(fx.text(URL), (403, "files with more than one link are never given out.".into()));
    std::fs::remove_file(fx.file()).unwrap();
    // the size limit: 5,000,000 bytes pass, one more does not
    put(&fx.file(), &vec![b'a'; 5_000_000]);
    assert_eq!(fx.raw(URL, "").2.len(), 5_000_000);
    put(&fx.file(), &vec![b'a'; 5_000_001]);
    assert_eq!(fx.text(URL), (413, "plan/overview.html is 5000001 bytes; the dashboard shows at most 5000000 bytes.".into()));
    std::fs::remove_file(fx.file()).unwrap();
    // plan/ itself a link that leads out of the project
    std::fs::remove_dir(a.join("plan")).unwrap();
    std::fs::create_dir_all(fx.dir.join("elsewhere")).unwrap();
    put(&fx.dir.join("elsewhere/overview.html"), PAGE.as_bytes());
    symlink(fx.dir.join("elsewhere"), a.join("plan")).unwrap();
    assert_eq!(fx.text(URL), (403, "plan is a link; only a plain folder is served from.".into()));
    assert!(!fx.text(URL).1.contains(fx.dir.to_str().unwrap()));
}
