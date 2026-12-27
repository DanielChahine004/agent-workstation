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

/// 12:00 local time on 17 Dec 2026: days end at local midnight.
fn t0() -> f64 {
    job::core::away::local_epoch(jiff::civil::datetime(2026, 12, 17, 12, 0, 0, 0)).unwrap()
}

struct Rec(Mutex<Vec<String>>);

impl Deliver for Rec {
    fn run(&self, _: Side, prompt: &str, _: Option<&std::path::Path>) -> Run {
        self.0.lock().unwrap().push(prompt.to_string());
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
    let rec = Arc::new(Rec(Mutex::new(vec![])));
    app.nudge.set_deliver(rec.clone());
    Fx { app, dir, rec }
}

impl Fx {
    fn tick(&self, status: &str, now: f64) -> Vec<String> {
        let agents = vec![json!({"id": "11111111-2222-4333-8444-555555555555", "name": "Alpha", "status": status, "host": "wsl"})];
        let before = self.rec.0.lock().unwrap().len();
        tick(&self.app, &agents, now);
        assert!(self.app.nudge.wait_sent(20.0));
        self.rec.0.lock().unwrap()[before..].to_vec()
    }
    fn loops(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("state/loops.json")).unwrap()).unwrap()
    }
    fn exhaust(&self) {
        let mut l = self.loops();
        l["projects"]["alpha"]["used"] = json!(40);
        l["rests"]["11111111-2222-4333-8444-555555555555"] = json!({"at": t0() + 100.0, "why": "needs the cluster"});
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
