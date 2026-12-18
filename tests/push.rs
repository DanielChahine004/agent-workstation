//! End to end: the push-alerts add-on (spec plan/specs/apps_core.md, item 5) against a stand-in push endpoint.
//!
//! `job serve` on an ephemeral port with the real `apps/push/` folder installed as a system app (the `posix` back-end, so its command
//! is a child process), Python's key pair and subscriptions copied in by `job _push init --from`, and a stand-in push service (a
//! local HTTP server that plays the browser's push service and holds the browsers' keys, so it can decrypt what it receives).
//! Flow checked: subscribe through the core's proxy -> test push reaches the endpoint (token, headers, decrypted text) -> a failing
//! job in the core is pushed to the subscribed device only -> Python's files are untouched.

use job::push::crypto;
use ring::agreement::{self, EphemeralPrivateKey};
use ring::rand::SystemRandom;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Hit {
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// A push service: answers 201 to every POST and keeps what it was sent.
struct StandIn {
    port: u16,
    hits: Arc<Mutex<Vec<Hit>>>,
}

impl StandIn {
    fn start() -> StandIn {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let hits: Arc<Mutex<Vec<Hit>>> = Arc::default();
        let h2 = Arc::clone(&hits);
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or("").to_string();
                let mut headers = vec![];
                loop {
                    let mut l = String::new();
                    r.read_line(&mut l).unwrap();
                    let l = l.trim_end().to_string();
                    if l.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = l.split_once(": ") {
                        headers.push((k.to_string(), v.to_string()));
                    }
                }
                let n: usize = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
                let mut body = vec![0u8; n];
                r.read_exact(&mut body).unwrap();
                h2.lock().unwrap().push(Hit { path, headers, body });
                let mut c = c;
                c.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        StandIn { port, hits }
    }

    fn url(&self, p: &str) -> String {
        format!("http://127.0.0.1:{}{p}", self.port)
    }

    fn count(&self, path: &str) -> usize {
        self.hits.lock().unwrap().iter().filter(|h| h.path == path).count()
    }

    fn take(&self, path: &str, secs: u64) -> Hit {
        let t0 = Instant::now();
        loop {
            {
                let mut g = self.hits.lock().unwrap();
                if let Some(i) = g.iter().position(|h| h.path == path) {
                    return g.remove(i);
                }
            }
            assert!(t0.elapsed() < Duration::from_secs(secs), "nothing arrived at the stand-in endpoint {path} in {secs} s");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// A browser's keys: the private key stays here, so the stand-in can read what it is sent.
struct Device {
    key: Option<EphemeralPrivateKey>,
    public: Vec<u8>,
    auth: [u8; 16],
}

impl Device {
    fn new() -> Device {
        let key = EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new()).unwrap();
        let public = key.compute_public_key().unwrap().as_ref().to_vec();
        let mut auth = [0u8; 16];
        job::core::random::fill(&mut auth).unwrap();
        Device { key: Some(key), public, auth }
    }

    fn sub(&self, endpoint: &str) -> Value {
        json!({"endpoint": endpoint, "keys": {"p256dh": crypto::b64u(&self.public), "auth": crypto::b64u(&self.auth)}})
    }

    fn read(&mut self, h: &Hit) -> Value {
        let plain = crypto::decrypt(&h.body, self.key.take().expect("a key reads one message"), &self.public, &self.auth).expect("the body decrypts with this device's keys");
        serde_json::from_slice(&plain).unwrap()
    }
}

struct Fx {
    server: Child,
    port: u16,
    dir: PathBuf,
    env: Vec<(String, String)>,
}

impl Fx {
    fn new(name: &str, setup: impl FnOnce(&Path, &PathBuf)) -> Fx {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("push").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::create_dir_all(dir.join("apps")).unwrap();
        let app_port = free_port();
        let app = dir.join("apps/push");
        std::fs::create_dir_all(&app).unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("apps/push");
        for f in ["app.toml", "serve.sh", "inject.js", "sw.js", "badge.png"] {
            std::fs::copy(src.join(f), app.join(f)).unwrap();
        }
        let t = std::fs::read_to_string(app.join("app.toml")).unwrap();
        if std::env::var_os("APPS_RED_OLD").is_some() {
            // only to run these tests against the tree before the fixes (that one has `port`, not `api`)
            std::fs::write(app.join("app.toml"), t.replace("api = true", &format!("port = {app_port}"))).unwrap();
        } else {
            assert!(t.lines().any(|l| l == "api = true") && !t.lines().any(|l| l.trim_start().starts_with("port")), "the app names no port: the core picks it");
        }
        setup(&app, &dir);
        let env: Vec<(String, String)> = [("JOBS_STATE", dir.join("state")), ("JOB_CONFIG", dir.join("config.toml")), ("JOB_APPS_DIR", dir.join("apps")), ("JOB_PROJECT_ROOTS", dir.join("Code")), ("JOB_BACKUPS", dir.join("backups"))]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.display().to_string()))
            .chain([("JOB_BACKEND", "posix"), ("JOBRS_TEST_UNITS", "1"), ("JOB_PUSH_ALLOW_LOCAL", "1")].map(|(k, v)| (k.to_string(), v.to_string())))
            .collect();
        let mut server = Command::new(env!("CARGO_BIN_EXE_job")).args(["serve", "--port", "0"]).envs(env.clone()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, dir, env }
    }

    fn job(&self, args: &[&str]) -> (bool, String, String) {
        let o = Command::new(env!("CARGO_BIN_EXE_job")).args(args).envs(self.env.clone()).current_dir(&self.dir).output().expect("run job");
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    }

    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut r = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\nHost: 127.0.0.1:{}\r\n", body.len(), self.port);
        for (k, v) in headers {
            r += &format!("{k}: {v}\r\n");
        }
        s.write_all(format!("{r}\r\n{body}").as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
    }

    /// A POST as the dashboard page makes it (same origin).
    fn api(&self, action: &str, body: Value) -> (u16, Value) {
        let origin = format!("http://127.0.0.1:{}", self.port);
        let (c, b) = self.req("POST", &format!("/apps/push/api/{action}"), &[("Content-Type", "application/json"), ("Origin", &origin), ("X-Requested-By", "jobs-dashboard")], &body.to_string());
        (c, serde_json::from_str(&b).unwrap_or(Value::String(b)))
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        for e in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
            if std::fs::read_link(e.path().join("cwd")).is_ok_and(|c| c.starts_with(&self.dir)) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

fn vapid_fixture() -> Value {
    serde_json::from_str(&std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/push/vapid.json")).unwrap()).unwrap()
}

fn header<'a>(h: &'a Hit, k: &str) -> &'a str {
    h.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("no header {k}"))
}

#[test]
fn subscribe_test_push_and_an_event_push_reach_a_stand_in_endpoint() {
    let stand = StandIn::start();
    let mut phone = Device::new(); // subscribed in Python's file already
    let mut tablet = Device::new(); // subscribes through the page's API
    let py = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("push/python_webpush");
    let _ = std::fs::remove_dir_all(&py);
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(py.join("vapid.json"), vapid_fixture().to_string()).unwrap();
    let mut seeded = phone.sub(&stand.url("/phone"));
    seeded.as_object_mut().unwrap().extend(json!({"label": "Old phone", "kinds": ["finished", "needs_you"], "snooze_until": 0, "created": 1, "kinds_v": 8}).as_object().unwrap().clone());
    std::fs::write(py.join("subs.json"), json!([seeded]).to_string()).unwrap();
    let before: Vec<Vec<u8>> = ["vapid.json", "subs.json"].iter().map(|f| std::fs::read(py.join(f)).unwrap()).collect();

    let fx = Fx::new("e2e", |_, dir| {
        let o = Command::new(env!("CARGO_BIN_EXE_job")).args(["_push", "init", "--state"]).arg(dir.join("state/apps-data/push")).args(["--sub", "https://dash.example.ts.net", "--from"]).arg(&py).output().unwrap();
        assert!(o.status.success(), "init: {}", String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stdout).contains("1 subscription"));
    });
    let v = vapid_fixture();
    let public = v["public"].as_str().unwrap();

    // the command starts with the server; the key route answers through the core's proxy with Python's key
    let (c, k) = fx.req("GET", "/apps/push/api/key", &[], "");
    assert_eq!((c, serde_json::from_str::<Value>(&k).unwrap()), (200, json!({"key": public})), "the key is Python's, copied");
    let started = Instant::now();

    // 1. a test push to the subscription copied from Python's file reaches the stand-in endpoint
    let (c, r) = fx.api("test", json!({"endpoint": stand.url("/phone")}));
    assert_eq!((c, r["ok"].clone(), r["status"].clone()), (200, json!(true), json!(201)), "{r}");
    let hit = stand.take("/phone", 10);
    let auth = header(&hit, "Authorization").to_string();
    let (t, k) = auth.strip_prefix("vapid t=").and_then(|a| a.split_once(", k=")).unwrap_or_else(|| panic!("not a VAPID header: {auth}"));
    assert_eq!(k, public);
    let claims = crypto::verify_jwt(t, &crypto::unb64u(public).unwrap()).expect("the token verifies against Python's public key");
    assert_eq!((claims["aud"].clone(), claims["sub"].clone()), (json!(format!("http://127.0.0.1:{}", stand.port)), json!("https://dash.example.ts.net")));
    assert_eq!((header(&hit, "Content-Encoding"), header(&hit, "TTL"), header(&hit, "Urgency"), header(&hit, "Content-Type")), ("aes128gcm", "86400", "normal", "application/octet-stream"));
    let p = phone.read(&hit);
    assert_eq!((p["title"].clone(), p["body"].clone(), p["kind"].clone(), p["tag"].clone()), (json!("Workstation test"), json!("Push notifications are working."), json!("test"), json!("test")));

    // 2. the page subscribes a second device (as inject.js does), choosing only job alerts
    let (c, r) = fx.api("subscribe", json!({"subscription": tablet.sub(&stand.url("/tablet")), "label": "Test tablet", "kinds": ["job"]}));
    assert_eq!((c, r["ok"].clone(), r["kinds"].clone(), r["label"].clone()), (200, json!(true), json!(["job"]), json!("Test tablet")), "{r}");
    let (c, r) = fx.api("status", json!({"endpoint": stand.url("/tablet")}));
    assert_eq!((c, r["kinds"].clone()), (200, json!(["job"])));
    // a snooze, then a clear
    let (c, r) = fx.api("snooze", json!({"endpoint": stand.url("/tablet"), "minutes": 30}));
    assert!(c == 200 && r["snooze_until"].as_i64().unwrap() > 1_700_000_000, "{r}");
    assert_eq!(fx.api("snooze", json!({"endpoint": stand.url("/tablet"), "minutes": 0})).1["snooze_until"], json!(0));
    // bad input is refused with its reason
    assert_eq!(fx.api("subscribe", json!({"subscription": {"endpoint": "http://evil.example/x", "keys": {"p256dh": "a", "auth": "b"}}})).1, json!("bad endpoint"));
    assert_eq!(fx.api("prefs", json!({"endpoint": stand.url("/tablet"), "kinds": ["nope"]})).1, json!("bad kinds"));
    assert_eq!(fx.api("test", json!({"endpoint": stand.url("/unknown")})).0, 404);
    // a page of another site cannot make the add-on push (the core's origin rule)
    let (c, _) = fx.req("POST", "/apps/push/api/test", &[("Content-Type", "application/json"), ("Origin", "https://evil.example"), ("Sec-Fetch-Site", "cross-site")], &json!({"endpoint": stand.url("/phone")}).to_string());
    assert_eq!(c, 403);
    assert_eq!(stand.count("/phone"), 0, "no push followed the refused call");

    // 3. a job fails in the core: the tablet (chose `job`) gets the push; the phone (chose finished, needs_you) does not
    std::thread::sleep(Duration::from_secs(7u64.saturating_sub(started.elapsed().as_secs()))); // one poll of the status has primed the add-on
    let (ok, out, err) = fx.job(&["run", "--why", "push test", "--by", "push test", "--", "sh", "-c", "echo boom: the fit broke; exit 3"]);
    assert!(ok, "job run: {out} {err}");
    let hit = stand.take("/tablet", 60);
    let p = tablet.read(&hit);
    assert_eq!(p["kind"], json!("job"));
    assert!(p["title"].as_str().unwrap().ends_with(" failed"), "{p}");
    assert!(p["body"].as_str().unwrap().contains("boom: the fit broke"), "{p}");
    assert!(p["url"].as_str().unwrap().starts_with("/#job-") && p["tag"].as_str().unwrap().starts_with("job-"), "{p}");
    assert_eq!(header(&hit, "Urgency"), "normal");
    assert_eq!(stand.count("/phone"), 0, "the phone did not choose job alerts");

    // 4. unsubscribing stops the pushes; Python's files were only read
    assert_eq!(fx.api("unsubscribe", json!({"endpoint": stand.url("/tablet")})).1["removed"], json!(true));
    let after: Vec<Vec<u8>> = ["vapid.json", "subs.json"].iter().map(|f| std::fs::read(py.join(f)).unwrap()).collect();
    assert_eq!(before, after, "Python's files are untouched");
    let subs: Value = serde_json::from_str(&std::fs::read_to_string(fx.dir.join("state/apps-data/push/subs.json")).unwrap()).unwrap();
    assert_eq!(subs.as_array().unwrap().len(), 1, "the add-on's own file kept the copied phone and dropped the tablet");
}

