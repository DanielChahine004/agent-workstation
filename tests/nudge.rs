//! Nudges, chat replies, parking, the away switch and the status blocks, with the delivery run injected: no test messages a live
//! session, starts Claude, or touches a state folder other than its own scratch folder under `target/`.

use job::cli::ctx::Ctx;
use job::core::config::Config;
use job::web::http::Req;
use job::web::idle::Decision;
use job::web::nudge::*;
use job::web::routes::handle;
use job::web::sample::Sample;
use job::web::App;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const T0: f64 = 1_797_508_800.0; // 2026-12-17 12:00:00 UTC
const ROSTER: &str = "| Session title | Responsible | Message when |\n|---|---|---|\n| Alpha | a | b |\n| Beta | a | b |\n| Coordinator | a | b |\n";

type Answer = Box<dyn Fn(Side, &[String]) -> Run + Send + Sync>;

/// Records every run and answers `SENT <title>` for each title, unless told otherwise.
struct Rec {
    calls: Mutex<Vec<(Side, String)>>,
    answer: Mutex<Answer>,
}

fn titles_of(prompt: &str) -> Vec<String> {
    let t = prompt.split_once("Titles: ").expect("a titles list").1.split_once(". <msg>").expect("the message tag").0;
    t.split(" | ").map(String::from).collect()
}

impl Deliver for Rec {
    fn run(&self, side: Side, prompt: &str, _guard: Option<&std::path::Path>) -> Run {
        self.calls.lock().unwrap().push((side, prompt.to_string()));
        (self.answer.lock().unwrap())(side, &titles_of(prompt))
    }
}

struct Fx {
    app: Arc<App>,
    dir: PathBuf,
    rec: Arc<Rec>,
}

fn sent_all(_: Side, titles: &[String]) -> Run {
    Run::Done(0, titles.iter().map(|t| format!("SENT {t}\n")).collect())
}

fn fx(name: &str, roster: &str) -> Fx {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("nudge").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    std::fs::write(dir.join("roster.md"), roster).unwrap();
    let toml = format!(
        "state_dir = \"{0}/state\"\naway_file = \"{0}/away-mode.md\"\naway_log = \"{0}/away-log.md\"\nroster = \"{0}/roster.md\"\nproject_roots = [\"{0}\"]\n",
        dir.display()
    );
    let home = dir.display().to_string();
    let cfg = Config::parse(Some(&toml), "test", &|n| (n == "HOME").then(|| home.clone())).unwrap();
    let app = Arc::new(App::new(Ctx::with_config(cfg, dir.clone())));
    app.docs.load().unwrap(); // `serve` loads the project docs before it answers; the parking reads them
    let rec = Arc::new(Rec { calls: Mutex::new(vec![]), answer: Mutex::new(Box::new(sent_all)) });
    app.nudge.set_deliver(rec.clone());
    Fx { app, dir, rec }
}

impl Fx {
    fn away_on(&self) {
        std::fs::write(self.dir.join("away-mode.md"), "Return: 2099-01-01 00:00\n").unwrap();
    }
    fn state(&self, f: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join("state").join(f)).unwrap()).unwrap()
    }
    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("away-log.md")).map(|t| t.lines().map(String::from).collect()).unwrap_or_default()
    }
    fn calls(&self) -> Vec<(Side, String)> {
        self.rec.calls.lock().unwrap().clone()
    }
    fn answer(&self, f: impl Fn(Side, &[String]) -> Run + Send + Sync + 'static) {
        *self.rec.answer.lock().unwrap() = Box::new(f);
    }
    fn set_sample(&self, agents: &[Value]) {
        let mut v = Map::new();
        v.insert("agents".into(), json!(agents));
        self.app.set_latest(Ok(Arc::new(Sample { v, t: T0, decision: Decision { block: json!({}), start: None, end_rush: false } })));
    }
    fn nudge(&self, agents: &[Value], auto: bool, message: Option<&str>, typed: bool, now: f64) -> (u16, Value) {
        let r = nudge_request(&self.app, agents, &HashMap::new(), auto, message, typed, now);
        assert!(self.app.nudge.wait_sent(20.0), "the send did not end");
        r
    }
    fn http(&self, method: &str, path: &str, body: Option<&Value>, extra: &[(&str, &str)]) -> (u16, String) {
        let body = body.map(|b| b.to_string().into_bytes());
        let mut headers: Vec<(String, String)> = vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into())];
        headers.extend(extra.iter().map(|(a, b)| (a.to_string(), b.to_string())));
        if let Some(b) = &body {
            headers.push(("Content-Length".into(), b.len().to_string()));
        }
        let req = Req { method: method.into(), target: path.into(), headers, content_length: body.as_ref().map(Vec::len), body: body.unwrap_or_default(), peer: None };
        let out = handle(&self.app, &req);
        (out.code, String::from_utf8(out.body).unwrap())
    }
    fn token(&self) -> String {
        let (c, b) = self.http("GET", "/api/nudge-template", None, &[]);
        assert_eq!(c, 200);
        serde_json::from_str::<Value>(&b).unwrap()["token"].as_str().unwrap().to_string()
    }
}

fn agent(id: &str, name: &str, status: &str, host: &str) -> Value {
    json!({"id": id, "name": name, "status": status, "host": host, "status_t": T0 - 100.0, "jobs": [], "user_t": 0, "git_t": 0})
}

fn four() -> Vec<Value> {
    vec![
        agent("s1", "Alpha", "idle", "wsl"),
        agent("s2", "Beta", "idle", "windows"),
        agent("s3", "Gamma", "idle", "wsl"),           // not in the roster
        agent("s4", "Coordinator", "idle", "wsl"), // never nudged
        agent("s5", "Alpha helper", "working", "wsl"), // not idle
    ]
}

// ---------------------------------------------------------------- the nudge

