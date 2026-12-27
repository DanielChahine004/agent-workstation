//! The dashboard's tick while an away span is on: it renews the day's passes and wakes idle sessions. The clock is made up and
//! the delivery run is injected: no test messages a live session or touches a state folder but its own.

mod common;

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::away_wake::tick;
use job::web::nudge::*;
use job::web::App;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const DAY: f64 = 86400.0;
const SID: &str = "11111111-2222-4333-8444-555555555555";

/// 12:00 local time on 17 Dec 2026: days end at local midnight.
fn t0() -> f64 {
    job::core::away::local_epoch(jiff::civil::datetime(2026, 12, 17, 12, 0, 0, 0)).unwrap()
}

struct Rec(Mutex<Vec<String>>, Mutex<bool>, Arc<Mutex<()>>);

impl Deliver for Rec {
    fn run(&self, _: Side, prompt: &str, _: Option<&std::path::Path>) -> Run {
        self.0.lock().unwrap().push(prompt.to_string());
        let _held = self.2.lock().unwrap();
        if *self.1.lock().unwrap() {
            return Run::Done(1, "no\n".to_string());
        }
        let t = prompt.split_once("Titles: ").unwrap().1.split_once(". <msg>").unwrap().0;
        Run::Done(0, t.split(" | ").map(|t| format!("SENT {t}\n")).collect())
    }
}

struct Fx {
    app: Arc<App>,
    dir: common::Tmp,
    rec: Arc<Rec>,
}

fn fx(name: &str) -> Fx {
    let dir = common::tmp(format!("away_wake/{name}"));
    let d = dir.display().to_string();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::create_dir_all(dir.join("Code/alpha")).unwrap();
    std::fs::write(dir.join("Code/alpha/CLAUDE.md"), "## Objective\nObjective: a\nConstraints: b\nMeasures: c\n").unwrap();
    std::fs::write(dir.join("Code/alpha/correspondence.md"), "## Alpha\n<!-- session: 11111111-2222-4333-8444-555555555555 -->\nNow: x.\n").unwrap();
    let toml = format!("state_dir = \"{d}/state\"\nproject_roots = [\"{d}/Code\"]\nopt_root = \"{d}/opt\"\naway_file = \"{d}/away-mode.md\"\naway_log = \"{d}/away-log.md\"\n");
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| d.clone())).unwrap();
    let loops = json!({"projects": {"alpha": {"dir": dir.join("Code/alpha"), "on": true, "since": t0(), "until": t0() + 4.0 * DAY, "passes": 40, "used": 0, "day": "2026-12-17"}},
                       "rests": {}, "away": {"since": t0(), "until": t0() + 4.0 * DAY, "switched": ["alpha"], "ended": false}});
    std::fs::write(dir.join("state/loops.json"), loops.to_string()).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.to_path_buf())));
    let rec = Arc::new(Rec(Mutex::new(vec![]), Mutex::new(false), Arc::new(Mutex::new(()))));
    app.nudge.set_deliver(rec.clone());
    Fx { app, dir, rec }
}

impl Fx {
    fn tick(&self, status: &str, now: f64) -> Vec<String> {
        let agents = vec![json!({"id": SID, "name": "Alpha", "status": status, "host": "wsl"})];
        let before = self.rec.0.lock().unwrap().len();
        tick(&self.app, &agents, now);
        assert!(self.app.nudge.wait_sent(20.0));
        self.rec.0.lock().unwrap()[before..].to_vec()
    }
    /// `tick` for an idle session of this name; the send is not waited for.
    fn start(&self, name: &str, now: f64) {
        let agents = vec![json!({"id": SID, "name": name, "status": "idle", "host": "wsl"})];
        tick(&self.app, &agents, now);
    }
    fn sends(&self) -> usize {
        assert!(self.app.nudge.wait_sent(20.0));
        self.rec.0.lock().unwrap().len()
    }
    fn fail(&self, on: bool) {
        *self.rec.1.lock().unwrap() = on;
    }
    fn wakes(&self) -> Vec<String> {
        let t = std::fs::read_to_string(self.dir.join("state/loop_activity.jsonl")).unwrap();
        t.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["wake"].as_str().unwrap().to_string()).collect()
    }
    fn loops(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("state/loops.json")).unwrap()).unwrap()
    }
    fn exhaust(&self) {
        let mut l = self.loops();
        l["projects"]["alpha"]["used"] = json!(40);
        l["rests"][SID] = json!({"at": t0() + 100.0, "why": "needs the cluster"});
        std::fs::write(self.dir.join("state/loops.json"), l.to_string()).unwrap();
    }
}

