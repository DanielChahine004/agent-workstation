//! The agents routes and commands end to end: `job serve` on an ephemeral port over the made-up Claude home of `tests/data/agents/`
//! (sessions kept alive by `sleep` processes), then the hook endpoint, the status blocks, screenshots, opening a link, the Go card's
//! routes and `job session`, `job who`, `job mcp`. Never port 8765; no real Claude, tmux or cmd.exe is started.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{home_fixture, Fixture};

const S1: &str = "11111111-1111-4111-8111-111111111111";
const S2: &str = "22222222-2222-4222-8222-222222222222";

struct Fx {
    server: Child,
    port: u16,
    env: Vec<(String, String)>,
    fixture: Fixture,
}

impl Fx {
    fn new(name: &str) -> Fx {
        Fx::with(name, &[])
    }

    /// `new`, with these environment settings for the server and every command.
    fn with(name: &str, more: &[(&str, &str)]) -> Fx {
        let fixture = home_fixture(name);
        let d = fixture.dir.clone();
        std::fs::write(d.join("roster.md"), "| Session title | Responsible for | Message when |\n|---|---|---|\n| Alpha session | the made-up widget fit | a result is ready |\n| Missing session | nothing | never |\n").unwrap();
        let mut env: Vec<(String, String)> = vec![
            ("JOBS_STATE".into(), d.join("state").display().to_string()),
            ("JOB_CONFIG".into(), d.join("config.toml").display().to_string()), // not written: defaults
            ("JOBRS_TEST_UNITS".into(), "1".into()),
            ("JOB_BACKUPS".into(), d.join("backups").display().to_string()),
            ("JOB_CLAUDE_HOMES".into(), fixture.home.join(".claude").display().to_string()),
            ("JOB_PROJECT_ROOTS".into(), fixture.home.join("Code").display().to_string()),
            ("JOBS_OPT".into(), d.join("opt").display().to_string()),
            ("JOB_ROSTER".into(), d.join("roster.md").display().to_string()),
            ("JOB_GO_CLI_DIR".into(), d.join("cli").display().to_string()),
        ];
        env.extend(more.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        std::fs::create_dir_all(d.join("state")).unwrap();
        let mut server = common::job(&d).args(["serve", "--port", "0"]).envs(env.clone()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, env, fixture }
    }

    fn raw(&self, req: &str) -> (u16, String, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), head.to_string(), body.to_string())
    }

    /// One request with `Connection: close`; `headers` replace nothing: a `Host` of `127.0.0.1:<port>` is added unless one is given.
    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (u16, String, String) {
        let mut r = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("Host")) {
            r += &format!("Host: 127.0.0.1:{}\r\n", self.port);
        }
        for (k, v) in headers {
            r += &format!("{k}: {v}\r\n");
        }
        if let Some(b) = body {
            r += &format!("Content-Length: {}\r\n\r\n{b}", b.len());
        } else {
            r += "\r\n";
        }
        self.raw(&r)
    }

    fn event(&self, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut h = vec![("X-Requested-By", "claude-hook"), ("Content-Type", "application/json")];
        h.extend_from_slice(headers);
        let (c, _, b) = self.req("POST", "/api/agent-event", &h, Some(body));
        (c, b)
    }

    fn status(&self, query: &str) -> Value {
        let (c, _, b) = self.req("GET", &format!("/api/status{query}"), &[], None);
        assert_eq!(c, 200, "{b}");
        serde_json::from_str(&b).unwrap()
    }

    fn status_until(&self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            let s = self.status("");
            if want(&s) {
                return s;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "the status never showed {what}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn job(&self, args: &[&str]) -> std::process::Output {
        common::job(&self.fixture.dir).args(args).envs(self.env.clone()).output().expect("run job")
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn text(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn the_status_carries_the_agents_and_their_versions() {
    if common::skip_without_systemd("the_status_carries_the_agents_and_their_versions") {
        return;
    }
    let fx = Fx::new("status");
    let s = fx.status("");
    let ids: Vec<&str> = s["agents"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&S1) && ids.contains(&S2), "{ids:?}");
    assert_eq!(s["agents_ver"].as_str().unwrap().len(), 12);
    assert!(s["agent_collisions"].is_array());
    assert!(s["agents_perf"]["first_ms"].is_number());
    // the open selector question of session 1, made per request
    let q = &s["questions"]["open"];
    assert_eq!(q.as_array().unwrap().len(), 1);
    assert_eq!((q[0]["session"].as_str(), q[0]["agent"].as_str()), (Some(S1), Some("Alpha session")));
    assert_eq!(q[0]["questions"][0]["question"], "Which reference should I use?");
    assert_eq!(s["headline"]["needs_you"], 1);
    // the delta: a page that holds this version does not get the list again; the questions and the collisions version stay
    let again = fx.status(&format!("?ahave={}", s["agents_ver"].as_str().unwrap()));
    assert!(again.get("agents").is_none() && again["agents_ver"] == s["agents_ver"] && again["questions"] == s["questions"]);
    assert!(s["slow_keys"].as_array().unwrap().iter().any(|k| k == "agent_collisions"));
    assert!(s["slow_keys"].as_array().unwrap().iter().any(|k| k == "questions"));
}

#[test]
fn the_hook_endpoint_guards_and_marks_a_session_as_needing_you() {
    if common::skip_without_systemd("the_hook_endpoint_guards_and_marks_a_session_as_needing_you") {
        return;
    }
    let fx = Fx::new("event");
    let ok = json!({"hook_event_name": "Notification", "message": "Claude needs your permission to use Bash", "session_id": S2}).to_string();
    let (c, b) = fx.event(&[], &ok);
    assert_eq!((c, serde_json::from_str::<Value>(&b).unwrap()), (200, json!({"ok": true, "known_session": true})));
    let stray = json!({"hook_event_name": "Notification", "message": "made up", "session_id": "00000000-0000-4000-8000-0000000000a1"}).to_string();
    assert_eq!(serde_json::from_str::<Value>(&fx.event(&[], &stray).1).unwrap(), json!({"ok": true, "known_session": false}));
    // the guards, in Python's order: host (this PC only), then the hook header and no Origin, then the body
    assert_eq!(fx.event(&[("Host", "evil.example")], "{}"), (403, "forbidden host".to_string()));
    assert_eq!(fx.event(&[("Host", "fixture.example.ts.net")], "{}"), (403, "forbidden host".to_string()), "not the tailnet name");
    assert_eq!(fx.req("POST", "/api/agent-event", &[], Some("{\"x\": 1}")).0, 403);
    assert_eq!(fx.req("POST", "/api/agent-event", &[("X-Requested-By", "jobs-dashboard")], Some("{}")).0, 403, "the page's header is not the hook's");
    assert_eq!(fx.event(&[("Origin", "http://127.0.0.1")], "{}"), (403, "forbidden".to_string()));
    assert_eq!(fx.event(&[], "not json"), (400, "bad json".to_string()));
    assert_eq!(fx.event(&[], "[1]"), (400, "bad json".to_string()));
    // too large: answered from the header, the body is not read
    let (c, _, b) = fx.raw(&format!("POST /api/agent-event HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: claude-hook\r\nContent-Length: 70000\r\n\r\n", fx.port));
    assert_eq!((c, b.as_str()), (413, "too large"));
    let (c, _, _) = fx.raw(&format!("POST /api/agent-event HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\nX-Requested-By: claude-hook\r\n\r\n", fx.port));
    assert_eq!(c, 411, "a body of unknown length is not read");
    let s = fx.status_until("session 2 needing you", |s| s["agents"].as_array().unwrap().iter().any(|a| a["id"] == S2 && a["needs_you"] == true));
    let a = s["agents"].as_array().unwrap().iter().find(|a| a["id"] == S2).unwrap();
    assert_eq!(a["needs_plain"], "Wants to run a command — approve?");
    assert_eq!(s["headline"]["needs_you"], 2);
}

#[test]
fn a_screenshot_is_served_for_a_week_and_an_unknown_one_is_404() {
    if common::skip_without_systemd("a_screenshot_is_served_for_a_week_and_an_unknown_one_is_404") {
        return;
    }
    let fx = Fx::new("shot");
    let s = fx.status("");
    let a = s["agents"].as_array().unwrap().iter().find(|a| a["id"] == S1).unwrap();
    let id = a["shots"][0]["id"].as_str().unwrap();
    let (c, head, body) = fx.req("GET", &format!("/api/shot/{S1}/{id}"), &[], None);
    assert_eq!((c, body.as_str()), (200, "hello world!"));
    assert!(head.to_lowercase().contains("cache-control: private, max-age=604800, immutable") && head.to_lowercase().contains("content-type: image/png"), "{head}");
    // the two answers are equal in everything but the `Date` header, which moves with the clock
    let unknown = |fx: &Fx| {
        let (c, h, b) = fx.req("GET", &format!("/api/shot/{S1}/0123456789abcdef"), &[], None);
        (c, h.lines().filter(|l| !l.to_lowercase().starts_with("date:")).collect::<Vec<_>>().join("\n"), b)
    };
    assert_eq!(unknown(&fx), (404, unknown(&fx).1, "not found".to_string()));
    assert_eq!(fx.req("GET", "/api/shot/short/0123456789abcdef", &[], None).0, 404);
    assert_eq!(fx.req("GET", &format!("/api/shot/{S1}/{id}"), &[("Host", "evil.example")], None).0, 403);
}

#[test]
fn opening_a_session_link_is_for_this_pc_only_and_only_for_the_agents_own_link() {
    if common::skip_without_systemd("opening_a_session_link_is_for_this_pc_only_and_only_for_the_agents_own_link") {
        return;
    }
    let fx = Fx::new("open");
    let page = [("X-Requested-By", "jobs-dashboard"), ("Content-Type", "application/json")];
    let (c, _, b) = fx.req("POST", "/api/open-session/nope", &page, Some("{}"));
    assert_eq!((c, serde_json::from_str::<Value>(&b).unwrap()), (404, json!({"ok": false, "why": "no link for this session"})));
    let (c, _, b) = fx.req("POST", "/api/open-session/nope", &[("Host", "fixture.example.ts.net"), page[0], page[1]], Some("{}"));
    assert_eq!((c, b.as_str()), (403, "this PC only"));
    assert_eq!(fx.req("POST", "/api/open-session/nope", &[], Some("{}")).0, 403, "no page header");
    // the fixture's sessions have no bridge link: even a known id has nothing to open
    let (c, _, b) = fx.req("POST", &format!("/api/open-session/{S1}"), &page, Some("{}"));
    assert_eq!((c, serde_json::from_str::<Value>(&b).unwrap()["ok"].clone()), (404, json!(false)));
}

#[test]
fn the_go_card_over_http_and_the_session_command() {
    if common::skip_without_systemd("the_go_card_over_http_and_the_session_command") {
        return;
    }
    // the Go card: by default a proposed session starts by itself (tests/session_auto.rs)
    let fx = Fx::with("go", &[("JOB_SESSION_NEEDS_GO", "true")]);
    let propose = fx.job(&["session", "propose", "--title", "PR manager", "--place", "wsl", "--dir", "/tmp", "--model", "claude-opus-5-5", "--prompt", "Do the thing.", "--why", "replaces the old one", "--by", "test"]);
    assert!(propose.status.success(), "{}", String::from_utf8_lossy(&propose.stderr));
    let out = text(&propose);
    let id = out.split_whitespace().next().unwrap().to_string();
    assert!(out.contains("ready: PR manager (wsl /tmp, claude-opus-5-5, auto); the user starts it with Go on the dashboard"), "{out}");
    assert!(text(&fx.job(&["session", "ls"])).contains(&format!("{id}  ready     PR manager (wsl /tmp, claude-opus-5-5)")));
    // the card's records, the Claude version a WSL start would run (none here), the folder a blank session starts in
    let (c, _, b) = fx.req("GET", "/api/session-go", &[], None);
    assert_eq!(c, 200);
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((v["records"][0]["id"].as_str(), v["records"][0]["prompt"].as_str(), v["records"][0]["status"].as_str()), (Some(id.as_str()), Some("Do the thing."), Some("ready")));
    assert!(v["wsl_cli"]["error"].as_str().unwrap().contains("no Claude binary"), "{v}");
    assert_eq!(v["new_dir"], fx.fixture.home.join("Code").display().to_string());
    // Go and New need the page's same-origin request and a one-use token: the dashboard's header alone is not enough
    let page = [("X-Requested-By", "jobs-dashboard"), ("Content-Type", "application/json")];
    let go = json!({"id": id, "shown": "0".repeat(64)}).to_string();
    for h in [vec![], vec![page[0]], vec![page[0], ("Sec-Fetch-Site", "cross-site")], vec![page[0], ("Sec-Fetch-Site", "same-origin")], vec![page[0], ("Sec-Fetch-Site", "same-origin"), ("X-Page-Token", "forged")]] {
        assert_eq!(fx.req("POST", "/api/session/go", &h, Some(&go)).0, 403, "{h:?}");
        assert_eq!(fx.req("POST", "/api/session/new", &h, Some("{\"place\":\"wsl\",\"dir\":\"/tmp\",\"model\":\"claude-opus-5-5\"}")).0, 403, "{h:?}");
    }
    assert_eq!(fx.req("POST", "/api/session/go", &[("X-Requested-By", "jobs-dashboard"), ("Host", "evil.example")], Some(&go)).0, 403);
    assert_eq!(text(&fx.job(&["session", "ls"])).lines().count(), 1, "nothing was started");
    // bodies: size, JSON, route
    assert_eq!(fx.req("POST", "/api/session/dismiss", &page, Some("not json")).0, 400);
    assert_eq!(fx.req("POST", "/api/session/dismiss", &page, Some(&format!("{{\"x\":\"{}\"}}", "a".repeat(5000)))).0, 413);
    assert_eq!(fx.req("POST", "/api/session/dismiss", &page, Some("{\"id\": 5}")).0, 400);
    assert_eq!(fx.req("POST", "/api/session/dismiss", &page, Some("{\"id\": \"ffffffff\"}")).0, 404);
    assert_eq!(fx.req("POST", "/api/session/other", &page, Some("{}")).0, 404);
    let (c, _, b) = fx.req("POST", "/api/session/dismiss", &page, Some(&json!({"id": id}).to_string()));
    assert_eq!((c, serde_json::from_str::<Value>(&b).unwrap()["status"].clone()), (200, json!("dismissed")));
    assert_eq!(fx.req("POST", "/api/session/dismiss", &page, Some(&json!({"id": id}).to_string())).0, 409);
    // the command line starts nothing and says why a proposal was refused
    let o = fx.job(&["session", "go", &id]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid choice: 'go' (choose from 'propose', 'ls', 'dismiss')"));
    let o = fx.job(&["session", "propose", "--title", "T", "--place", "wsl", "--dir", "/tmp", "--model", "nope", "--prompt", "x"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("job session: model must be one of"), "{}", String::from_utf8_lossy(&o.stderr));
    let o = fx.job(&["session", "propose", "--title", "T", "--place", "wsl", "--dir", "/tmp", "--model", "claude-opus-5-5"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("one of the arguments --prompt --prompt-file is required"));
    assert_eq!(fx.job(&["session", "dismiss", "ffffffff"]).status.code(), Some(1));
    // the page's own file is served
    let page_html = fx.req("GET", "/", &[], None).2;
    assert!(page_html.contains("sg-list") && page_html.contains("sgLoad"), "the Go card is in the page");
}

#[test]
fn who_reads_the_roster_the_headings_and_the_running_dashboard() {
    if common::skip_without_systemd("who_reads_the_roster_the_headings_and_the_running_dashboard") {
        return;
    }
    let fx = Fx::new("who");
    fx.status_until("agents", |s| s["agents"].as_array().is_some_and(|a| a.len() == 2));
    let mut env = fx.env.clone();
    env.push(("JOB_PORT".into(), fx.port.to_string()));
    let o = common::job(&fx.fixture.dir).arg("who").envs(env.clone()).output().unwrap();
    let t = text(&o);
    assert_eq!(o.status.code(), Some(0), "{t}");
    assert!(t.starts_with("Agents on this PC (roster: "), "{t}");
    assert!(t.contains("- Alpha session: the made-up widget fit. Now ("), "{t}");
    assert!(t.contains("): fitting the widget."), "{t}");
    assert!(t.contains("- Missing session [no live session]: nothing. Now: none written"), "{t}");
    let j = common::job(&fx.fixture.dir).args(["who", "--json"]).envs(env).output().unwrap();
    let rows: Value = serde_json::from_str(&text(&j)).unwrap();
    assert_eq!(rows[0]["title"], "Alpha session");
    assert_eq!(rows[0]["now"], "fitting the widget.");
    assert_eq!(rows[1]["flags"], json!(["no live session"]));
}

#[test]
fn mcp_answers_the_read_tools_over_stdio() {
    if common::skip_without_systemd("mcp_answers_the_read_tools_over_stdio") {
        return;
    }
    let fx = Fx::new("mcp");
    let mut child = common::job(&fx.fixture.dir).arg("mcp").envs(fx.env.clone()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let calls = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "agents_status", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "questions_status", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "job_log", "arguments": {"id": "../etc"}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "jobs_status", "arguments": {}}}),
    ];
    for c in &calls {
        writeln!(stdin, "{c}").unwrap();
    }
    drop(stdin);
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    assert!(child.wait().unwrap().success());
    let a: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(a.len(), 6, "one answer per request, none for the notification: {out}");
    assert_eq!(a[0]["result"]["serverInfo"]["name"], "jobs");
    assert_eq!(a[1]["result"]["tools"].as_array().unwrap().len(), 4);
    let ag = &a[2]["result"]["structuredContent"];
    assert_eq!(ag["agents"].as_array().unwrap().len(), 2);
    assert!(ag["agents"][0].get("ctx_hist").is_none() && ag["agents"][0].get("recent").is_none() && ag["agents"][0]["status_for"].is_string());
    assert_eq!(a[3]["result"]["structuredContent"]["open"].as_array().unwrap().len(), 1);
    assert_eq!(a[4]["result"]["isError"], true);
    assert_eq!(a[4]["result"]["content"][0]["text"], "error: bad job id");
    assert!(a[5]["result"]["structuredContent"]["jobs"].is_array());
}
