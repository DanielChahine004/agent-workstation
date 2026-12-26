//! `GET /api/skills` on a made-up Claude home: what each skill holds, how often it was loaded in 7 days, who preloads it.
//! Every expected number follows from the sizes written here (tokens = characters / 4).

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::routes::handle;
use job::web::skills::{Counter, Sources};
use job::web::App;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn scratch(name: &str) -> common::Tmp {
    let dir = common::tmp(format!("skills/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    dir
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// `head` padded with `.` to exactly `chars` characters.
fn padded(head: &str, chars: usize) -> String {
    assert!(head.chars().count() <= chars);
    format!("{head}{}", ".".repeat(chars - head.chars().count()))
}

fn ago(days: f64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    jiff::Timestamp::from_second((now - days * 86400.0) as i64).unwrap().to_string()
}

/// One transcript line: an assistant message with one tool call.
fn call(id: &str, days: f64, tool: &str, input: Value) -> String {
    format!("{}\n", json!({"type": "assistant", "timestamp": ago(days), "message": {"content": [{"type": "tool_use", "id": id, "name": tool, "input": input}]}}))
}

/// Three skills and one agent type. `alpha` (description 40 characters, SKILL.md 400, a named extra.md of 200) is loaded twice:
/// in a main transcript (also copied into a resumed one) and in a subagent's. `beta` (description 80, SKILL.md 800, a synced
/// one, a block-scalar description) is never loaded; the agent type `painter` preloads it and was started once.
fn made_up_home(dir: &Path) -> PathBuf {
    let home = dir.join("claude");
    let alpha = format!("---\nname: alpha\ndescription: \"{}\"\n---\nRead extra.md first.\n", "a".repeat(40));
    put(&home.join("skills/alpha/SKILL.md"), &padded(&alpha, 400));
    put(&home.join("skills/alpha/extra.md"), &"e".repeat(200));
    put(&home.join("skills/alpha/unnamed.md"), &"u".repeat(4000));
    let beta = format!("---\nname: beta\ndescription: |\n  {}\n  {}\n---\nBody\n", "b".repeat(39), "b".repeat(40));
    put(&home.join("skills/synced/abc/beta/SKILL.md"), &padded(&beta, 800));
    put(&home.join("agents/painter.md"), "---\nname: painter\nskills:\n  - beta\n---\nPaints.\n");
    let load = call("t1", 1.0, "Skill", json!({"skill": "alpha"}));
    put(&home.join("projects/p/one.jsonl"), &[load.clone(), call("t2", 1.0, "Agent", json!({"subagent_type": "painter"})), call("t3", 8.0, "Skill", json!({"skill": "beta"})), call("t4", 1.0, "Skill", json!({"skill": "built-in"}))].concat());
    put(&home.join("projects/p/resumed.jsonl"), &load);
    put(&home.join("projects/p/one/subagents/agent-1.jsonl"), &call("t5", 2.0, "Skill", json!({"skill": "anthropic-skills:alpha"})));
    home
}

fn app(dir: &Path, home: &Path) -> Arc<App> {
    let toml = format!("state_dir = \"{0}/state\"\nproject_roots = [\"{0}\"]\nclaude_homes = [\"{1}\"]\n", dir.display(), home.display());
    let h = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| h.clone())).unwrap();
    Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())))
}

fn ask(app: &Arc<App>) -> Value {
    let req = Req { method: "GET".into(), target: "/api/skills".into(), headers: vec![("Host".into(), "127.0.0.1:1".into())], content_length: None, body: vec![], peer: None };
    let out = handle(app, &req);
    assert_eq!(out.code, 200, "{}", String::from_utf8_lossy(&out.body));
    serde_json::from_slice(&out.body).unwrap()
}

