//! Providers other than Claude Code. A local-model agent (`job agent`) keeps its sessions in a folder of its own, laid out as a
//! `.claude` folder is (`sessions/<pid>.json`, `projects/<slug>/<sid>.jsonl`), so the Map, the Now line, the phone's questions and the
//! token ledger read it with the code they use for Claude. Messages reach it through `inbox/<sid>.jsonl`, which it reads between turns.

use crate::core::error::{Error, Result};
use serde_json::json;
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