#[test]
fn a_nudge_goes_to_the_idle_standing_sessions_and_is_recorded() {
    let f = fx("nudge_basic", ROSTER);
    let (code, ans) = f.nudge(&four(), false, None, false, T0);
    assert_eq!(code, 200);
    assert_eq!((ans["ok"].clone(), ans["idle"].clone(), ans["parked"].clone()), (json!(true), json!(["Alpha", "Beta"]), json!([])));
    assert_eq!(ans["id"].as_str().unwrap().len(), 12);
    let mut calls = f.calls();
    calls.sort_by_key(|(s, _)| *s as u8);
    assert_eq!(calls.len(), 2, "one run per side");
    for (side, prompt) in &calls {
        let want = if *side == Side::Wsl { "Alpha" } else { "Beta" };
        assert!(prompt.contains(&format!("Titles: {want}. <msg>Nudge from the user:")), "{prompt}");
        assert!(prompt.contains("do housekeeping once") && !prompt.contains("Away mode is on"), "the button asks for housekeeping, away mode is off");
    }
    let n = f.state("nudge.json");
    assert_eq!((n["state"].clone(), n["nudged"].clone(), n["failed"].clone()), (json!("sent"), json!(["Alpha", "Beta"]), json!([])));
    assert_eq!((n["epoch"].clone(), n["idle"].clone(), n["auto"].clone(), n["ids"].clone()), (json!(T0 as i64), json!(["Alpha", "Beta"]), json!(false), json!({"Alpha": "s1", "Beta": "s2"})));
    assert!(n["done_t"].as_f64().unwrap() > 1.7e9);
    let log = f.log();
    assert_eq!(log.len(), 1);
    assert!(log[0].contains(&format!(" nudge {}: Alpha; Beta", ans["id"].as_str().unwrap())), "{log:?}");
    let p = f.state("nudge-park.json");
    assert_eq!(p["last_manual"], json!(T0 as i64));
    assert_eq!(p["watch"]["s1"], json!({"t": T0, "title": "Alpha", "auto": false, "wait": [], "house": true}));
    assert_eq!(p["house"], json!({"s1": T0, "s2": T0}));
    assert!(p["watch"].get("s3").is_none());
}

#[test]
fn a_second_tap_waits_ten_minutes() {
    let f = fx("nudge_gap", ROSTER);
    assert_eq!(f.nudge(&four(), false, None, false, T0).0, 200);
    let (c, a) = f.nudge(&four(), false, None, false, T0 + 100.0);
    assert_eq!((c, a), (409, json!({"ok": false, "why": "Nudged less than 10 minutes ago. Again in 9 min."})));
    assert_eq!(f.nudge(&four(), false, None, false, T0 + 599.0).0, 409);
    assert_eq!(f.nudge(&four(), false, None, false, T0 + 600.0).0, 200);
    assert_eq!(f.calls().len(), 4);
}

#[test]
fn no_idle_session_is_a_409_and_needs_no_roster() {
    let f = fx("nudge_none", ROSTER);
    std::fs::remove_file(f.dir.join("roster.md")).unwrap();
    assert_eq!(f.nudge(&[agent("s1", "Alpha", "working", "wsl")], false, None, false, T0), (409, json!({"ok": false, "why": "No session is idle."})));
    assert_eq!(f.nudge(&[], true, None, false, T0).0, 200, "away mode is off: skipped, not refused");
    // an idle session and no roster: loud
    let (c, a) = f.nudge(&four(), false, None, false, T0);
    assert_eq!(c, 500);
    assert!(a["why"].as_str().unwrap().contains("roster") && a["why"].as_str().unwrap().contains("roster.md"), "{a}");
    assert!(!f.dir.join("state/nudge-park.json").exists() && !f.dir.join("state/nudge.json").exists(), "a refused request leaves no mark");
}

#[test]
fn the_timer_nudges_only_while_away_mode_is_on_and_not_within_50_minutes() {
    let f = fx("nudge_auto", ROSTER);
    assert_eq!(f.nudge(&four(), true, None, false, T0), (200, json!({"ok": false, "skipped": true, "why": "Away mode is off."})));
    std::fs::write(f.dir.join("away-mode.md"), "Return: 2001-01-01 00:00\n").unwrap();
    assert_eq!(f.nudge(&four(), true, None, false, T0).1["why"], json!("The away return time has passed."));
    std::fs::write(f.dir.join("away-mode.md"), "junk\n").unwrap();
    let w = f.nudge(&four(), true, None, false, T0).1["why"].as_str().unwrap().to_string();
    assert!(w.starts_with("Away mode is off: away file ") && w.contains("has no readable first line"), "{w}");
    assert!(f.calls().is_empty());
    f.away_on();
    let (c, a) = f.nudge(&four(), true, None, false, T0);
    assert_eq!((c, a["ok"].clone(), a["idle"].clone()), (200, json!(true), json!(["Alpha", "Beta"])));
    for (_, p) in f.calls() {
        assert!(p.contains("do housekeeping once") && p.contains("Away mode is on: follow the `away-mode` skill"), "{p}");
    }
    assert!(f.log()[0].contains(" nudge ") && f.log()[0].contains(" (auto): Alpha; Beta"), "{:?}", f.log());
    assert_eq!(f.state("nudge-park.json")["last_auto"], json!(T0 as i64));
    let (c, a) = f.nudge(&four(), true, None, false, T0 + 600.0);
    assert_eq!((c, a), (409, json!({"ok": false, "skipped": true, "why": "Nudged automatically 10 min ago."})));
    assert_eq!(f.nudge(&four(), true, None, false, T0 + 3000.0).0, 200, "50 minutes pass");
    // the manual window is its own: the automatic nudge did not start it
    assert_eq!(f.nudge(&four(), false, None, false, T0 + 3001.0).0, 200);
}

#[test]
fn a_parked_session_is_skipped_by_the_timer_until_the_backstop_and_never_by_the_button() {
    let f = fx("nudge_parked", ROSTER);
    f.away_on();
    assert_eq!(f.nudge(&four(), true, None, false, T0).0, 200);
    // both sessions answered with nothing changed
    let mut ags = four();
    for a in ags.iter_mut() {
        a["status_t"] = json!(T0 + 10.0);
    }
    park_step(&f.app, &ags, &[], &HashMap::new(), T0 + 100.0);
    let p = f.state("nudge-park.json");
    assert_eq!((p["watch"].clone(), p["parked"]["s1"]["why"].clone()), (json!({}), json!("replied with no change")));
    let (c, a) = f.nudge(&ags, true, None, false, T0 + 3100.0);
    assert_eq!((c, a), (409, json!({"ok": false, "skipped": true, "why": "Every idle session is parked."})));
    // the button still reaches a parked session
    let (c, a) = f.nudge(&ags, false, None, false, T0 + 3101.0);
    assert_eq!((c, a["idle"].clone()), (200, json!(["Alpha", "Beta"])));
    // the backstop: 6 h after the nudge the timer asks again, and without the housekeeping sentence (nothing changed since it)
    f.rec.calls.lock().unwrap().clear();
    let st = f.state("nudge-park.json");
    assert!(st["parked"].get("s1").is_some(), "a parked session stays parked through a button nudge");
    let (c, a) = f.nudge(&ags, true, None, false, T0 + 6.0 * 3600.0 + 1.0);
    assert_eq!((c, a["parked"].clone()), (200, json!([])));
    assert!(f.calls().iter().all(|(_, p)| !p.contains("housekeeping") && p.contains("Away mode is on")), "{:?}", f.calls());
}

