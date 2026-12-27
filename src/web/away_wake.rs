//! The dashboard's part of `job away`: it renews the day's passes of the away loops and wakes their idle sessions, since a
//! session that used its passes or rested fires no hook any more.

use super::docs::routes::{idle_of, own_sessions};
use super::App;
use crate::core::state::append;
use crate::loops::away::{self, Woken};
use crate::loops::{self, web::start_message};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const NEW_DAY: &str = "a new away day: continue the next step inside the objective, or rest with the reason";
const PREFIX: &str = "Away loop (job away on):";
const EVERY_S: u64 = 60;
const TRIES: u8 = 3;

/// The server's call, at most once a minute. A failure is printed and tried again at the next.
pub fn maybe_tick(app: &Arc<App>, agents: &[Value], now: f64) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let at = now as u64;
    if at.saturating_sub(LAST.load(Ordering::Relaxed)) >= EVERY_S {
        LAST.store(at, Ordering::Relaxed);
        tick(app, agents, now);
    }
}

pub fn tick(app: &Arc<App>, agents: &[Value], now: f64) {
    if let Err(why) = run(app, agents, now) {
        eprintln!("job serve: the away tick failed: {why}");
    }
}

/// One line of the activity record, which the report lists.
fn wake_line(app: &App, project: &str, session: &str, now: f64, what: &str) {
    let line = json!({"time": now, "project": project, "session": session, "wake": what});
    if let Err(e) = append(&away::activity_file(&app.ctx.cfg), format!("{line}\n").as_bytes()) {
        eprintln!("job serve: a wake could not be recorded ({line}): {e}");
    }
}

fn failed(app: &App, project: &str, session: &str, now: f64, why: &str) {
    wake_line(app, project, session, now, &format!("failed: {why}"));
    let marked = loops::change(&app.ctx.cfg, |l| {
        if let Some(w) = l.away.as_mut().and_then(|s| s.woken.get_mut(session)) {
            w.failed += 1;
        }
        Ok(())
    });
    if let Err(e) = marked {
        eprintln!("job serve: the failed wake of {session} could not be marked: {e}");
    }
}

fn run(app: &Arc<App>, agents: &[Value], now: f64) -> Result<(), String> {
    let cfg = &app.ctx.cfg;
    away::end_due(cfg, now)?;
    let running = |s: &away::Span| !s.ended && now >= s.since && now < s.until;
    if !loops::load(cfg)?.away.as_ref().is_some_and(running) {
        return Ok(());
    }
    let today = away::day_of(now)?;
    loops::change(cfg, |l| {
        let Some(span) = &l.away else { return Ok(()) };
        for name in &span.switched {
            if let Some(x) = l.projects.get_mut(name).filter(|x| x.active(now) && x.day.as_ref().is_some_and(|d| *d != today)) {
                x.used = 0;
                x.day = Some(today.clone());
                x.sessions.values_mut().for_each(|s| s.quick = 0);
            }
        }
        Ok(())
    })?;
    let all = loops::load(cfg)?;
    let Some(span) = all.away.filter(running) else { return Ok(()) };
    for name in &span.switched {
        let Some(l) = all.projects.get(name).filter(|x| x.active(now) && x.day.is_some()) else { continue };
        // those the project's correspondence.md names, and those its hooks have seen
        let mut sessions = own_sessions(app, name, &l.dir);
        sessions.extend(l.sessions.keys().filter(|s| !sessions.contains(s)).cloned().collect::<Vec<_>>());
        for session in idle_of(agents, &sessions) {
            let before = span.woken.get(session);
            if before.is_some_and(|w| w.day == today && !(1..TRIES).contains(&w.failed)) {
                continue;
            }
            let message = if before.is_none() && today == away::day_of(span.since)? { start_message(name, &l.dir, l.until)? } else { NEW_DAY.to_string() };
            loops::change(cfg, |all| {
                all.rests.remove(session);
                if let Some(s) = all.projects.get_mut(name).and_then(|x| x.sessions.get_mut(session)) {
                    s.quick = 0;
                    s.last_block = None;
                }
                let failed = before.filter(|w| w.day == today).map_or(0, |w| w.failed); // fallback: a new day has no failure yet
                if let Some(s) = all.away.as_mut() {
                    s.woken.insert(session.clone(), Woken { day: today.clone(), failed });
                }
                Ok(())
            })?;
            let (done, project, sid) = (Arc::clone(app), name.clone(), session.clone());
            let on_done: super::nudge::OnDone = Box::new(move |_, fails| match fails.first() {
                Some(f) => failed(&done, &project, &sid, now, &f["why"].to_string()),
                None => wake_line(&done, &project, &sid, now, "sent"),
            });
            let (code, said) = super::nudge::say_request_with(app, agents, Some(&json!(session)), Some(&json!(message)), now, PREFIX, "chat", Some(on_done));
            if code != 200 {
                failed(app, name, session, now, &said["why"].to_string());
            }
        }
    }
    Ok(())
}
