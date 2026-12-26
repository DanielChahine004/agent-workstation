//! The id of an agent session, as Claude Code gives it to the commands it runs.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub String);

impl SessionId {
    /// The session this command runs in (`CLAUDE_CODE_SESSION_ID`, as job records take it); None when no session runs it.
    pub fn calling() -> Option<SessionId> {
        super::config::real_env("CLAUDE_CODE_SESSION_ID").filter(|s| !s.is_empty()).map(SessionId)
    }
}
