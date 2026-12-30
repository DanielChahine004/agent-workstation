//! The field probe (`web::probe`): only numbers and fixed labels reach the file, its two limits hold and the report's rates are
//! the ones a hand calculation gives.

mod common;

use jiff::tz::TimeZone;
use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::probe::{read, report, Line, Probe, Refusal, FILE, FILE_MAX};
use job::web::routes::handle;
use job::web::usecount::PAGE_NAMES;
use job::web::App;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// 2026-12-29 12:00:00 UTC.
const NOON: f64 = 1_798_545_600.0;
const DAY: f64 = 86_400.0;
const BUILD: &str = "0123456789abcdef0123456789abcdef01234567";

fn summary() -> Value {
    json!({"v": 1, "build": BUILD, "visible_s": 60.0,
        "ctx": {"w": 390, "h": 800, "dpr": 2.63, "app": true, "cores": 8, "mem": 4, "net": "4g", "rtt": 50},
        "tabs": {"map": {"rest_s": 50.0, "active_s": 10.0, "long": [[2, 150], [1, 80]], "loaf": [[1, 100, 40, 20], [0, 0, 0, 0]],
            "frames": [90, 20, 6, 4, 0, 0], "anims": 12}},
        "polls": {"/api/status": [30, 6000, 12, 40, 1], "other": [2, 100, 5, 5, 0]}})
}

fn lines(dir: &Path) -> Vec<Line> {
    read(&dir.join(FILE)).unwrap().expect("a file").0
}

fn record(p: &Probe, v: &Value, now: f64) -> Result<(), Refusal> {
    p.record(v.to_string().as_bytes(), now)
}

#[test]
fn a_valid_summary_is_stored_with_the_receive_time() {
    let dir = common::tmp("perf_probe/ok");
    let p = Probe::new(&dir);
    record(&p, &summary(), NOON).unwrap();
    let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
    let v: Value = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(v["t"], json!(1_798_545_600u64));
    assert_eq!(v["s"]["tabs"]["map"]["long"], json!([[2, 150], [1, 80]]));
    assert_eq!(v["s"]["build"], json!(BUILD));
    assert_eq!(lines(&dir).len(), 1);
}

#[test]
fn anything_but_numbers_and_the_fixed_labels_is_refused_and_nothing_is_written() {
    let dir = common::tmp("perf_probe/refused");
    let p = Probe::new(&dir);
    let cases: [(&str, &str, Value); 15] = [
        ("an unknown field", "/note", json!("secretz")),
        ("an unknown context field", "/ctx/ua", json!("secretz")),
        ("an unknown tab field", "/tabs/map/title", json!("secretz")),
        ("an unknown tab", "/tabs/secretz", json!({"rest_s": 1.0, "active_s": 0.0})),
        ("an unknown route", "/polls/~1api~1shot~1secretz", json!([1, 1, 1, 1, 0])),
        ("free text for the build", "/build", json!("secretz")),
        ("free text for the net", "/ctx/net", json!("secretz")),
        ("text for a number", "/visible_s", json!("60")),
        ("a negative number", "/visible_s", json!(-1.0)),
        ("a negative count", "/tabs/map/long", json!([[-1, 0], [0, 0]])),
        ("an absurd time", "/visible_s", json!(1e9)),
        ("an absurd count", "/tabs/map/frames", json!([4_000_000_000u64, 0, 0, 0, 0, 0])),
        ("too few buckets", "/tabs/map/frames", json!([1, 2, 3])),
        ("another version", "/v", json!(2)),
        ("an oversize body", "/build", json!("a".repeat(5000))),
    ];
    for (what, at, value) in cases {
        let mut v = summary();
        let (parent, key) = at.rsplit_once('/').unwrap();
        v.pointer_mut(parent).unwrap().as_object_mut().unwrap().insert(key.replace("~1", "/"), value);
        assert!(matches!(record(&p, &v, NOON), Err(Refusal::Bad(_))), "{what}");
        assert!(!dir.join(FILE).exists(), "{what}");
    }
    assert!(matches!(p.record(b"not json", NOON), Err(Refusal::Bad(_))));
    assert!(!dir.join(FILE).exists());
}

