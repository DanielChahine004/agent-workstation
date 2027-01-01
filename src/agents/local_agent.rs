//! `job agent`: a small agent loop for a model behind an OpenAI-style chat endpoint (LM Studio, Ollama, llama.cpp, OpenAI, DeepSeek).
//! It writes its session as Claude Code does (`agents::provider`): a registry entry with its state, a transcript of its turns, and
//! an inbox it reads between turns. So the Map shows it, its questions reach the phone, its tokens reach the ledger, and the
//! dashboard's messages reach it, with the code those use for Claude.
//!
//! Flow: task -> model -> tool calls (Read, Write, Bash, AskUserQuestion, SendMessage) -> results -> model ... -> an answer with no tool call ->
//! idle until the inbox has a message -> model ...

use super::provider;
use crate::core::error::{Error, Result};
use crate::web::tell;
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What `job agent` was asked.
pub struct Args {
    pub name: String,
    pub cwd: PathBuf,
    /// The chat endpoint's base, e.g. `http://host:1234/v1`.
    pub endpoint: String,
    pub model: String,
    pub task: String,
    /// End after the first answer with no tool call, instead of waiting for messages.
    pub once: bool,
    /// Model calls allowed per message before the agent stops and says so.
    pub max_steps: usize,
}

/// The variable that holds the endpoint's key. There is no flag for it: flags show in process lists.
const KEY_VAR: &str = "JOB_AGENT_API_KEY";

/// The endpoint's key. It has no `Debug` or `Display`, so it cannot be printed by mistake.
pub struct ApiKey(String);

impl ApiKey {
    /// The key in [`KEY_VAR`]; none when the variable is unset or empty. A value that cannot go in a header is an error that
    /// does not show it (the HTTP library's own error would).
    fn from_env() -> Result<Option<ApiKey>> {
        match std::env::var_os(KEY_VAR) {
            None => Ok(None),
            Some(v) if v.is_empty() => Ok(None),
            Some(v) => match v.to_str() {
                Some(k) if k.bytes().all(|b| (b' '..=b'~').contains(&b)) => Ok(Some(ApiKey(k.to_string()))),
                _ => Err(Error::Other(format!("{KEY_VAR} holds a character that cannot go in a header (only printable ASCII can)"))),
            },
        }
    }
}

/// An endpoint's answer as an error quotes it: the key taken out first, then cut to 300 characters.
fn quoted(body: &str, key: Option<&ApiKey>) -> String {
    let clean = match key {
        Some(k) => body.replace(&k.0, "[key]"),
        None => body.to_string(),
    };
    clean.chars().take(300).collect()
}

/// One inbox line (`provider::deliver`).
pub(crate) struct Line {
    pub(crate) from: String,
    pub(crate) kind: String,
    pub(crate) text: String,
    /// The id of the question an answer is for.
    pub(crate) question: Option<String>,
}

impl Line {
    pub(crate) fn parse(line: &str) -> Option<Line> {
        let v: Value = serde_json::from_str(line).ok()?; // fallback: the caller turns None into an error that quotes the line
        let s = |k: &str| v[k].as_str().map(String::from);
        let l = Line { from: s("from")?, kind: s("kind")?, text: s("text")?, question: s("question") };
        matches!(l.kind.as_str(), "message" | "tell" | "answer").then_some(l)
    }

    /// The line as the model reads it.
    pub(crate) fn shown(&self) -> String {
        match self.kind.as_str() {
            "tell" => provider::from_agent(&self.from, &self.text),
            "answer" => format!("An answer to an earlier question, not to any now open: {}", self.text),
            _ => self.text.clone(),
        }
    }
}

/// How often a running agent writes its sign of life, also while it waits for the model or a command.
pub(crate) const BEAT: Duration = Duration::from_secs(5);

/// The sign of life: `alive/<sid>` holds the time of the last one. Its thread ends when this is dropped, or with the process.
struct Beat {
    _stop: std::sync::mpsc::Sender<()>,
}

impl Beat {
    fn start(home: &Path, sid: &str) -> Result<Beat> {
        let d = home.join("alive");
        std::fs::create_dir_all(&d).map_err(|e| Error::Other(format!("cannot write {}: {e}", d.display())))?;
        let p = d.join(sid);
        let write = move |p: &Path| std::fs::write(p, crate::core::when::now().to_string()).map_err(|e| Error::Other(format!("cannot write {}: {e}", p.display())));
        write(&p)?;
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            while stopped.recv_timeout(BEAT) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                // a sign that cannot be written is logged; the chat then shows the agent as not responding
                if let Err(e) = write(&p) {
                    eprintln!("job agent: {e}");
                }
            }
        });
        Ok(Beat { _stop: stop })
    }
}

/// A model file name that names no model.
const PLAIN_MODEL: &str = "model";
const BASH_LIMIT: Duration = Duration::from_secs(120);
const READ_LIMIT: usize = 100_000;

