//! End to end: `job serve` on an ephemeral port with a scratch state folder, a held job started through `POST /api/start/<id>`.
//!
//! Safety (live PC, Python's dashboard on port 8765): the port is chosen by the system; the state folder is under the crate's
//! target folder; the job runs in a `jobrs-test-` unit in `jobrs-test.slice` with `MemoryMax=256M` (`JOBRS_TEST_UNITS=1`); the
//! test stops only the job it made.

mod common;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Fx {
    server: Child,
    port: u16,
    env: Vec<(String, String)>,
    jobs: Vec<String>,
    dir: common::Tmp,
    /// Other test folders the server uses (its HOME, a stand-in tool): they last as long as it does.
    extra: Vec<common::Tmp>,
}

impl Fx {
    fn new(name: &str) -> Fx {
        Fx::with_state(name, |_| {})
    }

    /// `before` may put files in the state folder before the server starts.
    fn with_state(name: &str, before: impl FnOnce(&std::path::Path)) -> Fx {
        Fx::with_env(name, before, &[])
    }

    /// `extra` replaces or adds environment variables of the server.
    fn with_env(name: &str, before: impl FnOnce(&std::path::Path), extra: &[(&str, &str)]) -> Fx {
        let dir = common::tmp(format!("web/{name}"));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        before(&dir.join("state"));
        let env: Vec<(String, String)> = vec![
            ("JOBS_STATE".into(), dir.join("state").display().to_string()),
            ("JOB_CONFIG".into(), dir.join("config.toml").display().to_string()), // not written: defaults
            ("JOBRS_TEST_UNITS".into(), "1".into()),
            ("JOB_BACKUPS".into(), dir.join("backups").display().to_string()),
        ];
        let mut env = env;
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let mut server = common::job(&dir)
            .args(["serve", "--port", "0"])
            .envs(env.clone())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, env, jobs: vec![], dir, extra: vec![] }
    }

    fn job(&self, args: &[&str]) -> String {
        let o = common::job(&self.dir).args(args).envs(self.env.clone()).output().expect("run job");
        assert!(o.status.success(), "job {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// `(status, body)` of one request with `Connection: close`.
    fn http(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: 0\r\n");
        if !headers.iter().any(|(k, _)| *k == "Host") {
            req += &format!("Host: 127.0.0.1:{}\r\n", self.port);
        }
        for (k, v) in headers {
            req += &format!("{k}: {v}\r\n");
        }
        s.write_all((req + "\r\n").as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
    }

    fn post_json(&self, path: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let req = format!("POST {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", self.port, body.len());
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
    }

    fn status(&self) -> Value {
        let (code, body) = self.http("GET", "/api/status", &[]);
        assert_eq!(code, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    fn job_state(&self, id: &str) -> Option<String> {
        self.status()["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).map(|j| j["state"].as_str().unwrap().to_string())
    }

    fn wait_state(&self, id: &str, want: &str) {
        let t0 = Instant::now();
        loop {
            let got = self.job_state(id);
            if got.as_deref() == Some(want) {
                return;
            }
            assert!(t0.elapsed() < Duration::from_secs(40), "job {id} never reached {want}; it is {got:?}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        for id in &self.jobs {
            let _ = common::job(&self.dir).args(["stop", id]).envs(self.env.clone()).output();
        }
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

const PAGE: [(&str, &str); 1] = [("X-Requested-By", "jobs-dashboard")];

/// The counter hangs on the socket server, not on the router: a real request reaches the file, as its pattern alone.
#[test]
fn a_request_to_the_server_is_counted_under_its_pattern_alone() {
    let fx = Fx::new("usecount");
    let (code, body) = fx.http("POST", "/api/stop/1228-abc?x=secret", &PAGE);
    assert_eq!(code, 404, "{body}");
    let path = fx.dir.join("state/use_counts.json");
    let t0 = Instant::now();
    let text = loop {
        match std::fs::read_to_string(&path) {
            Ok(t) => break t,
            Err(e) => assert!(t0.elapsed() < Duration::from_secs(20), "no {}: {e}", path.display()),
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(text.contains("\"/api/stop/<job>\""), "{text}");
    assert!(!text.contains("1228-abc") && !text.contains("secret"), "{text}");
}

/// Raw bytes on the socket: what a client sends never reaches the file, and the request is answered.
#[test]
fn hostile_requests_to_the_server_leave_only_patterns_in_the_file() {
    let fx = Fx::new("usecount_hostile");
    let raw = |head: &[u8], body: &[u8]| {
        let mut s = TcpStream::connect(("127.0.0.1", fx.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(head).unwrap();
        // fallback: the server may close before it has taken a body it refuses
        let _ = s.write_all(body);
        let mut out = Vec::new();
        // fallback: a close with unread bytes resets the connection; what arrived is judged
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    };
    let host = format!("Host: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nConnection: close\r\n", fx.port);
    let get = |target: &[u8]| raw(&[b"GET ", target, b" HTTP/1.1\r\n", host.as_bytes(), b"\r\n"].concat(), b"");
    get(b"/secretz\xff\xfe\x80?k=secretz");
    get(format!("/api/stop/{}", "secretz".repeat(9000)).as_bytes());
    let post = |body: &[u8]| raw(format!("POST /api/use HTTP/1.1\r\n{host}Content-Length: {}\r\n\r\n", body.len()).as_bytes(), body);
    assert!(post(b"{\"name\": \"secretz\"}").starts_with("HTTP/1.1 400"));
    assert!(post(&vec![b's'; 5_000_000]).starts_with("HTTP/1.1 413"));
    assert!(post(b"{\"name\": \"tab:map\"}").starts_with("HTTP/1.1 200"));
    assert_eq!(fx.http("GET", "/sw.js", &[]).0, 200);
    let path = fx.dir.join("state/use_counts.json");
    let t0 = Instant::now();
    let text = loop {
        // fallback: not written yet reads as empty, and the loop waits
        let t = std::fs::read_to_string(&path).unwrap_or_default();
        if t.contains("page:tab:map") && t.contains("\"/sw.js\"") {
            break t;
        }
        assert!(t0.elapsed() < Duration::from_secs(100), "never written in full: {t}");
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(!text.contains("secretz"), "{text}");
    let saved: Value = serde_json::from_str(&text).unwrap();
    for keys in saved["days"].as_object().unwrap().values() {
        for k in keys.as_object().unwrap().keys() {
            assert!(["(no route)", "/api/use", "page:tab:map", "/sw.js", "/api/status"].contains(&k.as_str()), "{k}");
        }
    }
}

#[test]
fn a_held_job_started_by_post_runs_in_a_test_unit_and_shows_in_the_status() {
    if common::skip_without_systemd("a_held_job_started_by_post_runs_in_a_test_unit_and_shows_in_the_status") {
        return;
    }
    let mut fx = Fx::new("start");
    let out = fx.job(&["run", "--hold", "--why", "web end-to-end test of the Start button", "--step", "none", "--eta", "3m", "--by", "Rust web test", "--cwd", env!("CARGO_MANIFEST_DIR"), "--", "sleep", "120"]);
    let id = out.split_whitespace().next().unwrap().to_string();
    fx.jobs.push(id.clone());
    fx.wait_state(&id, "held"); // the sampler looks again as soon as the page asks
    // the page's rules: no custom header, no start; a foreign host, no start
    assert_eq!(fx.http("POST", &format!("/api/start/{id}"), &[]).0, 403);
    assert_eq!(fx.http("POST", &format!("/api/start/{id}"), &[("Host", "evil.example"), PAGE[0]]).0, 403);
    assert_eq!(fx.job_state(&id).as_deref(), Some("held"));
    let (code, body) = fx.http("POST", &format!("/api/start/{id}"), &PAGE);
    assert_eq!((code, body.as_str()), (200, format!("started {id}").as_str()));
    fx.wait_state(&id, "running");
    let unit = job::core::userbus::command("systemctl").args(["--user", "list-units", "--no-legend", "--plain", "jobrs-test-*"]).output().unwrap();
    assert!(String::from_utf8_lossy(&unit.stdout).contains(&format!("jobrs-test-{id}.service")), "no test unit for {id}");
    let job = fx.status()["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id.as_str()).cloned().unwrap();
    assert_eq!(job["unit_prefix"], "jobrs-test-");
    assert_eq!(job["slice"], "jobrs-test.slice");
    // stop it from the page
    let (code, body) = fx.http("POST", &format!("/api/stop/{id}"), &PAGE);
    assert_eq!((code, body.as_str()), (200, format!("stopping {id}").as_str()));
    fx.wait_state(&id, "stopped");
    assert_eq!(fx.http("POST", &format!("/api/stop/{id}"), &PAGE), (409, format!("{id} already finished")));
}

#[test]
fn the_page_and_its_guards() {
    if common::skip_without_systemd("the_page_and_its_guards") {
        return;
    }
    let fx = Fx::new("guards");
    let (code, body) = fx.http("GET", "/", &[]);
    assert_eq!(code, 200);
    assert!(body.starts_with("<!doctype html>"));
    assert_eq!(fx.http("GET", "/", &[("Host", "evil.example")]).0, 403);
    assert_eq!(fx.http("GET", "/manifest.webmanifest", &[("Host", "pc.tail1234.ts.net")]).0, 200);
    assert_eq!(fx.http("GET", "/nope", &[]), (404, "not found".to_string()));
    assert_eq!(fx.http("POST", "/api/nope", &PAGE), (404, "no such job".to_string()));
    // a bad body is refused before anything is written
    assert_eq!(fx.http("POST", "/api/auto-held", &PAGE).0, 400);
}

#[test]
fn the_idle_runner_starts_a_held_job_marked_auto_ok_when_start_now_is_pressed() {
    if common::skip_without_systemd("the_idle_runner_starts_a_held_job_marked_auto_ok_when_start_now_is_pressed") {
        return;
    }
    let mut fx = Fx::new("idle");
    let own = fx.job(&["run", "--hold", "--auto-ok", "--eta", "3m", "--why", "web end-to-end test of the idle runner", "--step", "none", "--by", "Rust web test", "--cwd", env!("CARGO_MANIFEST_DIR"), "--", "sleep", "120"]);
    let own = own.split_whitespace().next().unwrap().to_string();
    fx.jobs.push(own.clone());
    // a job that needs the user's OK is never started by the runner
    let ok = fx.job(&["run", "--hold", "--why", "web end-to-end test: needs the OK", "--step", "none", "--eta", "3m", "--by", "Rust web test", "--cwd", env!("CARGO_MANIFEST_DIR"), "--", "sleep", "120"]);
    let needs = ok.split_whitespace().next().unwrap().to_string();
    fx.jobs.push(needs.clone());
    fx.wait_state(&own, "held");
    // the switch is off: nothing starts, the block says so
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(fx.job_state(&own).as_deref(), Some("held"));
    assert_eq!(fx.status()["auto_held"]["reason"], "Off: held jobs only start when you press Start.");
    // "start now": the runner starts the eligible job at once, in a test unit, marked auto_started
    let (code, _) = fx.http("POST", "/api/auto-held", &PAGE); // an empty body is refused
    assert_eq!(code, 400);
    let body = r#"{"rush": true}"#;
    let (code, resp) = fx.post_json("/api/auto-held", body);
    assert_eq!(code, 200, "{resp}");
    fx.wait_state(&own, "running");
    let job = fx.status()["jobs"].as_array().unwrap().iter().find(|j| j["id"] == own.as_str()).cloned().unwrap();
    assert_eq!(job["auto_started"], true);
    assert_eq!(job["start_by"], "idle auto-start");
    assert_eq!(job["unit_prefix"], "jobrs-test-");
    // the one job that may not start by itself stays held, and the window ends because nothing eligible is left
    assert_eq!(fx.job_state(&needs).as_deref(), Some("held"));
    let t0 = Instant::now();
    while fx.status()["auto_held"]["rush"] == true {
        assert!(t0.elapsed() < Duration::from_secs(20), "the start-now window never ended");
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
fn the_nightly_backup_runs_late_when_it_was_missed_and_is_stamped() {
    if common::skip_without_systemd("the_nightly_backup_runs_late_when_it_was_missed_and_is_stamped") {
        return;
    }
    let fx = Fx::with_state("backup", |state| {
        std::fs::write(state.join("timers.json"), r#"{"backup": {"last": 1.0}}"#).unwrap(); // last ran in 1970
        std::fs::write(state.join("marker.json"), r#"{"x": 1}"#).unwrap();
    });
    let t0 = Instant::now();
    let archive = loop {
        let found = std::fs::read_dir(fx.dir.join("backups")).ok().and_then(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "gz")));
        if let Some(a) = found {
            break a;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "no backup archive appeared");
        std::thread::sleep(Duration::from_millis(300));
    };
    let list = Command::new("tar").args(["tzf"]).arg(&archive).output().unwrap();
    assert!(String::from_utf8_lossy(&list.stdout).lines().any(|l| l == "state/marker.json"), "{}", String::from_utf8_lossy(&list.stdout));
    let stamped: Value = serde_json::from_str(&std::fs::read_to_string(fx.dir.join("state/timers.json")).unwrap()).unwrap();
    assert!(stamped["backup"]["last"].as_f64().unwrap() > 1.7e9, "{stamped}");
    drop(fx);
}

// ---------------------------------------------------------------- stage 3 fix round (items 1 to 8 of plan/specs/stage3_fix.md)

impl Fx {
    /// The whole answer (status line, headers, body) to raw request bytes sent on a new connection.
    fn raw(&self, request: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    /// `raw` with the sending side closed after the request, for a test that reads the status only: a server that keeps the
    /// connection open then closes it at once instead of holding it until the read above times out.
    fn raw_then_eof(&self, request: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    fn state_dir(&self) -> PathBuf {
        PathBuf::from(&self.env.iter().find(|(k, _)| k == "JOBS_STATE").unwrap().1)
    }

    fn write_job(&self, id: &str, extra: serde_json::Value) {
        let mut rec = serde_json::json!({"id": id, "state": "done", "submitted": 1.0, "name": "fixture", "cmd": "true", "project": "p"});
        rec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let dir = self.state_dir().join("jobs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.json")), rec.to_string()).unwrap();
    }

    /// Poll `/api/status` until `want` holds on it.
    fn status_until(&self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            let st = self.status();
            if want(&st) {
                return st;
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "the status never showed: {what}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

fn status_line(answer: &str) -> &str {
    answer.lines().next().unwrap()
}

fn body_of(answer: &str) -> &str {
    answer.split_once("\r\n\r\n").map_or("", |(_, b)| b)
}

#[test]
fn methods_other_than_get_and_post_answer_501_before_the_host_check() {
    if common::skip_without_systemd("methods_other_than_get_and_post_answer_501_before_the_host_check") {
        return;
    }
    let fx = Fx::new("methods");
    for (method, host) in [("PUT", "evil.example"), ("DELETE", "127.0.0.1"), ("OPTIONS", "127.0.0.1"), ("PATCH", "evil.example")] {
        let a = fx.raw(&format!("{method} /api/status HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"));
        assert_eq!(status_line(&a), format!("HTTP/1.1 501 Unsupported method ('{method}')"), "{a}");
        assert!(body_of(&a).contains(&format!("<p>Message: Unsupported method ('{method}').</p>")), "{a}");
        assert!(a.contains("Content-Type: text/html;charset=utf-8"), "{a}");
    }
    // HEAD has no `do_HEAD` in Python either: 501, with the length of the page and no page
    let a = fx.raw("HEAD / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    assert!(status_line(&a).starts_with("HTTP/1.1 501 "), "{a}");
    assert_eq!(body_of(&a), "");
}

#[test]
fn the_status_line_is_http_1_1_with_pythons_phrases() {
    if common::skip_without_systemd("the_status_line_is_http_1_1_with_pythons_phrases") {
        return;
    }
    let fx = Fx::new("statusline");
    // an HTTP/1.0 request is answered HTTP/1.1, as Python's `protocol_version` says
    let a = fx.raw("GET /manifest.webmanifest HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n");
    assert_eq!(status_line(&a), "HTTP/1.1 200 OK", "{a}");
    // 413: Python 3.12's phrase
    let a = fx.raw(&format!("POST /api/auto-held HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nConnection: close\r\nContent-Length: 5000\r\n\r\n", fx.port));
    assert_eq!(status_line(&a), "HTTP/1.1 413 Request Entity Too Large", "{a}");
    assert_eq!(body_of(&a), "too large");
    assert_eq!(status_line(&fx.raw("GET /nope HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")), "HTTP/1.1 404 Not Found");
    // malformed request lines get Python's error page
    let a = fx.raw("GET / HTTP/9.9\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(status_line(&a).starts_with("HTTP/1.1 505 Invalid HTTP version (9.9)"), "{a}");
    let a = fx.raw("GET / HTTP/x\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(status_line(&a).starts_with("HTTP/1.1 400 Bad request version ('HTTP/x')"), "{a}");
}

#[test]
fn the_request_path_is_read_as_urlsplit_reads_it() {
    if common::skip_without_systemd("the_request_path_is_read_as_urlsplit_reads_it") {
        return;
    }
    let fx = Fx::new("urlsplit");
    let get = |target: &str| fx.raw(&format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"));
    // http.server turns a leading `//` into `/`; an absolute-form target answers with its path
    for target in ["//manifest.webmanifest", "///manifest.webmanifest", "http://example.invalid/manifest.webmanifest", "/manifest.webmanifest#frag", "HTTP://h:5/manifest.webmanifest?x=1"] {
        assert_eq!(status_line(&get(target)), "HTTP/1.1 200 OK", "{target}");
    }
    assert_eq!(status_line(&get("//nope")), "HTTP/1.1 404 Not Found");
    // the query of an absolute-form target is read too
    let a = get("http://example.invalid/api/job-news?since=x");
    assert_eq!(status_line(&a), "HTTP/1.1 400 Bad Request", "{a}");
    // Python's urlsplit raises on an unbalanced bracket: the server answers 400 and says why
    let a = get("http://[::1/x");
    assert!(status_line(&a).contains("400"), "{a}");
}

#[test]
fn since_is_read_as_pythons_float_reads_it() {
    if common::skip_without_systemd("since_is_read_as_pythons_float_reads_it") {
        return;
    }
    let fx = Fx::new("since");
    let hs = |q: &str| {
        let a = fx.raw(&format!("GET /api/status{q} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"));
        assert_eq!(status_line(&a), "HTTP/1.1 200 OK", "{q}: {a}");
        body_of(&a).to_string()
    };
    fx.status(); // a sample exists
    // status: `1_000` is 1000.0 (history_since shows it), a bad number is "no filter", inf filters everything and is written as Python does
    assert!(hs("?since=1_000").contains("\"history_since\":1000.0"));
    assert!(hs("?since=%201e3%20").contains("\"history_since\":1000.0"));
    assert!(hs("?since=1_0.5").contains("\"history_since\":10.5"));
    assert!(!hs("?since=1__0").contains("history_since"));
    assert!(!hs("?since=x").contains("history_since"));
    assert!(!hs("?since=nan").contains("history_since"));
    assert!(!hs("?since=-inf").contains("history_since"));
    let b = hs("?since=inf");
    assert!(b.contains("\"history_since\":Infinity") && b.contains("\"history\":[]"), "{}", &b[..b.len().min(200)]);
    assert!(hs("?since=1e999").contains("\"history_since\":Infinity"));
    // job-news: the same number reader; a bad one is 400
    let news = |q: &str| fx.http("GET", &format!("/api/job-news{q}"), &[]);
    for ok in ["?since=1_0", "?since=%205%20", "?since=inf", "?since=nan", "?since=-inf", "?since=1e999", ""] {
        assert_eq!(news(ok).0, 200, "{ok}");
    }
    for bad in ["?since=x", "?since=1__0", "?since=_1", "?since=1_", "?since=0x10", "?since=1,5", "?since=%20"] {
        assert_eq!(news(bad), (400, "bad query".to_string()), "{bad}");
    }
}

#[test]
fn stalled_request_bodies_do_not_block_other_requests() {
    if common::skip_without_systemd("stalled_request_bodies_do_not_block_other_requests") {
        return;
    }
    let fx = Fx::new("stalled");
    let hdr = |len: usize| format!("POST /api/auto-held HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Length: {len}\r\n\r\n", fx.port);
    // 12 clients send a head and then no body: more than the 8 threads the server used to have
    let stalled: Vec<TcpStream> = (0..12)
        .map(|_| {
            let mut s = TcpStream::connect(("127.0.0.1", fx.port)).unwrap();
            s.write_all(hdr(100).as_bytes()).unwrap();
            s
        })
        .collect();
    // and clients that stall inside a head
    let heads: Vec<TcpStream> = (0..12)
        .map(|_| {
            let mut s = TcpStream::connect(("127.0.0.1", fx.port)).unwrap();
            s.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n").unwrap();
            s
        })
        .collect();
    let t0 = Instant::now();
    let (code, _) = fx.http("GET", "/manifest.webmanifest", &[]);
    assert_eq!(code, 200);
    assert!(t0.elapsed() < Duration::from_secs(2), "a normal GET took {:?} with 24 stalled clients", t0.elapsed());
    // a refused request never waits for its body: a foreign Host, or a missing header, is answered at once
    let t0 = Instant::now();
    let a = fx.raw("POST /api/auto-held HTTP/1.1\r\nHost: evil.example\r\nX-Requested-By: jobs-dashboard\r\nConnection: close\r\nContent-Length: 100\r\n\r\n");
    assert_eq!(status_line(&a), "HTTP/1.1 403 Forbidden", "{a}");
    assert_eq!(body_of(&a), "forbidden host");
    let a = fx.raw(&format!("POST /api/auto-held HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Length: 100\r\n\r\n", fx.port));
    assert_eq!(body_of(&a), "forbidden");
    assert!(t0.elapsed() < Duration::from_secs(2), "refusals took {:?}", t0.elapsed());
    // the read timeout (10 s after the first byte of a request) closes the stalled connections
    let t0 = Instant::now();
    for mut s in stalled.into_iter().chain(heads) {
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut b = [0u8; 16];
        let n = s.read(&mut b).unwrap_or(0);
        assert_eq!(n, 0, "a stalled connection got an answer");
    }
    let waited = t0.elapsed();
    assert!(waited > Duration::from_secs(5) && waited < Duration::from_secs(15), "stalled connections closed after {waited:?}");
}

#[test]
fn job_news_writes_its_mark_only_for_a_same_origin_or_unmarked_request() {
    if common::skip_without_systemd("job_news_writes_its_mark_only_for_a_same_origin_or_unmarked_request") {
        return;
    }
    let fx = Fx::with_state("newsmark", |state| {
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - 3600.0;
        let log = state.join("quiet.log");
        std::fs::write(&log, "starting\nworking\n").unwrap();
        // a running job of another implementation (no unit_prefix: `job-`): the test server never reconciles or stops it
        let rec = serde_json::json!({"id": "0101-100000-bbb1", "state": "running", "submitted": started, "started": started, "session": "sess-1", "name": "quiet",
                                     "cmd": "sleep 1", "project": "p", "log": log.display().to_string()});
        std::fs::create_dir_all(state.join("jobs")).unwrap();
        std::fs::write(state.join("jobs/0101-100000-bbb1.json"), rec.to_string()).unwrap();
    });
    let noted = || serde_json::from_str::<Value>(&std::fs::read_to_string(fx.state_dir().join("jobs/0101-100000-bbb1.json")).unwrap()).unwrap().get("no_progress_noted").is_some();
    let news = |site: Option<&str>| -> Value {
        let hs: Vec<(&str, &str)> = site.map(|v| ("Sec-Fetch-Site", v)).into_iter().collect();
        let (code, body) = fx.http("GET", "/api/job-news?session=sess-1&since=0", &hs);
        assert_eq!(code, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };
    for site in ["cross-site", "same-site", "none", "Cross-Site"] {
        let v = news(Some(site));
        assert_eq!(v["jobs"].as_array().unwrap().len(), 1, "{site}: the answer holds the news line");
        assert!(v["jobs"][0]["reason"].as_str().unwrap().contains("no PROGRESS line"), "{v}");
        assert!(!noted(), "a request marked {site} wrote the record");
    }
    let v = news(Some(" Same-Origin "));
    assert_eq!(v["jobs"].as_array().unwrap().len(), 1, "{v}");
    assert!(noted(), "a same-origin request did not write the mark");
    assert_eq!(news(None)["jobs"].as_array().unwrap().len(), 0, "the line is told once");
    // an unmarked request (the job-news hook, curl) writes too
    fx.write_job("0101-100100-bbb2", serde_json::json!({"state": "running", "started": 1.0, "session": "sess-2", "log": fx.state_dir().join("quiet.log").display().to_string()}));
    let (_, body) = fx.http("GET", "/api/job-news?session=sess-2&since=0", &[]);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["jobs"].as_array().unwrap().len(), 1, "{body}");
    let rec: Value = serde_json::from_str(&std::fs::read_to_string(fx.state_dir().join("jobs/0101-100100-bbb2.json")).unwrap()).unwrap();
    assert!(rec.get("no_progress_noted").is_some(), "{rec}");
}

#[test]
fn each_job_in_the_status_carries_its_project_label() {
    if common::skip_without_systemd("each_job_in_the_status_carries_its_project_label") {
        return;
    }
    let fx = Fx::with_state("job_label", |state| {
        std::fs::write(state.parent().unwrap().join("config.toml"), "[project_labels]\nalpha_fit = \"Alpha optics\"\n").unwrap();
        std::fs::create_dir_all(state.join("jobs")).unwrap();
        for (id, project) in [("0101-100000-aaa1", "alpha_fit"), ("0101-100000-aaa2", "beta_run")] {
            let rec = serde_json::json!({"id": id, "state": "done", "submitted": 1.0, "name": "fixture", "cmd": "true", "project": project});
            std::fs::write(state.join("jobs").join(format!("{id}.json")), rec.to_string()).unwrap();
        }
    });
    let status = fx.status();
    let label = |id: &str| status["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap()["project_label"].clone();
    // the configured label; with none, job.py's rule: separators become spaces, sentence case
    assert_eq!(label("0101-100000-aaa1"), "Alpha optics");
    assert_eq!(label("0101-100000-aaa2"), "Beta run");
}

#[test]
fn a_record_caught_half_written_keeps_its_last_good_copy() {
    if common::skip_without_systemd("a_record_caught_half_written_keeps_its_last_good_copy") {
        return;
    }
    let fx = Fx::with_state("torn", |state| {
        std::fs::create_dir_all(state.join("jobs")).unwrap();
        let good = |id: &str| serde_json::json!({"id": id, "state": "done", "submitted": 1.0, "name": "fixture", "cmd": "true", "project": "p"}).to_string();
        std::fs::write(state.join("jobs/0101-100000-ccc1.json"), good("0101-100000-ccc1")).unwrap();
    });
    let listed = |st: &Value, id: &str| st["jobs"].as_array().unwrap().iter().any(|j| j["id"] == id);
    let st = fx.status_until("the fixture job", |st| listed(st, "0101-100000-ccc1"));
    assert_eq!(st["bad_records"], 0);
    // rewritten in place, not atomically: a reader sees half a record
    std::fs::write(fx.state_dir().join("jobs/0101-100000-ccc1.json"), r#"{"id": "0101-100000-ccc1", "sta"#).unwrap();
    // a file that never read well is a bad record, and is not listed
    std::fs::write(fx.state_dir().join("jobs/0101-100100-ccc2.json"), "{not json").unwrap();
    // the never-good file is reported at once; the torn one from its second failed scan on, still listed from its last good copy
    let st = fx.status_until("two bad records", |st| st["bad_records"] == 2);
    assert!(listed(&st, "0101-100000-ccc1"), "the half-written record's last good copy is gone from the list");
    assert!(!listed(&st, "0101-100100-ccc2"));
    // each bad record is named in the served status, with its cause
    let bad = st["bad_files"].as_array().expect("the status names the bad record file");
    assert_eq!(bad.len(), 2, "{bad:?}");
    let of = |f: &str| bad.iter().find(|b| b["file"] == f).unwrap_or_else(|| panic!("{f} not named in {bad:?}"))["error"].as_str().unwrap().to_string();
    assert!(of("0101-100100-ccc2.json").contains("not JSON"), "{bad:?}");
    assert!(of("0101-100000-ccc1.json").contains("last good copy"), "{bad:?}");
    // the file is whole again: read afresh
    fx.write_job("0101-100000-ccc1", serde_json::json!({"name": "rewritten", "name_set": true}));
    let st = fx.status_until("the rewritten record", |st| st["jobs"].as_array().unwrap().iter().any(|j| j["name"] == "rewritten"));
    assert_eq!(st["bad_records"], 1);
}

#[test]
fn stop_tells_the_caller_what_happened() {
    if common::skip_without_systemd("stop_tells_the_caller_what_happened") {
        return;
    }
    // refused: a job another implementation started (no unit_prefix) is not stopped, and the answer says so
    let fx = Fx::with_state("stop-refused", |state| {
        std::fs::create_dir_all(state.join("jobs")).unwrap();
        let rec = serde_json::json!({"id": "0101-100000-ddd1", "state": "running", "submitted": 1.0, "started": 1.0, "name": "other", "cmd": "sleep 1", "project": "p"});
        std::fs::write(state.join("jobs/0101-100000-ddd1.json"), rec.to_string()).unwrap();
    });
    let (code, body) = fx.http("POST", "/api/stop/0101-100000-ddd1", &PAGE);
    assert_eq!(code, 409, "{body}");
    assert!(body.contains("was started by another implementation") && body.contains("jobrs-test-"), "{body}");
    // failed: a job of this build whose stop cannot run (systemd forced, no systemctl on the server's PATH) is a 500 that names the cause
    let empty = common::tmp("web/empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    let fx = Fx::with_env(
        "stop-failed",
        |state| {
            std::fs::create_dir_all(state.join("jobs")).unwrap();
            let rec = serde_json::json!({"id": "0101-100000-ddd2", "state": "running", "submitted": 1.0, "started": 1.0, "name": "mine", "cmd": "sleep 1", "project": "p", "unit_prefix": "jobrs-test-"});
            std::fs::write(state.join("jobs/0101-100000-ddd2.json"), rec.to_string()).unwrap();
        },
        &[("PATH", empty.to_str().unwrap()), ("JOB_BACKEND", "systemd")],
    );
    let (code, body) = fx.http("POST", "/api/stop/0101-100000-ddd2", &PAGE);
    assert_eq!(code, 500, "{body}");
    assert!(body.starts_with("stop 0101-100000-ddd2: ") && body.to_lowercase().contains("systemctl"), "{body}");
}

/// Number of status lines in `answer` (one per response on the connection).
fn answers(answer: &str) -> usize {
    answer.matches("HTTP/1.1 ").count()
}

#[test]
fn a_content_length_is_read_as_pythons_int_reads_it_and_a_bad_one_closes_the_connection() {
    if common::skip_without_systemd("a_content_length_is_read_as_pythons_int_reads_it_and_a_bad_one_closes_the_connection") {
        return;
    }
    let fx = Fx::new("contentlength");
    let body = "{\"on\": false}\r\n"; // 15 bytes
    let post = |cl: &str| {
        format!(
            "POST /api/auto-held HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nX-Requested-By: jobs-dashboard\r\nContent-Length: {cl}\r\n\r\n{body}GET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nConnection: close\r\n\r\n",
            p = fx.port
        )
    };
    // what int() accepts: the body is read and the pipelined GET is answered
    for cl in ["15", "+15", "1_5", " 15", "15 "] {
        let a = fx.raw(&post(cl));
        assert_eq!(answers(&a), 2, "Content-Length {cl:?}: {a}");
        assert!(status_line(&a).starts_with("HTTP/1.1 200 "), "Content-Length {cl:?}: {a}");
    }
    // what int() refuses: 400 and the connection closes, so the body is never parsed as a request
    for cl in ["abc", "1.5", "0x10", "--1", "1__5", "_15", "15_", "1 5", "15kb"] {
        let a = fx.raw(&post(cl));
        assert_eq!(answers(&a), 1, "Content-Length {cl:?} left the connection open: {a}");
        assert!(status_line(&a).starts_with("HTTP/1.1 400 "), "Content-Length {cl:?}: {a}");
    }
    // a negative number is a valid int but no length: 411, closed
    let a = fx.raw(&post("-15"));
    assert_eq!(answers(&a), 1, "{a}");
    assert!(status_line(&a).starts_with("HTTP/1.1 411 "), "{a}");
    // a number beyond any size is 413 and closes
    let a = fx.raw(&post("99999999999999999999999"));
    assert_eq!(answers(&a), 1, "{a}");
    assert!(status_line(&a).starts_with("HTTP/1.1 413 "), "{a}");
    // a body no route takes is never left to be parsed as the next request: the connection closes
    let a = fx.raw(&format!(
        "POST /api/stop/0101-100000-aaa1 HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nX-Requested-By: jobs-dashboard\r\nContent-Length: 2\r\n\r\n{{}}GET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nConnection: close\r\n\r\n",
        p = fx.port
    ));
    assert_eq!(answers(&a), 1, "{a}");
}

#[test]
fn two_different_content_lengths_are_refused_and_close_the_connection() {
    if common::skip_without_systemd("two_different_content_lengths_are_refused_and_close_the_connection") {
        return;
    }
    // fix round 2 review: `Content-Length: 0` then `Content-Length: 59` kept the connection open and the 59 bytes were read as a
    // second request ("GET /nonexist-smuggled"): two answers on one socket
    let fx = Fx::new("duplength");
    let smuggled = "GET /nonexist-smuggled HTTP/1.1\r\nHost: x\r\n\r\n";
    let get = format!("GET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\nContent-Length: {}\r\n\r\n{smuggled}", fx.port, smuggled.len());
    let a = fx.raw(&get);
    assert_eq!((answers(&a), status_line(&a).starts_with("HTTP/1.1 400 ")), (1, true), "{a}");
    assert!(!a.contains("404"), "{a}");
    // the same on a POST that passed the checks
    let post = format!("POST /api/auto-held HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Length: 0\r\nContent-Length: {}\r\n\r\n{smuggled}", fx.port, smuggled.len());
    let a = fx.raw(&post);
    assert_eq!((answers(&a), status_line(&a).starts_with("HTTP/1.1 400 ")), (1, true), "{a}");
    // a length beside a Transfer-Encoding cannot frame the body either
    let te = format!("POST /api/auto-held HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: jobs-dashboard\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n{smuggled}", fx.port);
    let a = fx.raw(&te);
    assert_eq!((answers(&a), status_line(&a).starts_with("HTTP/1.1 400 ")), (1, true), "{a}");
    // two equal lengths are one length
    let same = format!("GET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\nGET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nConnection: close\r\n\r\n", p = fx.port);
    assert_eq!(answers(&fx.raw(&same)), 2);
}

#[test]
fn a_header_line_is_read_as_pythons_email_parser_reads_it() {
    if common::skip_without_systemd("a_header_line_is_read_as_pythons_email_parser_reads_it") {
        return;
    }
    // Expected values: Python's `http.client.parse_headers` on the same lines (fix round 2 review, stage 4 review finding B1):
    // `X-Requested-By: jobs-dashboard ` keeps its trailing space, `X-Requested-By : jobs-dashboard` is no header (and ends the headers),
    // a tab after the colon is stripped.
    let fx = Fx::new("headervalues");
    let post = |h: &str| fx.raw_then_eof(&format!("POST /api/auto-held HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{h}Connection: close\r\nContent-Length: 0\r\n\r\n", fx.port));
    assert!(status_line(&post("X-Requested-By: jobs-dashboard\r\n")).starts_with("HTTP/1.1 400 "), "the right header reaches the route, which wants a body");
    assert!(status_line(&post("X-Requested-By:\tjobs-dashboard\r\n")).starts_with("HTTP/1.1 400 "), "a tab after the colon is stripped");
    assert!(status_line(&post("X-Requested-By: jobs-dashboard \r\n")).starts_with("HTTP/1.1 403 "), "a trailing space is part of the value");
    assert!(status_line(&post("X-Requested-By : jobs-dashboard\r\n")).starts_with("HTTP/1.1 403 "), "a space before the colon makes no header");
    // a line that is no header ends the headers: what follows is not read as a header (Python: the rest becomes the message body)
    assert!(status_line(&post("no colon here\r\nX-Requested-By: jobs-dashboard\r\n")).starts_with("HTTP/1.1 403 "));
    // a folded line first among the headers is no header; the connection closes after the answer
    let a = fx.raw(&format!("GET /manifest.webmanifest HTTP/1.1\r\n folded first\r\nHost: 127.0.0.1:{p}\r\n\r\nGET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\n\r\n", p = fx.port));
    assert_eq!(answers(&a), 1, "{a}");
}

#[test]
fn the_log_length_is_read_as_pythons_int_reads_it() {
    if common::skip_without_systemd("the_log_length_is_read_as_pythons_int_reads_it") {
        return;
    }
    // Expected values: Python `max(1, min(int(n), 5000))` on the same n (fix round 2 review): int('1_0') is 10, int('9'*20) clamps to 5000,
    // int('١٢') is 12; a text int() refuses means 200.
    let lines: String = (1..=300).map(|i| format!("line {i}\n")).collect();
    let fx = Fx::with_state("loglen", |st| {
        std::fs::create_dir_all(st.join("logs")).unwrap();
        std::fs::write(st.join("logs").join("0101-100000-aaa1.log"), &lines).unwrap();
    });
    let count = |n: &str| {
        let a = fx.raw(&format!("GET /api/log/0101-100000-aaa1?n={n} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", fx.port));
        assert!(status_line(&a).starts_with("HTTP/1.1 200 "), "{a}");
        body_of(&a).lines().count()
    };
    for (n, want) in [("10", 10), ("1_0", 10), ("%D9%A1%D9%A2", 12), ("99999999999999999999", 300), ("0", 1), ("abc", 200), ("", 200)] {
        assert_eq!(count(n), want, "n={n:?}");
    }
}

#[test]
fn request_line_and_header_limits_are_pythons() {
    if common::skip_without_systemd("request_line_and_header_limits_are_pythons") {
        return;
    }
    let fx = Fx::new("limits");
    let host = format!("Host: 127.0.0.1:{}\r\n", fx.port);
    let get = |line: &str, rest: &str| fx.raw(&format!("{line}\r\n{host}{rest}Connection: close\r\n\r\n"));
    // request line: 65536 bytes with its CRLF pass, 65537 are refused 414
    let pad = |n: usize| "a".repeat(n);
    let fits = format!("GET /{} HTTP/1.1", pad(65536 - 2 - "GET / HTTP/1.1".len()));
    assert_eq!(fits.len() + 2, 65536);
    assert!(status_line(&get(&fits, "")).starts_with("HTTP/1.1 404 "), "65536 bytes with the CRLF");
    let over = format!("GET /{} HTTP/1.1", pad(65536 - 2 - "GET / HTTP/1.1".len() + 1));
    assert!(status_line(&get(&over, "")).starts_with("HTTP/1.1 414 "), "65537 bytes with the CRLF");
    // a header line: the same two edges, answered 431
    let hdr = |total: usize| format!("X-A: {}\r\n", pad(total - 2 - "X-A: ".len()));
    assert!(status_line(&get("GET /manifest.webmanifest HTTP/1.1", &hdr(65536))).starts_with("HTTP/1.1 200 "));
    let a = get("GET /manifest.webmanifest HTTP/1.1", &hdr(65537));
    assert!(status_line(&a).starts_with("HTTP/1.1 431 "), "{}", status_line(&a));
    // header lines: the blank line counts, so 99 headers pass and 100 are refused
    let many = |n: usize| (0..n).map(|i| format!("X-{i}: v\r\n")).collect::<String>();
    // Host is one of the 99; `get` adds Connection as another: n extra + Host + Connection
    assert!(status_line(&get("GET /manifest.webmanifest HTTP/1.1", &many(97))).starts_with("HTTP/1.1 200 "), "99 header lines");
    assert!(status_line(&get("GET /manifest.webmanifest HTTP/1.1", &many(98))).starts_with("HTTP/1.1 431 "), "100 header lines");
    // a version part of more than 10 digits is refused; 10 digits pass
    let a = get("GET /manifest.webmanifest HTTP/00000000001.1", "");
    assert!(status_line(&a).starts_with("HTTP/1.1 400 "), "{a}");
    assert!(status_line(&get("GET /manifest.webmanifest HTTP/0000000001.1", "")).starts_with("HTTP/1.1 200 "));
    // `Expect: 100-continue` is answered only on an HTTP/1.1 request
    let post = |ver: &str| format!("POST /api/auto-held {ver}\r\n{host}X-Requested-By: jobs-dashboard\r\nExpect: 100-continue\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    assert!(fx.raw(&post("HTTP/1.1")).contains("HTTP/1.1 100 Continue"));
    assert!(!fx.raw(&post("HTTP/1.0")).contains("100 Continue"));
    // the request line is split on the white space Python's str.split() uses, which includes \x1f
    assert!(status_line(&get("GET\u{1f}/manifest.webmanifest HTTP/1.1", "")).starts_with("HTTP/1.1 200 "));
}

// ---------------------------------------------------------------- the Setup page's routes

/// A server whose HOME is a scratch folder and whose Claude Code installer is a stub script (the real installer never runs here).
fn setup_fx(name: &str, installer_body: &str) -> (Fx, PathBuf, String) {
        let dir = common::tmp(format!("web/{name}-home"));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("installer.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{installer_body}\n")).unwrap();
    let url = format!("file://{}", script.display());
    let home = dir.display().to_string();
    let mut fx = Fx::with_env(name, |_| {}, &[("HOME", home.as_str()), ("PATH", "/usr/bin:/bin"), ("JOB_SETUP_INSTALLER_URL", url.as_str())]);
    let path = dir.to_path_buf();
    fx.extra.push(dir);
    (fx, path, url)
}

fn setup_post(fx: &Fx, host: Option<&str>, origin: Option<&str>, requested_by: bool, body: &str) -> (u16, String) {
    let mut req = format!("POST /api/setup/install HTTP/1.1\r\nConnection: close\r\nHost: {}\r\n", host.map_or(format!("127.0.0.1:{}", fx.port), String::from));
    if let Some(o) = origin {
        req += &format!("Origin: {o}\r\n");
    }
    if requested_by {
        req += "X-Requested-By: jobs-dashboard\r\n";
    }
    req += &format!("Content-Length: {}\r\n\r\n{body}", body.len());
    let a = fx.raw(&req);
    (status_line(&a).split_whitespace().nth(1).unwrap().parse().unwrap(), body_of(&a).to_string())
}

fn setup_get(fx: &Fx) -> Value {
    let (code, body) = fx.http("GET", "/api/setup", &[]);
    assert_eq!(code, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

fn item(v: &Value, id: &str) -> Value {
    v["items"].as_array().unwrap().iter().find(|i| i["id"] == id).unwrap().clone()
}

#[test]
fn setup_reports_each_program_and_never_an_error_page() {
    if common::skip_without_systemd("setup_reports_each_program_and_never_an_error_page") {
        return;
    }
    let (fx, _, _) = setup_fx("setup_get", "exit 0");
    let v = setup_get(&fx);
    assert_eq!(v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect::<Vec<_>>(), ["claude", "tailscale", "python"]);
    assert_eq!(item(&v, "claude")["found"], false);
    assert_eq!(v["install"], Value::Null);
    assert_eq!(v["can_install"], true);
    assert_eq!(fx.http("GET", "/api/setup", &[("Host", "evil.example")]).0, 403);
}

#[test]
fn setup_install_refuses_everything_but_the_one_item_and_the_page_rules() {
    if common::skip_without_systemd("setup_install_refuses_everything_but_the_one_item_and_the_page_rules") {
        return;
    }
    let (fx, _, _) = setup_fx("setup_refuse", "exit 0");
    let ok = r#"{"item":"claude"}"#;
    assert_eq!(setup_post(&fx, None, None, false, ok).0, 403, "no custom header");
    assert_eq!(setup_post(&fx, None, Some("https://evil.example"), true, ok).0, 403, "foreign Origin");
    assert_eq!(setup_post(&fx, Some("evil.example"), None, true, ok).0, 403, "wrong Host");
    for bad in [r#"{"item":"tailscale"}"#, r#"{"item":"python"}"#, r#"{"item":"claude","cmd":"id"}"#, r#"{"item":"claude","args":["x"]}"#, r#"{}"#, "[]", "nope"] {
        assert_eq!(setup_post(&fx, None, None, true, bad).0, 400, "{bad}");
    }
    assert_eq!(setup_get(&fx)["install"], Value::Null, "a refused request starts no job");
}

#[test]
fn setup_install_runs_exactly_the_installer_as_a_job_and_the_row_then_shows_found() {
    if common::skip_without_systemd("setup_install_runs_exactly_the_installer_as_a_job_and_the_row_then_shows_found") {
        return;
    }
    let (fx, home, url) = setup_fx("setup_install", "mkdir -p \"$HOME/.local/bin\"\nprintf '#!/bin/sh\\necho \"9.9.9 (Claude Code)\"\\n' > \"$HOME/.local/bin/claude\"\nchmod +x \"$HOME/.local/bin/claude\"\necho installed");
    let (code, body) = setup_post(&fx, None, Some(&format!("http://127.0.0.1:{}", fx.port)), true, r#"{"item":"claude"}"#);
    assert_eq!(code, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["job"].as_str().unwrap().to_string();
    let rec: Value = serde_json::from_str(&std::fs::read_to_string(fx.state_dir().join("jobs").join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(rec["cmd"], format!("curl -fsSL {url} | bash"), "the job's command is the installer and nothing else");
    assert_eq!(rec["by"], "Setup page");
    fx.wait_state(&id, "done");
    let v = fx.status_until("the install job as done", |_| true);
    let _ = v;
    let s = setup_get(&fx);
    assert_eq!((s["install"]["job"].as_str(), s["install"]["state"].as_str()), (Some(id.as_str()), Some("done")));
    assert_eq!(s["install"]["last_line"], "installed");
    let c = item(&s, "claude");
    assert_eq!((c["found"].clone(), c["version"].clone()), (Value::Bool(true), Value::String("9.9.9".into())), "{c}");
    assert!(home.join(".local/bin/claude").exists());
}

#[test]
fn a_failed_setup_install_shows_the_last_line_of_its_log() {
    if common::skip_without_systemd("a_failed_setup_install_shows_the_last_line_of_its_log") {
        return;
    }
    let (fx, _, _) = setup_fx("setup_fail", "echo 'could not reach the server'; exit 4");
    let (code, body) = setup_post(&fx, None, None, true, r#"{"item":"claude"}"#);
    assert_eq!(code, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["job"].as_str().unwrap().to_string();
    fx.wait_state(&id, "failed");
    let s = setup_get(&fx);
    assert_eq!(s["install"]["state"], "failed");
    assert_eq!(s["install"]["last_line"], "could not reach the server");
    assert_eq!(item(&s, "claude")["found"], false);
}

/// A fake `nvidia-smi` first on the server's PATH. It answers from the file `mode`: `good` prints one GPU, anything else
/// sleeps 6 s, longer than the 4 s a reading may take.
fn fake_smi(name: &str, mode: &str) -> (common::Tmp, String) {
    let dir = common::tmp(format!("web-smi/{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mode"), mode).unwrap();
    let smi = dir.join("nvidia-smi");
    let script = format!(
        "#!/bin/sh\n[ \"$(cat '{}')\" = good ] || exec sleep 6\ncase \"$1\" in --query-gpu=name*) echo 'Fake GPU, 12, 1024, 11264, 41, 30, 20.5, 250.0, 0x0';; esac\n",
        dir.join("mode").display()
    );
    job::core::exe::write_exe(&smi, script, 0o755).unwrap();
    let path = format!("{}:/usr/bin:/bin", dir.display());
    (dir, path)
}

#[test]
fn a_slow_nvidia_smi_leaves_the_status_up_and_names_the_cause() {
    let (_smi, path) = fake_smi("slow", "slow");
    let fx = Fx::with_env("smi_slow", |_| {}, &[("PATH", path.as_str())]);
    let st = fx.status(); // asserts 200
    assert_eq!(st["machine"]["gpu"], Value::Null, "{}", st["machine"]);
    let why = st["machine"]["gpu_error"].as_str().unwrap_or_else(|| panic!("no gpu_error in {}", st["machine"]));
    assert!(why.contains("nvidia-smi"), "{why}");
    let top = fx.job(&["top"]);
    assert!(top.lines().any(|l| l.starts_with("GPU not read: ") && l.contains("nvidia-smi")), "{top}");
}

#[test]
fn the_status_holds_one_disk_warning_while_a_disk_is_under_the_line() {
    let dir = common::tmp("web/disk_warn_line");
    let free = dir.join("free");
    std::fs::write(&free, "54G").unwrap();
    let path = free.display().to_string();
    let fx = Fx::with_env("disk_warn", |_| {}, &[("JOB_DISK_WARN", "55G"), ("JOBRS_TEST_FREE", path.as_str())]);
    let st = fx.status_until("the warning", |st| st["machine"]["disks"]["warned"].is_array());
    let disks = &st["machine"]["disks"];
    assert_eq!(disks["warn"], 59_055_800_320u64);
    assert_eq!(disks["warned"].as_array().unwrap().len(), 1, "{disks}");
    assert_eq!(disks["warned"][0]["notice"], "The test disk has 54.0 GB free (line 55 GB). Free some space.\nNothing to tap here: freeing space is done from the PC.");
    let at = disks["warned"][0]["warned_at"].as_f64().unwrap();
    // above the line: gone by itself; back under before line + 5 GB: the same crossing
    std::fs::write(&free, "56G").unwrap();
    fx.status_until("cleared", |st| st["machine"]["disks"].get("warned").is_none());
    std::fs::write(&free, "53G").unwrap();
    let st = fx.status_until("shown again", |st| st["machine"]["disks"]["warned"].is_array());
    assert_eq!(st["machine"]["disks"]["warned"][0]["warned_at"].as_f64().unwrap(), at);
    // the words follow the reading within the crossing
    std::fs::write(&free, "41G").unwrap();
    let st = fx.status_until("the new figure", |st| st["machine"]["disks"]["warned"][0]["notice"] == "The test disk has 41.0 GB free (line 55 GB). Free some space.\nNothing to tap here: freeing space is done from the PC.");
    assert_eq!(st["machine"]["disks"]["warned"][0]["warned_at"].as_f64().unwrap(), at);
}

#[test]
fn a_disk_warning_is_one_waiting_item_that_no_route_dismisses() {
    let dir = common::tmp("web/disk_item_line");
    let free = dir.join("free");
    std::fs::write(&free, "54G").unwrap();
    let path = free.display().to_string();
    let fx = Fx::with_env("disk_item", |_| {}, &[("JOB_DISK_WARN", "55G"), ("JOBRS_TEST_FREE", path.as_str())]);
    let st = fx.status_until("the item", |st| st["waiting"].as_array().is_some_and(|w| !w.is_empty()));
    // the words of the warning (the line and the free space as set above); the rest as `a waiting item` of a project's notes
    let want = serde_json::json!([{
        "id": "disk:the test disk", "kind": "disk", "fixed": true,
        "project": "", "project_label": "Disk space low", "session": null, "agent": null, "open_url": null,
        "text": "The test disk has 54.0 GB free (line 55 GB). Free some space.\nNothing to tap here: freeing space is done from the PC.",
        "t": st["machine"]["disks"]["warned"][0]["warned_at"],
    }]);
    assert_eq!(st["waiting"], want);
    let held = st["static"].as_str().unwrap().to_string();
    for i in 0..10 {
        assert_eq!(fx.status()["waiting"], want, "poll {i}");
    }
    // a page that holds the disks block gets none, and still gets the item
    let (code, body) = fx.http("GET", &format!("/api/status?have={held}"), &[]);
    assert_eq!(code, 200, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["waiting"], want);
    // every route that ticks off, answers or puts aside a waiting thing refuses it (a session, the stand-in and voice use these)
    for (route, sent) in [
        ("/api/waiting/disk:the%20test%20disk/done", "{}"),
        ("/api/wait-item/disk/disk:the%20test%20disk/done", "{}"),
        ("/api/aside", r#"{"project":"","kind":"item","id":"disk:the test disk","until":"2099-01-01"}"#),
        ("/api/tree//step/disk:the%20test%20disk/answer", r#"{"text":"ok"}"#),
    ] {
        let (code, body) = fx.post_json(route, sent);
        assert!(code >= 400, "{route}: {code} {body}");
    }
    // a ticked-off id of the notes' form changes nothing for it
    assert_eq!(fx.post_json("/api/waiting/000000000000/done", "{}").0, 200);
    assert_eq!(fx.status()["waiting"], want);
    std::fs::write(&free, "56G").unwrap();
    fx.status_until("the item gone", |st| st["waiting"].as_array().is_some_and(Vec::is_empty));
}

#[test]
fn a_good_gpu_reading_is_reused_while_nvidia_smi_is_slow() {
    let (dir, path) = fake_smi("stale", "good");
    let fx = Fx::with_env("smi_stale", |_| {}, &[("PATH", path.as_str())]);
    let st = fx.status_until("the fake GPU", |st| st["machine"]["gpu"]["name"] == "Fake GPU");
    assert!(st["machine"].get("gpu_stale_s").is_none(), "{}", st["machine"]);
    std::fs::write(dir.join("mode"), "slow").unwrap();
    let st = fx.status_until("a reused reading", |st| st["machine"]["gpu_stale_s"].is_number());
    assert_eq!(st["machine"]["gpu"]["name"], "Fake GPU", "{}", st["machine"]);
    assert_eq!(st["machine"]["gpu"]["util"], 12);
    assert!(st["machine"]["gpu_stale_s"].as_f64().unwrap() <= 30.0);
    assert!(st["machine"].get("gpu_error").is_none(), "{}", st["machine"]);
}

#[test]
fn the_job_news_tells_an_idle_gpu_holders_session_once_in_twenty_polls() {
    if common::skip_without_systemd("the_job_news_tells_an_idle_gpu_holders_session_once_in_twenty_polls") {
        return;
    }
    let fx = Fx::with_state("gpuidlenews", |state| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        std::fs::create_dir_all(state.join("jobs")).unwrap();
        // a running job of another implementation (no unit_prefix): the test server never reconciles or stops it
        let rec = serde_json::json!({"id": "0101-100000-ccc1", "state": "running", "submitted": now, "started": now, "session": "sess-1", "name": "holder",
                                     "cmd": "sleep 1", "project": "p", "gpu": true,
                                     "gpu_idle": {"t": now, "busy_pct": 1.5, "over_s": 600.0, "waiting": ["waiter (0101-100000-ccc2, by other)"]}});
        std::fs::write(state.join("jobs/0101-100000-ccc1.json"), rec.to_string()).unwrap();
    });
    let mut lines = vec![];
    for _ in 0..20 {
        let (code, body) = fx.http("GET", "/api/job-news?session=sess-1&since=0", &[]);
        assert_eq!(code, 200, "{body}");
        lines.extend(serde_json::from_str::<Value>(&body).unwrap()["jobs"].as_array().unwrap().clone());
    }
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!((&lines[0]["name"], &lines[0]["state"]), (&serde_json::json!("holder"), &serde_json::json!("running")));
    assert_eq!(lines[0]["reason"].as_str().unwrap(), "GPU-busy share 1.5% over 10 min while waiter (0101-100000-ccc2, by other) waited for the GPU; nothing was stopped");
}
