//! What a test server (`JOBRS_TEST_UNITS` set) may start by itself: the one switch of every background loop and startup task that
//! leaves this PC or reads the real machine. A real server is allowed all of it. A test server is allowed only what
//! `JOBRS_TEST_OUTSIDE` names (a comma list of `claude`, `github`, `disks`, `vpn`), and, run with the account's own home folder, reads
//! scratch folders in place of the home-based defaults (a test that wants a folder names it in its config or environment).

use super::config::{real_env, Config};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub const OUTSIDE_ENV: &str = "JOBRS_TEST_OUTSIDE";

/// A kind of work a test server does not start by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outside {
    /// `claude` calls: plan usage, the sign-in check, the hourly away nudge.
    Claude,
    /// `gh` calls: the GitHub poller and the upstream watch.
    GitHub,
    /// The folder-size and Windows drive scans of the real disks.
    Disks,
    /// The Windows reading of `[vpn]`.
    Vpn,
}

impl Outside {
    fn name(self) -> &'static str {
        match self {
            Outside::Claude => "claude",
            Outside::GitHub => "github",
            Outside::Disks => "disks",
            Outside::Vpn => "vpn",
        }
    }
}

/// May this process start `what` by itself?
pub fn allowed(what: Outside) -> bool {
    allowed_in(what, &real_env)
}

fn allowed_in(what: Outside, env: &dyn Fn(&str) -> Option<String>) -> bool {
    if env("JOBRS_TEST_UNITS").is_none_or(|v| v.is_empty()) {
        return true;
    }
    env(OUTSIDE_ENV).is_some_and(|v| v.split(',').any(|n| n.trim() == what.name()))
}

/// Is this process a test or a test's server? A unit test (`cfg(test)`), a test server (`JOBRS_TEST_UNITS`), or anything `cargo
/// test` or `cargo run` started: cargo says so in the environment, which an integration test that builds an `App` in its own
/// process carries too, and a server installed on a machine never does.
pub fn under_test() -> bool {
    cfg!(test) || under_test_in(&real_env)
}

fn under_test_in(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("JOBRS_TEST_UNITS").is_some_and(|v| !v.is_empty()) || (env("CARGO_MANIFEST_DIR").is_some() && env("CARGO_PKG_NAME").as_deref() == Some(env!("CARGO_PKG_NAME")))
}

/// Programs that leave this machine, or change it or the user's screen beyond the folders they are given. Under test each is only a
/// test's own stand-in. By file name, lower case, without `.exe`.
const OUTSIDE: [&str; 18] = ["claude", "tailscale", "gh", "ssh", "scp", "sftp", "ssh-keygen", "ssh-copy-id", "pixi", "sudo", "loginctl", "wslview", "xdg-open", "open", "cmd", "powershell", "wsl", "curl"];

fn is_outside(p: &Path) -> bool {
    // fallback: a path with no file name, or one that is not text, is no program of the list
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    OUTSIDE.contains(&name.strip_suffix(".exe").unwrap_or(&name)) // fallback: a name with no `.exe` is compared as it is
}

/// The program to start for `named`, for every `Command` whose program is not a fixed local tool (tests/lint.rs). A name of
/// [`OUTSIDE`] (or a link to one) is, under test, only a test's own stand-in, a file in a test folder; any other program passes.
pub fn program(named: impl AsRef<OsStr>) -> Result<PathBuf, String> {
    program_on(named, std::env::var_os("PATH").as_deref())
}

/// [`program`] for a command that gets a PATH of its own, on which a bare name is then found.
pub fn program_on(named: impl AsRef<OsStr>, path: Option<&OsStr>) -> Result<PathBuf, String> {
    guarded(Path::new(named.as_ref()), path, false)
}

/// The program to start for the `claude` named `program`, for every caller that runs Claude Code: under test it is only a stand-in,
/// whatever the file is called. The real one contacts its service, and its sign-in waits for a person (2 Jan 2027:
/// `tests/routes_list.rs` posted `/api/cli-auth/start`, and each run left a `claude auth login` running).
pub fn claude_program(program: &str) -> Result<PathBuf, String> {
    guarded(Path::new(program), std::env::var_os("PATH").as_deref(), true)
}

