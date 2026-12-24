//! `job tell` on the server side: one request file per message in `state/tell/<id>.json`, `{"id","t","from","to","text","state"}`
//! with `state` queued -> sending -> sent | failed (`why`). The CLI (`cli::tell`) writes it queued; a thread of the dashboard
//! claims it, finds the open session `to` names, and delivers: a local-model session through its inbox (`agents::provider`), a
//! Claude session through one guarded delivery run (`nudge::send_tell`). Finished requests are removed after 7 days.

use super::nudge::{self, Side};
use super::App;
use crate::agents::provider;
use crate::core::state::{is_shadow, remove_file, write_atomic, Mode};
use crate::core::when;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const PASS_S: f64 = 2.0;
const KEEP_S: f64 = 7.0 * 86400.0;
/// At most this many tells per sender in [`RATE_WINDOW_S`]: two agents cannot answer each other without end.
const RATE_MAX: usize = 20;
const RATE_WINDOW_S: f64 = 600.0;
const FROM_MAX: usize = 200;

/// The folder of the requests.
pub fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("tell")
}

/// Why this sender and text may not be sent, if they may not.
pub fn refusal(from: &str, text: &str) -> Option<String> {
    if from.trim().is_empty() || from.chars().any(char::is_control) || from.chars().count() > FROM_MAX {
        return Some(format!("the sender name must be 1 to {FROM_MAX} characters on one line"));
    }
    if from == provider::DASHBOARD {
        return Some(format!("`{from}` is the dashboard's own sender name"));
    }
    // the same limits as every other message of the dashboard; the sender goes into the same delivery prompt
    nudge::bad_text(text).or_else(|| nudge::bad_text(from)).map(|(_, v)| v["why"].as_str().expect("a refusal has a reason").to_string())
}

fn save(path: &Path, rec: &Value) -> Result<(), String> {
    write_atomic(path, rec.to_string().as_bytes(), Mode::Default).map_err(|e| e.to_string())
}

fn finish(path: &Path, rec: &mut Value, failure: Option<String>, now: f64) -> Result<(), String> {
    rec["state"] = json!(if failure.is_none() { "sent" } else { "failed" });
    if let Some(why) = failure {
        rec["why"] = json!(why);
    }
    rec["done_t"] = json!(now);
    save(path, rec)
}

/// Every request in the folder. A file that is no request is set aside as `.bad`, with a line saying why.
fn requests(state_dir: &Path) -> Result<Vec<(PathBuf, Value)>, String> {
    let d = dir(state_dir);
    let entries = match std::fs::read_dir(&d) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("cannot read {}: {e}", d.display())),
    };
    let mut out = vec![];
    for entry in entries {
        let p = entry.map_err(|e| format!("cannot read {}: {e}", d.display()))?.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue; // a file being written, or one set aside
        }
        let text = std::fs::read_to_string(&p).map_err(|e| format!("cannot read {}: {e}", p.display()))?;
        match serde_json::from_str::<Value>(&text) {
            Ok(v) if ["from", "to", "text", "state"].iter().all(|k| v[*k].is_string()) && v["t"].is_number() => out.push((p, v)),
            got => {
                let why = got.err().map_or_else(|| "fields are missing".to_string(), |e| e.to_string()); // fallback: valid JSON has no parse error to name
                let bad = p.with_extension("bad");
                std::fs::rename(&p, &bad).map_err(|e| format!("cannot set aside {}: {e}", p.display()))?;
                eprintln!("job serve: tell: {} is not a request ({why}); set aside as {}", p.display(), bad.display());
            }
        }
    }
    out.sort_by(|a, b| a.1["t"].as_f64().unwrap_or(0.0).total_cmp(&b.1["t"].as_f64().unwrap_or(0.0))); // fallback: `t` was checked to be a number above
    Ok(out)
}

/// A request a stopped server left `sending` is failed: whether it arrived is not known, so it is not sent again. Once, at start.
pub fn recover(app: &App, now: f64) -> Result<(), String> {
    if is_shadow() {
        return Ok(());
    }
    for (p, mut rec) in requests(app.ctx.state.dir())? {
        if rec["state"] == "sending" {
            finish(&p, &mut rec, Some("the dashboard stopped while it sent; it may or may not have arrived".into()), now)?;
        }
    }
    Ok(())
}

struct Session<'a> {
    id: &'a str,
    name: &'a str,
    side: Side,
}

