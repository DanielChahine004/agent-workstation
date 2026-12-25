//! A reviewing agent's transcript, for the 2-hour gate of `job run` (`run::review`): its brief, its final report and the
//! files it wrote. Claude Code's layout, which the local agents write too (`agents::provider`): a subagent in
//! `<home>/projects/<folder>/<session>/subagents[/workflows/<run>]/agent-<id>.jsonl`, a whole session in
//! `<home>/projects/<folder>/<session>.jsonl`. A provider with another layout adds its reader here.

use super::project::Places;
use super::text::{prompt_text, EDIT_TOOLS};
use super::transcript::ts;
use serde_json::Value;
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
    /// The first prompt.
    pub brief: Option<String>,
    /// The final report and when it was given; None while the agent works.
    pub report: Option<(String, f64)>,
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
    let mut handed = false;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let d: Value = match serde_json::from_str(line) {
            Ok(d) => d,
            // the last line of a transcript being written: what it holds is not said yet, so the review has not ended
            // fallback: a half-written last line is not read; the review counts as not ended, which the gate refuses
            Err(_) if !line.ends_with('\n') => {
                t.report = None;
                break;
            }
            Err(e) => return Err(format!("{} line {}: {e}", path.display(), n + 1)),
        };
        let content = &d["message"]["content"];
        let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default(); // fallback: a plain text has no blocks
        let at = || ts(d["timestamp"].as_str()).ok_or_else(|| format!("{} line {}: no timestamp", path.display(), n + 1));
        match d["type"].as_str() {
            Some("user") if d["isMeta"] != true && !blocks.iter().any(|b| b["type"] == "tool_result") => {
                // a subagent's first prompt is its brief as written, whatever it starts with
                if t.agent_type.is_some() && t.brief.is_none() {
                    let texts: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
                    t.brief = Some(content.as_str().map_or_else(|| texts.join("\n"), String::from)); // fallback: not a plain text is a list of blocks
                }
                // wrappers, notices and summaries are no prompts
                let Some(said) = prompt_text(content) else { continue };
                // a new prompt: what was reported before it is not the end of this work
                (t.report, handed) = (None, false);
                t.brief.get_or_insert(said);
            }
            Some("assistant") => {
                for b in blocks.iter().filter(|b| b["type"] == "tool_use") {
                    let name = b["name"].as_str().unwrap_or(""); // fallback: a call with no name is none of the names looked for
                    if EDIT_TOOLS.contains(&name) {
                        t.wrote.extend(["file_path", "notebook_path"].iter().filter_map(|k| b["input"][k].as_str()).map(String::from));
                    }
                    if name == "SubagentHandback" {
                        let message = b["input"]["message"].as_str().ok_or_else(|| format!("{} line {}: a report with no text", path.display(), n + 1))?;
                        (t.report, handed) = (Some((message.to_string(), at()?)), true);
                    } else {
                        (t.report, handed) = (None, false);
                    }
                }
                if !handed && d["message"]["stop_reason"] == "end_turn" && d["isApiErrorMessage"] != true {
                    let said: Vec<&str> = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
                    if !said.is_empty() {
                        t.report = Some((said.join("\n"), at()?));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(t)
}