fn guarded(named: &Path, search: Option<&OsStr>, always: bool) -> Result<PathBuf, String> {
    let as_named = || Ok(named.to_path_buf());
    if !under_test() {
        return as_named();
    }
    let found = if named.components().count() > 1 {
        Some(named.to_path_buf())
    } else {
        // fallback: no PATH means a bare name is found nowhere, and nothing is started
        search.and_then(|p| std::env::split_paths(p).map(|d| d.join(named)).find(|f| is_executable(f)))
    };
    // no such file: starting it fails and says so
    let Some(found) = found else { return as_named() };
    let real = match std::fs::canonicalize(&found) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return as_named(),
        Err(e) => return Err(format!("a test starts no real {}: it cannot be resolved: {e}", found.display())),
    };
    if !(always || is_outside(named) || is_outside(&real)) {
        return as_named();
    }
    if test_folders().iter().any(|d| real.starts_with(d)) {
        return Ok(found);
    }
    // fallback: a path with no file name is shown whole
    let name = named.file_name().unwrap_or(named.as_os_str()).to_string_lossy();
    Err(format!("a test starts no real {name}: {} is not a stand-in in a test folder", real.display()))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    // fallback: a path that cannot be read is not a program found there
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Before a card's `git push`: under test the address (the argument after `--`) is a folder inside a test folder.
pub fn git_push(args: &[String], dir: &Path) -> Result<(), String> {
    if !under_test() || !args.iter().any(|a| a == "push") {
        return Ok(());
    }
    let address = args.iter().position(|a| a == "--").and_then(|i| args.get(i + 1)).ok_or("a test starts no real git push: the arguments name no address after `--`")?;
    match std::fs::canonicalize(dir.join(address)) {
        Ok(p) if test_folders().iter().any(|d| p.starts_with(d)) => Ok(()),
        _ => Err(format!("a test starts no real git push: {address} is not a folder in a test folder")),
    }
}

/// Where tests make their folders: the system's temporary folder, the checkout's `target/` and the build folder of this program.
fn test_folders() -> Vec<PathBuf> {
    let mut dirs = vec![std::env::temp_dir(), Path::new(env!("CARGO_MANIFEST_DIR")).join("target")];
    match std::env::current_exe() {
        Ok(exe) => dirs.extend(exe.ancestors().find(|d| d.join("CACHEDIR.TAG").is_file()).map(Path::to_path_buf)),
        // the other folders still stand: a stand-in in the build folder is then refused, loudly
        Err(e) => eprintln!("job: cannot tell which program this is, so its build folder holds no stand-in: {e}"),
    }
    // fallback: a folder that does not exist holds no stand-in
    dirs.iter().filter_map(|d| std::fs::canonicalize(d).ok()).collect()
}

