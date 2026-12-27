//! The chat view of a local-model session (`job agent`). `GET /api/local-chat/<sid>` reads the session's own files (registry entry,
//! transcript, inbox, sign of life) and answers what the page draws; `POST /api/local-chat/<sid>/end` ends the session. Sending a
//! message and answering a question go through the routes every session uses (`/api/say`, `/api/voice-question/<id>/answer`).

use super::http::Out;
use super::{nudge, App};
use crate::agents::{local_agent, provider, transcript};
use crate::core::error::{Error, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A sign of life older than this is silence: the agent writes one every [`local_agent::BEAT`].
const SILENT_S: f64 = 30.0;
/// A tool's input or result longer than this is cut, and says by how much.
const CLIP: usize = 4000;
/// How long `end` waits to see the process gone.
const END_WAIT: Duration = Duration::from_secs(5);
/// The sender shown when no session is known by the id a message carries: a raw id is never shown.
const UNKNOWN_SENDER: &str = "another session";

/// What the session is doing.
#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Working,
    Waiting,
    Idle,
    Ended,
}

impl State {
    fn word(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Waiting => "waiting",
            State::Idle => "idle",
            State::Ended => "ended",
        }
    }
}

/// The routes under `/api/local-chat/`: `(session id, the rest)`.
fn parts(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/api/local-chat/")?;
    Some(rest.split_once('/').unwrap_or((rest, ""))) // fallback: no second part is the chat itself
}

pub fn get(app: &Arc<App>, path: &str) -> Out {
    let home = provider::local_home(app.ctx.state.dir());
    match parts(path) {
        Some((sid, "")) if provider::is_local(&home, sid) => match chat(app, &home, sid) {
            Ok(v) => Out::json(200, &v).header("Cache-Control", "no-store").gz(),
            Err(e) => why(500, &e.to_string()),
        },
        _ => why(404, "no local agent session has this id"),
    }
}

pub fn post(app: &Arc<App>, path: &str) -> Option<Out> {
    let (sid, what) = parts(path)?;
    let home = provider::local_home(app.ctx.state.dir());
    Some(match what {
        "end" if provider::is_local(&home, sid) => match end(app, &home, sid) {
            Ok(Ended::Now(how)) => Out::json(200, &json!({"ok": true, "how": how})),
            Ok(Ended::Before) => why(409, "this session has already ended"),
            Err(e) => why(500, &e.to_string()),
        },
        _ => why(404, "no local agent session has this id"),
    })
}

fn why(code: u16, text: &str) -> Out {
    Out::json(code, &json!({"ok": false, "why": text}))
}

fn read(p: &Path) -> Result<String> {
    std::fs::read_to_string(p).map_err(|e| Error::Other(format!("cannot read {}: {e}", p.display())))
}

