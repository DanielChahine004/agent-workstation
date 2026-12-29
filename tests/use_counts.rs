//! The use counts (`web::usecount`): what reaches the file is route patterns and fixed page names, never what a client sent.

mod common;

use jiff::tz::TimeZone;
use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::route_list::ROUTES;
use job::web::routes::{handle, handle_voice};
use job::web::usecount::{pattern_of, read, report, Days, Uses, FILE, NO_ROUTE, PAGE_NAMES};
use job::web::App;
use std::path::Path;
use std::sync::Arc;

/// 2026-12-29 12:00:00 UTC.
const NOON: f64 = 1_798_545_600.0;
const DAY: f64 = 86_400.0;

fn req(method: &str, target: &str, extra: &[(&str, &str)], body: &str) -> Req {
    let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
    headers.extend(extra.iter().map(|(a, b)| (a.to_string(), b.to_string())));
    let content_length = (!body.is_empty()).then_some(body.len());
    Req { method: method.into(), target: target.into(), headers, content_length, body: body.as_bytes().to_vec(), peer: None }
}

fn days(dir: &Path) -> Days {
    read(&dir.join(FILE)).unwrap().expect("a file")
}

/// The keys of all days with their counts.
fn counts(d: &Days) -> Vec<(String, u64)> {
    d.values().flat_map(|k| k.iter().map(|(k, c)| (k.clone(), c.count))).collect()
}

#[test]
fn every_route_counts_under_its_own_pattern() {
    for r in ROUTES {
        let path = r.example.split('?').next().unwrap();
        assert_eq!(pattern_of(r.method, path), Some(r.path), "{} {}", r.method, r.example);
    }
    assert_eq!(pattern_of("GET", "/apps/notes/js/a.js"), Some("/apps/<name>/"));
    for (m, p) in [("GET", "/api/nothing"), ("GET", "/api/stop/x"), ("POST", "/api/stop/a/b"), ("POST", "/api/stop/"), ("GET", "/fonts/.woff2"), ("HEAD", "/")] {
        assert_eq!(pattern_of(m, p), None, "{m} {p}");
    }
}

#[test]
fn a_request_leaves_only_its_pattern_in_the_file() {
    let dir = common::tmp("use_counts/pattern");
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    uses.request(&req("POST", "/api/stop/1228-abc?x=secret", &[], ""), NOON);
    uses.request(&req("GET", "/private-name?token=secret", &[], ""), NOON);
    uses.request(&req("GET", "/api/status", &[("X-Not-A-Viewer", "1")], ""), NOON);
    assert_eq!(uses.flush_due(NOON), Ok(true));
    let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
    assert!(!text.contains("1228-abc") && !text.contains("secret") && !text.contains("private-name"), "{text}");
    assert_eq!(counts(&days(&dir)), [(NO_ROUTE.to_string(), 1), ("/api/stop/<job>".to_string(), 1)]);
    assert!(text.contains("2026-12-29"), "{text}");
}

#[test]
fn the_file_is_written_at_most_once_a_minute_and_only_after_a_change() {
    let dir = common::tmp("use_counts/minute");
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    assert_eq!(uses.flush_due(NOON), Ok(false));
    assert!(!dir.join(FILE).exists());
    assert!(uses.page("tab:map", NOON));
    assert_eq!(uses.flush_due(NOON), Ok(true));
    let first = std::fs::read_to_string(dir.join(FILE)).unwrap();
    assert!(uses.page("tab:map", NOON + 1.0));
    assert_eq!(uses.flush_due(NOON + 59.0), Ok(false));
    assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap(), first);
    assert_eq!(uses.flush_due(NOON + 60.0), Ok(true));
    assert_eq!(counts(&days(&dir)), [("page:tab:map".to_string(), 2)]);
    assert_eq!(uses.flush_due(NOON + 600.0), Ok(false), "nothing changed");
}

