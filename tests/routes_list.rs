//! `GET /api/routes` lists what the router serves. Two guards: (1) every table entry is served: the real handler answers its
//! example with something other than the router's own "no such route" answer; (2) every path the router's source names is in
//! the table. A dropped route or an unlisted new route fails here.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::route_list::{ROUTES, Route};
use job::web::routes::handle;
use job::web::App;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// Routes that answer the router's own 404 until a screenshot exists; only the source guard covers them.
const UNPROBED: [&str; 1] = ["/api/shot/<session>/<image>"];
const JOB: &str = "0101-100000-aaa1";

fn app(name: &str) -> (Arc<App>, common::Tmp) {
    let dir = common::tmp(format!("routes_list/{name}"));
    std::fs::create_dir_all(dir.join("state/jobs")).unwrap();
    // one finished job, so the job buttons reach their handler (an unknown job answers like an unrouted path)
    let rec = serde_json::json!({"id": JOB, "state": "done", "submitted": 1.0, "name": "fixture", "cmd": "true", "project": "p"});
    // a project the docs know
    std::fs::create_dir_all(dir.join("demo/plan")).unwrap();
    std::fs::write(dir.join("demo/correspondence.md"), "# Demo\n").unwrap();
    std::fs::write(dir.join("demo/plan/x.md"), "x\n").unwrap();
    std::fs::copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/icons/icon-192.png"), dir.join("demo/plan/x.png")).unwrap();
    std::fs::write(dir.join(format!("state/jobs/{JOB}.json")), rec.to_string()).unwrap();
    // the watched pull request the view's example asks for (unwatched, the view answers the router's own "not found")
    std::fs::write(dir.join("state/github.json"), r#"{"needs": [{"repo": "owner/name", "number": 1, "stamp": "s"}], "waiting": [], "recent": [], "ci": [], "counts": {}}"#).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    app.docs.load().unwrap(); // `serve` loads the project docs before it answers
    (app, dir)
}

fn ask(app: &Arc<App>, method: &str, target: &str, body: &str) -> (u16, String) {
    let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
    let content_length = (method == "POST" && !body.is_empty()).then_some(body.len());
    if let Some(n) = content_length {
        headers.push(("Content-Length".into(), n.to_string()));
    }
    let req = Req { method: method.into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None };
    let out = handle(app, &req);
    (out.code, String::from_utf8_lossy(&out.body).into_owned())
}

/// What the router answers for a path nothing serves: a GET "not found", a POST "no such job".
fn unrouted(method: &str, code: u16, body: &str) -> bool {
    code == 404 && body == if method == "GET" { "not found" } else { "no such job" }
}

#[test]
fn every_listed_route_is_served() {
    let (a, _dir) = app("served");
    let mut missing = vec![];
    for r in ROUTES.iter().filter(|r| !UNPROBED.contains(&r.path)) {
        let (code, body) = ask(&a, r.method, r.example, r.probe);
        if unrouted(r.method, code, &body) {
            missing.push(format!("{} {} ({})", r.method, r.example, r.path));
        }
    }
    assert!(missing.is_empty(), "listed but not served: {missing:?}");
}

#[test]
fn the_unrouted_answer_is_what_the_check_looks_for() {
    let (a, _dir) = app("unrouted");
    for (m, t) in [("GET", "/api/no-such-route"), ("POST", "/api/no-such-route")] {
        let (c, b) = ask(&a, m, t, "");
        assert!(unrouted(m, c, &b), "{m} {t}: {c} {b}");
    }
}

/// Does the table hold a route whose pattern starts with this literal (a path, or the fixed head of a pattern)?
fn listed(lit: &str) -> bool {
    let lit = lit.trim_end_matches('/');
    ROUTES.iter().any(|r| r.path == lit || r.path.starts_with(&format!("{lit}/")) || r.path.starts_with(&format!("{lit}-")))
}

fn rs_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn every_path_the_router_names_is_listed() {
    let mut files = vec![];
    rs_files(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web"), &mut files);
    let lit = regex::Regex::new(r#"r?"\^?(/(?:api/|fonts/|map\.js|manifest\.webmanifest|icon)[A-Za-z0-9/_.-]*)"#).unwrap();
    let mut unlisted = vec![];
    for f in files.into_iter().filter(|f| !f.ends_with("route_list.rs")) {
        let text = std::fs::read_to_string(&f).unwrap();
        let code = text.split("#[cfg(test)]").next().unwrap(); // the tests' own paths are no routes
        for c in lit.captures_iter(code) {
            if !listed(&c[1]) {
                unlisted.push(format!("{} in {}", &c[1], f.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap().display()));
            }
        }
    }
    unlisted.sort();
    unlisted.dedup();
    assert!(unlisted.is_empty(), "named by the router, missing from the table: {unlisted:?}");
}

#[test]
fn the_endpoint_answers_the_table() {
    let (a, _dir) = app("endpoint");
    let (c, b) = ask(&a, "GET", "/api/routes", "");
    assert_eq!(c, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    let list = v["routes"].as_array().unwrap();
    assert_eq!(list.len(), ROUTES.len());
    let stop = list.iter().find(|r| r["path"] == "/api/stop/<job>").unwrap();
    assert_eq!((stop["method"].as_str(), stop["kind"].as_str(), stop["weight"].as_str()), (Some("POST"), Some("action"), Some("weighty")));
    let away = list.iter().find(|r| r["path"] == "/api/away").unwrap();
    assert_eq!(away["body"][0], serde_json::json!({"name": "on", "type": "boolean", "required": true}));
    // the Host check of every other GET
    let mut req = Req { method: "GET".into(), target: "/api/routes".into(), headers: vec![("Host".into(), "evil.example".into())], body: vec![], content_length: None, peer: None };
    assert_eq!(handle(&a, &req).code, 403);
    req.headers[0].1 = "127.0.0.1:1".into();
    assert_eq!(handle(&a, &req).code, 200);
}

#[test]
fn table_is_well_formed() {
    let mut seen = std::collections::HashSet::new();
    for Route { method, path, kind, weight, .. } in ROUTES {
        assert!(seen.insert((method, path)), "duplicate {method} {path}");
        assert!(["view", "action", "asset", "page"].contains(kind), "{path}");
        assert!(["light", "weighty", "never"].contains(weight), "{path}");
        assert_eq!(*kind == "action", *method == "POST", "{path}");
    }
}

/// The tests call the handler with a body in hand; the server reads one only for the routes `wants_body` names, so a route left out
/// there answers every real request "bad json".
#[test]
fn the_server_reads_the_body_of_every_route_that_takes_one() {
    let unread: Vec<&str> = ROUTES
        .iter()
        .filter(|r| r.method == "POST" && !r.body.is_empty())
        .filter(|r| {
            let loopback = job::web::http::Peer { addr: "127.0.0.1".parse().unwrap(), server_port: 1 };
            let headers = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard")].map(|(a, b)| (a.to_string(), b.to_string())).to_vec();
            let req = Req { method: "POST".into(), target: r.example.into(), headers: headers.clone(), content_length: Some(2), body: vec![], peer: Some(loopback) };
            let hook = Req { headers: vec![("Host".into(), "127.0.0.1:1".into()), ("X-Job-Hook".into(), "1".into())], ..Req { method: "POST".into(), target: r.example.into(), headers, content_length: Some(2), body: vec![], peer: Some(loopback) } };
            !job::web::routes::wants_body(&req) && !job::web::routes::wants_body(&hook)
        })
        .map(|r| r.path)
        .collect();
    assert!(unread.is_empty(), "{unread:?}");
}

/// The GET examples that made-up state cannot answer with 200, each with the whole answer expected: a made-up id that nothing has, a
/// part no fresh install has, or a route that is not the page's. A new route whose example does not answer 200 is added here only when
/// its answer is not about a query parameter.
const NOT_200: [(&str, u16, &str); 16] = [
    ("/api/cores", 503, "no sample yet"),
    ("/api/status", 503, "no sample yet"),
    ("/api/voice-question/next", 204, ""),
    ("/api/app-preview/<slug>", 404, "no preview"),
    ("/app-file/<slug>", 404, "no such file"),
    ("/apps/<name>/", 404, "no app none"),
    ("/api/command-files/<id>", 404, "no command card 00000000 is waiting"),
    ("/api/command-output/<id>", 404, "no command card 00000000"),
    ("/api/cluster", 404, "no sample yet"),
    ("/api/cluster/live", 404, "no sample yet"),
    ("/api/plan-doc/<project>/overview", 404, "This project has no plan/overview.html."),
    ("/api/vpn/reconnect", 404, r#"{"error":"not set up: [vpn] reconnect_cmd is not set"}"#),
    ("/api/vpn/view", 404, r#"{"error":"not set up: [vpn] view_cmd is not set"}"#),
    ("/api/local-chat/<id>", 404, r#"{"ok":false,"why":"no local agent session has this id"}"#),
    ("/api/review/<name>", 404, r#"{"ok":false,"why":"no review folder is configured: set `review_dir` (JOB_REVIEW_DIR) to the folder the review files are written to"}"#),
    ("/api/connector/pending/<id>", 403, r#"{"state":"refused","why":"forbidden"}"#),
];

/// Made-up state on which the examples have something to show: a drive's saved scan under the letter the disk-tree example asks.
fn seed(dir: &std::path::Path) {
    let step = serde_json::json!({"id": "root", "parent": null, "state": "kept", "short": "Start", "title": "Start", "result": "ok"});
    std::fs::write(dir.join("demo/plan/tree.jsonl"), format!("{step}\n")).unwrap();
    let example = ROUTES.iter().find(|r| r.path == "/api/disk-tree").unwrap().example;
    if let Some((_, drive)) = example.split_once("?d=") {
        let letter = &drive[..1];
        let scan = serde_json::json!({"t": 1.0, "took": 1.0, "tree": {"n": drive, "s": 1, "c": []}});
        std::fs::write(dir.join(format!("state/windu-{letter}.json")), scan.to_string()).unwrap();
    }
}

#[test]
fn every_get_example_is_answered() {
    let (a, dir) = app("examples");
    seed(&dir);
    let mut wrong = vec![];
    for r in ROUTES.iter().filter(|r| r.method == "GET" && !UNPROBED.contains(&r.path)) {
        let (code, body) = ask(&a, "GET", r.example, "");
        match NOT_200.iter().find(|(p, ..)| *p == r.path) {
            Some((_, c, b)) if (code, body.as_str()) == (*c, *b) => {}
            None if code == 200 => {}
            _ => wrong.push(format!("{} -> {code} {:.120}", r.example, body)),
        }
    }
    assert!(wrong.is_empty(), "examples not answered:\n{}", wrong.join("\n"));
}

/// A query key the handler requires is in the route's `query`, its example carries it, and a request without it is refused by an
/// error that names it (never a bare "not found").
#[test]
fn every_required_query_key_is_listed_and_named_when_left_out() {
    let (a, dir) = app("required");
    seed(&dir);
    let mut wrong = vec![];
    for r in ROUTES.iter().filter(|r| r.method == "GET" && !UNPROBED.contains(&r.path)) {
        let Some((path, query)) = r.example.split_once('?') else {
            // an example that asks no query must be answered without one
            let (code, body) = ask(&a, "GET", r.example, "");
            if code == 400 || (code == 404 && !NOT_200.iter().any(|(p, ..)| *p == r.path)) {
                wrong.push(format!("{}: {code} {body:.120}", r.example));
            }
            continue;
        };
        let pairs: Vec<&str> = query.split('&').collect();
        for (i, pair) in pairs.iter().enumerate() {
            let key = pair.split('=').next().unwrap();
            let rest: Vec<&str> = pairs.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, p)| *p).collect();
            let (with, _) = ask(&a, "GET", r.example, "");
            let (code, body) = ask(&a, "GET", &format!("{path}?{}", rest.join("&")), "");
            if code == with {
                continue; // optional: the answer's kind does not depend on it
            }
            if !r.query.contains(&key) {
                wrong.push(format!("{} requires {key:?}, which its query does not name", r.path));
            }
            if !(400..500).contains(&code) || !body.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == key) {
                wrong.push(format!("{} without {key:?}: {code} {body:?} does not name it", r.path));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_disk_tree_of_no_drive_says_what_to_send_and_which_drives_there_are() {
    let (a, dir) = app("no_drive");
    assert_eq!(ask(&a, "GET", "/api/disk-tree", ""), (400, "send d, a drive: none has been measured yet".to_string()));
    seed(&dir);
    std::fs::write(dir.join("state/windu-Y.json"), r#"{"t": 1.0, "took": 1.0, "tree": {"n": "Y:", "s": 1, "c": []}}"#).unwrap();
    let example = ROUTES.iter().find(|r| r.path == "/api/disk-tree").unwrap().example;
    let drive = example.split_once("?d=").unwrap().1;
    for target in ["/api/disk-tree", "/api/disk-tree?d="] {
        assert_eq!(ask(&a, "GET", target, ""), (400, format!("send d, a drive: one of {drive}, Y:")), "{target}");
    }
}
