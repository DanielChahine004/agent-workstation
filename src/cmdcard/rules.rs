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
const FORMS: &str = "a card takes: rm [-r] PATH..., find DIR -type f -mtime +N [-atime +N] -delete, git clean -f[dxX] [PATH...], git push [--force | --force-with-lease | --delete] REMOTE BRANCH|TAG|FROM:TO..., git branch -d|-D NAME..., git tag -d NAME...; for anything else register a script with `job run --hold --desk`, or file a text the user pastes with `job command propose --paste`";
const SYSTEM_BIN: [&str; 4] = ["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"];

/// What a card's command is.
#[derive(Debug, Clone, PartialEq)]
pub enum Form {
    /// `rm`: the paths as written, and whether folders go too. The workstation deletes the listed files itself; `rm` never runs.
    Rm { paths: Vec<String>, deep: bool },
    /// `find DIR -type f -mtime +N [-atime +N] -delete`: the files below one folder that are old enough. The workstation lists and deletes
    /// them itself; `find` never runs. No folder goes.
    Aged { dir: String, age: Age },
    /// `git clean`: the letters among d, x, X, and the paths. The workstation deletes what git lists.
    Clean { letters: String, paths: Vec<String> },
    /// A `git push` or a deletion of branches or tags.
    Git(GitRun),
}

/// Whole days as `find` counts them: `+N` matches a file whose age, cut to whole days, is more than N.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Days(pub u32);

/// How old a file must be for an age-based deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Age {
    /// Not changed for more than this (`-mtime +N`).
    pub changed: Days,
    /// And, when given, not read for more than this (`-atime +N`).
    pub read: Option<Days>,
}

/// Why a text may not be filed as a command the dashboard runs, if so: it needs a password or stops what would run it. Such a text is filed
/// with `--paste`, and the user runs it by hand.
pub fn desk_only(text: &str) -> Option<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    // any word sudo (also sudo-rs, sudoedit) or wsl (with any option), with quotes and backslashes taken out first; a filter of text cannot
    // know every spelling, which is why only the user's tap runs anything and the card shows the text
    let r = R.get_or_init(|| Regex::new(r"(?i)(?:^|[^\w.-])(sudo(?:-rs|edit)?|wsl(?:\.exe)?)(?:$|[^\w-])").expect("fixed pattern"));
    let bare: String = text.chars().filter(|c| !matches!(c, '"' | '\'' | '\\')).collect();
    r.captures(&bare).map(|m| format!("a card takes: no text that holds `{}`, which the dashboard cannot or must not run; file it with `job command propose --paste --where wsl-sudo|windows-admin`, and the user pastes it", m[1].split_whitespace().collect::<Vec<_>>().join(" ")))
}

/// What git is asked, spelled out so that no git setting changes where it goes or what it touches.
#[derive(Debug, Clone, PartialEq)]
pub struct GitRun {
    /// The address a push goes to; empty for a deletion here.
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

/// As [`hidden_text`], but two blanks in a row are allowed: a text the user pastes may hold them inside quotes.
pub fn odd_chars(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{2800}]|[\p{Zs}--\x20]").expect("fixed pattern")).is_match(s)
}

/// Why no card may touch this path, if so: sealed or frozen folders, git's own data, the Claude configuration (hooks, rules, settings), and
/// `own`: this tool's state folder and config file.
pub fn protected(p: &Path, own: &[PathBuf]) -> Option<String> {
    protected_but(p, own, Fixtures::Refused)
}

/// Whether folders named `.git` or `.claude` may go: only inside a session's scratch folder, where they are test fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fixtures {
    Refused,
    /// The deletion lies below a folder of the config key `scratch_roots`.
    InScratch,
}

/// What stands against a path.
#[derive(Debug, Clone, PartialEq)]
pub enum Guard {
    Clear,
    /// Only this: it lies in the frozen folder named (the outermost one). A deletion there takes a card of its own kind, run by two taps.
    Frozen(PathBuf),
    /// No card touches it; the reason.
    Refused(String),
}

/// [`protected`]; with [`Fixtures::InScratch`] a folder named `.git` or `.claude` is no reason. Every other reason stays.
pub fn protected_but(p: &Path, own: &[PathBuf], fixtures: Fixtures) -> Option<String> {
    match guard(p, own, fixtures) {
        Guard::Clear => None,
        Guard::Frozen(_) => Some(format!("{} is in a frozen folder", p.display())),
        Guard::Refused(w) => Some(w),
    }
}

