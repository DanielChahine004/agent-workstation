//! The status poll of a phone: an answer the client already holds is a 304 with no body, and the status is built once for all
//! clients. Expected values come from the spec of the feature (HTTP conditional requests); projects and jobs are made up.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::{Out, Req};
use job::web::idle::Decision;
use job::web::routes::handle;
use job::web::pace::Pace;
use job::web::sample::Sample;
use job::web::status::refresh_step;
use job::web::App;
use serde_json::{json, Value};
use std::sync::Arc;

fn sample(cpu: f64) -> Sample {
    let v = json!({"t": 1000.0, "jobs": [], "history": [{"t": 999.0, "cpu": cpu}], "machine": {"cpu_busy": cpu}, "headline": {"needs_you": 0, "working": 0}});
    Sample { v: v.as_object().unwrap().clone(), t: 1000.0, rates: Default::default(), decision: Decision { block: json!({}), start: None, end_rush: false } }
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

const SIDE_VERS: [&str; 5] = ["session_go_ver", "nodes_ver", "voice_acts_ver", "commands_ver", "storage_ver"];

fn side_vers(v: &Value) -> [Value; 5] {
    SIDE_VERS.map(|k| v.get(k).unwrap_or_else(|| panic!("no {k} in the status")).clone())
}

/// Which of the five differ, by name.
fn differ(a: &[Value; 5], b: &[Value; 5]) -> Vec<&'static str> {
    (0..5).filter(|i| a[*i] != b[*i]).map(|i| SIDE_VERS[i]).collect()
}

#[test]
fn each_side_routes_version_changes_with_its_inputs_and_not_otherwise() {
    let (d, app) = app("side_vers");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let put = |name: &str, v: Value| {
        let p = d.join("state").join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        // as the writers do: a new file moved into place
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, v.to_string()).unwrap();
        std::fs::rename(tmp, p).unwrap();
    };
    let build = || side_vers(&next_build(&app, sample(10.0)));
    let one = build();
    assert!(one.iter().all(Value::is_string), "{one:?}");
    assert_eq!(build(), one, "nothing changed");
    put("session_go.json", json!([{"id": "g1", "status": "ready", "title": "t", "created": now}]));
    let two = build();
    assert_eq!(differ(&one, &two), ["session_go_ver"]);
    put("storage.json", json!({"machines": {}, "disks": {}, "error": null}));
    let stored = build();
    assert_eq!(differ(&two, &stored), ["storage_ver"]);
    let two = stored;
    app.nodes.write().unwrap().push("alpha".into());
    let three = build();
    assert_eq!(differ(&two, &three), ["nodes_ver"]);
    put("cluster_nodes.json", json!({"t": 1, "nodes": {}}));
    let four = build();
    assert_eq!(differ(&three, &four), ["nodes_ver"]);
    put("connector/voice_runs.json", json!({"runs": [{"t": now, "title": "stop a job", "by": "voice"}]}));
    let five = build();
    assert_eq!(differ(&four, &five), ["voice_acts_ver"]);
    // an act that waits for its tap: the page polls
    put("connector/pending/0000000000000000.json", json!({"id": "0000000000000000", "state": "waiting", "created": now, "expires": now + 300.0}));
    let six = build();
    assert_eq!((differ(&five, &six), &six[2]), (vec!["voice_acts_ver"], &Value::Null));
    put("connector/pending/0000000000000000.json", json!({"id": "0000000000000000", "state": "refused", "created": now, "expires": now + 300.0}));
    assert_eq!(build()[2], five[2]);
    put("command_cards.json", json!([{"id": "c1", "status": "done", "done_t": now}]));
    let seven = build();
    assert_eq!(differ(&five, &seven), ["commands_ver"]);
    put("command_cards.json", json!([{"id": "c1", "status": "ready"}]));
    assert_eq!(build()[3], Value::Null);
    // a card ended over a day ago is gone from the answer: as with no card at all
    put("command_cards.json", json!([{"id": "c1", "status": "done", "done_t": now - 90000.0}]));
    assert_eq!(build()[3], one[3]);
    // a desk command that waits for its tap: the page polls
    let mut desk = sample(10.0);
    desk.v.insert("jobs".into(), json!([{"id": "0101-000000-abcd", "state": "held", "desk": {"does": "d", "risk": "r"}}]));
    assert_eq!(next_build(&app, desk)["commands_ver"], Value::Null);
}

/// A sample whose agents are these `(id, work)`, every record `since` seconds in its state.
fn with_agents(agents: &[(&str, &str)], since: u32) -> Sample {
    let mut s = sample(10.0);
    let list: Vec<Value> = agents.iter().map(|(id, work)| json!({"id": id, "name": id, "doing": work, "status": "busy", "status_t": 900.0, "status_since": since})).collect();
    s.v.insert("agents".into(), Value::Array(list));
    s
}