/// The home folder of this account in the password file, whatever `$HOME` says.
pub fn account_home() -> Result<PathBuf, String> {
    // SAFETY: getpwuid returns null or a pointer to a static record; it is read at once, before any server thread starts
    let p = unsafe { libc::getpwuid(libc::getuid()) };
    if p.is_null() {
        return Err("this user has no entry in the password file".into());
    }
    // SAFETY: a non-null record holds a NUL-terminated home folder
    let dir = unsafe { std::ffi::CStr::from_ptr((*p).pw_dir) };
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

/// For a test server whose home is the account's own: every folder or file the config took from that home by default now lies under
/// `scratch`. A value the test set itself (another folder) stays.
pub fn hide_home(cfg: &mut Config, home: &Path, scratch: &Path) {
    let swap = |p: &mut PathBuf, rel: &str| {
        if *p == home.join(rel) {
            *p = scratch.join(rel);
        }
    };
    for p in cfg.project_roots.iter_mut() {
        swap(p, "Code");
    }
    for p in cfg.claude_homes.iter_mut() {
        swap(p, ".claude");
    }
    swap(&mut cfg.opt_root, "opt");
    swap(&mut cfg.roster, ".claude/roster.md");
    swap(&mut cfg.away_file, ".claude/away-mode.md");
    swap(&mut cfg.away_log, ".claude/away-log.md");
    swap(&mut cfg.apps_dir, ".local/share/job-rs/apps");
    swap(&mut cfg.machines_file, ".config/jobs/machines.toml");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_real_server_is_allowed_everything_and_a_test_server_only_what_it_names() {
        let real = |_: &str| None;
        let test = |k: &str| (k == "JOBRS_TEST_UNITS").then(|| "1".to_string());
        let named = |k: &str| match k {
            "JOBRS_TEST_UNITS" => Some("1".to_string()),
            OUTSIDE_ENV => Some("github".to_string()),
            _ => None,
        };
        for w in [Outside::Claude, Outside::GitHub, Outside::Disks] {
            assert!(allowed_in(w, &real));
            assert!(!allowed_in(w, &test));
            assert_eq!(allowed_in(w, &named), w == Outside::GitHub);
        }
    }

    #[test]
    fn a_test_starts_only_a_claude_stand_in_from_a_test_folder() {
        for real in ["/bin/sh", "sh"] {
            let e = claude_program(real).unwrap_err();
            assert!(e.contains("a test starts no real"), "{e}");
        }
        let exe = crate::core::testutil::scratch("testrun-claude").join("claude");
        crate::core::exe::write_exe(&exe, "#!/bin/sh\n", 0o755).unwrap();
        assert_eq!(claude_program(exe.to_str().unwrap()), Ok(exe.clone()));
        // a link in a test folder to a program outside is that program
        let link = exe.with_file_name("linked");
        std::os::unix::fs::symlink("/bin/sh", &link).unwrap();
        assert!(claude_program(link.to_str().unwrap()).is_err());
        assert_eq!(claude_program("/nonexistent/claude"), Ok("/nonexistent/claude".into()));
    }

    #[test]
    fn an_outside_program_is_a_stand_in_and_any_other_passes() {
        let dir = crate::core::testutil::scratch("testrun-outside");
        // a program outside every test folder, under each listed name
        for name in ["tailscale", "gh", "ssh", "pixi", "cmd.exe", "Tailscale"] {
            let link = dir.join(name);
            std::os::unix::fs::symlink("/bin/sh", &link).unwrap();
            let e = program(&link).unwrap_err();
            assert!(e.contains("a test starts no real") && e.contains(name), "{e}");
            assert!(program_on(name, Some(dir.as_os_str())).is_err(), "{name} on a PATH of its own");
            std::fs::remove_file(&link).unwrap();
            crate::core::exe::write_exe(&link, "#!/bin/sh\n", 0o755).unwrap();
            assert_eq!(program_on(name, Some(dir.as_os_str())), Ok(link));
        }
        // a link of another name to an outside program is that program
        assert_eq!(program("/bin/sh"), Ok("/bin/sh".into()));
        assert_eq!(program("sh"), Ok("sh".into()));
    }

    #[test]
    fn a_test_pushes_only_into_a_test_folder() {
        let dir = crate::core::testutil::scratch("testrun-push");
        let args = |to: &str| ["-c", "a=b", "push", "--", to, "x:y"].map(String::from).to_vec();
        assert_eq!(git_push(&args(dir.to_str().unwrap()), &dir), Ok(()));
        for to in ["https://github.com/o/r", "git@github.com:o/r", "/usr"] {
            assert!(git_push(&args(to), &dir).unwrap_err().contains("no real git push"), "{to}");
        }
        assert_eq!(git_push(&["status".to_string()], &dir), Ok(()));
    }

    #[test]
    fn a_test_server_and_a_cargo_run_are_under_test_and_an_installed_server_is_not() {
        assert!(!under_test_in(&|_| None));
        assert!(under_test_in(&|k| (k == "JOBRS_TEST_UNITS").then(|| "1".into())));
        assert!(under_test_in(&|k| match k {
            "CARGO_MANIFEST_DIR" => Some("/x".into()),
            "CARGO_PKG_NAME" => Some("job".into()),
            _ => None,
        }));
        // another project's `cargo run` that starts the installed `job`
        assert!(!under_test_in(&|k| (k.starts_with("CARGO_")).then(|| "other".into())));
    }

    #[test]
    fn home_defaults_move_to_scratch_and_named_folders_stay() {
        let env = |k: &str| match k {
            "HOME" => Some("/h".to_string()),
            "JOB_CLAUDE_HOMES" => Some("/made/up".to_string()),
            _ => None,
        };
        let mut c = Config::parse(None, "test", &env).unwrap();
        hide_home(&mut c, Path::new("/h"), Path::new("/s"));
        assert_eq!(c.project_roots, [PathBuf::from("/s/Code")]);
        assert_eq!(c.claude_homes, [PathBuf::from("/made/up")]);
        assert_eq!((c.opt_root, c.apps_dir), (PathBuf::from("/s/opt"), PathBuf::from("/s/.local/share/job-rs/apps")));
    }
}