#[test]
fn away_on_wakes_once_and_each_new_day_once() {
    let f = fx("days");
    let first = f.tick("idle", t0() + 60.0);
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].contains("The loop is on for alpha"), "{}", first[0]);
    assert!(f.tick("idle", t0() + 3600.0).is_empty(), "once a day");
    f.exhaust();
    assert!(f.tick("idle", t0() + 7200.0).is_empty(), "a session that rested today is not woken again today");
    let next = f.tick("idle", t0() + DAY);
    assert_eq!(next.len(), 1);
    assert!(next[0].contains("a new away day: continue the next step inside the objective, or rest with the reason"), "{}", next[0]);
    let l = f.loops();
    assert_eq!((l["projects"]["alpha"]["used"].as_u64(), l["rests"].as_object().unwrap().len()), (Some(0), 0));
    // a restart that missed midnight: the first tick after it
    assert_eq!(f.tick("idle", t0() + 3.0 * DAY).len(), 1);
    assert!(f.tick("idle", t0() + 3.0 * DAY + 60.0).is_empty());
    let beats = std::fs::read_to_string(f.dir.join("state/loop_activity.jsonl")).unwrap();
    assert_eq!(beats.lines().filter(|l| serde_json::from_str::<Value>(l).unwrap()["wake"] == "sent").count(), 3, "{beats}");
    assert!(f.tick("idle", t0() + 5.0 * DAY).is_empty(), "the span has ended");
}

#[test]
fn a_working_session_is_left_alone_until_it_is_idle() {
    let f = fx("working");
    assert!(f.tick("busy", t0() + 60.0).is_empty());
    assert_eq!(f.tick("idle", t0() + 120.0).len(), 1);
}

#[test]
fn the_dashboards_away_off_ends_the_span() {
    let f = fx("webofff");
    std::fs::write(f.dir.join("away-mode.md"), "Return: 2099-01-01 00:00\n").unwrap();
    let body = br#"{"on": false}"#.to_vec();
    let headers = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into()), ("Content-Length".into(), body.len().to_string())];
    let req = job::web::http::Req { method: "POST".into(), target: "/api/away".into(), headers, content_length: Some(body.len()), body, peer: None };
    assert_eq!(job::web::routes::handle(&f.app, &req).code, 200);
    let l = f.loops();
    assert_eq!((l["projects"]["alpha"]["on"].as_bool(), l["away"]["ended"].as_bool()), (Some(false), Some(true)));
    assert!(std::fs::read_to_string(f.dir.join("state/loop_decisions/alpha.jsonl")).unwrap().contains("away ended"));
}

#[test]
fn a_success_after_a_failure_ends_the_retries() {
    let f = fx("failthenok");
    f.fail(true);
    f.start("Alpha", t0() + 60.0);
    assert_eq!(f.sends(), 1);
    f.fail(false);
    f.start("Alpha", t0() + 90.0);
    assert_eq!(f.sends(), 1, "a minute's wait after a failure");
    f.start("Alpha", t0() + 130.0);
    assert_eq!(f.sends(), 2);
    for h in 1..6 {
        f.start("Alpha", t0() + f64::from(h) * 3600.0);
    }
    assert_eq!(f.sends(), 2, "sent: no more today");
}

