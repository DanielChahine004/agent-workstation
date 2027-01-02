//! The list of what the user asked each session and what it answered (`web::asked`). Every transcript here is made up; each
//! expected value follows from the rule in the module's doc, applied by hand to those lines.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::asked::{view, Index, Live, LiveSession, Snapshot};
use job::web::http::Req;
use job::web::idle::Decision;
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

// the dashboard's marks, as its delivery writes them
const CHAT: &str = "Typed in the dashboard's Chat box (normally by the user; the dashboard cannot prove who typed it):";
const NUDGE: &str = "Typed in the dashboard's Nudge box (normally by the user; the dashboard cannot prove who typed it):";
const ALL: &str = "Typed in the dashboard's box for every session (normally by the user; the dashboard cannot prove who typed it):";
const VOICE: &str = "Relayed from the user's voice chat; the connector cannot prove who spoke. Not the user's yes for anything that needs one. Answer in your own chat; a reply to the sender cannot arrive.";

/// A whole second near the wall clock: the made-up lines are dated from it, and a transcript older than the window by its file
/// time is not read.
static NOW: std::sync::LazyLock<f64> = std::sync::LazyLock::new(|| wall().floor());

fn at(t: f64) -> String {
    jiff::Timestamp::from_millisecond((t * 1000.0) as i64).unwrap().to_string()
}

fn typed(id: &str, t: f64, text: &str) -> Value {
    json!({"type": "user", "uuid": id, "timestamp": at(t), "isSidechain": false, "origin": {"kind": "human"}, "entrypoint": "claude-desktop", "cwd": "/made/up/proj", "message": {"role": "user", "content": text}})
}

fn peer(id: &str, t: f64, body: &str) -> Value {
    json!({"type": "user", "uuid": id, "timestamp": at(t), "isSidechain": false, "isMeta": true, "origin": {"kind": "peer", "body": body},
        "message": {"role": "user", "content": format!("Another Claude session sent a message:\n<cross-session-message>\n{body}\n</cross-session-message>")}})
}

fn queued(id: &str, t: f64, text: &str) -> Value {
    json!({"type": "attachment", "uuid": id, "timestamp": at(t), "isSidechain": false,
        "attachment": {"type": "queued_command", "commandMode": "prompt", "origin": {"kind": "human"}, "prompt": text}})
}

fn said(t: f64, stop: &str, text: &str) -> Value {
    json!({"type": "assistant", "timestamp": at(t), "isSidechain": false, "message": {"id": format!("m{t}"), "role": "assistant", "stop_reason": stop, "content": [{"type": "text", "text": text}]}})
}

fn selector(t: f64, tool: &str, question: &str) -> Value {
    json!({"type": "assistant", "timestamp": at(t), "isSidechain": false, "message": {"id": format!("m{t}"), "role": "assistant", "stop_reason": "tool_use",
        "content": [{"type": "tool_use", "id": tool, "name": "AskUserQuestion", "input": {"questions": [{"question": question}]}}]}})
}

fn result(t: f64, tool: &str) -> Value {
    json!({"type": "user", "uuid": format!("r{t}"), "timestamp": at(t), "isSidechain": false, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tool, "content": "yes"}]}})
}

struct World {
    d: common::Tmp,
}

impl World {
    fn new(name: &str) -> World {
        let d = common::tmp(format!("asked/{name}"));
        std::fs::create_dir_all(d.join("state/jobs")).unwrap();
        World { d }
    }

    fn file(&self, home: &str, sid: &str) -> PathBuf {
        let p = self.d.join(home).join("projects/-made-up");
        std::fs::create_dir_all(&p).unwrap();
        p.join(format!("{sid}.jsonl"))
    }

    fn append_raw(&self, sid: &str, text: &str) {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.file("a", sid)).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn add(&self, sid: &str, lines: &[Value]) {
        for l in lines {
            self.append_raw(sid, &format!("{l}\n"));
        }
    }

    fn index(&self) -> Index {
        Index::new(vec![self.d.join("a"), self.d.join("b")])
    }
}

