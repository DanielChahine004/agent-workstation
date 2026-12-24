//! Which commands a card takes: a short list of forms, each with its known options. A list of refused programs would always miss one that runs
//! another (a review found a dozen), so anything not named here is refused. Checked when the card is filed and again at the tap.

use super::{refuse, CardError};
use regex::Regex;
use std::path::{Component, Path, PathBuf};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

/// The longest command text a card shows.
pub const TEXT_MAX: usize = 2000;
const FORMS: &str = "a card takes: rm [-r] PATH..., git clean -f[dxX] [PATH...], git push [--force | --force-with-lease | --delete] REMOTE BRANCH|TAG|FROM:TO..., git branch -d|-D NAME..., git tag -d NAME...; for anything else register a script with `job run --hold`";
const SYSTEM_BIN: [&str; 4] = ["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"];

/// What a card's command is.
#[derive(Debug, Clone, PartialEq)]
pub enum Form {
    /// `rm`: the paths as written, and whether folders go too. The workstation deletes the listed files itself; `rm` never runs.
    Rm { paths: Vec<String>, deep: bool },
    /// `git clean`: the letters among d, x, X, and the paths. The workstation deletes what git lists.
    Clean { letters: String, paths: Vec<String> },
    /// A `git push` or a deletion of branches or tags.
    Git(GitRun),
}

/// What git is asked, spelled out so that no git setting changes where it goes or what it touches.
#[derive(Debug, Clone, PartialEq)]
pub struct GitRun {
    /// Every address a push goes to; empty for a deletion here.
    pub to: String,
    /// One line for each branch or tag, with its commit: what the card shows, and what must still hold at the tap.
    pub does: Vec<String>,
    /// The arguments git gets.
    pub args: Vec<String>,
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
    R.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{2800}]|[\p{Zs}--\x20]|\x20{2}").expect("fixed pattern")).is_match(s)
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

/// How long a question to git or ssh may take.
const ASK_S: u64 = 60;

/// A short program's output; it is stopped after [`ASK_S`].
fn ask(c: &mut Command) -> Result<std::process::Output, CardError> {
    let name = c.get_program().to_string_lossy().into_owned();
    let child = clean(c).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn().map_err(|e| CardError::new(500, format!("cannot run {name}: {e}")))?;
    let pid = child.id() as i32;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // fallback: nobody waits any more when the time ran out
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_secs(ASK_S)) {
        Ok(o) => o.map_err(|e| CardError::new(500, format!("cannot read {name}: {e}"))),
        // fallback: no answer in time stops the program and refuses the card
        Err(_) => {
            // SAFETY: killpg only sends a signal to the process group made for this command
            unsafe { libc::killpg(pid, libc::SIGKILL) };
            refuse(500, format!("{name} gave no answer in {ASK_S} s"))
        }
    }
}

/// The output of the system's git, or its error text.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, CardError> {
    let o = ask(Command::new(system("git")?).arg("-C").arg(dir).args(args))?;
    if !o.status.success() {
        return refuse(400, format!("git: {}", String::from_utf8_lossy(&o.stderr).trim()));
    }
    String::from_utf8(o.stdout).map_err(|_| CardError::new(400, "git printed a name that is not text"))
}

/// An address as `host/owner/repo`: lower case, percent codes read, no user, port or doubled slash, and an ssh alias as the host it stands for.
fn plain_address(url: &str) -> Result<String, CardError> {
    let (scheme, rest) = url.split_once("://").map_or(("", url), |(s, r)| (s, r)); // fallback: with no scheme it is git's short ssh form, or a folder
    if scheme.is_empty() && (url.starts_with(['/', '.']) || !url.contains(':')) {
        return Ok(url.to_lowercase());
    }
    let rest = String::from_utf8(crate::web::docs::util::unquote_bytes(rest)).map_err(|_| CardError::new(400, format!("{url} is not an address a card can show")))?;
    let cut = rest.find(if scheme.is_empty() { ':' } else { '/' }).unwrap_or(rest.len()); // fallback: an address with no path is all host
    let (host, path) = rest.split_at(cut);
    let host = host.rsplit('@').next().expect("rsplit yields a piece");
    let host = host.split(':').next().expect("split yields a piece");
    let ssh = scheme.is_empty() || scheme.contains("ssh");
    let host = if ssh && !host.is_empty() && !host.starts_with('-') {
        let o = ask(Command::new(system("ssh")?).args(["-G", "--", host]))?;
        String::from_utf8_lossy(&o.stdout).lines().find_map(|l| l.strip_prefix("hostname ").map(String::from)).ok_or_else(|| CardError::new(400, format!("ssh does not know the host of {url}")))?
    } else {
        host.to_string()
    };
    let path: Vec<&str> = path.split(['/', ':']).filter(|p| !p.is_empty()).collect();
    Ok(format!("{}/{}", host.trim_end_matches('.'), path.join("/")).to_lowercase())
}

