//! Health checks (job.py `watchdog_*`, 15533-15700), run inside the server every 5 minutes by a timer: Python's separate
//! `jobs-watchdog` unit and its phone push are gone (design section 10, item 2).
//!
//! Flow: gather the facts (does the server answer on its own port; how old is the latest sample; is the program on disk newer than the
//! running one; how old is the upstream watcher's last check; for away mode, how old is the last automatic nudge) -> `checks` names
//! each problem in one plain sentence -> `record` compares with `state/watchdog.json` (problem key -> time first seen) and appends
//! one line to `state/watchdog.log` for each problem that is new and for each that went away.
//!
//! Differences from Python: the answer is probed with a request to the server's own socket (Python's separate process asks over
//! HTTP too); the key `sampler` (the sampler produced no sample for a while) is new; the "old code" check compares the running
//! program's file, not `job.py`; no push is sent, so a log line has no "(pushed to N devices)".

use super::App;
use crate::core::state::{append, create_dir_all, write_atomic, Mode};
use crate::core::{away, fallback, when};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const ANSWER_TIMEOUT_S: u64 = 5;
const UPSTREAM_MAX_AGE_S: f64 = 9.0 * 3600.0;
const AWAY_MAX_AGE_S: f64 = 90.0 * 60.0;
/// The program on disk newer than the server for longer than this: old code (a merge and test round takes a while).
const CODE_GRACE_S: f64 = 15.0 * 60.0;
/// The latest sample older than this: the sampler is stuck or failing.
pub const SAMPLE_MAX_AGE_S: f64 = 60.0;
const RETRY_WAIT_S: u64 = 3;

static ADDR: OnceLock<SocketAddr> = OnceLock::new();

/// The address `job serve` listens on (called once, at start).
pub fn set_addr(a: SocketAddr) {
    // a second call (a second server in one process, as tests do) keeps the first address; the probe then asks that server
    if ADDR.set(a).is_err() { // fallback: a second registration is logged and the first address stays
        eprintln!("job serve: health: the server address was already registered");
    }
}

/// What the checks look at.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// The server answered a request on its own socket in time.
    pub answers: bool,
    /// Age of the latest good sample in seconds; None when there is none (or the last one failed).
    pub sample_age: Option<f64>,
    /// Seconds the program file on disk is newer than the running server (negative: older).
    pub code_newer_s: Option<f64>,
    /// Time of the upstream watcher's last check.
    pub upstream_t: Option<f64>,
    /// Away mode is on and the hourly timer exists: the time of the newest automatic nudge, and when the away file was written.
    pub away: Option<AwayFacts>,
}

#[derive(Debug, Clone, Default)]
pub struct AwayFacts {
    pub auto_t: Option<f64>,
    pub since: Option<f64>,
}

fn hours(secs: f64) -> String {
    // Python `round(secs / 3600, 1)`: both round the exact binary value, so one decimal place of it is the same text
    format!("{:.1}", secs / 3600.0)
}

/// `{problem key: plain sentence}` for what is wrong.
pub fn checks(f: &Facts, now: f64) -> BTreeMap<&'static str, String> {
    let mut out = BTreeMap::new();
    if !f.answers {
        out.insert("dashboard", format!("The dashboard did not answer within {ANSWER_TIMEOUT_S} s."));
    } else if f.code_newer_s.is_some_and(|d| d > CODE_GRACE_S) {
        out.insert("old_code", "The running dashboard is older than the job program on disk; restart it to load the changes.".to_string());
    }
    match f.sample_age {
        None => {
            out.insert("sampler", "The dashboard has no good sample of the machine and the jobs.".to_string());
        }
        Some(a) if a > SAMPLE_MAX_AGE_S => {
            out.insert("sampler", format!("The dashboard's latest sample is {} s old.", a.round_ties_even() as i64));
        }
        Some(_) => {}
    }
    match f.upstream_t {
        None => {
            out.insert("upstream", "The upstream watcher has never checked.".to_string());
        }
        Some(t) if now - t > UPSTREAM_MAX_AGE_S => {
            out.insert("upstream", format!("The upstream watcher's last check was {} hours ago.", hours(now - t)));
        }
        Some(_) => {}
    }
    if let Some(a) = &f.away {
        // fallback: a time not known counts as 0, as Python's `or 0`
        let reference = a.auto_t.unwrap_or(0.0).max(a.since.unwrap_or(0.0));
        if now - reference > AWAY_MAX_AGE_S {
            out.insert("away_nudge", format!("The away nudge has not run for {} h.", hours(now - reference)));
        }
    }
    out
}