/// The next build: a new reading, after the build interval.
fn next_build(app: &Arc<App>, s: Sample) -> Value {
    app.set_latest(Ok(Arc::new(s)));
    std::thread::sleep(std::time::Duration::from_millis(1200));
    body(&get(app, "/api/status", None))
}

fn body(o: &Out) -> Value {
    assert_eq!(o.code, 200);
    serde_json::from_slice(&o.body).unwrap()
}

#[test]
fn one_shared_build_gives_each_client_the_changes_from_its_own_list() {
    let (_d, app) = app("two_bases");
    let ask = |v: &Value| format!("/api/status?adelta=1&ahave={}", v.as_str().unwrap());
    let one = next_build(&app, with_agents(&[("a", "x"), ("b", "x")], 1))["agents_ver"].clone();
    let two = next_build(&app, with_agents(&[("a", "y"), ("b", "x")], 2))["agents_ver"].clone();
    let three = next_build(&app, with_agents(&[("a", "y"), ("b", "z")], 3))["agents_ver"].clone();
    let builds = app.status.builds();
    for (base, ids) in [(&one, vec!["a", "b"]), (&two, vec!["b"])] {
        let first = get(&app, &ask(base), None);
        let v = body(&first);
        assert_eq!((&v["agents_delta"]["base"], &v["agents_ver"]), (base, &three));
        assert_eq!(v["agents_delta"]["changed"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap()).collect::<Vec<_>>(), ids);
        assert!(v.get("agents").is_none() && v["agents_delta"].get("order").is_none());
        // this client now holds the build's list: the tag it got names the build, so its next poll is a 304
        assert_eq!(get(&app, &ask(&three), Some(&etag(&first))).code, 304);
    }
    // and a client that does not ask for changes still gets the whole list from the same build
    assert_eq!(body(&get(&app, &format!("/api/status?ahave={}", one.as_str().unwrap()), None))["agents"].as_array().unwrap().len(), 2);
    assert_eq!(app.status.builds(), builds, "all of these cut one build");
    // only the seconds in state moved: a new build and tag, and no agents at all, whole or changed
    let still = next_build(&app, with_agents(&[("a", "y"), ("b", "z")], 4));
    assert_eq!(still["agents_ver"], three);
    let v = body(&get(&app, &ask(&three), None));
    assert!(v.get("agents").is_none() && v.get("agents_delta").is_none());
}

/// A sample with these running jobs, each `(id, seconds run)`.
fn with_jobs(jobs: &[(&str, u32)], cpu: u32) -> Sample {
    let mut s = sample(f64::from(cpu));
    let list: Vec<Value> = jobs.iter().map(|(id, elapsed)| json!({"id": id, "state": "running", "elapsed": elapsed, "why": "made-up run"})).collect();
    s.v.insert("jobs".into(), Value::Array(list));
    s
}

#[test]
fn one_shared_build_gives_each_client_the_job_changes_from_its_own_list() {
    let (_d, app) = app("two_job_bases");
    let ask = |v: &Value| format!("/api/status?jdelta=1&jhave={}", v.as_str().unwrap());
    let one = next_build(&app, with_jobs(&[("a", 1), ("b", 1)], 1))["jobs_ver"].clone();
    let two = next_build(&app, with_jobs(&[("a", 2), ("b", 1)], 2))["jobs_ver"].clone();
    let three = next_build(&app, with_jobs(&[("a", 2), ("b", 3)], 3))["jobs_ver"].clone();
    let builds = app.status.builds();
    for (base, changed) in [(&one, json!([{"id": "a", "elapsed": 2}, {"id": "b", "elapsed": 3}])), (&two, json!([{"id": "b", "elapsed": 3}]))] {
        let first = get(&app, &ask(base), None);
        let v = body(&first);
        assert_eq!((&v["jobs_delta"]["base"], &v["jobs_ver"]), (base, &three));
        assert_eq!((&v["jobs_delta"]["changed"], &v["jobs_delta"]["whole"]), (&changed, &json!([])));
        assert!(v.get("jobs").is_none() && v["jobs_delta"].get("order").is_none());
        assert_eq!(get(&app, &ask(&three), Some(&etag(&first))).code, 304);
    }
    // the same build still gives a client that does not ask the whole list
    let whole = body(&get(&app, &format!("/api/status?jhave={}", one.as_str().unwrap()), None));
    assert_eq!(whole["jobs"].as_array().unwrap().len(), 2);
    assert!(whole.get("jobs_delta").is_none());
    assert_eq!(app.status.builds(), builds, "all of these cut one build");
}

