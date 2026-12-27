//! `job agent` and an endpoint that needs a key: the real CLI against a stub endpoint. The key comes from JOB_AGENT_API_KEY, goes
//! out as `Authorization: Bearer <key>` on every request and stays nowhere else.

mod common;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Output;
use std::sync::mpsc::Receiver;

const KEY: &str = "fake-endpoint-key-7Qm2";

/// Answers each request with the next (status, body) and records its `Authorization` header.
fn stub(answers: Vec<(u16, String)>) -> (String, Receiver<Option<String>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", l.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (status, body) in answers {
            let (mut c, _) = l.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let (mut len, mut auth) = (0, None);
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                if h == "\r\n" {
                    break;
                }
                let (name, v) = h.split_once(':').unwrap_or((h.as_str(), ""));
                if name.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap();
                }
                if name.eq_ignore_ascii_case("authorization") {
                    auth = Some(v.trim().to_string());
                }
            }
            r.read_exact(&mut vec![0; len]).unwrap();
            tx.send(auth).unwrap();
            write!(c, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (url, rx)
}

fn says(message: Value) -> (u16, String) {
    (200, json!({"choices": [{"message": message}]}).to_string())
}

fn agent(dir: &Path, url: &str, key: Option<&str>) -> Output {
    let mut c = common::job(dir);
    c.args(["agent", "--endpoint", url, "--model", "m", "--once", "do it"]).current_dir(dir).env("JOBS_STATE", dir.join("state")).env_remove("JOB_AGENT_API_KEY");
    if let Some(k) = key {
        c.env("JOB_AGENT_API_KEY", k);
    }
    c.output().expect("run job agent")
}

/// Everything the run left: its output and every file under its folder.
fn left(dir: &Path, o: &Output) -> String {
    fn walk(p: &Path, out: &mut String) {
        for e in std::fs::read_dir(p).unwrap() {
            let p = e.unwrap().path();
            out.push_str(&p.to_string_lossy());
            if p.is_dir() {
                walk(&p, out);
            } else if p.is_file() {
                out.push_str(&String::from_utf8_lossy(&std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut s = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    walk(dir, &mut s);
    s
}

#[test]
fn the_key_goes_with_every_request_and_stays_nowhere_else() {
    let dir = common::tmp("agent_key/set");
    // the second request follows a tool call: the model's shell asks for its environment
    let call = json!({"id": "b1", "type": "function", "function": {"name": "Bash", "arguments": json!({"command": "env"}).to_string()}});
    let (url, rx) = stub(vec![says(json!({"role": "assistant", "content": "", "tool_calls": [call]})), says(json!({"role": "assistant", "content": "Done."}))]);
    let o = agent(&dir, &url, Some(KEY));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let bearer = Some(format!("Bearer {KEY}"));
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), [bearer.clone(), bearer]);
    let all = left(&dir, &o);
    assert!(all.contains("\"tool_result\""), "the transcript is among what was read");
    assert!(!all.contains(KEY), "the key was written");
}

#[test]
fn with_no_key_or_an_empty_one_no_header_is_sent() {
    for (n, key) in [("unset", None), ("empty", Some(""))] {
        let dir = common::tmp(format!("agent_key/{n}"));
        let (url, rx) = stub(vec![says(json!({"role": "assistant", "content": "Done."}))]);
        let o = agent(&dir, &url, key);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [None], "{n}");
    }
}

#[test]
fn a_401_says_the_key_is_refused_or_needed_and_writes_no_key() {
    for (n, key) in [("refused", Some(KEY)), ("needed", None)] {
        let dir = common::tmp(format!("agent_key/{n}"));
        let (url, _rx) = stub(vec![(401, format!("{{\"error\": \"bad header Authorization: Bearer {KEY}\"}}"))]);
        let o = agent(&dir, &url, key);
        assert!(!o.status.success());
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("the endpoint refused the key or needs one (JOB_AGENT_API_KEY)"), "{err}");
        let all = left(&dir, &o);
        assert!(all.contains("Failed: "), "the transcript says so");
        assert!(!all.contains(KEY), "{n}: the key was written");
    }
}

#[test]
fn an_error_body_that_echoes_the_key_is_shown_without_it() {
    // the second echo straddles the 300 characters an error body is cut to
    for (n, pad) in [("start", 0), ("cut", 280)] {
        let dir = common::tmp(format!("agent_key/echo_{n}"));
        let (url, _rx) = stub(vec![(500, format!("boom {}{KEY}", "x".repeat(pad)))]);
        let o = agent(&dir, &url, Some(KEY));
        assert!(!o.status.success());
        let all = left(&dir, &o);
        assert!(all.contains("HTTP 500: boom "), "{all}");
        assert!(!all.contains(&KEY[..12]), "{n}: the key was written");
    }
}

#[test]
fn a_key_that_cannot_go_in_a_header_is_refused_without_being_shown() {
    let dir = common::tmp("agent_key/bad");
    let o = agent(&dir, "http://127.0.0.1:9/v1", Some(&format!("{KEY}\nX-Other: 1")));
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("JOB_AGENT_API_KEY"), "{err}");
    assert!(!left(&dir, &o).contains(KEY), "the key was shown");
}
