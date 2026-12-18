//! The seams between the stage 5 parts and the stage 4 code, end to end: `job serve` on an ephemeral port over the made-up Claude home of
//! `tests/data/agents/`. The docs part fills the nudge parking and the Waiting items (`nudge.parking`, `waiting`), the job-news hook
//! carries the upstream text for the upstream owner's session only, and `POST /api/upstream/tell` takes the page token of the nudge
//! template. Never port 8765; no real Claude, tmux, GitHub or Bugzilla is started or called.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{home_fixture, Fixture};

const S1: &str = "11111111-1111-4111-8111-111111111111";
const S2: &str = "22222222-2222-4222-8222-222222222222";
const NOW: f64 = 1_797_402_000.0;

struct Fx {
    server: Child,
    port: u16,
    _fixture: Fixture,
}

impl Fx {
    /// `before`: what to write into the state folder before the server starts.
    fn new(name: &str, owner: &str, before: impl Fn(&std::path::Path)) -> Fx {
        let fixture = home_fixture(name);
        let d = fixture.dir.clone();
        std::fs::write(d.join("roster.md"), "| Session title | Responsible for | Message when |\n|---|---|---|\n| Alpha session | the made-up widget fit | a result is ready |\n").unwrap();
        std::fs::create_dir_all(d.join("state")).unwrap();
        before(&d.join("state"));
        let env: Vec<(String, String)> = vec![
            ("JOBS_STATE".into(), d.join("state").display().to_string()),
            ("JOB_CONFIG".into(), d.join("config.toml").display().to_string()),
            ("JOBRS_TEST_UNITS".into(), "1".into()),
            ("JOB_BACKUPS".into(), d.join("backups").display().to_string()),
            ("JOB_CLAUDE_HOMES".into(), fixture.home.join(".claude").display().to_string()),
            ("JOB_PROJECT_ROOTS".into(), fixture.home.join("Code").display().to_string()),
            ("JOBS_OPT".into(), d.join("opt").display().to_string()),
            ("JOB_ROSTER".into(), d.join("roster.md").display().to_string()),
            ("JOB_UPSTREAM_OWNER".into(), owner.into()),
            ("JOB_GO_CLI_DIR".into(), d.join("cli").display().to_string()),
        ];
        let mut server = Command::new(env!("CARGO_BIN_EXE_job")).args(["serve", "--port", "0"]).envs(env).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(port, 8765, "never the live dashboard's port");
        Fx { server, port, _fixture: fixture }
    }

    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (u16, String) {
        let mut r = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n", self.port);
        for (k, v) in headers {
            r += &format!("{k}: {v}\r\n");
        }
        match body {
            Some(b) => r += &format!("Content-Length: {}\r\n\r\n{b}", b.len()),
            None => r += "\r\n",
        }
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(r.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_string())
    }

    fn json(&self, path: &str) -> Value {
        let (c, b) = self.req("GET", path, &[], None);
        assert_eq!(c, 200, "{path}: {b}");
        serde_json::from_str(&b).unwrap()
    }

