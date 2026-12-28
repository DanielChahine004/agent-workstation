//! `job mcp`: a minimal read-only MCP server over stdio (job.py `cmd_mcp`, `read_tool_call`, `READ_TOOLS`). Tools: `jobs_status`,
//! `agents_status`, `questions_status`, `job_log`.

use super::status::open_questions;
use crate::cli::ctx::{Ctx, Res};
use crate::cli::out::py_json;
use crate::core::units::fmt_dur;
use crate::core::when;
use crate::run::reason::tail_text;
use crate::web::sample::Sampler;
use serde_json::{json, Map, Value};
use std::io::BufRead;

fn read_tools() -> Value {
    let ro = json!({"readOnlyHint": true});
    let none = json!({"type": "object", "properties": {}});
    json!([
        {"name": "jobs_status", "description": "Live status of the shared WSL workload manager: machine load, every running/queued/recent job (project, who started it, why, CPU cores, memory, GPU), per-project totals, and heavy processes running outside the manager.", "annotations": ro, "inputSchema": none},
        {"name": "agents_status", "description": "Live Claude Code sessions on this PC (Windows and WSL): state, current tool, context use, projects they are working in, linked jobs, cache timers, and edit collisions between agents. Without ctx_hist and recent.", "annotations": ro, "inputSchema": none},
        {"name": "questions_status", "description": "AskUserQuestion prompts currently open in Claude Code sessions: agent, question(s), options, when it opened, link.", "annotations": ro, "inputSchema": none},
        {"name": "job_log", "description": "Last lines of one job's log.", "annotations": ro, "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}, "lines": {"type": "integer", "default": 200}}, "required": ["id"]}},
    ])
}

/// A running job's time left (fmt_dur): its progress estimate, else its --eta minus the time it has run; "past its estimate" when that
/// is below zero; None when unknown.
fn time_left_text(j: &Value) -> Option<String> {
    let left = j.get("progress").and_then(|p| p.get("left")).and_then(Value::as_f64);
    let left = match left {
        Some(l) => l,
        None => {
            let eta = j.get("eta").and_then(Value::as_str).and_then(when::eta_seconds)?;
            let el = j.get("elapsed").and_then(Value::as_f64)?;
            if eta - el < 0.0 {
                return Some("past its estimate".into());
            }
            eta - el
        }
    };
    Some(fmt_dur(Some(left.max(0.0))))
}

/// Keeps the files of an agent record's `edits` (`{path: time}`) edited in the hour before `now`: the record itself goes back an
/// hour from its newest edit.
fn last_hour_edits(edits: &mut Map<String, Value>, now: f64) {
    edits.retain(|_, t| t.as_f64().expect("an edit has a time") >= now - 3600.0);
}

struct Reader<'a> {
    ctx: &'a Ctx,
    sampler: Sampler,
    agents: crate::agents::scan::Agents,
}

impl Reader<'_> {
    /// The status as Python's `Sampler.status()` has it: the sample without the server-only parts (the history and the idle switch).
    fn status(&mut self) -> Result<Map<String, Value>, String> {
        let s = self.sampler.sample(self.ctx, &self.agents).map_err(|f| crate::cli::ctx::describe(&f))?;
        let mut v = s.v.clone();
        v.remove("history");
        v.remove("auto_held");
        Ok(v)
    }

    fn call(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        let wrap = |v: Value| json!({"content": [{"type": "text", "text": py_json(&v, None)}], "structuredContent": v});
        match name {
            "jobs_status" => {
                let mut st = self.status()?;
                let jobs: Vec<Value> = st["jobs"].as_array().into_iter().flatten().map(|j| { // fallback: a status with no jobs list has no jobs to show
                    let mut j = j.clone();
                    if j["state"] == "running" {
                        j["left"] = time_left_text(&j).map_or(Value::Null, Value::String); // fallback: a job with no time left shows null
                    }
                    j
                }).collect();
                st.insert("jobs".into(), Value::Array(jobs));
                Ok(wrap(Value::Object(st)))
            }
            "agents_status" => {
                let st = self.status()?;
                let now = st.get("t").and_then(Value::as_f64).ok_or("the status has no time")?;
                let agents: Vec<Value> = st["agents"].as_array().into_iter().flatten().map(|a| { // fallback: a status with no agents list has no agents to show
                    let mut m: Map<String, Value> = a.as_object().into_iter().flatten().filter(|(k, _)| *k != "ctx_hist" && *k != "recent").map(|(k, v)| (k.clone(), v.clone())).collect(); // fallback: an agent that is not an object has no fields to copy
                    if let Some(s) = a.get("status_since").and_then(Value::as_f64) {
                        m.insert("status_for".into(), json!(fmt_dur(Some(s))));
                    }
                    if let Some(e) = m.get_mut("edits").and_then(Value::as_object_mut) {
                        last_hour_edits(e, now);
                    }
                    Value::Object(m)
                }).collect();
                Ok(wrap(json!({"agents": agents, "agent_collisions": st["agent_collisions"]})))
            }
            "questions_status" => {
                let st = self.status()?;
                let agents: Vec<Value> = st["agents"].as_array().cloned().unwrap_or_default(); // fallback: a status with no agent list has no questions
                Ok(wrap(json!({"open": open_questions(&agents)})))
            }
            "job_log" => {
                let id = args.get("id").map_or_else(String::new, |v| v.as_str().map_or_else(|| v.to_string(), String::from)); // fallback: a missing id argument is empty text, which the check below refuses
                if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c) || c == b'-') {
                    return Err("bad job id".into());
                }
                let n = args.get("lines").and_then(Value::as_i64).unwrap_or(200).clamp(1, 5000) as usize; // fallback: Python does the same: no line count means 200
                Ok(json!({"content": [{"type": "text", "text": tail_text(&self.ctx.state.log_path(&id), n)}]}))
            }
            other => Err(format!("unknown tool {other}")),
        }
    }
}

