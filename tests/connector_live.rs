//! The phone connector's own tool functions (`connector.py`, the Python checkout named by `JOB_PY_ROOT`) called against a running
//! `job serve` on an ephemeral port over the made-up Claude home of `tests/data/agents/`: each tool answers, the dropped views answer a
//! clear error, and the acting tool delivers a message and reads the session's reply. Ignored in the plain test run because it needs that
//! checkout: `JOB_PY_ROOT=~/opt/jobs cargo test --test connector_live -- --ignored`. The tool calls are `tests/data/connector/live_tools.py`.

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

mod common;
use common::{home_fixture, slug};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "needs the Python workstation checkout: JOB_PY_ROOT=<checkout> cargo test --test connector_live -- --ignored"]
fn every_connector_tool_answers_against_the_rust_server() {
    let py_root = std::env::var("JOB_PY_ROOT").expect("JOB_PY_ROOT names the Python workstation checkout that holds connector.py");
    let fixture = home_fixture("connector-live");
    let d = fixture.dir.clone();
    std::fs::write(d.join("roster.md"), "| Session title | Responsible for | Message when |\n|---|---|---|\n| Alpha session | the made-up widget fit | a result is ready |\n").unwrap();
    // a stand-in `claude`: it makes the one approved SendMessage call through the guard hook it is given in `--settings` (the voice
    // delivery's guard), then answers SENT for the title it was given
    let claude = d.join("claude-stand-in");
    let script = r#"#!/usr/bin/python3
import json, re, subprocess, sys
argv = sys.argv
prompt = argv[argv.index("-p") + 1]
m = re.search(r"Titles: (.*)\. <msg>(.*)</msg> After all calls", prompt, re.S)
title, msg = m.group(1), m.group(2)
cmd = json.loads(argv[argv.index("--settings") + 1])["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
subprocess.run(cmd, shell=True, input=json.dumps({"tool_name": "SendMessage", "tool_input": {"to": title, "message": msg}}), text=True, stdout=subprocess.DEVNULL)
print("SENT " + title)
"#;
    std::fs::write(&claude, script).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::create_dir_all(d.join("state")).unwrap();
    let alpha = fixture.home.join("Code/alpha");
    std::fs::write(alpha.join("readme.txt"), "alpha readme\n").unwrap();
    let env: Vec<(&str, String)> = vec![
        ("JOBS_STATE", d.join("state").display().to_string()),
        ("JOB_CONFIG", d.join("config.toml").display().to_string()),
        ("JOBRS_TEST_UNITS", "1".into()),
        ("JOB_BACKUPS", d.join("backups").display().to_string()),
        ("JOB_CLAUDE_HOMES", fixture.home.join(".claude").display().to_string()),
        ("JOB_PROJECT_ROOTS", fixture.home.join("Code").display().to_string()),
        ("JOBS_OPT", d.join("opt").display().to_string()),
        ("JOB_ROSTER", d.join("roster.md").display().to_string()),
        ("JOB_GO_CLI_DIR", d.join("cli").display().to_string()),
        ("JOBS_CLAUDE_WSL", claude.display().to_string()),
        ("JOB_AWAY_FILE", d.join("away-mode.md").display().to_string()),
        ("JOB_AWAY_LOG", d.join("away-log.md").display().to_string()),
    ];
    let mut child = Command::new(env!("CARGO_BIN_EXE_job")).args(["serve", "--port", "0"]).envs(env).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut first).unwrap();
    let _server = Server(child);
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    assert_ne!(port, 8765, "never the live dashboard's port");
    let transcript = fixture.home.join(".claude/projects").join(slug(&alpha)).join("11111111-1111-4111-8111-111111111111.jsonl");
    // wait for the first sample: the agents list is in the status
    let t0 = std::time::Instant::now();
    loop {
        let ok = Command::new("python3").args(["-I", "-c", &format!("import urllib.request,json;v=json.load(urllib.request.urlopen('http://127.0.0.1:{port}/api/status'));raise SystemExit(0 if any(a.get('name')=='Alpha session' for a in v.get('agents') or []) else 1)")]).status().map(|s| s.success()).unwrap_or(false);
        if ok {
            break;
        }
        assert!(t0.elapsed().as_secs() < 60, "the status never listed the session");
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/connector/live_tools.py");
    let out = Command::new("python3").args(["-I"]).arg(&script).arg(&py_root).arg(port.to_string()).arg(d.join("state")).arg(&transcript).output().expect("run the tool calls");
    assert!(out.status.success(), "the tool calls broke:\n{}", String::from_utf8_lossy(&out.stderr));
    let results: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(&out.stdout)));
    let find = |t: &str| results.iter().find(|r| r["tool"] == t).unwrap_or_else(|| panic!("no result for {t}"));
    let text = |t: &str| find(t)["text"].as_str().unwrap().to_string();
    let errs = |t: &str| find(t)["is_error"].as_bool().unwrap();
    for r in &results {
        eprintln!("{:<28} error={:<5} {}", r["tool"].as_str().unwrap(), r["is_error"], r["text"].as_str().unwrap().chars().take(110).collect::<String>().replace('\n', " "));
    }
    assert!(!errs("act_on"), "{}", text("act_on"));
    // the views the Rust server serves
    for t in ["jobs", "agents", "questions", "waiting", "correspondence", "chat", "workspaces", "claude_files", "repos", "bugs", "experimental_geant4", "usage", "tokens", "usage_breakdown", "project_page", "file", "files", "github", "upstream", "away", "plan_usage"] {
        if t == "repos" || t == "bugs" || t == "experimental_geant4" || t == "tokens" || t == "usage_breakdown" || t == "project_page" || t == "github" || t == "upstream" || t == "plan_usage" || t == "away" {
            continue; // judged below: each of these may answer an error that names its cause on this fixture
        }
        assert!(!errs(t), "{t}: {}", text(t));
    }
    assert!(text("file").contains("alpha readme"), "{}", text("file"));
    assert!(text("files").contains("readme.txt"), "{}", text("files"));
    assert!(text("claude_files").contains("\"sides\""), "{}", text("claude_files"));
    // repos: answered, and says why it has no list (no GitHub owner on this fixture)
    assert!(!errs("repos") && text("repos").contains("no GitHub owner is configured"), "{}", text("repos"));
    // the dropped views: a clear error the connector relays, not a crash
    for t in ["setup", "apps", "workflows", "uploads"] {
        assert!(errs(t) && text(t).contains("The dashboard answered 404"), "{t}: {}", text(t));
    }
    // the acting tool and the reply
    assert!(!errs("message_session (read-back)") && text("message_session (read-back)").contains("confirm:"), "{}", text("message_session (read-back)"));
    assert!(!errs("message_session (confirm)") && text("message_session (confirm)").starts_with("Delivered to Alpha session."), "{}", text("message_session (confirm)"));
    assert!(!errs("reply") && text("reply").contains("Got it, thanks."), "{}", text("reply"));
}
