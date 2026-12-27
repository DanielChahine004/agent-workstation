//! The cluster page routes (`src/web/cluster.rs`, job.py `cluster_response` and `note_doc_view`). Expected values are Python's: the
//! status, MIME types and headers of `cluster_response` (job.py 7933-7946, ~/opt/jobs commit 8a4e653), the 404 text "no sample yet",
//! and the mark file name `state/doc_views/jobs__cluster_status.html` that `tools/cluster_status.py` watches.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::{Out, Req};
use job::web::routes::handle;
use job::web::App;
use std::sync::Arc;

fn fx(name: &str) -> (Arc<App>, common::Tmp) {
    fx_with(name, "")
}

fn fx_with(name: &str, extra: &str) -> (Arc<App>, common::Tmp) {
    let dir = common::tmp(format!("cluster/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("Code/alpha/plan")).unwrap();
    std::fs::write(dir.join("Code/alpha/correspondence.md"), "# Alpha\n").unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/Code\"]\nopt_root = \"{0}/opt\"\n{1}", dir.display(), extra);
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    app.docs.load().unwrap();
    (app, dir)
}

fn get(app: &Arc<App>, path: &str) -> Out {
    let req = Req { method: "GET".into(), target: path.into(), headers: vec![("Host".into(), "127.0.0.1:8765".into())], body: vec![], content_length: None, peer: None };
    handle(app, &req)
}

fn header<'a>(o: &'a Out, k: &str) -> Option<&'a str> {
    o.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
}

const CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; form-action 'none'; base-uri 'none'";

