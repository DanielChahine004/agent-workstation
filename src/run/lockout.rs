//! The lockout of sealed (held-out truth) folders: which folder names are sealed (a rule read from a JSON file), and where such
//! folders are in a job's project. The `Systemd` back-end hides them from a job without `--score`; `Posix` cannot.

use crate::core::record::JobRecord;
use crate::core::{Error, Result};
use regex::Regex;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Folder levels below the project that are searched.
const MAX_DEPTH: usize = 8;
/// A project with more entries than this stops the search with an error.
const MAX_ENTRIES: usize = 200_000;
/// Folders never searched: version control, build output, installed packages.
const SKIP: [&str; 4] = [".git", "target", "node_modules", ".pixi"];
/// Record key: the folders hidden from the job.
pub const HIDDEN: &str = "sealed_hidden";
/// Record key: a `Posix` job the user let run although it can read the folders.
pub const ALLOWED: &str = "allow_sealed_readable";

/// The rule: a regex searched for in a folder's own name.
#[derive(Debug)]
pub struct Rule(Regex);

impl Rule {
    /// Read `{"folder_regex": "..."}` (other keys are ignored); a file that is missing or does not parse is an error naming it.
    pub fn load(path: &Path) -> Result<Rule> {
        let bad = |why: String| Error::Config(format!("key `sealed_rule`: {}: {why}", path.display()));
        let text = std::fs::read_to_string(path).map_err(|e| bad(format!("cannot read: {e}")))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| bad(format!("not JSON: {e}")))?;
        let re = v.get("folder_regex").and_then(Value::as_str).ok_or_else(|| bad("no text under `folder_regex`".into()))?;
        Regex::new(re).map(Rule).map_err(|e| bad(format!("`folder_regex` does not compile: {e}")))
    }

    fn matches(&self, p: &Path) -> bool {
        // a name that is not UTF-8 is still matched; `find_folders` then refuses to hide a path it cannot write down
        p.file_name().is_some_and(|n| self.0.is_match(&n.to_string_lossy()))
    }
}

/// The sealed folders of the projects rooted at `roots`, sorted, as the record holds them. A root inside a matching folder
/// gives that folder.
pub fn find_folders(rule: &Rule, roots: &[PathBuf]) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for root in roots {
        match root.ancestors().find(|a| rule.matches(a)) {
            Some(a) => found.push(a.to_path_buf()),
            None => found.extend(walk(rule, root, MAX_ENTRIES)?),
        }
    }
    found.sort();
    found.dedup();
    found.into_iter().map(|p| p.into_os_string().into_string().map_err(|p| Error::Other(format!("cannot hide a folder whose path is not UTF-8: {p:?}")))).collect()
}

/// Every sealed folder of the project rooted at `root`, sorted. Symlinks are not followed, and a matching folder is not
/// searched further. A folder that cannot be listed is an error: the job might still read what is below it.
fn walk(rule: &Rule, root: &Path, max_entries: usize) -> Result<Vec<PathBuf>> {
    let (mut found, mut entries) = (Vec::new(), 0usize);
    let mut todo = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = todo.pop() {
        let list = match std::fs::read_dir(&dir) {
            Ok(l) => l,
            // fallback: a folder removed while the search runs holds nothing to hide
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && depth > 0 => continue,
            Err(e) => return Err(Error::io("list", &dir, e)),
        };
        for entry in list {
            let entry = entry.map_err(|e| Error::io("list", &dir, e))?;
            entries += 1;
            if entries > max_entries {
                return Err(Error::Other(format!("cannot search {} for sealed folders: it has more than {max_entries} entries (stopped at {entries})", root.display())));
            }
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(k) => k,
                // fallback: an entry removed while the search runs holds nothing to hide
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io("read the type of", &path, e)),
            };
            if !kind.is_dir() || SKIP.iter().any(|s| entry.file_name() == *s) {
                continue;
            }
            if rule.matches(&path) {
                found.push(path);
            } else if depth + 1 < MAX_DEPTH {
                todo.push((path, depth + 1));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The folders a job's record says to hide from it: none for a `--score` job. A list that is not one of texts is an error.
pub fn hidden_from(rec: &JobRecord) -> Result<Vec<&str>> {
    if rec.bool("score") == Some(true) {
        return Ok(vec![]);
    }
    let Some(v) = rec.get(HIDDEN) else { return Ok(vec![]) };
    let bad = || Error::Record(format!("{}: `{HIDDEN}` is not a list of paths", rec.id()));
    v.as_array().ok_or_else(bad)?.iter().map(|p| p.as_str().ok_or_else(bad)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = r#"{"folder_regex": "(?i)(?:^|[_.-])sealed$"}"#;

    fn dir(name: &str) -> PathBuf {
        std::fs::canonicalize(crate::core::testutil::scratch(name)).unwrap()
    }

    fn rule(d: &Path) -> Rule {
        let p = d.join("rule.json");
        std::fs::write(&p, RULE).unwrap();
        Rule::load(&p).unwrap()
    }

    fn mk(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn walk_finds_the_sealed_names_and_no_others() {
        let d = dir("lockout_names");
        let root = mk(&d, "proj");
        let word = "sealed";
        let mut want: Vec<PathBuf> = [format!("a_{word}"), format!("x.{word}"), word.to_string(), format!("deep/er/Results-{}", word.to_uppercase())].iter().map(|n| mk(&root, n)).collect();
        want.sort();
        mk(&root, &format!("{word}ish"));
        mk(&root, &format!("un{word}"));
        std::fs::write(root.join(format!("file_{word}")), "a file, not a folder").unwrap();
        for skipped in SKIP {
            mk(&root, &format!("{skipped}/in_{word}"));
        }
        let outside = mk(&d, &format!("elsewhere/out_{word}"));
        std::os::unix::fs::symlink(outside.parent().unwrap(), root.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(format!("link_{word}"))).unwrap();
        assert_eq!(walk(&rule(&d), &root, MAX_ENTRIES).unwrap(), want);
    }

    #[test]
    fn walk_stops_at_depth_8_and_counts_entries() {
        let d = dir("lockout_bounds");
        let root = mk(&d, "proj");
        let eighth = mk(&root, "1/2/3/4/5/6/7/at_sealed");
        mk(&root, "a/b/c/d/e/f/g/h/below_sealed");
        assert_eq!(walk(&rule(&d), &root, MAX_ENTRIES).unwrap(), vec![eighth]);
        // 16 folders are listed above; a limit of 10 is passed
        let e = walk(&rule(&d), &root, 10).unwrap_err().to_string();
        assert!(e.contains("more than 10 entries"), "{e}");
    }

    #[test]
    fn a_missing_or_broken_rule_file_is_an_error_naming_it() {
        let d = dir("lockout_rule");
        let missing = d.join("no-such-rule.json");
        assert!(Rule::load(&missing).unwrap_err().to_string().contains("no-such-rule.json"));
        for (i, text) in ["not json", "{}", r#"{"folder_regex": 3}"#, r#"{"folder_regex": "("}"#].iter().enumerate() {
            let p = d.join(format!("broken{i}.json"));
            std::fs::write(&p, text).unwrap();
            let e = Rule::load(&p).unwrap_err().to_string();
            assert!(e.contains(&format!("broken{i}.json")), "{text}: {e}");
        }
    }
}
