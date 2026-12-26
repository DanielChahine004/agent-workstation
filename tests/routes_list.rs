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
