//! A reviewing agent's transcript, for the 2-hour gate of `job run` (`run::review`): when it began, its brief, its final report
//! and the files it wrote. Claude Code's layout, which the local agents write too (`agents::provider`): a subagent in
//! `<home>/projects/<folder>/<session>/subagents[/workflows/<run>]/agent-<id>.jsonl`, a whole session in
//! `<home>/projects/<folder>/<session>.jsonl`. A provider with another layout adds its reader here.

use super::project::Places;
use super::text::{prompt_text, EDIT_TOOLS};
use super::transcript::ts;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The id of an agent (a subagent) or of a session, as its transcript file names it: letters, digits, `-` and `_`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentId(String);

impl AgentId {
    /// `agent-<id>` (the file's name) means `<id>`. None: not an id.
    pub fn parse(s: &str) -> Option<AgentId> {
        let s = s.strip_prefix("agent-").unwrap_or(s); // fallback: an id given without the prefix
        (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then(|| AgentId(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Default)]
pub struct Transcript {
    pub path: PathBuf,
    /// `agentType` of a subagent's meta file; None for a session.
    pub agent_type: Option<String>,
    /// The time of the entry that holds the brief: the review began there. Entries forwarded ahead of it carry older times.
    pub began: Option<f64>,
    /// The first prompt.
    pub brief: Option<String>,
    /// The final report and when it was given; None until it is handed back (see [`read`]).
    pub report: Option<(String, f64)>,
    /// Something was said to the agent after its last report, and no report followed.
    pub reopened: bool,
    /// The files its file-writing tools were called on, as written.
    pub wrote: Vec<String>,
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let fail = |e: std::io::Error| format!("cannot list {}: {e}", dir.display());
    match std::fs::read_dir(dir) {
        Ok(rd) => rd.map(|e| e.map(|e| e.path()).map_err(fail)).collect(),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(vec![]), // fallback: a folder that is not there holds no transcript
        Err(e) => Err(fail(e)),
    }
}

/// The file `name` in `dir` or in a folder at most `depth` below it.
fn below(dir: &Path, name: &str, depth: usize) -> Result<Option<PathBuf>, String> {
    if dir.join(name).is_file() {
        return Ok(Some(dir.join(name)));
    }
    if depth > 0 {
        for d in entries(dir)?.iter().filter(|d| d.is_dir()) {
            if let Some(p) = below(d, name, depth - 1)? {
                return Ok(Some(p));
            }
        }
    }
    Ok(None)
}

/// The folders [`find`] looks in, for the refusal that says so.
pub fn searched(places: &Places) -> String {
    places.session_homes().map(|(_, h)| h.join("projects").display().to_string()).collect::<Vec<_>>().join(", ")
}

/// The transcript of the agent or session `id`, read; None when no session folder holds one.
pub fn find(places: &Places, id: &AgentId) -> Result<Option<Transcript>, String> {
    let (own, sub) = (format!("{}.jsonl", id.0), format!("agent-{}.jsonl", id.0));
    for (_, home) in places.session_homes() {
        for project in entries(&home.join("projects"))? {
            if project.join(&own).is_file() {
                return read(&project.join(&own)).map(Some);
            }
            for session in entries(&project)?.iter().filter(|p| p.is_dir()) {
                // subagents/workflows/<run>/ is two folders down
                if let Some(p) = below(&session.join("subagents"), &sub, 2)? {
                    return read(&p).map(Some);
                }
            }
        }
    }
    Ok(None)
}

/// The tools an agent hands its final report back with, each with the text field that holds the report.
const HAND_BACK: [(&str, &str); 2] = [("SubagentHandback", "message"), ("StructuredOutput", "summary")];

/// The report is the text of the agent's last hand-back with one of [`HAND_BACK`] that succeeded. Plain last text counts only
/// for a transcript that was offered neither tool and whose last turn ended. Anything said to the agent after its report
/// reopens the review until it reports again.
fn read(path: &Path) -> Result<Transcript, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut t = Transcript { path: path.to_path_buf(), ..Transcript::default() };
    let meta = path.with_extension("meta.json");
    match std::fs::read_to_string(&meta) {
        Ok(m) => {
            let m: Value = serde_json::from_str(&m).map_err(|e| format!("{}: {e}", meta.display()))?;
            t.agent_type = m["agentType"].as_str().map(String::from);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // a session has no meta file
        Err(e) => return Err(format!("cannot read {}: {e}", meta.display())),
    }
    // whether a hand-back tool was offered, and the last turn's plain text with its message id
    let mut offered = false;
    let mut plain: Option<(String, String, f64)> = None;
    // hand-backs with no result yet, by the call's id
    let mut handing: HashMap<String, (String, f64)> = HashMap::new();
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let d: Value = match serde_json::from_str(line) {
            Ok(d) => d,
            // fallback: a half-written last line is not read; the review counts as not ended, which the gate refuses
            Err(_) if !line.ends_with('\n') => return Ok(Transcript { report: None, ..t }),
            Err(e) => return Err(format!("{} line {}: {e}", path.display(), n + 1)),
        };
        let content = &d["message"]["content"];
        let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default(); // fallback: a plain text has no blocks
        let at = || ts(d["timestamp"].as_str()).ok_or_else(|| format!("{} line {}: no timestamp", path.display(), n + 1));
        match d["type"].as_str() {
            Some("attachment") if d["attachment"]["type"] == "prompt_snapshot" => {
                let system = d["attachment"]["systemPrompt"].to_string();
                offered |= HAND_BACK.iter().any(|(h, _)| system.contains(h));
            }
            Some("user") if !blocks.iter().any(|b| b["type"] == "tool_result") => {
                let mut said = Vec::new();
                if let Some(s) = content.as_str() {
                    said.push(s.to_string());
                }
                said.extend(blocks.iter().filter_map(|b| b["text"].as_str()).map(String::from));
                let said = said.join("\n");
                let reminder = said.trim_start().starts_with("<system-reminder>");
                if reminder {
                    offered |= HAND_BACK.iter().any(|(h, _)| said.contains(h));
                }
                // a subagent's first prompt is its brief as written, whatever it starts with; a session's skips wrappers
                if t.brief.is_none() && !reminder && d["isMeta"] != true {
                    t.brief = if t.agent_type.is_some() { Some(said) } else { prompt_text(content) };
                    if t.brief.is_some() {
                        t.began = ts(d["timestamp"].as_str());
                    }
                }
                // anything said to the agent after its report, by the harness too, starts new work
                t.reopened |= t.report.is_some() || plain.is_some();
                (t.report, plain) = (None, None);
            }
            Some("user") => {
                for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                    // fallback: a result that names no call answers no hand-back
                    if let Some(report) = handing.remove(b["tool_use_id"].as_str().unwrap_or("")) {
                        if b["is_error"] != true {
                            (t.report, t.reopened) = (Some(report), false);
                        }
                    }
                }
            }
            Some("assistant") => {
                for b in blocks.iter().filter(|b| b["type"] == "tool_use") {
                    let name = b["name"].as_str().unwrap_or(""); // fallback: a call with no name is none of the names looked for
                    if EDIT_TOOLS.contains(&name) {
                        t.wrote.extend(["file_path", "notebook_path"].iter().filter_map(|k| b["input"][k].as_str()).map(String::from));
                    }
                    plain = None;
                    if let Some((_, field)) = HAND_BACK.iter().find(|(tool, _)| *tool == name) {
                        offered = true;
                        // fallback: a call without the field holds no verdict line, which the gate refuses, naming the field
                        let said = b["input"][*field].as_str().unwrap_or("").to_string();
                        let id = b["id"].as_str().ok_or_else(|| format!("{} line {}: a hand-back with no id", path.display(), n + 1))?;
                        handing.insert(id.to_string(), (said, at()?));
                    } else {
                        // it went on working: the report before is not its last word
                        t.report = None;
                    }
                }
                if d["message"]["stop_reason"] == "end_turn" && d["isApiErrorMessage"] != true {
                    let said: Vec<&str> = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
                    if !said.is_empty() {
                        // one message may be written as several entries: all of it is the report
                        let id = d["message"]["id"].as_str().unwrap_or(""); // fallback: entries with no id are one message
                        plain = Some(match plain.take().filter(|(last, ..)| last == id) {
                            Some((id, before, _)) => (id, format!("{before}\n{}", said.join("\n")), at()?),
                            None => (id.to_string(), said.join("\n"), at()?),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    if !offered {
        t.report = plain.map(|(_, said, at)| (said, at));
        t.reopened &= t.report.is_none();
    }
    Ok(t)
}