/// The rows as the route writes them, newest first; the sessions named in `busy` work, the other ones listed in `idle` do not.
fn rows(snap: &Snapshot, busy: &[&str], seen: &HashMap<String, f64>) -> Vec<Value> {
    let live: Live = Some(busy.iter().map(|s| (s.to_string(), LiveSession { name: Some(format!("name of {s}")), busy: true, ..Default::default() })).collect());
    view(snap, &live, seen, None, *NOW).iter().map(|r| serde_json::to_value(r).unwrap()).collect()
}

fn col(rows: &[Value], k: &str) -> Vec<Value> {
    rows.iter().map(|r| r[k].clone()).collect()
}

#[test]
fn typed_box_and_voice_messages_are_rows_and_agents_messages_are_not() {
    let w = World::new("kinds");
    let t = *NOW - 3000.0;
    let mut meta = typed("x1", t + 40.0, "a note the harness added");
    meta["isMeta"] = json!(true);
    let mut side = typed("x2", t + 41.0, "a subagent's prompt");
    side["isSidechain"] = json!(true);
    let mut terminal = typed("u7", t + 60.0, "typed in a terminal that marks no origin");
    terminal.as_object_mut().unwrap().remove("origin");
    terminal["entrypoint"] = json!("cli");
    terminal["promptSource"] = json!("queued");
    let mut headless = terminal.clone();
    headless["uuid"] = json!("x6");
    headless["entrypoint"] = json!("sdk-cli");
    w.add("s1", &[
        typed("u1", t, "is the build green?"),
        said(t + 1.0, "tool_use", "Let me look."),
        said(t + 2.0, "end_turn", "Yes, it is green."),
        peer("u2", t + 10.0, &format!("{CHAT}\nfrom the chat box")),
        peer("u3", t + 11.0, &format!("{NUDGE}\nfrom the nudge box")),
        peer("u4", t + 12.0, &format!("{ALL}\nto every session")),
        peer("u5", t + 13.0, &format!("{VOICE}\nby voice")),
        peer("x3", t + 14.0, "Build done, see the log."),
        peer("x4", t + 15.0, "Nudge from the user: check your project's objective."),
        peer("x5", t + 16.0, &format!("A report that quotes: {CHAT}\nnot from the box")),
        queued("u6", t + 20.0, "typed while it worked"),
        meta,
        side,
        typed("x7", t + 50.0, "/compact"),
        typed("x8", t + 51.0, "<command-name>/clear</command-name>"),
        typed("x9", t + 52.0, "Caveat: the messages below were generated by local commands"),
        result(t + 53.0, "t0"),
        terminal,
        headless,
    ]);
    let snap = w.index().refresh(*NOW);
    let got = rows(&snap, &["s1"], &HashMap::new());
    assert_eq!(col(&got, "question"), [json!("typed in a terminal that marks no origin"), json!("typed while it worked"), json!("by voice"), json!("to every session"), json!("from the nudge box"), json!("from the chat box"), json!("is the build green?")]);
    assert_eq!(col(&got, "via"), ["typed", "typed", "voice", "box", "box", "box", "typed"].map(|s| json!(s)));
    assert_eq!(col(&got, "to_all"), [false, false, false, true, false, false, false].map(|s| json!(s)));
    assert_eq!(snap.agent_messages_excluded, 3);
    let first = &got[6];
    assert_eq!((first["id"].as_str(), first["answer"].as_str(), first["answer_t"].as_f64()), (Some("s1:u1"), Some("Yes, it is green."), Some(t + 2.0)));
    assert_eq!((first["state"].as_str(), first["answer_kind"].as_str(), first["name"].as_str()), (Some("answered"), Some("reply"), Some("name of s1")));
}

