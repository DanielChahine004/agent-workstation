//! The standing test copy (`compat/testcopy.py`, spec of 27 Dec 2026): its five things are read back over HTTP, a tap in it changes
//! nothing outside its folder, and stopping it leaves no process. Expected values are the spec's list and the made-up fixture's.
#![cfg(target_os = "linux")]

mod common;
use job::web::route_list::ROUTES;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("compat/testcopy.py")
}

/// The command, run by a caller whose own home, state folder and config are decoys under `decoy`.
fn testcopy(decoy: &Path, port: &str, dir: &Path) -> Command {
    let mut c = common::isolated("python3", decoy);
    c.arg(script()).arg(port).arg(dir).args(["--job", common::job_path()]);
    for (k, sub) in [("HOME", "home"), ("JOBS_STATE", "state"), ("JOB_CONFIG", "config.toml"), ("XDG_STATE_HOME", "xdg-state"), ("XDG_CONFIG_HOME", "xdg-config"), ("XDG_RUNTIME_DIR", "run"), ("JOB_BACKUPS", "backups"), ("CLAUDE_CONFIG_DIR", "claude")] {
        c.env(k, decoy.join(sub));
    }
    c
}

/// Every file and folder under `at`, with its bytes.
fn snapshot(at: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(at).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.insert(p.clone(), vec![]);
            out.extend(snapshot(&p));
        } else {
            out.insert(p.clone(), std::fs::read(&p).unwrap());
        }
    }
    out
}

/// The live processes whose environment names a path under `dir`.
fn processes_of(dir: &Path) -> Vec<String> {
    let want = dir.to_string_lossy().into_owned();
    std::fs::read_dir("/proc").unwrap().flatten().filter_map(|e| {
        let pid = e.file_name().to_string_lossy().parse::<u32>().ok()?;
        let env = std::fs::read(e.path().join("environ")).ok()?; // another user's, or gone
        String::from_utf8_lossy(&env).split('\0').any(|v| v.split_once('=').is_some_and(|(k, v)| (k == "HOME" || k == "JOBS_STATE") && v.starts_with(&want))).then(|| format!("{pid} {}", String::from_utf8_lossy(&std::fs::read(e.path().join("cmdline")).unwrap_or_default()).replace('\0', " ")))
    }).collect()
}

struct Copy {
    child: Child,
    port: u16,
}

impl Drop for Copy {
    fn drop(&mut self) {
        // a failed test still stops the copy the way a person would
        if let Ok(None) = self.child.try_wait() {
            let _ = Command::new("kill").arg(self.child.id().to_string()).status();
            let _ = self.child.wait();
        }
    }
}

impl Copy {
    fn http(&self, method: &str, path: &str, headers: &str, body: Option<&Value>) -> (u16, Value) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let body = body.map(Value::to_string);
        let len = body.as_ref().map(|b| format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len())).unwrap_or_default();
        s.write_all(format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n{headers}{len}\r\n{}", self.port, body.unwrap_or_default()).as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).expect("a whole reply");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no reply: {text:?}"));
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_string())))
    }

    fn get(&self, path: &str) -> Value {
        let (c, v) = self.http("GET", path, "", None);
        assert_eq!(c, 200, "{path}: {v}");
        v
    }

    fn tap(&self, path: &str, body: &Value) -> (u16, Value) {
        self.http("POST", path, "X-Requested-By: jobs-dashboard\r\nSec-Fetch-Site: same-origin\r\n", Some(body))
    }

    /// The status, once `ready` holds of it.
    fn status_with(&self, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            let v = self.get("/api/status");
            if ready(&v) {
                return v;
            }
            assert!(t0.elapsed() < Duration::from_secs(60), "the status never showed {what}: {}", serde_json::to_string_pretty(&v).unwrap());
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn agent<'a>(status: &'a Value, name: &str) -> Option<&'a Value> {
    list(&status["agents"]).iter().find(|a| a["name"] == name)
}