    fn status_until(&self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            let s = self.json("/api/status");
            if want(&s) {
                return s;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "the status never showed {what}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn upstream_doc() -> Value {
    let c: Value = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/upstream/cases.json")).unwrap()).unwrap();
    let mut doc = c["block"]["doc"].clone();
    // fresh, so the text carries the news and no stale-check line
    doc["last"] = json!({"t": NOW as i64, "ok": true, "errors": [], "watched": 4});
    doc
}

#[test]
fn parking_reads_the_docs_part_and_the_plans_fill_from_the_agents_home() {
    if common::skip_without_systemd("parking_reads_the_docs_part_and_the_plans_fill_from_the_agents_home") {
        return;
    }
    let fx = Fx::new("s5-parking", "Alpha session", |_| {});
    let s = fx.status_until("the agents and the plan rows", |s| s["agents"].as_array().is_some_and(|a| a.len() >= 2) && s.get("plan_docs").is_some());
    // the correspondence reader works: parking is on, with no `off: ...` cause
    assert_eq!(s["nudge"]["parking"], "on", "{}", s["nudge"]);
    let alpha = s["plan_docs"].as_array().unwrap().iter().find(|r| r["name"] == "alpha").expect("the made-up project alpha");
    assert!(alpha["error"].is_null(), "{alpha}");
    assert!(alpha["text"].as_str().unwrap().contains("Alpha session"));
    // the plan rows and the agents are two blocks of one status
    assert!(s["agents"].as_array().unwrap().iter().any(|a| a["id"] == S1 && a["name"] == "Alpha session"));
}

#[test]
fn the_job_news_of_the_upstream_owner_carries_the_unread_news_and_no_other_session_gets_it() {
    if common::skip_without_systemd("the_job_news_of_the_upstream_owner_carries_the_unread_news_and_no_other_session_gets_it") {
        return;
    }
    let fx = Fx::new("s5-news", "Alpha session", |st| std::fs::write(st.join("upstream_watch.json"), upstream_doc().to_string()).unwrap());
    fx.status_until("the agents", |s| s["agents"].as_array().is_some_and(|a| a.len() >= 2));
    let mine = fx.json(&format!("/api/job-news?session={S1}&since=0"));
    let text = mine["upstream"].as_str().unwrap_or_else(|| panic!("the owner's job-news has no `upstream` key: {mine}"));
    assert!(text.starts_with("Upstream: 14 new replies"), "{text}");
    assert!(text.contains("After recording each in the ledger run `job upstream news --mark`."));
    assert!(mine["jobs"].is_array());
    let other = fx.json(&format!("/api/job-news?session={S2}&since=0"));
    assert!(other.get("upstream").is_none(), "{other}");
    assert!(fx.json("/api/job-news?session=nobody&since=0").get("upstream").is_none());
}

#[test]
fn a_damaged_upstream_file_is_told_to_the_owner_not_hidden() {
    if common::skip_without_systemd("a_damaged_upstream_file_is_told_to_the_owner_not_hidden") {
        return;
    }
    let fx = Fx::new("s5-news-bad", "Alpha session", |st| std::fs::write(st.join("upstream_watch.json"), "{ not json").unwrap());
    fx.status_until("the agents", |s| s["agents"].as_array().is_some_and(|a| a.len() >= 2));
    let mine = fx.json(&format!("/api/job-news?session={S1}&since=0"));
    assert!(mine["upstream"].as_str().is_some_and(|t| t.starts_with("Upstream news could not be read:")), "{mine}");
    assert!(fx.json(&format!("/api/job-news?session={S2}&since=0")).get("upstream").is_none());
}

#[test]
fn the_tell_button_takes_the_page_token_of_the_nudge_template() {
    if common::skip_without_systemd("the_tell_button_takes_the_page_token_of_the_nudge_template") {
        return;
    }
    let fx = Fx::new("s5-tell", "Alpha session", |_| {});
    fx.status_until("the agents", |s| s["agents"].as_array().is_some_and(|a| a.len() >= 2));
    let page = [("X-Requested-By", "jobs-dashboard"), ("Content-Type", "application/json"), ("Sec-Fetch-Site", "same-origin")];
    // no token: refused as Python's (golden 179)
    let (c, b) = fx.req("POST", "/api/upstream/tell", &page, Some("{}"));
    assert_eq!((c, serde_json::from_str::<Value>(&b).unwrap()), (403, json!({"ok": false, "why": "Only the dashboard page can send this. Tap the button again."})));
    // a token from the template, not marked same-origin: refused, and the token is not used up
    let tok = fx.json("/api/nudge-template")["token"].as_str().unwrap().to_string();
    let body = json!({"token": tok}).to_string();
    let not_marked = [("X-Requested-By", "jobs-dashboard"), ("Content-Type", "application/json")];
    assert_eq!(fx.req("POST", "/api/upstream/tell", &not_marked, Some(&body)).0, 403);
    // the page's request with the token: the token is good, and there is no unseen news to tell about
    let (c, b) = fx.req("POST", "/api/upstream/tell", &page, Some(&body));
    assert_eq!((c, serde_json::from_str::<Value>(&b).unwrap()), (409, json!({"ok": false, "why": "No unseen upstream news."})));
    // the refusal gave the token back; a request that gets through (even to a refusal of a kind that does not give it back) uses it once
    let (c, _) = fx.req("POST", "/api/upstream/tell", &page, Some(&body));
    assert_eq!(c, 409, "a refused request gave the token back");
}

#[test]
fn waiting_items_take_the_open_link_and_the_session_name_from_the_agents_block() {
    // job.py `waiting_items`: `open_url` and the agent's current title come from the agents list; an item whose session is not live has no link
    let rows = vec![json!({"waiting": [
        {"id": "w1", "t": 2.0, "session": "s1", "agent": "Old title", "text": "first", "project": "p"},
        {"id": "w2", "t": 1.0, "session": "gone", "agent": "Kept text", "text": "second", "project": "p"},
        {"id": "w3", "t": 3.0, "session": null, "agent": "No session", "text": "third", "project": "p"}]})];
    let agents = vec![json!({"id": "s1", "name": "Alpha session", "open_url": "https://claude.ai/code/abc"})];
    let out = job::web::docs::Docs::waiting_items(&rows, &agents, None);
    let by = |id: &str| out.iter().find(|w| w["id"] == id).unwrap().clone();
    assert_eq!((by("w1")["open_url"].clone(), by("w1")["agent"].clone()), (json!("https://claude.ai/code/abc"), json!("Alpha session")));
    assert_eq!((by("w2")["open_url"].clone(), by("w2")["agent"].clone()), (Value::Null, json!("Kept text")));
    assert_eq!(by("w3")["open_url"], Value::Null);
    assert_eq!(out.iter().map(|w| w["id"].as_str().unwrap()).collect::<Vec<_>>(), ["w2", "w1", "w3"], "oldest first");
}