#[test]
fn a_slim_answer_is_never_a_304_and_leaves_the_304s_of_others_as_they_were() {
    let (_d, app) = app("slim_tags");
    let full = get(&app, "/api/status", None);
    let tag = etag(&full);
    // the same quiet build asked again and again: a normal client gets a 304 each time, a slim request never
    for _ in 0..5 {
        assert_eq!(get(&app, "/api/status", Some(&tag)).code, 304);
        for held in [Some(tag.as_str()), Some("*"), None] {
            let slim = get(&app, "/api/status?slim=1", held);
            assert_eq!(slim.code, 200, "{held:?}");
            assert!(!slim.body.is_empty() && slim.headers.iter().all(|(k, _)| k != "ETag"), "{held:?}: {:?}", slim.headers);
        }
    }
    assert_eq!(app.status.builds(), 1);
}

#[test]
fn a_cores_request_wakes_nothing_and_owes_nothing() {
    let (_d, app) = app("cores_nothing");
    assert_eq!(get(&app, "/api/cores", None).code, 200);
    assert!(!woken(&app, 0.3));
    let now = job::core::when::now();
    assert_eq!(app.pace(now), Pace::Unwatched);
    assert!(!app.watched(now));
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert!(!refreshed(&app));
    assert_eq!(app.status.builds(), 0);
}

#[test]
fn an_early_request_holds_for_10_s_and_the_sampler_then_returns_to_5_s() {
    let (_d, app) = app("early_pace");
    app.early_status_asked(1000.0);
    assert_eq!((app.pace(1009.9), app.pace(1009.9).secs()), (Pace::Asked, 1.0));
    assert_eq!((app.pace(1010.1), app.pace(1010.1).secs()), (Pace::Unwatched, 5.0));
    // another one starts the 10 s again
    app.early_status_asked(1008.0);
    assert_eq!(app.pace(1017.9), Pace::Asked);
    assert_eq!(app.pace(1018.1), Pace::Unwatched);
    // a clock set back does not hold the fast rhythm
    assert_eq!(app.pace(500.0), Pace::Unwatched);
}

#[test]
fn the_first_early_request_wakes_a_sleeping_sampler() {
    let (_d, app) = app("early_wake");
    app.early_status_asked(1000.0);
    assert!(woken(&app, 30.0));
    // while it holds, further requests leave the sampler to its own rhythm
    app.early_status_asked(1001.0);
    assert!(!woken(&app, 0.3));
}

/// A status request with these headers besides `Host`, as a program that is no viewer sends it.
fn ask_as(app: &Arc<App>, extra: &[&str]) -> Out {
    let mut headers = vec![("Host".to_string(), "127.0.0.1:1".to_string())];
    headers.extend(extra.iter().map(|h| (h.to_string(), "1".to_string())));
    handle(app, &Req { method: "GET".into(), target: "/api/status?slim=1".into(), headers, content_length: None, body: vec![], peer: None })
}

/// What the offline copy sends (web/sw.js).
const EARLY: &[&str] = &["X-Not-A-Viewer", "X-Early-Status"];

/// Whether the sampler, asleep for `secs`, was woken before that.
fn woken(app: &App, secs: f64) -> bool {
    let t = std::time::Instant::now();
    app.wait(secs);
    t.elapsed() < std::time::Duration::from_secs_f64(secs)
}

/// A turn of the refresher now: was a build made?
fn refreshed(app: &Arc<App>) -> bool {
    match refresh_step(app, job::core::when::now()) {
        Ok(built) => built,
        Err(o) => panic!("{}: {}", o.code, String::from_utf8_lossy(&o.body)),
    }
}

#[test]
fn an_early_status_request_wakes_the_sampler_and_owes_one_build_with_no_viewer() {
    let (_d, app) = app("early_owes");
    assert_eq!(ask_as(&app, EARLY).code, 200);
    assert!(woken(&app, 30.0));
    let now = job::core::when::now();
    assert_eq!(app.pace(now), Pace::Asked);
    assert!(!app.watched(now));
    assert!(app.idle_for(now) > 1e9, "{}", app.idle_for(now));
    // it was answered from the reading at hand, and there is nothing newer to build from yet
    assert_eq!(app.status.builds(), 1);
    assert!(!refreshed(&app));
    // the next reading: one build, although the kept one is younger than the build interval
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert!(refreshed(&app));
    assert_eq!(app.status.builds(), 2);
    // still nobody watching: later readings are not built
    app.set_latest(Ok(Arc::new(sample(77.0))));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(!refreshed(&app));
    assert_eq!(app.status.builds(), 2);
}

