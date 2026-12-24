//! Which planned steps one tap may approve together. A plan that names a merge, a deletion, a force-push, a post or message to
//! someone, spending, sealed or held-out data or the objective, or that sets `reaches_others`, is approved one at a time.
//! The words that already need a tap rather than a voice (`tap_only`) count here too; `MORE` adds the rest.

use super::tap_only;
use regex::Regex;
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use std::sync::OnceLock;

/// Matched without case, at the start of a word.
const MORE: &str = concat!(
    r"(?i)(?:^|[^a-z0-9])(push\w*|send\w*|sent\b|submi(?:t|ss)\w*|repl(?:y|ies|ied|ying)\b|e-?mail\w*|",
    r"spend\w*|spent\b|pay\b|pays\b|paying\b|paid\b|payments?\b|buy\w*|bought\b|purchas\w*|eras\w*|purg\w*|seal\w*|held[- ]?out|hold[- ]?out)",
);

/// The fields of a step the user reads on its row and in its plan.
const READ: [&str; 5] = ["title", "short", "question", "plan", "decides"];

/// A step's content as the page drew it: an approval carries it back, and a step that differs now is not approved.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Rev(pub String);

pub fn rev(step: &Map<String, Value>) -> Rev {
    Rev(Sha1::digest(Value::Object(step.clone()).to_string().as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect())
}

/// Why this step is not approved in a batch; None when it may be.
pub fn why_not(step: &Map<String, Value>) -> Option<&'static str> {
    if step.get("state").and_then(Value::as_str) != Some("planned") || step.contains_key("ok") {
        return Some("is not a plan that waits for approval");
    }
    if step.contains_key("wait") || step.contains_key("reply") {
        return Some("asks something or holds a reply: open it");
    }
    if step.get("reaches_others").is_some_and(|v| *v != Value::Bool(false)) {
        return Some("reaches other people: approve it on its own");
    }
    static R: OnceLock<Regex> = OnceLock::new();
    let more = R.get_or_init(|| Regex::new(MORE).expect("fixed pattern"));
    // `data_sealed/` names a sealed folder: an underscore separates words here
    let texts: Vec<String> = READ.iter().filter_map(|k| step.get(*k).and_then(Value::as_str)).map(|t| t.replace('_', " ")).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    if tap_only::needs_tap(&texts) || texts.iter().any(|t| more.is_match(t)) {
        return Some("names something hard to undo or outside the repo: approve it on its own");
    }
    None
}
