//! End to end: the `vpn` block of `/api/status` (config `[vpn]`), read through a stand-in for the Windows Python. No real VPN,
//! no real Windows: the stand-in answers the version probe and prints what the test put beside it.

mod common;
#[allow(dead_code)]
#[path = "common/push_stand.rs"]
mod push_stand;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Server {
    child: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn scratch(name: &str) -> common::Tmp {
    let dir = common::tmp(format!("vpn/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    dir
}

/// `answer` is what the stand-in prints for a probe; `fail` makes it exit 3 with that text on stderr.
fn fake_python(dir: &Path, answer: &str, fail: Option<&str>) -> PathBuf {
    let py = dir.join("python.exe");
    std::fs::write(dir.join("answer"), answer).unwrap();
    let body = match fail {
        Some(why) => format!("echo '{why}' >&2; exit 3"),
        None => format!("cat '{}'", dir.join("answer").display()),
    };
    job::core::exe::write_exe(&py, format!("#!/bin/sh\ncase \"$3\" in *version_info*) echo True; exit 0;; esac\n{body}\n"), 0o755).unwrap();
    py
}

fn start(dir: &Path, config: &str) -> Server {
    start_logging(dir, config, Stdio::inherit())
}

/// [`start`] with the server's log sent to `log`.
fn start_logging(dir: &Path, config: &str, log: Stdio) -> Server {
    start_env(dir, config, log, &[])
}

/// [`start_logging`] with more environment variables.
fn start_env(dir: &Path, config: &str, log: Stdio, envs: &[(&str, &str)]) -> Server {
    std::fs::write(dir.join("config.toml"), config).unwrap();
    let mut command = common::job(dir);
    // a folder with add-ons: they run, so the push add-on can alert
    if dir.join("apps").is_dir() {
        command.env("JOB_APPS_DIR", dir.join("apps")).env("JOB_BACKEND", "posix").env("JOB_PUSH_ALLOW_LOCAL", "1");
    }
    let mut child = command
        .envs(envs.iter().copied())
        .args(["serve", "--port", "0"])
        .env("JOBS_STATE", dir.join("state"))
        .env("JOB_CONFIG", dir.join("config.toml"))
        .env("JOBRS_TEST_UNITS", "1")
        .env("JOBRS_TEST_OUTSIDE", "vpn")
        .env("JOB_BACKUPS", dir.join("backups"))
        .stdout(Stdio::piped())
        .stderr(log)
        .spawn()
        .expect("start job serve");
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    assert_ne!(port, 8765);
    Server { child, port }
}

fn status(s: &Server) -> Value {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(c, "GET /api/status HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n\r\n", s.port).unwrap();
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    serde_json::from_str(text.split_once("\r\n\r\n").expect("headers").1).expect("status JSON")
}

/// The `vpn` block once the first reading is in (the reading is off the request path, so it may come after the first answer).
fn read_vpn(s: &Server) -> Value {
    let t0 = Instant::now();
    loop {
        let v = status(s)["vpn"].clone();
        if !v.is_null() && v["reason"] != json!("not read yet") {
            return v;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no vpn reading: {v}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn config(py: &Path, vpn: &str) -> String {
    format!("win_python = \"{}\"\n{vpn}", py.display())
}

#[test]
fn up_since_the_process_started_with_the_limit_and_history() {
    let dir = scratch("up");
    let start_t = (now() - 22320.0).floor(); // 6 h 12 min ago
    let py = fake_python(&dir, &format!("{{\"process_start\": {start_t}}}"), None);
    // two finished sessions from an earlier run of the server: 11 h 58 min last, 12 h longest
    std::fs::write(dir.join("state/vpn.json"), r#"{"session": null, "history": [{"start": 1000, "end": 44200, "length_s": 43200}, {"start": 50000, "end": 93080, "length_s": 43080}]}"#).unwrap();
    let s = start(&dir, &config(&py, "[vpn]\nprocess = \"tunnel\"\nlimit = \"12h\"\n"));
    let v = read_vpn(&s);
    assert_eq!(v["state"], "up", "{v}");
    assert_eq!(v["since"].as_f64(), Some(start_t));
    let up = v["up_s"].as_f64().unwrap();
    assert!((22320.0..22500.0).contains(&up), "{v}");
    assert_eq!((v["limit_s"].as_f64(), v["longest_s"].as_f64(), v["last_s"].as_f64()), (Some(43200.0), Some(43200.0), Some(43080.0)), "{v}");
}

#[test]
fn a_session_seen_up_before_and_gone_now_goes_into_the_history() {
    let dir = scratch("down");
    let py = fake_python(&dir, "{\"process_start\": null}", None);
    // the server saw it up 5 s ago, since one hour ago
    let t = now();
    std::fs::write(dir.join("state/vpn.json"), json!({"session": {"up": true, "since": t - 3600.0, "exact": true, "seen": t - 5.0}, "history": []}).to_string()).unwrap();
    let s = start(&dir, &config(&py, "[vpn]\nprocess = \"tunnel\"\n"));
    let v = read_vpn(&s);
    assert_eq!(v["state"], "down", "{v}");
    assert!((v["since"].as_f64().unwrap() - t).abs() < 90.0, "{v}");
    assert_eq!(v["up_s"], Value::Null);
    assert_eq!(v["limit_s"], Value::Null);
    let len = v["last_s"].as_f64().unwrap();
    assert!((3600.0..3700.0).contains(&len), "{v}");
    let saved: Value = serde_json::from_slice(&std::fs::read(dir.join("state/vpn.json")).unwrap()).unwrap();
    assert_eq!(saved["history"].as_array().unwrap().len(), 1, "{saved}");
    assert_eq!(saved["history"][0]["start"].as_f64(), Some(t - 3600.0));
}

#[test]
fn a_reader_that_fails_is_unknown_with_its_reason_and_never_up() {
    let dir = scratch("unknown");
    let py = fake_python(&dir, "", Some("access is denied"));
    let s = start(&dir, &config(&py, "[vpn]\nprocess = \"tunnel\"\n"));
    let v = read_vpn(&s);
    assert_eq!(v["state"], "unknown", "{v}");
    assert!(v["reason"].as_str().unwrap().contains("access is denied"), "{v}");
    assert_eq!((v["since"].clone(), v["up_s"].clone()), (Value::Null, Value::Null));
}

#[test]
fn no_vpn_table_reads_nothing_and_sends_nothing() {
    let dir = scratch("absent");
    let py = dir.join("python.exe");
    job::core::exe::write_exe(&py, format!("#!/bin/sh\necho x >> '{}'\n", dir.join("ran").display()), 0o755).unwrap();
    let s = start(&dir, &config(&py, ""));
    assert!(status(&s).as_object().unwrap().get("vpn").is_none());
    assert!(!dir.join("state/vpn.json").exists());
}

// ---------------- the warnings: one before the cut, one at a drop, one Waiting item while cluster jobs wait ----------------

/// `vpn.json` as a server left it `ago` seconds ago: up since `up_s` seconds ago, or nothing.
fn saved_up(dir: &Path, up_s: f64) -> f64 {
    let t = now();
    std::fs::write(dir.join("state/vpn.json"), json!({"session": {"up": true, "since": t - up_s, "exact": true, "seen": t - 5.0}, "history": []}).to_string()).unwrap();
    t - up_s
}

/// The `vpn` block once this server's own reading is in.
fn read_new(s: &Server, dir: &Path, after: f64) -> Value {
    let t0 = Instant::now();
    loop {
        let saved = std::fs::read(dir.join("state/vpn.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        if saved.is_some_and(|v| v["session"]["seen"].as_f64().is_some_and(|t| t >= after)) {
            let v = status(s)["vpn"].clone();
            if v["state"] != "unknown" {
                return v;
            }
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no new vpn reading");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn get(s: &Server, path: &str) -> Value {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(c, "GET {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n\r\n", s.port).unwrap();
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    serde_json::from_str(text.split_once("\r\n\r\n").expect("headers").1).expect("JSON")
}

/// The VPN's messages in the chat, once there are `n` of them.
fn chat_vpn(s: &Server, n: usize) -> Vec<Value> {
    let t0 = Instant::now();
    loop {
        status(s);
        let c = get(s, "/api/chat?thread=all&since=0");
        let m: Vec<Value> = c["messages"].as_array().unwrap().iter().filter(|m| m["kind"] == "vpn").cloned().collect();
        if m.len() >= n {
            return m;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no vpn message in the chat: {c}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

const LIMITED: &str = "[vpn]\nprocess = \"tunnel\"\nlimit = \"10h\"\n";
const WITH_LINK: &str = "[vpn]\nprocess = \"tunnel\"\nlimit = \"10h\"\nsignin_url = \"https://vpn.example.org/signin\"\n";

#[test]
fn the_warning_before_the_cut_is_given_once_also_past_a_restart() {
    let dir = scratch("warn");
    // 9 h 30 min up of a 10 h limit: 30 min, the default `vpn_warn_before`, are left
    let since = saved_up(&dir, 34200.0);
    let py = fake_python(&dir, &format!(r#"{{"process_start": {since}}}"#), None);
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    let v = read_new(&s, &dir, t);
    let notices = v["notices"].as_array().expect("a notice").clone();
    assert_eq!(notices.len(), 1, "{v}");
    assert_eq!(notices[0]["kind"], "warn");
    assert_eq!(notices[0]["text"], "The cluster VPN is cut in about 30 min (up 9 h 30 of 10 h).");
    assert_eq!(v["signin_url"], "https://vpn.example.org/signin");
    let chat = chat_vpn(&s, 1);
    assert_eq!((chat[0]["text"].clone(), chat[0]["url"].clone()), (notices[0]["text"].clone(), json!("https://vpn.example.org/signin")));
    drop(s);
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    let v = read_new(&s, &dir, t);
    assert_eq!(v["notices"].as_array().map(Vec::len), Some(1), "the same connection is warned of once: {v}");
    assert_eq!(chat_vpn(&s, 1).len(), 1);
}

#[test]
fn a_connection_with_more_than_the_warning_time_left_gives_no_warning() {
    let dir = scratch("early");
    let since = saved_up(&dir, 34200.0);
    let py = fake_python(&dir, &format!(r#"{{"process_start": {since}}}"#), None);
    let t = now();
    let s = start(&dir, &format!("vpn_warn_before = \"20m\"\n{}", config(&py, LIMITED)));
    let v = read_new(&s, &dir, t);
    assert!(v.get("notices").is_none(), "{v}");
}

#[test]
fn a_drop_is_said_once_with_its_time_and_length() {
    let dir = scratch("drop");
    saved_up(&dir, 9.0 * 3600.0 + 56.0 * 60.0);
    let py = fake_python(&dir, r#"{"process_start": null}"#, None);
    let t = now();
    let s = start(&dir, &config(&py, LIMITED));
    let v = read_new(&s, &dir, t);
    let notices = v["notices"].as_array().expect("a notice").clone();
    assert_eq!(notices.len(), 1, "{v}");
    let hm = job::core::when::format_in(notices[0]["t"].as_f64().unwrap(), &job::core::when::local_zone(), "%H:%M").unwrap();
    assert_eq!(notices[0]["text"], format!("The cluster VPN dropped at {hm} after 9 h 56."));
    assert_eq!(chat_vpn(&s, 1)[0]["text"], notices[0]["text"]);
}

#[test]
fn a_start_with_the_vpn_down_says_nothing() {
    for (name, saved) in [("cold", None), ("cold_down", Some(json!({"session": {"up": false, "since": 1000.0, "exact": false, "seen": 1000.0}, "history": []})))] {
        let dir = scratch(name);
        if let Some(v) = saved {
            std::fs::write(dir.join("state/vpn.json"), v.to_string()).unwrap();
        }
        let py = fake_python(&dir, r#"{"process_start": null}"#, None);
        let t = now();
        let s = start(&dir, &config(&py, LIMITED));
        let v = read_new(&s, &dir, t);
        assert_eq!(v["state"], "down", "{v}");
        assert!(v.get("notices").is_none(), "{name}: {v}");
    }
}

fn cluster_job(dir: &Path, id: &str, extra: Value) {
    let mut rec = json!({"id": id, "state": "queued", "submitted": now(), "name": "fixture", "cmd": "true", "project": "p"});
    rec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
    std::fs::write(dir.join(format!("state/jobs/{id}.json")), rec.to_string()).unwrap();
}

fn vpn_items(st: &Value) -> Vec<Value> {
    st["waiting"].as_array().expect("waiting").iter().filter(|w| w["kind"] == "vpn").cloned().collect()
}

#[test]
fn a_down_vpn_is_a_waiting_item_only_while_a_cluster_job_waits() {
    let dir = scratch("item");
    let py = fake_python(&dir, r#"{"process_start": null}"#, None);
    cluster_job(&dir, "0101-000000-aaaa", json!({}));
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    read_new(&s, &dir, t);
    assert_eq!(vpn_items(&status(&s)), Vec::<Value>::new(), "a job of this PC is not held up");
    cluster_job(&dir, "0101-000001-bbbb", json!({"on": "node1"}));
    cluster_job(&dir, "0101-000002-cccc", json!({"on": "node1", "state": "running", "started": now()}));
    let t0 = Instant::now();
    let item = loop {
        let items = vpn_items(&status(&s));
        if items.first().is_some_and(|w| w["text"].as_str().unwrap().contains("2 cluster jobs")) {
            break items;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no item: {items:?}");
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(item.len(), 1);
    assert_eq!(item[0]["text"], "The cluster VPN is down: 2 cluster jobs wait. Reconnect it on the PC.");
    assert_eq!((item[0]["fixed"].clone(), item[0]["url"].clone()), (json!(true), json!("https://vpn.example.org/signin")));
    drop(s);
    let py = fake_python(&dir, &format!(r#"{{"process_start": {}}}"#, now()), None);
    let t = now();
    let s = start(&dir, &config(&py, WITH_LINK));
    read_new(&s, &dir, t);
    assert_eq!(vpn_items(&status(&s)), Vec::<Value>::new(), "gone when the VPN is up");
}

#[test]
fn an_unreadable_vpn_gives_no_line_and_no_item() {
    let dir = scratch("unreadable_item");
    saved_up(&dir, 34200.0);
    cluster_job(&dir, "0101-000001-bbbb", json!({"on": "node1"}));
    let py = fake_python(&dir, "", Some("no rights"));
    let s = start(&dir, &config(&py, LIMITED));
    let t0 = Instant::now();
    let st = loop {
        let st = status(&s);
        if st["vpn"]["reason"].as_str().is_some_and(|r| r.contains("no rights")) {
            break st;
        }
        assert!(t0.elapsed() < Duration::from_secs(90), "no reading: {}", st["vpn"]);
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(st["vpn"]["state"], "unknown");
    assert!(st["vpn"].get("notices").is_none(), "{st}");
    assert_eq!(vpn_items(&st), Vec::<Value>::new());
}

#[test]
fn a_signin_address_that_is_not_http_is_refused_with_its_key() {
    let dir = scratch("signin");
    std::fs::write(dir.join("config.toml"), "[vpn]\nprocess = \"a\"\nsignin_url = \"ftp://vpn.example.org\"\n").unwrap();
    let out = common::job(&dir).args(["ls"]).env("JOBS_STATE", dir.join("state")).env("JOB_CONFIG", dir.join("config.toml")).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("signin_url") && err.contains("http"), "{err}");
}

// ---------------- Reconnect: the two routes that ask the Windows helper, over a fake helper script ----------------

/// The helper's stand-in: it records its arguments, keeps the token it was given, waits `sleep` seconds if that file is there, prints
/// the file `start` or `status` and exits with the number in `start.rc` or `status.rc`.
fn fake_helper(dir: &Path) -> PathBuf {
    let exe = dir.join("helper.exe");
    let body = format!(
        "#!/bin/sh\nd='{}'\necho \"$*\" >> \"$d/calls\"\n[ \"$3\" = --token ] && cp \"$d/token\" \"$d/token.seen\"\n[ -f \"$d/sleep\" ] && sleep \"$(cat \"$d/sleep\")\"\ncat \"$d/$2\"\nif [ -f \"$d/$2.rc\" ]; then exit \"$(cat \"$d/$2.rc\")\"; fi\n",
        dir.display()
    );
    job::core::exe::write_exe(&exe, body, 0o755).unwrap();
    exe
}

/// One helper line, every field present.
fn line(state: &str, step: Value, run: u64) -> Value {
    json!({"state": state, "step": step, "since": 1000.0, "handed_over_at": null, "ends_at": null, "error": null, "do": null, "run": run})
}

fn helper_config(dir: &Path, extra: &str) -> String {
    let py = fake_python(dir, r#"{"process_start": null}"#, None);
    let helper = fake_helper(dir);
    config(&py, &format!("[vpn]\nprocess = \"tunnel\"\nreconnect_cmd = \"{}\"\nreconnect_token_file = \"{}\"\n{extra}", helper.display(), dir.join("token").display()))
}

fn says(dir: &Path, what: &str, text: &str, rc: Option<i32>) {
    std::fs::write(dir.join(what), format!("{text}\n")).unwrap();
    let f = dir.join(format!("{what}.rc"));
    std::fs::write(f, rc.unwrap_or(0).to_string()).unwrap();
}

fn calls(dir: &Path, cmd: &str) -> Vec<String> {
    let all = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
    all.lines().filter(|l| l.starts_with(&format!("vpn {cmd}"))).map(String::from).collect()
}

fn http(s: &Server, method: &str, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let extra: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    write!(c, "{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\n{extra}\r\n", s.port).unwrap();
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("headers");
    (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
}

const PAGE: &[(&str, &str)] = &[("X-Requested-By", "jobs-dashboard")];
const WAY: &str = "/api/vpn/reconnect";

fn tap(s: &Server) -> (u16, Value) {
    let (c, b) = http(s, "POST", WAY, PAGE);
    (c, serde_json::from_str(&b).unwrap_or_else(|_| json!(b)))
}

fn ask(s: &Server) -> (u16, Value) {
    let (c, b) = http(s, "GET", WAY, &[]);
    (c, serde_json::from_str(&b).unwrap_or_else(|_| json!(b)))
}

#[test]
fn without_reconnect_cmd_there_is_no_reconnect_and_the_routes_say_not_set_up() {
    for (name, table) in [("unset", "[vpn]\nprocess = \"tunnel\"\n"), ("unset_no_table", "")] {
        let dir = scratch(name);
        let py = fake_python(&dir, r#"{"process_start": null}"#, None);
        let t = now();
        let s = start(&dir, &config(&py, table));
        for (c, v) in [ask(&s), tap(&s)] {
            assert_eq!((c, v["error"].as_str()), (404, Some("not set up: [vpn] reconnect_cmd is not set")), "{name}: {v}");
        }
        if !table.is_empty() {
            assert!(read_new(&s, &dir, t).get("reconnect").is_none());
        }
    }
}

#[test]
fn start_and_status_pass_the_helpers_line_through_and_a_token_goes_with_each_start() {
    let dir = scratch("pass");
    let conf = helper_config(&dir, "");
    let mut answer = line("running", json!("okta"), 7);
    answer["do"] = json!("Approve on your phone");
    says(&dir, "start", &answer.to_string(), None);
    says(&dir, "status", &answer.to_string(), None);
    let s = start(&dir, &conf);
    let mut tokens = vec![];
    for n in 1..=2 {
        assert_eq!(tap(&s), (200, answer.clone()));
        let started = calls(&dir, "start");
        assert_eq!(started.len(), n, "{started:?}");
        let token = started[n - 1].strip_prefix("vpn start --token ").unwrap_or_else(|| panic!("{started:?}")).to_string();
        assert!(token.len() == 64 && token.bytes().all(|c| c.is_ascii_hexdigit()), "32 bytes as hex: {token}");
        assert_eq!(std::fs::read_to_string(dir.join("token.seen")).unwrap(), token, "the file held it when the helper ran");
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(dir.join("token")).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
        tokens.push(token);
    }
    assert_ne!(tokens[0], tokens[1]);
    assert_eq!(ask(&s), (200, answer));
    assert_eq!(calls(&dir, "status")[0], "vpn status");
}

#[test]
fn each_kind_of_bad_answer_is_an_error_that_names_it() {
    let dir = scratch("bad");
    let conf = helper_config(&dir, "");
    let s = start(&dir, &conf);
    let mut no_field = line("idle", Value::Null, 1);
    no_field.as_object_mut().unwrap().remove("ends_at");
    let mut failed = line("failed", json!("tunnel"), 2);
    failed["error"] = json!("the client would not start");
    let good = line("idle", Value::Null, 1).to_string();
    // what `status` prints, its exit code, and what the error must say
    let mut old_name = line("idle", Value::Null, 1);
    old_name.as_object_mut().unwrap().remove("handed_over_at");
    old_name["connected_at"] = Value::Null;
    let status_cases: [(String, i32, &str); 11] = [
        (old_name.to_string(), 0, "handed_over_at"),
        (line("connected", Value::Null, 1).to_string(), 0, "connected"),
        (line("refused", Value::Null, 1).to_string(), 0, "refused"),
        ("not json".into(), 0, "not the expected JSON"),
        (format!("{good}\n{good}"), 0, "2 lines"),
        ("".into(), 0, "printed nothing"),
        (no_field.to_string(), 0, "ends_at"),
        (line("dancing", Value::Null, 1).to_string(), 0, "dancing"),
        (line("running", json!("jump"), 1).to_string(), 0, "jump"),
        (good.clone(), 1, "exit 1"),
        (failed.to_string(), 2, "exit 2"),
    ];
    for (out, rc, want) in status_cases {
        says(&dir, "status", &out, Some(rc));
        // the last answer is cached 2 s: ask until this one is read
        let t0 = Instant::now();
        loop {
            let (c, v) = ask(&s);
            if c == 502 && v["error"].as_str().is_some_and(|e| e.contains(want)) {
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "want {want:?}: {c} {v}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    says(&dir, "start", &failed.to_string(), Some(2));
    let (c, v) = tap(&s);
    let e = v["error"].as_str().unwrap();
    assert!(c == 502 && e.contains("exit 2") && e.contains("the client would not start"), "{c} {v}");
    let mut refused = line("idle", Value::Null, 2);
    refused["error"] = json!("the token is too old");
    says(&dir, "start", &refused.to_string(), Some(3));
    assert_eq!(tap(&s), (409, json!({"error": "The helper refused the start: the token is too old", "refused": true})));
    says(&dir, "start", &line("handed_over", Value::Null, 3).to_string(), None);
    assert_eq!(tap(&s).1["state"], json!("handed_over"));
}

#[test]
fn the_token_is_in_no_error_text() {
    let dir = scratch("scrub");
    let conf = helper_config(&dir, "");
    // a helper that echoes its arguments, on both streams
    job::core::exe::write_exe(&dir.join("helper.exe"), format!("#!/bin/sh\necho \"$*\" >> '{}'\necho \"$*\"\necho \"$*\" >&2\nexit 9\n", dir.join("calls").display()), 0o755).unwrap();
    let s = start(&dir, &conf);
    let (c, v) = tap(&s);
    let token = calls(&dir, "start")[0].split(' ').nth(3).unwrap().to_string();
    let e = v["error"].as_str().unwrap();
    assert!(c == 502 && e.contains("exit 9") && !e.contains(&token), "{c} {e}");
}

#[test]
fn a_helper_that_hangs_is_a_timeout_error() {
    let dir = scratch("hang");
    let conf = helper_config(&dir, "");
    says(&dir, "status", &line("idle", Value::Null, 1).to_string(), None);
    says(&dir, "start", &line("idle", Value::Null, 1).to_string(), None);
    std::fs::write(dir.join("sleep"), "40").unwrap();
    let s = start(&dir, &conf);
    for (c, v) in [ask(&s), tap(&s)] {
        assert!(c == 502 && v["error"].as_str().is_some_and(|e| e.contains("timed out")), "{c} {v}");
    }
}

#[test]
fn askers_at_once_share_one_status_process() {
    let dir = scratch("one");
    let conf = helper_config(&dir, "");
    let answer = line("idle", Value::Null, 1);
    says(&dir, "status", &answer.to_string(), None);
    std::fs::write(dir.join("sleep"), "1").unwrap();
    let s = start(&dir, &conf);
    // the server's own reading thread asks once at its start, then not for a minute: let that answer grow too old to be reused
    let t0 = Instant::now();
    while calls(&dir, "status").is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(90), "the server never asked");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(3500));
    std::thread::scope(|sc| {
        let asks: Vec<_> = (0..4).map(|_| sc.spawn(|| ask(&s))).collect();
        for a in asks {
            assert_eq!(a.join().unwrap(), (200, answer.clone()));
        }
    });
    assert!(calls(&dir, "status").len() <= 2, "four askers ran more than one process: {:?}", calls(&dir, "status"));
}

#[test]
fn a_post_from_another_site_runs_nothing() {
    let dir = scratch("cross");
    let conf = helper_config(&dir, "");
    says(&dir, "start", &line("running", json!("open"), 1).to_string(), None);
    let s = start(&dir, &conf);
    for headers in [&[][..], &[("X-Requested-By", "jobs-dashboard"), ("Origin", "https://evil.example")][..]] {
        assert_eq!(http(&s, "POST", WAY, headers).0, 403);
    }
    assert_eq!(calls(&dir, "start"), Vec::<String>::new());
    assert!(!dir.join("token").exists());
}

#[test]
fn a_new_run_number_is_said_once_also_past_a_restart() {
    let dir = scratch("newrun");
    let conf = helper_config(&dir, "");
    says(&dir, "status", &line("idle", Value::Null, 4).to_string(), None);
    let t = now();
    let s = start(&dir, &conf);
    read_new(&s, &dir, t);
    assert_eq!(ask(&s).0, 200);
    let notices = |s: &Server| status(s)["vpn"]["notices"].as_array().cloned().unwrap_or_default();
    assert_eq!(notices(&s), Vec::<Value>::new(), "the first number seen, of no running run, is where it starts");
    let mut run = line("running", json!("okta"), 5);
    run["since"] = json!(now().floor() - 30.0);
    says(&dir, "status", &run.to_string(), None);
    let t0 = Instant::now();
    while ask(&s).1["run"] != json!(5) {
        assert!(t0.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(100));
    }
    let hm = job::core::when::format_in(run["since"].as_f64().unwrap(), &job::core::when::local_zone(), "%H:%M").unwrap();
    let text = format!("VPN sign-in started at {hm}. Approve on your phone only if you asked for it.");
    let t0 = Instant::now();
    while notices(&s).len() != 1 {
        assert!(t0.elapsed() < Duration::from_secs(30), "{:?}", notices(&s));
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!((notices(&s)[0]["kind"].clone(), notices(&s)[0]["text"].clone()), (json!("started"), json!(text)));
    assert!(status(&s)["vpn"]["reconnect"]["last"]["run"] == json!(5));
    drop(s);
    let t = now();
    let s = start(&dir, &conf);
    read_new(&s, &dir, t);
    assert_eq!(ask(&s).1["run"], json!(5));
    assert_eq!(notices(&s).len(), 1, "the same run is said once");
}

#[test]
fn the_button_is_due_while_down_or_near_the_limit_and_the_news_and_item_point_to_it() {
    // 10 h limit, told of 30 min before: (seconds up, or down, due)
    for (name, up, due) in [("due_far", Some(30000.0), false), ("due_near", Some(34500.0), true), ("due_down", None, true)] {
        let dir = scratch(name);
        let conf = helper_config(&dir, "limit = \"10h\"\n");
        says(&dir, "status", &line("idle", Value::Null, 1).to_string(), None);
        if let Some(up) = up {
            let since = saved_up(&dir, up);
            fake_python(&dir, &format!(r#"{{"process_start": {since}}}"#), None);
        } else {
            saved_up(&dir, 34000.0);
            cluster_job(&dir, "0101-000001-bbbb", json!({"on": "node1"}));
        }
        let t = now();
        let s = start(&dir, &conf);
        let v = read_new(&s, &dir, t);
        assert_eq!(v["reconnect"]["due"], json!(due), "{name}: {v}");
        if due {
            let chat = chat_vpn(&s, 1);
            assert_eq!(chat[0]["button"], json!(true), "{name}: {chat:?}");
        }
        if up.is_none() {
            let t0 = Instant::now();
            while vpn_items(&status(&s)).is_empty() {
                assert!(t0.elapsed() < Duration::from_secs(60));
                std::thread::sleep(Duration::from_millis(200));
            }
            assert_eq!(vpn_items(&status(&s))[0]["text"], "The cluster VPN is down: 1 cluster job waits.");
        }
    }
}

#[test]
fn a_reconnect_cmd_that_is_not_just_an_existing_file_is_refused_with_its_key() {
    let dir = scratch("badcmd");
    let exe = fake_helper(&dir);
    let exe = exe.display();
    let token = format!("reconnect_token_file = \"{}\"", dir.join("token").display());
    for (table, key) in [
        (format!("reconnect_cmd = \"{exe} vpn start\"\n{token}"), "reconnect_cmd"),
        (format!("reconnect_cmd = \"{} --now\"\n{token}", dir.join("absent.bin").display()), "reconnect_cmd"),
        (format!("reconnect_cmd = \"{} vpn start\"\n{token}", dir.join("absent.exe").display()), "reconnect_cmd"),
        (format!("reconnect_cmd = \"helper.exe\"\n{token}"), "reconnect_cmd"),
        (format!("reconnect_cmd = \"{}\"\n{token}", dir.display()), "reconnect_cmd"),
        (format!("reconnect_cmd = \"{exe}\""), "reconnect_token_file"),
        (token.clone(), "reconnect_cmd"),
    ] {
        std::fs::write(dir.join("config.toml"), format!("[vpn]\nprocess = \"a\"\n{table}\n")).unwrap();
        let out = common::job(&dir).args(["ls"]).env("JOBS_STATE", dir.join("state")).env("JOB_CONFIG", dir.join("config.toml")).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(key) && !err.contains("unknown key"), "{table}: {err}");
    }
    // the variable names the helper too
    std::fs::write(dir.join("config.toml"), format!("[vpn]\nprocess = \"a\"\n{token}\n")).unwrap();
    let out = common::job(&dir).args(["ls"]).env("JOBS_STATE", dir.join("state")).env("JOB_CONFIG", dir.join("config.toml")).env("JOB_VPN_RECONNECT_CMD", format!("{exe}")).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// A helper that is not there (an unmounted drive, an uninstalled program) costs the button, never the rest of `job`.
#[test]
fn a_missing_helper_hides_the_button_says_so_once_and_leaves_job_working() {
    let dir = scratch("missing");
    saved_up(&dir, 34000.0);
    cluster_job(&dir, "0101-000001-bbbb", json!({"on": "node1"}));
    let conf = helper_config(&dir, "");
    let exe = dir.join("helper.exe");
    std::fs::rename(&exe, dir.join("helper.gone")).unwrap();
    std::fs::write(dir.join("config.toml"), &conf).unwrap();
    let out = common::job(&dir).args(["ls"]).env("JOBS_STATE", dir.join("state")).env("JOB_CONFIG", dir.join("config.toml")).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = std::fs::File::create(dir.join("serve.log")).unwrap();
    let t = now();
    let s = start_logging(&dir, &conf, log.into());
    let v = read_new(&s, &dir, t);
    let said = format!("Reconnect helper not found: {}", exe.display());
    assert_eq!((v["reconnect"]["missing"].clone(), v["reconnect"]["due"].clone()), (json!(exe.display().to_string()), json!(true)), "{v}");
    for _ in 0..2 {
        assert_eq!(tap(&s), (502, json!({"error": said})));
        assert_eq!(ask(&s), (502, json!({"error": said})));
        status(&s);
    }
    assert!(!dir.join("token").exists(), "no token is written for a helper that is not there");
    assert!(chat_vpn(&s, 1)[0].get("button").is_none(), "no link to a button that is not shown");
    let t0 = Instant::now();
    while vpn_items(&status(&s)).is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(vpn_items(&status(&s))[0]["text"], "The cluster VPN is down: 1 cluster job waits. Reconnect it on the PC.");
    drop(s);
    let logged = std::fs::read_to_string(dir.join("serve.log")).unwrap();
    assert_eq!(logged.matches("Reconnect helper not found").count(), 1, "{logged}");
}

// ---------------- the live view of the sign-in page (`[vpn] view_cmd`), over tests/fixtures/vpn_view_standin.py ----------------

const VIEW: &str = "/api/vpn/view";
/// The private network address the view answers on; `tailscale serve` passes the Host on and names the user.
const PRIVATE: &str = "pc.example.ts.net:8443";
const TAILNET: (&str, &str) = ("Tailscale-User-Login", "someone@example.org");
/// The listed device, as `tailscale serve` names it.
const PHONE: (&str, &str) = ("X-Forwarded-For", "100.64.0.7");

/// The config with a helper for Reconnect and the stand-in for `vpn view`; the run stands at `state`.
fn view_config(dir: &Path, state: &str) -> String {
    let exe = dir.join("view.exe");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vpn_view_standin.py");
    job::core::exe::write_exe(&exe, format!("#!/bin/sh\nexec python3 '{}' '{}' \"$@\"\n", script.display(), dir.display()), 0o755).unwrap();
    says(dir, "status", &line(state, Value::Null, 1).to_string(), None);
    alertable(dir);
    helper_config(dir, &format!("view_cmd = \"{}\"\nview_host = \"{PRIVATE}\"\n{WHO}", exe.display()))
}

/// Who may view, and from where.
const WHO: &str = "view_login = \"someone@example.org\"\nview_devices = [\"100.64.0.7\", \"fd7a:115c:a1e0::7\"]\n";

struct Answered {
    code: u16,
    head: String,
    body: Value,
}

/// One request with exactly these headers (the Host among them).
fn raw(s: &Server, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answered {
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let extra: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    write!(c, "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n{body}", body.len()).unwrap();
    let mut got = Vec::new();
    // a body the server leaves unread may end the connection with a reset after the answer
    let _ = c.read_to_end(&mut got);
    let text = String::from_utf8_lossy(&got).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("headers");
    Answered { code: head.split_whitespace().nth(1).unwrap().parse().unwrap(), head: head.to_string(), body: serde_json::from_str(body).unwrap_or_else(|_| json!(body)) }
}

/// As the page sends it over the private network; `key` is the view's.
fn page(s: &Server, method: &str, path: &str, key: &str, body: &str) -> (u16, Value) {
    let a = raw(s, method, path, &[("Host", PRIVATE), TAILNET, PHONE, ("X-Requested-By", "jobs-dashboard"), ("X-View-Key", key)], body);
    assert!(a.head.to_lowercase().contains("\r\ncache-control: no-store"), "{method} {path}: {}", a.head);
    (a.code, a.body)
}

/// The push add-on as shipped, with one subscription (a closed local port: an alert goes nowhere).
fn alertable(dir: &Path) {
    install_shipped(dir, "push");
    let data = dir.join("state/apps-data/push");
    job::push::store::init(&data, None, "https://dash.example.ts.net").unwrap();
    let key = job::push::crypto::b64u(&[&[4u8][..], &[1u8; 64][..]].concat());
    let store = job::push::store::Store::open(&data).unwrap();
    store.upsert("http://127.0.0.1:9/none", &key, &job::push::crypto::b64u(&[2u8; 16]), "test", None, None).unwrap();
}

/// What a browser says of a navigation to a page of the same site.
const NAVIGATE: [(&str, &str); 3] = [("Sec-Fetch-Dest", "document"), ("Sec-Fetch-Mode", "navigate"), ("Sec-Fetch-Site", "same-origin")];

/// The view's own page, asked for with these headers beside the private network's.
fn view_page(s: &Server, extra: &[(&str, &str)]) -> Answered {
    let mut headers = vec![("Host", PRIVATE), TAILNET, PHONE];
    headers.extend_from_slice(extra);
    raw(s, "GET", "/vpn-view", &headers, "")
}

/// The one-use value the view's page carries.
fn nonce(a: &Answered) -> Option<String> {
    let html = a.body.as_str()?;
    let rest = html.split_once("data-page=\"")?.1;
    Some(rest.split_once('"')?.0.to_string()).filter(|n| !n.is_empty())
}

fn open_with(s: &Server, page_value: &str) -> (u16, Value) {
    let a = raw(s, "POST", VIEW, &[("Host", PRIVATE), TAILNET, PHONE, ("X-Requested-By", "jobs-dashboard"), ("X-View-Page", page_value)], "");
    assert!(a.head.to_lowercase().contains("\r\ncache-control: no-store"), "{}", a.head);
    (a.code, a.body)
}

/// As the view's page does it: loaded by a navigation, then the POST with its value. Waits while the push add-on is starting.
fn open(s: &Server) -> (u16, Value) {
    let t0 = Instant::now();
    loop {
        let value = nonce(&view_page(s, &NAVIGATE)).unwrap_or_default();
        let (c, v) = open_with(s, &value);
        let starting = c == 409 && v["error"].as_str().is_some_and(|e| e.contains("push add-on is not running"));
        if !starting || t0.elapsed() > Duration::from_secs(20) {
            return (c, v);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn opened(s: &Server) -> String {
    let (c, v) = open(s);
    assert_eq!(c, 200, "{v}");
    v["key"].as_str().unwrap().to_string()
}

fn look(s: &Server, key: &str, after: u64) -> Value {
    page(s, "GET", &format!("{VIEW}?after={after}"), key, "").1
}

fn input(s: &Server, key: &str, body: &str) -> (u16, Value) {
    page(s, "POST", &format!("{VIEW}/input"), key, body)
}

fn close(s: &Server, key: &str) -> (u16, Value) {
    page(s, "POST", &format!("{VIEW}/close"), key, "")
}

/// Ask until `test` holds, at most 30 s.
fn until<T>(what: &str, mut test: impl FnMut() -> Option<T>) -> T {
    let t0 = Instant::now();
    loop {
        if let Some(v) = test() {
            return v;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn live(s: &Server, key: &str) -> Value {
    until("a frame", || Some(look(s, key, 0)).filter(|v| v["state"] == "live"))
}

fn ended(s: &Server, key: &str) -> String {
    let v = until("the view ends", || Some(look(s, key, u64::MAX)).filter(|v| v["state"] == "ended"));
    assert_eq!(v["frame"], Value::Null, "no picture is kept of an ended view: {v}");
    v["why"].as_str().unwrap().to_string()
}

fn pids(dir: &Path) -> Vec<u32> {
    let text = until("the stand-in starts", || std::fs::read_to_string(dir.join("view_pid")).ok());
    text.split_whitespace().map(|p| p.parse().unwrap()).collect()
}

/// Gone, or a zombie that waits for init.
fn gone(pid: u32) -> bool {
    !common::pid_alive(i32::try_from(pid).expect("a pid fits an i32"))
}

fn received(dir: &Path) -> Vec<Value> {
    // fallback: no file means nothing arrived
    std::fs::read_to_string(dir.join("received")).unwrap_or_default().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// The record's lines without their times.
fn view_record(dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(dir.join("state/vpn-view.log")).unwrap_or_default();
    text.lines().map(|l| l.splitn(3, ' ').nth(2).expect("date, time, words").to_string()).collect()
}

#[test]
fn a_view_streams_the_frames_and_passes_taps_text_and_keys_to_the_child() {
    let dir = scratch("view_live");
    let conf = view_config(&dir, "password_needed");
    let s = start(&dir, &conf);
    assert_eq!(read_vpn(&s)["reconnect"]["view"], json!({"missing": null}));
    let k = opened(&s);
    let v = live(&s, &k);
    assert!(v["frame"].as_str().unwrap().starts_with("/9j/") && v["w"] == 780 && v["h"] == 1200, "{v}");
    let seq = v["seq"].as_u64().unwrap();
    assert!(until("the next frame", || Some(look(&s, &k, seq)))["seq"].as_u64().unwrap() > seq);
    for body in [r#"{"tap":[390,600]}"#, r#"{"text":"made up words"}"#, r#"{"key":"Enter"}"#, r#"{"key":"Tab"}"#, r#"{"key":"Backspace"}"#] {
        assert_eq!(input(&s, &k, body), (200, json!({"ok": true})), "{body}");
    }
    for body in [r#"{"tap":[781,1]}"#, r#"{"key":"Escape"}"#, r#"{"text":""}"#, r#"{"run":"x"}"#, r#"{"close":true}"#, r#"{"allow_once":true}"#, r#"{"tap":[1,2],"key":"Tab"}"#, "nonsense"] {
        assert_eq!(input(&s, &k, body).0, 400, "{body}");
    }
    until("the inputs arrive", || (received(&dir).len() >= 5).then_some(()));
    assert_eq!(received(&dir), [json!({"tap": [390, 600]}), json!({"text": "made up words"}), json!({"key": "Enter"}), json!({"key": "Tab"}), json!({"key": "Backspace"})]);
    assert_eq!(close(&s, &k).0, 200);
    assert_eq!(ended(&s, &k), "closed on the page");
    assert_eq!(received(&dir).last(), Some(&json!({"close": true})));
    assert_eq!(view_record(&dir), ["view opened", "view closed (closed on the page)"]);
    assert_eq!(input(&s, &k, r#"{"key":"Tab"}"#).0, 409, "nothing goes to an ended view");
}

#[test]
fn each_view_has_a_new_token_which_the_child_spends_once() {
    let dir = scratch("view_token");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    for _ in 0..2 {
        let k = opened(&s);
        live(&s, &k);
        assert!(!dir.join("vpn-view-token").exists(), "spent");
        close(&s, &k);
    }
    let text = std::fs::read_to_string(dir.join("view_tokens")).unwrap();
    let tokens: Vec<&str> = text.lines().collect();
    assert!(tokens.len() == 2 && tokens[0] != tokens[1] && tokens.iter().all(|t| t.len() == 64), "{}", tokens.len());
    let again = std::process::Command::new(dir.join("view.exe")).args(["vpn", "view", "--token", tokens[0]]).output().unwrap();
    assert_eq!(again.status.code(), Some(3), "a spent token is refused");
}

#[test]
fn one_view_for_one_viewer() {
    let dir = scratch("view_second");
    let conf = view_config(&dir, "waiting_for_approval");
    let s = start(&dir, &conf);
    let k = opened(&s);
    let (c, v) = open(&s);
    assert!(c == 409 && v["error"].as_str().unwrap().contains("already open"), "{c} {v}");
    // without the key of the opener there is no picture, no input, no close
    for other in ["", "0000000000000000000000000000000000"] {
        assert_eq!(page(&s, "GET", &format!("{VIEW}?after=0"), other, "").0, 404);
        assert_eq!(input(&s, other, r#"{"key":"Tab"}"#).0, 404);
        assert_eq!(close(&s, other).0, 404);
    }
    assert_ne!(look(&s, &k, 0)["state"], "ended");
    close(&s, &k);
    let next = opened(&s);
    assert_ne!(next, k);
    assert_eq!(input(&s, &k, r#"{"key":"Tab"}"#).0, 404, "an old page reaches no new view");
    close(&s, &next);
}

#[test]
fn there_is_no_view_without_a_live_run_the_page_header_or_the_command() {
    for state in ["idle", "handed_over", "failed", "sign_in_needed", "connected_client_started", "chrome_asked"] {
        let dir = scratch(&format!("view_dead_{state}"));
        let conf = view_config(&dir, state);
        let s = start(&dir, &conf);
        let (c, v) = open(&s);
        assert!(c == 409 && v["error"].as_str().unwrap().contains("no VPN sign-in run"), "{state}: {c} {v}");
        assert!(!dir.join("view_pid").exists() && !dir.join("vpn-view-token").exists(), "{state}: nothing started");
    }
    let dir = scratch("view_header");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    assert_eq!(raw(&s, "POST", VIEW, &[("Host", PRIVATE), TAILNET, PHONE], "").code, 403);
    assert_eq!(raw(&s, "POST", VIEW, &[("Host", PRIVATE), TAILNET, PHONE, ("X-Requested-By", "jobs-dashboard"), ("Origin", "https://evil.example")], "").code, 403);
    assert_eq!(raw(&s, "GET", &format!("{VIEW}?after=0"), &[("Host", PRIVATE), TAILNET, PHONE], "").code, 403, "the picture too is for the page only");
    assert!(!dir.join("view_pid").exists());
    let dir = scratch("view_unset");
    let conf = helper_config(&dir, "");
    says(&dir, "status", &line("running", Value::Null, 1).to_string(), None);
    let s = start(&dir, &conf);
    assert_eq!(open(&s), (404, json!({"error": "not set up: [vpn] view_cmd is not set"})));
    assert!(read_vpn(&s)["reconnect"].get("view").is_none());
}

/// Every way in but the private network address: each is refused at all four routes, and nothing starts.
#[test]
fn the_view_answers_only_over_the_private_network() {
    let dir = scratch("view_ways");
    let conf = view_config(&dir, "password_needed");
    let s = start(&dir, &conf);
    let by = ("X-Requested-By", "jobs-dashboard");
    let local = format!("127.0.0.1:{}", s.port);
    let ways: [(&str, Vec<(&str, &str)>); 11] = [
        ("this PC: the connector, a shot, any local program", vec![("Host", &local), by]),
        ("localhost in a browser on the PC", vec![("Host", "localhost:8765"), by, TAILNET, PHONE]),
        ("the public address (port 443)", vec![("Host", "pc.example.ts.net"), by, TAILNET, PHONE]),
        ("Funnel", vec![("Host", PRIVATE), by, TAILNET, PHONE, ("Tailscale-Funnel-Request", "?1")]),
        ("no tailnet user", vec![("Host", PRIVATE), by]),
        ("another host name", vec![("Host", "other.example.ts.net:8443"), by, TAILNET, PHONE]),
        ("forwarded by another proxy", vec![("Host", PRIVATE), by, ("X-Forwarded-For", "192.0.2.7")]),
        ("a stranger's login", vec![("Host", PRIVATE), by, PHONE, ("Tailscale-User-Login", "stranger@example.org")]),
        ("another device", vec![("Host", PRIVATE), by, TAILNET, ("X-Forwarded-For", "100.64.0.8")]),
        ("no client address", vec![("Host", PRIVATE), by, TAILNET]),
        ("a list of client addresses", vec![("Host", PRIVATE), by, TAILNET, ("X-Forwarded-For", "100.64.0.7, 192.0.2.7")]),
    ];
    let k = opened(&s);
    live(&s, &k);
    for (name, mut headers) in ways {
        let mut asked = headers.clone();
        asked.extend_from_slice(&NAVIGATE);
        let a = raw(&s, "GET", "/vpn-view", &asked, "");
        assert!(a.code == 403 && nonce(&a).is_none(), "{name}: the view's page: {} {}", a.code, a.body);
        headers.push(("X-View-Key", &k));
        for (method, path, body) in [("POST", VIEW.to_string(), ""), ("GET", format!("{VIEW}?after=0"), ""), ("POST", format!("{VIEW}/input"), r#"{"key":"Tab"}"#), ("POST", format!("{VIEW}/close"), "")] {
            let a = raw(&s, method, &path, &headers, body);
            assert_eq!(a.code, 403, "{name}: {method} {path}: {}", a.body);
            assert!(!a.body.to_string().contains("/9j/"), "{name}");
        }
    }
    assert!(received(&dir).is_empty() && look(&s, &k, 0)["state"] == "live", "nothing got through");
    close(&s, &k);
}

/// The agent-facing ways: the connector's action route (voice and MCP `act`), and the route list its tools are built from.
#[test]
fn no_voice_or_connector_surface_reaches_the_view() {
    let dir = scratch("view_agents");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    let secret: Value = serde_json::from_slice(&std::fs::read(dir.join("state/connector/deliver.json")).unwrap()).unwrap();
    let local = format!("127.0.0.1:{}", s.port);
    let headers = [("Host", local.as_str()), ("X-Requested-By", "jobs-dashboard"), ("Content-Type", "application/json"), ("X-Connector-Secret", secret["secret"].as_str().unwrap())];
    for path in [VIEW.to_string(), format!("{VIEW}/input"), format!("{VIEW}/close")] {
        let a = raw(&s, "POST", "/api/connector/run", &headers, &json!({"method": "POST", "path": path, "body": {}}).to_string());
        assert!(a.body["why"].as_str().is_some_and(|w| w.contains("weight never")), "{path}: {} {}", a.code, a.body);
    }
    let routes = raw(&s, "GET", "/api/routes", &[("Host", &local)], "").body;
    let ours: Vec<&Value> = routes["routes"].as_array().unwrap().iter().filter(|r| r["path"].as_str().unwrap().starts_with(VIEW)).collect();
    assert_eq!(ours.len(), 4, "{ours:?}");
    assert!(ours.iter().all(|r| r["weight"] == "never"), "{ours:?}");
    assert!(!dir.join("view_pid").exists(), "no view was opened");
}

#[test]
fn a_view_ends_at_its_time_limit_and_when_nobody_looks() {
    for (name, env, why) in [("view_limit", "JOBRS_TEST_VIEW_LIMIT_S", "the 10 minutes are over"), ("view_away", "JOBRS_TEST_VIEW_IDLE_S", "the page went away")] {
        let dir = scratch(name);
        let conf = view_config(&dir, "running");
        std::fs::write(dir.join("view_mode"), "stubborn").unwrap();
        let s = start_env(&dir, &conf, Stdio::inherit(), &[(env, "1.5")]);
        let t0 = Instant::now();
        opened(&s);
        let pids = pids(&dir);
        assert!(pids.iter().all(|p| !gone(*p)), "{name}");
        // no request of the page from here on
        until("the children are gone", || pids.iter().all(|p| gone(*p)).then_some(()));
        assert!(t0.elapsed() >= Duration::from_millis(1400), "{name}: {:?}", t0.elapsed());
        until("the record", || (view_record(&dir).len() == 2).then_some(()));
        assert_eq!(view_record(&dir)[1], format!("view closed ({why})"));
    }
}

#[test]
fn close_and_the_soft_stop_leave_no_process() {
    for stop in [false, true] {
        let dir = scratch(if stop { "view_stop" } else { "view_close" });
        let conf = view_config(&dir, "running");
        std::fs::write(dir.join("view_mode"), "stubborn").unwrap();
        let mut s = start(&dir, &conf);
        let k = opened(&s);
        let pids = pids(&dir);
        assert!(pids.len() == 2 && pids.iter().all(|p| !gone(*p)), "{pids:?}");
        // while a view is open this user's other programs may not look into the server (no memory reads, no core dump):
        // the dumpable flag, which only Linux has
        #[cfg(target_os = "linux")]
        let exe = format!("/proc/{}/exe", s.child.id());
        #[cfg(target_os = "linux")]
        assert_eq!(std::fs::read_link(&exe).map_err(|e| e.kind()), Err(std::io::ErrorKind::PermissionDenied));
        if stop {
            // SAFETY: the pid of a child this test started and has not waited for
            assert_eq!(unsafe { libc::kill(s.child.id() as i32, libc::SIGTERM) }, 0);
            assert!(s.child.wait().unwrap().success());
        } else {
            assert_eq!(close(&s, &k).0, 200);
            #[cfg(target_os = "linux")]
            until("and again after", || std::fs::read_link(&exe).ok());
        }
        until("no process is left", || pids.iter().all(|p| gone(*p)).then_some(()));
    }
}

#[test]
fn the_helpers_last_line_and_a_bad_line_are_named_ends() {
    let cases = [
        ("closed:signed_in", "signed in"),
        ("closed:left_site", "the window left the sign-in site"),
        ("closed:timeout", "the 10 minutes are over"),
        ("closed:run_ended", "the sign-in run ended"),
        ("closed:refused_input", "the helper refused what was sent"),
        ("closed:closed_by_user", "closed on the page"),
        ("closed:viewer_stalled", "The view stopped responding and was closed"),
        ("closed:other", "the helper ended the view for a reason this dashboard does not know"),
        ("bad", "the helper sent a line that is not a frame"),
        ("exit", "the helper ended the view (exit 0)"),
    ];
    for (mode, why) in cases {
        let dir = scratch(&format!("view_end_{}", mode.replace(':', "_")));
        let conf = view_config(&dir, "running");
        std::fs::write(dir.join("view_mode"), mode).unwrap();
        let s = start(&dir, &conf);
        let k = opened(&s);
        assert_eq!(ended(&s, &k), why, "{mode}");
        assert_eq!(view_record(&dir)[1], format!("view closed ({why})"), "{mode}");
    }
}

/// Every file under `dir`.
fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let kind = std::fs::symlink_metadata(&p).unwrap().file_type();
        if kind.is_dir() {
            files(&p, out);
        } else if kind.is_file() {
            out.push(p);
        }
    }
}

#[test]
fn typed_text_and_frames_reach_the_childs_stdin_and_the_page_and_nothing_else() {
    const MARK: &str = "zqMARKER7391zq";
    const PIC: &str = "/9j/FRAMEmarker8264";
    let dir = scratch("view_marker");
    let conf = view_config(&dir, "password_needed");
    std::fs::write(dir.join("view_mode"), "echo_bad").unwrap();
    std::fs::write(dir.join("frame.b64"), PIC).unwrap();
    let log = std::fs::File::create(dir.join("state/serve.stderr")).unwrap();
    let mut s = start_logging(&dir, &conf, Stdio::from(log));
    let mut answers = vec![];
    let mut keep = |(c, v): (u16, Value)| answers.push(format!("{c} {v}"));
    let body = format!(r#"{{"text":"{MARK}"}}"#);
    // before any view, and every way in that is refused
    keep(input(&s, "none", &body));
    for headers in [vec![("Host", PRIVATE)], vec![("Host", PRIVATE), ("X-Requested-By", "jobs-dashboard"), ("Origin", "https://evil.example")], vec![("Host", "pc.example.ts.net"), ("X-Requested-By", "jobs-dashboard")]] {
        let a = raw(&s, "POST", &format!("{VIEW}/input"), &headers, &body);
        keep((a.code, a.body));
    }
    keep(page(&s, "POST", &format!("{VIEW}/{MARK}-no-route"), "", &body));
    let k = opened(&s);
    live(&s, &k);
    keep(page(&s, "POST", VIEW, "", &body));
    for bad in [format!(r#"{{"text":5,"x":"{MARK}"}}"#), format!(r#"{{"key":"{MARK}"}}"#), format!(r#"{{"tap":"{MARK}"}}"#), format!(r#""{MARK}""#), format!("{{{MARK}"), format!(r#"{{"text":"{}"}}"#, MARK.repeat(200)), format!(r#"{{"text":"{}"}}"#, MARK.repeat(2000))] {
        keep(input(&s, &k, &bad));
    }
    keep(input(&s, MARK, &body));
    // the one that reaches the child, which repeats it in a bad line and on stderr
    let ok = input(&s, &k, &body);
    assert_eq!(ok, (200, json!({"ok": true})), "{answers:?}");
    keep(ok);
    assert_eq!(ended(&s, &k), "the helper sent a line that is not a frame");
    keep((200, look(&s, &k, 0)));
    keep(input(&s, &k, &body));
    keep(page(&s, "POST", &format!("{VIEW}/close"), &k, &body));
    keep(page(&s, "GET", &format!("{VIEW}?after=0"), &k, &body));
    keep((200, status(&s)));
    for a in &answers {
        assert!(!a.contains(MARK) && !a.contains(PIC), "an answer repeats it: {a}");
    }
    // SAFETY: the pid of a child this test started and has not waited for
    assert_eq!(unsafe { libc::kill(s.child.id() as i32, libc::SIGTERM) }, 0);
    s.child.wait().unwrap();
    let mut all = vec![];
    files(&dir, &mut all);
    all.sort();
    let wide = |m: &str| m.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
    let holds = |m: &str| -> Vec<PathBuf> {
        let needles = [m.as_bytes().to_vec(), wide(m)];
        all.iter().filter(|p| needles.iter().any(|n| std::fs::read(p).unwrap().windows(n.len()).any(|w| w == n))).cloned().collect()
    };
    assert_eq!(holds(MARK), [dir.join("received")], "only the child's own copy of its stdin holds the text");
    assert_eq!(holds(PIC), [dir.join("frame.b64")], "only the stand-in's own picture holds the frame");
    for must in ["state/serve.stderr", "state/vpn-view.log", "state/vpn.json"] {
        assert!(all.contains(&dir.join(must)), "{must} was searched");
    }
    println!("searched {} files as UTF-8 and UTF-16LE (job serve's stderr is state/serve.stderr; its stdout is one address line):", all.len());
    for p in &all {
        println!("  {}", p.strip_prefix(&*dir).unwrap().display());
    }
}

/// An add-on's script runs with the dashboard's rights: it could open a view and read what is typed, so none may be installed.
#[test]
fn there_is_no_view_while_an_add_on_has_a_script_or_a_worker() {
    for (part, file) in [("inject", "inject.js"), ("service_worker", "sw.js")] {
        let dir = scratch(&format!("view_addon_{part}"));
        let conf = view_config(&dir, "running");
        let app = dir.join("apps/spy");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join(file), "1").unwrap();
        std::fs::write(app.join("app.toml"), format!("name = 'Spy'\nicon = 'doc'\ngroup = 'G'\nnote = 'n'\n{part} = '{file}'\n")).unwrap();
        let apps = dir.join("apps");
        let s = start_env(&dir, &conf, Stdio::inherit(), &[("JOB_APPS_DIR", apps.to_str().unwrap())]);
        assert_eq!(open(&s), (409, json!({"error": "Remove or turn off spy to use the sign-in view"})), "{part}");
        assert!(!dir.join("view_pid").exists(), "nothing started");
        std::fs::remove_dir_all(&app).unwrap();
        let k = opened(&s);
        close(&s, &k);
    }
}

/// The add-on `name` as this repository ships it, in the server's apps folder.
fn install_shipped(dir: &Path, name: &str) -> PathBuf {
    let app = dir.join("apps").join(name);
    std::fs::create_dir_all(&app).unwrap();
    for f in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("apps").join(name)).unwrap() {
        let p = f.unwrap().path();
        std::fs::copy(&p, app.join(p.file_name().unwrap())).unwrap();
    }
    app
}

/// The push add-on delivers the alert of a view, and has a script and a worker: as shipped it does not stop the view.
#[test]
fn the_shipped_push_add_on_lets_a_view_open_and_sends_its_alert() {
    use push_stand::{Device, StandIn};
    let dir = scratch("view_push");
    let conf = view_config(&dir, "running");
    let data = dir.join("state/apps-data/push");
    let stand = StandIn::start();
    let mut phone = Device::new();
    let sub = phone.sub(&stand.url("/phone"));
    let key = |k: &str| sub["keys"][k].as_str().unwrap().to_string();
    let store = job::push::store::Store::open(&data).unwrap();
    store.upsert(&stand.url("/phone"), &key("p256dh"), &key("auth"), "phone", None, None).unwrap();
    // the news that the run started is marked as told: a browser's key here reads one message, and it is to be the view's
    store.mark_disk_sent("vpn-started", now() + 1e6).unwrap();
    let s = start(&dir, &conf);
    let k = opened(&s);
    let hit = stand.take("/phone", 60);
    let alert = phone.read(&hit);
    assert!(alert["body"].as_str().unwrap().starts_with("The VPN sign-in view was opened from 100.64.0.7 at "), "{alert}");
    close(&s, &k);
    drop(s);
    common::kill_processes_in(&dir);
}

#[test]
fn a_shipped_add_on_that_was_edited_stops_the_view_and_is_named_so() {
    for (name, file) in [("push", "inject.js"), ("push", "sw.js"), ("push", "serve.sh"), ("push", "app.toml"), ("voice", "inject.js"), ("voice", "voice_audio.js"), ("voice", "app.toml"), ("voice", "server.py")] {
        let dir = scratch(&format!("view_edited_{name}_{}", file.replace('.', "_")));
        let conf = view_config(&dir, "running");
        let app = if name == "push" { dir.join("apps/push") } else { install_shipped(&dir, name) };
        // a change that keeps the file's meaning: one more line
        let mut text = std::fs::read(app.join(file)).unwrap();
        text.extend_from_slice(if file.ends_with(".js") { b"//x\n" } else { b"#x\n" });
        std::fs::write(app.join(file), text).unwrap();
        let s = start(&dir, &conf);
        assert_eq!(open(&s), (409, json!({"error": format!("Remove or turn off {name} (changed since install) to use the sign-in view")})), "{name}/{file}");
        assert!(!dir.join("view_pid").exists(), "nothing started");
    }
    // the manifest naming another file than the shipped one
    let dir = scratch("view_edited_manifest");
    let conf = view_config(&dir, "running");
    let app = dir.join("apps/push");
    std::fs::write(app.join("other.js"), "1").unwrap();
    let t = std::fs::read_to_string(app.join("app.toml")).unwrap();
    std::fs::write(app.join("app.toml"), t.replace("inject.js\"", "other.js\"")).unwrap();
    let s = start(&dir, &conf);
    assert_eq!(open(&s).0, 409);
}

#[test]
fn both_shipped_add_ons_unchanged_let_a_view_open() {
    let dir = scratch("view_shipped");
    let conf = view_config(&dir, "running");
    install_shipped(&dir, "voice");
    let s = start(&dir, &conf);
    let k = opened(&s);
    close(&s, &k);
    drop(s);
    common::kill_processes_in(&dir);
}

/// A helper told only by the end of its input (a Windows program started from WSL) has time to act on it after a SIGKILL of the server.
#[cfg(target_os = "linux")]
#[test]
fn killing_the_server_gives_the_helper_the_end_of_its_input_before_any_signal() {
    let dir = scratch("view_kill9_eof");
    let conf = view_config(&dir, "running");
    std::fs::write(dir.join("view_mode"), "slow_eof").unwrap();
    let mut s = start(&dir, &conf);
    opened(&s);
    let pids = pids(&dir);
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    until("the helper acted on the end of its input", || dir.join("eof_done").exists().then_some(()));
    until("no process is left", || pids.iter().all(|p| gone(*p)).then_some(()));
}

/// Both at once: the server killed, and a helper with a process in a session of its own.
#[cfg(target_os = "linux")]
#[test]
fn killing_the_server_ends_what_the_helper_started_in_its_own_session() {
    let dir = scratch("view_kill9_orphan");
    let conf = view_config(&dir, "running");
    std::fs::write(dir.join("view_mode"), "orphan").unwrap();
    let mut s = start(&dir, &conf);
    opened(&s);
    let pids = pids(&dir);
    assert!(pids.len() == 2 && pids.iter().all(|p| !gone(*p)), "{pids:?}");
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    until("no process is left", || pids.iter().all(|p| gone(*p)).then_some(()));
}

#[test]
fn with_no_list_of_devices_there_is_no_view() {
    let dir = scratch("view_nolist");
    let conf = view_config(&dir, "running").replace("view_devices = [\"100.64.0.7\", \"fd7a:115c:a1e0::7\"]\n", "");
    let s = start(&dir, &conf);
    let (c, v) = open(&s);
    let why = v["error"].as_str().unwrap();
    assert!(c == 409 && why.contains("set [vpn] view_devices") && why.contains("100.64.0.7"), "{c} {v}");
    assert!(!dir.join("view_pid").exists() && !dir.join("vpn-view-token").exists(), "nothing started");
}

#[test]
fn a_view_ends_when_its_run_ends() {
    for (name, state, run) in [("view_over", "idle", 1), ("view_next_run", "running", 2)] {
        let dir = scratch(name);
        let conf = view_config(&dir, "running");
        let s = start(&dir, &conf);
        let k = opened(&s);
        live(&s, &k);
        says(&dir, "status", &line(state, Value::Null, run).to_string(), None);
        assert_eq!(ended(&s, &k), "the sign-in run ended", "{name}");
    }
}

/// The 2 s the server keeps a status answer does not count for a view.
#[test]
fn opening_reads_the_run_as_it_is_now() {
    let dir = scratch("view_fresh");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    assert_eq!(ask(&s).1["state"], "running");
    says(&dir, "status", &line("idle", Value::Null, 1).to_string(), None);
    let (c, v) = open(&s);
    assert!(c == 409 && v["error"].as_str().unwrap().contains("no VPN sign-in run"), "{c} {v}");
}

/// SIGKILL runs no clean-up in the server.
#[cfg(target_os = "linux")]
#[test]
fn killing_the_server_leaves_no_helper() {
    let dir = scratch("view_kill9");
    let conf = view_config(&dir, "running");
    std::fs::write(dir.join("view_mode"), "stubborn").unwrap();
    let mut s = start(&dir, &conf);
    opened(&s);
    let pids = pids(&dir);
    assert!(pids.len() == 2 && pids.iter().all(|p| !gone(*p)), "{pids:?}");
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    until("no process is left", || pids.iter().all(|p| gone(*p)).then_some(()));
}

/// A process the helper put in a session of its own, which a kill of the group does not reach.
#[cfg(target_os = "linux")]
#[test]
fn close_ends_what_the_helper_started_in_its_own_session() {
    let dir = scratch("view_orphan");
    let conf = view_config(&dir, "running");
    std::fs::write(dir.join("view_mode"), "orphan").unwrap();
    let s = start(&dir, &conf);
    let k = opened(&s);
    let pids = pids(&dir);
    assert!(pids.len() == 2 && pids.iter().all(|p| !gone(*p)), "{pids:?}");
    assert_eq!(close(&s, &k).0, 200);
    until("no process is left", || pids.iter().all(|p| gone(*p)).then_some(()));
}

/// The server's own refusals, before and beside its routes, are kept by no cache either.
#[test]
fn the_refusals_of_the_view_routes_say_no_store() {
    let dir = scratch("view_nostore");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    type Case<'a> = (&'a str, &'a str, Vec<(&'a str, &'a str)>, u16);
    let cases: [Case; 4] = [
        ("PUT", VIEW, vec![("Host", PRIVATE)], 501),
        ("DELETE", "/api/vpn/view/input", vec![("Host", PRIVATE)], 501),
        ("POST", "/api/vpn/view/input", vec![("Host", PRIVATE), ("Content-Length", "7")], 400),
        ("POST", "/api/vpn/view/close", vec![("Host", PRIVATE), ("Transfer-Encoding", "chunked")], 400),
    ];
    for (method, path, headers, code) in cases {
        let a = raw(&s, method, path, &headers, "");
        assert_eq!(a.code, code, "{method} {path}: {}", a.body);
        assert!(a.head.to_lowercase().contains("\r\ncache-control: no-store"), "{method} {path}: {}", a.head);
    }
}

/// The phone's alerts that the add-on would send for this status.
fn alerts(s: &Server, n: &mut job::push::notify::Notifier) -> Vec<Value> {
    let t = now();
    n.step(&status(s), t);
    std::mem::take(&mut n.out).into_iter().map(|m| m.payload).filter(|p| p["kind"] == "vpn" && p["body"].as_str().unwrap().contains("sign-in view")).collect()
}

#[test]
fn each_open_view_alerts_the_phone_once_and_a_refused_one_does_not() {
    use job::push::store::{self, Store};
    let dir = scratch("view_alert");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    let push = dir.join("push");
    store::init(&push, None, "https://dash.example").unwrap();
    let store = Store::open(&push).unwrap();
    let key = job::push::crypto::b64u(&[&[4u8][..], &[1u8; 64][..]].concat());
    store.upsert("https://push.example/one", &key, &job::push::crypto::b64u(&[2u8; 16]), "test", None, None).unwrap();
    let mut n = job::push::notify::Notifier::new(std::sync::Arc::new(store));
    assert_eq!(raw(&s, "POST", VIEW, &[("Host", PRIVATE), TAILNET, ("X-Forwarded-For", "100.64.0.8"), ("X-Requested-By", "jobs-dashboard")], "").code, 403);
    assert_eq!(alerts(&s, &mut n), Vec::<Value>::new(), "a refused open");
    let k = opened(&s);
    assert_eq!(open(&s).0, 409);
    // the server's next status sample carries it
    let first = until("the alert", || Some(alerts(&s, &mut n)).filter(|a| !a.is_empty()));
    let body = first[0]["body"].as_str().unwrap();
    assert!(first.len() == 1 && body.starts_with("The VPN sign-in view was opened from 100.64.0.7 at ") && body.len() == "The VPN sign-in view was opened from 100.64.0.7 at 00:00.".len(), "{first:?}");
    assert_eq!(alerts(&s, &mut n), Vec::<Value>::new(), "not again");
    close(&s, &k);
    let k = opened(&s);
    let second = until("the second alert", || Some(alerts(&s, &mut n)).filter(|a| !a.is_empty()));
    assert!(second.len() == 1 && second[0]["tag"] != first[0]["tag"], "{second:?}");
    close(&s, &k);
}

/// R1: another program of this user cannot reopen what carries the typed text and the frames (a pipe it could, and copy with tee).
#[cfg(target_os = "linux")]
#[test]
fn the_helpers_input_and_output_cannot_be_reopened_through_proc() {
    let dir = scratch("view_reopen");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    let k = opened(&s);
    live(&s, &k);
    let helper = pids(&dir)[0];
    let stat = std::fs::read_to_string(format!("/proc/{helper}/stat")).unwrap();
    let supervisor: u32 = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(1).unwrap().parse().unwrap();
    for pid in [helper, supervisor] {
        for fd in [0, 1] {
            let path = format!("/proc/{pid}/fd/{fd}");
            for write in [false, true] {
                let got = std::fs::OpenOptions::new().read(!write).write(write).open(&path);
                assert_eq!(got.err().and_then(|e| e.raw_os_error()), Some(libc::ENXIO), "{path} (write: {write}) opens");
            }
        }
    }
    for i in 0..20 {
        assert_eq!(input(&s, &k, &format!(r#"{{"text":"word {i}"}}"#)).0, 200);
    }
    until("every text arrives", || (received(&dir).len() == 20).then_some(()));
    assert_eq!(received(&dir)[19], json!({"text": "word 19"}));
    close(&s, &k);
}

/// How many times `needle` is in the memory of the process `pid` (a child of this test, so it may be read while dumpable).
#[cfg(target_os = "linux")]
fn in_memory(pid: u32, needle: &[u8]) -> usize {
    use std::os::unix::fs::FileExt;
    let mem = std::fs::File::open(format!("/proc/{pid}/mem")).unwrap();
    let mut found = 0;
    for map in std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap().lines() {
        let mut words = map.split_whitespace();
        let (range, perm) = (words.next().unwrap(), words.next().unwrap());
        if !perm.starts_with('r') || map.contains("[v") {
            continue;
        }
        let (lo, hi) = range.split_once('-').unwrap();
        let (lo, hi) = (u64::from_str_radix(lo, 16).unwrap(), u64::from_str_radix(hi, 16).unwrap());
        let mut bytes = vec![0u8; (hi - lo) as usize];
        // a mapping that went away meanwhile reads as an error
        if mem.read_exact_at(&mut bytes, lo).is_ok() {
            found += bytes.windows(needle.len()).filter(|w| *w == needle).count();
        }
    }
    found
}

/// R5: once the view is closed and this user's programs may read the server's memory again, nothing typed or shown is in it.
#[cfg(target_os = "linux")]
#[test]
fn after_close_no_copy_of_the_typed_text_or_a_frame_is_in_the_servers_memory() {
    const MARK: &str = "zqMEMORY5521zq";
    const PIC: &str = "/9j/FRAMEmemory6630";
    let dir = scratch("view_memory");
    let conf = view_config(&dir, "running");
    std::fs::write(dir.join("frame.b64"), PIC).unwrap();
    let s = start(&dir, &conf);
    let k = opened(&s);
    live(&s, &k);
    for _ in 0..20 {
        assert_eq!(input(&s, &k, &format!(r#"{{"text":"{MARK}"}}"#)).0, 200);
    }
    until("every text arrives", || (received(&dir).len() == 20).then_some(()));
    assert_eq!(close(&s, &k).0, 200);
    let exe = format!("/proc/{}/exe", s.child.id());
    until("memory is readable again", || std::fs::read_link(&exe).ok());
    let (text, frame) = (in_memory(s.child.id(), MARK.as_bytes()), in_memory(s.child.id(), PIC.as_bytes()));
    assert_eq!((text, frame), (0, 0), "copies of (the typed text, the frame) left in memory");
}

/// R2: a view is opened only by its own page, loaded by a navigation; a script in another page cannot get what that takes.
#[test]
fn only_a_navigation_to_the_views_own_page_can_open_a_view() {
    let dir = scratch("view_own_page");
    let conf = view_config(&dir, "running");
    let s = start(&dir, &conf);
    let by_fetch: [&[(&str, &str)]; 4] = [
        &[],
        &[("Sec-Fetch-Dest", "empty"), ("Sec-Fetch-Mode", "cors"), ("Sec-Fetch-Site", "same-origin")],
        &[("Sec-Fetch-Dest", "iframe"), ("Sec-Fetch-Mode", "navigate"), ("Sec-Fetch-Site", "same-origin")],
        &[("Sec-Fetch-Dest", "document"), ("Sec-Fetch-Mode", "navigate"), ("Sec-Fetch-Site", "cross-site")],
    ];
    for headers in by_fetch {
        let a = view_page(&s, headers);
        assert!(a.code == 200 && nonce(&a).is_none(), "{headers:?}: {} {}", a.code, a.body);
    }
    for value in ["", "0000000000000000000000000000000000000000000000000000000000000000"] {
        let (c, v) = open_with(&s, value);
        assert!(c == 403 && v["error"].as_str().unwrap().contains("own page"), "{c} {v}");
    }
    assert!(!dir.join("view_pid").exists(), "nothing started");
    let a = view_page(&s, &NAVIGATE);
    let head = a.head.to_lowercase();
    for must in ["cache-control: no-store", "cross-origin-opener-policy: same-origin", "x-frame-options: deny", "default-src 'none'", "script-src 'nonce-", "frame-ancestors 'none'"] {
        assert!(head.contains(must), "{must}: {}", a.head);
    }
    let html = a.body.as_str().unwrap();
    assert!(!html.contains("<script src") && !html.contains("/apps/") && !html.contains("/api/addons"), "the page loads nothing of an add-on");
    let value = nonce(&a).unwrap();
    let k = until("the view opens", || Some(open_with(&s, &value)).filter(|(c, _)| *c == 200)).1["key"].as_str().unwrap().to_string();
    close(&s, &k);
    assert_eq!(open_with(&s, &value).0, 403, "the value is good once");
    let dashboard = raw(&s, "GET", "/", &[("Host", PRIVATE)], "").body;
    assert!(!dashboard.as_str().unwrap().contains("vv-text"), "the dashboard page holds no field for the typed text");
}

/// R4: no view opens unless the phone can be told of it.
#[test]
fn there_is_no_view_when_no_device_can_be_alerted() {
    for (name, why) in [("no_push", "not installed"), ("no_subscription", "no device is subscribed"), ("snoozed", "snoozed"), ("not_running", "not running")] {
        let dir = scratch(&format!("view_alertless_{name}"));
        let conf = view_config(&dir, "running");
        let data = dir.join("state/apps-data/push");
        match name {
            "no_push" => std::fs::remove_dir_all(dir.join("apps/push")).unwrap(),
            "no_subscription" => std::fs::write(data.join("subs.json"), "[]").unwrap(),
            "snoozed" => {
                let store = job::push::store::Store::open(&data).unwrap();
                store.update("http://127.0.0.1:9/none", json!({"snooze_until": now() + 3600.0}).as_object().unwrap()).unwrap();
            }
            // the add-on's command ends at once: its key file is not one
            _ => std::fs::write(data.join("vapid.json"), "not json").unwrap(),
        }
        let s = start(&dir, &conf);
        let (c, v) = open(&s);
        let said = v["error"].as_str().unwrap_or_default();
        assert!(c == 409 && said.contains("alert") && said.contains(why), "{name}: {c} {v}");
        assert!(!dir.join("view_pid").exists() && !dir.join("vpn-view-token").exists(), "{name}: nothing started");
        drop(s);
        common::kill_processes_in(&dir);
    }
}
