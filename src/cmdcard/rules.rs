//! Which commands a card takes: a short list of forms, each with its known options. A list of refused programs would always miss one that runs
//! another (a review found a dozen), so anything not named here is refused. Checked when the card is filed and again at the tap.

use super::{refuse, CardError};
use regex::Regex;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The longest command text a card shows.
pub const TEXT_MAX: usize = 2000;
const FORMS: &str = "a card takes: rm [-r] PATH..., git clean -f[dxX] [PATH...], git push [--force | --force-with-lease | --delete] REMOTE REF..., git branch -d|-D NAME..., git tag -d NAME...; for anything else register a script with `job run --hold`";
const SYSTEM_BIN: [&str; 4] = ["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"];

/// What a card's command is.
#[derive(Debug, Clone, PartialEq)]
pub enum Form {
    /// `rm`: the paths as written, and whether folders go too. The workstation deletes the listed files itself; `rm` never runs.
    Rm { paths: Vec<String>, deep: bool },
    /// `git clean`: the letters among d, x, X, and the paths. The workstation deletes what git lists.
    Clean { letters: String, paths: Vec<String> },
    /// `git push`, to `to`: every address the remote pushes to.
    Push { to: String },
    /// `git branch -d` or `git tag -d`.
    GitDelete,
}

/// A program of the system, never one an agent's PATH puts first.
pub fn system(name: &str) -> Result<PathBuf, CardError> {
    SYSTEM_BIN.iter().map(|d| Path::new(d).join(name)).find(|p| p.is_file()).ok_or_else(|| CardError::new(500, format!("no {name} in {}", SYSTEM_BIN.join(", "))))
}

/// The environment a card's git gets: the dashboard's own, without git's or Claude's overrides, and with no password prompt.
pub fn clean(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if ["GIT_", "CLAUDE", "LD_", "DYLD_"].iter().any(|p| k.starts_with(p)) {
            c.env_remove(&k);
        }
    }
    c.env("LC_ALL", "C.UTF-8").env_remove("LANGUAGE").env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null())
}

/// Text that would read differently from what it is: control, format and zero-width characters, blanks other than one plain space, fillers.
pub fn hidden_text(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\x{115f}\x{1160}\x{2800}\x{3164}\x{ffa0}]|[\p{Zs}--\x20]|\x20{2}").expect("fixed pattern")).is_match(s)
}

/// Why no card may touch this path, if so: sealed or frozen folders, git's own data, the Claude configuration (hooks, rules, settings), and
/// `own`: this tool's state folder and config file.
pub fn protected(p: &Path, own: &[PathBuf]) -> Option<String> {
    if let Some(o) = own.iter().find(|o| p.starts_with(o) || o.starts_with(p)) {
        return Some(format!("{} holds the workstation's own records or settings ({})", p.display(), o.display()));
    }
    static SHORT: OnceLock<Regex> = OnceLock::new();
    let short = SHORT.get_or_init(|| Regex::new(r"~\d").expect("fixed pattern"));
    let parts: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    for (i, c) in parts.iter().enumerate() {
        let next = parts.get(i + 1).map(String::as_str);
        let what = if c.ends_with("frozen") && !c.ends_with("unfrozen") {
            "is in a frozen folder"
        } else if c.ends_with("sealed") && !c.ends_with("unsealed") {
            "is in a sealed folder"
        } else if c == ".git" {
            "is git's own data"
        } else if (c == ".claude" && next != Some("worktrees")) || c == ".claude.json" {
            "is one of Claude's own settings, rules or hooks"
        } else if parts.get(1).is_some_and(|m| m == "mnt") && short.is_match(c) {
            "may be a Windows short name, which hides the real one"
        } else {
            continue;
        };
        return Some(format!("{} {what}", p.display()));
    }
    None
}

/// The output of the system's git, or its error text.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, CardError> {
    let o = clean(Command::new(system("git")?).arg("-C").arg(dir).args(args)).output().map_err(|e| CardError::new(500, format!("cannot run git: {e}")))?;
    if !o.status.success() {
        return refuse(400, format!("git: {}", String::from_utf8_lossy(&o.stderr).trim()));
    }
    String::from_utf8(o.stdout).map_err(|_| CardError::new(400, "git printed a name that is not text"))
}

/// The entry of the config key `command_never` that an address holds: case ignored, `git@host:owner` and a port read as `host/owner`.
fn never_hit<'a>(never: &'a [String], url: &str) -> Option<&'a String> {
    static PORT: OnceLock<Regex> = OnceLock::new();
    let t = PORT.get_or_init(|| Regex::new(r":(\d+/)?").expect("fixed pattern")).replace_all(&url.to_lowercase(), "/").into_owned();
    never.iter().find(|n| !n.is_empty() && t.contains(&n.to_lowercase()))
}