#[test]
fn three_failures_end_the_day() {
    let f = fx("failthrice");
    f.fail(true);
    for at in [60.0, 130.0, 200.0, 440.0, 600.0, 4000.0, 20000.0] {
        f.start("Alpha", t0() + at);
        f.sends();
    }
    assert_eq!(f.sends(), 3, "tries at 60 s, then 1 and 5 min later");
    assert!(f.wakes().iter().any(|w| w.starts_with("gave up")), "{:?}", f.wakes());
}

#[test]
fn a_send_in_flight_is_not_sent_again_and_a_lost_one_is() {
    let f = fx("slow");
    let gate = Arc::clone(&f.rec.2);
    let held = gate.lock().unwrap();
    f.start("Alpha", t0() + 60.0);
    f.start("Alpha", t0() + 200.0);
    f.start("Alpha", t0() + 2000.0);
    drop(held);
    assert_eq!(f.sends(), 1);
    assert_eq!(f.wakes(), ["queued", "sent"]);
    // a restart while a wake was queued: the record says queued and no send is in flight
    let mut l = f.loops();
    l["away"]["woken"][SID]["state"] = json!("queued");
    std::fs::write(f.dir.join("state/loops.json"), l.to_string()).unwrap();
    f.start("Alpha", t0() + 3000.0);
    assert_eq!(f.sends(), 2);
}

#[test]
fn a_retired_session_is_not_woken() {
    let f = fx("retired");
    f.start("Old - Alpha", t0() + 60.0);
    assert_eq!(f.sends(), 0);
}

#[test]
fn the_wake_names_the_limits_and_leaves_the_users_rest_alone() {
    let f = fx("userrest");
    let mut l = f.loops();
    l["rests"][SID] = json!({"at": t0() + 30.0, "why": "told to wait", "user": true});
    std::fs::write(f.dir.join("state/loops.json"), l.to_string()).unwrap();
    f.start("Alpha", t0() + 60.0);
    f.start("Alpha", t0() + DAY);
    assert_eq!(f.sends(), 0);
    assert_eq!(f.loops()["rests"][SID]["user"], true);
    let f = fx("limits");
    f.start("Alpha", t0() + 60.0);
    f.start("Alpha", t0() + DAY);
    assert_eq!(f.sends(), 2);
    for m in f.rec.0.lock().unwrap().iter() {
        assert!(m.contains("nothing outward (no email, post, push to others, merge, deletion): park those"), "{m}");
    }
}

#[test]
fn a_session_waiting_on_its_own_job_is_left_to_the_job() {
    let f = fx("ownjob");
    std::fs::create_dir_all(f.dir.join("state/jobs")).unwrap();
    let rec = |state: &str| json!({"id": "0101-000000-aaaa", "state": state, "session": SID, "project": "alpha", "cmd": "x", "submitted": t0()}).to_string();
    std::fs::write(f.dir.join("state/jobs/0101-000000-aaaa.json"), rec("running")).unwrap();
    f.start("Alpha", t0() + 60.0);
    assert_eq!(f.sends(), 0);
    std::fs::write(f.dir.join("state/jobs/0101-000000-aaaa.json"), rec("done")).unwrap();
    f.start("Alpha", t0() + 120.0);
    assert_eq!(f.sends(), 1);
}

// ---- the sheet's switch and the record of every switch ----

impl Fx {
    fn http(&self, method: &str, path: &str, body: Option<Value>) -> (u16, String) {
        let body = body.map(|b| b.to_string().into_bytes());
        let mut headers: Vec<(String, String)> = [("Host", "127.0.0.1:1"), ("X-Requested-By", "jobs-dashboard"), ("User-Agent", "PHONE-AGENT"), ("Tailscale-User-Login", "someone@example.com")]
            .map(|(a, b)| (a.to_string(), b.to_string())).to_vec();
        if let Some(b) = &body {
            headers.push(("Content-Length".into(), b.len().to_string()));
        }
        let peer = Some(job::web::http::Peer { addr: "127.0.0.9".parse().unwrap(), server_port: 1 });
        let req = job::web::http::Req { method: method.into(), target: path.into(), headers, content_length: body.as_ref().map(Vec::len), body: body.unwrap_or_default(), peer };
        let out = job::web::routes::handle(&self.app, &req);
        (out.code, String::from_utf8(out.body).unwrap())
    }
}