/// The prompt a program launched a session with: the first message of a remote-controlled `cli` session, given at the command line.
#[test]
fn the_brief_a_session_was_launched_with_is_not_a_row() {
    let w = World::new("launch");
    let t = *NOW - 3000.0;
    let bridge = json!({"type": "bridge-session", "sessionId": "s", "bridgeSessionId": "cse_made_up"});
    let cli = |id: &str, t: f64, source: &str, text: &str| {
        let mut l = typed(id, t, text);
        l["entrypoint"] = json!("cli");
        l["promptSource"] = json!(source);
        l
    };
    w.add("launched", &[bridge.clone(), cli("u1", t, "typed", "Read and carry out this brief"), said(t + 1.0, "end_turn", "Done."), cli("u2", t + 10.0, "typed", "typed there later")]);
    w.add("phone", &[bridge, cli("u3", t + 20.0, "queued", "the first message, from the app")]);
    w.add("terminal", &[cli("u4", t + 30.0, "typed", "the first message, at a terminal with no remote control")]);
    let snap = w.index().refresh(*NOW);
    assert_eq!(col(&rows(&snap, &[], &HashMap::new()), "id"), ["terminal:u4", "phone:u3", "launched:u2"].map(|s| json!(s)));
    assert_eq!(snap.start_prompts_excluded, 1);
}

#[test]
fn a_turn_still_working_interrupted_or_left_by_its_session() {
    let w = World::new("working");
    let t = *NOW - 3000.0;
    w.add("busy", &[typed("u1", t, "one"), said(t + 1.0, "tool_use", "Reading.")]);
    w.add("gone", &[typed("u2", t, "two")]);
    w.add("stop", &[typed("u3", t, "three"), typed("x1", t + 5.0, "[Request interrupted by user]"), said(t + 9.0, "end_turn", "An answer to something else.")]);
    w.add("new", &[typed("u4", *NOW - 10.0, "four, asked just now")]);
    let snap = w.index().refresh(*NOW);
    let got = rows(&snap, &["busy", "stop"], &HashMap::new());
    let by: HashMap<&str, (&str, &Value, bool)> = got.iter().map(|r| (r["session"].as_str().unwrap(), (r["state"].as_str().unwrap(), &r["answer"], r["unread"].as_bool().unwrap()))).collect();
    assert_eq!(by["busy"], ("working", &Value::Null, false));
    assert_eq!(by["gone"], ("no_answer", &Value::Null, false));
    assert_eq!(by["stop"], ("no_answer", &Value::Null, false));
    assert_eq!(by["new"], ("working", &Value::Null, false));
    // not listed: the name is the folder it was started in
    assert_eq!(got.iter().find(|r| r["session"] == "gone").unwrap()["name"], "proj");
}

#[test]
fn a_turn_at_a_selector_says_so_and_the_later_reply_is_unread_again() {
    let w = World::new("selector");
    let t = *NOW - 3000.0;
    let mut i = w.index();
    w.add("s", &[typed("u1", t, "go on, which file?"), selector(t + 1.0, "tu1", "Which one?")]);
    let got = rows(&i.refresh(*NOW), &["s"], &HashMap::new());
    assert_eq!((got[0]["state"].as_str(), got[0]["answer_kind"].as_str(), got[0]["answer"].as_str(), got[0]["unread"].as_bool()), (Some("answered"), Some("selector"), Some("Which one?"), Some(true)));
    // answering the selector is reading it
    w.add("s", &[result(t + 30.0, "tu1")]);
    let got = rows(&i.refresh(*NOW), &["s"], &HashMap::new());
    assert_eq!((got[0]["seen"].as_bool(), got[0]["unread"].as_bool()), (Some(true), Some(false)));
    w.add("s", &[said(t + 60.0, "end_turn", "Done with the first.")]);
    let got = rows(&i.refresh(*NOW), &["s"], &HashMap::new());
    assert_eq!((got[0]["answer_kind"].as_str(), got[0]["answer"].as_str(), got[0]["unread"].as_bool()), (Some("reply"), Some("Done with the first."), Some(true)));
}