fn tools() -> Value {
    let f = |name: &str, desc: &str, props: Value, req: &[&str]| json!({"type": "function", "function": {"name": name, "description": desc, "parameters": {"type": "object", "properties": props, "required": req}}});
    json!([
        f("Read", "Read a text file.", json!({"file_path": {"type": "string"}}), &["file_path"]),
        f("Write", "Write a text file, replacing it.", json!({"file_path": {"type": "string"}, "content": {"type": "string"}}), &["file_path", "content"]),
        f("Bash", "Run a shell command in the working folder (2 minute limit); start longer runs with `job run`.", json!({"command": {"type": "string"}}), &["command"]),
        f("AskUserQuestion", "Ask the user one question and wait for the answer.", json!({"question": {"type": "string"}, "options": {"type": "array", "items": {"type": "string"}}}), &["question", "options"]),
        f("SendMessage", "Send a message to another agent session, by its name or id.", json!({"to": {"type": "string"}, "text": {"type": "string"}}), &["to", "text"]),
    ])
}

fn system_prompt(cwd: &Path) -> String {
    format!("You are an agent working in the folder {}. Use the tools to do the task. Ask the user only when you cannot go on without an answer. When the task is done, answer in one or two sentences with no tool call. To message another agent or session, use the SendMessage tool; messages to you, replies included, arrive between turns.", cwd.display())
}

