//! Which commands a card may hold: one plain command, by a compiled program, that shows what it runs. Checked when the card is filed and
//! again at the tap (the state file is not trusted).

use super::{refuse, CardError};
use regex::Regex;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The longest command text a card shows.
pub const TEXT_MAX: usize = 2000;

/// Programs that run other text or programs, so the card would not show what really runs.
const HIDES: &[&str] = &[
    "sh", "bash", "dash", "zsh", "ksh", "mksh", "fish", "csh", "tcsh", "busybox", "toybox", "env", "xargs", "nohup", "nice", "ionice", "timeout", "setsid", "stdbuf", "time", "flock", "find", "parallel",
    "watch", "script", "systemd-run", "tmux", "screen", "at", "batch", "crontab", "perl", "ruby", "node", "deno", "bun", "php", "lua", "awk", "gawk", "mawk", "tclsh", "expect", "make", "gmake", "ninja", "cargo",
    "npm", "npx", "pixi", "uv", "uvx", "docker", "podman", "gdb", "strace", "claude", "coreutils",
];
/// Programs that need a password, an administrator, or that end the machine.
const AT_THE_PC: &[&str] = &["sudo", "su", "doas", "pkexec", "runuser", "passwd", "wsl", "powershell", "pwsh", "cmd", "shutdown", "reboot", "poweroff", "halt", "telinit", "init"];

/// The environment a card's programs get: the dashboard's own, without git's or Claude's overrides, and with no password prompt.
pub fn clean(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("GIT_") || k.starts_with("CLAUDE") || k.starts_with("LD_") {
            c.env_remove(&k);
        }
    }
    c.env("LC_ALL", "C.UTF-8").env_remove("LANGUAGE").env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null())
}

/// Bidi, zero-width, control characters and line breaks: text that would read differently from what it is.
pub fn hidden_text(s: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("fixed pattern")).is_match(s)
}

/// `.` and `..` resolved by text, against `dir`.
pub fn joined(dir: &Path, p: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for c in dir.join(p).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Why no card may touch this path, if so: sealed or frozen folders, git's own data, the Claude configuration (hooks, rules, settings) and
/// this tool's configuration and state.
pub fn protected(p: &Path, state_dir: &Path) -> Option<String> {
    static SEALED: OnceLock<Regex> = OnceLock::new();
    let sealed = SEALED.get_or_init(|| Regex::new(r"(?i)(^|[_.-])sealed$").expect("fixed pattern"));
    if p.starts_with(state_dir) {
        return Some(format!("{} holds the workstation's own records", p.display()));
    }
    let parts: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
    for (i, c) in parts.iter().enumerate() {
        let next = parts.get(i + 1).map(String::as_str);
        let what = if c.ends_with("frozen") && !c.ends_with("unfrozen") {
            "a frozen folder"
        } else if sealed.is_match(c) {
            "a sealed folder"
        } else if c == ".git" {
            "git's own data"
        } else if c == ".claude" && next != Some("worktrees") {
            "Claude's own settings, rules or hooks"
        } else if c == ".config" && next == Some("job") {
            "the workstation's settings"
        } else {
            continue;
        };
        return Some(format!("{} is in {what}", p.display()));
    }
    None
}

/// [`protected`], or a folder that holds the workstation's own records.
pub fn protected_tree(p: &Path, state_dir: &Path) -> Option<String> {
    protected(p, state_dir).or_else(|| state_dir.starts_with(p).then(|| format!("{} holds the workstation's own records", p.display())))
}

fn compiled(p: &Path) -> Result<bool, CardError> {
    let mut b = [0u8; 4];
    let mut f = std::fs::File::open(p).map_err(|e| CardError::new(400, format!("cannot read the program {}: {e}", p.display())))?;
    match f.read_exact(&mut b) {
        Ok(()) => Ok(matches!(b, [0x7f, b'E', b'L', b'F'] | [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe])),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => refuse(400, format!("cannot read the program {}: {e}", p.display())),
    }
}

/// Where a program named without a folder is looked for: never the PATH, which differs between an agent's shell and the dashboard.
const SYSTEM_BIN: [&str; 4] = ["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"];

/// The program file a command name means.
fn program(name: &str) -> Result<PathBuf, CardError> {
    use std::os::unix::fs::PermissionsExt;
    let runs = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if p.is_absolute() && runs(&p) { Ok(p) } else { refuse(400, format!("{name} is not a program: give its name or its full path")) };
    }
    SYSTEM_BIN.iter().map(|d| Path::new(d).join(name)).find(|p| runs(p)).ok_or_else(|| CardError::new(400, format!("no program named {name} in {}: give its full path", SYSTEM_BIN.join(", "))))
}

fn word_of(p: &Path) -> String {
    // fallback: a program path always has a last part; an empty name matches no list
    let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    // fallback: a name without .exe is the word itself
    n.strip_suffix(".exe").map_or(n.clone(), String::from)
}

