//! The lockout of sealed (held-out truth) folders: which folder names are sealed (a rule read from a JSON file), and where such
//! folders are in a job's project. The `Systemd` back-end hides them from a job without `--score`: the unit with
//! `InaccessiblePaths=`, and, searched again when the command starts, a mount over each ([`hidden_command`]). `Posix` cannot.

use crate::core::record::JobRecord;
use crate::core::{Error, Result};
use regex::Regex;
use serde_json::Value;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// A project with more folders than this stops the search with an error. Files do not count: only folders can match.
const MAX_FOLDERS: usize = 200_000;
/// The most tracked files a refusal names.
const NAMED_TRACKED: usize = 20;
/// Record key: the folders hidden from the job.
pub const HIDDEN: &str = "sealed_hidden";
/// Record key: why no folder was searched.
pub const NOTE_KEY: &str = "sealed_note";
/// The note of a job whose folder is in no project.
pub const NO_PROJECT: &str = "not inside a project: no folders searched";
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
        // compiles-each-call: the rule file read once per CLI command
        Regex::new(re).map(Rule).map_err(|e| bad(format!("`folder_regex` does not compile: {e}")))
    }

    fn matches(&self, p: &Path) -> bool {
        // a name that is not UTF-8 is still matched; `find_folders` then refuses to hide a path it cannot write down
        p.file_name().is_some_and(|n| self.0.is_match(&n.to_string_lossy()))
    }
}

/// What a search of a job's project found.
#[derive(Debug, Default)]
pub struct Found {
    /// The folders to hide, sorted.
    pub folders: Vec<String>,
    /// Why nothing was searched, when nothing was.
    pub note: Option<&'static str>,
}

/// The folders searched for a job in `cwd`: the outermost folder from `cwd` upwards that holds `plan/` or `.git`, not going
/// as high as a configured project root or `home`; and the main checkout of every git worktree on the way, where untracked
/// data lives. Empty when `cwd` is in no project.
fn project_roots_of(cwd: &Path, project_roots: &[PathBuf], home: &Path) -> Result<Vec<PathBuf>> {
    let mut stops = vec![PathBuf::from("/")];
    for p in project_roots.iter().map(PathBuf::as_path).chain([home]) {
        match std::fs::canonicalize(p) {
            Ok(c) => stops.push(c),
            // fallback: a project root that does not exist holds no job's folder
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("resolve", p, e)),
        }
    }
    let marked: Vec<&Path> = cwd.ancestors().take_while(|a| !stops.iter().any(|s| s == a)).filter(|d| d.join("plan").is_dir() || d.join(".git").exists()).collect();
    let Some(outermost) = marked.last() else { return Ok(vec![]) };
    let mut roots = vec![outermost.to_path_buf()];
    for d in &marked {
        if d.join(".git").is_file() {
            roots.extend(crate::cli::register::main_checkout("job run", d).map_err(|f| Error::Other(crate::cli::ctx::describe(&f)))?);
        }
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

/// Search the project of `cwd`. `Ok(Err(text))`: git tracks files in a matching folder, which no mount keeps from the job.
pub fn search(rule: &Rule, project_roots: &[PathBuf], home: &Path, cwd: &Path) -> Result<std::result::Result<Found, String>> {
    let roots = project_roots_of(cwd, project_roots, home)?;
    if roots.is_empty() {
        return Ok(Ok(Found { folders: vec![], note: Some(NO_PROJECT) }));
    }
    let (mut folders, mut repos) = (Vec::new(), Vec::new());
    for root in &roots {
        match root.ancestors().find(|a| rule.matches(a)) {
            Some(a) => folders.push(a.to_path_buf()),
            None => {
                let w = walk(rule, root, MAX_FOLDERS)?;
                folders.extend(w.folders);
                repos.extend(w.repos);
                // a project that is a folder of a larger repository: git lists the files below it
                if root.ancestors().skip(1).any(|a| a.join(".git").exists()) {
                    repos.push(root.clone());
                }
            }
        }
    }
    repos.sort();
    repos.dedup();
    let mut tracked = Vec::new();
    for repo in &repos {
        tracked.extend(tracked_in_matching(rule, repo)?);
    }
    if !tracked.is_empty() {
        tracked.sort();
        tracked.dedup();
        let more = tracked.len().saturating_sub(NAMED_TRACKED);
        let named: Vec<String> = tracked.iter().take(NAMED_TRACKED).map(|p| p.display().to_string()).collect();
        let more = if more > 0 { format!(" (and {more} more)") } else { String::new() };
        return Ok(Err(format!(
            "git tracks files in sealed folders, which `git show` would give the job: {}{more}. Take them out of git (`git rm --cached`; history keeps them until rewritten), or pass --score for a scoring run.",
            named.join(", ")
        )));
    }
    folders.sort();
    folders.dedup();
    let folders = folders.into_iter().map(|p| p.into_os_string().into_string().map_err(|p| Error::Other(format!("cannot hide a folder whose path is not UTF-8: {p:?}")))).collect::<Result<_>>()?;
    Ok(Ok(Found { folders, note: None }))
}

/// The files git tracks below `dir` that lie in a matching folder.
fn tracked_in_matching(rule: &Rule, dir: &Path) -> Result<Vec<PathBuf>> {
    let mut git = std::process::Command::new("git");
    git.arg("-C").arg(dir).args(["ls-files", "-z"]).env("LC_ALL", "C");
    for var in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        git.env_remove(var);
    }
    let o = git.output().map_err(|e| Error::Other(format!("cannot run git to list the tracked files of {}: {e}", dir.display())))?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        // fallback: a `.git` that leads to no repository (a removed worktree) tracks nothing git could give out
        if err.contains("not a git repository") {
            return Ok(vec![]);
        }
        return Err(Error::Other(format!("git cannot list the tracked files of {}: {}", dir.display(), err.trim())));
    }
    Ok(o.stdout
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .map(|f| PathBuf::from(std::ffi::OsStr::from_bytes(f)))
        .filter(|f| f.parent().is_some_and(|p| p.iter().any(|part| rule.matches(Path::new(part)))))
        .map(|f| dir.join(f))
        .collect())
}

