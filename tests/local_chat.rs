//! The chat view's routes for a local-model session, end to end: `job serve` on an ephemeral port over a made-up local session in
//! the state folder (a `sleep` process stands for the agent). Never port 8765; no model and no real Claude is started.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::{home_fixture, Fixture};

const ME: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const PEER: &str = "92482d1d-2222-4222-8222-222222222222";
const SAY_PREFIX: &str = "Typed in the dashboard's Chat box (normally by the user; the dashboard cannot prove who typed it):";

struct Fx {
    server: Child,
    port: u16,
    local: PathBuf,
    agents: Vec<Child>,
    _fixture: Fixture,
}

impl Drop for Fx {
    fn drop(&mut self) {
        for c in self.agents.iter_mut().chain([&mut self.server]) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn start_of(pid: u32) -> String {
    let t = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    t.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().to_string()
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// Registers a session whose process is a `sleep`; returns the process.
fn register(local: &Path, sid: &str, name: &str, status: &str) -> Child {
    let c = Command::new("sleep").arg("600").spawn().unwrap();
    let ms = now() * 1000.0 - 70_000.0;
    let reg = json!({"sessionId": sid, "pid": c.id(), "procStart": start_of(c.id()), "cwd": "/srv/demo", "status": status,
                     "statusUpdatedAt": ms, "startedAt": ms, "entrypoint": "local-agent", "kind": "interactive", "name": name});
    std::fs::write(local.join("sessions").join(format!("{}.json", c.id())), reg.to_string()).unwrap();
    std::fs::write(local.join("inbox").join(format!("{sid}.jsonl")), "").unwrap();
    c
}

fn line(kind: &str, t: &str, content: Value) -> String {
    let mut m = json!({"role": kind, "content": content});
    if kind == "assistant" {
        m["model"] = json!("local//srv/models/qwen-27b.gguf");
    }
    format!("{}\n", json!({"parentUuid": null, "type": kind, "sessionId": ME, "timestamp": t, "cwd": "/srv/demo", "message": m}))
}

fn call(id: &str, name: &str, input: Value) -> Value {
    json!([{"type": "tool_use", "id": id, "name": name, "input": input}])
}

fn result(id: &str, text: &str, bad: bool) -> Value {
    json!([{"type": "tool_result", "tool_use_id": id, "content": text, "is_error": bad}])
}

fn peer(from: &str, text: &str) -> Value {
    json!(format!("Message from the session \"{from}\" (an agent, not the user), sent with job tell; reply with job tell \"{from}\" TEXT:\n{text}"))
}

fn transcript() -> String {
    let t = |s: u32| format!("2026-12-20T10:00:{s:02}.000Z");
    [
        line("user", &t(0), json!("Ask the rebuild what 2+2 is.")),
        line("assistant", &t(1), call("c1", "SendMessage", json!({"to": "Rust workstation", "text": "what is 2+2?"}))),
        line("user", &t(2), result("c1", "SendMessage: not sent: no open session named Rust workstation; did you mean: Rust workstation rebuild", true)),
        line("assistant", &t(3), call("c2", "SendMessage", json!({"to": "Rust workstation rebuild", "text": "what is 2+2?"}))),
        line("user", &t(4), result("c2", "sent to Rust workstation rebuild", false)),
        line("assistant", &t(5), json!([{"type": "text", "text": "Waiting for the reply."}])),
        line("user", &t(6), peer("session-92482d1d", "4")),
        line("user", &t(7), peer("session-deadbeef", "hello")),
        line("assistant", &t(8), call("c3", "Bash", json!({"command": "false"}))),
        line("user", &t(9), result("c3", "the command failed", true)),
        line("assistant", &t(10), call("c4", "Read", json!({"file_path": "/srv/demo/notes.txt"}))),
        line("user", &t(11), result("c4", "one", false)),
        line("user", &t(12), json!(format!("{SAY_PREFIX}\nand 3+3?"))),
    ]
    .concat()
}

/// `job serve` on a free port over the fixture's state.
fn serve(fixture: &Fixture) -> (Child, u16) {
    let d = fixture.dir.clone();
    let home = fixture.home.clone();
    let env: Vec<(String, String)> = vec![
        ("JOBS_STATE".into(), d.join("state").display().to_string()),
        ("JOB_CONFIG".into(), d.join("config.toml").display().to_string()),
        ("JOBRS_TEST_UNITS".into(), "1".into()),
        ("JOB_BACKUPS".into(), d.join("backups").display().to_string()),
        ("JOB_CLAUDE_HOMES".into(), home.join(".claude").display().to_string()),
        ("JOB_PROJECT_ROOTS".into(), home.join("Code").display().to_string()),
        ("JOBS_OPT".into(), d.join("opt").display().to_string()),
        ("JOB_ROSTER".into(), d.join("roster.md").display().to_string()),
    ];
    let mut server = common::job(&d).args(["serve", "--port", "0"]).envs(env).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
    let mut first = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    assert_ne!(port, 8765, "never the live dashboard's port");
    (server, port)
}

impl Fx {
    fn new(name: &str, status: &str) -> Fx {
        let fixture = home_fixture(name);
        let d = fixture.dir.clone();
        let local = d.join("state/agents/local");
        for p in ["sessions", "projects/-srv-demo", "inbox", "alive"] {
            std::fs::create_dir_all(local.join(p)).unwrap();
        }
        let mut agents = vec![register(&local, ME, "Local Qwen", status), register(&local, PEER, "Rust workstation rebuild", "idle")];
        std::fs::write(local.join(format!("projects/-srv-demo/{ME}.jsonl")), transcript()).unwrap();
        std::fs::write(local.join(format!("projects/-srv-demo/{PEER}.jsonl")), "").unwrap();
        let (server, port) = serve(&fixture);
        agents.shrink_to_fit();
        let fx = Fx { server, port, local, agents, _fixture: fixture };
        let t0 = Instant::now();
        while !fx.get("/api/status").1["agents"].as_array().is_some_and(|a| a.iter().any(|x| x["id"] == PEER)) {
            assert!(t0.elapsed() < Duration::from_secs(30), "the status never listed the session");
            std::thread::sleep(Duration::from_millis(200));
        }
        fx
    }

    fn raw(&self, req: String) -> (u16, Value) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, serde_json::from_str(body).unwrap_or_else(|_| json!(body)))
    }

    fn get(&self, path: &str) -> (u16, Value) {
        self.raw(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", self.port))
    }

    fn post(&self, path: &str, body: &str) -> (u16, Value) {
        self.raw(format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nX-Requested-By: jobs-dashboard\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", self.port, body.len()))
    }

    fn chat(&self) -> Value {
        let (code, v) = self.get(&format!("/api/local-chat/{ME}"));
        assert_eq!(code, 200, "{v}");
        v
    }
}

#[test]
fn the_chat_lists_the_transcript_with_names_and_plain_outcomes() {
    if common::skip_without_systemd("the_chat_lists_the_transcript_with_names_and_plain_outcomes") {
        return;
    }
    let fx = Fx::new("lc_items", "idle");
    let inbox = fx.local.join(format!("inbox/{ME}.jsonl"));
    // one line the transcript already holds (delivered) and one it does not (queued)
    let lines = [json!({"t": 1.0, "from": "dashboard", "kind": "message", "text": format!("{SAY_PREFIX}\nand 3+3?")}),
                 json!({"t": 2.0, "from": "session-92482d1d", "kind": "tell", "text": "one more thing"})];
    std::fs::write(&inbox, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    let c = fx.chat();
    assert_eq!((c["name"].as_str(), c["state"].as_str(), c["model"].as_str()), (Some("Local Qwen"), Some("idle"), Some("qwen-27b")), "{c}");
    let items = c["items"].as_array().unwrap();
    let kinds: Vec<&str> = items.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["user", "tool", "tool", "said", "peer", "peer", "tool", "tool", "user"], "{c}");
    assert_eq!(items[0]["text"], "Ask the rebuild what 2+2 is.");
    assert_eq!(items[0]["delivered"], false, "the task did not come through the inbox");
    assert_eq!(items[1]["send"], json!({"to": "Rust workstation", "outcome": "not_sent", "why": "no open session with that name", "hint": "Rust workstation rebuild"}));
    assert_eq!(items[1]["bad"], true);
    assert_eq!(items[2]["send"]["outcome"], "sent");
    assert_eq!(items[2]["send"]["to"], "Rust workstation rebuild");
    assert_eq!(items[4]["from"], "Rust workstation rebuild", "a session id is shown as the session's name");
    assert_eq!(items[4]["text"], "4");
    assert_eq!(items[5]["from"], "another session", "an id no session has is never shown");
    assert_eq!((items[6]["head"].as_str(), items[6]["bad"].as_bool()), (Some("Ran a command"), Some(true)));
    assert_eq!((items[7]["head"].as_str(), items[7]["result"].as_str()), (Some("Read notes.txt"), Some("one")));
    assert_eq!((items[8]["text"].as_str(), items[8]["delivered"].as_bool()), (Some("and 3+3?"), Some(true)), "the dashboard's own first line is not shown");
    assert_eq!(c["queued"], json!([{"t": 2.0, "from": "Rust workstation rebuild", "text": "one more thing"}]));
    assert!(!c.to_string().contains("session-92482d1d") && !c.to_string().contains("deadbeef"), "no raw id: {c}");
    assert_eq!(fx.get("/api/local-chat/none").0, 404);
}

#[test]
fn the_state_and_last_sign_come_from_the_agents_process() {
    if common::skip_without_systemd("the_state_and_last_sign_come_from_the_agents_process") {
        return;
    }
    let mut fx = Fx::new("lc_state", "busy");
    let beat = fx.local.join(format!("alive/{ME}"));
    std::fs::write(&beat, format!("{}", now() - 4.0)).unwrap();
    let c = fx.chat();
    assert_eq!(c["state"], "working");
    let (sign, secs) = (c["sign_s"].as_u64().unwrap(), c["working_s"].as_u64().unwrap());
    assert!((3..=8).contains(&sign), "{c}");
    assert!((68..=90).contains(&secs), "the status changed 70 s ago: {c}");
    assert_eq!(c["silent"], false);
    std::fs::write(&beat, format!("{}", now() - 100.0)).unwrap();
    assert_eq!(fx.chat()["silent"], true);
    // the card and the Map tile read the same silence from the status sample
    let t0 = Instant::now();
    while !fx.get("/api/status").1["agents"].as_array().unwrap().iter().any(|a| a["id"] == ME && a["silent"] == true) {
        assert!(t0.elapsed() < Duration::from_secs(30), "the status never says the session is silent");
        std::thread::sleep(Duration::from_millis(200));
    }
    std::fs::remove_file(&beat).unwrap();
    let c = fx.chat();
    assert_eq!((c["sign_s"].clone(), c["silent"].clone()), (Value::Null, json!(false)), "no record is not silence: {c}");
    fx.agents[0].kill().unwrap();
    fx.agents[0].wait().unwrap();
    let c = fx.chat();
    assert_eq!((c["state"].clone(), c["stopped"].clone()), (json!("ended"), json!(true)), "killed, not ended on purpose: {c}");
}

#[test]
fn a_question_is_listed_with_its_options_and_a_tapped_answer_reads_as_queued() {
    if common::skip_without_systemd("a_question_is_listed_with_its_options_and_a_tapped_answer_reads_as_queued") {
        return;
    }
    let fx = Fx::new("lc_question", "waiting");
    // longer than the 400 characters the card keeps of a question: the chat shows it whole and must still be able to answer it
    let long = format!("Which file? {}", "The two limits differ. ".repeat(30));
    let ask = call("q1", "AskUserQuestion", json!({"questions": [{"question": long, "header": "", "multiSelect": false, "options": [{"label": "a.py"}, {"label": "b.py"}]}]}));
    let p = fx.local.join(format!("projects/-srv-demo/{ME}.jsonl"));
    // the dashboard lists only a question asked since the session's process started
    std::fs::write(&p, format!("{}{}", transcript(), line("assistant", &jiff::Timestamp::now().to_string(), ask))).unwrap();
    let c = fx.chat();
    assert_eq!(c["state"], "waiting");
    let q = c["items"].as_array().unwrap().last().unwrap().clone();
    assert_eq!((q["kind"].as_str(), q["id"].as_str(), q["text"].as_str()), (Some("question"), Some("q1"), Some(long.as_str())), "{c}");
    assert_eq!(q["options"], json!(["a.py", "b.py"]));
    assert_eq!(q["answer"], Value::Null);
    // the answer route knows a question once the dashboard's sample lists it: until then the page must not offer the tap
    let t0 = Instant::now();
    while fx.chat()["items"].as_array().unwrap().last().unwrap()["answerable"] != true {
        assert!(t0.elapsed() < Duration::from_secs(30), "never answerable");
        std::thread::sleep(Duration::from_millis(200));
    }
    // the page names the question by the key the chat gives with it
    let key = fx.chat()["items"].as_array().unwrap().last().unwrap()["key"].as_str().unwrap_or(&long).to_string();
    let (code, v) = fx.post("/api/voice-question/q1/answer", &json!({"session": ME, "answers": {key: "a.py"}}).to_string());
    assert_eq!(code, 200, "offered means it is taken: {v}");
    let c = fx.chat();
    assert_eq!(c["items"].as_array().unwrap().last().unwrap()["answer"], json!({"text": "a.py", "taken": false}), "{c}");
}

#[test]
fn two_messages_in_a_row_both_reach_a_local_agent() {
    if common::skip_without_systemd("two_messages_in_a_row_both_reach_a_local_agent") {
        return;
    }
    let fx = Fx::new("lc_say", "busy");
    for text in ["first", "second"] {
        let token = fx.get("/api/nudge-template").1["token"].as_str().unwrap().to_string();
        let (code, v) = fx.post("/api/say", &json!({"session": ME, "message": text, "token": token}).to_string());
        assert_eq!(code, 200, "{text}: {v}");
    }
    let t0 = Instant::now();
    loop {
        let q: Vec<String> = fx.chat()["queued"].as_array().unwrap().iter().map(|x| x["text"].as_str().unwrap().to_string()).collect();
        if q.len() == 2 {
            assert!(q.contains(&"first".to_string()) && q.contains(&"second".to_string()), "{q:?}");
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "queued: {q:?}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn end_session_stops_the_agents_process_once() {
    if common::skip_without_systemd("end_session_stops_the_agents_process_once") {
        return;
    }
    let mut fx = Fx::new("lc_end", "idle");
    let (code, v) = fx.post(&format!("/api/local-chat/{ME}/end"), "");
    assert_eq!(code, 200, "{v}");
    let t0 = Instant::now();
    while fx.agents[0].try_wait().unwrap().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(10), "the agent still runs");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(fx.agents[1].try_wait().unwrap().is_none(), "only this session's process");
    let c = fx.chat();
    assert_eq!((c["state"].clone(), c["stopped"].clone()), (json!("ended"), json!(false)), "ended by the user: {c}");
    let (code, v) = fx.post(&format!("/api/local-chat/{ME}/end"), "");
    assert_eq!(code, 409, "{v}");
    assert!(v["why"].as_str().unwrap().contains("already ended"), "{v}");
}

#[test]
fn a_question_the_dashboard_does_not_list_is_not_answerable() {
    if common::skip_without_systemd("a_question_the_dashboard_does_not_list_is_not_answerable") {
        return;
    }
    // an idle session has nothing in flight, so the answer route would refuse its old question
    let fx = Fx::new("lc_stale", "idle");
    let ask = call("q9", "AskUserQuestion", json!({"questions": [{"question": "Old?", "options": [{"label": "yes"}]}]}));
    let p = fx.local.join(format!("projects/-srv-demo/{ME}.jsonl"));
    std::fs::write(&p, format!("{}{}", transcript(), line("assistant", "2026-12-20T10:00:13.000Z", ask))).unwrap();
    assert_eq!(fx.chat()["items"].as_array().unwrap().last().unwrap()["answerable"], false);
}

#[test]
fn the_card_says_who_asked_and_shows_no_wrapper() {
    if common::skip_without_systemd("the_card_says_who_asked_and_shows_no_wrapper") {
        return;
    }
    let fx = Fx::new("lc_asked", "idle");
    let p = fx.local.join(format!("projects/-srv-demo/{ME}.jsonl"));
    let asked = |want: &str| -> Value {
        let t0 = Instant::now();
        loop {
            let agents = fx.get("/api/status").1["agents"].clone();
            let me = agents.as_array().unwrap().iter().find(|a| a["id"] == ME).expect("listed").clone();
            if me["asked"] == want {
                return me;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "asked is {} from {}, not {want:?}", me["asked"], me["asked_from"]);
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let add = |m: Value| {
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(line("user", &jiff::Timestamp::now().to_string(), m).as_bytes()).unwrap();
    };
    add(peer("session-92482d1d", "Please check the timeout in the runner now"));
    let me = asked("Please check the timeout in the runner now");
    assert_eq!(me["asked_from"], "Rust workstation rebuild", "{me}");
    add(json!(format!("{SAY_PREFIX}\nRead the runner first and then tell me")));
    let me = asked("Read the runner first and then tell me");
    assert_eq!(me["asked_from"], Value::Null, "the user's own message has no other sender: {me}");
}

/// The status sample's record of `ME`, once `want` holds for it.
fn listed(fx: &Fx, within: Duration, what: &str, want: impl Fn(&Value) -> bool) -> Value {
    let t0 = Instant::now();
    loop {
        let agents = fx.get("/api/status").1["agents"].clone();
        let me = agents.as_array().into_iter().flatten().find(|a| a["id"] == ME).cloned().unwrap_or(Value::Null);
        if want(&me) {
            return me;
        }
        assert!(t0.elapsed() < within, "{what}: {me}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_session_whose_process_is_gone_stays_listed_as_ended_also_after_a_restart() {
    if common::skip_without_systemd("a_session_whose_process_is_gone_stays_listed_as_ended_also_after_a_restart") {
        return;
    }
    let mut fx = Fx::new("lc_killed", "busy");
    std::fs::write(fx.local.join(format!("alive/{ME}")), format!("{}", now() - 2.0)).unwrap();
    // not reaped: a process that has died but is still in the table is as dead as one that is gone
    fx.agents[0].kill().unwrap();
    let ended = |a: &Value| a["closed"] == true && a["name"] == "Local Qwen" && a["entrypoint"] == "local-agent";
    listed(&fx, Duration::from_secs(20), "killed while the dashboard runs", ended);
    fx.agents[0].wait().unwrap();
    // the dashboard stops, loses what it had seen and starts again, as after a restart of the PC: the agent's files are all that is left
    fx.server.kill().unwrap();
    fx.server.wait().unwrap();
    std::fs::remove_file(fx._fixture.dir.join("state/agents_gone.json")).unwrap();
    let (server, port) = serve(&fx._fixture);
    fx.server = server;
    fx.port = port;
    let me = listed(&fx, Duration::from_secs(30), "dead before the dashboard started", ended);
    assert!((0.0..60.0).contains(&(now() - me["status_t"].as_f64().unwrap())), "kept from when it ended: {me}");
    assert_eq!(fx.chat()["state"], "ended");
}

#[test]
fn a_reused_call_id_does_not_answer_a_new_question() {
    if common::skip_without_systemd("a_reused_call_id_does_not_answer_a_new_question") {
        return;
    }
    let fx = Fx::new("lc_reuse", "waiting");
    let ask = |t: &str, q: &str| line("assistant", t, call("q1", "AskUserQuestion", json!({"questions": [{"question": q, "options": [{"label": "yes"}]}]})));
    let p = fx.local.join(format!("projects/-srv-demo/{ME}.jsonl"));
    let first = ask("2026-12-20T10:00:20.000Z", "First?");
    let got = line("user", "2026-12-20T10:00:30.000Z", result("q1", "The user answered: yes", false));
    std::fs::write(&p, format!("{}{first}{got}{}", transcript(), ask(&jiff::Timestamp::now().to_string(), "Second?"))).unwrap();
    // the first question's answer is still in the inbox
    let t = "2026-12-20T10:00:29.000Z".parse::<jiff::Timestamp>().unwrap().as_second();
    let answer = json!({"t": t, "from": "dashboard", "kind": "answer", "question": "q1", "text": "yes"});
    std::fs::write(fx.local.join(format!("inbox/{ME}.jsonl")), format!("{answer}\n")).unwrap();
    let c = fx.chat();
    let q: Vec<&Value> = c["items"].as_array().unwrap().iter().filter(|i| i["kind"] == "question").collect();
    assert_eq!(q[0]["answer"]["text"], "yes", "{c}");
    assert_eq!(q[1]["answer"], Value::Null, "the new question with the same id is still open: {c}");
}