fn stamp() -> String {
    jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn ms() -> f64 {
    (crate::core::when::now() * 1000.0).round()
}

fn uuid() -> String {
    let mut b = [0u8; 16];
    crate::core::random::fill(&mut b).expect("the system gives random bytes");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// The files of one session.
pub struct Session {
    pub sid: String,
    pub registry: PathBuf,
    pub transcript: PathBuf,
    pub inbox: PathBuf,
    reg: Value,
    inbox_off: u64,
    held: Vec<String>,
}

impl Session {
    pub fn create(home: &Path, name: &str, cwd: &Path) -> Result<Session> {
        let sid = uuid();
        let pid = std::process::id();
        let slug: String = cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let io = |p: &Path, e: std::io::Error| Error::Other(format!("cannot write {}: {e}", p.display()));
        for d in [home.join("sessions"), home.join("projects").join(&slug), home.join("inbox")] {
            std::fs::create_dir_all(&d).map_err(|e| io(&d, e))?;
        }
        let s = Session {
            registry: home.join("sessions").join(format!("{pid}.json")),
            transcript: home.join("projects").join(&slug).join(format!("{sid}.jsonl")),
            inbox: provider::inbox(home, &sid),
            reg: json!({"sessionId": sid, "pid": pid, "procStart": proc_start(pid), "cwd": cwd.to_string_lossy(), "status": "busy", "statusUpdatedAt": ms(),
                        "startedAt": ms(), "entrypoint": "local-agent", "kind": "interactive", "name": name}),
            sid,
            inbox_off: 0,
            held: vec![],
        };
        std::fs::write(&s.inbox, "").map_err(|e| io(&s.inbox, e))?;
        // the transcript exists before the registry entry: the Map looks for it when it first sees the entry, then only every 30 s
        std::fs::write(&s.transcript, "").map_err(|e| io(&s.transcript, e))?;
        s.write_registry()?;
        Ok(s)
    }

    fn write_registry(&self) -> Result<()> {
        let tmp = self.registry.with_extension("json.tmp");
        std::fs::write(&tmp, self.reg.to_string()).and_then(|_| std::fs::rename(&tmp, &self.registry)).map_err(|e| Error::Other(format!("cannot write {}: {e}", self.registry.display())))
    }

    pub fn set_status(&mut self, status: &str) -> Result<()> {
        self.reg["status"] = json!(status);
        self.reg["statusUpdatedAt"] = json!(ms());
        self.write_registry()
    }

    fn append(&self, line: Value) -> Result<()> {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.transcript).map_err(|e| Error::Other(format!("cannot open {}: {e}", self.transcript.display())))?;
        writeln!(f, "{line}").map_err(|e| Error::Other(format!("cannot write {}: {e}", self.transcript.display())))
    }

    fn base(&self, kind: &str) -> Value {
        // the order matters: the Map skips lines that begin with `{"type":` (Claude's bookkeeping lines); a turn begins as Claude's do
        json!({"parentUuid": null, "isSidechain": false, "type": kind, "sessionId": self.sid, "uuid": uuid(), "timestamp": stamp(), "cwd": self.reg["cwd"], "entrypoint": "local-agent"})
    }

    pub fn user_text(&self, text: &str) -> Result<()> {
        let mut l = self.base("user");
        l["message"] = json!({"role": "user", "content": text});
        self.append(l)
    }

    fn tool_result(&self, id: &str, text: &str, is_error: bool) -> Result<()> {
        let mut l = self.base("user");
        l["message"] = json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": text, "is_error": is_error}]});
        self.append(l)
    }

    pub(crate) fn assistant(&self, model: &str, content: Vec<Value>, usage: &Value) -> Result<()> {
        let mut l = self.base("assistant");
        l["requestId"] = json!(format!("local-{}", uuid()));
        l["message"] = json!({"id": format!("local-{}", uuid()), "role": "assistant", "model": format!("{}/{model}", provider::LOCAL), "content": content,
                              "usage": {"input_tokens": usage["prompt_tokens"].as_u64().unwrap_or(0), "output_tokens": usage["completion_tokens"].as_u64().unwrap_or(0), // fallback: an endpoint that reports no usage counts 0 tokens
                                        "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}});
        self.append(l)
    }

    /// The messages not yet shown to the model: those held back while a question waited, then the inbox's new ones.
    pub fn inbox_new(&mut self) -> Result<Vec<String>> {
        let new = self.inbox_read()?;
        let mut out = std::mem::take(&mut self.held);
        out.extend(new.iter().map(Line::shown));
        Ok(out)
    }

    /// While the question `id` waits: the answer to it, if one came. Every other line is never the user's answer: it is held for
    /// the next [`Session::inbox_new`].
    fn inbox_answer(&mut self, id: &str) -> Result<Option<String>> {
        let mut answer = None;
        for l in self.inbox_read()? {
            if answer.is_none() && l.kind == "answer" && l.question.as_deref() == Some(id) {
                answer = Some(l.text);
            } else {
                self.held.push(l.shown());
            }
        }
        Ok(answer)
    }

    /// The inbox lines since the last read.
    fn inbox_read(&mut self) -> Result<Vec<Line>> {
        let t = std::fs::read(&self.inbox).map_err(|e| Error::Other(format!("cannot read {}: {e}", self.inbox.display())))?;
        let new = &t[(self.inbox_off as usize).min(t.len())..];
        let Some(end) = new.iter().rposition(|c| *c == b'\n') else { return Ok(vec![]) }; // a half-written last line waits for its end
        self.inbox_off += end as u64 + 1;
        String::from_utf8_lossy(&new[..end]).lines().filter(|l| !l.trim().is_empty())
            .map(|l| Line::parse(l).ok_or_else(|| Error::Other(format!("an inbox line is not a message: {l}"))))
            .collect()
    }
}

#[cfg(target_os = "linux")]
fn proc_start(pid: u32) -> Value {
    // the kernel start time, as the Map's liveness check compares it (a reused pid has another one)
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // fallback: a stat line with no start time gives none; the Map then checks the pid alone
        Ok(t) => t.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(19)).map_or(Value::Null, |s| json!(s)),
        Err(_) => Value::Null, // fallback: no start time: the Map then checks the pid alone
    }
}

#[cfg(not(target_os = "linux"))]
fn proc_start(_pid: u32) -> Value {
    Value::Null
}

/// One chat call. Returns the model's message and the usage block.
pub fn chat(endpoint: &str, key: Option<&ApiKey>, model: &str, messages: &[Value]) -> Result<(Value, Value)> {
    let url = format!("{}/chat/completions", endpoint.trim_end_matches('/'));
    let body = json!({"model": model, "messages": messages, "tools": tools(), "tool_choice": "auto"});
    let mut req = ureq::post(&url).timeout(Duration::from_secs(600)).set("Content-Type", "application/json");
    if let Some(k) = key {
        req = req.set("Authorization", &format!("Bearer {}", k.0));
    }
    let r = req.send_string(&body.to_string());
    let v: Value = match r {
        Ok(r) => {
            let t = r.into_string().map_err(|e| Error::Other(format!("{url}: cannot read the answer: {e}")))?;
            serde_json::from_str(&t).map_err(|e| Error::Other(format!("{url}: the answer is not JSON: {e}")))?
        }
        // the body of a 401 is left out: endpoints quote parts of the key there
        Err(ureq::Error::Status(401, _)) => return Err(Error::Other(format!("{url}: HTTP 401: the endpoint refused the key or needs one ({KEY_VAR})"))),
        // fallback: an error answer whose body cannot be read is reported with its status alone
        Err(ureq::Error::Status(c, r)) => return Err(Error::Other(format!("{url}: HTTP {c}: {}", quoted(&r.into_string().unwrap_or_default(), key)))),
        Err(e) => return Err(Error::Other(format!("{url}: {e}"))),
    };
    let msg = v["choices"][0]["message"].clone();
    if !msg.is_object() {
        return Err(Error::Other(format!("{url}: the answer has no choices[0].message: {}", quoted(&v.to_string(), key))));
    }
    Ok((msg, v["usage"].clone()))
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

/// Runs one tool. `Ok(text)` is the result; `Err(text)` a result the model is told is an error.
fn run_tool(s: &mut Session, state: &Path, cwd: &Path, id: &str, name: &str, input: &Value) -> std::result::Result<String, String> {
    let arg = |k: &str| input[k].as_str().ok_or_else(|| format!("{name}: `{k}` is missing or not text"));
    match name {
        "Read" => {
            let p = resolve(cwd, arg("file_path")?);
            let t = std::fs::read_to_string(&p).map_err(|e| format!("cannot read {}: {e}", p.display()))?;
            Ok(if t.len() > READ_LIMIT { format!("{}\n[cut at {READ_LIMIT} bytes]", &t[..t.floor_char_boundary(READ_LIMIT)]) } else { t })
        }
        "Write" => {
            let p = resolve(cwd, arg("file_path")?);
            std::fs::write(&p, arg("content")?).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
            Ok(format!("wrote {}", p.display()))
        }
        "Bash" => {
            let o = crate::run::proc::run(std::process::Command::new("sh").arg("-c").arg(arg("command")?).env("JOB_BY", s.reg["name"].as_str().expect("the session's name")).env_remove(KEY_VAR).current_dir(cwd), Some(BASH_LIMIT)).map_err(|e| e.to_string())?;
            let out = format!("{}{}", o.stdout, o.stderr);
            if o.succeeded() { Ok(out) } else { Err(format!("the command failed\n{out}")) }
        }
        "AskUserQuestion" => {
            // the question is pending in the transcript while the status says waiting: the Map and the phone show it
            s.set_status("waiting").map_err(|e| e.to_string())?;
            let answer = loop {
                match s.inbox_answer(id) {
                    Ok(Some(a)) => break a,
                    Ok(None) => std::thread::sleep(Duration::from_secs(1)),
                    Err(e) => return Err(e.to_string()),
                }
            };
            s.set_status("busy").map_err(|e| e.to_string())?;
            Ok(format!("The user answered: {answer}"))
        }
        "SendMessage" => {
            // `job tell`'s own queue and wait (`web::tell`), under this session's name
            let (to, text) = (arg("to")?, arg("text")?);
            let not_sent = |why: String| format!("SendMessage: not sent: {why}");
            let wait = tell::wait().map_err(not_sent)?;
            let from = s.reg["name"].as_str().expect("the session's name");
            // this session's earlier messages that failed unheard go with whatever this call returns
            let earlier: String = tell::unheard(state, from).map_err(not_sent)?.iter().map(|l| format!("\nSendMessage: {l}")).collect();
            let done = tell::queue(state, from, to, text).map_err(not_sent).and_then(|(_, path)| {
                match tell::outcome(&path, std::time::Instant::now(), wait).map_err(|e| format!("SendMessage: {e}"))? {
                    tell::Outcome::Sent(title) => Ok(format!("sent to {}", title.as_deref().unwrap_or(to))), // fallback: the name asked for, if the server wrote no title
                    tell::Outcome::Failed(why) => Err(not_sent(why)),
                    tell::Outcome::Pending(line) => Err(format!("SendMessage: not confirmed: {line}")),
                }
            });
            done.map(|ok| ok + &earlier).map_err(|e| e + &earlier)
        }
        _ => Err(format!("there is no tool named {name}")),
    }
}

/// The transcript form of a tool call: Claude's input keys, so the Map's Now line and question reading work unchanged.
fn tool_use_block(id: &str, name: &str, input: &Value) -> Value {
    let input = if name == "AskUserQuestion" {
        let opts: Vec<Value> = input["options"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(|l| json!({"label": l})).collect()).unwrap_or_default(); // fallback: a question with no options lists none
        json!({"questions": [{"question": input["question"], "header": "", "multiSelect": false, "options": opts}]})
    } else {
        input.clone()
    };
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

/// Runs the model until it answers with no tool call. Returns that answer.
fn turn(a: &Args, key: Option<&ApiKey>, state: &Path, s: &mut Session, messages: &mut Vec<Value>) -> Result<String> {
    for _ in 0..a.max_steps {
        for m in s.inbox_new()? {
            s.user_text(&m)?;
            messages.push(json!({"role": "user", "content": m}));
        }
        let (msg, usage) = chat(&a.endpoint, key, &a.model, messages)?;
        let text = msg["content"].as_str().unwrap_or("").to_string(); // fallback: a message with only tool calls has no text
        let calls: Vec<Value> = msg["tool_calls"].as_array().cloned().unwrap_or_default(); // fallback: no tool_calls key is no call
        let mut content = vec![];
        if !text.trim().is_empty() {
            content.push(json!({"type": "text", "text": text}));
        }
        let mut parsed = vec![];
        for c in &calls {
            let id = c["id"].as_str().map(String::from).unwrap_or_else(|| format!("call-{}", uuid())); // fallback: an endpoint that gives no call id gets one
            // fallback: a nameless call is answered "no tool named"
            let name = c["function"]["name"].as_str().unwrap_or("").to_string();
            let raw = c["function"]["arguments"].as_str().unwrap_or("{}"); // fallback: no arguments is an empty object
            let input: std::result::Result<Value, String> = serde_json::from_str(raw).map_err(|e| format!("the arguments are not JSON ({e}): {raw}"));
            // fallback: arguments that are not JSON are shown as {} in the transcript; the model is told the parse error
            content.push(tool_use_block(&id, &name, input.as_ref().unwrap_or(&json!({}))));
            parsed.push((id, name, input));
        }
        // a model may reuse its call ids: whatever is in the inbox before a question is shown cannot be its answer
        if parsed.iter().any(|(_, name, _)| name == "AskUserQuestion") {
            let early = s.inbox_read()?;
            s.held.extend(early.iter().map(Line::shown));
        }
        s.assistant(&a.model, content, &usage)?;
        messages.push(json!({"role": "assistant", "content": text, "tool_calls": if calls.is_empty() { Value::Null } else { json!(calls) }}));
        if calls.is_empty() {
            return Ok(text);
        }
        for (id, name, input) in parsed {
            let r = input.and_then(|i| run_tool(s, state, &a.cwd, &id, &name, &i));
            let (out, bad) = match r {
                Ok(t) => (t, false),
                Err(t) => (t, true),
            };
            s.tool_result(&id, &out, bad)?;
            messages.push(json!({"role": "tool", "tool_call_id": id, "content": out}));
        }
    }
    Err(Error::Other(format!("stopped after {} model calls without a final answer", a.max_steps)))
}

/// The one model the endpoint's `/models` lists; none when it lists none or several (which of them answers is then not known).
fn reported_model(endpoint: &str, key: Option<&ApiKey>) -> Result<Option<String>> {
    let url = format!("{}/models", endpoint.trim_end_matches('/'));
    let mut req = ureq::get(&url).timeout(Duration::from_secs(10));
    if let Some(k) = key {
        req = req.set("Authorization", &format!("Bearer {}", k.0));
    }
    let t = match req.call() {
        Ok(r) => r.into_string().map_err(|e| Error::Other(format!("{url}: cannot read the answer: {e}")))?,
        // the body of an error is left out: it can quote the key
        Err(ureq::Error::Status(c, _)) => return Err(Error::Other(format!("{url}: HTTP {c}"))),
        Err(e) => return Err(Error::Other(format!("{url}: {e}"))),
    };
    let v: Value = serde_json::from_str(&t).map_err(|e| Error::Other(format!("{url}: the answer is not JSON: {e}")))?;
    let list = v["data"].as_array().ok_or_else(|| Error::Other(format!("{url}: the answer has no model list")))?;
    Ok(match list.as_slice() {
        [one] => one["id"].as_str().map(String::from),
        _ => None,
    })
}

/// The loop. Ends after the first answer with `once`, else on SIGTERM (the registry entry then stays until the Map sees the pid gone).
pub fn run(a: &Args, state: &Path) -> Result<()> {
    let key = ApiKey::from_env()?;
    let home = provider::local_home(state);
    let mut s = Session::create(&home, &a.name, &a.cwd)?;
    let reported = match provider::model_name(&a.model) == PLAIN_MODEL {
        // the file's name says nothing: the endpoint may know the model's own
        true => reported_model(&a.endpoint, key.as_ref()).unwrap_or_else(|e| { // fallback: the name is for reading only; said and counted
            crate::core::fallback::used("endpoint model list", e.to_string(), "the model file's name");
            None
        }),
        false => None,
    };
    s.reg["model"] = json!(reported.as_deref().unwrap_or(&a.model)); // fallback: an endpoint that reports no other name leaves the one given
    s.write_registry()?;
    let _beat = Beat::start(&home, &s.sid)?;
    eprintln!("job agent: session {} ({}), model {} at {}", s.sid, a.name, a.model, a.endpoint);
    let mut messages = vec![json!({"role": "system", "content": system_prompt(&a.cwd)}), json!({"role": "user", "content": a.task})];
    s.user_text(&a.task)?;
    loop {
        let r = turn(a, key.as_ref(), state, &mut s, &mut messages);
        if let Err(e) = &r {
            s.reg["turn_failed"] = json!(true); // written with the status below: a failed turn is not "Finished"
            // the failure is the session's last line, so the Map and the next message see it; the session stays for a retry
            eprintln!("job agent: {e}");
            s.assistant(&a.model, vec![json!({"type": "text", "text": format!("Failed: {e}")})], &Value::Null)?;
        }
        if a.once {
            s.set_status("idle")?;
            // the registry entry stays, as a loop agent's does: the Map then lists even a run that was over before it looked
            if r.is_ok() { // fallback: a failed run is not marked (it reads "Stopped"); its error is returned below
                provider::mark_ended(&home, &s.sid)?;
            }
            return r.map(|_| ());
        }
        s.set_status("idle")?;
        let m = loop {
            let m = s.inbox_new()?;
            if !m.is_empty() {
                break m;
            }
            std::thread::sleep(Duration::from_secs(1));
        };
        s.reg["turn_failed"] = json!(false);
        s.set_status("busy")?;
        for t in m {
            s.user_text(&t)?;
            messages.push(json!({"role": "user", "content": t}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    /// A chat endpoint that answers each request with the next canned message, and records the requests.
    fn stub(answers: Vec<Value>) -> (String, std::sync::mpsc::Receiver<Value>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for a in answers {
                let (mut c, _) = l.accept().unwrap();
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                tx.send(serde_json::from_slice(&b).unwrap_or(Value::Null)).unwrap();
                std::thread::sleep(Duration::from_millis(a["think_ms"].as_u64().unwrap_or(0))); // a model that takes its time
                let body = match a.get("data") {
                    Some(_) => a.to_string(), // the model list
                    None => json!({"choices": [{"message": a}], "usage": {"prompt_tokens": 100, "completion_tokens": 7}}).to_string(),
                };
                write!(c, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        (url, rx)
    }

    fn call(id: &str, name: &str, args: Value) -> Value {
        json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
    }

    #[test]
    fn the_agent_edits_a_file_with_tools_and_writes_a_transcript_the_map_and_ledger_read() {
        let d = crate::core::testutil::scratch("local_agent_edit");
        let (cwd, home) = (d.join("proj"), provider::local_home(&d));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("notes.txt"), "one\n").unwrap();
        let (url, rx) = stub(vec![
            json!({"role": "assistant", "content": "", "tool_calls": [call("c1", "Read", json!({"file_path": "notes.txt"}))]}),
            json!({"role": "assistant", "content": null, "tool_calls": [call("c2", "Write", json!({"file_path": "notes.txt", "content": "one\ntwo\n"}))]}),
            json!({"role": "assistant", "content": "Added the line two."}),
        ]);
        let a = Args { name: "notes".into(), cwd: cwd.clone(), endpoint: url, model: "lfm".into(), task: "add a line two to notes.txt".into(), once: true, max_steps: 5 };
        run(&a, &d).unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("notes.txt")).unwrap(), "one\ntwo\n");
        let reqs: Vec<Value> = rx.try_iter().collect();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[1]["messages"].as_array().unwrap().last().unwrap(), &json!({"role": "tool", "tool_call_id": "c1", "content": "one\n"}), "the file text goes back to the model");
        // the transcript: Claude's shape, the local model priced by its prefix, tool results tied to their calls
        let tx = std::fs::read_dir(home.join("projects")).unwrap().next().unwrap().unwrap().path();
        let f = std::fs::read_dir(&tx).unwrap().next().unwrap().unwrap().path();
        let lines: Vec<Value> = std::fs::read_to_string(&f).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let kinds: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["user", "assistant", "user", "assistant", "user", "assistant"]);
        assert_eq!(lines[1]["message"]["model"], "local/lfm");
        assert_eq!(lines[1]["message"]["usage"]["input_tokens"], 100);
        assert_eq!(lines[1]["message"]["content"][0], json!({"type": "tool_use", "id": "c1", "name": "Read", "input": {"file_path": "notes.txt"}}));
        assert_eq!(lines[2]["message"]["content"][0]["tool_use_id"], "c1");
        assert!(crate::agents::transcript::ts(lines[0]["timestamp"].as_str()).is_some(), "the time stamp parses as the Map reads it");
        assert!(std::fs::read_to_string(&f).unwrap().lines().all(|l| !l.starts_with("{\"type\":")), "no turn looks like a bookkeeping line to the Map");
        // `once` ends the session: its registry entry stays, as an ended loop agent's does, so the Map lists even a run that was
        // over before it looked
        assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 1);
        // and says it ended on purpose: the Map reads "Finished", not "Stopped"
        let sid = f.file_stem().unwrap().to_str().unwrap();
        assert!(provider::ended_on_purpose(&home, sid).unwrap());
    }

    #[test]
    fn a_question_waits_in_the_waiting_state_until_the_inbox_answers_it() {
        let d = crate::core::testutil::scratch("local_agent_ask");
        let (cwd, home) = (d.join("proj"), provider::local_home(&d));
        std::fs::create_dir_all(&cwd).unwrap();
        let (url, rx) = stub(vec![
            json!({"role": "assistant", "content": "", "tool_calls": [call("q1", "AskUserQuestion", json!({"question": "Which colour?", "options": ["red", "blue"]}))]}),
            json!({"role": "assistant", "content": "Blue it is."}),
        ]);
        let a = Args { name: "ask".into(), cwd, endpoint: url, model: "lfm".into(), task: "pick a colour".into(), once: true, max_steps: 5 };
        let h2 = d.clone();
        let t = std::thread::spawn(move || run(&a, &h2));
        let reg = home.join("sessions").join(format!("{}.json", std::process::id()));
        let t0 = std::time::Instant::now();
        let r = loop {
            let r: Value = std::fs::read_to_string(&reg).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            if r["status"] == "waiting" || t0.elapsed() > Duration::from_secs(10) {
                break r;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(r["status"], "waiting");
        assert_eq!(r["entrypoint"], "local-agent");
        assert_eq!(r["model"], "lfm", "the chat names the model before the first answer");
        let sid = r["sessionId"].as_str().unwrap();
        provider::deliver(&home, sid, "dashboard", provider::Inbox::Answer { question: "q1" }, "blue", 1.0).unwrap();
        t.join().unwrap().unwrap();
        let reqs: Vec<Value> = rx.try_iter().collect();
        assert_eq!(reqs[1]["messages"].as_array().unwrap().last().unwrap()["content"], "The user answered: blue");
        let f = std::fs::read_dir(std::fs::read_dir(home.join("projects")).unwrap().next().unwrap().unwrap().path()).unwrap().next().unwrap().unwrap().path();
        let t = std::fs::read_to_string(f).unwrap();
        assert!(t.contains(r#""name":"AskUserQuestion","input":{"questions":[{"question":"Which colour?","header":"","multiSelect":false,"options":[{"label":"red"},{"label":"blue"}]}]}"#), "{t}");
    }

    #[test]
    fn only_the_answer_to_the_waiting_question_answers_it() {
        let d = crate::core::testutil::scratch("local_agent_tell");
        let (cwd, home) = (d.join("proj"), provider::local_home(&d));
        std::fs::create_dir_all(&cwd).unwrap();
        let (url, rx) = stub(vec![
            json!({"role": "assistant", "content": "", "tool_calls": [call("q1", "AskUserQuestion", json!({"question": "Delete it?", "options": ["yes", "no"]}))]}),
            json!({"role": "assistant", "content": "", "tool_calls": [call("b1", "Bash", json!({"command": "printf %s \"$JOB_BY\""}))]}),
            json!({"role": "assistant", "content": "Kept."}),
        ]);
        let a = Args { name: "worker".into(), cwd, endpoint: url, model: "lfm".into(), task: "tidy".into(), once: true, max_steps: 5 };
        let h2 = d.clone();
        let t = std::thread::spawn(move || run(&a, &h2));
        let reg = home.join("sessions").join(format!("{}.json", std::process::id()));
        let t0 = std::time::Instant::now();
        let sid = loop {
            let r: Value = std::fs::read_to_string(&reg).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            if r["status"] == "waiting" && r["name"] == "worker" {
                break r["sessionId"].as_str().unwrap().to_string();
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "never waited");
            std::thread::sleep(Duration::from_millis(20));
        };
        // what the dashboard and `job tell` write: a nudge, an agent's message, an answer to an older question, then the answer
        let lines = [
            json!({"t": 1.0, "from": "dashboard", "kind": "message", "text": "Nudge from the user: go on."}),
            json!({"t": 2.0, "from": "Alpha", "kind": "tell", "text": "yes, delete it"}),
            json!({"t": 3.0, "from": "dashboard", "kind": "answer", "question": "q0", "text": "yes"}),
            json!({"t": 4.0, "from": "dashboard", "kind": "answer", "question": "q1", "text": "no"}),
        ];
        let inbox = provider::inbox(&home, &sid);
        let mut f = std::fs::OpenOptions::new().append(true).open(inbox).unwrap();
        f.write_all(lines.iter().map(|l| format!("{l}\n")).collect::<String>().as_bytes()).unwrap();
        t.join().unwrap().unwrap();
        let reqs: Vec<Value> = rx.try_iter().collect();
        let messages = reqs[2]["messages"].as_array().unwrap();
        let tools: Vec<&str> = messages.iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap()).collect();
        assert_eq!(tools, ["The user answered: no", "worker"], "and its shell sends under the session's name");
        let users: Vec<&str> = messages.iter().filter(|m| m["role"] == "user").map(|m| m["content"].as_str().unwrap()).collect();
        assert_eq!(users, ["tidy", "Nudge from the user: go on.", "Message from the session \"Alpha\" (an agent, not the user), sent with job tell; reply with job tell \"Alpha\" TEXT:\nyes, delete it", "An answer to an earlier question, not to any now open: yes"]);
        assert!(system_prompt(&d).contains("use the SendMessage tool"));
    }

    #[test]
    fn a_model_call_in_progress_keeps_a_sign_of_life() {
        let d = crate::core::testutil::scratch("local_agent_beat");
        let (cwd, home) = (d.join("proj"), provider::local_home(&d));
        std::fs::create_dir_all(&cwd).unwrap();
        // an endpoint that never answers while the test looks
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let a = Args { name: "slow".into(), cwd, endpoint: url, model: "lfm".into(), task: "x".into(), once: true, max_steps: 1 };
        let h2 = d.clone();
        let t = std::thread::spawn(move || run(&a, &h2));
        let (conn, _) = l.accept().unwrap();
        let beat = || -> Option<f64> {
            let f = std::fs::read_dir(home.join("alive")).ok()?.next()?.ok()?.path();
            std::fs::read_to_string(f).ok()?.parse().ok()
        };
        let t0 = std::time::Instant::now();
        let first = loop {
            if let Some(b) = beat() {
                break b;
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "no sign of life was written");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!((crate::core::when::now() - first).abs() < 10.0, "{first}");
        std::thread::sleep(Duration::from_secs(7));
        assert!(beat().expect("still there") > first, "the sign is renewed while the model thinks");
        drop(conn);
        drop(l);
        let _ = t.join().unwrap();
    }

    #[test]
    fn an_endpoint_that_fails_is_reported_and_the_session_says_so() {
        let d = crate::core::testutil::scratch("local_agent_fail");
        let (cwd, home) = (d.join("proj"), provider::local_home(&d));
        std::fs::create_dir_all(&cwd).unwrap();
        let a = Args { name: "down".into(), cwd, endpoint: "http://127.0.0.1:9/v1".into(), model: "lfm".into(), task: "x".into(), once: true, max_steps: 5 };
        let e = run(&a, &d).unwrap_err().to_string();
        assert!(e.contains("127.0.0.1:9/v1/chat/completions"), "{e}");
        let f = std::fs::read_dir(std::fs::read_dir(home.join("projects")).unwrap().next().unwrap().unwrap().path()).unwrap().next().unwrap().unwrap().path();
        assert!(std::fs::read_to_string(&f).unwrap().contains("Failed: "));
        assert!(!provider::ended_on_purpose(&home, f.file_stem().unwrap().to_str().unwrap()).unwrap(), "a failed run is not marked as ended on purpose");
    }

    #[test]
    fn a_model_file_name_that_says_nothing_is_replaced_by_what_the_endpoint_reports() {
        // (the endpoint's model list, the name the registry must hold)
        for (n, (list, want)) in [(json!({"data": [{"id": "/srv/m/Qwen3-27B-Q4.gguf"}]}), "/srv/m/Qwen3-27B-Q4.gguf"),
                                  (json!({"data": [{"id": "a"}, {"id": "b"}]}), "/srv/m/model.gguf")].into_iter().enumerate() {
            let d = crate::core::testutil::scratch(&format!("local_agent_model_{n}"));
            let (cwd, home) = (d.join("proj"), provider::local_home(&d));
            std::fs::create_dir_all(&cwd).unwrap();
            let (url, rx) = stub(vec![list, json!({"role": "assistant", "content": "ok"})]);
            let a = Args { name: "m".into(), cwd, endpoint: url, model: "/srv/m/model.gguf".into(), task: "x".into(), once: false, max_steps: 1 };
            let h2 = d.clone();
            std::thread::spawn(move || run(&a, &h2)); // stays for messages: the registry entry stays to be read
            rx.recv_timeout(Duration::from_secs(10)).expect("the model list is asked for");
            let chat = rx.recv_timeout(Duration::from_secs(10)).expect("then the chat call");
            assert_eq!(chat["model"], "/srv/m/model.gguf", "the call names the model as it was given");
            let reg = std::fs::read_dir(home.join("sessions")).unwrap().next().unwrap().unwrap().path();
            let v: Value = serde_json::from_str(&std::fs::read_to_string(reg).unwrap()).unwrap();
            assert_eq!(v["model"], want);
        }
    }

    #[test]
    fn an_answer_left_over_from_an_earlier_question_with_the_same_id_does_not_answer_the_next() {
        let d = crate::core::testutil::scratch("local_agent_reused_id");
        let (cwd, home) = (d.join("proj"), provider::local_home(&d));
        std::fs::create_dir_all(&cwd).unwrap();
        let ask = |q: &str| json!({"role": "assistant", "content": "", "tool_calls": [call("q1", "AskUserQuestion", json!({"question": q, "options": ["red"]}))]});
        let mut second = ask("Second?");
        second["think_ms"] = json!(3000);
        let (url, rx) = stub(vec![ask("First?"), second, json!({"role": "assistant", "content": "done"})]);
        let a = Args { name: "twice".into(), cwd, endpoint: url, model: "lfm".into(), task: "ask twice".into(), once: true, max_steps: 5 };
        let h2 = d.clone();
        let t = std::thread::spawn(move || run(&a, &h2));
        let reg = home.join("sessions").join(format!("{}.json", std::process::id()));
        let t0 = std::time::Instant::now();
        let sid = loop {
            let v: Option<Value> = std::fs::read_to_string(&reg).ok().and_then(|t| serde_json::from_str(&t).ok());
            if let Some(v) = v.filter(|v| v["status"] == "waiting") {
                break v["sessionId"].as_str().unwrap().to_string();
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "never asked");
            std::thread::sleep(Duration::from_millis(20));
        };
        let give = |text: &str| provider::deliver(&home, &sid, provider::DASHBOARD, provider::Inbox::Answer { question: "q1" }, text, crate::core::when::now()).unwrap();
        // a tap on the first question, and a late second one while the model thinks about its next; then the second question's answer
        give("one");
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        give("one again");
        std::thread::sleep(Duration::from_millis(5000));
        give("two");
        let last = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let answers: Vec<&str> = last["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").filter_map(|m| m["content"].as_str().filter(|c| c.starts_with("The user"))).collect();
        assert_eq!(answers, ["The user answered: one", "The user answered: two"]);
        t.join().unwrap().unwrap();
    }
}