/// Every part of the path is looked at: a frozen folder never hides a reason that refuses.
pub fn guard(p: &Path, own: &[PathBuf], fixtures: Fixtures) -> Guard {
    if let Some(o) = own.iter().find(|o| p.starts_with(o) || o.starts_with(p)) {
        return Guard::Refused(format!("{} holds the workstation's own records or settings ({})", p.display(), o.display()));
    }
    static SHORT: OnceLock<Regex> = OnceLock::new();
    let short = SHORT.get_or_init(|| Regex::new(r"~\d").expect("fixed pattern"));
    let parts: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    let mut frozen = None;
    for (i, c) in parts.iter().enumerate() {
        let next = parts.get(i + 1).map(String::as_str);
        let what = if c.ends_with("frozen") && !c.ends_with("unfrozen") {
            frozen.get_or_insert_with(|| p.components().take(i + 1).collect::<PathBuf>());
            continue;
        } else if c.ends_with("sealed") && !c.ends_with("unsealed") {
            "is in a sealed folder"
        } else if c == ".git" && fixtures == Fixtures::Refused {
            "is git's own data"
        } else if ((c == ".claude" && next != Some("worktrees")) || c == ".claude.json") && fixtures == Fixtures::Refused {
            "is one of Claude's own settings, rules or hooks"
        } else if parts.get(1).is_some_and(|m| m == "mnt") && short.is_match(c) {
            "may be a Windows short name, which hides the real one"
        } else {
            continue;
        };
        return Guard::Refused(format!("{} {what}", p.display()));
    }
    frozen.map_or(Guard::Clear, Guard::Frozen) // fallback: no frozen part means nothing stands against it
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

/// Where a push goes.
struct Address {
    /// What git gets, and what the card shows: the same without a user or password in an https address.
    url: String,
    shown: String,
}

/// An address in one of the few forms a card takes. Anything else is refused, since git, curl and ssh each read more spellings than a list of
/// bad ones could name: a host of plain letters, a path without `.`, `..`, percent codes or doubled slashes, https or ssh or a folder here.
fn address(url: &str, dir: &Path, never: &[String]) -> Result<Address, CardError> {
    static FORMS: OnceLock<[Regex; 3]> = OnceLock::new();
    let [https, ssh, short] = FORMS.get_or_init(|| {
        let host = r"(?<host>[A-Za-z0-9][A-Za-z0-9.-]*)";
        let path = r"(?<path>~?[A-Za-z0-9_][A-Za-z0-9._~+-]*(?:/[A-Za-z0-9._~+-]+)*/?)";
        let user = r"(?:(?<user>[A-Za-z0-9_][A-Za-z0-9._-]*)@)?";
        [
            format!(r"^https://(?:(?<user>[A-Za-z0-9._~%:+!$-]*)@)?{host}(?::(?<port>\d+))?/{path}$"),
            format!(r"^ssh://{user}{host}(?::(?<port>\d+))?/{path}$"),
            format!(r"^{user}{host}:/?{path}$"),
        ]
        .map(|r| Regex::new(&r).expect("fixed pattern"))
    });
    let odd = || CardError::new(400, "the remote's address is not one a card can show: it takes https://HOST/PATH, ssh://[USER@]HOST/PATH, [USER@]HOST:PATH or a folder, plainly written");
    if hidden_text(url) || url.is_empty() || url.starts_with('-') {
        return Err(odd());
    }
    if !url.contains(':') || url.starts_with(['/', '.']) {
        let real = dir.join(url).canonicalize().map_err(|e| CardError::new(400, format!("cannot read {url}: {e}")))?;
        let place: PathBuf = real.components().take_while(|c| c.as_os_str() != ".git").collect();
        if let Some(w) = protected(&place, &[]) {
            return refuse(400, format!("the push would change {w}"));
        }
        let url = real.to_str().filter(|u| !hidden_text(u)).ok_or_else(odd)?.to_string();
        return Ok(Address { shown: url.clone(), url });
    }
    let (secure, m) = match https.captures(url) {
        Some(m) => (true, m),
        None => (false, ssh.captures(url).or_else(|| short.captures(url)).ok_or_else(odd)?),
    };
    if m["path"].split('/').any(|p| p == "." || p == "..") {
        return Err(odd());
    }
    let host = if secure {
        m["host"].to_string()
    } else {
        // the host an ssh alias stands for
        let mut c = Command::new(system("ssh")?);
        c.arg("-G");
        for (flag, part) in [("-l", "user"), ("-p", "port")] {
            if let Some(v) = m.name(part) {
                c.args([flag, v.as_str()]);
            }
        }
        let o = ask(c.args(["--", &m["host"]]))?;
        String::from_utf8_lossy(&o.stdout).lines().find_map(|l| l.strip_prefix("hostname ").map(String::from)).ok_or_else(|| CardError::new(400, format!("ssh does not know the host {}", &m["host"])))?
    };
    let host = host.trim_end_matches('.').to_lowercase();
    if !never.is_empty() {
        if host.rsplit('.').next().is_some_and(|l| l.starts_with(|c: char| c.is_ascii_digit())) || host.contains(':') {
            return refuse(400, format!("{host} is a bare number address, which cannot be compared with command_never"));
        }
        let plain = format!("{host}/{}", m["path"].to_lowercase());
        if let Some(n) = never.iter().find(|n| !n.is_empty() && plain.contains(&n.to_lowercase())) {
            return refuse(400, format!("the push goes to {plain}, which the config key command_never refuses (`{n}`)"));
        }
    }
    let shown = if secure { url.replacen(&format!("{}@", m.name("user").map_or("", |u| u.as_str())), "", 1) } else { url.to_string() }; // fallback: with no user there is nothing to leave out
    Ok(Address { url: url.to_string(), shown })
}

/// A branch or tag name written plainly: nothing git reads as "the one before", a range, a pattern or a commit.
fn plain_name(n: &str) -> Result<(), CardError> {
    static R: OnceLock<Regex> = OnceLock::new();
    let ok = R.get_or_init(|| Regex::new(r"^[\p{L}\p{N}_][\p{L}\p{N}._/+#-]*$").expect("fixed pattern")).is_match(n);
    if ok && !n.contains("..") && !n.ends_with('.') && !n.contains("//") { Ok(()) } else { refuse(400, format!("{n:?} is not a plain branch or tag name")) }
}

/// The commit a full ref (or HEAD) holds here, or None when there is no such ref.
fn commit(dir: &Path, r: &str) -> Result<Option<String>, CardError> {
    if r == "HEAD" {
        return Ok(Some(git(dir, &["rev-parse", "--verify", "HEAD^{commit}"])?.trim().to_string()));
    }
    let l = git(dir, &["for-each-ref", "--format=%(refname) %(objectname)", r])?;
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
    let [url] = urls.lines().collect::<Vec<_>>()[..] else { return refuse(400, format!("{remote} pushes to several addresses: push to a remote with one")) };
    let to = address(url, dir, never)?;
    // git gets the address itself, not the remote's name: a remote's settings could send the push elsewhere or change branches here. What could
    // still rewrite a bare address is refused.
    let set = git(dir, &["config", "--list", "--name-only", "-z"])?;
    if let Some(k) = set.split('\0').find(|k| ["core.sshcommand", "ssh.variant"].contains(&k.to_lowercase().as_str())) {
        return refuse(400, format!("git's setting {k} could send the push elsewhere"));
    }
    let named = git(dir, &["remote"])?.lines().any(|r| r == to.url);
    let rewritten = set.split('\0').filter(|k| k.starts_with("url.")).any(|k| git(dir, &["config", "--get-all", k]).is_ok_and(|v| v.lines().any(|p| to.url.starts_with(p))));
    if named || rewritten {
        return refuse(400, format!("git's settings would rewrite the address {}", to.shown));
    }
    let delete = opts.iter().any(|o| ["-d", "--delete"].contains(o));
    let lease = opts.contains(&"--force-with-lease");
    let force = opts.iter().any(|o| ["-f", "--force"].contains(o));
    let (mut does, mut specs, mut leases) = (vec![], vec![], vec![]);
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
        let over = if lease {
            // fallback: what this repository last saw there; a tag or a branch never fetched is refused below
            let seen = to.strip_prefix("refs/heads/").map(|b| commit(dir, &format!("refs/remotes/{remote}/{b}"))).transpose()?.flatten();
            let seen = seen.ok_or_else(|| CardError::new(400, format!("--force-with-lease needs to know what {} was: fetch {remote} first", spoken(&to))))?;
            leases.push(format!("--force-with-lease={to}:{seen}"));
            format!(", replacing what is there if that is still {}", brief(&seen))
        } else if force {
            ", replacing what is there".into()
        } else {
            String::new()
        };
        does.push(format!("{} ({}) goes to {} there{over}", spoken(&from), brief(&at), spoken(&to)));
        specs.push(format!("{at}:{to}"));
    }
    // git's settings may not add a tag, a submodule or an option to what the card shows
    let mut args: Vec<String> = ["-c", "push.followTags=false", "-c", "submodule.recurse=false", "-c", "push.pushOption=", "push", "--no-follow-tags", "--recurse-submodules=no", "--receive-pack=git-receive-pack"].iter().map(|s| s.to_string()).collect();
    args.extend(opts.iter().filter(|o| ["-f", "--force", "--atomic"].contains(o)).map(|o| o.to_string()));
    args.extend(leases);
    // git 2.56 writes the fetch rules of the one remote that has this address, so a push to it can delete or move branches here. Two
    // stand-ins with the same address make the match ambiguous, and git then writes nothing here.
    let stand_ins = ["a", "b"].into_iter().flat_map(|n| ["-c".to_string(), format!("remote.job-card-{n}.url={}", to.url)]);
    args.splice(0..0, stand_ins);
    args.push("--".into());
    args.push(to.url);
    args.extend(specs);
    Ok(GitRun { to: to.shown, does, args })
}

