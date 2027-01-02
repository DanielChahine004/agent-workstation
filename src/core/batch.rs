//! Which planned steps one tap may approve together: only those the session marked `in_repo` (the plan reads and writes inside
//! its own repo), and then only if no text in the step matches a deny word, a second guard against a wrong mark. The deny words
//! are those that already need a tap rather than a voice (`tap_only`) and `MORE`. A match errs towards one at a time.

use super::tap_only;
use regex::Regex;
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use std::sync::OnceLock;

/// Matched in lower-cased text with `_` read as a space. The first group counts inside a word too (resubmit, unsealed, repost),
/// the second only at the start of a word.
const MORE: &str = concat!(
    r"(?s)(?:seal|submit|submiss|post|send)",
    r"|(?:^|[^a-z0-9])(?:",
    // removing and overwriting
    r"rm\b|clean|prun|clear|overwrit|truncat|discard|replac|eras|purg|wip(?:e|es|ed|ing)\b|kill|cancel|halt|stop\w*\b.*\bjobs?\b|",
    r"rewrit|squash|amend|push|",
    // reaching people
    r"prs?\b|pull[- ]?request|issue|comment|shar(?:e|es|ed|ing)\b|notif|messag|mail|e-?mail|tell|told\b|ask(?:s|ed|ing)?\b|invit|",
    r"request\w* (?:a )?review|review request|tweet|sent\b|repl(?:y|ies|ied|ying)\b|",
    // making things public
    r"upload|releas|tag(?:s|ged|ging)?\b|deploy|public|expos|",
    // spending
    r"spend|spent\b|pay(?:s|ing|ments?)?\b|paid\b|buy|bought\b|purchas|credits?\b|rent(?:s|ed|ing|al)?\b|subscri|upgrad|",
    // the objective
    r"objectives?\b|goals?\b|done line|",
    // wider than the tap-only list: one tap for many plans takes no chance on these
    r"force\b|drop|",
    // held-out data
    r"test[- ]?sets?\b|ground[- ]?truth|unblind|hidden|withh[eo]ld|held[- ]?out|hold[- ]?out",
    r")|\$ ?[0-9]|/dev/null",
);

/// Every string anywhere in the step: a field added later is read without being listed here.
fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(m) => m.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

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
    if step.get("in_repo") != Some(&Value::Bool(true)) {
        return Some("is not marked in_repo: approve it on its own");
    }
    static R: OnceLock<Regex> = OnceLock::new();
    let more = R.get_or_init(|| Regex::new(MORE).expect("fixed pattern"));
    let mut found = vec![];
    step.values().for_each(|v| strings(v, &mut found));
    // `data_sealed/` names a sealed folder: an underscore separates words here
    let texts: Vec<String> = found.iter().map(|t| t.replace('_', " ").to_lowercase()).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    if tap_only::needs_tap(&texts) || texts.iter().any(|t| more.is_match(t)) {
        return Some("names something hard to undo or outside the repo: approve it on its own");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_with_a_destructive_command_is_approved_on_its_own() {
        for plan in ["git push -f", "push -f origin main", "git push -fu origin x", "rm -rf runs", "git branch -D old", "git branch -d old", "git clean -fd"] {
            let step = serde_json::json!({"state": "planned", "in_repo": true, "plan": plan});
            assert!(why_not(step.as_object().expect("an object")).is_some(), "{plan}");
        }
    }

    #[test]
    fn a_plan_that_forces_or_drops_is_approved_on_its_own() {
        for plan in ["time both", "force a rerun", "drop the slow kernel"] {
            let step = serde_json::json!({"state": "planned", "in_repo": true, "plan": plan});
            let why = why_not(step.as_object().expect("an object"));
            assert_eq!(why.is_some(), plan != "time both", "{plan}: {why:?}");
        }
    }
}