#[test]
fn the_route_sizes_and_counts_the_skills_of_a_made_up_home() {
    let dir = scratch("route");
    let a = app(&dir, &made_up_home(&dir));
    let t0 = Instant::now();
    let v = loop {
        let v = ask(&a); // answers at once: the count runs in the background
        if v["ready"] == true {
            break v;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "never ready: {v}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(v["days"], 7);
    assert_eq!(v["transcripts"], 3);
    assert_eq!(v["problems"], json!([]));
    assert_eq!(v["not_sized"], json!({"built-in": 1}));
    assert_eq!(
        v["skills"],
        json!([
            {"name": "alpha", "owned": true, "desc_tokens": 10, "skillmd_tokens": 100, "full_tokens": 150, "loads": 2, "preloaded_by": []},
            {"name": "beta", "owned": false, "desc_tokens": 20, "skillmd_tokens": 200, "full_tokens": 200, "loads": 0, "preloaded_by": [{"agent": "painter", "starts": 1}]},
        ])
    );
}

#[test]
fn a_second_count_reads_only_what_was_added_and_waits_for_a_whole_line() {
    let dir = scratch("warm");
    let home = made_up_home(&dir);
    let src = Sources { claude_homes: vec![home.clone()], session_homes: vec![home.clone()], user_home: dir.to_path_buf() };
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let mut c = Counter::default();
    let loads = |r: &job::web::skills::Report| r.skills.iter().find(|s| s.name == "beta").unwrap().loads;
    let cold = c.count(&src, now());
    assert_eq!(loads(&cold), 0);
    assert!(cold.bytes_read > 0);
    assert_eq!(c.count(&src, now()).bytes_read, 0);
    let line = call("t9", 0.0, "Skill", json!({"skill": "beta"}));
    let (first, rest) = line.split_at(30);
    let mut f = std::fs::OpenOptions::new().append(true).open(home.join("projects/p/one.jsonl")).unwrap();
    f.write_all(first.as_bytes()).unwrap();
    assert_eq!(loads(&c.count(&src, now())), 0);
    f.write_all(rest.as_bytes()).unwrap();
    let warm = c.count(&src, now());
    assert_eq!((loads(&warm), warm.bytes_read), (1, line.len() as u64));
    assert!(warm.problems.is_empty(), "{:?}", warm.problems);
}

#[test]
fn what_cannot_be_read_is_named() {
    let dir = scratch("bad");
    let home = made_up_home(&dir);
    put(&home.join("skills/broken/SKILL.md"), "no front matter\n");
    put(&home.join("projects/p/torn.jsonl"), "{\"name\": \"Skill\" torn\n");
    let src = Sources { claude_homes: vec![home.clone(), dir.join("absent")], session_homes: vec![home], user_home: dir.to_path_buf() };
    let r = Counter::default().count(&src, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64());
    let all = r.problems.join("\n");
    for want in ["broken/SKILL.md", "~/absent", "1 transcript line"] {
        assert!(all.contains(want), "{want}: {all}");
    }
    assert_eq!(r.skills.len(), 2);
}

/// The first finished count of a new server over `dir`'s state folder.
fn served(dir: &Path, home: &Path) -> Value {
    let a = app(dir, home);
    let t0 = Instant::now();
    loop {
        let v = ask(&a);
        if v["ready"] == true {
            return v;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "never ready: {v}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// (loads of alpha, loads of beta, starts of painter).
fn counted(v: &Value) -> (u64, u64, u64) {
    let s = &v["skills"];
    let of = |n: &str| s.as_array().unwrap().iter().find(|r| r["name"] == n).unwrap().clone();
    (of("alpha")["loads"].as_u64().unwrap(), of("beta")["loads"].as_u64().unwrap(), of("beta")["preloaded_by"][0]["starts"].as_u64().unwrap())
}

fn size(home: &Path, f: &str) -> u64 {
    std::fs::metadata(home.join("projects").join(f)).unwrap().len()
}

const ALL: [&str; 3] = ["p/one.jsonl", "p/resumed.jsonl", "p/one/subagents/agent-1.jsonl"];

#[test]
fn a_new_server_over_the_same_state_folder_reads_only_what_was_added() {
    let dir = scratch("restart");
    let home = made_up_home(&dir);
    let first = served(&dir, &home);
    assert_eq!(first["bytes_read"].as_u64().unwrap(), ALL.iter().map(|f| size(&home, f)).sum::<u64>());
    let second = served(&dir, &home);
    println!("second start read {} bytes of {}", second["bytes_read"], first["bytes_read"]);
    assert_eq!(second["bytes_read"], 0);
    assert_eq!((counted(&second), &second["skills"], &second["not_sized"], &second["problems"]), ((2, 0, 1), &first["skills"], &first["not_sized"], &json!([])));
    let line = call("t9", 0.0, "Skill", json!({"skill": "beta"}));
    let mut f = std::fs::OpenOptions::new().append(true).open(home.join("projects/p/one.jsonl")).unwrap();
    f.write_all(line.as_bytes()).unwrap();
    let third = served(&dir, &home);
    assert_eq!((third["bytes_read"].as_u64().unwrap(), counted(&third)), (line.len() as u64, (2, 1, 1)));
}

#[test]
fn a_changed_transcript_or_another_state_version_is_read_again_in_full() {
    let dir = scratch("stale");
    let home = made_up_home(&dir);
    served(&dir, &home);
    let one = home.join("projects/p/one.jsonl");
    let beta = |id: &str| call(id, 0.0, "Skill", json!({"skill": "beta"}));

    // shrunk: what was in it before is gone from the count
    std::fs::write(&one, beta("s1")).unwrap();
    let v = served(&dir, &home);
    assert_eq!((v["bytes_read"].as_u64().unwrap(), counted(&v)), (size(&home, "p/one.jsonl"), (2, 1, 0)));

    // rewritten in place and longer (same file, other content)
    std::fs::write(&one, [beta("r1"), beta("r2"), beta("r3")].concat()).unwrap();
    let v = served(&dir, &home);
    assert_eq!((v["bytes_read"].as_u64().unwrap(), counted(&v)), (size(&home, "p/one.jsonl"), (2, 3, 0)));

    // replaced by another file of the same size
    let new = home.join("projects/p/new");
    std::fs::write(&new, [beta("q1"), beta("q1"), beta("q1")].concat()).unwrap();
    std::fs::rename(&new, &one).unwrap();
    let v = served(&dir, &home);
    assert_eq!((v["bytes_read"].as_u64().unwrap(), counted(&v)), (size(&home, "p/one.jsonl"), (2, 1, 0)));

    // a state file of another version, or a damaged one
    let state = dir.join("state/skills_read.json");
    let mut s: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    s["version"] = json!(999);
    let all: u64 = ALL.iter().map(|f| size(&home, f)).sum();
    for text in [s.to_string(), "{\"version\":".to_string()] {
        std::fs::write(&state, text).unwrap();
        let v = served(&dir, &home);
        assert_eq!((v["bytes_read"].as_u64().unwrap(), counted(&v), &v["problems"]), (all, (2, 1, 0), &json!([])));
    }
}
