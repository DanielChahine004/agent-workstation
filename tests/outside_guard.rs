//! A test never starts a real outside program: Claude Code, Tailscale, gh, ssh. An `App` built in the test's own process, with none
//! of them configured, finds them on PATH, as `tests/routes_list.rs` did. Here each is first a link to a program outside every test
//! folder, standing for the installed one, and then a recording stand-in, which runs. One test in its own process: it sets PATH,
//! HOME and the config.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::routes::handle;
use job::web::upstream::ghcli::{GhApi, GhCli};
use job::web::App;
use serde_json::Value;
use std::sync::Arc;

const PROGRAMS: [&str; 6] = ["claude", "tailscale", "gh", "ssh", "ssh-keygen", "ssh-copy-id"];

#[test]
fn routes_start_stand_ins_and_never_a_program_outside_the_test_folders() {
    let dir = common::tmp("outside_guard");
    let bin = dir.join("bin");
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    for p in PROGRAMS {
        std::os::unix::fs::symlink("/usr/bin/echo", bin.join(p)).unwrap();
    }
    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    std::env::set_var("HOME", &*dir);
    std::env::set_var("JOB_CONFIG", dir.join("config.toml"));
    std::env::set_var("JOBS_STATE", dir.join("state"));
    std::env::remove_var("JOB_CLUSTER_NODES");
    let toml = format!("state_dir = \"{0}/state\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    let ask = |method: &str, target: &str, body: &str| {
        let mut headers: Vec<(String, String)> = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let content_length = (!body.is_empty()).then_some(body.len());
        if let Some(n) = content_length {
            headers.push(("Content-Length".into(), n.to_string()));
        }
        let out = handle(&app, &Req { method: method.into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None });
        (out.code, String::from_utf8_lossy(&out.body).into_owned())
    };

    // every answer is read before any is judged, so one run names each program that was started
    let mut started = vec![];
    let mut refused = |what: &str, name: &str, said: String| {
        if !said.contains(&format!("a test starts no real {name}")) {
            started.push(format!("{what}: {said}"));
        }
    };
    let (code, body) = ask("POST", "/api/cli-auth/start", "");
    refused("the Claude sign-in", "claude", format!("{code} {body}"));
    let (code, body) = ask("GET", "/api/setup", "");
    assert_eq!(code, 200, "{body}");
    let setup: Value = serde_json::from_str(&body).unwrap();
    let card = |id: &str| setup["items"].as_array().unwrap().iter().find(|i| i["id"] == id).unwrap()["error"].to_string();
    refused("the Claude version", "claude", card("claude"));
    refused("the Claude account", "claude", setup["account"].to_string());
    refused("the Tailscale version", "tailscale", card("tailscale"));
    refused("the phone address", "tailscale", setup["phone"].to_string());
    let (code, body) = ask("POST", "/api/setup/phone", "{}");
    refused("tailscale serve", "tailscale", format!("{code} {body}"));
    let (code, body) = ask("POST", "/api/setup/machine", r#"{"host": "node.invalid", "user": "someone", "password": "made-up-password"}"#);
    refused("adding a machine over ssh", "ssh", format!("{code} {body}"));
    refused("gh", "gh", format!("{:?}", GhCli.graphql("q")));
    assert!(started.is_empty(), "started, or not refused by name:\n{}", started.join("\n"));

    // a stand-in of the test's own runs
    let log = dir.join("calls.log");
    for p in PROGRAMS {
        std::fs::remove_file(bin.join(p)).unwrap();
        job::core::exe::write_exe(&bin.join(p), format!("#!/bin/sh\necho \"{p} $*\" >> {}\n", log.display()), 0o755).unwrap();
    }
    ask("GET", "/api/setup", "");
    let answer = GhCli.graphql("q");
    assert!(answer.is_err(), "the stand-in prints nothing: {answer:?}");
    let calls = std::fs::read_to_string(&log).unwrap();
    for want in ["claude --version", "claude auth status", "tailscale version", "tailscale status --json", "gh api graphql"] {
        assert!(calls.contains(want), "{want} was not run:\n{calls}");
    }
}