/// What [`walk`] found: the folders to hide and the folders that hold a `.git`.
struct Walked {
    folders: Vec<PathBuf>,
    repos: Vec<PathBuf>,
}

/// Search all of the project rooted at `root`, but not inside `.git`. A matching folder is not searched further; a matching
/// link gives the folder it points at; other links are not followed. A folder that cannot be listed but can be entered is an
/// error: the job might still open names below it. One that cannot be entered is skipped.
fn walk(rule: &Rule, root: &Path, max_folders: usize) -> Result<Walked> {
    let (mut found, mut repos, mut folders) = (Vec::new(), Vec::new(), 0usize);
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let list = match std::fs::read_dir(&dir) {
            Ok(l) => l,
            // fallback: a folder removed while the search runs holds nothing to hide
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir != root => continue,
            // A folder this user can neither list nor enter (`dir/.` cannot be read) holds nothing the job could reach; one it can
            // enter but not list stays an error, for a job could open names below it.
            // fallback: a folder no one here can enter is skipped, logged and counted
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && dir != root && std::fs::metadata(dir.join(".")).is_err() => {
                crate::core::fallback::used_once("sealed search", "a folder that cannot be entered", &e, "skipped: the job cannot enter it either");
                continue;
            }
            Err(e) => return Err(Error::io("list", &dir, e)),
        };
        for entry in list {
            let entry = entry.map_err(|e| Error::io("list", &dir, e))?;
            if entry.file_name() == ".git" {
                repos.push(dir.clone());
                continue;
            }
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(k) => k,
                // fallback: an entry removed while the search runs holds nothing to hide
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io("read the type of", &path, e)),
            };
            if kind.is_symlink() && rule.matches(&path) {
                match std::fs::canonicalize(&path) {
                    Ok(target) if target.is_dir() => found.push(target),
                    // the rule is about folders: a link to a file hides nothing
                    Ok(_) => {}
                    // fallback: a link that leads nowhere has nothing to hide now; the search runs again when the command starts
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io("resolve", &path, e)),
                }
            } else if kind.is_dir() {
                folders += 1;
                if folders > max_folders {
                    return Err(Error::Other(format!("cannot search {} for sealed folders: it has more than {max_folders} folders (stopped at {folders})", root.display())));
                }
                if rule.matches(&path) {
                    found.push(path);
                } else {
                    todo.push(path);
                }
            }
        }
    }
    found.sort();
    Ok(Walked { folders: found, repos })
}

/// The script of [`hidden_command`]. It mounts an empty, unreadable, read-only folder over each one as the root of a user
/// namespace, then moves to a second namespace with the job's own user, where those mounts are locked: the command cannot
/// unmount or change them. `cd` makes a working folder that is now covered fail.
#[cfg(target_os = "linux")]
const HIDE_SCRIPT: &str = r#"set -e
u=$1; g=$2; shift 2
while [ "$1" != -- ]; do /usr/bin/mount -t tmpfs -o ro,mode=000,size=4k none "$1"; shift; done
shift
cd "$PWD"
exec /usr/bin/unshare -U -m --map-user="$u" --map-group="$g" -- "$@"
"#;