#[test]
fn a_failed_delivery_is_recorded_and_the_session_is_not_watched() {
    let f = fx("nudge_failed", ROSTER);
    f.answer(|side, titles| if side == Side::Wsl { Run::TimedOut } else { sent_all(side, titles) });
    let (c, _) = f.nudge(&four(), false, None, false, T0);
    assert_eq!(c, 200);
    let n = f.state("nudge.json");
    assert_eq!((n["state"].clone(), n["nudged"].clone(), n["failed"].clone()), (json!("failed"), json!(["Beta"]), json!([{"title": "Alpha", "why": "timed out after 240 s"}])));
    let p = f.state("nudge-park.json");
    assert!(p["watch"].get("s1").is_none() && p["watch"].get("s2").is_some(), "{p}");
    assert!(f.log()[0].ends_with(": Beta"), "{:?}", f.log());
    for (run, why) in [(Run::Done(2, "x".into()), "run failed (exit 2)"), (Run::Done(0, "Failed to authenticate".into()), "sign-in failed"), (Run::CouldNotStart("e".into()), "could not start"),
        (Run::Done(0, "FAILED Alpha: no such session\nSENT Beta".into()), "no such session"), (Run::Done(0, String::new()), "no answer from the run"), (Run::Refused, "refused: the text cannot be passed to the run")] {
        let g = fx("nudge_failed_why", ROSTER);
        let run = Mutex::new(Some(run));
        g.answer(move |_, _| run.lock().unwrap().take().unwrap_or(Run::TimedOut));
        g.nudge(&[agent("s1", "Alpha", "idle", "wsl")], false, None, false, T0);
        assert_eq!(g.state("nudge.json")["failed"][0]["why"], json!(why));
        let log = g.log();
        assert!(log[0].ends_with(": none sent"), "{log:?}");
    }
}

#[test]
fn a_custom_text_is_sent_as_typed_after_a_prefix_line_and_parks_nobody() {
    let f = fx("nudge_custom", ROSTER);
    let (c, _) = f.nudge(&four(), false, Some("please look at X"), false, T0);
    assert_eq!(c, 200);
    for (_, p) in f.calls() {
        assert!(p.contains("<msg>Sent with the job nudge command, by the user or an agent; not typed in the dashboard's Nudge box:\nplease look at X</msg>"), "{p}");
    }
    let n = f.state("nudge.json");
    assert_eq!((n["edited"].clone(), n["houses"].clone()), (json!("cli"), json!([])));
    assert_eq!(f.state("nudge-park.json")["watch"], json!({}));
    assert!(f.log()[0].contains("(edited, from the command line): Alpha; Beta; text: \"Sent with the job nudge command"), "{:?}", f.log());
    let g = fx("nudge_custom_typed", ROSTER);
    g.nudge(&four(), false, Some("hi"), true, T0);
    assert!(g.log()[0].contains("(edited, typed by the user)") && g.calls()[0].1.contains("Typed in the dashboard's Nudge box"), "{:?}", g.log());
    // a text equal to the template, after trimming, is the standard nudge
    let h = fx("nudge_custom_template", ROSTER);
    h.nudge(&four(), false, Some(&format!("  {}\n", nudge_message(false, true))), false, T0);
    assert!(h.calls().iter().all(|(_, p)| p.contains("<msg>Nudge from the user:")) && h.state("nudge.json").get("edited").is_none());
}

#[test]
fn texts_that_cannot_be_sent_are_refused_before_anything_is_recorded() {
    let f = fx("nudge_refused", ROSTER);
    let r = |m: &str, auto: bool| f.nudge(&four(), auto, Some(m), false, T0);
    assert_eq!(r("  \n", false), (400, json!({"ok": false, "why": "The message is empty."})));
    assert_eq!(r("a <msg> b", false).1["why"], json!("The message may not contain <msg> tags."));
    assert_eq!(r("a </ MSG>", false).0, 400);
    assert_eq!(r(&"x".repeat(4001), false).1["why"], json!("The message is 4001 characters; the limit is 4000."));
    assert_eq!(r(&"x".repeat(4000), false).0, 200, "4000 is the limit");
    let g = fx("nudge_refused_auto", ROSTER);
    assert_eq!(g.nudge(&four(), true, Some("x"), false, T0), (400, json!({"ok": false, "why": "An automatic nudge always sends the standard text."})));
    assert!(g.calls().is_empty() && !g.dir.join("state/nudge.json").exists());
}

// ---------------------------------------------------------------- parking

fn park_with(f: &Fx, watch: Value, parked: Value) {
    std::fs::write(f.dir.join("state/nudge-park.json"), json!({"watch": watch, "parked": parked, "house": {}, "last_auto": null, "last_manual": null}).to_string()).unwrap();
}

fn heading(title: &str, sid: Option<&str>, now: Option<&str>, t: f64) -> Heading {
    Heading { title: title.into(), sid: sid.map(String::from), now: now.map(String::from), t }
}

fn watch(house: bool) -> Value {
    json!({"s1": {"t": T0, "title": "Alpha", "auto": false, "wait": ["w1"], "house": house}})
}

fn waits(v: &[&str]) -> HashMap<String, Vec<String>> {
    HashMap::from([("s1".to_string(), v.iter().map(|x| x.to_string()).collect())])
}

fn idle_again() -> Value {
    let mut a = agent("s1", "Alpha", "idle", "wsl");
    a["status_t"] = json!(T0 + 10.0);
    a
}

#[test]
#[allow(clippy::type_complexity)]
fn a_reply_with_no_change_parks_and_any_change_does_not() {
    type Tweak = Box<dyn Fn(&mut Value)>;
    let none: Vec<Heading> = vec![];
    let cases: Vec<(&str, bool, Tweak, Vec<Heading>, &[&str], Option<&str>)> = vec![
        ("nothing changed", false, Box::new(|_| {}), none.clone(), &["w1"], Some("replied with no change")),
        ("a job started", false, Box::new(|a| a["jobs"] = json!([{"started": T0 + 1.0, "ended": null}])), none.clone(), &["w1"], None),
        ("a commit", false, Box::new(|a| a["git_t"] = json!(T0 + 1.0)), none.clone(), &["w1"], None),
        ("heading changed", false, Box::new(|_| {}), vec![heading("Alpha", Some("s1"), None, T0 + 5.0)], &["w1"], None),
        ("heading by title, unchanged", false, Box::new(|_| {}), vec![heading("alpha (WSL)", None, None, T0 - 5.0)], &["w1"], Some("replied with no change")),
        ("waiting list changed", false, Box::new(|_| {}), none.clone(), &["w1", "w2"], None),
        ("nothing left, though a job started", false, Box::new(|a| a["jobs"] = json!([{"started": T0 + 1.0}])), vec![heading("Alpha", Some("s1"), Some("All done; nothing left."), T0 - 1.0)], &["w1"], Some("says nothing is left")),
        ("housekeeping: a commit alone does not count", true, Box::new(|a| a["git_t"] = json!(T0 + 1.0)), none.clone(), &["w1"], Some("replied with no change")),
        ("housekeeping: a changed heading alone does not count", true, Box::new(|_| {}), vec![heading("Alpha", Some("s1"), None, T0 + 5.0)], &["w1"], Some("replied with no change")),
        ("housekeeping: a job counts", true, Box::new(|a| a["jobs"] = json!([{"started": T0}])), none.clone(), &["w1"], None),
        ("housekeeping: the user's message counts", true, Box::new(|a| a["user_t"] = json!(T0)), none.clone(), &["w1"], None),
    ];
    for (name, house, tweak, heads, w, want) in cases {
        let f = fx("park_cases", ROSTER);
        park_with(&f, watch(house), json!({}));
        let mut a = idle_again();
        tweak(&mut a);
        park_step(&f.app, &[a], &heads, &waits(w), T0 + 100.0);
        let p = f.state("nudge-park.json");
        assert_eq!(p["watch"], json!({}), "{name}: the watch ends");
        match want {
            Some(why) => assert_eq!((p["parked"]["s1"]["why"].clone(), p["parked"]["s1"]["last_t"].clone(), p["parked"]["s1"]["title"].clone()), (json!(why), json!(T0), json!("Alpha")), "{name}"),
            None => assert_eq!(p["parked"], json!({}), "{name}"),
        }
    }
}