/// The session's registry entry; none when the folder holds none for it.
fn registry(home: &Path, sid: &str) -> Result<Option<Value>> {
    let d = home.join("sessions");
    let entries = std::fs::read_dir(&d).map_err(|e| Error::Other(format!("cannot read {}: {e}", d.display())))?;
    for e in entries {
        let p = e.map_err(|e| Error::Other(format!("cannot read {}: {e}", d.display())))?.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // a `once` agent removed its entry meanwhile
            Err(e) => return Err(Error::Other(format!("cannot read {}: {e}", p.display()))),
        };
        let v: Value = serde_json::from_str(&text).map_err(|e| Error::Other(format!("{}: {e}", p.display())))?;
        if v["sessionId"] == sid {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// The process of a registry entry, while it runs: the same pid with the same kernel start time.
fn running(reg: &Value) -> Option<u32> {
    let pid = u32::try_from(reg["pid"].as_u64()?).ok()?; // fallback: an entry with no usable pid has no process
    if cfg!(target_os = "linux") {
        // fallback: no stat file is no such process
        let t = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut after = t.rsplit_once(')')?.1.split_whitespace();
        let dead = matches!(after.next(), Some("Z" | "X"));
        let start = after.nth(18);
        let same = reg["procStart"].as_str().is_none_or(|s| start == Some(s));
        (!dead && same).then_some(pid)
    } else {
        #[cfg(unix)]
        {
            // no /proc: the pid alone, as the Map checks it there
            let alive = i32::try_from(pid).is_ok_and(|p| unsafe { libc::kill(p, 0) } == 0);
            alive.then_some(pid)
        }
        #[cfg(not(unix))]
        {
            Some(pid)
        }
    }
}

/// The transcript of `sid`, in whichever project folder holds it.
fn transcript_path(home: &Path, sid: &str) -> Result<PathBuf> {
    let d = home.join("projects");
    for e in std::fs::read_dir(&d).map_err(|e| Error::Other(format!("cannot read {}: {e}", d.display())))? {
        let p = e.map_err(|e| Error::Other(format!("cannot read {}: {e}", d.display())))?.path().join(format!("{sid}.jsonl"));
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(Error::Other(format!("session {sid} has no transcript under {}", d.display())))
}

/// The complete lines of a JSON-lines file; a half-written last line waits for its end.
fn lines(p: &Path) -> Result<Vec<String>> {
    let t = read(p)?;
    let end = t.rfind('\n').map_or(0, |i| i + 1); // fallback: no newline yet is no complete line
    Ok(t[..end].lines().filter(|l| !l.trim().is_empty()).map(String::from).collect())
}

/// The name of the session a sender field means: a session name as it is; an id, or the `session-<8 hex>` form of an unnamed
/// Claude session, the name of the session with that id.
fn sender_name(from: &str, agents: &[Value]) -> String {
    let hex = |s: &str, n: usize| s.len() >= n && s.bytes().take(n).all(|c| c.is_ascii_hexdigit());
    let prefix = match from.strip_prefix("session-") {
        Some(p) if p.len() == 8 && hex(p, 8) => p,
        _ if from.len() == 36 && hex(from, 8) && from.matches('-').count() == 4 => from,
        _ => return from.to_string(),
    };
    agents
        .iter()
        .filter(|a| a["id"].as_str().is_some_and(|i| i.starts_with(prefix)))
        .filter_map(|a| a["name"].as_str())
        .find(|n| !n.is_empty() && !n.starts_with("session-"))
        .unwrap_or(UNKNOWN_SENDER) // fallback: an id no listed session has, shown as words
        .to_string()
}

/// A readable model name: the last part of its path or id, without `.gguf`. Nothing is invented.
fn model_name(model: &str) -> String {
    let m = model.strip_prefix(&format!("{}/", provider::LOCAL)).unwrap_or(model); // fallback: a registry entry's model has no provider prefix
    let last = m.rsplit(['/', '\\']).next().unwrap_or(m); // fallback: rsplit always gives a part
    last.strip_suffix(".gguf").unwrap_or(last).to_string() // fallback: a name with no such suffix is shown whole
}

/// A text without the dashboard's own first line.
fn unmarked(text: &str) -> &str {
    for mark in [nudge::SAY_PREFIX, super::connector::VOICE_PREFIX] {
        if let Some(rest) = text.strip_prefix(mark).and_then(|r| r.strip_prefix('\n')) {
            return rest;
        }
    }
    text
}

/// `(sender, text)` of a user turn that is another agent's message (`provider::from_agent`).
fn from_peer(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("Message from the session \"")?;
    let (from, rest) = rest.split_once("\" (an agent, not the user)")?;
    Some((from, rest.split_once('\n')?.1))
}

fn clip(s: &str) -> String {
    match s.char_indices().nth(CLIP) {
        Some((i, _)) => format!("{}\n[{} more characters not shown]", &s[..i], s[i..].chars().count()),
        None => s.to_string(),
    }
}

/// What became of a SendMessage call, in words, from the result the agent wrote (`local_agent::run_tool`).
fn send_outcome(input: &Value, result: Option<(&str, bool)>, agents: &[Value]) -> Value {
    let asked = input["to"].as_str().map_or_else(|| UNKNOWN_SENDER.to_string(), |t| sender_name(t, agents)); // fallback: a call with no `to` names no session
    let Some((text, bad)) = result else { return json!({"to": asked, "outcome": "pending"}) };
    if !bad {
        let to = text.strip_prefix("sent to ").map_or_else(|| asked.clone(), |t| sender_name(t, agents)); // fallback: a result with no title keeps the name asked for
        return json!({"to": to, "outcome": "sent"});
    }
    if text.starts_with("SendMessage: not confirmed") {
        return json!({"to": asked, "outcome": "unconfirmed", "why": "the dashboard has not confirmed it yet"});
    }
    let said = text.strip_prefix("SendMessage: not sent: ").or_else(|| text.strip_prefix("SendMessage: ")).unwrap_or(text); // fallback: another error is shown as written
    let mut out = json!({"to": asked, "outcome": "not_sent", "why": said});
    if said.starts_with("no open session named ") {
        out["why"] = json!("no open session with that name");
        if let Some((_, near)) = said.split_once("; did you mean: ") {
            out["hint"] = json!(near);
        }
    }
    out
}

/// The line of a tool call: what it did, the text shown under it, and its input as text.
fn tool_words(name: &str, input: &Value, done: bool) -> (String, String, String) {
    let s = |k: &str| input[k].as_str().unwrap_or(""); // fallback: a call with a missing field shows it as empty
    let file = || s("file_path").rsplit(['/', '\\']).next().unwrap_or("").to_string(); // fallback: rsplit always gives a part
    let first = |t: &str| t.lines().next().unwrap_or("").to_string(); // fallback: an empty text has an empty first line
    match name {
        "Read" => (format!("{} {}", if done { "Read" } else { "Reading" }, file()), String::new(), s("file_path").into()),
        "Write" => (format!("{} {}", if done { "Wrote" } else { "Writing" }, file()), String::new(), format!("{}\n\n{}", s("file_path"), s("content"))),
        "Bash" => ((if done { "Ran a command" } else { "Running a command" }).into(), first(s("command")), s("command").into()),
        "SendMessage" => (String::new(), first(s("text")), s("text").into()),
        other => (format!("{} {other}", if done { "Called" } else { "Calling" }), String::new(), input.to_string()),
    }
}

/// What the transcript holds, as the page's items, and how often each user text stands in it.
struct Read {
    items: Vec<Value>,
    user_texts: Vec<String>,
    model: Option<String>,
    last_t: Option<f64>,
}

fn items(lines: &[String], path: &Path, agents: &[Value]) -> Result<Read> {
    let mut out = Read { items: vec![], user_texts: vec![], model: None, last_t: None };
    let mut calls: HashMap<String, (usize, Value)> = HashMap::new(); // call id -> (item, input)
    for (n, l) in lines.iter().enumerate() {
        let bad = |what: &str| Error::Other(format!("{} line {}: {what}", path.display(), n + 1));
        let v: Value = serde_json::from_str(l).map_err(|e| bad(&e.to_string()))?;
        let t = transcript::ts(v["timestamp"].as_str()).ok_or_else(|| bad("has no time stamp"))?;
        out.last_t = Some(t);
        let m = &v["message"];
        if let Some(model) = m["model"].as_str() {
            out.model = Some(model.to_string());
        }
        if let Some(text) = m["content"].as_str() {
            out.user_texts.push(text.to_string());
            out.items.push(match from_peer(text) {
                Some((from, body)) => json!({"kind": "peer", "t": t, "from": sender_name(from, agents), "text": body}),
                None => json!({"kind": "user", "t": t, "text": unmarked(text), "raw": text}),
            });
            continue;
        }
        for b in m["content"].as_array().ok_or_else(|| bad("has no content"))? {
            match b["type"].as_str() {
                Some("text") => out.items.push(json!({"kind": "said", "t": t, "text": b["text"]})),
                Some("tool_use") => {
                    let (id, name) = (b["id"].as_str().ok_or_else(|| bad("a call with no id"))?, b["name"].as_str().ok_or_else(|| bad("a call with no name"))?);
                    let input = b["input"].clone();
                    let item = if name == "AskUserQuestion" {
                        let q = &input["questions"][0];
                        let options: Vec<&str> = q["options"].as_array().into_iter().flatten().filter_map(|o| o["label"].as_str()).collect(); // fallback: a question with no options lists none
                        json!({"kind": "question", "t": t, "id": id, "text": q["question"], "options": options, "answer": null, "answerable": false})
                    } else {
                        let (head, preview, shown) = tool_words(name, &input, false);
                        let mut item = json!({"kind": "tool", "t": t, "name": name, "head": head, "preview": preview, "input": clip(&shown), "result": null, "bad": false});
                        if name == "SendMessage" {
                            item["send"] = send_outcome(&input, None, agents);
                        }
                        item
                    };
                    calls.insert(id.to_string(), (out.items.len(), input));
                    out.items.push(item);
                }
                Some("tool_result") => {
                    let id = b["tool_use_id"].as_str().ok_or_else(|| bad("a result with no call id"))?;
                    let (i, input) = calls.get(id).ok_or_else(|| bad("a result with no call before it"))?;
                    let text = b["content"].as_str().ok_or_else(|| bad("a result that is not text"))?;
                    let failed = b["is_error"] == true;
                    let item = &mut out.items[*i];
                    if item["kind"] == "question" {
                        item["answer"] = json!({"text": text.strip_prefix("The user answered: ").unwrap_or(text), "taken": true, "t": t}); // fallback: an error result is shown as written
                        continue;
                    }
                    let name = item["name"].as_str().expect("set above").to_string();
                    item["head"] = json!(tool_words(&name, input, true).0);
                    item["result"] = json!(clip(text));
                    item["bad"] = json!(failed);
                    item["done_t"] = json!(t);
                    if name == "SendMessage" {
                        item["send"] = send_outcome(input, Some((text, failed)), agents);
                    }
                }
                _ => return Err(bad("an unknown content block")),
            }
        }
    }
    Ok(out)
}

/// Marks which user turns came through the inbox and returns the inbox's messages no turn holds yet, in order.
fn inbox(home: &Path, sid: &str, read: &mut Read, agents: &[Value]) -> Result<Vec<Value>> {
    let p = provider::inbox(home, sid);
    let mut unused: Vec<bool> = vec![true; read.user_texts.len()];
    let mut came: Vec<String> = vec![];
    let mut queued = vec![];
    for l in lines(&p)? {
        let line = local_agent::Line::parse(&l).ok_or_else(|| Error::Other(format!("{}: a line is not a message: {l}", p.display())))?;
        let v: Value = serde_json::from_str(&l).map_err(|e| Error::Other(format!("{}: {e}", p.display())))?;
        if line.kind == "answer" {
            for q in read.items.iter_mut().filter(|i| i["kind"] == "question" && i["id"].as_str() == line.question.as_deref() && i["answer"].is_null()) {
                q["answer"] = json!({"text": line.text, "taken": false});
            }
            continue;
        }
        let shown = line.shown();
        match (0..unused.len()).find(|&i| unused[i] && read.user_texts[i] == shown) {
            Some(i) => {
                unused[i] = false;
                came.push(shown);
            }
            None => {
                let mut q = json!({"t": v["t"], "text": unmarked(&line.text)});
                if line.kind == "tell" {
                    q["from"] = json!(sender_name(&line.from, agents));
                }
                queued.push(q);
            }
        }
    }
    // the task is the first turn and never came through the inbox: a later message with the same text is matched after it
    for item in read.items.iter_mut().skip(1) {
        if item["kind"] == "user" {
            let raw = item["raw"].as_str().expect("set above");
            if let Some(i) = came.iter().position(|c| c == raw) {
                came.swap_remove(i);
                item["delivered"] = json!(true);
            }
        }
    }
    for item in &mut read.items {
        if let Some(o) = item.as_object_mut().filter(|o| o["kind"] == "user") {
            o.remove("raw");
            o.entry("delivered").or_insert(json!(false));
        }
    }
    Ok(queued)
}

fn chat(app: &Arc<App>, home: &Path, sid: &str) -> Result<Value> {
    let agents = nudge::agents_of(app).map_err(Error::Other)?;
    let path = transcript_path(home, sid)?;
    let mut read = items(&lines(&path)?, &path, &agents)?;
    let queued = inbox(home, sid, &mut read, &agents)?;
    // the answer route takes only a question the dashboard's sample lists, which can lag this transcript by a few seconds
    let listed: Vec<&str> = agents.iter().filter(|a| a["id"] == sid).flat_map(|a| a["asks"].as_array().into_iter().flatten()).filter_map(|x| x["id"].as_str()).collect(); // fallback: a session the sample does not list asks nothing
    for q in read.items.iter_mut().filter(|i| i["kind"] == "question") {
        q["answerable"] = json!(q["id"].as_str().is_some_and(|id| listed.contains(&id)));
    }
    let reg = registry(home, sid)?;
    let now = crate::core::when::now();
    let state = match reg.as_ref().filter(|r| running(r).is_some()) {
        None => State::Ended,
        Some(r) => match r["status"].as_str() {
            Some("busy") => State::Working,
            Some("waiting") => State::Waiting,
            Some("idle") => State::Idle,
            other => return Err(Error::Other(format!("session {sid} has an unknown status: {other:?}"))),
        },
    };
    let name = reg.as_ref().and_then(|r| r["name"].as_str()).map(String::from).or_else(|| agents.iter().find(|a| a["id"] == sid).and_then(|a| a["name"].as_str()).map(String::from));
    let model = reg.as_ref().and_then(|r| r["model"].as_str()).map(String::from).or_else(|| read.model.clone());
    let beat_path = home.join("alive").join(sid);
    let beat: Option<f64> = match std::fs::read_to_string(&beat_path) {
        // fallback: a sign caught half-written is none for one poll
        Ok(t) => t.trim().parse().ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None, // an agent from before signs were written
        Err(e) => return Err(Error::Other(format!("cannot read {}: {e}", beat_path.display()))),
    };
    let sign = beat.filter(|_| state != State::Ended).map(|b| (now - b).max(0.0));
    let since = reg.as_ref().and_then(|r| r["statusUpdatedAt"].as_f64()).map(|ms| ms / 1000.0);
    let working = (state == State::Working).then(|| (now - since.into_iter().chain(read.last_t).fold(0.0, f64::max)).max(0.0));
    Ok(json!({"sid": sid, "name": name, "model": model.map(|m| model_name(&m)), "state": state.word(),
              "working_s": working.map(|s| s as u64), "sign_s": sign.map(|s| s as u64), "silent": sign.is_some_and(|s| s > SILENT_S),
              "items": read.items, "queued": queued}))
}

/// What `end` did.
enum Ended {
    Now(String),
    Before,
}

/// The job whose command is this agent: the job the process says it runs in, when that job's command is `job agent`.
fn own_job(app: &App, pid: u32) -> Result<Option<String>> {
    // fallback: an environment that cannot be read (not Linux, or the process just ended) names no job
    let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else { return Ok(None) };
    let Some(id) = env.split(|b| *b == 0).filter_map(|v| v.strip_prefix(b"JOB_ID=")).next().map(|v| String::from_utf8_lossy(v).into_owned()) else { return Ok(None) };
    if !crate::core::record::is_job_id(&id) {
        return Ok(None);
    }
    let Some(rec) = app.ctx.state.read_job_opt(&id)? else { return Ok(None) };
    let words: Vec<&str> = rec.str("cmd").unwrap_or("").split_whitespace().take(2).collect(); // fallback: a record with no command is not the agent's
    let is_agent = words.len() == 2 && words[0].ends_with("job") && words[1] == "agent";
    Ok((is_agent && rec.is_live()).then_some(id))
}

/// Ends the session: its job when the job is this agent, else its process alone.
fn end(app: &Arc<App>, home: &Path, sid: &str) -> Result<Ended> {
    let Some(reg) = registry(home, sid)? else { return Ok(Ended::Before) };
    let Some(pid) = running(&reg) else { return Ok(Ended::Before) };
    let how = match own_job(app, pid)? {
        Some(id) => {
            let be = app.ctx.be().map_err(|e| Error::Other(format!("no job back-end: {}", crate::cli::ctx::describe(&e))))?;
            crate::run::control::stop_job(&app.ctx.state, be, &id, Some("dashboard"))?;
            format!("job {id} stopped")
        }
        None => {
            terminate(pid)?;
            "the agent's process stopped".to_string()
        }
    };
    let t0 = Instant::now();
    while running(&reg).is_some() {
        if t0.elapsed() > END_WAIT {
            return Err(Error::Other(format!("the agent did not stop within {} s", END_WAIT.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    app.wake();
    Ok(Ended::Now(how))
}

#[cfg(unix)]
fn terminate(pid: u32) -> Result<()> {
    // fallback: a pid outside the range is not dropped: it becomes the error below
    let p = i32::try_from(pid).ok().filter(|p| *p > 1).ok_or_else(|| Error::Other(format!("{pid} is no process to stop")))?;
    if unsafe { libc::kill(p, libc::SIGTERM) } != 0 {
        return Err(Error::Other(format!("cannot stop process {pid}: {}", std::io::Error::last_os_error())));
    }
    Ok(())
}

#[cfg(not(unix))]
fn terminate(_pid: u32) -> Result<()> {
    Err(Error::Other("ending a session is not built for this system".into()))
}
