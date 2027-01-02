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

    // The words of the phone connector's list and their verdicts, ported one for one from its tests; a change to either list
    // belongs in both.
    const WARNS: &[&str] = &[
        "merge", "Merged", "merging the branch", "delete", "deletion", "remove", "removal", "wipe", "wiping the disk", "drop the branch",
        "drop the data", "the branch is dropped", "drop it", "Drop", "force-push", "force push", "force-pushed", "force the push",
        "push --force", "git push with --force-with-lease", "rewrite history", "rewriting the git history", "reset --hard",
        "a hard reset", "post upstream", "upstreaming", "post it to the PR", "posting the comment", "publish", "publishes",
        "migrate", "data migration", "shut down", "shutting down", "shut WSL down", "wsl --shutdown", "stop the jobs",
        "stopping all jobs", "kill the job", "--force-mem", "run it with --force-mem",
        "Merge the branch now?", "Delete the old runs?", "Force-push", "Post to upstream", "Delete them",
        // not in the connector's tests: its pattern misses this one
        "git push -f",
    ];
    const SILENT: &[&str] = &[
        "objective", "the project objectives", "force a rerun", "brute force", "drop the idea", "dropdown", "a dropdown menu",
        "postpone", "postprocess", "post-processing", "post processing", "post-mortem", "posterior", "start it now", "emerged",
        "Shall the new session draft the objective for your project?",
    ];

    #[test]
    fn each_word_of_the_rule_has_its_verdict() {
        let missed: Vec<&str> = WARNS.iter().copied().filter(|t| !needs_tap(&[t])).collect();
        let warned: Vec<&str> = SILENT.iter().copied().filter(|t| needs_tap(&[t])).collect();
        assert!(missed.is_empty() && warned.is_empty(), "no warning for {missed:?}; a warning for {warned:?}");
    }

    #[test]
    fn any_one_text_is_enough_and_word_starts_count() {
        for t in ["Merge it?", "deleted", "Force-push?", "run with --force-mem", "wsl --shutdown", "stop the other jobs"] {
            assert!(needs_tap(&["harmless", t]), "{t}");
        }
        assert!(!needs_tap(&["Which way?", "left", "emerge", "enforced", "compost"]));
        assert!(!needs_tap(&[]));
    }
}