#[test]
fn only_the_newest_sixty_days_are_kept_and_counting_goes_on_after_a_restart() {
    let dir = common::tmp("use_counts/cap");
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    for i in 0..70 {
        assert!(uses.page("tab:map", NOON + f64::from(i) * DAY));
    }
    assert_eq!(uses.flush_due(NOON + 70.0 * DAY), Ok(true));
    let kept = days(&dir);
    assert_eq!(kept.len(), 60);
    // 70 days from 2026-12-29 end on 2027-03-08; the newest 60 start on 2027-01-08
    assert_eq!(kept.keys().next().unwrap().to_string(), "2027-01-08");
    assert_eq!(kept.keys().next_back().unwrap().to_string(), "2027-03-08");
    let again = Uses::load_in(&dir, TimeZone::UTC);
    assert!(again.page("tab:map", NOON + 69.0 * DAY));
    assert_eq!(again.flush_due(NOON + 71.0 * DAY), Ok(true));
    assert_eq!(days(&dir).values().next_back().unwrap()["page:tab:map"].count, 2);
}

#[test]
fn a_file_that_cannot_be_parsed_is_set_aside_and_counting_starts_anew() {
    let dir = common::tmp("use_counts/corrupt");
    std::fs::write(dir.join(FILE), "{not json").unwrap();
    assert!(read(&dir.join(FILE)).unwrap_err().contains("is not a file of use counts"));
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    let aside: Vec<_> = std::fs::read_dir(&*dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "bad")).collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read_to_string(&aside[0]).unwrap(), "{not json");
    assert!(uses.page("tab:apps", NOON));
    assert_eq!(uses.flush_due(NOON), Ok(true));
    assert_eq!(counts(&days(&dir)), [("page:tab:apps".to_string(), 1)]);
}

#[test]
fn the_report_lists_the_never_used_first() {
    let dir = common::tmp("use_counts/report");
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    assert!(uses.page("tab:map", NOON - DAY));
    assert!(uses.page("tab:map", NOON));
    uses.flush_due(NOON).unwrap();
    let d = days(&dir);
    let all = report(&d, None);
    assert_eq!(all.days_with_counts, 2);
    let last = all.rows.last().unwrap();
    assert_eq!((last.key.as_str(), last.count, last.days, last.last), ("page:tab:map", 2, 2, Some(NOON as u64)));
    for never in ["page:sheet:tok", "/api/stop/<job>"] {
        assert_eq!(all.rows.iter().find(|r| r.key == never).map(|r| (r.count, r.last)), Some((0, None)), "{never}");
    }
    let today = report(&d, Some("2026-12-29".parse().unwrap()));
    assert_eq!((today.days_with_counts, today.rows.last().unwrap().count), (1, 1));
}

fn app(name: &str) -> (Arc<App>, common::Tmp) {
    let dir = common::tmp(format!("use_counts/{name}"));
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let toml = format!("state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n", dir.display());
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    (app, dir)
}

#[test]
fn a_listed_name_is_stored_and_an_unknown_one_is_refused_and_changes_nothing() {
    let (a, dir) = app("post");
    let state = dir.join("state");
    let ok = handle(&a, &req("POST", "/api/use", &[], "{\"name\": \"tab:map\"}"));
    assert_eq!(ok.code, 200);
    assert_eq!(a.uses.flush_due(NOON), Ok(true));
    assert_eq!(counts(&days(&state)), [("page:tab:map".to_string(), 1)]);
    let before = std::fs::read_to_string(state.join(FILE)).unwrap();
    for body in ["{\"name\": \"tab:secret\"}", "{\"name\": 1}", "{}", "tab:map"] {
        assert_eq!(handle(&a, &req("POST", "/api/use", &[], body)).code, 400, "{body}");
    }
    assert_eq!(a.uses.flush_due(NOON + 120.0), Ok(false), "a refused name changes nothing");
    assert_eq!(std::fs::read_to_string(state.join(FILE)).unwrap(), before);
}

/// Every key that may reach the file: a route pattern, the two served beside the table, a fixed page name, or "no route".
fn allowed(key: &str) -> bool {
    ROUTES.iter().any(|r| r.path == key) || ["/sw.js", "/vpn-view", NO_ROUTE].contains(&key) || key.strip_prefix("page:").is_some_and(|n| PAGE_NAMES.contains(&n))
}