#[test]
fn a_session_is_watched_until_it_is_idle_again_for_30_seconds() {
    let f = fx("park_wait", ROSTER);
    let keep = |a: Value, now: f64| {
        park_with(&f, watch(false), json!({}));
        park_step(&f.app, &[a], &[], &waits(&["w1"]), now);
        let p = f.state("nudge-park.json");
        (p["watch"].as_object().unwrap().len(), p["parked"].as_object().unwrap().len())
    };
    assert_eq!(keep(idle_again(), T0 + 39.0), (1, 0), "idle only 29 s ago: the doc tracking may lag");
    assert_eq!(keep(idle_again(), T0 + 40.0), (0, 1));
    let mut working = idle_again();
    working["status"] = json!("working");
    assert_eq!(keep(working, T0 + 100.0), (1, 0), "still working");
    let mut not_yet = idle_again();
    not_yet["status_t"] = json!(T0 - 5.0);
    assert_eq!(keep(not_yet, T0 + 100.0), (1, 0), "went idle before the nudge: no answer yet");
    assert_eq!(keep(idle_again(), T0 + 1801.0), (0, 0), "no answer in 30 minutes: not watched any more, not parked");
    park_with(&f, watch(false), json!({}));
    park_step(&f.app, &[], &[], &HashMap::new(), T0 + 100.0);
    assert_eq!(f.state("nudge-park.json")["watch"], json!({}), "a session that is gone is not watched");
}

#[test]
#[allow(clippy::type_complexity)]
fn a_parked_session_is_freed_by_what_changes_for_it() {
    let parked = json!({"s1": {"t": T0 + 50.0, "why": "replied with no change", "title": "Alpha", "wait": ["w1"], "last_t": T0}});
    type Tweak = Box<dyn Fn(&mut Value)>;
    let cases: Vec<(&str, Tweak, Vec<Heading>, &[&str], bool)> = vec![
        ("nothing", Box::new(|_| {}), vec![], &["w1"], true),
        ("a job ended after", Box::new(|a| a["jobs"] = json!([{"started": T0, "ended": T0 + 60.0}])), vec![], &["w1"], false),
        ("a job ended before", Box::new(|a| a["jobs"] = json!([{"started": T0, "ended": T0 + 40.0}])), vec![], &["w1"], true),
        ("waiting list", Box::new(|_| {}), vec![], &["w1", "w2"], false),
        ("heading", Box::new(|_| {}), vec![heading("Alpha", Some("s1"), None, T0 + 60.0)], &["w1"], false),
        ("the user wrote", Box::new(|a| a["user_t"] = json!(T0 + 51.0)), vec![], &["w1"], false),
    ];
    for (name, tweak, heads, w, stays) in cases {
        let f = fx("park_free", ROSTER);
        park_with(&f, json!({}), parked.clone());
        let mut a = idle_again();
        tweak(&mut a);
        park_step(&f.app, &[a], &heads, &waits(w), T0 + 100.0);
        assert_eq!(f.state("nudge-park.json")["parked"].get("s1").is_some(), stays, "{name}");
    }
    let f = fx("park_gone", ROSTER);
    park_with(&f, json!({}), parked.clone());
    park_step(&f.app, &[], &[], &HashMap::new(), T0 + 100.0);
    assert!(f.state("nudge-park.json")["parked"].get("s1").is_some(), "a session that is not listed keeps its mark for 30 days");
    park_step(&f.app, &[], &[], &HashMap::new(), T0 + 50.0 + 30.0 * 86400.0 + 1.0);
    assert_eq!(f.state("nudge-park.json")["parked"], json!({}));
    // the current name replaces the stored one
    park_with(&f, json!({}), parked);
    let mut a = idle_again();
    a["name"] = json!("Alpha renamed");
    park_step(&f.app, &[a], &[], &waits(&["w1"]), T0 + 100.0);
    assert_eq!(f.state("nudge-park.json")["parked"]["s1"]["title"], json!("Alpha renamed"));
}

// ---------------------------------------------------------------- say

#[test]
fn a_chat_reply_goes_to_one_session_through_the_same_delivery() {
    let f = fx("say_ok", ROSTER);
    let ags = four();
    let (c, a) = say_request(&f.app, &ags, Some(&json!("Alpha")), Some(&json!("hello there")), T0);
    assert!(f.app.nudge.wait_sent(20.0));
    assert_eq!((c, a["ok"].clone(), a["to"].clone()), (200, json!(true), json!("Alpha")));
    let calls = f.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Side::Wsl);
    assert!(calls[0].1.contains("Titles: Alpha. <msg>Typed in the dashboard's Chat box (normally by the user; the dashboard cannot prove who typed it):\nhello there</msg>"), "{}", calls[0].1);
    assert!(!calls[0].1.contains("housekeeping"));
    let log = f.log();
    assert!(log[0].contains(" chat reply ") && log[0].contains("(typed in the Chat box): Alpha; text: \"Typed in the dashboard's Chat box"), "{log:?}");
    assert!(!f.dir.join("state/nudge-park.json").exists(), "a chat reply starts no watch");
    // by session id; a session that is working gets the text too (queued for its next turn)
    let (c, a) = say_request(&f.app, &ags, Some(&json!("s5")), Some(&json!("x")), T0);
    assert_eq!((c, a["to"].clone()), (200, json!("Alpha helper")));
    assert!(f.app.nudge.wait_sent(20.0));
}

