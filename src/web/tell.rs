//! `job tell`: one request file per message in `state/tell/<id>.json`, `{"id","t","from","to","text","state"}`
//! with `state` queued -> sending -> sent | failed (`why`). A sender (`cli::tell`, a local agent's `SendMessage`) writes it with
//! [`queue`] and reads its fate with [`outcome`]; a thread of the dashboard
//! claims it, finds the open session `to` names, and delivers: a local-model session through its inbox (`agents::provider`), a
//! Claude session through one guarded delivery run (`nudge::send_tell`). Finished requests are removed after 7 days, queued ones
//! expire after 30 minutes. The folder is a file of this account: a process of the same user can forge a request (out of scope).

use super::nudge::{self, Side};
use super::{connector, App};
use crate::agents::provider;
use crate::core::state::{create_dir_all, is_shadow, remove_file, write_atomic, Mode};
use crate::core::{random, when};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASS_S: f64 = 2.0;
const KEEP_S: f64 = 7.0 * 86400.0;
/// The limits in [`RATE_WINDOW_S`], per sender, per receiving session and for all tells: agents cannot answer each other without end.
const SENDER_MAX: usize = 20;
const RECEIVER_MAX: usize = 20;
const ALL_MAX: usize = 60;
/// Also how long the same message to the same name is not sent again.
const RATE_WINDOW_S: f64 = 600.0;
const EXPIRE_S: f64 = 1800.0;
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
    if from.contains(['"', '<', '>']) || from.split(|c: char| !c.is_alphanumeric()).any(|w| w.eq_ignore_ascii_case("user")) {
        return Some("the sender name may not hold \", < or > signs, or the word \"user\"".into());
    }
    if connector::has_mark(from) || connector::has_mark(text) {
        return Some("neither the text nor the sender name may repeat the dashboard's own relay or chat mark".into());
    }
    // the same limits as every other message of the dashboard; the sender goes into the same delivery prompt
    nudge::bad_text(text).or_else(|| nudge::bad_text(from)).map(|(_, v)| v["why"].as_str().expect("a refusal has a reason").to_string())
}

/// How long a sender waits for the outcome, unless `JOB_TELL_WAIT_S` says otherwise.
const WAIT_S: u64 = 180;

/// How long this process's senders wait for an outcome.
pub fn wait() -> Result<Duration, String> {
    let s = match crate::core::config::real_env("JOB_TELL_WAIT_S") {
        Some(v) => v.parse::<u64>().map_err(|e| format!("JOB_TELL_WAIT_S={v}: {e}"))?,
        None => WAIT_S,
    };
    Ok(Duration::from_secs(s))
}

/// Queues one message for the dashboard, or says why it may not be sent. Returns the request's id and file.
pub fn queue(state_dir: &Path, from: &str, to: &str, text: &str) -> Result<(String, PathBuf), String> {
    if let Some(why) = refusal(from, text) {
        return Err(why);
    }
    let mut b = [0u8; 6];
    random::fill(&mut b).map_err(|e| format!("cannot read random bytes: {e}"))?;
    let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let d = dir(state_dir);
    create_dir_all(&d).map_err(|e| e.to_string())?;
    let path = d.join(format!("{id}.json"));
    save(&path, &json!({"id": id, "t": when::now(), "from": from, "to": to, "text": text, "state": "queued"}))?;
    Ok((id, path))
}

/// What became of a queued message by the end of the wait.
pub enum Outcome {
    /// Delivered; the receiver's title, if the server wrote one.
    Sent(Option<String>),
    /// Not delivered, with the reason.
    Failed(String),
    /// Not known yet; the line says whether it is still queued or being sent, and where the outcome will be.
    Pending(String),
}