#[test]
fn nothing_a_client_sends_becomes_a_key() {
    let (a, dir) = app("hostile");
    let long = format!("/api/stop/{}", "secretz".repeat(9000));
    let deep = "/secretz".repeat(8000);
    let targets = ["/api/status?q=secretz", "/api/stop/secretz-id", "/apps/secretz/secretz.js", "/secretz", "/api/status\u{ff}\u{fe}secretz", "/\u{ff}secretz", "//secretz/api/status", "http://[secretz", "*", "page:secretz", &long, &deep];
    for t in targets {
        for m in ["GET", "POST", "OPTIONS", "SECRETZ"] {
            a.uses.request(&req(m, t, &[], ""), NOON);
        }
    }
    for body in ["{\"name\": \"secretz\"}", "{\"name\": \"page:secretz\"}", "{\"name\": \"tab:map\\u0000secretz\"}", "secretz"] {
        assert_eq!(handle(&a, &req("POST", "/api/use", &[], body)).code, 400, "{body}");
    }
    let huge = format!("{{\"name\": \"{}\"}}", "secretz".repeat(100_000));
    assert_eq!(handle(&a, &req("POST", "/api/use", &[], &huge)).code, 413);
    assert_eq!(a.uses.flush_due(NOON), Ok(true));
    let state = dir.join("state");
    for (k, _) in counts(&days(&state)) {
        assert!(allowed(&k), "{k}");
    }
    assert!(!std::fs::read_to_string(state.join(FILE)).unwrap().contains("secretz"));
}

#[test]
fn the_two_served_beside_the_route_table_have_keys_of_their_own() {
    let dir = common::tmp("use_counts/outside");
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    uses.request(&req("GET", "/sw.js", &[], ""), NOON);
    uses.request(&req("GET", "/vpn-view?x=1", &[], ""), NOON);
    assert_eq!(uses.flush_due(NOON), Ok(true));
    assert_eq!(counts(&days(&dir)), [("/sw.js".to_string(), 1), ("/vpn-view".to_string(), 1)]);
    let r = report(&Days::new(), None);
    for k in ["/sw.js", "/vpn-view"] {
        assert!(r.rows.iter().any(|x| x.key == k), "{k} is listed with 0");
    }
}

#[test]
fn an_act_run_by_voice_counts_under_its_route() {
    let (a, dir) = app("voice");
    handle_voice(&a, &req("POST", "/api/open-session/secretz", &[("X-Voice-Run", "voice")], ""));
    a.uses.flush_due(NOON).unwrap();
    assert_eq!(counts(&days(&dir.join("state"))), [("/api/open-session/<id>".to_string(), 1)]);
}

#[test]
fn the_dialogs_beside_the_sheets_have_names() {
    let dir = common::tmp("use_counts/views");
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    for n in ["view:tree", "view:file", "view:local-chat", "view:shot", "view:log", "view:loop"] {
        assert!(uses.page(n, NOON), "{n}");
    }
}

#[test]
fn an_unwritable_file_is_said_once_and_requests_are_still_counted() {
    let dir = common::tmp("use_counts/unwritable");
    let uses = Uses::load_in(&dir, TimeZone::UTC);
    std::fs::create_dir(dir.join(FILE)).unwrap(); // the rename over it fails, as a full disk would
    assert!(uses.page("tab:map", NOON));
    assert!(uses.flush_due(NOON).is_err());
    assert!(uses.page("tab:map", NOON + 1.0));
    assert_eq!(uses.flush_due(NOON + 61.0), Ok(false), "the same failure is not said again");
    assert_eq!(uses.failed_writes(), 2);
    std::fs::remove_dir(dir.join(FILE)).unwrap();
    assert_eq!(uses.flush_due(NOON + 122.0), Ok(true));
    assert_eq!(counts(&days(&dir)), [("page:tab:map".to_string(), 2)]);
}
