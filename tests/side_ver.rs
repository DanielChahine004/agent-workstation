//! The versions the status carries for the four side routes (`session_go_ver`, `nodes_ver`, `voice_acts_ver`, `commands_ver`): a page
//! fetches a route only when its version changes, so for every input of a route's answer, a change of the answer must change the
//! version (or make it null, which the page polls). Expected values come from that rule alone; all records and files are made up.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::gocard::GoPaths;
use job::web::http::Req;
use job::web::idle::Decision;
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BIN: &str = "2.1.345-0cb6427fc088";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Route {
    SessionGo,
    Commands,
    VoiceActs,
    Nodes,
}

impl Route {
    fn path(self) -> &'static str {
        match self {
            Route::SessionGo => "/api/session-go",
            Route::Commands => "/api/commands",
            Route::VoiceActs => "/api/voice-acts",
            Route::Nodes => "/api/cluster/nodes",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Route::SessionGo => "session_go_ver",
            Route::Commands => "commands_ver",
            Route::VoiceActs => "voice_acts_ver",
            Route::Nodes => "nodes_ver",
        }
    }
}

/// The route's answer as the page reads it, and the version the status names for it.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    ver: Value,
    code: u16,
    body: String,
}

struct World {
    d: common::Tmp,
    app: Arc<App>,
    /// The session names the sample holds.
    agents: Vec<(String, String)>,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

fn config(d: &common::Tmp, label: &str) -> Config {
    let home = d.display().to_string();
    let t = format!("state_dir = \"{home}/state\"\naway_file = \"{home}/away-mode.md\"\naway_log = \"{home}/away-log.md\"\nroster = \"{home}/roster.md\"\nproject_roots = [\"{home}/code\"]\ncluster_label = \"{label}\"\n");
    Config::parse(Some(&t), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap()
}

fn build_app(d: &common::Tmp, label: &str, new_dir: &str) -> Arc<App> {
    let mut app = App::new(Ctx::with_config(config(d, label), d.to_path_buf()));
    let p = &app.go_paths;
    app.go_paths = Arc::new(GoPaths { state: p.state.clone(), cli_dir: d.join("cli"), wsl_projects: d.join("projects"), win: None, new_dir: new_dir.into() });
    let app = Arc::new(app);
    app.docs.load().unwrap();
    app
}

fn world(name: &str) -> World {
    let d = common::tmp(format!("side_ver/{name}"));
    for f in ["state/jobs", "state/connector/pending", "code"] {
        std::fs::create_dir_all(d.join(f)).unwrap();
    }
    let app = build_app(&d, "CLUSTER", "/made/up");
    World { d, app, agents: vec![] }
}

impl World {
    fn path(&self, rel: &str) -> PathBuf {
        self.d.join(rel)
    }

    /// A second server over the same state, started with another config.
    fn other(&self, name: &str, label: &str, new_dir: &str) -> World {
        let d = common::tmp(format!("side_ver/{name}"));
        std::fs::create_dir_all(d.join("state/jobs")).unwrap();
        World { d, app: build_app(&self.d, label, new_dir), agents: vec![] }
    }

    /// Write a file as the writers do: a new file moved into place.
    fn put(&self, rel: &str, text: &str) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(tmp, p).unwrap();
    }

    fn json(&self, rel: &str, v: Value) {
        self.put(rel, &v.to_string());
    }

    fn drop_file(&self, rel: &str) {
        match std::fs::remove_file(self.path(rel)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{rel}: {e}"),
            _ => {}
        }
    }

    fn mode(&self, rel: &str, mode: u32) {
        std::fs::set_permissions(self.path(rel), std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn binary(&self, name: &str, head: &[u8], mode: u32) {
        let rel = format!("cli/{name}");
        std::fs::create_dir_all(self.path("cli")).unwrap();
        std::fs::write(self.path(&rel), head).unwrap();
        self.mode(&rel, mode);
    }

    /// A reading taken from the disk, as the sampler takes one: every job record, and the sessions.
    fn sample(&self) {
        let mut jobs: Vec<Value> = std::fs::read_dir(self.path("state/jobs")).unwrap().map(|e| serde_json::from_slice(&std::fs::read(e.unwrap().path()).unwrap()).unwrap()).collect();
        jobs.sort_by_key(|j| j["id"].as_str().unwrap().to_string());
        let agents: Vec<Value> = self.agents.iter().map(|(id, name)| json!({"id": id, "name": name, "jobs": [], "closed": false, "state": "idle", "status_t": 1000.0, "status_since": 0})).collect();
        let v = json!({"t": 1000.0, "jobs": jobs, "agents": agents, "history": [], "machine": {}, "headline": {"needs_you": 0, "working": 0}});
        let s = Sample { v: v.as_object().unwrap().clone(), t: 1000.0, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } };
        self.app.set_latest(Ok(Arc::new(s)));
    }

    fn get(&self, target: &str) -> job::web::http::Out {
        let headers = vec![("Host".to_string(), "127.0.0.1:1".to_string()), ("X-Not-A-Viewer".to_string(), "1".to_string())];
        handle(&self.app, &Req { method: "GET".into(), target: target.into(), headers, content_length: None, body: vec![], peer: None })
    }

    fn vers(&self) -> Value {
        self.sample();
        let o = self.get("/api/status");
        assert_eq!(o.code, 200, "{}", String::from_utf8_lossy(&o.body));
        serde_json::from_slice(&o.body).unwrap()
    }

    fn seen(&self, r: Route) -> Seen {
        let status = self.vers();
        let ver = status.get(r.key()).unwrap_or_else(|| panic!("no {} in the status", r.key())).clone();
        let o = self.get(r.path());
        let body = match serde_json::from_slice::<Value>(&o.body) {
            Ok(mut v) => {
                // the server's clock in the voice list is used only to count down a waiting act, and then the version is null
                if r == Route::VoiceActs {
                    v.as_object_mut().unwrap().remove("now");
                }
                v.to_string()
            }
            Err(_) => String::from_utf8_lossy(&o.body).into_owned(),
        };
        Seen { ver, code: o.code, body }
    }

    /// Change one input: the answer must change, and the version with it. Returns what is seen after.
    fn changes(&self, r: Route, what: &str, change: impl FnOnce(&World)) -> Seen {
        let before = self.seen(r);
        change(self);
        let after = self.seen(r);
        assert_ne!((before.code, &before.body), (after.code, &after.body), "{r:?}: {what}: the answer did not change");
        assert!(before.ver != after.ver || after.ver.is_null(), "{r:?}: {what}: the answer changed and the version did not: {}\n{}\n{}", after.ver, before.body, after.body);
        after
    }
}

fn go_record(id: &str, status: &str, t: f64) -> Value {
    json!({"id": id, "status": status, "title": "made-up", "prompt": "p", "place": "wsl", "dir": "/made/up", "model": "m", "mode": "auto", "created": t, "claimed_t": t, "done_t": t})
}

fn card(id: &str, status: &str, done_t: f64) -> Value {
    json!({"id": id, "status": status, "title": "made-up card", "by": "a test", "done_t": done_t, "session": "s1", "when": ""})
}

fn job_rec(id: &str, state: &str, desk: bool, ended: Option<f64>) -> Value {
    let mut v = json!({"id": id, "state": state, "submitted": 1000.0, "cmd": "true", "cwd": "/made/up", "why": "made-up", "project": "alpha"});
    if desk {
        v["desk"] = json!({"does": "d", "risk": "r"});
    }
    if let Some(t) = ended {
        v["ended"] = json!(t);
    }
    v
}

fn act(id: &str, state: &str, t: f64) -> Value {
    json!({"id": id, "state": state, "created": t, "expires": t + 300.0, "method": "POST", "path": "/api/stop/x", "body": {}})
}

#[test]
fn session_go_every_input() {
    let w = world("session_go");
    let (r, t) = (Route::SessionGo, now());
    w.changes(r, "a record appears", |w| w.json("state/session_go.json", json!([go_record("aaaaaaaa", "ready", t)])));
    w.changes(r, "a record changes", |w| w.json("state/session_go.json", json!([go_record("aaaaaaaa", "failed", t)])));
    w.changes(r, "the binaries folder appears, empty", |w| std::fs::create_dir(w.path("cli")).unwrap());
    w.changes(r, "a binary arrives", |w| w.binary(BIN, b"\x7fELF", 0o755));
    w.changes(r, "it loses its execute bit", |w| w.mode(&format!("cli/{BIN}"), 0o644));
    w.changes(r, "it gets it back", |w| w.mode(&format!("cli/{BIN}"), 0o755));
    w.changes(r, "its content is no program", |w| std::fs::write(w.path(&format!("cli/{BIN}")), b"text").unwrap());
    w.changes(r, "a newer binary", |w| w.binary("2.2.0-abcdef", b"\x7fELF", 0o755));
    w.changes(r, "the folder cannot be listed", |w| w.mode("cli", 0o000));
    w.changes(r, "and can again", |w| w.mode("cli", 0o755));
    w.changes(r, "the records file cannot be read", |w| w.mode("state/session_go.json", 0o000));
    w.changes(r, "the records file is damaged", |w| {
        w.drop_file("state/session_go.json");
        w.put("state/session_go.json", "{");
    });
    // the new-session folder is fixed at start: a server with another one names another version
    w.json("state/session_go.json", json!([]));
    let one = w.seen(r);
    let other = w.other("session_go_other", "CLUSTER", "/made/other");
    let two = other.seen(r);
    assert!(one.body != two.body && one.ver != two.ver, "{one:?} {two:?}");
}

#[test]
fn a_missing_binaries_folder_and_an_empty_one_are_two_answers() {
    let w = world("cli_missing");
    w.changes(Route::SessionGo, "the binaries folder appears, empty", |w| std::fs::create_dir(w.path("cli")).unwrap());
    w.changes(Route::SessionGo, "the binaries folder goes", |w| std::fs::remove_dir(w.path("cli")).unwrap());
}

#[test]
fn nodes_every_input() {
    let w = world("nodes");
    let r = Route::Nodes;
    w.changes(r, "a machine is added", |w| w.app.nodes.write().unwrap().push("alpha".into()));
    w.changes(r, "the first sample", |w| w.json("state/cluster_nodes.json", json!({"t": 1, "nodes": {}})));
    w.changes(r, "a new sample", |w| w.json("state/cluster_nodes.json", json!({"t": 2, "nodes": {}})));
    w.changes(r, "the sample rewritten in place", |w| std::fs::write(w.path("state/cluster_nodes.json"), "{\"t\":30,\"nodes\":{}}").unwrap());
    w.changes(r, "a second machine", |w| w.app.nodes.write().unwrap().push("beta".into()));
    w.changes(r, "the sample is damaged", |w| w.put("state/cluster_nodes.json", "["));
    w.changes(r, "the sample goes", |w| w.drop_file("state/cluster_nodes.json"));
    // the label is fixed at start: a server with another one names another version
    w.json("state/cluster_nodes.json", json!({"t": 4, "nodes": {}}));
    let one = w.seen(r);
    let other = w.other("nodes_other", "OTHER", "/made/up");
    other.app.nodes.write().unwrap().extend(["alpha".to_string(), "beta".to_string()]);
    let two = other.seen(r);
    assert!(one.body != two.body && one.ver != two.ver, "{one:?} {two:?}");
}

#[test]
fn a_sample_that_can_no_longer_be_read_is_a_new_version() {
    let w = world("nodes_mode");
    w.app.nodes.write().unwrap().push("alpha".into());
    w.json("state/cluster_nodes.json", json!({"t": 1, "nodes": {}}));
    w.changes(Route::Nodes, "the sample cannot be read", |w| w.mode("state/cluster_nodes.json", 0o000));
}

#[test]
fn voice_acts_every_input() {
    let w = world("voice");
    let (r, t) = (Route::VoiceActs, now());
    w.changes(r, "a run is logged", |w| w.json("state/connector/voice_runs.json", json!({"runs": [{"t": t, "title": "one", "by": "voice"}]})));
    w.changes(r, "a second run", |w| w.json("state/connector/voice_runs.json", json!({"runs": [{"t": t, "title": "one", "by": "voice"}, {"t": t, "title": "two", "by": "page"}]})));
    let s = w.changes(r, "an act waits", |w| w.json("state/connector/pending/0000000000000000.json", act("0000000000000000", "waiting", t)));
    assert!(s.ver.is_null(), "{s:?}");
    let s = w.changes(r, "the act is refused", |w| w.json("state/connector/pending/0000000000000000.json", act("0000000000000000", "refused", t)));
    assert!(s.ver.is_string(), "{s:?}");
    // an act past its time is expired by the route's first answer, and the version is a text again after it
    w.json("state/connector/pending/1111111111111111.json", act("1111111111111111", "waiting", t - 400.0));
    w.seen(r);
    assert!(w.seen(r).ver.is_string());
    let s = w.changes(r, "a damaged act", |w| w.put("state/connector/pending/2222222222222222.json", "{"));
    assert!(s.code == 500 && s.ver.is_null(), "{s:?}");
    w.drop_file("state/connector/pending/2222222222222222.json");
    w.changes(r, "a damaged run log", |w| w.put("state/connector/voice_runs.json", "{"));
    w.changes(r, "the run log goes", |w| w.drop_file("state/connector/voice_runs.json"));
}

#[test]
fn commands_every_input() {
    let mut w = world("commands");
    let (r, t) = (Route::Commands, now());
    w.changes(r, "an ended card", |w| w.json("state/command_cards.json", json!([card("aaaaaaaa", "done", t)])));
    w.changes(r, "its result", |w| {
        let mut c = card("aaaaaaaa", "done", t);
        c["result"] = json!("Done.");
        w.json("state/command_cards.json", json!([c]));
    });
    w.changes(r, "a second card", |w| w.json("state/command_cards.json", json!([card("aaaaaaaa", "done", t), card("bbbbbbbb", "failed", t)])));
    let before = w.seen(r);
    w.agents = vec![("s1".into(), "Alpha".into())];
    let named = w.seen(r);
    assert!(before.body != named.body && before.ver != named.ver, "a session gets a name: {before:?} {named:?}");
    w.agents = vec![("s1".into(), "Beta".into())];
    assert_ne!(w.seen(r).ver, named.ver, "a session is renamed");
    let s = w.changes(r, "a card waits", |w| w.json("state/command_cards.json", json!([card("aaaaaaaa", "ready", t)])));
    assert!(s.ver.is_null(), "{s:?}");
    w.json("state/command_cards.json", json!([card("aaaaaaaa", "done", t)]));
    let s = w.changes(r, "a desk command waits", |w| w.json("state/jobs/0101-000000-aaaa.json", job_rec("0101-000000-aaaa", "held", true, None)));
    assert!(s.ver.is_null(), "{s:?}");
    let s = w.changes(r, "it runs", |w| w.json("state/jobs/0101-000000-aaaa.json", job_rec("0101-000000-aaaa", "running", true, None)));
    assert!(s.ver.is_null(), "{s:?}");
    let s = w.changes(r, "it ended long ago", |w| w.json("state/jobs/0101-000000-aaaa.json", job_rec("0101-000000-aaaa", "done", true, Some(t - 200_000.0))));
    assert!(s.ver.is_string(), "{s:?}");
    w.changes(r, "a damaged card file", |w| w.put("state/command_cards.json", "{"));
}

/// A desk command that ended shows nothing that moves with time, so its version is named (the page stops polling), and every input
/// of its card moves it.
#[test]
fn an_ended_desk_command_has_a_named_version() {
    let mut w = world("desk_ended");
    let (r, t) = (Route::Commands, now());
    let file = "state/jobs/0101-000000-aaaa.json";
    let log = "state/logs/0101-000000-aaaa.log";
    let ended = |state: &str, t: f64| {
        let mut j = job_rec("0101-000000-aaaa", state, true, Some(t));
        j["session"] = json!("s1");
        j
    };
    w.json(file, ended("done", t));
    let one = w.seen(r);
    assert!(one.ver.is_string() && one.body.contains("made-up"), "{one:?}");
    assert_eq!(w.seen(r), one, "nothing moves with time alone");
    let named = |s: Seen| assert!(s.ver.is_string(), "{s:?}");
    named(w.changes(r, "its log gets a first line", |w| w.put(log, "made-up first line\n")));
    named(w.changes(r, "the line changes", |w| w.put(log, "another line\n")));
    named(w.changes(r, "its record changes", |w| w.json(file, ended("failed", t))));
    let before = w.seen(r);
    w.agents = vec![("s1".into(), "Alpha".into())];
    let after = w.seen(r);
    assert!(before.body != after.body && before.ver != after.ver && after.ver.is_string(), "its session gets a name: {before:?} {after:?}");
    named(w.changes(r, "it is dismissed", |w| w.json("state/desk_jobs_dismissed.json", json!(["0101-000000-aaaa"]))));
    w.drop_file("state/desk_jobs_dismissed.json");
    // it leaves the view a day after it ended: by the clock alone
    w.json(file, ended("done", now() - 86400.0 + 3.0));
    let before = w.seen(r);
    std::thread::sleep(Duration::from_millis(3500));
    let after = w.seen(r);
    assert!(before.body != after.body && before.ver != after.ver, "{before:?} {after:?}");
}

#[test]
fn a_cards_output_file_is_an_input() {
    let w = world("has_output");
    w.json("state/command_cards.json", json!([card("aaaaaaaa", "done", now())]));
    w.changes(Route::Commands, "the output file appears", |w| w.put("state/command_card_aaaaaaaa.out", "x"));
    w.changes(Route::Commands, "the output file goes", |w| w.drop_file("state/command_card_aaaaaaaa.out"));
}

#[test]
fn the_dismissed_desk_jobs_file_is_an_input() {
    let w = world("hidden");
    w.json("state/command_cards.json", json!([card("aaaaaaaa", "done", now())]));
    w.changes(Route::Commands, "the list of dismissed desk jobs is damaged", |w| w.put("state/desk_jobs_dismissed.json", "{"));
}

#[test]
fn an_ended_card_waits_for_no_job() {
    let w = world("waits_on");
    let mut c = card("aaaaaaaa", "done", now());
    c["when"] = json!("no-jobs");
    w.json("state/command_cards.json", json!([c]));
    let before = w.seen(Route::Commands);
    w.json("state/jobs/0101-000000-bbbb.json", job_rec("0101-000000-bbbb", "running", false, None));
    let after = w.seen(Route::Commands);
    assert_eq!(before, after, "a job that starts changes nothing of a card that ended");
}

/// Inputs that change with the clock alone, and files read once and kept: a file is kept only once it is 2 s old.
#[test]
fn the_clock_and_a_kept_file() {
    let w = world("clock");
    let t = now();
    let day = 86400.0;
    w.json("state/session_go.json", json!([go_record("aaaaaaaa", "dismissed", t - day + 4.0), go_record("bbbbbbbb", "starting", t - 300.0 + 4.0)]));
    w.json("state/command_cards.json", json!([card("aaaaaaaa", "done", t - day + 4.0), card("bbbbbbbb", "done", t)]));
    w.json("state/connector/voice_runs.json", json!({"runs": [{"t": t - 900.0 + 4.0, "title": "old", "by": "voice"}]}));
    w.json("state/connector/pending/0000000000000000.json", act("0000000000000000", "done", t));
    let all = [Route::SessionGo, Route::Commands, Route::VoiceActs];
    std::thread::sleep(Duration::from_millis(2200));
    w.seen(Route::SessionGo);
    let before = all.map(|r| w.seen(r));
    assert_eq!(all.map(|r| w.seen(r)), before, "kept files give the same versions");
    std::thread::sleep(Duration::from_millis(2500));
    for (r, b) in all.iter().zip(&before) {
        let a = w.seen(*r);
        assert_ne!(a.body, b.body, "{r:?}: the clock passed a limit");
        assert_ne!(a.ver, b.ver, "{r:?}: the clock passed a limit: {a:?}");
    }
    // and each kept file, changed, is read again
    std::thread::sleep(Duration::from_millis(2200));
    for r in all {
        w.seen(r);
    }
    w.changes(Route::SessionGo, "a kept records file changes", |w| w.json("state/session_go.json", json!([go_record("cccccccc", "ready", t)])));
    w.changes(Route::Commands, "a kept card file changes", |w| w.json("state/command_cards.json", json!([card("cccccccc", "done", t)])));
    w.changes(Route::VoiceActs, "a kept run log changes", |w| w.json("state/connector/voice_runs.json", json!({"runs": [{"t": t, "title": "new", "by": "voice"}]})));
    w.changes(Route::VoiceActs, "a kept pending folder gets an act", |w| w.json("state/connector/pending/1111111111111111.json", act("1111111111111111", "waiting", now())));
}

/// xorshift64*: the same steps on every run.
struct Rng(u64);

impl Rng {
    fn n(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % n
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.n(v.len() as u64) as usize]
    }
}

const STEPS: usize = 600;
/// Ages well on each side of every limit, so no limit is crossed between the status and the route of one step.
const AGES: [f64; 6] = [0.0, 100.0, 600.0, 1200.0, 3600.0, 100_000.0];

fn random_step(w: &mut World, r: Route, g: &mut Rng, t: f64) {
    let ids = ["aaaaaaaa", "bbbbbbbb", "cccccccc"];
    match r {
        Route::SessionGo => match g.n(5) {
            0 | 1 => {
                let n = g.n(3);
                let recs: Vec<Value> = (0..n).map(|i| go_record(ids[i as usize], g.pick::<&str>(&["ready", "started", "failed", "dismissed", "needs_desk", "starting"]), t - g.pick(&AGES))).collect();
                w.json("state/session_go.json", Value::Array(recs));
            }
            2 => {
                let name = *g.pick(&[BIN, "2.2.0-abcdef", "notes.txt"]);
                if w.path("cli").is_dir() {
                    w.mode("cli", 0o755);
                }
                w.drop_file(&format!("cli/{name}"));
                if g.n(3) > 0 {
                    w.binary(name, g.pick::<&[u8]>(&[b"\x7fELF", b"text"]), *g.pick(&[0o755, 0o644]));
                }
            }
            3 => {
                if w.path("cli").is_dir() {
                    w.mode("cli", 0o755);
                    std::fs::remove_dir_all(w.path("cli")).unwrap();
                } else {
                    std::fs::create_dir(w.path("cli")).unwrap();
                }
            }
            _ => {}
        },
        Route::Nodes => match g.n(6) {
            0 => {
                let mut n = w.app.nodes.write().unwrap();
                if g.n(2) == 0 {
                    n.pop();
                } else {
                    n.push(g.pick::<&str>(&["alpha", "beta"]).to_string());
                }
            }
            1 => w.json("state/cluster_nodes.json", json!({"t": g.n(3), "nodes": {}})),
            2 => w.drop_file("state/cluster_nodes.json"),
            3 => w.put("state/cluster_nodes.json", "["),
            4 if w.path("state/cluster_nodes.json").is_file() => w.mode("state/cluster_nodes.json", *g.pick(&[0o000, 0o644])),
            _ => {}
        },
        Route::VoiceActs => match g.n(5) {
            0 | 1 => {
                let n = g.n(4);
                let runs: Vec<Value> = (0..n).map(|_| json!({"t": t - g.pick(&AGES), "title": g.pick::<&str>(&["one", "two"]), "by": g.pick::<&str>(&["voice", "page"])})).collect();
                w.json("state/connector/voice_runs.json", json!({"runs": runs}));
            }
            2 => {
                let id = *g.pick(&["0000000000000000", "1111111111111111"]);
                let state = *g.pick(&["waiting", "running", "done", "refused"]);
                w.json(&format!("state/connector/pending/{id}.json"), act(id, state, t - g.pick(&AGES)));
            }
            3 => w.drop_file(&format!("state/connector/pending/{}.json", g.pick::<&str>(&["0000000000000000", "1111111111111111"]))),
            _ => {}
        },
        Route::Commands => match g.n(9) {
            0..=2 => {
                let n = g.n(3);
                let cards: Vec<Value> = (0..n)
                    .map(|i| {
                        let status = *g.pick(&["done", "failed", "dismissed", "done", "failed", "ready"]);
                        let mut c = card(ids[i as usize], status, t - g.pick(&AGES));
                        c["when"] = json!(g.pick::<&str>(&["", "no-jobs", "no-jobs-of alpha"]));
                        c["result"] = json!(g.pick::<&str>(&["Done.", "Failed."]));
                        c["session"] = json!(g.pick::<&str>(&["s1", "s2"]));
                        c
                    })
                    .collect();
                w.json("state/command_cards.json", Value::Array(cards));
            }
            3 => {
                let p = format!("state/command_card_{}.out", g.pick(&ids));
                if w.path(&p).is_file() {
                    w.drop_file(&p);
                } else {
                    w.put(&p, "x");
                }
            }
            4 => w.agents = (0..g.n(3)).map(|i| (format!("s{}", i + 1), g.pick::<&str>(&["Alpha", "Beta"]).to_string())).collect(),
            5 => {
                let id = *g.pick(&["0101-000000-aaaa", "0101-000000-bbbb"]);
                let state = *g.pick(&["held", "running", "done", "failed"]);
                let (desk, age) = (g.n(3) == 0, *g.pick(&AGES));
                w.json(&format!("state/jobs/{id}.json"), job_rec(id, state, desk, matches!(state, "done" | "failed").then_some(t - age)));
            }
            7 => w.put(&format!("state/logs/{}.log", g.pick::<&str>(&["0101-000000-aaaa", "0101-000000-bbbb"])), g.pick::<&str>(&["one\n", "two\n", ""])),
            6 => w.put("state/desk_jobs_dismissed.json", g.pick::<&str>(&["[]", "[\"0101-000000-aaaa\"]", "{"])),
            _ => {}
        },
    }
}

/// Over random changes of the made-up state: an answer that differs from the last one never carries the last one's version.
fn property(r: Route, seed: u64) {
    let mut w = world(&format!("property_{r:?}"));
    let (mut g, t) = (Rng(seed), now());
    let mut prev = w.seen(r);
    let (mut differing, mut named) = (0, 0);
    for step in 0..STEPS {
        random_step(&mut w, r, &mut g, t);
        let cur = w.seen(r);
        if (cur.code, &cur.body) != (prev.code, &prev.body) {
            differing += 1;
            assert!(cur.ver.is_null() || cur.ver != prev.ver, "{r:?} step {step} (seed {seed}): the answer changed under version {}\n{}\n{}", cur.ver, prev.body, cur.body);
        }
        named += usize::from(cur.ver.is_string());
        prev = cur;
    }
    // the run means something only when answers changed and versions were named
    assert!(differing > STEPS / 10 && named > STEPS / 5, "{r:?}: {differing} changes, {named} named versions of {STEPS}");
}

#[test]
fn property_session_go() {
    property(Route::SessionGo, 0x9e37_79b9_7f4a_7c15);
}

#[test]
fn property_commands() {
    property(Route::Commands, 0x2545_f491_4f6c_dd1d);
}

#[test]
fn property_voice_acts() {
    property(Route::VoiceActs, 0x1234_5678_9abc_def1);
}

#[test]
fn property_nodes() {
    property(Route::Nodes, 0x0fed_cba9_8765_4321);
}