#[test]
fn lines_older_than_fourteen_days_go() {
    let dir = common::tmp("perf_probe/age");
    let p = Probe::new(&dir);
    record(&p, &summary(), NOON).unwrap();
    record(&p, &summary(), NOON + 2.0 * DAY).unwrap();
    // 15 days after the first, 13 after the second
    record(&p, &summary(), NOON + 15.0 * DAY).unwrap();
    let t: Vec<u64> = lines(&dir).iter().map(|l| l.t).collect();
    assert_eq!(t, [(NOON + 2.0 * DAY) as u64, (NOON + 15.0 * DAY) as u64]);
}

#[test]
fn the_file_is_cut_to_under_five_megabytes_oldest_first() {
    let dir = common::tmp("perf_probe/size");
    let p = Probe::new(&dir);
    record(&p, &summary(), NOON).unwrap();
    let one = std::fs::read_to_string(dir.join(FILE)).unwrap();
    // old lines up to just under the cap, numbered by their time
    let n = FILE_MAX as usize / one.len();
    let many: String = (0..n).map(|i| one.replacen("1798545600", &format!("{}", 1_798_545_600 + i), 1)).collect();
    std::fs::write(dir.join(FILE), &many).unwrap();
    record(&p, &summary(), NOON + 20_000.0).unwrap();
    record(&p, &summary(), NOON + 20_001.0).unwrap();
    let after = std::fs::metadata(dir.join(FILE)).unwrap().len();
    assert!(after <= FILE_MAX && after > FILE_MAX / 2, "{after}");
    let kept = lines(&dir);
    assert!(kept[0].t > NOON as u64, "the oldest line is gone");
    assert_eq!(kept.last().unwrap().t, (NOON + 20_001.0) as u64);
}

#[test]
fn an_unreadable_line_is_counted_not_fatal() {
    let dir = common::tmp("perf_probe/torn");
    let p = Probe::new(&dir);
    record(&p, &summary(), NOON).unwrap();
    let mut text = std::fs::read_to_string(dir.join(FILE)).unwrap();
    text.push_str("{\"t\": 1, \"s\":\n");
    std::fs::write(dir.join(FILE), text).unwrap();
    let (good, bad) = read(&dir.join(FILE)).unwrap().unwrap();
    assert_eq!((good.len(), bad), (1, 1));
}

#[test]
fn the_report_gives_the_rates_of_a_made_up_file() {
    let dir = common::tmp("perf_probe/report");
    let p = Probe::new(&dir);
    record(&p, &summary(), NOON).unwrap();
    let mut second = summary();
    second["tabs"]["map"] = json!({"rest_s": 30.0, "active_s": 0.0, "long": [[1, 90], [0, 0]], "loaf": [[1, 60, 10, 0], [0, 0, 0, 0]],
        "frames": [0, 0, 60, 0, 0, 0], "anims": 4});
    second["visible_s"] = json!(60.0);
    second["polls"] = json!({"/api/status": [10, 2000, 20, 60, 0]});
    second["lost"] = json!(2);
    record(&p, &second, NOON + 60.0).unwrap();
    let g = report(&lines(&dir), None, &TimeZone::UTC);
    assert_eq!(g.len(), 1);
    let g = &g[0];
    assert_eq!((g.day.as_str(), g.build.as_str(), g.summaries, g.lost), ("2026-12-29", BUILD, 2, 2));
    assert!((g.visible_min - 2.0).abs() < 1e-9);
    let m = &g.tabs["map"];
    assert!((m.rest_s - 80.0).abs() < 1e-9);
    assert!((m.long_ms_per_s.unwrap() - 240.0 / 80.0).abs() < 1e-9); // (150 + 90) ms over 80 s at rest
    assert!((m.loaf_ms_per_s.unwrap() - 160.0 / 80.0).abs() < 1e-9);
    assert!((m.blocking_ms_per_s.unwrap() - 50.0 / 80.0).abs() < 1e-9);
    assert_eq!(m.bursts, 2);
    assert!((m.fps.unwrap() - 90.0).abs() < 1e-9); // (120 + 60) gaps in 2 bursts of 1 s
    assert!((m.frame_shares.unwrap()[0] - 90.0 / 180.0).abs() < 1e-9);
    assert!((m.animations.unwrap() - 8.0).abs() < 1e-9);
    let s = &g.polls["/api/status"];
    assert!((s.per_min - 20.0).abs() < 1e-9 && (s.bytes_per_min - 4000.0).abs() < 1e-9);
    assert!((s.p50_ms - 16.0).abs() < 1e-9 && (s.p95_ms - 50.0).abs() < 1e-9 && s.bad == 1);
    assert!(report(&lines(&dir), Some("2026-12-30".parse().unwrap()), &TimeZone::UTC).is_empty());
}