#[test]
fn a_chat_reply_has_its_refusals() {
    let f = fx("say_refuse", ROSTER);
    let mut ags = four();
    ags.push(json!({"id": "s6", "name": "Old", "status": "idle", "closed": true}));
    ags.push(agent("s7", "Pipe | name", "idle", "wsl"));
    ags.push(agent("s8", "Twin", "idle", "wsl"));
    ags.push(agent("s9", "Twin", "idle", "wsl"));
    let say = |s: Value, m: Value, now: f64| say_request(&f.app, &ags, Some(&s), Some(&m), now);
    assert_eq!(say(json!("Alpha"), json!(5), T0), (400, json!({"ok": false, "why": "The message must be text."})));
    assert_eq!(say(json!("Alpha"), json!(" "), T0).1["why"], json!("The message is empty."));
    assert_eq!(say(json!("Alpha"), json!("<msg>"), T0).1["why"], json!("The message may not contain <msg> tags."));
    assert_eq!(say(json!("Alpha"), json!("x".repeat(4001)), T0).1["why"], json!("The message is 4001 characters; the limit is 4000."));
    assert_eq!(say(json!("nobody"), json!("x"), T0), (404, json!({"ok": false, "why": "No open session has that name."})));
    assert_eq!(say(json!(""), json!("x"), T0).0, 404);
    assert_eq!(say(json!(7), json!("x"), T0).0, 404);
    assert_eq!(say(json!("Old"), json!("x"), T0), (404, json!({"ok": false, "why": "That session has ended."})));
    assert_eq!(say(json!("Pipe | name"), json!("x"), T0).0, 409);
    assert_eq!(say(json!("Twin"), json!("x"), T0).1["why"], json!("Two open sessions share this title; reply in the app."));
    assert!(f.calls().is_empty());
    assert_eq!(say(json!("Alpha"), json!("one"), T0).0, 200);
    assert!(f.app.nudge.wait_sent(20.0));
    assert_eq!(say(json!("Alpha"), json!("two"), T0 + 5.0), (429, json!({"ok": false, "why": "Sent to Alpha 5 s ago. Wait 15 s."})));
    assert_eq!(say(json!("Beta"), json!("two"), T0 + 5.0).0, 200, "the gap is per session");
    assert_eq!(say(json!("Alpha"), json!("three"), T0 + 20.0).0, 200);
    assert!(f.app.nudge.wait_sent(20.0));
}

#[test]
fn a_chat_reply_that_did_not_arrive_frees_its_slot() {
    let f = fx("say_free", ROSTER);
    f.answer(|_, _| Run::TimedOut);
    let ags = four();
    assert_eq!(say_request(&f.app, &ags, Some(&json!("Alpha")), Some(&json!("x")), T0).0, 200);
    assert!(f.app.nudge.wait_sent(20.0));
    assert_eq!(say_request(&f.app, &ags, Some(&json!("Alpha")), Some(&json!("x")), T0 + 1.0).0, 200, "a failed reply does not use the 20 s");
    assert!(f.app.nudge.wait_sent(20.0));
}

// ---------------------------------------------------------------- the routes

#[test]
fn the_template_route_hands_out_text_and_single_use_tokens() {
    let f = fx("route_template", ROSTER);
    let (c, b) = f.http("GET", "/api/nudge-template", None, &[]);
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((c, v["message"].clone()), (200, json!(nudge_message(false, true))));
    assert_eq!(v["token"].as_str().unwrap().len(), 32);
    f.away_on();
    let v: Value = serde_json::from_str(&f.http("GET", "/api/nudge-template", None, &[]).1).unwrap();
    assert_eq!(v["message"], json!(nudge_message(true, true)));
    // the page's tokens are the one store of the app (`app.tokens`): 20 are kept, each is single use and good for 30 minutes
    let toks: Vec<String> = (0..22).map(|i| f.app.tokens.issue(T0 + i as f64)).collect();
    let now = T0 + 22.0;
    assert!(f.app.tokens.take(Some(&toks[0]), now).is_none() && f.app.tokens.take(Some(&toks[1]), now).is_none(), "the oldest are dropped");
    let made = f.app.tokens.take(Some(&toks[2]), now).expect("a live token");
    assert!(f.app.tokens.take(Some(&toks[2]), now).is_none(), "single use");
    f.app.tokens.put(&toks[2], made);
    assert!(f.app.tokens.take(Some(&toks[2]), now).is_some(), "given back");
    assert!(f.app.tokens.take(Some(&toks[3]), T0 + 3.0 + 1800.0).is_none(), "good for 30 minutes");
    assert!(f.app.tokens.take(Some(&toks[4]), T0 + 4.0 + 1799.0).is_some());
    assert!(f.app.tokens.take(None, now).is_none());
}

#[test]
fn the_away_route_switches_and_refuses() {
    let f = fx("route_away", ROSTER);
    let post = |b: Value| f.http("POST", "/api/away", Some(&b), &[]);
    assert_eq!(post(json!({"on": "yes"})), (400, "on must be true or false".into()));
    assert_eq!(post(json!({"on": true, "return": "2001-01-01 00:00"})), (400, "return time must be in the future".into()));
    assert_eq!(post(json!({"on": true, "return": "soon"})), (400, "return time must look like 2026-12-09 18:00".into()));
    assert_eq!(post(json!({"on": true, "return": "2099-01-01 00:00"})).1, "return time must be within 60 days");
    let soon = job::core::away::local_civil(job::core::when::now() + 2.0 * 86400.0).unwrap().strftime("%Y-%m-%d %H:%M").to_string();
    assert_eq!(post(json!({"on": true, "return": soon, "note": "made up"})), (200, "{\"ok\":true}".into()));
    assert!(std::fs::read_to_string(f.dir.join("away-mode.md")).unwrap().starts_with(&format!("Return: {soon}\n\nmade up\n")));
    assert_eq!(post(json!({"on": false})), (200, "{\"ok\":true}".into()));
    assert!(!f.dir.join("away-mode.md").exists());
    let big = f.http("POST", "/api/away", Some(&json!({"on": false, "note": "x".repeat(5000)})), &[]);
    assert_eq!((big.0, big.1.as_str()), (413, "too large"));
}

