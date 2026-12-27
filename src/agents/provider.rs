//! Providers other than Claude Code. A local-model agent (`job agent`) keeps its sessions in a folder of its own, laid out as a
//! `.claude` folder is (`sessions/<pid>.json`, `projects/<slug>/<sid>.jsonl`), so the Map, the Now line, the phone's questions and the
//! token ledger read it with the code they use for Claude. Messages reach it through `inbox/<sid>.jsonl`, which it reads between turns.

use crate::core::error::{Error, Result};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The provider name a local agent writes in its registry entry and the model prefix it writes in its transcript.
pub const LOCAL: &str = "local";

/// The sender of the dashboard's own messages in an inbox (the user's side); `job tell` may not use it.
pub const DASHBOARD: &str = "dashboard";

/// The folder of the local agents' sessions, inside the state folder.
pub fn local_home(state_dir: &Path) -> PathBuf {
    state_dir.join("agents").join(LOCAL)
}

/// The inbox of one local session; it exists from the session's start, so its presence says the session is a local one.
pub fn inbox(home: &Path, sid: &str) -> PathBuf {
    home.join("inbox").join(format!("{sid}.jsonl"))
}

/// True when `sid` names a local agent session (its inbox exists).
pub fn is_local(home: &Path, sid: &str) -> bool {
    !sid.is_empty() && !sid.contains('/') && inbox(home, sid).is_file()
}

/// What an inbox line is. Only an [`Inbox::Answer`] to the question now waiting answers it. The inbox is a file of this account:
/// a process of the same user can forge any line, which is out of scope here.
#[derive(Debug, Clone, Copy)]
pub enum Inbox<'a> {
    /// A message of the dashboard (nudge, message to all, chat, voice relay); its text carries its own first line.
    Message,
    /// Another agent's `job tell`.
    Tell,
    /// The user's answer, given on the dashboard's question route, to the question with this id (the tool call's).
    Answer { question: &'a str },
}

/// Appends one message to a local session's inbox: `{"t": epoch seconds, "from", "kind", "text"}`, an answer also `"question"`.
pub fn deliver(home: &Path, sid: &str, from: &str, kind: Inbox, text: &str, now: f64) -> Result<()> {
    if !is_local(home, sid) {
        return Err(Error::Other(format!("no local agent session {sid}")));
    }
    let p = inbox(home, sid);
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).map_err(|e| Error::Other(format!("cannot open {}: {e}", p.display())))?;
    let mut line = json!({"t": now, "from": from, "text": text});
    match kind {
        Inbox::Message => line["kind"] = json!("message"),
        Inbox::Tell => line["kind"] = json!("tell"),
        Inbox::Answer { question } => {
            line["kind"] = json!("answer");
            line["question"] = json!(question);
        }
    }
    writeln!(f, "{line}").map_err(|e| Error::Other(format!("cannot write {}: {e}", p.display())))
}

/// What a session reads when another agent sends it `text` with `job tell`.
pub fn from_agent(from: &str, text: &str) -> String {
    format!("Message from the session \"{from}\" (an agent, not the user), sent with job tell; reply with job tell \"{from}\" TEXT:\n{text}")
}

/// The sender shown when no session is known by the id a message carries: a raw id is never shown.
pub(crate) const UNKNOWN_SENDER: &str = "another session";

/// The name of the session a sender field means: a session name as it is; an id, or the `session-<8 hex>` form of an unnamed
/// Claude session, the name of the session with that id.
pub(crate) fn sender_name(from: &str, agents: &[Value]) -> String {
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
pub(crate) fn model_name(model: &str) -> String {
    let m = model.strip_prefix(&format!("{}/", LOCAL)).unwrap_or(model); // fallback: a registry entry's model has no provider prefix
    let last = m.rsplit(['/', '\\']).next().unwrap_or(m); // fallback: rsplit always gives a part
    last.strip_suffix(".gguf").unwrap_or(last).to_string() // fallback: a name with no such suffix is shown whole
}

/// A text without the dashboard's own first line.
pub(crate) fn unmarked(text: &str) -> &str {
    for mark in [crate::web::nudge::SAY_PREFIX, crate::web::connector::VOICE_PREFIX] {
        if let Some(rest) = text.strip_prefix(mark).and_then(|r| r.strip_prefix('\n')) {
            return rest;
        }
    }
    text
}

/// `(sender, text)` of a user turn that is another agent's message (`provider::from_agent`).
pub(crate) fn from_peer(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("Message from the session \"")?;
    let (from, rest) = rest.split_once("\" (an agent, not the user)")?;
    Some((from, rest.split_once('\n')?.1))
}

/// A sign of life older than this is silence: the agent writes one every `local_agent::BEAT`.
pub(crate) const SILENT_S: f64 = 30.0;

/// The mark that the session `sid` ended on purpose: its `--once` run succeeded, or the user ended it. A session that is gone
/// without it crashed or was killed.
fn ended_mark(home: &Path, sid: &str) -> PathBuf {
    home.join("ended").join(sid)
}

pub(crate) fn mark_ended(home: &Path, sid: &str) -> Result<()> {
    let p = ended_mark(home, sid);
    std::fs::create_dir_all(home.join("ended")).and_then(|()| std::fs::write(&p, "")).map_err(|e| Error::Other(format!("cannot write {}: {e}", p.display())))
}

/// Takes the mark back: the session was to be ended and did not end.
pub(crate) fn unmark_ended(home: &Path, sid: &str) -> Result<()> {
    let p = ended_mark(home, sid);
    std::fs::remove_file(&p).map_err(|e| Error::Other(format!("cannot remove {}: {e}", p.display())))
}

pub(crate) fn ended_on_purpose(home: &Path, sid: &str) -> Result<bool> {
    let p = ended_mark(home, sid);
    p.try_exists().map_err(|e| Error::Other(format!("cannot look for {}: {e}", p.display())))
}

/// When the local session `sid` last gave a sign of life; none when it records none.
pub(crate) fn last_sign(home: &Path, sid: &str) -> Result<Option<f64>> {
    let p = home.join("alive").join(sid);
    match std::fs::read_to_string(&p) {
        // fallback: a sign caught half-written is none for one poll
        Ok(t) => Ok(t.trim().parse().ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None), // an agent from before signs were written
        Err(e) => Err(Error::Other(format!("cannot read {}: {e}", p.display()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_reaches_only_a_session_whose_inbox_exists() {
        let d = crate::core::testutil::scratch("provider_inbox");
        let home = local_home(&d);
        std::fs::create_dir_all(home.join("inbox")).unwrap();
        std::fs::write(inbox(&home, "s1"), "").unwrap();
        deliver(&home, "s1", "dashboard", Inbox::Message, "hello", 5.0).unwrap();
        let v: serde_json::Value = serde_json::from_str(std::fs::read_to_string(inbox(&home, "s1")).unwrap().trim()).unwrap();
        assert_eq!((v["from"].as_str(), v["text"].as_str()), (Some("dashboard"), Some("hello")));
        assert!(deliver(&home, "s2", "dashboard", Inbox::Message, "hello", 5.0).unwrap_err().to_string().contains("no local agent session s2"));
        assert!(!is_local(&home, "../s1"));
    }
}
