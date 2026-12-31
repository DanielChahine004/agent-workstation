//! The seam between parts B and C of stage 4: the nudge and the chat reply read the sessions B's scan puts in the sample's `agents` key,
//! and the roster B's `job who` reads. The made-up Claude home of `tests/data/agents/` (session "beta" is idle and on the roster as
//! "beta (WSL)"; "Alpha session" is busy); the delivery run is a recorder: no session is messaged.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::idle::Decision;
use job::web::nudge::{Deliver, Run, Side};
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

mod common;
use common::{home_fixture, NOW};

struct Rec(Mutex<Vec<String>>);

impl Deliver for Rec {
    fn run(&self, _: Side, prompt: &str, _guard: Option<&std::path::Path>) -> Run {
        self.0.lock().unwrap().push(prompt.to_string());
        let titles = prompt.split_once("Titles: ").unwrap().1.split_once(". <msg>").unwrap().0;
        Run::Done(0, titles.split(" | ").map(|t| format!("SENT {t}\n")).collect())
    }
}

fn http(app: &Arc<App>, method: &str, path: &str, body: Option<&Value>, extra: &[(&str, &str)]) -> (u16, Value) {
    let body = body.map(|b| b.to_string().into_bytes());
    let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
    headers.extend(extra.iter().map(|(a, b)| (a.to_string(), b.to_string())));
    if let Some(b) = &body {
        headers.push(("Content-Length".into(), b.len().to_string()));
    }
    let req = Req { method: method.into(), target: path.into(), headers, content_length: body.as_ref().map(Vec::len), body: body.unwrap_or_default(), peer: None };
    let out = handle(app, &req);
    (out.code, serde_json::from_slice(&out.body).unwrap_or(Value::Null))
}

#[test]
fn nudge_and_say_use_the_agents_of_the_scan_and_the_roster_of_who() {
    let f = home_fixture("nudge_seam");
    std::fs::write(f.dir.join("roster.md"), std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/agents/roster.md")).unwrap()).unwrap();
    std::fs::create_dir_all(f.dir.join("state")).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\n", f.dir.display());
    let home = f.home.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, f.dir.clone())));
    app.docs.load().unwrap(); // `serve` loads the project docs before it answers
    let rec = Arc::new(Rec(Mutex::new(vec![])));
    app.nudge.set_deliver(rec.clone());
    // the scan, then its list in the sample: what the server's sampler does
    app.agents.scan(&[], NOW);
    let (agents, _) = app.agents.scan(&[], NOW + 3.0);
    let mut v = Map::new();
    v.insert("agents".into(), json!(agents));
    app.set_latest(Ok(Arc::new(Sample { v, t: NOW, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } })));
    let beta = agents.iter().find(|a| a["name"] == "beta").expect("beta is in the scan");
    assert_eq!(beta["status"], "idle");

    // Nudge: the idle session on the roster is the target, the busy one is not
    let (c, ans) = http(&app, "POST", "/api/nudge", Some(&json!({})), &[]);
    assert_eq!((c, ans["ok"].clone(), ans["idle"].clone()), (200, json!(true), json!(["beta"])), "{ans}");
    assert!(app.nudge.wait_sent(20.0));
    assert_eq!(rec.0.lock().unwrap().len(), 1);
    assert!(rec.0.lock().unwrap()[0].contains("Titles: beta"), "{:?}", rec.0.lock().unwrap());

    // Say: the token of GET /api/nudge-template, the page's own request
    let (c, t) = http(&app, "GET", "/api/nudge-template", None, &[]);
    assert_eq!(c, 200);
    let tok = t["token"].as_str().unwrap();
    let body = json!({"session": beta["id"], "message": "hello", "token": tok});
    let (c, ans) = http(&app, "POST", "/api/say", Some(&body), &[("Sec-Fetch-Site", "same-origin")]);
    assert_eq!((c, ans["ok"].clone(), ans["to"].clone()), (200, json!(true), json!("beta")), "{ans}");
    assert!(app.nudge.wait_sent(20.0));
    assert_eq!(rec.0.lock().unwrap().len(), 2);
}
