//! The dashboard's part of `job away`: it renews the day's passes of the away loops and wakes their idle sessions, since a
//! session that used its passes or rested fires no hook any more.

use super::docs::routes::{idle_of, own_sessions};
use super::App;
use crate::core::state::append;
use crate::core::record::{lane_of, Lane};
use crate::core::state::all_jobs;
use crate::loops::away::{self, running, Sent, Woken};
use crate::loops::{self, web::start_message};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const NEW_DAY: &str = "a new away day: continue the next step inside the objective, or rest with the reason";
/// Ends every wake message.
const LIMITS: &str = "; nothing outward (no email, post, push to others, merge, deletion): park those";
const PREFIX: &str = "Away loop (job away on):";
const EVERY_S: u64 = 60;
const TRIES: u8 = 3;
/// The wait after the first and after the second failed send of a day, in seconds.
const WAITS: [f64; 2] = [60.0, 300.0];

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

/// Change the session's record of today; a failure is printed.
fn mark(app: &App, session: &str, change: impl FnOnce(&mut Woken)) {
    let marked = loops::change(&app.ctx.cfg, |l| {
        if let Some(w) = l.away.as_mut().and_then(|s| s.woken.get_mut(session)) {
            change(w);
        }
        Ok(())
    });
    if let Err(e) = marked {
        eprintln!("job serve: the wake of {session} could not be marked: {e}");
    }
}

fn done_sending(app: &App, session: &str) {
    app.away_sending.lock().expect("no holder panics").remove(session);
}

fn failed(app: &App, project: &str, session: &str, now: f64, why: &str) {
    wake_line(app, project, session, now, &format!("failed: {why}"));
    let mut tries = 0;
    mark(app, session, |w| {
        w.state = Sent::Failed;
        w.at = now;
        tries = w.tries;
    });
    if tries >= TRIES {
        wake_line(app, project, session, now, &format!("gave up for today after {tries} failed sends"));
    }
    done_sending(app, session);
}

fn run(app: &Arc<App>, agents: &[Value], now: f64) -> Result<(), String> {
    let cfg = &app.ctx.cfg;
    away::end_due(cfg, now)?;
    let running = |s: &away::Span| running(s, now);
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
    // a session with a job of its own running or queued is woken by that job's end
    let scan = all_jobs(&app.ctx.state).map_err(|e| e.to_string())?;
    let busy: Vec<&str> = scan.jobs.iter().filter(|j| matches!(lane_of(j.state()), Some(Lane::Running | Lane::Queued))).filter_map(|j| j.str("session")).collect();
    let retired = |s: &str| agents.iter().any(|a| a["id"] == s && a["name"].as_str().is_some_and(crate::agents::title::is_retired));
    for name in &span.switched {
        let Some(l) = all.projects.get(name).filter(|x| x.active(now) && x.day.is_some()) else { continue };
        // those the project's correspondence.md names, and those its hooks have seen
        let mut sessions = own_sessions(app, name, &l.dir);
        sessions.extend(l.sessions.keys().filter(|s| !sessions.contains(s)).cloned().collect::<Vec<_>>());
        for session in idle_of(agents, &sessions) {
            let user_waits = all.rests.get(session).is_some_and(|r| r.user && r.at >= l.since);
            if user_waits || busy.contains(&session.as_str()) || retired(session) || app.away_sending.lock().expect("no holder panics").contains(session) {
                continue;
            }
            let before = span.woken.get(session).filter(|w| w.day == today);
            let tries = match before {
                None => 1,
                // queued with no send in flight: the server restarted, and the same try is made again
                Some(w) if w.state == Sent::Queued => w.tries,
                Some(w) if w.state == Sent::Failed && w.tries < TRIES && now - w.at >= WAITS[usize::from(w.tries.saturating_sub(1))] => w.tries + 1,
                Some(_) => continue,
            };
            let first = if today == away::day_of(span.since)? { start_message(name, &l.dir, l.until)? } else { NEW_DAY.to_string() };
            let message = format!("{first}{LIMITS}");
            loops::change(cfg, |all| {
                all.rests.remove(session);
                if let Some(s) = all.projects.get_mut(name).and_then(|x| x.sessions.get_mut(session)) {
                    s.quick = 0;
                    s.last_block = None;
                }
                if let Some(s) = all.away.as_mut() {
                    s.woken.insert(session.clone(), Woken { day: today.clone(), tries, state: Sent::Queued, at: now });
                }
                Ok(())
            })?;
            wake_line(app, name, session, now, "queued");
            app.away_sending.lock().expect("no holder panics").insert(session.clone());
            let (done, project, sid) = (Arc::clone(app), name.clone(), session.clone());
            let on_done: super::nudge::OnDone = Box::new(move |_, fails| match fails.first() {
                Some(f) => failed(&done, &project, &sid, now, &f["why"].to_string()),
                None => {
                    wake_line(&done, &project, &sid, now, "sent");
                    mark(&done, &sid, |w| w.state = Sent::Sent);
                    done_sending(&done, &sid);
                }
            });
            let (code, said) = super::nudge::say_request_with(app, agents, Some(&json!(session)), Some(&json!(message)), now, PREFIX, "chat", Some(on_done));
            if code != 200 {
                failed(app, name, session, now, &said["why"].to_string());
            }
        }
    }
    Ok(())
}