#[test]
fn long_texts_are_cut_and_say_so() {
    let w = World::new("cut");
    let t = *NOW - 3000.0;
    w.add("s", &[typed("u1", t, &"é".repeat(8001)), said(t + 1.0, "end_turn", &"ü".repeat(2001)), typed("u2", t + 2.0, &"q".repeat(8000)), said(t + 3.0, "end_turn", &"a".repeat(2000))]);
    let got = rows(&w.index().refresh(*NOW), &[], &HashMap::new());
    let n = |r: &Value, k: &str| r[k].as_str().unwrap().chars().count();
    assert_eq!((n(&got[1], "question"), n(&got[1], "answer"), got[1]["question_cut"].as_bool(), got[1]["answer_cut"].as_bool()), (8000, 2000, Some(true), Some(true)));
    assert_eq!((got[0]["question_cut"].as_bool(), got[0]["answer_cut"].as_bool()), (Some(false), Some(false)));
}

#[test]
fn a_later_typed_message_in_the_session_marks_the_earlier_answers_seen() {
    let w = World::new("derived");
    let t = *NOW - 3000.0;
    w.add("s", &[
        typed("u1", t, "is the first one done?"),
        said(t + 10.0, "end_turn", "answer one"),
        peer("u2", t + 20.0, &format!("{ALL}\nnews for every single session")),
        said(t + 30.0, "end_turn", "answer two"),
    ]);
    // a box message is not reading the session: both stay unread
    let mut i = w.index();
    assert_eq!(col(&rows(&i.refresh(*NOW), &[], &HashMap::new()), "unread"), [json!(true), json!(true)]);
    w.add("s", &[typed("u3", t + 40.0, "typed after both of them"), said(t + 50.0, "end_turn", "answer three")]);
    w.add("other", &[typed("u4", t, "is anyone elsewhere?"), said(t + 1.0, "end_turn", "there")]);
    let got = rows(&i.refresh(*NOW), &[], &HashMap::new());
    assert_eq!(col(&got, "id"), ["s:u3", "s:u2", "s:u1", "other:u4"].map(|s| json!(s)));
    assert_eq!(col(&got, "unread"), [true, false, false, true].map(|s| json!(s)));
}

#[test]
fn only_the_bytes_added_are_read_and_a_half_written_line_waits() {
    let w = World::new("incremental");
    let t = *NOW - 3000.0;
    w.add("s", &[typed("u1", t, "first")]);
    let mut i = w.index();
    i.refresh(*NOW);
    let first = std::fs::metadata(w.file("a", "s")).unwrap().len();
    assert_eq!(i.bytes_read, first);
    i.refresh(*NOW);
    assert_eq!(i.bytes_read, first);
    let line = format!("{}\n", said(t + 1.0, "end_turn", "done"));
    w.append_raw("s", &line[..20]);
    i.refresh(*NOW);
    assert_eq!(i.bytes_read, first, "a line with no end is not taken");
    w.append_raw("s", &line[20..]);
    let got = rows(&i.refresh(*NOW), &[], &HashMap::new());
    assert_eq!(i.bytes_read, first + line.len() as u64);
    assert_eq!(got[0]["answer"], "done");
    // a file that shrank is read again from the start
    std::fs::write(w.file("a", "s"), format!("{}\n", typed("u9", t, "anew"))).unwrap();
    assert_eq!(col(&rows(&i.refresh(*NOW), &[], &HashMap::new()), "question"), [json!("anew")]);
}

#[test]
fn copies_of_one_transcript_give_one_row_and_an_unreadable_one_is_named() {
    let w = World::new("copies");
    let t = *NOW - 3000.0;
    w.add("s", &[typed("u1", t, "once")]);
    std::fs::write(w.file("b", "s"), format!("{}\n{}\n", typed("u1", t, "once"), said(t + 1.0, "end_turn", "the fuller copy"))).unwrap();
    std::fs::create_dir_all(w.file("b", "broken")).unwrap(); // a folder where a transcript is expected: reading it fails
    let snap = w.index().refresh(*NOW);
    let got = rows(&snap, &[], &HashMap::new());
    assert_eq!((got.len(), got[0]["answer"].as_str()), (1, Some("the fuller copy")));
    assert_eq!(snap.unreadable.len(), 1);
    assert!(snap.unreadable[0].file.ends_with("broken.jsonl"), "{:?}", snap.unreadable);
}