/// One request of the protocol: the answer line to print, or None for a notification and for anything that is not a request.
pub fn answer(msg: &Value, call: &mut dyn FnMut(&str, &Value) -> Result<Value, String>) -> Option<Value> {
    let m = msg.as_object()?; // a batch is not used by MCP clients; never crash the server
    let mid = m.get("id").filter(|i| !i.is_null())?; // no id: a notification
    let method = m.get("method").and_then(Value::as_str).unwrap_or(""); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
    let params = m.get("params").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({})); // fallback: Python does the same: no params reads as empty
    let result = match method {
        "initialize" => json!({"protocolVersion": params.get("protocolVersion").cloned().unwrap_or_else(|| json!("2025-06-18")), "capabilities": {"tools": {}}, "serverInfo": {"name": "jobs", "version": "1.0"}}), // fallback: Python does the same: no client version is answered with 2025-06-18
        "tools/list" => json!({"tools": read_tools()}),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or(""); // fallback: a missing or non-text field reads as empty, as Python's `.get(k) or ''`
            let args = params.get("arguments").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({})); // fallback: Python does the same: no arguments reads as empty
            match call(name, &args) {
                Ok(v) => v,
                Err(e) => json!({"content": [{"type": "text", "text": format!("error: {e}")}], "isError": true}),
            }
        }
        "ping" => json!({}),
        _ => return Some(json!({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": format!("no method {method}")}})),
    };
    Some(json!({"jsonrpc": "2.0", "id": mid, "result": result}))
}

pub fn cmd_mcp(ctx: &Ctx) -> Res<i32> {
    let places = std::sync::Arc::new(crate::agents::project::Places::from_config(&ctx.cfg, &ctx.home));
    let mut r = Reader { ctx, sampler: Sampler::new(when::now(), std::sync::Arc::new(crate::web::machine::Storage::system(ctx))), agents: crate::agents::scan::Agents::new(places, ctx.state.clone()) };
    for line in std::io::stdin().lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                eprintln!("job mcp: cannot read standard input: {e}");
                break;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else { continue }; // fallback: Python does the same: a line that is not JSON is skipped
        if let Some(a) = answer(&msg, &mut |n, a| r.call(n, a)) {
            println!("{}", py_json(&a, None));
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_protocol_answers_as_python_does() {
        let mut ok = |_: &str, _: &Value| -> Result<Value, String> { Ok(json!({"content": [{"type": "text", "text": "x"}]})) };
        let a = answer(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}), &mut ok).unwrap();
        assert_eq!(a, json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "jobs", "version": "1.0"}}}));
        let a = answer(&json!({"id": 2, "method": "initialize"}), &mut ok).unwrap();
        assert_eq!(a["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(answer(&json!({"method": "notifications/initialized"}), &mut ok), None);
        assert_eq!(answer(&json!([1]), &mut ok), None);
        assert_eq!(answer(&json!({"id": 3, "method": "ping"}), &mut ok).unwrap()["result"], json!({}));
        let a = answer(&json!({"id": 4, "method": "nope"}), &mut ok).unwrap();
        assert_eq!(a["error"], json!({"code": -32601, "message": "no method nope"}));
        let names: Vec<String> = answer(&json!({"id": 5, "method": "tools/list"}), &mut ok).unwrap()["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["jobs_status", "agents_status", "questions_status", "job_log"]);
        let mut bad = |_: &str, _: &Value| -> Result<Value, String> { Err("bad job id".into()) };
        let a = answer(&json!({"id": 6, "method": "tools/call", "params": {"name": "job_log", "arguments": {"id": "../x"}}}), &mut bad).unwrap();
        assert_eq!(a["result"], json!({"content": [{"type": "text", "text": "error: bad job id"}], "isError": true}));
    }

    #[test]
    fn edits_over_an_hour_old_are_left_out() {
        let mut e = json!({"new.py": 9000.0, "edge.py": 6400.0, "old.py": 6399.0}).as_object().unwrap().clone();
        last_hour_edits(&mut e, 10000.0);
        assert_eq!(Value::Object(e), json!({"new.py": 9000.0, "edge.py": 6400.0}));
    }

    #[test]
    fn time_left_follows_the_progress_then_the_eta() {
        assert_eq!(time_left_text(&json!({"progress": {"left": 125.0}})).as_deref(), Some("2m05s"));
        assert_eq!(time_left_text(&json!({"eta": "10m", "elapsed": 100.0})).as_deref(), Some("8m20s"));
        assert_eq!(time_left_text(&json!({"eta": "1m", "elapsed": 100.0})).as_deref(), Some("past its estimate"));
        assert_eq!(time_left_text(&json!({})), None);
    }
}