#[test]
fn the_page_and_the_live_numbers_are_served_as_python_serves_them_and_each_marks_a_view() {
    let (app, dir) = fx("serve");
    let mark = dir.join("state/doc_views/jobs__cluster_status.html");
    // no sample yet: 404 text/plain, and no mark (the sampler has nothing to keep sampling for)
    for p in ["/api/cluster", "/api/cluster/live"] {
        let o = get(&app, p);
        assert_eq!((o.code, o.body.clone(), o.ctype.clone()), (404, b"no sample yet".to_vec(), Some("text/plain".into())), "{p}");
    }
    assert!(!mark.exists());
    std::fs::create_dir_all(dir.join("opt/jobs/plan")).unwrap();
    std::fs::write(dir.join("opt/jobs/plan/cluster_status.html"), "<html>cluster</html>").unwrap();
    let o = get(&app, "/api/cluster");
    assert_eq!((o.code, o.ctype.clone().unwrap(), o.gz), (200, "text/html; charset=utf-8".into(), true));
    assert!(o.body.ends_with(b"<html>cluster</html>"), "the sampler's page, after the line that names its numbers' key");
    assert_eq!(header(&o, "Cache-Control"), Some("no-store"));
    assert_eq!(header(&o, "X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(header(&o, "Content-Security-Policy"), Some(CSP));
    assert_eq!(header(&o, "Referrer-Policy"), Some("no-referrer"));
    assert!(mark.exists(), "serving the page marks a view");
    assert_eq!(get(&app, "/api/cluster/live").code, 404, "the live file is a different file");
    std::fs::remove_file(&mark).unwrap();
    std::fs::write(dir.join("state/cluster_live.json"), r#"{"t": 5, "html": "x"}"#).unwrap();
    let o = get(&app, "/api/cluster/live");
    assert_eq!((o.code, o.body.clone(), o.ctype.clone().unwrap()), (200, br#"{"t": 5, "html": "x"}"#.to_vec(), "application/json".into()));
    assert_eq!(header(&o, "Cache-Control"), Some("no-store"));
    assert_eq!(header(&o, "Content-Security-Policy"), None, "only the page carries the policy");
    assert!(mark.exists(), "serving the live numbers marks a view too");
}

#[test]
fn a_served_plan_picture_marks_its_view_and_a_bad_name_marks_nothing() {
    let (app, dir) = fx("picture");
    std::fs::write(dir.join("Code/alpha/plan/p.png"), b"\x89PNG\r\n\x1a\nmade up").unwrap();
    assert_eq!(get(&app, "/api/plan-doc/alpha/plan/p.png").code, 200);
    assert!(dir.join("state/doc_views/alpha__p.png").exists());
    assert_eq!(get(&app, "/api/plan-doc/alpha/plan/missing.png").code, 404);
    assert!(!dir.join("state/doc_views/alpha__missing.png").exists(), "nothing is marked for what was not served");
    job::web::cluster::note_doc_view(&dir.join("state"), "a/b", "c.png");
    job::web::cluster::note_doc_view(&dir.join("state"), "alpha", ".hidden");
    assert_eq!(std::fs::read_dir(dir.join("state/doc_views")).unwrap().count(), 1, "a name with a slash or a leading dot is ignored");
}

/// job.py tests/test_clustermap.py `NodesFile.test_route_serves_the_file_and_marks_a_view` (72a736d), same input and expected answers:
/// no file: 404 and a view mark all the same (so the sampler starts); then `{"t": 1}` served as application/json. The headers are those
/// of `cluster_response` for a non-page answer: no policy header.
#[test]
fn the_nodes_route_serves_the_file_and_marks_a_view_even_before_the_first_sample() {
    let (app, dir) = fx_with("nodes", "cluster_nodes = [\"n1\"]\n");
    let mark = dir.join("state/doc_views/jobs__cluster_status.html");
    let o = get(&app, "/api/cluster/nodes");
    assert_eq!((o.code, o.body.clone(), o.ctype.clone()), (404, b"no sample yet".to_vec(), Some("text/plain".into())));
    assert!(mark.exists(), "marked even with no file yet");
    std::fs::write(dir.join("state/cluster_nodes.json"), r#"{"t": 1}"#).unwrap();
    let o = get(&app, "/api/cluster/nodes");
    // the answer carries the config's cluster keys; with none configured: no nodes and the default label
    let want = serde_json::json!({"t": 1, "cluster_nodes": ["n1"], "cluster_label": "CLUSTER"});
    assert_eq!((o.code, serde_json::from_slice::<serde_json::Value>(&o.body).unwrap(), o.ctype.clone().unwrap()), (200, want, "application/json".into()));
    assert_eq!(header(&o, "Cache-Control"), Some("no-store"));
    assert_eq!(header(&o, "X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(header(&o, "Content-Security-Policy"), None);
    // the live file is not the nodes file, and the nodes route does not serve it
    std::fs::write(dir.join("state/cluster_live.json"), r#"{"t": 5}"#).unwrap();
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&get(&app, "/api/cluster/nodes").body).unwrap()["t"], 1);
}

#[test]
fn the_nodes_route_adds_the_configured_nodes_and_label_and_refuses_a_sample_that_is_not_an_object() {
    let (app, dir) = fx_with("nodes_cfg", "cluster_nodes = [\"n1\", \"n2\"]\ncluster_label = \"LAB\"\n");
    std::fs::write(dir.join("state/cluster_nodes.json"), r#"{"t": 1, "nodes": {}}"#).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&get(&app, "/api/cluster/nodes").body).unwrap();
    assert_eq!((v["cluster_nodes"].clone(), v["cluster_label"].clone(), v["nodes"].clone()), (serde_json::json!(["n1", "n2"]), serde_json::json!("LAB"), serde_json::json!({})));
    std::fs::write(dir.join("state/cluster_nodes.json"), "[1]").unwrap();
    assert_eq!(get(&app, "/api/cluster/nodes").code, 500);
}

/// A machine with no cluster in its configuration (every fresh install, 20 Dec 2026): an empty list, and no view mark (no sampler).
#[test]
fn with_no_cluster_configured_the_nodes_route_answers_an_empty_list_and_wakes_no_sampler() {
    let (app, dir) = fx("nodes-none");
    let o = get(&app, "/api/cluster/nodes");
    assert_eq!(o.code, 200);
    let v: serde_json::Value = serde_json::from_slice(&o.body).unwrap();
    assert_eq!(v["cluster_nodes"], serde_json::json!([]));
    assert!(!dir.join("state/doc_views/jobs__cluster_status.html").exists(), "no sampler is woken");
}

/// The page is written by a program of this user and runs script: it gets an origin of its own (no `allow-same-origin`), so it can
/// call nothing of the dashboard's, and reads its live numbers as that origin by a key only the page is given.
#[test]
fn the_cluster_page_is_sandboxed_and_still_reads_its_numbers() {
    let (app, dir) = fx("sandbox");
    std::fs::create_dir_all(dir.join("opt/jobs/plan")).unwrap();
    std::fs::write(dir.join("opt/jobs/plan/cluster_status.html"), "<!DOCTYPE html>\n<script>1</script>").unwrap();
    std::fs::write(dir.join("state/cluster_live.json"), r#"{"t": 5, "html": "x"}"#).unwrap();
    let o = get(&app, "/api/cluster");
    let csp = header(&o, "Content-Security-Policy").unwrap();
    assert!(csp.starts_with("sandbox allow-scripts;") && !csp.contains("allow-same-origin"), "{csp}");
    let html = String::from_utf8(o.body.clone()).unwrap();
    assert!(html.starts_with("<!DOCTYPE html><script>"), "the doctype stays first: {html}");
    let key = html.split_once("?k=").expect("the page is given the key").1.split('\'').next().unwrap().to_string();
    assert_eq!(key.len(), 64);
    assert_eq!(header(&get(&app, &format!("/api/cluster/live?k={key}")), "Access-Control-Allow-Origin"), Some("null"));
    for path in ["/api/cluster/live".to_string(), "/api/cluster/live?k=".to_string(), format!("/api/cluster/live?k={key}0")] {
        assert_eq!(header(&get(&app, &path), "Access-Control-Allow-Origin"), None, "{path}");
    }
    assert_eq!(header(&get(&app, &format!("/api/cluster/nodes?k={key}")), "Access-Control-Allow-Origin"), None);
}