/// A branch or tag name written plainly: nothing git reads as "the one before", a range, a pattern or a commit.
fn plain_name(n: &str) -> Result<(), CardError> {
    static R: OnceLock<Regex> = OnceLock::new();
    let ok = R.get_or_init(|| Regex::new(r"^[\p{L}\p{N}_][\p{L}\p{N}._/+#-]*$").expect("fixed pattern")).is_match(n);
    if ok && !n.contains("..") && !n.ends_with('.') && !n.contains("//") { Ok(()) } else { refuse(400, format!("{n:?} is not a plain branch or tag name")) }
}

/// The short commit a full ref (or HEAD) holds here, or None when there is no such ref.
fn commit(dir: &Path, r: &str) -> Result<Option<String>, CardError> {
    if r == "HEAD" {
        return Ok(Some(git(dir, &["rev-parse", "--short=10", "--verify", "HEAD^{commit}"])?.trim().to_string()));
    }
    let l = git(dir, &["for-each-ref", "--format=%(refname) %(objectname:short=10)", r])?;
    Ok(l.lines().find_map(|l| l.strip_prefix(r).and_then(|x| x.strip_prefix(' ')).map(String::from)))
}

/// The full name of a branch or tag of this repository, and its commit.
fn full_ref(dir: &Path, n: &str) -> Result<(String, String), CardError> {
    plain_name(n)?;
    let tries = if n == "HEAD" || n.starts_with("refs/") { vec![n.to_string()] } else { vec![format!("refs/heads/{n}"), format!("refs/tags/{n}")] };
    let mut found = vec![];
    for t in tries {
        if let Some(c) = commit(dir, &t)? {
            found.push((t, c));
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => refuse(400, format!("this repository has no branch or tag {n}")),
        _ => refuse(400, format!("{n} is both a branch and a tag: give refs/heads/{n} or refs/tags/{n}")),
    }
}

/// `refs/heads/x` as "branch x", `refs/tags/x` as "tag x".
fn spoken(r: &str) -> String {
    r.strip_prefix("refs/heads/").map(|b| format!("branch {b}")).or_else(|| r.strip_prefix("refs/tags/").map(|t| format!("tag {t}"))).unwrap_or_else(|| r.to_string()) // fallback: any other ref goes by its full name
}

fn push(opts: &[&str], names: &[&str], dir: &Path, never: &[String]) -> Result<GitRun, CardError> {
    let [remote, refs @ ..] = names else { return refuse(400, "name the remote and the branch, so the card shows where the push goes") };
    if !git(dir, &["remote"])?.lines().any(|r| r == *remote) {
        return refuse(400, format!("{remote} is not a remote of this repository"));
    }
    if refs.is_empty() {
        return refuse(400, "name the branch or tag to push");
    }
    let urls = git(dir, &["remote", "get-url", "--push", "--all", remote])?;
    for u in urls.lines() {
        if hidden_text(u) || u.contains("::") || u.starts_with('-') {
            return refuse(400, format!("the address of {remote} is not one a card can show: {u:?}"));
        }
        if !never.is_empty() {
            let plain = plain_address(u)?;
            if let Some(n) = never.iter().find(|n| !n.is_empty() && plain.contains(&n.to_lowercase())) {
                return refuse(400, format!("{remote} pushes to {plain}, which the config key command_never refuses (`{n}`)"));
            }
        }
    }
    // an address may carry a password: never shown, stored or sent on
    static SECRET: OnceLock<Regex> = OnceLock::new();
    let to = SECRET.get_or_init(|| Regex::new(r"://[^/@, ]*@").expect("fixed pattern")).replace_all(&urls.lines().collect::<Vec<_>>().join(", "), "://").into_owned();
    let delete = opts.iter().any(|o| ["-d", "--delete"].contains(o));
    let force = if opts.iter().any(|o| o.contains("force") || *o == "-f") { ", replacing what is there" } else { "" };
    let (mut does, mut specs) = (vec![], vec![]);
    for r in refs {
        if delete {
            plain_name(r)?;
            let full = if r.starts_with("refs/") { r.to_string() } else { format!("refs/heads/{r}") };
            does.push(format!("deletes {} there", spoken(&full)));
            specs.push(format!(":{full}"));
            continue;
        }
        let (from, to) = r.split_once(':').map_or((*r, None), |(f, t)| (f, Some(t))); // fallback: one name means the same name there
        let (from, at) = full_ref(dir, from)?;
        let to = match to {
            Some(t) => {
                plain_name(t)?;
                if t.starts_with("refs/") {
                    t.to_string()
                } else if from.starts_with("refs/tags/") {
                    format!("refs/tags/{t}")
                } else {
                    format!("refs/heads/{t}")
                }
            }
            None if from == "HEAD" => return refuse(400, "name the branch: HEAD:BRANCH"),
            None => from.clone(),
        };
        does.push(format!("{} ({at}) goes to {} there{force}", spoken(&from), spoken(&to)));
        specs.push(format!("{from}:{to}"));
    }
    // git's settings may not add a tag, a submodule or a mirror to what the card shows
    let mirror = format!("remote.{remote}.mirror=false");
    let mut args: Vec<String> = ["-c", "push.followTags=false", "-c", "submodule.recurse=false", "-c", &mirror, "push", "--no-follow-tags", "--recurse-submodules=no"].iter().map(|s| s.to_string()).collect();
    args.extend(opts.iter().filter(|o| !["-d", "--delete"].contains(o)).map(|o| o.to_string()));
    args.push("--".into());
    args.push(remote.to_string());
    args.extend(specs);
    Ok(GitRun { to, does, args })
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
                if !["-f", "--force", "--force-with-lease", "--force-if-includes", "-d", "--delete", "-u", "--set-upstream", "--atomic"].contains(o) {
                    return unknown(o);
                }
            }
            outside_protected(dir, own)?;
            Ok(Form::Git(push(&opts, names, dir, never)?))
        }
        kind => {
            if !opts.iter().any(|o| ["-d", "--delete", "-D"].contains(o)) || names.is_empty() {
                return refuse(400, format!("git {kind} on a card deletes: give -d and the names"));
            }
            if let Some(o) = opts.iter().find(|o| !(["-d", "--delete"].contains(*o) || (kind == "branch" && ["-D", "--force", "-f"].contains(*o)))) {
                return unknown(o);
            }
            outside_protected(dir, own)?;
            let mut does = vec![];
            for n in names {
                plain_name(n)?;
                let full = format!("refs/{}/{n}", if kind == "branch" { "heads" } else { "tags" });
                let at = commit(dir, &full)?.ok_or_else(|| CardError::new(400, format!("this repository has no {kind} {n}")))?;
                does.push(format!("deletes {kind} {n} ({at})"));
            }
            let args = std::iter::once(kind).chain(opts.iter().copied()).chain(["--"]).chain(names.iter().copied()).map(String::from).collect();
            Ok(Form::Git(GitRun { to: String::new(), does, args }))
        }
    }
}

/// The repository whose branches the card would change may lie elsewhere (a worktree's does): it keeps the same limits.
fn outside_protected(dir: &Path, own: &[PathBuf]) -> Result<(), CardError> {
    let common = PathBuf::from(git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?.trim_end_matches('\n'));
    let real = common.canonicalize().map_err(|e| CardError::new(400, format!("cannot read {}: {e}", common.display())))?;
    let place: PathBuf = real.components().take_while(|c| c.as_os_str() != ".git").collect();
    let inside: Vec<PathBuf> = own.iter().filter(|o| place.starts_with(o)).cloned().collect();
    // fallback: no reason against it means it is allowed
    protected(&place, &inside).map_or(Ok(()), |w| refuse(400, format!("the repository {w}")))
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
