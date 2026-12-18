//! Messages to a Claude session: what the CI watcher and the upstream wake-up send. The delivery itself (`nudge_send`, `say_request`)
//! belongs to the nudge code (`web::nudge::NudgeCourier`, plugged in by `App::wire`); this part holds only the trait, and `Unwired` for
//! a server (or a test) that has not plugged one in.

use serde_json::Value;

/// How one delivery ended (job.py `ci_deliver`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// No answer in time: delivered unknown, never resent.
    Sending,
    /// Nothing was sent (no such session, a gap, a refusal): retried, no try counted.
    Unsent,
    /// A send failed: counts a try.
    Failed,
}

pub trait Courier: Send + Sync {
    /// One message to the session titled `title` (Python `say_request` with `prefix` and `edited`): status and the reason.
    fn say(&self, title: &str, text: &str, prefix: &str, edited: &str) -> (Delivery, String);
    /// One message to `agent` (an entry of the dashboard's session list), kind `kind` (Python `nudge_send`): Err is why not.
    fn nudge(&self, agent: &Value, text: &str, kind: &str) -> Result<(), String>;
}

/// The courier of a server whose nudge code is not plugged in: every send fails loudly and says why.
pub struct Unwired;

const WHY: &str = "sending to a session is not wired in this server (App::wire was not called)";

impl Courier for Unwired {
    fn say(&self, _title: &str, _text: &str, _prefix: &str, _edited: &str) -> (Delivery, String) {
        (Delivery::Unsent, WHY.into())
    }

    fn nudge(&self, _agent: &Value, _text: &str, _kind: &str) -> Result<(), String> {
        Err(WHY.into())
    }
}
