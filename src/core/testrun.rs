//! What a test server (`JOBRS_TEST_UNITS` set) may start by itself: the one switch of every background loop and startup task that
//! leaves this PC or reads the real machine. A real server is allowed all of it. A test server is allowed only what
//! `JOBRS_TEST_OUTSIDE` names (a comma list of `claude`, `github`, `disks`, `vpn`), and, run with the account's own home folder, reads
//! scratch folders in place of the home-based defaults (a test that wants a folder names it in its config or environment).

use super::config::{real_env, Config};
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