/// A git command's output, or its error text.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, CardError> {
    let o = clean(Command::new("git").arg("-C").arg(dir).args(args)).output().map_err(|e| CardError::new(500, format!("cannot run git: {e}")))?;
    if !o.status.success() {
        return refuse(400, format!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&o.stderr).trim())); // fallback: every call names a subcommand
    }
    String::from_utf8(o.stdout).map_err(|_| CardError::new(400, "git printed a name that is not text"))
}

/// Text the config key `command_never` refuses, matched without case and with `git@host:owner` read as `host/owner`.
fn never_hit<'a>(never: &'a [String], text: &str) -> Option<&'a String> {
    let t = text.to_lowercase().replace(':', "/");
    never.iter().find(|n| !n.is_empty() && t.contains(&n.to_lowercase()))
}

/// Every rule on a command; the answer is the program file it runs.
pub fn check(cmd: &[String], dir: &Path, never: &[String], state_dir: &Path) -> Result<PathBuf, CardError> {
    let Some((name, args)) = cmd.split_first() else { return refuse(400, "give the command after --") };
    let text = crate::cli::text::shlex_join(cmd);
    if text.chars().count() > TEXT_MAX {
        return refuse(400, format!("the command is {} characters; a card shows at most {TEXT_MAX}", text.chars().count()));
    }
    if cmd.iter().any(|a| hidden_text(a)) {
        return refuse(400, "the command holds a line break or a hidden character");
    }
    let file = program(name)?;
    let real = file.canonicalize().map_err(|e| CardError::new(400, format!("cannot follow {}: {e}", file.display())))?;
    for w in [word_of(&file), word_of(&real)] {
        if AT_THE_PC.contains(&w.as_str()) {
            return refuse(400, format!("{w} needs the user at the PC: a card cannot run it"));
        }
        if w == "job" {
            return refuse(400, "job commands have their own buttons on the dashboard");
        }
        if HIDES.contains(&w.as_str()) || w.starts_with("python") || w.starts_with("pypy") {
            return refuse(400, format!("{w} runs other text or programs, so the card would not show what runs: give the plain command, or register a script with `job run --hold`"));
        }
    }
    if !compiled(&real)? {
        return refuse(400, format!("{} is a script, so the card would not show what runs: register it with `job run --hold`", real.display()));
    }
    let is_git = word_of(&real) == "git";
    if args.iter().any(|a| ["poweroff", "reboot", "halt", "kexec"].contains(&a.as_str())) && word_of(&real).ends_with("ctl") {
        return refuse(400, "turning the machine off needs the user at the PC");
    }
    if let Some(n) = never_hit(never, &text) {
        return refuse(400, format!("the config key command_never refuses `{n}`"));
    }
    if let Some(w) = protected(dir, state_dir) {
        return refuse(400, w);
    }
    // each argument as a path, with the parts of --option=path and host:path
    for a in args {
        for piece in std::iter::once(a.as_str()).chain(a.split(['=', ':'])) {
            let p = joined(dir, piece);
            let real = p.canonicalize().ok(); // fallback: an argument that is no existing path has nothing to follow
            for p in std::iter::once(&p).chain(real.as_ref()) {
                // an argument that is not a path resolves inside `dir`, which was checked above; only what it adds is judged
                if p != dir {
                    if let Some(w) = protected_tree(p, state_dir) {
                        return refuse(400, w);
                    }
                }
            }
        }
    }
    if is_git {
        git_rules(args, dir, never)?;
    }
    if word_of(&real) == "gh" && !never.is_empty() && !args.iter().any(|a| a == "-R" || a == "--repo" || a.starts_with("--repo=")) {
        return refuse(400, "name the repository with -R OWNER/REPO, so the card shows where it goes");
    }
    Ok(file)
}

fn git_rules(args: &[String], dir: &Path, never: &[String]) -> Result<(), CardError> {
    let Some(sub) = args.first().filter(|s| !s.starts_with('-')) else {
        return refuse(400, "a git card starts with the git command itself (git push ...), with no option before it; give the folder with --dir");
    };
    // a built-in command cannot be an alias, and an alias or an add-on program would hide what runs
    if !git(dir, &["--list-cmds=builtins"])?.lines().any(|l| l == sub) {
        return refuse(400, format!("`git {sub}` is not one of git's own commands: an alias or an add-on would hide what runs"));
    }
    if sub == "push" {
        // fallback: with no remote named, every remote is checked, since which one git picks depends on the branch
        let named = args[1..].iter().find(|a| !a.starts_with('-'));
        let names = git(dir, &["remote"])?;
        for r in names.lines().filter(|r| named.is_none_or(|n| n == r)) {
            if let Some(n) = never_hit(never, &git(dir, &["remote", "get-url", "--push", "--all", r])?) {
                return refuse(400, format!("the remote {r} is one the config key command_never refuses (`{n}`)"));
            }
        }
    }
    Ok(())
}
