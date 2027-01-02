//! The queue watch's pass (`run::queuewatch` judges): each finding is raised once per episode, as one line of
//! `state/queue_watch_events.jsonl` and one message by the `job tell` path. An episode ends once its condition has been
//! false for [`CLEAR_AFTER`] ([`MACHINE_CLEAR_AFTER`] for the queue and the machine).

use super::tell::queue;
use crate::core::config::Config;
use crate::core::record::JobRecord;
use crate::core::state::{append, write_atomic, Mode};
use super::App;
use std::sync::Arc;
use crate::run::exec::SENDER;
use crate::run::platform::budget_here;
use crate::run::queuewatch::{judge, Check, Figures, Finding, Kind, Limits, To};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const EVENTS_FILE: &str = "queue_watch_events.jsonl";
/// A finding about one job that was false this long is over: its next truth is a new episode.
pub const CLEAR_AFTER: Duration = Duration::from_secs(10 * 60);
/// A stalled queue and an idle machine are false as soon as one job starts, and true again at the next gap: they are over
/// only after this long.
pub const MACHINE_CLEAR_AFTER: Duration = Duration::from_secs(60 * 60);

/// How long a condition of this kind has to be false for its episode to end.
fn clear_after(kind: Kind) -> Duration {
    match kind {
        Kind::QueueStalled | Kind::IdleWithWaiters => MACHINE_CLEAR_AFTER,
        Kind::BlockingOverrun | Kind::SlotHeldLong => CLEAR_AFTER,
    }
}

const EPISODES_FILE: &str = "queue_watch.json";

/// A message queued and not yet known to be delivered.
#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    to: String,
    path: PathBuf,
}

/// A finding that was raised and has not been over for [`clear_after`] its kind.
#[derive(Debug, Serialize, Deserialize)]
struct Episode {
    kind: Kind,
    jobs: Vec<String>,
    last_true: f64,
    pending: Vec<Pending>,
    /// A message of this episode was queued.
    told: bool,
}

/// A stalled queue and an idle machine are two readings of one trouble: one message to the watcher tells of both.
fn of_the_machine(kind: Kind) -> bool {
    match kind {
        Kind::QueueStalled | Kind::IdleWithWaiters => true,
        Kind::BlockingOverrun | Kind::SlotHeldLong => false,
    }
}

/// Whom a message was for, and why it could not be queued, if it could not.
#[derive(Debug, Serialize)]
struct Told {
    to: String,
    error: Option<String>,
}

/// One line of [`EVENTS_FILE`].
#[derive(Serialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
enum Event<'a> {
    Raised { t: f64, kind: Kind, jobs: &'a [String], figures: &'a Figures, told: &'a [Told] },
    /// The dashboard could not deliver a message that was queued.
    TellFailed { t: f64, kind: Kind, jobs: &'a [String], to: &'a str, error: &'a str },
}

fn record(state_dir: &Path, event: &Event) -> Result<(), String> {
    let mut line = serde_json::to_string(event).map_err(|e| e.to_string())?;
    line.push('\n');
    append(&state_dir.join(EVENTS_FILE), line.as_bytes()).map_err(|e| e.to_string())
}

fn load(path: &Path) -> Result<BTreeMap<String, Episode>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}; remove it to start the watch's episodes afresh", path.display()))
}

/// Queues the finding's message and says whom it is for.
fn tell(state_dir: &Path, f: &Finding, tell_to: Option<&str>) -> (Vec<Told>, Vec<Pending>) {
    let to = match &f.to {
        To::Owner(Some(session)) => session.as_str(),
        To::Owner(None) => {
            let why = "the job's record names no session";
            crate::core::fallback::used("queue watch tell", format!("{}: {why}", f.key), "the event alone");
            return (vec![Told { to: String::new(), error: Some(why.into()) }], vec![]);
        }
        To::Watcher => match tell_to {
            Some(name) => name,
            None => return (vec![], vec![]), // no `queue_watch_tell`: the event alone, as documented
        },
    };
    match queue(state_dir, SENDER, to, &f.text) {
        Ok((_, path)) => (vec![Told { to: to.into(), error: None }], vec![Pending { to: to.into(), path }]),
        Err(why) => {
            crate::core::fallback::used("queue watch tell", format!("{to}: {why}"), "the event alone, with the error");
            (vec![Told { to: to.into(), error: Some(why) }], vec![])
        }
    }
}