/// `argv` run with `folders` hidden from it and from all it starts. Used by the runner when the command starts, after any
/// wait: the unit's own `InaccessiblePaths=` were fixed at registration.
#[cfg(target_os = "linux")]
pub fn hidden_command(folders: &[String], argv: &[&str]) -> std::process::Command {
    let mut c = std::process::Command::new("/usr/bin/unshare");
    c.args(["-U", "-r", "-m", "--", "/bin/sh", "-c", HIDE_SCRIPT, "sh"]);
    c.args([rustix::process::getuid().as_raw().to_string(), rustix::process::getgid().as_raw().to_string()]);
    c.args(folders).arg("--").args(argv);
    c
}

#[cfg(not(target_os = "linux"))]
pub fn hidden_command(folders: &[String], argv: &[&str]) -> std::process::Command {
    unreachable!("only the Systemd back-end hides folders, and it runs on Linux: {folders:?} {argv:?}")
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

    // outside the project: under target/, a sealed-named folder left by one run is hidden from the next by the lockout itself
    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("job-tests-{}", std::env::var("USER").unwrap_or_default())).join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d); // fallback: test helper: the folder may not exist yet
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(d).unwrap()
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
        for searched in ["target", "node_modules", ".pixi"] {
            want.push(mk(&root, &format!("{searched}/in_{word}")));
        }
        want.sort();
        mk(&root, &format!(".git/in_{word}"));
        let outside = mk(&d, &format!("elsewhere/out_{word}"));
        std::os::unix::fs::symlink(outside.parent().unwrap(), root.join("link")).unwrap();
        // a matching link gives its target; the plain link above is not followed
        let target = mk(&d, "elsewhere/store");
        std::os::unix::fs::symlink(&target, root.join(format!("link_{word}"))).unwrap();
        std::os::unix::fs::symlink(d.join("nowhere"), root.join(format!("dangling_{word}"))).unwrap();
        want.push(target);
        want.sort();
        let got = walk(&rule(&d), &root, MAX_FOLDERS).unwrap();
        assert_eq!((got.folders, got.repos), (want, vec![root.clone()]));
    }

    #[test]
    fn a_folder_that_cannot_be_entered_is_skipped_but_one_that_can_is_an_error() {
        // 25 Dec 2026: a mode-000 folder left by a test stopped every job in its project
        use std::os::unix::fs::PermissionsExt;
        let d = dir("lockout_perm");
        let root = mk(&d, "proj");
        let shut = mk(&root, "shut");
        mk(&shut, "inner_sealed");
        let open = mk(&root, "open");
        let found = mk(&root, "b_sealed");
        let set = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        set(&shut, 0o000);
        let got = walk(&rule(&d), &root, MAX_FOLDERS);
        set(&open, 0o311); // enter but not list
        let enterable = walk(&rule(&d), &root, MAX_FOLDERS);
        set(&shut, 0o755);
        set(&open, 0o755);
        if std::fs::read_dir(&shut).is_ok() && std::env::var("USER").as_deref() == Ok("root") {
            return; // root reads everything: nothing to test
        }
        assert_eq!(got.unwrap().folders, vec![found]);
        let e = enterable.err().expect("a folder that can be entered but not listed is an error").to_string();
        assert!(e.contains("open"), "{e}");
    }

    #[test]
    fn walk_has_no_depth_limit_and_counts_folders() {
        let d = dir("lockout_bounds");
        let root = mk(&d, "proj");
        let deep = mk(&root, &format!("1/2/3/4/5/6/7/8/9/10/11/at_{}", "sealed"));
        assert_eq!(walk(&rule(&d), &root, MAX_FOLDERS).unwrap().folders, vec![deep]);
        // 12 folders are made above; a limit of 10 is passed
        let e = walk(&rule(&d), &root, 10).err().expect("over the limit").to_string();
        assert!(e.contains("more than 10 folders"), "{e}");
    }

    #[test]
    fn files_do_not_count_against_the_cap() {
        let d = dir("lockout_files");
        let root = mk(&d, "proj");
        for i in 0..10 {
            let sub = mk(&root, &format!("d{i}"));
            for j in 0..30_000 {
                std::fs::File::create(sub.join(format!("f{j}"))).unwrap();
            }
        }
        let got = walk(&rule(&d), &root, MAX_FOLDERS);
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(got.map(|w| w.folders).map_err(|e| e.to_string()), Ok(vec![]));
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