/// A home where no span was ever switched on; `beta` has no Objective.
fn fresh(name: &str) -> Fx {
    let f = fx(name);
    std::fs::remove_file(f.dir.join("state/loops.json")).unwrap();
    std::fs::create_dir_all(f.dir.join("Code/beta")).unwrap();
    f.app.docs.load().unwrap();
    f
}

/// `days` ahead of the real clock, which the route uses, as the sheet types it.
fn ahead(days: f64) -> String {
    job::core::away::local_civil(job::core::when::now() + days * DAY).unwrap().strftime("%Y-%m-%d %H:%M").to_string()
}

fn switches(f: &Fx) -> Vec<Value> {
    std::fs::read_to_string(f.dir.join("state/loop_decisions/_switches.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn the_sheets_switch_switches_the_stand_in() {
    let f = fresh("sheeton");
    let (code, why) = f.http("POST", "/api/away", Some(json!({"on": true, "return": ahead(8.0)})));
    assert_eq!(code, 400);
    assert!(why.contains("at most 7 days"), "{why}");
    assert!(!f.dir.join("away-mode.md").exists());
    let ret = ahead(4.0);
    assert_eq!(f.http("POST", "/api/away", Some(json!({"on": true, "return": ret}))).0, 200);
    let l = f.loops();
    assert_eq!((l["projects"]["alpha"]["on"].as_bool(), l["away"]["switched"].clone()), (Some(true), json!(["alpha"])));
    let info: Value = serde_json::from_str(&f.http("GET", "/api/away/standin", None).1).unwrap();
    assert_eq!((info["on"].as_bool(), info["projects"].clone(), info["skipped"][0]["project"].as_str(), info["ceiling"].as_u64()), (Some(true), json!(["alpha"]), Some("beta"), Some(150)), "{info}");
    assert_eq!((info["decisions"].as_u64(), info["parked"].as_u64(), info["calls"].as_u64()), (Some(0), Some(0), Some(0)));
    // a new return time moves the loops' end with it
    let later = ahead(5.0);
    assert_eq!(f.http("POST", "/api/away", Some(json!({"on": true, "return": later}))).0, 200);
    let moved = f.loops();
    assert!(moved["away"]["until"].as_f64() > l["away"]["until"].as_f64() && moved["projects"]["alpha"]["until"] == moved["away"]["until"]);
    assert_eq!(moved["away"]["since"], l["away"]["since"]);
    let (code, report) = f.http("GET", "/api/away/report", None);
    assert_eq!(code, 200);
    assert!(report.contains("Switches (check that each is yours)") && report.contains("PHONE-AGENT") && report.contains("127.0.0.9") && report.contains("someone@example.com"), "{report}");
    assert_eq!(f.http("POST", "/api/away", Some(json!({"on": false}))).0, 200);
    let s = switches(&f);
    assert_eq!(s.iter().map(|r| (r["kind"].as_str().unwrap(), r["how"].as_str().unwrap(), r["on"].as_bool().unwrap())).collect::<Vec<_>>(), [("switch", "route", true), ("switch", "route", true), ("switch", "route", false)]);
    assert_eq!((s[0]["host"].as_str(), s[0]["what"].as_str()), (Some("127.0.0.1:1"), Some("away")));
}

#[test]
fn a_projects_loop_switched_in_the_page_is_recorded() {
    let f = fresh("loopswitch");
    let until = job::core::when::now() + 3600.0;
    let (code, out) = f.http("POST", "/api/loop/alpha", Some(json!({"on": true, "until": until})));
    assert_eq!(code, 200, "{out}");
    let s = switches(&f);
    assert_eq!((s[0]["what"].as_str(), s[0]["on"].as_bool(), s[0]["how"].as_str(), s[0]["agent"].as_str()), (Some("loop alpha"), Some(true), Some("route"), Some("PHONE-AGENT")), "{s:?}");
}