/// Read a command as one of the forms, or refuse it.
pub fn check(cmd: &[String], dir: &Path, never: &[String], own: &[PathBuf]) -> Result<Form, CardError> {
    let text = crate::cli::text::shlex_join(cmd);
    if text.chars().count() > TEXT_MAX {
        return refuse(400, format!("the command is {} characters; a card shows at most {TEXT_MAX}", text.chars().count()));
    }
    if cmd.iter().any(|a| hidden_text(a)) {
        return refuse(400, "the command holds a line break, a double space or a hidden character");
    }
    // the folder itself may hold the workstation's records (a home folder); what a deletion removes is judged file by file
    if let Some(w) = protected(dir, &[]).or_else(|| own.iter().find(|o| dir.starts_with(o)).map(|o| format!("{} holds the workstation's own records", o.display()))) {
        return refuse(400, w);
    }
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    let (form, rest) = match words.as_slice() {
        ["rm", rest @ ..] => ("rm", rest),
        ["git", sub @ ("clean" | "push" | "branch" | "tag"), rest @ ..] => (*sub, rest),
        _ => return refuse(400, FORMS),
    };
    // options come first, then paths or names: BSD and GNU tools read a later option differently
    let mut opts: Vec<&str> = vec![];
    let mut names = rest;
    while let [o, more @ ..] = names {
        if !o.starts_with('-') || *o == "-" {
            break;
        }
        names = more;
        if *o == "--" {
            break;
        }
        opts.push(o);
    }
    let ended = rest.get(opts.len()) == Some(&"--");
    if let Some(o) = names.iter().find(|n| !ended && n.starts_with('-') && **n != "-") {
        return refuse(400, format!("put the option {o} before the names"));
    }
    let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let unknown = |o: &str| refuse(400, format!("the option {o} is not one a card takes; {FORMS}"));
    match form {
        "rm" => {
            let mut deep = false;
            for o in &opts {
                match *o {
                    "--recursive" => deep = true,
                    "--force" | "--verbose" => {}
                    o if letters(o, "rRfv") => deep |= o.contains(['r', 'R']),
                    o => return unknown(o),
                }
            }
            if names.is_empty() {
                return refuse(400, "rm names nothing to delete");
            }
            plain_paths(names)?;
            Ok(Form::Rm { paths: owned(names), deep })
        }
        "clean" => {
            let (mut force, mut keep) = (0, String::new());
            for o in &opts {
                if *o == "--force" {
                    force += 1;
                } else if letters(o, "fdxX") {
                    force += o.matches('f').count();
                    keep.extend(o.chars().filter(|c| "dxX".contains(*c)));
                } else {
                    return unknown(o);
                }
            }
            if force != 1 {
                return refuse(400, "git clean on a card needs -f once (twice would delete other repositories inside the folder)");
            }
            plain_paths(names)?;
            Ok(Form::Clean { letters: keep, paths: owned(names) })
        }
        "push" => {
            for o in &opts {
                let lease = o.strip_prefix("--force-with-lease=").is_some_and(|l| !l.is_empty());
                if !lease && !["-f", "--force", "--force-with-lease", "--force-if-includes", "-d", "--delete", "-u", "--set-upstream", "--tags", "--atomic"].contains(o) {
                    return unknown(o);
                }
            }
            let [remote, refs @ ..] = names else { return refuse(400, "name the remote and the branch, so the card shows where the push goes") };
            if !git(dir, &["remote"])?.lines().any(|r| r == *remote) {
                return refuse(400, format!("{remote} is not a remote of this repository"));
            }
            if refs.is_empty() && !opts.contains(&"--tags") {
                return refuse(400, "name the branch or tag to push");
            }
            let to = git(dir, &["remote", "get-url", "--push", "--all", remote])?.lines().collect::<Vec<_>>().join(", ");
            if to.is_empty() || hidden_text(&to) || to.contains("::") {
                return refuse(400, format!("the address of {remote} is not one a card can show: {to:?}"));
            }
            if let Some(n) = never_hit(never, &to) {
                return refuse(400, format!("{remote} pushes to {to}, which the config key command_never refuses (`{n}`)"));
            }
            // an address may carry a password: never shown, stored or sent on
            static SECRET: OnceLock<Regex> = OnceLock::new();
            let to = SECRET.get_or_init(|| Regex::new(r"://[^/@, ]*@").expect("fixed pattern")).replace_all(&to, "://").into_owned();
            Ok(Form::Push { to })
        }
        _ => {
            if !opts.iter().any(|o| ["-d", "--delete", "-D"].contains(o)) || names.is_empty() {
                return refuse(400, format!("git {form} on a card deletes: give -d and the names"));
            }
            if let Some(o) = opts.iter().find(|o| !(["-d", "--delete"].contains(*o) || (form == "branch" && ["-D", "-r", "--force", "-f"].contains(*o)))) {
                return unknown(o);
            }
            Ok(Form::GitDelete)
        }
    }
}

fn letters(o: &str, known: &str) -> bool {
    o.len() > 1 && !o.starts_with("--") && o[1..].chars().all(|c| known.contains(c))
}

/// Paths that mean the same place to every reader: no `..` (a link before it changes where it leads), nothing that depends on who reads it.
fn plain_paths(names: &[&str]) -> Result<(), CardError> {
    for n in names {
        let p = Path::new(n);
        if n.is_empty() || p.components().any(|c| c == Component::ParentDir) || p.starts_with("/proc") || p.starts_with("/dev") {
            return refuse(400, format!("{n:?}: name the path plainly, without .., /proc or /dev"));
        }
        if n.starts_with(':') || n.contains(['*', '?', '[']) {
            return refuse(400, format!("{n:?}: name each path in full, with no pattern"));
        }
    }
    Ok(())
}