/// Records each queued message the dashboard has since failed to deliver, and forgets those whose fate is known.
fn follow(state_dir: &Path, e: &mut Episode, now: f64) -> Result<(), String> {
    let mut still = vec![];
    for p in std::mem::take(&mut e.pending) {
        let text = match std::fs::read_to_string(&p.path) {
            Ok(t) => t,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue, // the dashboard removes old requests
            Err(err) => return Err(format!("cannot read {}: {err}", p.path.display())),
        };
        let r: Value = serde_json::from_str(&text).map_err(|err| format!("{}: {err}", p.path.display()))?;
        match r["state"].as_str() {
            Some("sent") => {}
            Some("failed") => {
                let why = r["why"].as_str().unwrap_or("no reason was recorded"); // fallback: a failure with no reason says so
                crate::core::fallback::used("queue watch tell", format!("{}: {why}", p.to), "the event alone, with the error");
                record(state_dir, &Event::TellFailed { t: now, kind: e.kind, jobs: &e.jobs, to: &p.to, error: why })?;
            }
            _ => still.push(p),
        }
    }
    e.pending = still;
    Ok(())
}

/// The verdict now on the records `jobs`, with this machine's limits.
pub fn look(cfg: &Config, jobs: &[&JobRecord], now: f64) -> crate::core::Result<[Check; 4]> {
    let limits = Limits { mem_cap: cfg.mem_cap()?, cores: budget_here(cfg.reserve_threads, cfg.host_reserve)? };
    judge(jobs, limits, now)
}

/// The dashboard's timer: one look at the server's records, and what is new raised and told.
pub fn timer(app: &App) -> Result<String, String> {
    let scan = app.records().map_err(|e| e.to_string())?;
    let now = crate::core::when::now();
    let checks = look(&app.ctx.cfg, &scan.jobs.iter().map(Arc::as_ref).collect::<Vec<_>>(), now).map_err(|e| e.to_string())?;
    pass(app.ctx.state.dir(), &checks, app.ctx.cfg.queue_watch_tell.as_deref(), now)
}

