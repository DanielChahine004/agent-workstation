//! End to end: the Voice call add-on (`apps/voice/`, spec plan/specs/apps_core.md item 5). `job app install apps/voice` into a scratch
//! apps folder, `job serve` on an ephemeral port with the `posix` back-end: the add-on's server answers `/apps/voice/api/state` with the
//! `voice` and `connector` blocks the page's call button and connector card draw from. The expected blocks are Python's
//! (`voice_block` in job.py, `connector.dash_status` in connector.py), written here as literals.

mod common;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Fx {
    server: Child,
    port: u16,
    dir: common::Tmp,
}

fn voice_src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("apps/voice")
}

fn run_job(env: &[(String, String)], args: &[&str]) -> (bool, String, String) {
    let o = common::job(std::path::Path::new("/named-by-env")).args(args).envs(env.to_vec()).output().expect("run job");
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

impl Fx {
    fn env_of(dir: &Path) -> Vec<(String, String)> {
        [("JOBS_STATE", dir.join("state")), ("JOB_CONFIG", dir.join("config.toml")), ("JOB_APPS_DIR", dir.join("apps")), ("JOB_PROJECT_ROOTS", dir.join("Code")), ("JOB_BACKUPS", dir.join("backups"))]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.display().to_string()))
            .chain([("JOB_BACKEND".to_string(), "posix".to_string()), ("JOBRS_TEST_UNITS".to_string(), "1".to_string())])
            .collect()
    }

    fn scratch(name: &str) -> common::Tmp {
        let dir = common::tmp(format!("voiceapp/{name}"));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        dir
    }

    /// Installs the add-on, lets the test lay the state folder out, then starts the server.
    fn new(name: &str, setup: impl FnOnce(&Path)) -> Fx {
        let dir = Fx::scratch(name);
        let env = Fx::env_of(&dir);
        let (ok, out, err) = run_job(&env, &["app", "install", voice_src().to_str().unwrap()]);
        assert!(ok, "install: {out}{err}");
        if std::env::var_os("APPS_RED_OLD").is_some() {
            // only to run these tests against the tree before the fixes (that one has `port`, not `api`)
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            let t = dir.join("apps/voice/app.toml");
            std::fs::write(&t, std::fs::read_to_string(&t).unwrap().replace("api = true", &format!("port = {port}"))).unwrap();
        }
        setup(&dir.join("state"));
        let mut server = common::job(&dir).args(["serve", "--port", "0"]).envs(env.clone()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("start job serve");
        let mut first = String::new();
        BufReader::new(server.stdout.take().unwrap()).read_line(&mut first).expect("the server prints its address");
        let sport: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
        assert_ne!(sport, 8765, "never the live dashboard's port");
        Fx { server, port: sport, dir }
    }

    fn get(&self, path: &str) -> (u16, Vec<(String, String)>, String) {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nConnection: close\r\nHost: 127.0.0.1:{}\r\n\r\n", self.port).as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a response with headers");
        let mut lines = head.split("\r\n");
        let code = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, lines.filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_string(), v.to_string())).collect(), body.to_string())
    }

    fn state(&self) -> Value {
        let t0 = Instant::now();
        loop {
            let (c, _, b) = self.get("/apps/voice/api/state");
            if c == 200 {
                return serde_json::from_str(&b).unwrap();
            }
            assert!(t0.elapsed() < Duration::from_secs(20), "/apps/voice/api/state: {c} {b}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        // the add-on's command outlives the server: end each process that runs in this test's folder
        common::kill_processes_in(&self.dir);
    }
}

fn put(state: &Path, rel: &str, v: &Value) {
    let p = state.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, v.to_string()).unwrap();
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

#[test]
fn install_copies_the_folder_names_the_state_and_shows_the_app() {
    let dir = Fx::scratch("install");
    let env = Fx::env_of(&dir);
    let (ok, out, err) = run_job(&env, &["app", "install", voice_src().to_str().unwrap()]);
    assert!(ok, "{out}{err}");
    for f in ["app.toml", "inject.js", "server.py", "voice_audio.js", ".job.json"] {
        assert!(dir.join("apps/voice").join(f).is_file(), "{f} missing");
    }
    let j: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("apps/voice/.job.json")).unwrap()).unwrap();
    assert_eq!(j["state_dir"], json!(dir.join("state").display().to_string()));
    assert_eq!(j["source"], json!(voice_src().canonicalize().unwrap().display().to_string()), "the install records where the copy came from");
    let (ok, out, _) = run_job(&env, &["app", "ls"]);
    assert!(ok && out.starts_with("voice") && out.contains("command") && out.contains("inject"), "{out}");
    // a second install of the same name is refused and changes nothing
    std::fs::write(dir.join("apps/voice/mine.txt"), "x").unwrap();
    let (ok, _, err) = run_job(&env, &["app", "install", voice_src().to_str().unwrap()]);
    assert!(!ok && err.contains("already"), "{err}");
    assert!(dir.join("apps/voice/mine.txt").is_file());
    // a folder with no valid app.toml is refused and makes nothing
    let bad = dir.join("bad-app");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join("app.toml"), "bogus = 1\n").unwrap();
    let (ok, _, err) = run_job(&env, &["app", "install", bad.to_str().unwrap()]);
    assert!(!ok && err.contains("unknown key `bogus`"), "{err}");
    assert!(!dir.join("apps/bad-app").exists());
    let (ok, _, err) = run_job(&env, &["app", "install", dir.join("nope").to_str().unwrap()]);
    assert!(!ok && err.contains("not a folder"), "{err}");
}