/// The one open session `to` names: its exact title, else its session id (also in the `session-1a2b3c4d` form a Claude session
/// sends under by default), else the only title that begins with it (any case).
fn resolve<'a>(agents: &'a [Value], to: &str) -> Result<Session<'a>, String> {
    let closed = |a: &Value| a.get("closed").is_some_and(|c| !matches!(c, Value::Null | Value::Bool(false)));
    let open: Vec<Session> = agents
        .iter()
        .filter(|a| !closed(a))
        .filter_map(|a| {
            let id = a["id"].as_str().filter(|i| !i.is_empty())?;
            let name = a["name"].as_str().filter(|n| !n.is_empty())?;
            Some(Session { id, name, side: if a["host"] == "wsl" { Side::Wsl } else { Side::Windows } })
        })
        .collect();
    let want = to.to_lowercase();
    let short = to.strip_prefix("session-").filter(|s| s.len() == 8);
    let pick = |f: &dyn Fn(&Session) -> bool| open.iter().enumerate().filter(|(_, s)| f(s)).map(|(i, _)| i).collect::<Vec<_>>();
    let mut hit = pick(&|s| s.name == to);
    if hit.is_empty() {
        hit = pick(&|s| s.id == to || short.is_some_and(|p| s.id.starts_with(p)));
    }
    if hit.is_empty() && !want.is_empty() {
        hit = pick(&|s| s.name.to_lowercase().starts_with(&want));
    }
    let names = |i: &mut dyn Iterator<Item = &Session>| i.take(10).map(|s| s.name).collect::<Vec<_>>().join(", ");
    match hit[..] {
        [i] => {
            let name = open[i].name;
            if open.iter().filter(|s| s.name == name).count() > 1 {
                return Err(format!("two open sessions are titled {name}"));
            }
            Ok(open.into_iter().nth(i).expect("an index of the list"))
        }
        [] => {
            let near: Vec<&Session> = open.iter().filter(|s| !want.is_empty() && s.name.to_lowercase().contains(&want)).collect();
            let list = if near.is_empty() { names(&mut open.iter()) } else { names(&mut near.into_iter()) };
            Err(format!("no open session is named {to}; open: {list}"))
        }
        _ => Err(format!("several open sessions match {to}: {}", names(&mut hit.iter().map(|i| &open[*i])))),
    }
}

/// One look at the folder: old requests removed, every queued one claimed and delivered (a Claude session's in the background).
pub fn pass(app: &Arc<App>, now: f64) -> Result<(), String> {
    if is_shadow() {
        return Ok(()); // sends nothing: requests stay queued
    }
    let state = app.ctx.state.dir();
    let all = requests(state)?;
    let mut recent: Vec<String> = vec![]; // the senders of the accepted tells inside the rate window
    let mut queued = vec![];
    for (p, rec) in all {
        if rec["done_t"].as_f64().is_some_and(|t| now - t > KEEP_S) {
            remove_file(&p).map_err(|e| e.to_string())?;
            continue;
        }
        if rec["limited"] != true && rec["claimed_t"].as_f64().is_some_and(|t| now - t < RATE_WINDOW_S) {
            recent.push(rec["from"].as_str().expect("checked by requests").to_string());
        }
        if rec["state"] == "queued" {
            queued.push((p, rec));
        }
    }
    if queued.is_empty() {
        return Ok(());
    }
    // before the first sample the sessions are unknown, not absent: the requests wait
    if app.latest().is_none() {
        return Ok(());
    }
    let agents = nudge::agents_of(app)?;
    let home = provider::local_home(state);
    for (path, mut rec) in queued {
        let field = |k: &str| rec[k].as_str().expect("checked by requests").to_string();
        let (from, to, text) = (field("from"), field("to"), field("text"));
        rec["state"] = json!("sending");
        rec["claimed_t"] = json!(now);
        if recent.iter().filter(|f| **f == from).count() >= RATE_MAX {
            rec["limited"] = json!(true);
            finish(&path, &mut rec, Some(format!("too many messages from {from} in 10 minutes")), now)?;
            continue;
        }
        recent.push(from.clone());
        save(&path, &rec)?;
        if let Some(why) = refusal(&from, &text) {
            finish(&path, &mut rec, Some(why), now)?;
            continue;
        }
        let s = match resolve(&agents, &to) {
            Ok(s) => s,
            Err(why) => {
                finish(&path, &mut rec, Some(why), now)?;
                continue;
            }
        };
        rec["title"] = json!(s.name);
        if provider::is_local(&home, s.id) {
            let failure = provider::deliver(&home, s.id, &from, &text, now).err().map(|e| e.to_string());
            finish(&path, &mut rec, failure, now)?;
        } else if s.name.contains('|') {
            finish(&path, &mut rec, Some("its title has a | sign, which the delivery cannot carry".into()), now)?;
        } else {
            save(&path, &rec)?;
            nudge::send_tell(app, s.name, s.side, provider::from_agent(&from, &text), Box::new(move |_, failed| {
                // fallback: a failed entry with no reason text still reads as failed
                let failure = failed.first().map(|f| f["why"].as_str().unwrap_or("not delivered").to_string());
                if let Err(e) = finish(&path, &mut rec, failure, when::now()) {
                    eprintln!("job serve: tell: the outcome could not be stored: {e}");
                }
            }));
        }
    }
    Ok(())
}

/// The dashboard's thread: [`recover`] once, then [`pass`] every 2 s.
pub fn start(app: &Arc<App>) -> Result<(), String> {
    let app = Arc::clone(app);
    std::thread::Builder::new()
        .name("tell".into())
        .spawn(move || {
            if let Err(e) = recover(&app, when::now()) {
                eprintln!("job serve: tell: {e}");
            }
            loop {
                if let Err(e) = pass(&app, when::now()) {
                    eprintln!("job serve: tell: {e}");
                }
                std::thread::sleep(Duration::from_secs_f64(PASS_S));
            }
        })
        .map(|_| ())
        .map_err(|e| format!("cannot start the tell thread: {e}"))
}