/// One pass of the record: a problem new since the last pass gets one log line; a problem that went away gets one log line.
/// Returns the sorted keys of the problems now present.
pub fn record(state_file: &Path, log_file: &Path, found: &BTreeMap<&'static str, String>, now: f64) -> Result<Vec<String>, String> {
    let known: Map<String, Value> = match std::fs::read_to_string(state_file) {
        Ok(t) => match serde_json::from_str::<Value>(&t) {
            Ok(Value::Object(m)) => m,
            Ok(_) => Map::new(), // a file of another shape holds no problems, as Python
            Err(e) => {
                // Python (`watchdog_run`) reads a file that does not parse as no known problems, and rewrites it
                fallback::used_once(&state_file.display().to_string(), "health record", format!("{} does not parse: {e}", state_file.display()), "no known problems, as Python");
                Map::new()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => {
            fallback::used_once(&state_file.display().to_string(), "health record", format!("cannot read {}: {e}", state_file.display()), "no known problems, as Python");
            Map::new()
        }
    };
    let mut known = known;
    let stamp = when::format_in(now, &when::local_zone(), "%Y-%m-%d %H:%M").map_err(|e| e.to_string())?;
    let mut lines = vec![];
    for (key, msg) in found {
        if !known.contains_key(*key) {
            lines.push(format!("{stamp} PROBLEM {key}: {msg}"));
            known.insert((*key).to_string(), json!(now));
        }
    }
    let gone: Vec<String> = known.keys().filter(|k| !found.contains_key(k.as_str())).cloned().collect();
    for key in gone {
        lines.push(format!("{stamp} OK again {key}"));
        known.remove(&key);
    }
    if let Some(dir) = log_file.parent() {
        create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    if !lines.is_empty() {
        append(log_file, (lines.join("\n") + "\n").as_bytes()).map_err(|e| e.to_string())?;
    }
    write_atomic(state_file, Value::Object(known).to_string().as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    Ok(found.keys().map(|k| (*k).to_string()).collect())
}

/// Does the server answer a request on its own socket? One retry after 3 s (a restart takes a moment).
fn probe(addr: SocketAddr) -> bool {
    let target = if addr.ip().is_unspecified() { SocketAddr::from(([127, 0, 0, 1], addr.port())) } else { addr };
    let once = || -> std::io::Result<bool> {
        let mut s = TcpStream::connect_timeout(&target, Duration::from_secs(ANSWER_TIMEOUT_S))?;
        s.set_read_timeout(Some(Duration::from_secs(ANSWER_TIMEOUT_S)))?;
        s.set_write_timeout(Some(Duration::from_secs(ANSWER_TIMEOUT_S)))?;
        s.write_all(format!("GET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Not-A-Viewer: 1\r\nConnection: close\r\n\r\n", target.port()).as_bytes())?;
        let mut head = [0u8; 12];
        s.read_exact(&mut head)?;
        Ok(&head == b"HTTP/1.1 200")
    };
    for attempt in 0..2 {
        match once() {
            Ok(true) => return true,
            Ok(false) | Err(_) if attempt == 0 => std::thread::sleep(Duration::from_secs(RETRY_WAIT_S)), // one retry: a restart takes a moment
            Ok(false) | Err(_) => {} // fallback: a failed probe is retried once, then reported as not answering
        }
    }
    false
}

/// The time of the upstream watcher's last check (`state/upstream_watch.json`, `last.t`).
fn upstream_t(state: &Path) -> Result<Option<f64>, String> {
    let p = state.join("upstream_watch.json");
    match std::fs::read_to_string(&p) {
        Ok(t) => {
            let v: Value = serde_json::from_str(&t).map_err(|e| format!("{} does not parse: {e}", p.display()))?;
            Ok(v.get("last").and_then(|l| l.get("t")).and_then(Value::as_f64))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

/// The newest automatic nudge line of the away log (`<time> nudge <id> (auto)`), as unix time. None when there is none. A log that
/// cannot be read, or a line with a time that is no real date, is no automatic nudge found (Python's `away_watch_info` ignores
/// both); each is logged and counted.
fn last_auto_nudge(log: &Path) -> Option<f64> {
    let text = match std::fs::read(log) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            fallback::used_once(&log.display().to_string(), "away log for the health check", format!("cannot read {}: {e}", log.display()), "no automatic nudge found, as Python");
            return None;
        }
    };
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(\d{4}-\d\d-\d\d \d\d:\d\d) nudge \w+ \(auto\)").expect("valid pattern"));
    for ln in away::py_splitlines(&text).into_iter().rev() {
        if let Some(c) = re.captures(ln.trim_matches(away::py_space)) {
            let t = away::parse_return(format!("Return: {}", &c[1]).as_bytes(), log).map_err(|e| e.0).and_then(|d| away::local_epoch(d).map_err(|e| e.to_string()));
            return match t {
                Ok(t) => Some(t),
                Err(e) => {
                    fallback::used_once(&c[1], "away log line for the health check", format!("{} has an automatic nudge line with a time that is no real date ({}): {e}", log.display(), &c[1]), "no automatic nudge found, as Python");
                    None
                }
            };
        }
    }
    None
}

/// Gather the facts and record the problems. `Ok` is the one-line account for the timer's log.
pub fn pass(app: &Arc<App>) -> Result<String, String> {
    let now = when::now();
    let addr = ADDR.get().ok_or("health: the server's address is not registered")?;
    let answers = probe(*addr);
    let sample_age = match app.latest() {
        Some(Ok(s)) => Some((now - s.t).max(0.0)),
        _ => None, // fallback: no good sample means no sample age, which the check reports as a problem
    };
    // the installed file: newer than this server once an update has replaced it
    let exe = crate::core::exe::to_run().map_err(|e| format!("health: {e}"))?;
    let mtime = std::fs::metadata(&exe).and_then(|m| m.modified()).map_err(|e| format!("health: cannot read the change time of {}: {e}", exe.display()))?;
    let mtime = mtime.duration_since(std::time::UNIX_EPOCH).map_err(|e| format!("health: {} changed before 1970: {e}", exe.display()))?.as_secs_f64();
    let cfg = &app.ctx.cfg;
    let state = app.ctx.state.dir();
    let aw = away::away_state(&cfg.away_file, &cfg.away_log, now);
    let away_facts = if aw["on"] == json!(true) {
        let since = std::fs::metadata(&cfg.away_file).and_then(|m| m.modified()).map_err(|e| format!("health: cannot read the change time of {}: {e}", cfg.away_file.display()))?;
        let since = since.duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs_f64();
        Some(AwayFacts { auto_t: last_auto_nudge(&cfg.away_log), since: Some(since) })
    } else {
        None
    };
    let facts = Facts { answers, sample_age, code_newer_s: Some(mtime - app.started), upstream_t: upstream_t(state)?, away: away_facts };
    let problems = record(&state.join("watchdog.json"), &state.join("watchdog.log"), &checks(&facts, now), now)?;
    Ok(if problems.is_empty() { "no problems".to_string() } else { format!("problems: {}", problems.join(", ")) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_797_508_800.0;

    fn ok() -> Facts {
        Facts { answers: true, sample_age: Some(1.0), code_newer_s: Some(-5.0), upstream_t: Some(NOW - 60.0), away: None }
    }

    #[test]
    fn a_healthy_server_has_no_problem() {
        assert!(checks(&ok(), NOW).is_empty());
    }

    #[test]
    fn each_problem_has_its_sentence() {
        let f = Facts { answers: false, ..ok() };
        assert_eq!(checks(&f, NOW)["dashboard"], "The dashboard did not answer within 5 s.");
        assert!(!checks(&f, NOW).contains_key("old_code"), "an unanswered server has no code check");
        let f = Facts { code_newer_s: Some(901.0), ..ok() };
        assert!(checks(&f, NOW)["old_code"].starts_with("The running dashboard is older"));
        assert!(checks(&Facts { code_newer_s: Some(900.0), ..ok() }, NOW).is_empty(), "the grace is 15 min");
        assert_eq!(checks(&Facts { upstream_t: None, ..ok() }, NOW)["upstream"], "The upstream watcher has never checked.");
        assert_eq!(checks(&Facts { upstream_t: Some(NOW - 10.0 * 3600.0), ..ok() }, NOW)["upstream"], "The upstream watcher's last check was 10.0 hours ago.");
        assert!(checks(&Facts { upstream_t: Some(NOW - 9.0 * 3600.0), ..ok() }, NOW).is_empty(), "9 h exactly is still fine");
        assert_eq!(checks(&Facts { sample_age: Some(61.0), ..ok() }, NOW)["sampler"], "The dashboard's latest sample is 61 s old.");
        assert!(checks(&Facts { sample_age: None, ..ok() }, NOW).contains_key("sampler"));
    }

    #[test]
    fn the_away_nudge_is_judged_from_the_newest_of_its_last_run_and_the_switch() {
        let a = |auto_t, since| Facts { away: Some(AwayFacts { auto_t, since }), ..ok() };
        assert!(checks(&a(Some(NOW - 80.0 * 60.0), Some(NOW - 5.0 * 3600.0)), NOW).is_empty());
        assert_eq!(checks(&a(Some(NOW - 3.0 * 3600.0), Some(NOW - 5.0 * 3600.0)), NOW)["away_nudge"], "The away nudge has not run for 3.0 h.");
        assert!(checks(&a(None, Some(NOW - 60.0)), NOW).is_empty(), "a switch just turned on has a grace");
        assert!(checks(&a(Some(NOW - 5.0 * 3600.0), Some(NOW - 60.0)), NOW).is_empty());
        assert!(checks(&a(None, None), NOW).contains_key("away_nudge"));
    }

    #[test]
    fn a_problem_is_logged_once_while_it_lasts_and_once_when_it_ends() {
        let d = crate::core::testutil::scratch("health_record");
        let (st, lg) = (d.join("watchdog.json"), d.join("watchdog.log"));
        let bad = checks(&Facts { answers: false, ..ok() }, NOW);
        assert_eq!(record(&st, &lg, &bad, NOW).unwrap(), ["dashboard"]);
        assert_eq!(record(&st, &lg, &bad, NOW + 300.0).unwrap(), ["dashboard"]);
        let log = std::fs::read_to_string(&lg).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.lines().next().unwrap().ends_with("PROBLEM dashboard: The dashboard did not answer within 5 s."));
        assert!(record(&st, &lg, &BTreeMap::new(), NOW + 600.0).unwrap().is_empty());
        let log = std::fs::read_to_string(&lg).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(log.lines().last().unwrap().ends_with("OK again dashboard"));
        assert_eq!(std::fs::read_to_string(&st).unwrap(), "{}");
    }

    #[test]
    fn a_state_file_that_does_not_parse_is_no_known_problems_and_is_rewritten() {
        // Python `watchdog_run` on the same file: known = {}, the problem is recorded, the file is rewritten
        let d = crate::core::testutil::scratch("health_bad");
        std::fs::write(d.join("watchdog.json"), "{ nope").unwrap();
        let found = checks(&Facts { upstream_t: None, ..ok() }, NOW);
        let r = record(&d.join("watchdog.json"), &d.join("watchdog.log"), &found, NOW).unwrap();
        assert_eq!(r, ["upstream"]);
        assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(d.join("watchdog.json")).unwrap()).unwrap(), json!({"upstream": NOW}));
    }

    #[test]
    fn hours_round_as_pythons_round_to_one_place() {
        // Python: round(32580/3600, 1) -> 9.1, round(33660/3600, 1) -> 9.3, round(36000/3600, 1) -> 10.0
        assert_eq!((hours(32580.0), hours(33660.0), hours(36000.0)), ("9.1".to_string(), "9.3".to_string(), "10.0".to_string()));
    }

    #[test]
    fn the_probe_sees_a_server_that_answers_and_one_that_does_not() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut b = [0u8; 512];
            let n = s.read(&mut b).unwrap();
            assert!(String::from_utf8_lossy(&b[..n]).starts_with("GET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1:"));
            // the self-check is no use of the dashboard: the use counter leaves a request with this header out
            assert!(String::from_utf8_lossy(&b[..n]).contains("\r\nX-Not-A-Viewer: 1\r\n"));
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        assert!(probe(addr));
        t.join().unwrap();
        // nothing listens there now: refused twice (the retry waits 3 s)
        assert!(!probe(addr));
        // a server that answers 500 does not count as answering
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for s in l.incoming().take(2) {
                let mut s = s.unwrap();
                let mut b = [0u8; 512];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\n\r\n");
            }
        });
        assert!(!probe(addr));
    }

    #[test]
    fn a_self_check_is_not_counted_as_use_of_the_asset_it_asks_for() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut b = [0u8; 512];
            let n = s.read(&mut b).unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8_lossy(&b[..n]).into_owned()
        });
        assert!(probe(addr));
        // what the self-check sent, as the server's counter receives it
        let sent = t.join().unwrap();
        let mut lines = sent.split("\r\n");
        let mut first = lines.next().unwrap().split(' ');
        let (method, target) = (first.next().unwrap().to_string(), first.next().unwrap().to_string());
        let headers = lines.filter_map(|l| l.split_once(": ")).map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let req = crate::web::http::Req { method, target, headers, content_length: None, body: vec![], peer: None };
        assert_eq!(req.target, "/manifest.webmanifest");
        let dir = crate::core::testutil::scratch("health_uncounted");
        let uses = crate::web::usecount::Uses::load_in(&dir, jiff::tz::TimeZone::UTC);
        uses.request(&req, NOW);
        assert_eq!(uses.flush_due(NOW), Ok(false), "no count changed");
    }

    #[test]
    fn the_last_automatic_nudge_is_read_from_the_log() {
        let d = crate::core::testutil::scratch("health_log");
        let lg = d.join("away-log.md");
        assert_eq!(last_auto_nudge(&lg), None);
        std::fs::write(&lg, "2026-12-09 10:24 nudge aaa (auto): x\n2026-12-09 11:24 nudge bbb: manual\n2026-12-09 11:30 chat reply ccc: y\n").unwrap();
        let t = last_auto_nudge(&lg).unwrap();
        assert_eq!(away::local_civil(t).unwrap().to_string(), "2026-12-09T10:24:00");
    }

    #[test]
    fn an_automatic_line_with_an_impossible_date_is_no_automatic_nudge() {
        // Python `away_watch_info`: the exception leaves auto_t None and the pass goes on
        let d = crate::core::testutil::scratch("health_log_bad");
        let lg = d.join("away-log.md");
        std::fs::write(&lg, "2026-12-09 10:24 nudge aaa (auto): x\n2026-13-45 10:24 nudge abc (auto): x\n").unwrap();
        assert_eq!(last_auto_nudge(&lg), None);
        std::fs::remove_file(&lg).unwrap();
        std::fs::create_dir(&lg).unwrap(); // a log that cannot be read
        assert_eq!(last_auto_nudge(&lg), None);
    }
}