#[test]
fn the_nudge_route_checks_the_body_and_the_token_before_it_trusts_the_text() {
    let f = fx("route_nudge", ROSTER);
    f.set_sample(&four());
    let go = |b: Option<Value>, extra: &[(&str, &str)], path: &str| {
        let r = f.http("POST", path, b.as_ref(), extra);
        f.app.nudge.wait_sent(20.0);
        (r.0, serde_json::from_str::<Value>(&r.1).unwrap())
    };
    assert_eq!(go(Some(json!({"message": 5})), &[], "/api/nudge"), (400, json!({"ok": false, "why": "The message must be text."})));
    // typed needs a live token and a same-origin request; a refused request gives the token back
    let tok = f.token();
    let (c, a) = go(Some(json!({"message": "x\u{0}<msg>", "typed": true, "token": tok})), &[("Sec-Fetch-Site", "same-origin")], "/api/nudge");
    assert_eq!((c, a["why"].clone()), (400, json!("The message may not contain <msg> tags.")));
    let (c, _) = go(Some(json!({"message": "from the page", "typed": true, "token": tok})), &[("Sec-Fetch-Site", "same-origin")], "/api/nudge");
    assert_eq!(c, 200, "the token was given back");
    assert!(f.calls().iter().all(|(_, p)| p.contains("Typed in the dashboard's Nudge box")), "{:?}", f.calls());
    // the same token again: no longer typed
    let (c, _) = go(Some(json!({"message": "again", "typed": true, "token": tok})), &[("Sec-Fetch-Site", "same-origin")], "/api/nudge");
    assert_eq!(c, 409, "the 10 minute gap");
    // not same-origin: sent as from the command line
    let g = fx("route_nudge_cross", ROSTER);
    g.set_sample(&four());
    let tok = g.token();
    let r = g.http("POST", "/api/nudge", Some(&json!({"message": "x", "typed": true, "token": tok})), &[("Sec-Fetch-Site", "cross-site")]);
    g.app.nudge.wait_sent(20.0);
    assert_eq!(r.0, 200);
    assert!(g.calls().iter().all(|(_, p)| p.contains("Sent with the job nudge command")));
    // no body: the standard nudge; `?auto=1` is the timer's
    let h = fx("route_nudge_plain", ROSTER);
    h.set_sample(&four());
    let r = h.http("POST", "/api/nudge?auto=1", None, &[]);
    assert_eq!((r.0, serde_json::from_str::<Value>(&r.1).unwrap()["skipped"].clone()), (200, json!(true)));
    let r = h.http("POST", "/api/nudge", None, &[]);
    h.app.nudge.wait_sent(20.0);
    assert_eq!(r.0, 200);
    assert_eq!(h.calls().len(), 2);
    // a body of unknown length is refused, as Python
    let req = Req { method: "POST".into(), target: "/api/nudge".into(), headers: vec![("Host".into(), "127.0.0.1:1".into()), ("X-Requested-By".into(), "jobs-dashboard".into()), ("Transfer-Encoding".into(), "chunked".into())], body: vec![], content_length: None, peer: None };
    let out = handle(&h.app, &req);
    assert_eq!((out.code, String::from_utf8(out.body).unwrap()), (411, "{\"ok\":false,\"why\":\"length required\"}".into()));
}

#[test]
fn the_say_route_needs_a_page_token() {
    let f = fx("route_say", ROSTER);
    f.set_sample(&four());
    let body = |tok: Option<&str>| json!({"session": "Alpha", "message": "hi", "token": tok});
    let same = [("Sec-Fetch-Site", "same-origin")];
    let (c, b) = f.http("POST", "/api/say", Some(&body(None)), &same);
    assert_eq!((c, b.as_str()), (403, "{\"ok\":false,\"why\":\"Only the dashboard page can send a reply. Open the reply box again.\"}"));
    let tok = f.token();
    assert_eq!(f.http("POST", "/api/say", Some(&body(Some(&tok))), &[]).0, 403, "not marked same-origin");
    let (c, b) = f.http("POST", "/api/say", Some(&json!({"session": "nobody", "message": "hi", "token": tok})), &same);
    assert_eq!((c, b.as_str()), (404, "{\"ok\":false,\"why\":\"No open session has that name.\"}"));
    let (c, _) = f.http("POST", "/api/say", Some(&body(Some(&tok))), &same);
    assert_eq!(c, 200, "a refused request gave the token back");
    assert!(f.app.nudge.wait_sent(20.0));
    assert_eq!(f.http("POST", "/api/say", Some(&body(Some(&tok))), &same).0, 403, "a used token is gone");
}

// ---------------------------------------------------------------- a message to every session

#[test]
fn a_message_to_all_reaches_every_open_session_once_and_says_who_it_cannot_reach() {
    let f = fx("say_all", ROSTER);
    let ag = |id: &str, name: &str, status: &str, host: &str| json!({"id": id, "name": name, "status": status, "host": host, "closed": null});
    let mut ags: Vec<Value> = (0..7).map(|i| ag(&format!("w{i}"), &format!("Work {i}"), ["busy", "idle", "waiting"][i % 3], "wsl")).collect();
    ags.extend([ag("p1", "On Windows", "idle", "windows"), ag("t1", "Twin", "idle", "wsl"), ag("t2", "Twin", "busy", "wsl"), ag("b", "Pipe | name", "idle", "wsl")]);
    let mut old = ag("o", "Old", "idle", "wsl");
    old["closed"] = json!(T0 - 5.0);
    ags.push(old);
    f.set_sample(&ags);
    let same = [("Sec-Fetch-Site", "same-origin")];
    assert_eq!(f.http("POST", "/api/say-all", Some(&json!({"message": "hi"})), &same).0, 403, "only the page may send");
    let (c, b) = f.http("GET", "/api/say-all", None, &[]);
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((c, v["to"].as_array().unwrap().len(), v["last"].clone()), (200, 8, Value::Null), "{v}");
    assert_eq!(v["not"], json!([{"title": "Twin", "why": "two open sessions share this title"}, {"title": "Pipe | name", "why": "its title has a | sign"}]));
    let tok = f.token();
    let (c, b) = f.http("POST", "/api/say-all", Some(&json!({"message": "The PC restarts at 9.", "token": tok})), &same);
    assert_eq!(c, 200, "{b}");
    assert!(f.app.nudge.wait_sent(20.0));
    let calls = f.calls();
    let mut got: Vec<String> = calls.iter().flat_map(|(_, p)| p.split_once("Titles: ").unwrap().1.split_once(". <msg>").unwrap().0.split(" | ").map(String::from).collect::<Vec<_>>()).collect();
    got.sort();
    assert_eq!(got, ["On Windows", "Work 0", "Work 1", "Work 2", "Work 3", "Work 4", "Work 5", "Work 6"]);
    assert_eq!(calls.len(), 3, "at most five titles a run");
    for (_, p) in &calls {
        assert!(p.contains("every session (normally by the user; the dashboard cannot prove who typed it):\nThe PC restarts at 9.</msg>"), "{p}");
        assert!(!p.contains("housekeeping") && !p.contains("away mode"), "nothing is added: {p}");
        assert!(p.contains("all of it, the first line included"), "a run that dropped the first line was blocked (25 Dec 2026): {p}");
    }
    let tok = f.token();
    let (c, b) = f.http("POST", "/api/say-all", Some(&json!({"message": "again", "token": tok})), &same);
    assert_eq!(c, 429, "a double tap sends one: {b}");
}

// ---------------------------------------------------------------- the status blocks