#[test]
fn no_voice_json_means_no_call_button_and_an_idle_connector_has_nothing_to_show() {
    let fx = Fx::new("empty", |_| {});
    assert_eq!(fx.state()["voice"], Value::Null);
    // the server makes the connector's folder at its start: no request, no connection, all three switches on, no file fetched
    assert_eq!(fx.state()["connector"], json!({"pending": null, "connected": null, "act": {"on": true, "by": null, "t": null}, "answer_by_voice": {"on": true, "by": null, "t": null}, "answer_by_tap": {"on": true, "by": null, "t": null}, "base": null, "last_file": null}));
    // with no connector folder at all there is no card data
    std::fs::remove_dir_all(fx.dir.join("state/connector")).unwrap();
    assert_eq!(fx.state()["connector"], Value::Null);
}

#[test]
fn the_page_shows_the_switch_on_until_the_user_turns_it_off() {
    for (name, rec, on) in [("nofile", None, true), ("twohours", Some(true), true), ("off", Some(false), false)] {
        let fx = Fx::new(name, |s| {
            std::fs::create_dir_all(s.join("connector")).unwrap();
            if let Some(o) = rec {
                put(s, "connector/voiceq.json", &json!({"on": o, "by": "a page on this PC", "t": now() - 7200.0}));
            }
        });
        assert_eq!(fx.state()["connector"]["answer_by_voice"]["on"], json!(on), "{name}");
    }
}

#[test]
fn a_switch_file_with_no_true_or_false_is_an_error_naming_it() {
    let fx = Fx::new("noswitchvalue", |s| put(s, "connector/voiceq.json", &json!({})));
    let e = fx.state()["connector"]["error"].as_str().unwrap().to_string();
    assert!(e.contains("voiceq.json"), "{e}");
}