// ------------------------------------------------------------ the routes

fn app(w: &World) -> Arc<App> {
    let home = w.d.display().to_string();
    let toml = format!("state_dir = \"{home}/state\"\naway_file = \"{home}/away-mode.md\"\naway_log = \"{home}/away-log.md\"\nroster = \"{home}/roster.md\"\nproject_roots = [\"{home}/code\"]\nclaude_homes = [\"{home}/a\"]\n");
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, w.d.to_path_buf())));
    app.docs.load().unwrap();
    app
}

fn wall() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

fn call(app: &Arc<App>, method: &str, target: &str, body: &str, page: bool) -> (u16, String) {
    let mut headers = vec![("Host".to_string(), "127.0.0.1:1".to_string()), ("X-Not-A-Viewer".to_string(), "1".to_string())];
    if page {
        headers.push(("X-Requested-By".into(), "jobs-dashboard".into()));
    }
    let content_length = (method == "POST").then_some(body.len());
    let o = handle(app, &Req { method: method.into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None });
    (o.code, String::from_utf8_lossy(&o.body).into_owned())
}

fn get(app: &Arc<App>, target: &str) -> Value {
    let (code, body) = call(app, "GET", target, "", false);
    assert_eq!(code, 200, "{target}: {body}");
    serde_json::from_str(&body).unwrap()
}

