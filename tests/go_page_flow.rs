//! The Go card's page flow over the HTTP routes, as `tests/test_session_go_page.py` of the Python workstation drives it from the
//! page: fetch the one-use token from `GET /api/nudge-template`, read `GET /api/session-go`, press Go (`POST /api/session/go` with
//! `X-Page-Token`, `Sec-Fetch-Site: same-origin` and the hash of what the card showed), press New, and a replay is refused. The
//! launcher is a recorder: no Claude, tmux or cmd.exe starts.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::gocard::{shown_hash, Hooks, Store};
use job::web::http::Req;
use job::web::routes::handle;
use job::web::App;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct Flow {
    app: Arc<App>,
    launched: Arc<Mutex<Vec<Value>>>,
}

fn flow(name: &str) -> Flow {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("go_page_flow").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let mut app = App::new(Ctx::with_config(cfg, dir.clone()));
    let launched: Arc<Mutex<Vec<Value>>> = Arc::default();
    let l = Arc::clone(&launched);
    app.go_hooks = Hooks {
        launch: Box::new(move |r| {
            l.lock().unwrap().push(r.clone());
            Ok(json!({}))
        }),
        watch: Box::new(|_| {}),
    };
    Flow { app: Arc::new(app), launched }
}

impl Flow {
    fn http(&self, method: &str, path: &str, body: Option<&Value>, extra: &[(&str, &str)]) -> (u16, String) {
        let body = body.map(|b| b.to_string().into_bytes());
        let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
        headers.extend(extra.iter().map(|(a, b)| (a.to_string(), b.to_string())));
        if let Some(b) = &body {
            headers.push(("Content-Length".into(), b.len().to_string()));
        }
        let req = Req { method: method.into(), target: path.into(), headers, content_length: body.as_ref().map(Vec::len), body: body.unwrap_or_default(), peer: None };
        let out = handle(&self.app, &req);
        (out.code, String::from_utf8(out.body).unwrap())
    }

    /// What the page does on load: the token comes with the nudge template.
    fn token(&self) -> String {
        let (c, b) = self.http("GET", "/api/nudge-template", None, &[]);
        assert_eq!(c, 200, "{b}");
        serde_json::from_str::<Value>(&b).unwrap()["token"].as_str().expect("the route hands out a token").to_string()
    }

    fn press(&self, path: &str, body: &Value, token: &str) -> (u16, String) {
        self.http("POST", path, Some(body), &[("Sec-Fetch-Site", "same-origin"), ("X-Page-Token", token), ("Content-Type", "application/json")])
    }
}

#[test]
fn token_then_go_then_new_then_a_replay_is_refused() {
    let f = flow("go");
    let store = Store { paths: &f.app.go_paths };
    let r = store.propose("PR manager", "wsl", "/tmp", "claude-opus-5-5", "auto", "replaces the old one", "test", "Do the thing.", job::core::when::now()).unwrap();
    let id = r["id"].as_str().unwrap().to_string();
    // the card is read from the route the page reads, and the hash of what it shows is what Go sends back
    let (c, b) = f.http("GET", "/api/session-go", None, &[]);
    assert_eq!(c, 200, "{b}");
    let rec = serde_json::from_str::<Value>(&b).unwrap()["records"][0].clone();
    assert_eq!((rec["id"].as_str(), rec["status"].as_str()), (Some(id.as_str()), Some("ready")));
    let go = json!({"id": id, "shown": shown_hash(&rec).unwrap()});
    // a Go with the page's header alone, or with a token nobody issued, starts nothing
    assert_eq!(f.http("POST", "/api/session/go", Some(&go), &[("Sec-Fetch-Site", "same-origin")]).0, 403);
    assert_eq!(f.press("/api/session/go", &go, "forged").0, 403);
    assert!(f.launched.lock().unwrap().is_empty());
    // Go with a real token starts the session
    let t1 = f.token();
    let (c, b) = f.press("/api/session/go", &go, &t1);
    assert_eq!(c, 200, "{b}");
    assert_eq!(f.launched.lock().unwrap().iter().map(|r| r["id"].clone()).collect::<Vec<_>>(), [json!(id)]);
    // the same request again: the token is used up (403); with a new token the record is no longer ready (409)
    assert_eq!(f.press("/api/session/go", &go, &t1).0, 403);
    let (c, b) = f.press("/api/session/go", &go, &f.token());
    assert_eq!((c, b.contains("not ready")), (409, true), "{b}");
    assert_eq!(f.launched.lock().unwrap().len(), 1, "a replay starts nothing");
    // New: a blank session in a folder, with its own token, once
    let new = json!({"place": "wsl", "dir": "/tmp", "model": "claude-opus-5-5"});
    let t2 = f.token();
    let (c, b) = f.press("/api/session/new", &new, &t2);
    assert_eq!(c, 200, "{b}");
    assert_eq!(f.launched.lock().unwrap().len(), 2);
    assert_eq!(f.press("/api/session/new", &new, &t2).0, 403, "a token is used once");
    assert_eq!(f.launched.lock().unwrap().len(), 2);
}

#[test]
fn a_card_changed_after_it_was_shown_is_not_started() {
    let f = flow("changed");
    let store = Store { paths: &f.app.go_paths };
    let r = store.propose("PR manager", "wsl", "/tmp", "claude-opus-5-5", "auto", "w", "test", "Do the thing.", job::core::when::now()).unwrap();
    let go = json!({"id": r["id"], "shown": "0".repeat(64)});
    let (c, b) = f.press("/api/session/go", &go, &f.token());
    assert_eq!((c, b.contains("changed after the card was shown")), (409, true), "{b}");
    assert!(f.launched.lock().unwrap().is_empty());
}
