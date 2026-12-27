//! The Stop hook: keep a looped session working, or let it stop.

use super::{change, load, project_of, Loop, Loops, Rest, Wait};
use crate::core::config::Config;
use crate::core::record::{lane_of, Lane, ENDED};
use crate::core::state::all_jobs;
use crate::core::when;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// A pass shorter than this did nothing; three in a row and the session is spinning.
const QUICK_S: f64 = 60.0;
const QUICK_MAX: u32 = 3;
/// True when the transcript holds a message the user typed after `after`.
fn user_wrote_since(transcript: &Path, after: f64) -> Result<bool, String> {
    let raw = std::fs::read(transcript).map_err(|e| format!("cannot read the transcript {}: {e}", transcript.display()))?;
    for line in String::from_utf8_lossy(&raw).lines().filter(|l| l.contains("\"human\"")) {
        // fallback: the last line of a transcript being written may be half there, and is no message yet
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let typed = v["type"] == "user" && v["origin"]["kind"] == "human" && v["isMeta"] != true && v["isCompactSummary"] != true;
        let queued = v["type"] == "attachment" && v["attachment"]["type"] == "queued_command" && v["attachment"]["origin"]["kind"] == "human";
        if typed || queued {
            let t = v["timestamp"].as_str().ok_or("a user message in the transcript has no timestamp")?;
            let t: jiff::Timestamp = t.parse().map_err(|e| format!("bad timestamp {t:?} in the transcript: {e}"))?;
            if t.as_millisecond() as f64 / 1000.0 > after {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The background tasks of the hook input: `(running, not running)` ids with what each is.
fn tasks(input: &Value) -> (Vec<(String, String)>, BTreeSet<String>) {
    let (mut running, mut ended) = (vec![], BTreeSet::new());
    // fallback: an input with no background_tasks list has no background task
    for t in input["background_tasks"].as_array().into_iter().flatten() {
        let id = text(&t["id"]);
        if matches!(t["status"].as_str(), Some("running" | "pending")) {
            running.push((id.clone(), format!("background {id} ({} {})", text(&t["type"]), text(&t["description"]))));
        } else {
            ended.insert(id);
        }
    }
    (running, ended)
}

fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from) // fallback: a value that is no text shows in its JSON form
}

/// The hook's answer: `Some` blocks the stop (one pass counted), `None` lets the session stop.
pub fn stop(cfg: &Config, home: &Path, input: &Value) -> Result<Option<Value>, String> {
    let now = when::now();
    let Some(session) = input["session_id"].as_str() else { return Err("the hook input has no session_id".into()) };
    let Some(cwd) = input["cwd"].as_str() else { return Err("the hook input has no cwd".into()) };
    let loops = load(cfg)?;
    let Some(project) = project_of(cfg, home, &loops, session, Path::new(cwd), now)? else { return Ok(None) };
    // an overrule reaches the session before anything can let it stop; telling it counts no pass
    if let Some(told) = super::web::take_overrules(cfg, &project, session)? {
        return Ok(Some(json!({"decision": "block", "reason": told})));
    }
    let since = loops.projects[&project].since;
    let jobs = all_jobs(&cfg.state()).map_err(|e| e.to_string())?.jobs;
    let mine: Vec<_> = jobs.iter().filter(|j| j.str("session") == Some(session)).collect();
    let (running, listed_ended) = tasks(input);
    let seen = loops.projects[&project].sessions.get(session);
    // a task ended since the last stop: it ran then and does not now, or it is listed as ended for the first time
    let task_ended = seen.is_some_and(|s| s.running.iter().any(|id| !running.iter().any(|(r, _)| r == id)))
        || listed_ended.iter().any(|id| !seen.is_some_and(|s| s.ended.contains(id)));
    // a rest holds unless it is from before this loop, one of the session's jobs ended, or the user wrote, since it began
    let resting = match loops.rests.get(session) {
        Some(r) if r.at >= since && !(r.spinning && task_ended) && !mine.iter().any(|j| ENDED.contains(&j.state()) && j.f64("ended").is_some_and(|e| e > r.at)) => {
            let path = input["transcript_path"].as_str().ok_or("the hook input has no transcript_path")?;
            !user_wrote_since(Path::new(path), r.at)?
        }
        _ => false,
    };
    // the end of a running or queued job wakes the session (a paused one ends only once someone resumes it)
    let mut waits: Vec<String> = mine.iter().filter(|j| matches!(lane_of(j.state()), Some(Lane::Running | Lane::Queued))).map(|j| format!("job {}", j.id())).collect();
    waits.extend(running.iter().map(|(_, what)| what.clone()));
    let crons = input["session_crons"].as_array().into_iter().flatten(); // fallback: an input with no session_crons list has none
    waits.extend(crons.map(|c| format!("cron {} ({})", text(&c["id"]), text(&c["schedule"]))));
    let block = change(cfg, |loops: &mut Loops| {
        let Loops { projects, rests, .. } = loops;
        if !resting {
            rests.remove(session);
        }
        let l: &mut Loop = projects.get_mut(&project).ok_or("the loop was removed while the hook ran")?;
        if !l.active(now) {
            return Ok(None);
        }
        if l.day.is_some() {
            l.used = l.used_now(now)?;
            l.day = Some(super::away::day_of(now)?);
        }
        let s = l.sessions.entry(session.to_string()).or_default();
        s.running = running.iter().map(|(id, _)| id.clone()).collect();
        s.ended.extend(listed_ended);
        let old = std::mem::take(&mut s.waits);
        s.waits = waits.into_iter().map(|what| Wait { since: old.iter().find(|w| w.what == what).map_or(now, |w| w.since), what }).collect(); // fallback: a wait seen for the first time starts now
        let waiting = !s.waits.is_empty();
        let quick = if s.last_block.is_some_and(|t| now - t < QUICK_S) { s.quick + 1 } else { 0 };
        let done = resting || waiting || l.used >= l.passes;
        if done || quick >= QUICK_MAX {
            if !done {
                rests.insert(session.to_string(), Rest { at: now, why: format!("spinning: {QUICK_MAX} passes in a row under {QUICK_S:.0} s"), spinning: true, user: false });
            }
            s.last_block = None;
            s.quick = 0;
            return Ok(None);
        }
        s.quick = quick;
        s.last_block = Some(now);
        s.passes += 1;
        l.used += 1;
        Ok(Some((l.until, l.used, l.passes, l.dir.clone())))
    })?;
    let Some((until, used, passes, dir)) = block else { return Ok(None) };
    let until = when::format_in(until, &when::local_zone(), "%a %H:%M").map_err(|e| e.to_string())?;
    let dir = dir.display();
    let reason = format!(
        "Loop on for {project} until {until}, pass {used} of {passes}. If the user's last message says stop or wait, run `job loop rest --user-said --why \"...\"`. \
         Else take the next step that best serves a measure of the objective (`job step list --project {dir}`). Ask decisions with the question selector; a stand-in answers. \
         Approve a planned step with `job loop approve STEP_ID`. Park what only the user may decide (`job step ... --wait`) and take other work. End servers you no longer need. \
         When nothing useful is left: commit, push to your own remote, rewrite your Now: line, then `job loop rest`."
    );
    Ok(Some(json!({"decision": "block", "reason": reason})))
}