/// Waits up to `wait` for the request at `path` to be sent or failed.
pub fn outcome(path: &Path, wait: Duration) -> Result<Outcome, String> {
    let t0 = Instant::now();
    loop {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let r: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        match r["state"].as_str() {
            Some("sent") => return Ok(Outcome::Sent(r["title"].as_str().map(String::from))),
            Some("failed") => return Ok(Outcome::Failed(r["why"].as_str().unwrap_or("no reason was recorded").to_string())), // fallback: a failure with no reason says so
            state if t0.elapsed() >= wait => {
                let s = wait.as_secs();
                return Ok(Outcome::Pending(if state == Some("sending") {
                    format!("the delivery is still running after {s} s; its outcome will be written to {}", path.display())
                } else {
                    format!("no dashboard answered in {s} s; the request stays queued at {}", path.display())
                }));
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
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
/// sends under by default). A title that only begins with it or holds it is offered in the refusal, never delivered to.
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
            Err(if near.is_empty() { format!("no open session named {to}; open: {}", names(&mut open.iter())) } else { format!("no open session named {to}; did you mean: {}", names(&mut near.into_iter())) })
        }
        _ => Err(format!("several open sessions match {to}: {}", names(&mut hit.iter().map(|i| &open[*i])))),
    }
}

/// An accepted tell inside the rate window.
struct Seen {
    from: String,
    to: String,
    text: String,
    /// The receiving session, once found.
    sid: Option<String>,
    at: f64,
    /// Still being sent, or sent: the same message is then not sent again.
    live: bool,
}

/// A refusal by a limit: it does not count against any limit.
fn limit(path: &Path, rec: &mut Value, why: String, now: f64) -> Result<(), String> {
    rec["limited"] = json!(true);
    finish(path, rec, Some(why), now)
}

/// One look at the folder: old requests removed or expired, every queued one claimed and delivered (a Claude session's in the
/// background).
pub fn pass(app: &Arc<App>, now: f64) -> Result<(), String> {
    if is_shadow() {
        return Ok(()); // sends nothing: requests stay queued
    }
    let state = app.ctx.state.dir();
    let mut seen: Vec<Seen> = vec![];
    let mut queued = vec![];
    for (p, mut rec) in requests(state)? {
        if rec["done_t"].as_f64().is_some_and(|t| now - t > KEEP_S) {
            remove_file(&p).map_err(|e| e.to_string())?;
            continue;
        }
        let field = |k: &str| rec[k].as_str().expect("checked by requests").to_string();
        if let Some(at) = rec["claimed_t"].as_f64().filter(|t| now - t < RATE_WINDOW_S && rec["limited"] != true) {
            seen.push(Seen { from: field("from"), to: field("to"), text: field("text"), sid: rec["sid"].as_str().map(String::from), at, live: rec["state"] != "failed" });
        }
        if rec["state"] == "queued" {
            if now - rec["t"].as_f64().expect("checked by requests") > EXPIRE_S {
                finish(&p, &mut rec, Some("expired: no dashboard sent it within 30 minutes".into()), now)?;
            } else {
                queued.push((p, rec));
            }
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
        if seen.iter().filter(|s| s.from == from).count() >= SENDER_MAX {
            limit(&path, &mut rec, format!("too many messages from {from} in 10 minutes"), now)?;
            continue;
        }
        if seen.len() >= ALL_MAX {
            limit(&path, &mut rec, "too many messages in 10 minutes".into(), now)?;
            continue;
        }
        if let Some(s) = seen.iter().find(|s| s.live && s.from == from && s.to == to && s.text == text) {
            let at = when::format_in(s.at, &when::local_zone(), "%H:%M").map_err(|e| e.to_string())?;
            limit(&path, &mut rec, format!("the same message went to {to} at {at}"), now)?;
            continue;
        }
        save(&path, &rec)?;
        let found = match refusal(&from, &text) {
            Some(why) => Err(why),
            None => resolve(&agents, &to),
        };
        let mut this = Seen { from: from.clone(), to: to.clone(), text: text.clone(), sid: None, at: now, live: false };
        let s = match found {
            Ok(s) => s,
            Err(why) => {
                seen.push(this);
                finish(&path, &mut rec, Some(why), now)?;
                continue;
            }
        };
        if seen.iter().filter(|x| x.sid.as_deref() == Some(s.id)).count() >= RECEIVER_MAX {
            limit(&path, &mut rec, format!("too many messages to {} in 10 minutes", s.name), now)?;
            continue;
        }
        this.sid = Some(s.id.to_string());
        this.live = true;
        seen.push(this);
        rec["title"] = json!(s.name);
        rec["sid"] = json!(s.id);
        if provider::is_local(&home, s.id) {
            let failure = provider::deliver(&home, s.id, &from, provider::Inbox::Tell, &text, now).err().map(|e| e.to_string());
            finish(&path, &mut rec, failure, now)?;
        } else if s.name.contains('|') {
            finish(&path, &mut rec, Some("its title has a | sign, which the delivery cannot carry".into()), now)?;
        } else {
            save(&path, &rec)?;
            nudge::send_tell(app, s.name, s.side, provider::from_agent(&from, &nudge::normalise(&text)), Box::new(move |_, failed| {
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