#[test]
fn the_status_blocks_say_what_was_sent_and_who_is_parked() {
    let f = fx("status_blocks", ROSTER);
    let ags = four();
    let (away, nudge) = status_blocks(&f.app, &ags, T0);
    assert_eq!(away["on"], json!(false));
    assert_eq!(nudge, json!({"last": null, "state": "none", "nudged": [], "failed": [], "sent_t": null, "wait_s": 0, "idle_now": ["Alpha", "Beta"], "parked": [],
        "parking": "on"}));
    f.away_on();
    let (_, a) = f.nudge(&ags, false, None, false, T0);
    let nudge = nudge_status(&f.app, &ags, T0 + 30.0);
    assert_eq!((nudge["state"].clone(), nudge["nudged"].clone(), nudge["wait_s"].clone()), (json!("sent"), json!(["Alpha", "Beta"]), json!(570)));
    assert_eq!(nudge["last"], json!({"id": a["id"], "epoch": T0 as i64, "idle": ["Alpha", "Beta"]}));
    assert!(nudge["sent_t"].as_f64().unwrap() > 1.7e9 && nudge["failed"] == json!([]));
    assert_eq!(nudge_status(&f.app, &ags, T0 + 700.0)["wait_s"], json!(0));
    let mut idle = ags.clone();
    for a in idle.iter_mut() {
        a["status_t"] = json!(T0 + 10.0);
    }
    park_step(&f.app, &idle, &[], &HashMap::new(), T0 + 100.0);
    let n = nudge_status(&f.app, &idle, T0 + 160.0);
    let mut parked = n["parked"].as_array().unwrap().clone();
    parked.sort_by_key(|p| p["title"].as_str().unwrap().to_string());
    assert_eq!(parked, vec![json!({"title": "Alpha", "age_s": 60, "why": "replied with no change"}), json!({"title": "Beta", "age_s": 60, "why": "replied with no change"})]);
    // the dashboard restarted mid-send: after 2 runs' time limits and a minute the request counts as failed
    std::fs::write(f.dir.join("state/nudge.json"), json!({"id": "ab", "epoch": T0 as i64, "idle": ["Alpha"], "state": "sending"}).to_string()).unwrap();
    assert_eq!(nudge_status(&f.app, &ags, T0 + 500.0)["state"], json!("sending"));
    let n = nudge_status(&f.app, &ags, T0 + 541.0);
    assert_eq!((n["state"].clone(), n["failed"].clone()), (json!("failed"), json!([{"title": "Alpha", "why": "the send was interrupted"}])));
    // an unreadable roster is shown, not hidden
    std::fs::remove_file(f.dir.join("roster.md")).unwrap();
    let n = nudge_status(&f.app, &ags, T0);
    assert!(n["error"].as_str().unwrap().contains("roster.md") && n["idle_now"] == json!([]), "{n}");
}

#[test]
fn a_session_stands_by_a_heading_that_carries_its_id() {
    struct D;
    impl Docs for D {
        fn headings(&self) -> Result<Vec<Heading>, String> {
            Ok(vec![heading("Alpha: stage 4 builder", Some("s9"), None, T0), heading("Unlisted project", Some("s8"), None, T0)])
        }
        fn waits(&self) -> Result<HashMap<String, Vec<String>>, String> {
            Ok(HashMap::from([("s9".to_string(), vec!["w1".to_string()])]))
        }
    }
    let f = fx("heading_stand", ROSTER);
    f.app.nudge.set_docs(Arc::new(D));
    let ags = vec![agent("s9", "Renamed in the app", "idle", "wsl"), agent("s8", "Other", "idle", "wsl")];
    // s9 is named by no roster row, but a heading that fits row "Alpha" carries its id; s8's heading fits no row
    let (c, a) = f.nudge(&ags, false, None, false, T0);
    assert_eq!((c, a["idle"].clone()), (200, json!(["Renamed in the app"])));
}

// ---------------------------------------------------------------- the upstream part's messages (CI watcher, wake-up)

#[test]
fn the_courier_sends_through_the_nudge_delivery_and_tells_the_outcome() {
    use job::web::upstream::courier::{Courier, Delivery};
    let f = fx("courier", ROSTER);
    f.set_sample(&four());
    let c = NudgeCourier(Arc::downgrade(&f.app));
    let prefix = "Sent by the job manager's CI watcher (not typed by the user):";
    // delivered: the run got the prefix line and the text, the log says `ci`, the outcome is Sent
    assert_eq!(c.say("Alpha", "CI failed on PR 7", prefix, "ci"), (Delivery::Sent, String::new()));
    let calls = f.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.contains(&format!("{prefix}\nCI failed on PR 7")), "{}", calls[0].1);
    assert!(f.log().iter().any(|l| l.contains(" chat reply ") && l.ends_with("; text: \"Sent by the job manager's CI watcher (not typed by the user):\\nCI failed on PR 7\"") && l.contains(": Alpha;")), "{:?}", f.log());
    // no session of that name: nothing was sent, which is `Unsent` (retried by the watcher), with the reason
    assert_eq!(c.say("Nobody", "x", prefix, "ci"), (Delivery::Unsent, "No open session has that name.".into()));
    // the run could not reach the session: a send that failed counts a try
    f.answer(|_, titles| Run::Done(0, titles.iter().map(|t| format!("FAILED {t}: no such session\n")).collect()));
    let (d, why) = c.say("Beta", "again", prefix, "ci");
    assert_eq!(d, Delivery::Failed);
    assert!(why.contains("no such session"), "{why}");
    // the text cannot be passed to the run: nothing was sent, so it is Unsent and no try is counted
    f.answer(|_, _| Run::Refused);
    let (d, why) = c.say("Gamma", "a\0b", prefix, "ci");
    assert_eq!((d, why.as_str()), (Delivery::Unsent, "refused: the text cannot be passed to the run"));
    // the wake-up goes through `nudge`, and waits for the outcome
    f.answer(sent_all);
    assert_eq!(c.nudge(&four()[0], "Upstream watcher: 2 news item(s) since 12:00. Run your upstream check.", "upstream wake"), Ok(()));
    f.answer(|_, _| Run::TimedOut);
    assert!(c.nudge(&four()[0], "x", "upstream wake").unwrap_err().contains("timed out"));
    assert!(c.nudge(&four()[0], "x", "other kind").is_err());
}

// ---------------------------------------------------------------- the real runner, with a stand-in program

fn script(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("claude-stand-in");
    job::core::exe::write_exe(&p, format!("#!/bin/sh\n{body}\n"), 0o755).unwrap();
    p
}

fn headless(dir: &Path, exe: &Path, kill_s: f64) -> Headless {
    std::fs::create_dir_all(dir.join("state")).unwrap();
    Headless { claude_cmd: exe.display().to_string(), win_exe: None, win_cwd: None, wsl_cwd: dir.to_path_buf(), state_dir: dir.join("state"), guard_exe: PathBuf::from("/x/job"), kill_s }
}