#[test]
fn the_tab_list_is_the_use_counters() {
    let tabs: Vec<&str> = PAGE_NAMES.iter().filter_map(|n| n.strip_prefix("tab:")).collect();
    assert_eq!(tabs, job::web::probe::TABS);
}

fn app(name: &str) -> (Arc<App>, common::Tmp) {
    let dir = common::tmp(format!("perf_probe/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    (app, dir)
}

fn post(body: &str, extra: &[(&str, &str)]) -> Req {
    let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
    headers.extend(extra.iter().map(|(a, b)| (a.to_string(), b.to_string())));
    Req { method: "POST".into(), target: "/api/probe".into(), headers, content_length: Some(body.len()), body: body.as_bytes().to_vec(), peer: None }
}

#[test]
fn the_route_keeps_a_summary_refuses_the_rest_and_ignores_a_tool() {
    let (a, dir) = app("route");
    let state = dir.join("state");
    let body = summary().to_string();
    assert_eq!(handle(&a, &post(&body, &[("X-Not-A-Viewer", "1")])).code, 200);
    for bad in ["{}".to_string(), "x".repeat(5000)] {
        assert_eq!(handle(&a, &post(&bad, &[])).code, 400);
    }
    assert!(!state.join(FILE).exists());
    assert_eq!(handle(&a, &post(&body, &[])).code, 200);
    assert_eq!(lines(&state).len(), 1);
}

#[test]
fn every_number_refuses_huge_and_negative_values() {
    let dir = common::tmp("perf_probe/numbers");
    let p = Probe::new(&dir);
    let mut base = summary();
    base["lost"] = json!(1);
    fn leaves(v: &Value, at: String, out: &mut Vec<String>) {
        match v {
            Value::Number(_) => out.push(at),
            Value::Object(m) => m.iter().for_each(|(k, v)| leaves(v, format!("{at}/{}", k.replace('~', "~0").replace('/', "~1")), out)),
            Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| leaves(v, format!("{at}/{i}"), out)),
            _ => {}
        }
    }
    let mut at = Vec::new();
    leaves(&base, String::new(), &mut at);
    assert!(at.len() > 30, "{}", at.len());
    for path in &at {
        for bad in [json!(1e308), json!(9_223_372_036_854_775_808u64), json!(-1)] {
            let mut v = base.clone();
            *v.pointer_mut(path).unwrap() = bad.clone();
            assert!(matches!(record(&p, &v, NOON), Err(Refusal::Bad(_))), "{path} = {bad}");
        }
        // not JSON numbers at all
        for text in ["NaN", "Infinity", "-Infinity", "1e999"] {
            let mut v = base.clone();
            *v.pointer_mut(path).unwrap() = json!("@@");
            let body = v.to_string().replace("\"@@\"", text);
            assert!(matches!(p.record(body.as_bytes(), NOON), Err(Refusal::Bad(_))), "{path} = {text}");
        }
    }
    assert!(!dir.join(FILE).exists());
}

#[test]
fn lengths_builds_and_nesting_are_bounded() {
    let dir = common::tmp("perf_probe/lengths");
    let p = Probe::new(&dir);
    let cases: [(&str, &str, Value); 9] = [
        ("seven buckets", "/tabs/map/frames", json!([1, 1, 1, 1, 1, 1, 1])),
        ("three rows of long tasks", "/tabs/map/long", json!([[0, 0], [0, 0], [0, 0]])),
        ("a long row of three", "/tabs/map/long", json!([[0, 0, 0], [0, 0]])),
        ("a long frame row of five", "/tabs/map/loaf", json!([[0, 0, 0, 0, 0], [0, 0, 0, 0]])),
        ("a poll of six", "/polls/other", json!([1, 1, 1, 1, 0, 0])),
        ("a build of 39", "/build", json!(&BUILD[..39])),
        ("a build of 41", "/build", json!(format!("{BUILD}0"))),
        ("a build that is not hex", "/build", json!(format!("{}g", &BUILD[..39]))),
        ("an upper case build", "/build", json!(BUILD.to_uppercase())),
    ];
    for (what, at, value) in cases {
        let mut v = summary();
        *v.pointer_mut(at).unwrap() = value;
        assert!(matches!(record(&p, &v, NOON), Err(Refusal::Bad(_))), "{what}");
    }
    for deep in ["[".repeat(4000), format!("{{\"v\":1,\"tabs\":{}", "{\"map\":".repeat(500)), format!("{{\"x\":{}", "[".repeat(4000))] {
        assert!(matches!(p.record(deep.as_bytes(), NOON), Err(Refusal::Bad(_))));
    }
    assert!(!dir.join(FILE).exists());
}

#[test]
fn a_key_given_twice_is_refused() {
    let dir = common::tmp("perf_probe/twice");
    let p = Probe::new(&dir);
    let body = summary().to_string();
    for (what, from, to) in [
        ("a field", "\"v\":1", "\"v\":1,\"v\":1"),
        ("a tab", "\"tabs\":{", "\"tabs\":{\"map\":{\"rest_s\":1,\"active_s\":0},"),
        ("a route", "\"polls\":{", "\"polls\":{\"other\":[1,1,1,1,0],"),
    ] {
        assert!(body.contains(from), "{what}");
        let twice = body.replacen(from, to, 1);
        assert!(matches!(p.record(twice.as_bytes(), NOON), Err(Refusal::Bad(_))), "{what}");
    }
    assert!(!dir.join(FILE).exists());
}

#[test]
fn a_body_of_4096_bytes_is_taken_and_4097_is_not() {
    let (a, dir) = app("edge");
    let body = summary().to_string();
    let padded = |n: usize| format!("{body}{}", " ".repeat(n - body.len()));
    assert_eq!(handle(&a, &post(&padded(4097), &[])).code, 400);
    assert!(!dir.join("state").join(FILE).exists());
    assert_eq!(handle(&a, &post(&padded(4096), &[])).code, 200);
    assert_eq!(lines(&dir.join("state")).len(), 1);
}

#[test]
fn a_refusal_repeats_nothing_the_client_sent() {
    let (a, _dir) = app("echo");
    let body = summary().to_string();
    for bad in [
        body.replacen("\"v\":1", "\"secretz\":1,\"v\":1", 1),
        body.replacen("\"w\":390", "\"w\":\"secretz\"", 1),
        body.replacen("\"w\":390", "\"w\":390,\"secretz\":2", 1),
        body.replacen("\"map\":", "\"secretz\":", 1),
        body.replacen("\"other\":", "\"secretz\":", 1),
        body.replacen("\"4g\"", "\"secretz\"", 1),
        body.replacen(BUILD, "secretz", 1),
        body.replacen("\"v\":1", "\"v\":918273645", 1),
    ] {
        for extra in [&[][..], &[("X-Not-A-Viewer", "1")][..]] {
            let o = handle(&a, &post(&bad, extra));
            let text = String::from_utf8_lossy(&o.body);
            assert_eq!(o.code, 400, "{bad}");
            assert!(!text.contains("secretz") && !text.contains("918273645"), "{text}");
        }
    }
}

#[test]
fn who_may_post_is_who_may_post_a_use_count() {
    let (a, dir) = app("who");
    for (path, body) in [("/api/probe", summary().to_string()), ("/api/use", json!({"name": "tab:map"}).to_string())] {
        let req = |headers: &[(&str, &str)]| Req {
            method: "POST".into(),
            target: path.into(),
            headers: headers.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            content_length: Some(body.len()),
            body: body.as_bytes().to_vec(),
            peer: None,
        };
        let host = ("Host", "127.0.0.1:1");
        let by = ("X-Requested-By", "jobs-dashboard");
        assert_eq!(handle(&a, &req(&[host])).code, 403, "{path}: no page header");
        assert_eq!(handle(&a, &req(&[("Host", "evil.example"), by])).code, 403, "{path}: a foreign host");
        assert_eq!(handle(&a, &req(&[host, by, ("Origin", "http://evil.example")])).code, 403, "{path}: a foreign origin");
        assert_eq!(handle(&a, &req(&[host, by, ("X-Not-A-Viewer", "1")])).code, 200, "{path}: a tool that only reads");
    }
    assert!(!dir.join("state").join(FILE).exists());
}

#[test]
fn a_torn_last_line_does_not_take_the_next_summary_with_it() {
    let dir = common::tmp("perf_probe/torn_append");
    let p = Probe::new(&dir);
    record(&p, &summary(), NOON).unwrap();
    record(&p, &summary(), NOON + 1.0).unwrap(); // the ages are looked at here
    let mut text = std::fs::read_to_string(dir.join(FILE)).unwrap();
    text.push_str("{\"t\": 1, \"s\":"); // no newline: a write cut by a crash
    std::fs::write(dir.join(FILE), text).unwrap();
    let (good, bad) = read(&dir.join(FILE)).unwrap().unwrap();
    assert_eq!((good.len(), bad), (2, 1));
    // within a day of that look, so nothing rewrites the file
    record(&p, &summary(), NOON + 60.0).unwrap();
    let (good, bad) = read(&dir.join(FILE)).unwrap().unwrap();
    assert_eq!((good.len(), bad), (3, 1));
}

#[test]
fn posts_at_once_do_not_mix_lines() {
    let dir = common::tmp("perf_probe/atonce");
    let p = Probe::new(&dir);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| (0..50).for_each(|_| record(&p, &summary(), NOON).unwrap()));
        }
    });
    let (good, bad) = read(&dir.join(FILE)).unwrap().unwrap();
    assert_eq!((good.len(), bad), (200, 0));
}

