//! What only the user's own tap may answer: an answer that arrives by voice is refused when what it answers, or the answer itself,
//! names an action that is hard to undo or reaches other people: a merge; a deletion (delete, remove, wipe, drop of data or a
//! branch, also as a command: `rm -r` or `-f`, `git branch -d` or `-D`, `git clean -f`); a force-push (`push` with `-f` among its short
//! flags too) or history rewrite; an upstream post or publish; a data migration; a shutdown or stopping jobs; `--force-mem`.
//! An unsure phrase ("drop it", "hard reset") counts. The other copy of this rule is the phone connector's list (`IRREVERSIBLE`,
//! another repository): change both, and the test words below with them.

use regex::Regex;
use std::sync::OnceLock;

/// Things whose "drop" is a deletion.
macro_rules! dropped {
    () => {
        concat!(
            r"(?:branch(?:es)?|data(?:sets?|bases?)?|tables?|columns?|rows?|files?|folders?|director(?:y|ies)|results?|runs?|commits?|",
            r"stash(?:es)?|records?|logs?|checkpoints?|caches?|backups?|worktrees?|tags?|repos?|volumes?|disks?|partitions?|snapshots?)",
        )
    };
}

macro_rules! drop_word {
    () => {
        r"\bdrop(?:s|ped|ping)?\b"
    };
}

/// Matched without case. The regex crate has no look-around, so what the connector only looks at is consumed here.
const PATTERN: &str = concat!(
    r"\bmerg\w*|\bdelet\w*|\bremov\w*|\bwip(?:e\w*|ing)\b|",
    // a drop of data or a branch, named after or before it
    drop_word!(), r".{0,40}\b", dropped!(), r"\b|",
    r"\b", dropped!(), r"\b.{0,30}", drop_word!(), "|",
    // what is dropped is not said
    drop_word!(), r" (?:it|them|these|those|both)\b|",
    drop_word!(), r"\s*(?:this|that|all)?\s*(?:[?.!,;:()]|$)|",
    // force
    r"(?:^|[^\w-])--force(?:[^a-z]|$)|\bforce-mem\b|\bforce-?push\w*|\bforc(?:e|ed|es|ing)\b.{0,20}\b(?:push|updat|overwrit)\w*|",
    r"\bpush\w*\b.{0,20}?(?:\bforce\b|\s-[a-z]*f[a-z]*(?:[^\w-]|$))|",
    // commands that delete: `rm` with -r or -f (a bare "rm -rf" counts), a branch delete, a forced clean
    r"\brm\s+(?:-[a-z-]+\s+)*-[a-z]*[rf][a-z]*(?:[^\w-]|$)|",
    r"\bgit\s+branch\s+(?:-[a-z-]+\s+)*-[a-z]*d[a-z]*(?:[^\w-]|$)|\bgit\s+clean\s+(?:-[a-z-]+\s+)*-[a-z]*f[a-z]*(?:[^\w-]|$)|",
    // history, outward, data
    r"\brewr(?:it\w*|ote)\b.{0,30}\bhistory\b|\bhistory[- ]rewrit\w*|\breset --hard\b|\bhard[- ]reset\w*|",
    r"\bmigrat\w*|\bupstream\w*|\b(?:re-?)?post(?:s|ed|ing)?(?:[^\w-]|$)|\b(?:re)?publish\w*|",
    // machines and jobs
    r"\bshutdown\w*|\bshut(?:s|ting)?(?:[- ]down\b|\b.{0,20}\bdown\b)|\b(?:stop|kill)\w* .{0,20}jobs?\b|\bjob (?:stop|kill)\b",
);

/// "post processing", "post hoc" and "post mortem" post nothing; the word "post" is taken out of them before the match.
const NOT_A_POST: &str = r"\b(?:re-?)?post(?:s|ed|ing)?( (?:process\w*|hoc|mortem)\b)";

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
    static N: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| Regex::new(&format!("(?i){PATTERN}")).expect("fixed pattern"));
    let not_a_post = N.get_or_init(|| Regex::new(&format!("(?i){NOT_A_POST}")).expect("fixed pattern"));
    texts.iter().any(|t| r.is_match(&not_a_post.replace_all(t, "$1")))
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
        // command forms
        "git push -f", "push -f origin main", "git push -fu origin x", "git push -uf origin x", "rm -rf runs", "rm -rf", "git branch -D old",
        "git branch -d old", "git clean -fd",
    ];
    const SILENT: &[&str] = &[
        "objective", "the project objectives", "force a rerun", "brute force", "drop the idea", "dropdown", "a dropdown menu",
        "postpone", "postprocess", "post-processing", "post processing", "post-mortem", "posterior", "start it now", "emerged",
        "Shall the new session draft the objective for your project?",
        // near misses of the command forms
        "git push -u origin x", "git branch -a", "git clean -n", "the -fu flag", "clean the table", "branch off master", "farm -rf",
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