#[test]
fn the_shown_pages_poll_before_the_next_reading_leaves_the_build_owed() {
    let (_d, app) = app("early_then_poll");
    assert_eq!(ask_as(&app, EARLY).code, 200);
    assert_eq!(get(&app, "/api/status", None).code, 200);
    assert_eq!(app.status.builds(), 1);
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert!(refreshed(&app));
    let v: Value = serde_json::from_slice(&get(&app, "/api/status", None).body).unwrap();
    assert_eq!(v["machine"]["cpu_busy"], json!(55.0));
    assert_eq!(app.status.builds(), 2);
}

#[test]
fn a_request_that_built_from_the_next_reading_settles_the_owed_build() {
    let (_d, app) = app("early_settled");
    assert_eq!(ask_as(&app, EARLY).code, 200);
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert_eq!(ask_as(&app, &["X-Not-A-Viewer"]).code, 200);
    assert_eq!(app.status.builds(), 2);
    assert!(!refreshed(&app));
}

#[test]
fn a_status_request_that_is_no_viewers_and_unmarked_wakes_nothing_and_owes_nothing() {
    let (_d, app) = app("plain_tool");
    assert_eq!(ask_as(&app, &["X-Not-A-Viewer"]).code, 200);
    assert!(!woken(&app, 0.3));
    assert_eq!(app.pace(job::core::when::now()), Pace::Unwatched);
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert!(!refreshed(&app));
    assert_eq!(app.status.builds(), 1);
}

#[test]
fn an_owed_build_is_dropped_when_no_reading_comes_within_10_s() {
    let (_d, app) = app("early_expiry");
    let turn = |now: f64| matches!(refresh_step(&app, now), Ok(true));
    app.early_status_asked(1000.0);
    assert!(!turn(1005.0));
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert!(!turn(1010.1));
    // dropped, not put off: an earlier time does not bring it back
    assert!(!turn(1009.0));
    assert_eq!(app.status.builds(), 0);
    // within the 10 s it is made
    app.early_status_asked(2000.0);
    app.set_latest(Ok(Arc::new(sample(66.0))));
    assert!(turn(2009.9));
    assert_eq!(app.status.builds(), 1);
}

#[test]
fn an_early_request_while_watched_owes_no_build() {
    let (_d, app) = app("early_watched");
    assert_eq!(get(&app, "/api/status", None).code, 200);
    assert_eq!(ask_as(&app, EARLY).code, 200);
    // the kept build is younger than the build interval: the next reading waits for the watched rhythm, as without the request
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert!(!refreshed(&app));
    assert_eq!(app.status.builds(), 1);
}

#[test]
fn the_early_mark_without_not_a_viewer_is_an_ordinary_viewers_request() {
    let (_d, app) = app("mark_alone");
    assert_eq!(ask_as(&app, &["X-Early-Status"]).code, 200);
    let now = job::core::when::now();
    assert!(app.watched(now));
    assert_eq!(app.pace(now), Pace::Watched);
    app.set_latest(Ok(Arc::new(sample(55.0))));
    assert!(!refreshed(&app));
    assert_eq!(app.status.builds(), 1);
}

#[test]
fn a_hundred_cores_and_early_requests_count_no_use_and_no_viewer_and_leave_one_build() {
    let (_d, app) = app("hundred");
    let now = job::core::when::now;
    for i in 0..200 {
        let (target, marks): (&str, &[&str]) = if i % 2 == 0 { ("/api/cores", &["X-Not-A-Viewer"]) } else { ("/api/status?slim=1", EARLY) };
        let mut headers = vec![("Host".to_string(), "127.0.0.1:1".to_string())];
        headers.extend(marks.iter().map(|h| (h.to_string(), "1".to_string())));
        let req = Req { method: "GET".into(), target: target.into(), headers, content_length: None, body: vec![], peer: None };
        // the counter sees each request as the server's socket loop hands it over
        app.uses.request(&req, now());
        assert_eq!(handle(&app, &req).code, 200, "{target}");
    }
    assert_eq!(app.uses.flush_due(now()), Ok(false), "a use was counted");
    assert!(!app.watched(now()));
    assert!(app.idle_for(now()) > 1e9, "{}", app.idle_for(now()));
    app.set_latest(Ok(Arc::new(sample(55.0))));
    let before = app.status.builds();
    assert!(refreshed(&app));
    // the refresher's ticks after that, over further readings, build nothing
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(1100));
        app.set_latest(Ok(Arc::new(sample(66.0))));
        assert!(!refreshed(&app));
    }
    assert_eq!(app.status.builds(), before + 1);
}