#[test]
fn answer_by_tap_is_on_until_stored_off_and_a_damaged_switch_is_named() {
    let fx = Fx::new("tapoff", |s| put(s, "connector/tapq.json", &json!({"on": false, "by": "a page on this PC", "t": 5.0})));
    assert_eq!(fx.state()["connector"]["answer_by_tap"], json!({"on": false, "by": "a page on this PC", "t": 5.0}));
    let fx = Fx::new("tapswitch", |s| put(s, "connector/tapq.json", &json!({"on": true, "by": "a page on this PC", "t": 5.0})));
    assert_eq!(fx.state()["connector"]["answer_by_tap"], json!({"on": true, "by": "a page on this PC", "t": 5.0}));
    let fx = Fx::new("notapvalue", |s| put(s, "connector/tapq.json", &json!({})));
    let e = fx.state()["connector"]["error"].as_str().unwrap().to_string();
    assert!(e.contains("tapq.json"), "{e}");
}

#[test]
fn the_voice_block_is_the_pythons() {
    let fx = Fx::new("block", |s| put(s, "voice.json", &json!({"url": "https://pc.tailnet.ts.net:8445"})));
    assert_eq!(fx.state()["voice"], json!({"url": "https://pc.tailnet.ts.net:8445"}));
    let v = fx.dir.join("state/voice.json");
    for (text, want) in [
        (r#"{"url": "https://pc.tailnet.ts.net:8445/"}"#, "must be the voice server's origin"),
        (r#"{"url": "http://pc.tailnet.ts.net:8445"}"#, "must be the voice server's origin"),
        (r#"{"nope": 1}"#, "got None"),
        ("not json", "could not be read"),
    ] {
        std::fs::write(&v, text).unwrap();
        let b = fx.state()["voice"].clone();
        let e = b["error"].as_str().unwrap_or_else(|| panic!("{text}: {b}"));
        assert!(e.contains(want) && e.contains("voice.json"), "{text}: {e}");
    }
    // http is allowed for localhost only
    std::fs::write(&v, r#"{"url": "http://localhost:8445"}"#).unwrap();
    assert_eq!(fx.state()["voice"], json!({"url": "http://localhost:8445"}));
}

#[test]
fn the_connector_block_shows_the_pending_request_and_the_connection_without_secrets() {
    let t = now();
    let fx = Fx::new("connector", |s| {
        put(s, "connector/pending.json", &json!({"req_id": "r1", "client_name": "Claude", "redirect_host": "claude.ai", "t_created": t - 5.0, "t_expires": t + 300.0, "match_code": "ABCD", "code_challenge": "secret"}));
        put(s, "connector/tokens.json", &json!({"client_name": "Claude", "approved_t": 1000.0, "last_call_t": 2000.0, "refresh_exp": t + 1000.0, "refresh_hash": "secret"}));
        put(s, "connector/act.json", &json!({"on": true, "by": "dashboard", "t": 3000.0}));
        put(s, "connector/voiceq.json", &json!({"on": true, "by": "page", "t": t - 100.0}));
        put(s, "connector/public.json", &json!({"base": "https://pc.ts.net:8446"}));
        put(s, "connector/lastfile.json", &json!({"path": "inbox/a.png", "size": 5, "t": 4000.0, "extra": 1}));
    });
    let c = fx.state()["connector"].clone();
    assert_eq!(
        c,
        json!({"pending": {"req_id": "r1", "client_name": "Claude", "redirect_host": "claude.ai", "t_created": t - 5.0, "t_expires": t + 300.0},
               "connected": {"client_name": "Claude", "approved_t": 1000.0, "last_call_t": 2000.0},
               "act": {"on": true, "by": "dashboard", "t": 3000.0}, "answer_by_voice": {"on": true, "by": "page", "t": t - 100.0},
               "answer_by_tap": {"on": true, "by": null, "t": null}, "base": "https://pc.ts.net:8446",
               "last_file": {"path": "inbox/a.png", "size": 5, "t": 4000.0}})
    );
    assert!(!fx.get("/apps/voice/api/state").2.contains("secret"));
    // an expired request and an expired connection are gone; Voice may act defaults to on, and a stored off reads off
    put(&fx.dir.join("state"), "connector/pending.json", &json!({"req_id": "r1", "t_expires": t - 1.0}));
    put(&fx.dir.join("state"), "connector/tokens.json", &json!({"refresh_exp": t - 1.0}));
    std::fs::remove_file(fx.dir.join("state/connector/act.json")).unwrap();
    let c = fx.state()["connector"].clone();
    assert_eq!((c["pending"].clone(), c["connected"].clone(), c["act"].clone()), (Value::Null, Value::Null, json!({"on": true, "by": null, "t": null})));
    put(&fx.dir.join("state"), "connector/act.json", &json!({"on": false, "by": "x", "t": 1.0}));
    assert_eq!(fx.state()["connector"]["act"], json!({"on": false, "by": "x", "t": 1.0}));
    put(&fx.dir.join("state"), "connector/act.json", &json!({}));
    let e = fx.state()["connector"]["error"].as_str().unwrap().to_string();
    assert!(e.contains("act.json"), "{e}");
}

#[test]
fn an_unreadable_connector_file_is_an_error_naming_it_not_an_empty_card() {
    let fx = Fx::new("badconn", |s| {
        std::fs::create_dir_all(s.join("connector")).unwrap();
        std::fs::write(s.join("connector/pending.json"), "{broken").unwrap();
    });
    let e = fx.state()["connector"]["error"].as_str().unwrap().to_string();
    assert!(e.contains("pending.json") && e.contains("could not be read"), "{e}");
}

#[test]
fn the_script_the_audio_and_the_models_are_served_and_listed() {
    let fx = Fx::new("served", |_| {});
    let l = fx.get("/api/addons").2;
    let l: Value = serde_json::from_str(&l).unwrap();
    let url = l[0]["inject"].as_str().unwrap();
    assert!(url.starts_with("/apps/voice/inject.js?v="), "{url}");
    let (c, h, b) = fx.get(url);
    assert_eq!(c, 200);
    assert!(h.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("javascript")), "{h:?}");
    for want in ["id=\"callbtn\"", "id=\"callbar\"", "id=\"conn\"", "/voice_audio.js", "Voice may act", "Answer by voice", "Hold to talk"] {
        assert!(b.contains(want), "inject.js lacks {want}");
    }
    let (c, h, b) = fx.get("/apps/voice/voice_audio.js");
    assert_eq!(c, 200);
    assert!(h.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("javascript")));
    assert_eq!(b, std::fs::read_to_string(voice_src().join("voice_audio.js")).unwrap());
    // the app.toml and the install's .job.json (the state folder's path) are not served
    assert_eq!(fx.get("/apps/voice/app.toml").0, 404);
    assert_eq!(fx.get("/apps/voice/.job.json").0, 404);
}

/// Security finding 5: the add-on's own port answers only a call that carries the core's secret.
#[test]
fn the_voice_server_refuses_a_call_without_the_core_secret() {
    let dir = Fx::scratch("secret");
    let env = Fx::env_of(&dir);
    let (ok, out, err) = run_job(&env, &["app", "install", voice_src().to_str().unwrap()]);
    assert!(ok, "install: {out}{err}");
    // the server takes a free port itself and says which: a port picked here could go to another test's server before this one binds it
    let mut kid = Command::new("python3").arg("server.py").current_dir(dir.join("apps/voice")).env("PORT", "0").env("JOB_APP_SECRET", "the-secret").env("JOB_APP_DIR", dir.join("apps/voice")).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
    let mut first = String::new();
    BufReader::new(kid.stdout.take().unwrap()).read_line(&mut first).expect("the voice server prints its address");
    let port: u16 = first.trim().rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no port in {first:?}"));
    let ask = |headers: &str| -> u16 {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(format!("GET /api/state HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n{headers}\r\n").as_bytes()).unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        raw.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    let none = ask("");
    let wrong = ask("X-Job-App-Secret: nope\r\n");
    let right = ask("X-Job-App-Secret: the-secret\r\n");
    let _ = kid.kill();
    let _ = kid.wait();
    assert_eq!((none, wrong, right), (403, 403, 200));
}
