//! The queue watch's pass (`run::queuewatch` judges): each finding is raised once per episode, as one line of
//! `state/queue_watch_events.jsonl` and one message by the `job tell` path. An episode ends once its condition has been
//! false for [`CLEAR_AFTER`].

use crate::run::queuewatch::Check;
use std::path::Path;
use std::time::Duration;

/// The sender of the messages.
pub const SENDER: &str = "Job manager";
pub const EVENTS_FILE: &str = "queue_watch_events.jsonl";
/// A condition that was false this long is over: its next truth is a new episode.
pub const CLEAR_AFTER: Duration = Duration::from_secs(10 * 60);

/// One look: raise what is new. Returns a line for the log.
pub fn pass(state_dir: &Path, checks: &[Check], tell_to: Option<&str>, now: f64) -> Result<String, String> {
    // fallback: a stub of the tests-only commit, which only panics
    let _ = (state_dir, checks, tell_to, now);
    todo!("queue watch: pass")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use crate::run::queuewatch::{Figures, Finding, Kind, To};
    use serde_json::{json, Value};

    const T: f64 = 1_798_880_421.0;

    fn check(kind: Kind, findings: Vec<Finding>) -> Check {
        Check { kind, measured: String::new(), findings }
    }

    fn finding(kind: Kind, key: &str, to: To, text: &str) -> Finding {
        Finding { key: key.into(), kind, jobs: vec!["j1".into()], figures: Figures::Overrun { eta_s: 60.0, ran_s: 180.0, blocked: 2 }, to, text: text.into() }
    }

    fn both() -> Vec<Check> {
        vec![
            check(Kind::QueueStalled, vec![finding(Kind::QueueStalled, "queue-stalled", To::Watcher, "the queue is stalled")]),
            check(Kind::BlockingOverrun, vec![finding(Kind::BlockingOverrun, "blocking-overrun:j1", To::Owner(Some("s-1".into())), "your job overruns")]),
        ]
    }

    fn events(dir: &Path) -> Vec<Value> {
        std::fs::read_to_string(dir.join(EVENTS_FILE)).map(|t| t.lines().map(|l| serde_json::from_str(l).unwrap()).collect()).unwrap_or_default()
    }

    fn requests(dir: &Path) -> Vec<(std::path::PathBuf, Value)> {
        let Ok(d) = std::fs::read_dir(crate::web::tell::dir(dir)) else { return vec![] };
        let mut all: Vec<_> = d.map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|x| x == "json")).map(|p| (p.clone(), serde_json::from_str::<Value>(&std::fs::read_to_string(&p).unwrap()).unwrap())).collect();
        all.sort_by_key(|(_, v)| v["to"].to_string());
        all
    }

    fn sent(dir: &Path) -> Vec<(String, String, String)> {
        let s = |v: &Value| v.as_str().unwrap().to_string();
        requests(dir).iter().map(|(_, v)| (s(&v["from"]), s(&v["to"]), s(&v["text"]))).collect()
    }

    #[test]
    fn a_finding_is_recorded_and_told_once() {
        let dir = scratch("qwatch_once");
        pass(&dir, &both(), Some("Coordinator"), T).unwrap();
        pass(&dir, &both(), Some("Coordinator"), T + 300.0).unwrap();
        let m = |to: &str, text: &str| ("Job manager".to_string(), to.to_string(), text.to_string());
        assert_eq!(sent(&dir), [m("Coordinator", "the queue is stalled"), m("s-1", "your job overruns")]);
        let all = events(&dir);
        assert_eq!(all.len(), 2, "{all:?}");
        assert_eq!(all[1], json!({"event": "raised", "t": T, "kind": "blocking-overrun", "jobs": ["j1"], "figures": {"eta_s": 60.0, "ran_s": 180.0, "blocked": 2}, "told": [{"to": "s-1", "error": null}]}));
    }

    #[test]
    fn with_no_watcher_only_owners_are_told() {
        let dir = scratch("qwatch_owner");
        pass(&dir, &both(), None, T).unwrap();
        assert_eq!(sent(&dir).len(), 1);
        assert_eq!(events(&dir)[0]["told"], json!([]));
    }

    #[test]
    fn an_episode_ends_after_ten_minutes_false() {
        let dir = scratch("qwatch_clear");
        let one = |text: &str| vec![check(Kind::QueueStalled, vec![finding(Kind::QueueStalled, "queue-stalled", To::Watcher, text)])];
        let none = vec![check(Kind::QueueStalled, vec![])];
        let n = || events(&dir).len();
        pass(&dir, &one("first"), Some("C"), T).unwrap();
        pass(&dir, &none, Some("C"), T + 300.0).unwrap();
        pass(&dir, &one("second"), Some("C"), T + 540.0).unwrap();
        assert_eq!(n(), 1, "false for under 10 min: the same episode");
        pass(&dir, &none, Some("C"), T + 900.0).unwrap();
        pass(&dir, &none, Some("C"), T + 1200.0).unwrap();
        pass(&dir, &one("third"), Some("C"), T + 1500.0).unwrap();
        assert_eq!(n(), 2);
    }

    #[test]
    fn a_tell_that_fails_is_recorded_and_the_watch_carries_on() {
        // refused at once: the tell folder is a file
        let dir = scratch("qwatch_refused");
        std::fs::write(crate::web::tell::dir(&dir), "x").unwrap();
        pass(&dir, &both(), Some("C"), T).unwrap();
        let all = events(&dir);
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|e| !e["told"][0]["error"].as_str().unwrap().is_empty()), "{all:?}");
        // no session on the record
        let dir = scratch("qwatch_nosession");
        let lost = vec![check(Kind::BlockingOverrun, vec![finding(Kind::BlockingOverrun, "k", To::Owner(None), "t")])];
        pass(&dir, &lost, None, T).unwrap();
        assert_eq!(events(&dir)[0]["told"], json!([{"to": "", "error": "the job's record names no session"}]));
    }

    #[test]
    fn a_delivery_that_fails_later_is_recorded_once() {
        let dir = scratch("qwatch_later");
        pass(&dir, &both(), None, T).unwrap();
        let (path, mut req) = requests(&dir).remove(0);
        req["state"] = json!("failed");
        req["why"] = json!("no open session named s-1");
        std::fs::write(path, req.to_string()).unwrap();
        pass(&dir, &both(), None, T + 300.0).unwrap();
        pass(&dir, &both(), None, T + 600.0).unwrap();
        let all = events(&dir);
        assert_eq!(all.len(), 3, "{all:?}");
        assert_eq!(all[2], json!({"event": "tell-failed", "t": T + 300.0, "kind": "blocking-overrun", "jobs": ["j1"], "to": "s-1", "error": "no open session named s-1"}));
    }
}