/// The first ten characters of a commit.
fn brief(c: &str) -> &str {
    c.get(..10).unwrap_or(c) // fallback: a shorter one is shown whole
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
    if let Some(w) = desk_only(&text) {
        return refuse(400, w);
    }
    // the folder itself may hold the workstation's records (a home folder); what a deletion removes is judged file by file
    let words: Vec<&str> = cmd.iter().map(String::as_str).collect();
    // a deletion of files may be filed from inside a frozen folder (its card takes two taps); no git command may
    let why = match guard(dir, &[], Fixtures::Refused) {
        Guard::Frozen(_) if matches!(words.as_slice(), ["rm", ..] | ["find", ..] | ["git", "clean", ..]) => None,
        _ => protected(dir, &[]),
    };
    if let Some(w) = why.or_else(|| own.iter().find(|o| dir.starts_with(o)).map(|o| format!("{} holds the workstation's own records", o.display()))) {
        return refuse(400, w);
    }
    let (form, rest) = match words.as_slice() {
        ["rm", rest @ ..] => ("rm", rest),
        ["find", rest @ ..] => return aged(rest),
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
                if !["-f", "--force", "--force-with-lease", "-d", "--delete", "--atomic"].contains(o) {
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
                does.push(format!("deletes {kind} {n} ({})", brief(&at)));
            }
            let args = std::iter::once(kind).chain(opts.iter().copied()).chain(["--"]).chain(names.iter().copied()).map(String::from).collect();
            Ok(Form::Git(GitRun { to: String::new(), does, args }))
        }
    }
}