/// One look: raise what is new. Returns a line for the log.
pub fn pass(state_dir: &Path, checks: &[Check], tell_to: Option<&str>, now: f64) -> Result<String, String> {
    let path = state_dir.join(EPISODES_FILE);
    let mut episodes = load(&path)?;
    for e in episodes.values_mut() {
        follow(state_dir, e, now)?;
    }
    let mut raised = vec![];
    for f in checks.iter().flat_map(|c| &c.findings) {
        if let Some(e) = episodes.get_mut(&f.key) {
            e.last_true = now;
            continue;
        }
        // the second reading of a trouble already told of is recorded, told to nobody
        let heard = of_the_machine(f.kind) && episodes.values().any(|e| e.told && of_the_machine(e.kind));
        let (told, pending) = if heard { (vec![], vec![]) } else { tell(state_dir, f, tell_to) };
        record(state_dir, &Event::Raised { t: now, kind: f.kind, jobs: &f.jobs, figures: &f.figures, told: &told })?;
        let queued = !pending.is_empty();
        episodes.insert(f.key.clone(), Episode { kind: f.kind, jobs: f.jobs.clone(), last_true: now, pending, told: queued });
        raised.push(f.key.as_str());
    }
    episodes.retain(|_, e| now - e.last_true < clear_after(e.kind).as_secs_f64());
    let text = serde_json::to_string(&episodes).map_err(|e| e.to_string())?;
    write_atomic(&path, text.as_bytes(), Mode::Default).map_err(|e| e.to_string())?;
    let new = if raised.is_empty() { "nothing new".to_string() } else { format!("raised {}", raised.join(", ")) };
    Ok(format!("{new}; {} open", episodes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use serde_json::json;

    const T: f64 = 1_798_880_421.0;

    fn check(kind: Kind, findings: Vec<Finding>) -> Check {
        Check { kind, measured: String::new(), findings }
    }

    fn finding(kind: Kind, key: &str, to: To, text: &str) -> Finding {
        Finding { key: key.into(), kind, jobs: vec!["j1".into()], figures: Figures::Overrun { eta_s: 60.0, ran_s: 180.0, blocked: 2, more: 0 }, to, text: text.into() }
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
        assert_eq!(all[1], json!({"event": "raised", "t": T, "kind": "blocking-overrun", "jobs": ["j1"], "figures": {"eta_s": 60.0, "ran_s": 180.0, "blocked": 2, "more": 0}, "told": [{"to": "s-1", "error": null}]}));
    }

    #[test]
    fn a_stalled_queue_and_an_idle_machine_are_one_message() {
        let dir = scratch("qwatch_machine");
        let one = |kind: Kind, key: &str| check(kind, vec![finding(kind, key, To::Watcher, key)]);
        let idle = one(Kind::IdleWithWaiters, "idle");
        pass(&dir, std::slice::from_ref(&idle), Some("C"), T).unwrap();
        pass(&dir, &[one(Kind::QueueStalled, "stalled"), idle], Some("C"), T + 900.0).unwrap();
        assert_eq!(sent(&dir).len(), 1);
        let all = events(&dir);
        assert_eq!((all.len(), &all[1]["kind"], &all[1]["told"]), (2, &json!("queue-stalled"), &json!([])));
    }

    #[test]
    fn with_no_watcher_only_owners_are_told() {
        let dir = scratch("qwatch_owner");
        pass(&dir, &both(), None, T).unwrap();
        assert_eq!(sent(&dir).len(), 1);
        assert_eq!(events(&dir)[0]["told"], json!([]));
    }

    /// Raised at T; false at each of `off`; true again at `again`: the events then written.
    fn episodes_after(name: &str, kind: Kind, off: &[f64], again: f64) -> usize {
        let dir = scratch(name);
        let on = |text: &str| vec![check(kind, vec![finding(kind, "k", To::Watcher, text)])];
        pass(&dir, &on("first"), Some("C"), T).unwrap();
        for at in off {
            pass(&dir, &[check(kind, vec![])], Some("C"), T + at).unwrap();
        }
        pass(&dir, &on("second"), Some("C"), T + again).unwrap();
        events(&dir).len()
    }

    #[test]
    fn a_stalled_or_idle_episode_ends_after_an_hour_false() {
        for (name, kind) in [("qwatch_clear_stalled", Kind::QueueStalled), ("qwatch_clear_idle", Kind::IdleWithWaiters)] {
            assert_eq!(episodes_after(name, kind, &[300.0, 3300.0], 3540.0), 1, "{kind:?}: false for under 60 min is the same episode");
            assert_eq!(episodes_after(name, kind, &[300.0, 3600.0], 3900.0), 2, "{kind:?}: false for 60 min ends it");
        }
    }

    #[test]
    fn an_overrun_or_slot_episode_ends_after_ten_minutes_false() {
        for (name, kind) in [("qwatch_clear_overrun", Kind::BlockingOverrun), ("qwatch_clear_slot", Kind::SlotHeldLong)] {
            assert_eq!(episodes_after(name, kind, &[300.0], 540.0), 1, "{kind:?}");
            assert_eq!(episodes_after(name, kind, &[300.0, 600.0], 900.0), 2, "{kind:?}");
        }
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
