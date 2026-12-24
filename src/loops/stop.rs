//! The Stop hook: keep a looped session working, or let it stop.

use super::{change, load, project_of, Loop, Loops, Rest};
use crate::core::config::Config;
use crate::core::record::ENDED;
use crate::core::state::all_jobs;
use crate::core::when;
use serde_json::{json, Value};
use std::path::Path;

/// A pass shorter than this did nothing; three in a row and the session is spinning.
const QUICK_S: f64 = 60.0;
const QUICK_MAX: u32 = 3;
/// States of a job whose end wakes the session.
const WAKES: [&str; 4] = ["starting", "waiting", "queued", "running"];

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
    let jobs = all_jobs(&cfg.state()).map_err(|e| e.to_string())?.jobs;
    let mine: Vec<_> = jobs.iter().filter(|j| j.str("session") == Some(session)).collect();
    // a rest still holds unless one of the session's jobs ended, or the user wrote, since it began
    let resting = match loops.rests.get(session) {
        Some(r) if !mine.iter().any(|j| ENDED.contains(&j.state()) && j.f64("ended").is_some_and(|e| e > r.at)) => {
            let path = input["transcript_path"].as_str().ok_or("the hook input has no transcript_path")?;
            !user_wrote_since(Path::new(path), r.at)?
        }
        _ => false,
    };
    let waits = mine.iter().any(|j| WAKES.contains(&j.state()));
    let block = change(cfg, |loops: &mut Loops| {
        let Loops { projects, rests } = loops;
        if !resting {
            rests.remove(session);
        }
        let l: &mut Loop = projects.get_mut(&project).ok_or("the loop was removed while the hook ran")?;
        if !l.active(now) {
            return Ok(None);
        }
        let s = l.sessions.entry(session.to_string()).or_default();
        let quick = if s.last_block.is_some_and(|t| now - t < QUICK_S) { s.quick + 1 } else { 0 };
        let done = resting || waits || l.used >= l.passes;
        if done || quick >= QUICK_MAX {
            if !done {
                rests.insert(session.to_string(), Rest { at: now, why: format!("spinning: {QUICK_MAX} passes in a row under {QUICK_S:.0} s") });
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
        "The loop is on for {project} until {until}, pass {used} of {passes}. Take the next step that best serves a measure of the project's objective, from its tree (`job step list --project {dir}`). \
         Ask decisions with the question selector; a stand-in answers. A planned step that serves the objective: `job loop approve STEP_ID --project {dir}`. \
         Park what only the user may decide with `job step ... --wait` and take other work. When nothing useful is left, run `job loop rest --why \"...\"`."
    );
    Ok(Some(json!({"decision": "block", "reason": reason})))
}