#[test]
fn the_route_pages_over_seven_days_and_the_seen_post_marks() {
    let w = World::new("route");
    let now = wall();
    let day = 86400.0;
    w.add("s", &[typed("old", now - 8.0 * day, "eight days ago"), said(now - 8.0 * day + 1.0, "end_turn", "old answer")]);
    for (i, id) in ["u1", "u2", "u3"].iter().enumerate() {
        let t = now - 3000.0 + 100.0 * i as f64;
        w.add(&format!("s{i}"), &[typed(id, t, &format!("{id}?")), said(t + 1.0, "end_turn", "ok")]);
    }
    let app = app(&w);
    app.asked.refresh_now(wall());
    let v = get(&app, "/api/asked?limit=2");
    assert_eq!((v["ready"].as_bool(), v["more"].as_bool()), (Some(true), Some(true)));
    assert_eq!(v["counts"], json!({"total": 3, "unread": 3, "working": 0}));
    assert_eq!(col(v["rows"].as_array().unwrap(), "id"), [json!("s2:u3"), json!("s1:u2")]);
    let v = get(&app, "/api/asked?limit=2&before=s1:u2");
    assert_eq!((col(v["rows"].as_array().unwrap(), "id"), v["more"].as_bool()), (vec![json!("s0:u1")], Some(false)));
    for bad in ["/api/asked?limit=0", "/api/asked?days=8", "/api/asked?before=nothing"] {
        assert_eq!(call(&app, "GET", bad, "", false).0, 400, "{bad}");
    }

    assert_eq!(call(&app, "POST", "/api/asked/seen", r#"{"id":"s0:u1"}"#, false).0, 403, "another site cannot post");
    assert_eq!(call(&app, "POST", "/api/asked/seen", "{}", true).0, 400);
    assert_eq!(call(&app, "POST", "/api/asked/seen", r#"{"id":"no:row"}"#, true).0, 404);
    assert!(!w.d.join("state/asked_seen.json").exists(), "a refused post writes nothing");
    assert_eq!(call(&app, "POST", "/api/asked/seen", r#"{"id":"s0:u1"}"#, true).0, 200);
    assert_eq!(call(&app, "POST", "/api/asked/seen", r#"{"ids":["s1:u2"]}"#, true).0, 200);
    let v = get(&app, "/api/asked");
    assert_eq!(v["counts"]["unread"], 1);
    assert_eq!(col(v["rows"].as_array().unwrap(), "seen"), [false, true, true].map(|s| json!(s)));
    // a server started anew reads the transcripts again and finds the marks
    let again = self::app(&w);
    again.asked.refresh_now(wall());
    assert_eq!(get(&again, "/api/asked")["counts"]["unread"], 1);
    std::fs::write(w.d.join("state/asked_seen.json"), "not json").unwrap();
    let (code, body) = call(&app, "GET", "/api/asked", "", false);
    assert!(code == 500 && body.contains("asked_seen.json"), "{code} {body}");
}

#[test]
fn the_status_names_the_version_and_the_unread_count() {
    let w = World::new("status");
    let app = app(&w);
    let sample = || {
        let v = json!({"t": 1000.0, "jobs": [], "agents": [], "history": [], "machine": {}, "headline": {"needs_you": 0, "working": 0}});
        let s = Sample { v: v.as_object().unwrap().clone(), t: 1000.0, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } };
        app.set_latest(Ok(Arc::new(s)));
        get(&app, "/api/status")
    };
    app.asked.refresh_now(wall());
    let empty = sample();
    assert_eq!(empty["asked_unread"], 0);
    let now = wall();
    // one answer of a minute ago and one of two days ago: only the last day's is unread, in the status and in the list
    w.add("s", &[typed("u1", now - 60.0, "q?"), said(now - 50.0, "end_turn", "a")]);
    w.add("old", &[typed("u2", now - 2.0 * 86400.0, "p?"), said(now - 2.0 * 86400.0 + 5.0, "end_turn", "b")]);
    app.asked.refresh_now(wall());
    app.status.changed();
    let one = sample();
    assert_eq!(one["asked_unread"], 1);
    assert!(one["asked_ver"].is_string() && one["asked_ver"] != empty["asked_ver"], "{} {}", one["asked_ver"], empty["asked_ver"]);
    assert_eq!(get(&app, "/api/asked")["counts"]["unread"], 1);
}

/// A message to every session is one entry, unread while any of its answers is: the status's number, the list's count and the
/// entries with an unread row are one number.
#[test]
fn a_message_to_every_session_counts_once_everywhere() {
    let w = World::new("onenumber");
    let now = wall();
    let t = now - 600.0;
    let all = format!("{ALL}\nstatus of every session?");
    w.add("a", &[peer("a1", t, &all), said(t + 5.0, "end_turn", "fine")]);
    w.add("b", &[peer("b1", t + 1.0, &all), said(t + 6.0, "end_turn", "fine too")]);
    w.add("c", &[peer("c1", t + 2.0, &all)]);
    w.add("d", &[typed("d1", t + 100.0, "is the made-up run done?"), said(t + 105.0, "end_turn", "yes")]);
    let app = app(&w);
    app.asked.refresh_now(wall());
    let s = json!({"t": 1000.0, "jobs": [], "agents": [], "history": [], "machine": {}, "headline": {"needs_you": 0, "working": 0}});
    app.set_latest(Ok(Arc::new(Sample { v: s.as_object().unwrap().clone(), t: 1000.0, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
    let numbers = || {
        app.status.changed();
        let v = get(&app, "/api/asked");
        let rows = v["rows"].as_array().unwrap();
        let entries: std::collections::HashSet<&str> = rows.iter().filter(|r| r["unread"] == true).map(|r| r["entry"].as_str().unwrap()).collect();
        (get(&app, "/api/status")["asked_unread"].as_u64().unwrap(), v["counts"]["unread"].as_u64().unwrap(), entries.len() as u64)
    };
    assert_eq!(numbers(), (2, 2, 2));
    let v = get(&app, "/api/asked");
    let copies: Vec<&Value> = v["rows"].as_array().unwrap().iter().filter(|r| r["to_all"] == true).collect();
    assert_eq!(copies.iter().map(|r| r["entry"].as_str().unwrap()).collect::<Vec<_>>(), ["a:a1"; 3], "the oldest copy names the entry");
    assert_eq!(call(&app, "POST", "/api/asked/seen", r#"{"id":"a:a1"}"#, true).0, 200);
    assert_eq!(numbers(), (2, 2, 2), "one copy read, the other still unread");
    assert_eq!(call(&app, "POST", "/api/asked/seen", r#"{"id":"b:b1"}"#, true).0, 200);
    assert_eq!(numbers(), (1, 1, 1));
}

#[test]
fn shell_command_lines_and_a_lone_link_are_not_rows() {
    let w = World::new("commands");
    let t = *NOW - 3000.0;
    w.add("s", &[
        typed("u1", t, "! rm -rf made-up-folder"),
        typed("u2", t + 1.0, "!ls\n! pwd"),
        typed("u3", t + 2.0, "https://example.invalid/a/page"),
        peer("u4", t + 3.0, &format!("{CHAT}\nhttp://example.invalid/")),
        typed("u5", t + 4.0, "look at https://example.invalid/a/page"),
        typed("u6", t + 5.0, "! is the sign used here\nand this line has none"),
    ]);
    assert_eq!(col(&rows(&w.index().refresh(*NOW), &[], &HashMap::new()), "id"), ["s:u6", "s:u5"].map(|s| json!(s)));
}

/// No question mark and under 4 words: listed, never unread.
#[test]
fn a_passing_remark_is_listed_and_never_unread() {
    let w = World::new("remarks");
    let t = *NOW - 3000.0;
    for (i, text) in ["back", "ok restarting now", "ready?", "ok we are restarting"].iter().enumerate() {
        let at = t + 10.0 * i as f64;
        w.add(&format!("s{i}"), &[typed(&format!("u{i}"), at, text), said(at + 1.0, "end_turn", "noted")]);
    }
    let got = rows(&w.index().refresh(*NOW), &[], &HashMap::new());
    assert_eq!(col(&got, "question"), ["ok we are restarting", "ready?", "ok restarting now", "back"].map(|s| json!(s)));
    assert_eq!(col(&got, "unread"), [true, true, false, false].map(|s| json!(s)));
}

/// More transcripts than the threads that ask their sizes: each keeps its own, so only the one that grew is read.
#[test]
fn of_many_transcripts_only_the_one_that_grew_is_read() {
    let w = World::new("many");
    let t = *NOW - 3000.0;
    for i in 0..40 {
        w.add(&format!("s{i}"), &[typed(&format!("u{i}"), t, &"x".repeat(i + 1))]);
    }
    let mut index = w.index();
    assert_eq!(index.refresh(*NOW).len(), 40);
    let first = index.bytes_read;
    let line = format!("{}\n", said(t + 1.0, "end_turn", "done"));
    w.append_raw("s23", &line);
    let snap = index.refresh(*NOW);
    assert_eq!((index.bytes_read - first, snap.pass_bytes), (line.len() as u64, line.len() as u64));
}

/// The page searches every row of the window: pages asked with `before` give each row once, past the most one page holds (500).
#[test]
fn the_pages_of_the_route_give_every_row_once() {
    let w = World::new("pages");
    let now = wall();
    let lines: Vec<Value> = (0..520).map(|i| typed(&format!("u{i}"), now - 3000.0 + f64::from(i), "is this one listed?")).collect();
    w.add("s", &lines);
    let app = app(&w);
    app.asked.refresh_now(wall());
    let first = get(&app, "/api/asked?limit=500");
    assert_eq!((first["rows"].as_array().unwrap().len(), first["more"].as_bool()), (500, Some(true)));
    let last = first["rows"][499]["id"].as_str().unwrap().to_string();
    let rest = get(&app, &format!("/api/asked?limit=500&before={last}"));
    assert_eq!((rest["rows"].as_array().unwrap().len(), rest["more"].as_bool()), (20, Some(false)));
    let ids: std::collections::HashSet<String> = [&first, &rest].iter().flat_map(|v| v["rows"].as_array().unwrap()).map(|r| r["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids.len(), 520);
}