#[test]
fn the_copy_holds_the_five_things_and_stays_inside_its_folder() {
    let tmp = common::tmp("testcopy/five");
    let (decoy, dir) = (tmp.join("decoy"), tmp.join("copy"));
    for (file, text) in [("home/.claude/sessions/keep", "x"), ("home/.local/state/job/jobs/keep", "x"), ("state/jobs/keep", "x"), ("config.toml", "this is not toml ["), ("run/keep", "x")] {
        std::fs::create_dir_all(decoy.join(file).parent().unwrap()).unwrap();
        std::fs::write(decoy.join(file), text).unwrap();
    }
    let before = snapshot(&decoy);

    let mut child = testcopy(&decoy, "0", &dir).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("python3 runs");
    let mut line = String::new();
    let mut out = BufReader::new(child.stdout.take().unwrap());   // held to the end: the copy prints more lines
    out.read_line(&mut line).unwrap();
    let port = line.split("http://127.0.0.1:").nth(1).and_then(|r| r.split_whitespace().next()).and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no address in {line:?}"));
    let mut copy = Copy { child, port };
    assert_ne!(port, 8765);

    let s = copy.status_with("three sessions, a running helper and a held question", |v| {
        list(&v["agents"]).len() >= 3 && agent(v, "Alpha session").is_some_and(|a| list(&a["helpers"]).iter().any(|h| h["state"] == "running")) && list(&v["questions"]["open"]).iter().any(|q| q.get("voice_until").is_some())
    });
    // 1. sessions with a status and status_since, one with a running helper
    for (name, state, since) in [("Alpha session", "busy", 240), ("Figure work", "waiting", 600), ("Data tidy-up", "idle", 1800)] {
        let a = agent(&s, name).unwrap_or_else(|| panic!("no session {name}"));
        assert_eq!(a["status"], state, "{name}: {a}");
        let got = a["status_since"].as_i64().unwrap_or_else(|| panic!("{name}: no status_since: {a}"));
        assert!((since..since + 120).contains(&got), "{name}: status_since {got}, set {since} s back");
    }
    // 2. one held question with options
    let open = list(&s["questions"]["open"]);
    assert_eq!(open.len(), 1, "{open:?}");
    let labels: Vec<&str> = list(&open[0]["questions"][0]["options"]).iter().map(|o| o["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["Merge now (Recommended)", "Wait for the full check", "Keep the branch open"]);
    // 3. one waiting step and one planned step in the waiting list
    let waiting = list(&s["waiting"]);
    for (kind, text) in [("step", "Which made-up grid?"), ("plan", "which grid")] {
        let found: Vec<&Value> = waiting.iter().filter(|w| w["kind"] == kind).collect();
        assert_eq!(found.len(), 1, "one {kind}: {waiting:?}");
        assert!(found[0].to_string().contains(text), "{}", found[0]);
    }
    // 4. the routes as the server's own table has them
    let routes = copy.get("/api/routes");
    let served = routes.to_string();
    for r in ROUTES {
        assert!(served.contains(&format!("\"{}\"", r.path)), "{} is not in /api/routes", r.path);
    }
    // 5. a session that accepts a message, by the connector's route (what message_session uses)
    let secret: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state/connector/deliver.json")).unwrap()).unwrap();
    let sid = agent(&s, "Data tidy-up").unwrap()["id"].as_str().unwrap().to_string();
    let header = format!("X-Requested-By: jobs-dashboard\r\nX-Connector-Secret: {}\r\n", secret["secret"].as_str().unwrap());
    let (code, got) = copy.http("POST", "/api/connector/deliver", &header, Some(&json!({"session_id": sid, "text": "made-up message"})));
    assert_eq!((code, got["delivered"].clone()), (200, json!(true)), "{got}");
    let inbox = std::fs::read_to_string(dir.join(format!("state/agents/local/inbox/{sid}.jsonl"))).unwrap();
    assert!(inbox.contains("made-up message"), "{inbox}");
    // the made-up jobs: the six of make_fixture_state.py and the chains of MORE_JOBS in compat/testcopy.py
    let jobs = list(&s["jobs"]);
    let states: BTreeMap<&str, &str> = jobs.iter().map(|j| (j["id"].as_str().unwrap(), j["state"].as_str().unwrap())).collect();
    assert_eq!(jobs.len(), states.len(), "a job is listed twice: {jobs:?}");
    assert_eq!(states, BTreeMap::from([
        ("0101-100000-aaa1", "done"), ("0101-100100-aaa2", "failed"), ("0101-100200-aaa3", "held"),
        ("0101-100300-aaa4", "stopped"), ("0101-100400-aaa5", "done"), ("0101-100500-aaa6", "waiting"),
        ("0102-100100-bbb2", "held"), ("0102-100200-bbb3", "failed"), ("0102-100300-bbb4", "held"), ("0102-100400-bbb5", "waiting"),
    ]), "{jobs:?}");
    // the one that ended days ago is not a listed job; it is under refs, because a held job waits for it
    let refs: Vec<&str> = list(&s["refs"]).iter().map(|j| j["id"].as_str().unwrap()).collect();
    assert_eq!(refs, ["0102-100000-bbb1"], "{}", s["refs"]);
    // every job runs in the copy's own home, wherever the build folder is (it may lie inside the checkout, as on CI)
    let home = dir.canonicalize().unwrap().join("home");
    assert!(jobs.iter().chain(list(&s["refs"])).all(|j| Path::new(j["cwd"].as_str().unwrap()).starts_with(&home)), "{jobs:?}");

    // taps: answer the question, cancel the held job
    let id = open[0]["id"].as_str().unwrap();
    let question = open[0]["questions"][0]["question"].as_str().unwrap();
    let (code, got) = copy.tap(&format!("/api/voice-question/{id}/answer"), &json!({"answers": {question: "Keep the branch open"}}));
    assert_eq!(code, 200, "{got}");
    let after = copy.status_with("the answer", |v| list(&v["questions"]["open"]).iter().all(|q| q["id"] != id));
    // the tap is shown at once, and the stand-in session then takes the answer: the question is gone from its transcript
    assert_eq!(agent(&after, "Figure work").unwrap()["answered_tap"], "Keep the branch open");
    let moved = copy.status_with("the stand-in taking the answer", |v| agent(v, "Figure work").is_some_and(|a| a.get("answered_tap").is_none()));
    let a = agent(&moved, "Figure work").unwrap();
    assert_eq!((a["needs_you"].clone(), a["open_questions"].clone(), a["status"].clone()), (json!(false), json!(0), json!("busy")), "{a}");
    let (code, got) = copy.tap("/api/stop/0101-100200-aaa3", &json!({}));
    assert_eq!(code, 200, "{got}");
    assert!(std::fs::read_to_string(dir.join("state/jobs/0101-100200-aaa3.json")).unwrap().contains("\"cancelled\""));

    // stop: no process left, the port closed, the decoys untouched
    assert!(!processes_of(&dir).is_empty(), "the check sees the copy's processes");
    assert!(Command::new("kill").arg(copy.child.id().to_string()).status().unwrap().success());
    assert_eq!(copy.child.wait().unwrap().code(), Some(0));
    assert_eq!(processes_of(&dir), Vec::<String>::new());
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "the port still answers");
    assert!(snapshot(&decoy) == before, "the caller's folders changed: {:?}", snapshot(&decoy).keys().collect::<Vec<_>>());
}

#[test]
fn the_live_port_and_an_existing_folder_are_refused() {
    let tmp = common::tmp("testcopy/refused");
    let decoy = tmp.join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();
    let out = testcopy(&decoy, "8765", &tmp.join("copy")).output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("port 8765 refused"), "{out:?}");
    assert!(!tmp.join("copy").exists());
    let out = testcopy(&decoy, "0", &decoy).output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("exists; give a new folder"), "{out:?}");
    assert_eq!(std::fs::read_dir(&decoy).unwrap().count(), 0, "nothing was written there");
}
