//! Shadow mode, defence in depth (stage 4 merge review): the code that writes or acts checks the shadow flag itself, so a caller that
//! skips the router's refusal of every POST still changes nothing. One test in its own process: the flag is process-wide and cannot be
//! cleared. The backup, the timers' file, the nudge sender, the Go launcher and the open-session opener each refuse on their own.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::core::state;
use job::web::http::Req;
use job::web::nudge::{say_request, Deliver, Run, Side};
use job::web::timers::Timers;
use job::web::App;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct Rec(Mutex<Vec<String>>);

impl Deliver for Rec {
    fn run(&self, _: Side, prompt: &str, _guard: Option<&std::path::Path>) -> Run {
        self.0.lock().unwrap().push(prompt.to_string());
        Run::Done(0, "SENT Alpha\n".into())
    }
}

#[test]
fn in_shadow_mode_each_writer_and_actor_refuses_on_its_own() {
    let root: PathBuf = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("shadow-guards-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let st = root.join("state");
    std::fs::create_dir_all(&st).unwrap();
    std::fs::write(st.join("timers.json"), "{ not json").unwrap(); // a timers file a live server would move aside
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", root.display());
    let home = root.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, root.clone())));
    let rec = Arc::new(Rec(Mutex::default()));
    app.nudge.set_deliver(rec.clone());
    let before = |dir: &std::path::Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    };
    let st_before = before(&st);
    let root_before = before(&root);

    state::set_shadow();
    assert!(state::is_shadow());

    // the nightly backup: refused before it makes a folder or an archive
    let err = job::web::backup::backup_state(&st, &root.join("backups"), 1_797_000_000.0, 3).unwrap_err().to_string();
    assert!(err.contains("shadow"), "{err}");
    assert!(!root.join("backups").exists());

    // the timers: a file that does not parse is not moved aside
    let t = Timers::new(&st, vec![]);
    let err = t.tick(1_797_000_000.0).unwrap_err().to_string();
    assert!(err.contains("shadow"), "{err}");
    assert!(st.join("timers.json").exists());

    // the nudge sender: a chat reply is accepted by the request check, and the send itself refuses: the run is never started
    let agents = vec![json!({"id": "s1", "name": "Alpha", "status": "idle", "host": "wsl"})];
    let (code, _) = say_request(&app, &agents, Some(&json!("Alpha")), Some(&json!("hello")), 1_797_000_000.0);
    assert_eq!(code, 200);
    assert!(app.nudge.wait_sent(20.0));
    assert!(rec.0.lock().unwrap().is_empty(), "a message was sent in shadow mode: {:?}", rec.0.lock().unwrap());

    // the Go launcher: no session is started
    let e = (app.go_hooks.launch)(&json!({"id": "x"})).unwrap_err();
    assert_eq!(e.code, 409, "{}", e.msg);
    assert!(e.msg.contains("shadow"), "{}", e.msg);

    // opening a session link: refused before the opener
    let headers = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    let req = Req { method: "POST".into(), target: "/api/open-session/s1".into(), headers, body: vec![], content_length: Some(0), peer: None };
    let out = job::web::agents_api::open_session(&app, &req, "s1");
    let v: Value = serde_json::from_slice(&out.body).unwrap();
    assert_eq!((out.code, v["ok"].clone()), (409, json!(false)), "{v}");

    // the phone connector: its routes answer 403 before any route, and its secret is not written (it would replace the live server's)
    let headers = |extra: &[(&str, &str)]| -> Vec<(String, String)> { [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].iter().chain(extra).map(|(a, b)| (a.to_string(), b.to_string())).collect() };
    for path in ["/api/connector/disconnect", "/api/connector/approve", "/api/connector/act", "/api/connector/deliver"] {
        let req = Req { method: "POST".into(), target: path.into(), headers: headers(&[]), body: vec![], content_length: Some(0), peer: None };
        let out = job::web::routes::handle(&app, &req);
        assert_eq!((out.code, String::from_utf8_lossy(&out.body).into_owned()), (403, "preview: read only".to_string()), "{path}");
    }
    let err = job::web::connector::new_deliver_secret(&st).unwrap_err();
    assert!(err.contains("shadow"), "{err}");
    assert!(!st.join("connector").exists(), "the connector folder was made");

    assert_eq!(before(&st), st_before, "a file of the state folder changed");
    assert_eq!(before(&root).iter().filter(|n| !root_before.contains(n)).collect::<Vec<_>>(), Vec::<&String>::new(), "a file or folder appeared");
}