#[test]
fn the_real_runner_passes_the_prompt_as_one_argument_and_records_the_run() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("nudge").join("runner");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = script(&dir, "printf '%s\\n' \"$@\" > \"$0.args\"; pwd > \"$0.cwd\"; echo 'SENT Alpha'; echo oops >&2");
    let h = headless(&dir, &exe, 20.0);
    let prompt = "Titles: Alpha. <msg>it's a \"test\"; $(rm -rf x) `y`</msg>";
    let r = h.run(Side::Wsl, prompt, None);
    assert_eq!(r, Run::Done(0, "SENT Alpha\noops\n".into()));
    let args: Vec<String> = std::fs::read_to_string(format!("{}.args", exe.display())).unwrap().lines().map(String::from).collect();
    assert_eq!(&args[..6], ["-p", prompt, "--model", "haiku", "--allowedTools", "SendMessage"]);
    assert_eq!((args[6].as_str(), args[8].as_str(), args[9].as_str()), ("--session-id", "--name", "Dashboard delivery run"));
    assert_eq!(args[7].len(), 36);
    assert_eq!(args[7].as_bytes()[14], b'4', "a version 4 id");
    let ids: Vec<String> = serde_json::from_str(&std::fs::read_to_string(dir.join("state/delivery_runs.json")).unwrap()).unwrap();
    assert_eq!(ids, [args[7].clone()], "the id is recorded so the Map hides the run");
    assert_eq!(std::fs::read_to_string(format!("{}.cwd", exe.display())).unwrap().trim(), dir.display().to_string());
    h.run(Side::Wsl, "second", None);
    let ids: Vec<String> = serde_json::from_str(&std::fs::read_to_string(dir.join("state/delivery_runs.json")).unwrap()).unwrap();
    assert_eq!(ids.len(), 2);
}

#[test]
fn the_real_runner_reports_a_nonzero_exit_a_hang_a_missing_program_and_an_unsendable_text() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("nudge").join("runner_fail");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let h = headless(&dir, &script(&dir, "echo bad; exit 3"), 20.0);
    assert_eq!(h.run(Side::Wsl, "x", None), Run::Done(3, "bad\n".into()));
    let t0 = std::time::Instant::now();
    let h = headless(&dir, &script(&dir, "sleep 30"), 0.4);
    assert_eq!(h.run(Side::Wsl, "x", None), Run::TimedOut);
    assert!(t0.elapsed().as_secs_f64() < 10.0, "the run was killed, not waited for");
    let h = headless(&dir, &dir.join("no-such-program"), 5.0);
    assert!(matches!(h.run(Side::Wsl, "x", None), Run::CouldNotStart(m) if m.contains("No such file")));
    let h = headless(&dir, &script(&dir, "echo SENT"), 5.0);
    assert_eq!(h.run(Side::Wsl, "a\0b", None), Run::Refused);
    assert!(matches!(h.run(Side::Windows, "x", None), Run::CouldNotStart(m) if m.contains("claude_win_exe")), "no Windows Claude configured: named, not skipped");
}

// ---------------------------------------------------------------- the hourly timer's action

#[test]
fn the_timer_action_reports_a_nudge_a_skip_and_a_failure() {
    let f = fx("timer_action", ROSTER);
    f.set_sample(&four());
    assert_eq!(auto_nudge(&f.app), Ok("skipped: Away mode is off.".to_string()));
    f.away_on();
    assert_eq!(auto_nudge(&f.app), Ok("nudging Alpha, Beta".to_string()));
    assert!(f.app.nudge.wait_sent(20.0));
    let again = auto_nudge(&f.app).unwrap();
    assert!(again.starts_with("skipped: Nudged automatically ") && again.ends_with(" min ago."), "{again}");
    let g = fx("timer_action_none", ROSTER);
    g.away_on();
    g.set_sample(&[agent("s1", "Alpha", "working", "wsl")]);
    assert_eq!(auto_nudge(&g.app), Ok("skipped: No session is idle.".to_string()));
    // a roster that cannot be read is a failure of the timer run, written to its entry
    let h = fx("timer_action_roster", ROSTER);
    h.away_on();
    h.set_sample(&four());
    std::fs::remove_file(h.dir.join("roster.md")).unwrap();
    assert!(auto_nudge(&h.app).unwrap_err().starts_with("500: the roster "), "named");
    // no sample: no sessions; a failed sample: an error
    let k = fx("timer_action_nosample", ROSTER);
    k.away_on();
    assert_eq!(auto_nudge(&k.app), Ok("skipped: No session is idle.".to_string()));
    k.app.set_latest(Err("boom".into()));
    assert_eq!(auto_nudge(&k.app), Err("the latest sample failed: boom".to_string()));
}

#[test]
fn the_windows_runs_use_nudge_win_cwd_and_fail_naming_it_when_it_is_unset() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("nudge").join("winrun");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = script(&dir, "pwd > \"$0.cwd\"; echo 'SENT Alpha'");
    let mut h = headless(&dir, &exe, 20.0);
    h.win_exe = Some(exe.display().to_string());
    // no folder: the run does not start, and the cause names the key (Python's NUDGE_WIN_CWD has no default either)
    match h.run(Side::Windows, "p", None) {
        Run::CouldNotStart(m) => assert!(m.contains("nudge_win_cwd") && m.contains("JOB_NUDGE_WIN_CWD"), "{m}"),
        other => panic!("expected CouldNotStart, got {other:?}"),
    }
    assert!(!PathBuf::from(format!("{}.cwd", exe.display())).exists(), "nothing ran");
    let win = dir.join("winhome");
    std::fs::create_dir_all(&win).unwrap();
    h.win_cwd = Some(win.display().to_string());
    assert_eq!(h.run(Side::Windows, "p", None), Run::Done(0, "SENT Alpha\n".into()));
    assert_eq!(std::fs::read_to_string(format!("{}.cwd", exe.display())).unwrap().trim(), win.display().to_string());
}

#[test]
fn headless_takes_its_windows_folder_from_nudge_win_cwd_not_claude_win_cwd() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("nudge").join("winctx");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let home = dir.display().to_string();
    let env = move |k: &str| match k {
        "HOME" => Some(home.clone()),
        "JOB_CLAUDE_WIN_CWD" => Some("/mnt/c/gauges".to_string()),
        "JOB_NUDGE_WIN_CWD" => Some("/mnt/c/nudges".to_string()),
        _ => None,
    };
    let cfg = Config::parse(None, "t", &env).unwrap();
    assert_eq!((cfg.claude_win_cwd.as_deref(), cfg.nudge_win_cwd.as_deref()), (Some("/mnt/c/gauges"), Some("/mnt/c/nudges")));
    let ctx = Ctx::with_config(cfg, dir.clone());
    assert_eq!(Headless::from_ctx(&ctx).win_cwd.as_deref(), Some("/mnt/c/nudges"));
}

#[test]
fn a_retired_session_is_not_a_standing_session() {
    let f = fx("retired", ROSTER);
    let ags = [agent("s1", "Alpha", "idle", "wsl"), agent("s9", "Beta (retired 25 Dec)", "idle", "wsl")];
    assert_eq!(nudge_targets(&f.app, &ags, T0).unwrap(), vec![("Alpha".to_string(), Side::Wsl)]);
}