/// `find DIR -type f -mtime +N [-atime +N] -delete`, in this order and with nothing else: find reads its words as a program, so one form only.
fn aged(rest: &[&str]) -> Result<Form, CardError> {
    let days = |w: &str| w.strip_prefix('+').filter(|d| !d.is_empty() && d.len() <= 4 && d.bytes().all(|b| b.is_ascii_digit())).map(|d| Days(d.parse().expect("up to four digits")));
    let (dir, changed, read) = match rest {
        [dir, "-type", "f", "-mtime", m, "-delete"] => (dir, days(m), None),
        [dir, "-type", "f", "-mtime", m, "-atime", a, "-delete"] => (dir, days(m), Some(days(a))),
        _ => return refuse(400, "a card takes: find only as the deletion of old files below one folder, written exactly: find DIR -type f -mtime +N [-atime +N] -delete"),
    };
    // fallback: no default here: an age that is not +N refuses the card
    let (Some(changed), Some(read)) = (changed, read.map_or(Some(None), |r| r.map(Some))) else { return refuse(400, "give the age as +N, whole days: -mtime +7") };
    if dir.starts_with('-') {
        return refuse(400, "name the folder first: find DIR -type f -mtime +N -delete");
    }
    plain_paths(&[dir])?;
    Ok(Form::Aged { dir: dir.to_string(), age: Age { changed, read } })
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
