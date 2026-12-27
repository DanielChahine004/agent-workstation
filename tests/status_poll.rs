//! The status poll of a phone: an answer the client already holds is a 304 with no body, and the status is built once for all
//! clients. Expected values come from the spec of the feature (HTTP conditional requests); projects and jobs are made up.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::{Out, Req};
use job::web::idle::Decision;
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Value};
use std::sync::Arc;

fn sample(cpu: f64) -> Sample {
    let v = json!({"t": 1000.0, "jobs": [], "history": [{"t": 999.0, "cpu": cpu}], "machine": {"cpu_busy": cpu}, "headline": {"needs_you": 0, "working": 0}});
    Sample { v: v.as_object().unwrap().clone(), t: 1000.0, decision: Decision { block: json!({}), start: None, end_rush: false } }
}

fn app(name: &str) -> (common::Tmp, Arc<App>) {
    let dir = common::tmp(format!("status_poll/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("code")).unwrap();
    let cfg = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}/code\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&cfg), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    app.docs.load().unwrap();
    app.set_latest(Ok(Arc::new(sample(10.0))));
    (dir, app)
}

fn get(app: &Arc<App>, target: &str, tag: Option<&str>) -> Out {
    let mut headers = vec![("Host".to_string(), "127.0.0.1:1".to_string())];
    if let Some(t) = tag {
        headers.push(("If-None-Match".to_string(), t.to_string()));
    }
    handle(app, &Req { method: "GET".into(), target: target.into(), headers, content_length: None, body: vec![], peer: None })
}

fn etag(o: &Out) -> String {
    o.headers.iter().find(|(k, _)| k == "ETag").unwrap_or_else(|| panic!("no ETag on a {} answer", o.code)).1.clone()
}

#[test]
fn an_unchanged_status_is_a_304_with_no_body_and_a_changed_one_is_sent() {
    let (_d, app) = app("unchanged");
    let first = get(&app, "/api/status", None);
    assert_eq!(first.code, 200);
    let tag = etag(&first);
    let again = get(&app, "/api/status?since=999", Some(&tag));
    assert_eq!((again.code, again.body.len()), (304, 0));
    assert_eq!(etag(&again), tag);
    // a new reading and more than the build interval: the client's copy is old, the whole answer comes with a new tag
    app.set_latest(Ok(Arc::new(sample(55.0))));
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let new = get(&app, "/api/status", Some(&tag));
    assert_eq!(new.code, 200);
    assert_ne!(etag(&new), tag);
    let v: Value = serde_json::from_slice(&new.body).unwrap();
    assert_eq!(v["machine"]["cpu_busy"], json!(55.0));
}

#[test]
fn clients_that_arrive_together_share_one_build_and_a_page_post_starts_a_new_one() {
    let (_d, app) = app("shared");
    let tags: Vec<String> = std::thread::scope(|s| {
        let all: Vec<_> = (0..8).map(|_| s.spawn(|| etag(&get(&app, "/api/status", None)))).collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(app.status.builds(), 1);
    assert!(tags.iter().all(|t| *t == tags[0]), "{tags:?}");
    // what the page holds is left out of its answer, not of the build
    let full: Value = serde_json::from_slice(&get(&app, "/api/status", None).body).unwrap();
    let held = format!("/api/status?since=999&have={}&shave={}&pdv={}", full["static"].as_str().unwrap(), full["slow_ver"].as_str().unwrap(), full["plan_docs_ver"].as_str().unwrap());
    let cut: Value = serde_json::from_slice(&get(&app, &held, None).body).unwrap();
    assert_eq!((cut["static_same"].clone(), cut["history"].clone()), (json!(true), json!([])));
    assert!(cut.get("waiting").is_none() && cut.get("plan_docs").is_none() && full.get("waiting").is_some() && full.get("plan_docs").is_some());
    assert_eq!(app.status.builds(), 1);
    // a POST of the page (here an unknown route) may have changed something: the next poll is not served the old build
    let headers = vec![("Host".to_string(), "127.0.0.1:1".to_string()), ("X-Requested-By".to_string(), "jobs-dashboard".to_string())];
    handle(&app, &Req { method: "POST".into(), target: "/api/no-such".into(), headers, content_length: Some(0), body: vec![], peer: None });
    get(&app, "/api/status", None);
    assert_eq!(app.status.builds(), 2);
}