#[test]
fn the_app_is_listed_as_an_add_on_with_its_parts_and_its_files_are_served() {
    let fx = Fx::new("listed", |_, dir| {
        let o = Command::new(env!("CARGO_BIN_EXE_job")).args(["_push", "init", "--state"]).arg(dir.join("state/apps-data/push")).args(["--sub", "https://dash.example.ts.net"]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    });
    let (c, b) = fx.req("GET", "/api/addons", &[], "");
    assert_eq!(c, 200);
    let list: Value = serde_json::from_str(&b).unwrap();
    assert!(list.as_array().unwrap().iter().any(|a| a["name"] == "push" && a["inject"].as_str().is_some_and(|s| s.starts_with("/apps/push/inject.js"))), "{b}");
    let (c, sw) = fx.req("GET", "/apps/push/sw.js", &[], "");
    assert!(c == 200 && sw.contains("showNotification"));
    let (c, inj) = fx.req("GET", "/apps/push/inject.js", &[], "");
    assert!(c == 200 && inj.contains("/apps/push/api/"));
    assert_eq!(fx.req("GET", "/apps/push/badge.png", &[], "").0, 200);
    assert!(fx.dir.join("state/apps-data/push/vapid.json").is_file(), "the add-on's state is in the core's state folder");
    assert!(!fx.dir.join("apps/push/.state").exists(), "and not in the app folder");
    assert_eq!(fx.req("GET", "/apps/push/.state/vapid.json", &[], "").0, 404, "the state folder (the private key) is not served");
    assert_eq!(fx.req("GET", "/apps/push/%2estate/vapid.json", &[], "").0, 404);
    assert_eq!(fx.req("GET", "/apps/push/api/key", &[], "").0, 200);
}

#[test]
fn install_sh_copies_the_app_and_python_state_and_refuses_a_second_install() {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("push/install");
    let _ = std::fs::remove_dir_all(&base);
    let py = base.join("py");
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(py.join("vapid.json"), vapid_fixture().to_string()).unwrap();
    std::fs::write(py.join("subs.json"), "[]").unwrap();
    let run = |extra: &[&str]| {
        Command::new("sh").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("apps/push/install.sh")).args(["--apps-dir"]).arg(base.join("apps")).args(["--state-dir"]).arg(base.join("state")).args(["--job", env!("CARGO_BIN_EXE_job"), "--sub", "https://dash.example.ts.net"]).args(extra).output().unwrap()
    };
    let o = run(&["--from", py.to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    for f in ["app.toml", "serve.sh", "inject.js", "sw.js", "badge.png"] {
        assert!(base.join("apps/push").join(f).is_file(), "{f}");
    }
    for f in ["vapid.json", "subs.json", "config.json"] {
        assert!(base.join("state/apps-data/push").join(f).is_file(), "{f}");
    }
    assert!(!base.join("apps/push/.state").exists());
    let read = |p: PathBuf| serde_json::from_str::<Value>(&std::fs::read_to_string(p).unwrap()).unwrap();
    assert_eq!(read(base.join("state/apps-data/push/vapid.json")), read(py.join("vapid.json")));
    let o = run(&["--from", py.to_str().unwrap()]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("already installed"));
    assert!(!run(&["--sub", "mailto:x@y"]).status.success());
}

/// Security finding 2: the add-on's own port answers only the core (its secret) and only JSON posts.
#[test]
fn the_add_on_refuses_calls_without_the_core_secret_and_posts_that_are_not_json() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("push/secret");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_job")).args(["_push", "init", "--state"]).arg(dir.join(".state")).args(["--sub", "https://dash.example.ts.net"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let port = free_port();
    let mut kid = Command::new(env!("CARGO_BIN_EXE_job")).args(["_push", "serve"]).env("PORT", port.to_string()).env("JOB_APP_SECRET", "the-secret").env("JOB_APP_STATE", dir.join(".state")).env("JOB_APP_DIR", &dir).env("JOB_CORE_URL", "http://127.0.0.1:9").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let ask = |method: &str, path: &str, headers: &str, body: &str| -> u16 {
        for _ in 0..50 {
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
                s.write_all(format!("{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
                let mut raw = String::new();
                s.read_to_string(&mut raw).unwrap();
                return raw.split_whitespace().nth(1).unwrap().parse().unwrap();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the add-on never listened on {port}");
    };
    let sub = r#"{"subscription":{"endpoint":"https://push.example/x","keys":{"p256dh":"a","auth":"b"}}}"#;
    let got = (
        ask("GET", "/api/key", "", ""),
        ask("GET", "/api/key", "X-Job-App-Secret: nope\r\n", ""),
        ask("POST", "/api/subscribe", "Content-Type: application/json\r\n", sub),        // a web page's POST with no secret
        ask("POST", "/api/subscribe", "Content-Type: text/plain\r\nX-Job-App-Secret: the-secret\r\n", sub), // a "simple" cross-site POST
        ask("GET", "/api/key", "X-Job-App-Secret: the-secret\r\n", ""),
    );
    let _ = kid.kill();
    let _ = kid.wait();
    assert_eq!(got, (403, 403, 403, 415, 200));
}
