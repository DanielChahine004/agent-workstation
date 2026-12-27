//! What only the user's own tap may answer: an answer that arrives by voice is refused when what it answers, or the answer itself,
//! names an action that is hard to undo or reaches other people. The word list is the asking hook's `IRREVERSIBLE`
//! (`voice_answer_hook.py`); the test below compares the two when `TAP_ONLY_HOOK_FILE` names that file.

use regex::Regex;
use std::sync::OnceLock;

/// Matched without case.
const PATTERN: &str = concat!(
    r"\b(merg\w*|delet\w*|remov\w*|wipe\w*|drop\w*|force[- ]?push\w*|--force|force\b|rewrit\w* history|",
    r"reset --hard|migrat\w*|upstream|post\w*|publish\w*|shut ?down|wsl --shutdown|stop\w* .{0,20}jobs?|",
    r"--force-mem|objectives?)\b",
);

/// Who sent an answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum By {
    /// The user's tap in the page.
    Tap,
    /// Anything that came through the voice connector.
    Voice,
}

/// True when any of the texts names an irreversible or outward action, so only a tap may answer.
pub fn needs_tap(texts: &[&str]) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(&format!("(?i){PATTERN}")).expect("fixed pattern"));
    texts.iter().any(|t| r.is_match(t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_one_text_is_enough_and_word_starts_count() {
        for t in ["Merge it?", "deleted", "Force-push?", "force push", "run with --force-mem", "wsl --shutdown", "stop the other jobs", "change the OBJECTIVE", "Update the objectives."] {
            assert!(needs_tap(&["harmless", t]), "{t}");
        }
        assert!(!needs_tap(&["Which way?", "left", "emerge", "enforced", "compost"]));
        assert!(!needs_tap(&[]));
    }

    #[test]
    fn the_pattern_is_the_hooks() {
        let Some(path) = std::env::var_os("TAP_ONLY_HOOK_FILE") else {
            eprintln!("skipped: TAP_ONLY_HOOK_FILE is unset, so the pattern is not compared with the hook's file");
            return;
        };
        let src = std::fs::read_to_string(&path).expect("TAP_ONLY_HOOK_FILE is readable");
        let call = src.split_once("IRREVERSIBLE = re.compile(").expect("the hook defines IRREVERSIBLE").1;
        let (strings, _) = call.split_once("re.I)").expect("the hook matches without case");
        // the Python raw strings r"..." of the call, joined
        let theirs: String = strings.lines().filter_map(|l| l.trim().strip_prefix("r\"")).map(|l| &l[..l.rfind('"').expect("a closed string")]).collect();
        assert_eq!(PATTERN, theirs);
    }
}