/// A folder no new file can be made in fails the rewrite of a trim, while the record itself can still be appended to.
#[cfg(unix)]
#[test]
fn a_trim_that_fails_never_lets_the_file_grow_past_the_cap() {
    use std::os::unix::fs::PermissionsExt;
    let dir = common::tmp("perf_probe/trimfail");
    let p = Probe::new(&dir);
    record(&p, &summary(), NOON).unwrap();
    let one = std::fs::read_to_string(dir.join(FILE)).unwrap();
    let full = one.repeat(FILE_MAX as usize / one.len());
    std::fs::write(dir.join(FILE), &full).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    // a user who may write anywhere (root) cannot make this fail
    let blocked = std::fs::write(dir.join("try"), b"").is_err();
    let results: Vec<bool> = (0..5).map(|i| record(&p, &summary(), NOON + f64::from(i)).is_ok()).collect();
    let len = std::fs::metadata(dir.join(FILE)).unwrap().len();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !blocked {
        eprintln!("skipped: this user can write into a read-only folder");
        return;
    }
    assert!(len <= FILE_MAX, "{len} over {FILE_MAX}: {results:?}");
    assert_eq!((results.iter().filter(|ok| **ok).count(), p.failed_trims()), (0, 5), "each refused and counted");
}

#[test]
fn the_command_says_that_nothing_has_arrived_and_succeeds() {
    let dir = common::tmp("perf_probe/cli");
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::write(dir.join("config.toml"), format!("state_dir = '{}'\n", dir.join("state").display())).unwrap();
    for content in [None, Some("")] {
        if let Some(c) = content {
            std::fs::write(dir.join("state").join(FILE), c).unwrap();
        }
        let o = common::job(&dir).arg("perf-probe").output().unwrap();
        let text = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "{content:?}: {text}{}", String::from_utf8_lossy(&o.stderr));
        assert!(text.contains("no summary"), "{content:?}: {text}");
        let o = common::job(&dir).args(["perf-probe", "--json"]).output().unwrap();
        let v: Value = serde_json::from_slice(&o.stdout).expect("json");
        assert!(o.status.success() && v["groups"] == json!([]), "{v}");
    }
}

/// What Chromium posted to compat/page/probe_smoke.py (machine figures changed): whole numbers in the float fields among it.
#[test]
fn a_summary_a_browser_posted_is_taken() {
    let body = r#"{"v":1,"build":"","visible_s":8,"ctx":{"w":390,"h":800,"dpr":1,"app":false,"cores":8,"mem":8,"net":"4g","rtt":0},"tabs":{"map":{"rest_s":8,"active_s":0,"long":[[1,56],[0,0]],"loaf":[[1,72,7,1],[0,0,0,0]],"frames":[60,0,0,0,0,0],"anims":4}},"polls":{"/api/status":[8,100596,3,14,0],"other":[4,1438,6,8,0],"/api/session-go":[4,1520,3,7,0],"/api/voice-acts":[4,1236,4,7,4]},"lost":1}"#;
    job::web::probe::parse(body.as_bytes()).unwrap();
}
