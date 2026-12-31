//! The user's login `PATH`, for what the dashboard server starts. A service has the bare system `PATH`, so the user's own tools are
//! "command not found" in a session or add-on command it starts.
//!
//! The login shell is asked once per start (`$SHELL -lc 'env -0'`), and only `PATH` is taken from its answer: a session's
//! variables are words of a command line that every user can read in `ps`, so a token a profile exports must not get there.

use crate::core::fallback;
use crate::run::proc;
use std::process::Command;
use std::time::Duration;

/// How long the login shell may take.
pub const LIMIT: Duration = Duration::from_secs(10);

/// Printed by the shell before its environment, so that what a profile prints is not read as part of it.
const MARK: &str = "@@job-login-env@@";

/// The login shell's `PATH`, followed by the folders only `own` (this process's `PATH`) has. A login shell that gives none
/// (no `SHELL`, cannot start, exits with an error, still running at `limit`) is a logged, counted fallback to `own`.
pub fn path(own: &str, get: &dyn Fn(&str) -> Option<String>, limit: Duration) -> String {
    match ask(own, get, limit) {
        Ok(login) => {
            let mut dirs: Vec<&str> = login.split(':').collect();
            let more: Vec<&str> = own.split(':').filter(|d| !dirs.contains(d)).collect();
            dirs.extend(more);
            dirs.join(":")
        }
        Err(cause) => {
            fallback::used("login environment", cause, "the dashboard's own PATH");
            own.to_string()
        }
    }
}

fn ask(own: &str, get: &dyn Fn(&str) -> Option<String>, limit: Duration) -> Result<String, String> {
    let shell = get("SHELL").filter(|s| !s.is_empty()).ok_or("SHELL is not set")?;
    let mut c = Command::new(&shell);
    // the shell starts as at a login: none of this process's other variables (its secrets among them) reach the profile
    c.args(["-lc", &format!("printf '\\0{MARK}\\0'; env -0")]).env_clear().env("PATH", own).env("SHELL", &shell);
    for k in ["HOME", "USER", "LOGNAME", "LANG", "XDG_RUNTIME_DIR"] {
        if let Some(v) = get(k) {
            c.env(k, v);
        }
    }
    let o = proc::run_group(&mut c, limit).map_err(|e| e.to_string())?;
    if !o.succeeded() {
        let said = o.stderr.trim().lines().last().map_or_else(String::new, |l| format!(": {l}")); // fallback: a shell that said nothing adds nothing to the cause
        // fallback: a process ended by a signal has no exit code
        return Err(format!("{shell} -l exited with {}{said}", o.code.map_or_else(|| "a signal".to_string(), |c| c.to_string())));
    }
    let after = o.stdout.split_once(&format!("\0{MARK}\0")).ok_or_else(|| format!("{shell} -l did not print its environment"))?.1;
    after.split('\0').find_map(|v| v.strip_prefix("PATH=")).filter(|p| !p.is_empty()).map(str::to_string).ok_or_else(|| format!("{shell} -l has no PATH"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testutil::scratch;
    use std::time::Instant;

    fn home(name: &str, profile: &str) -> String {
        let d = scratch(&format!("loginenv-{name}"));
        std::fs::write(d.join(".profile"), profile).unwrap();
        d.display().to_string()
    }

    fn ask_in(home: &str, limit: Duration) -> (String, u64) {
        let before = fallback::own::count();
        let p = path("/usr/bin:/bin:/only/here", &|k| match k {
            "HOME" => Some(home.to_string()),
            "SHELL" => Some("/bin/bash".into()),
            _ => None,
        }, limit);
        (p, fallback::own::count() - before)
    }

    #[test]
    fn what_the_profile_prints_is_skipped_and_own_folders_stay() {
        let h = home("noisy", "echo PATH=/not/this\nexport PATH=/from/profile:/usr/bin:/bin\n");
        assert_eq!(ask_in(&h, LIMIT), ("/from/profile:/usr/bin:/bin:/only/here".to_string(), 0));
    }

    #[test]
    fn a_login_shell_that_hangs_is_a_counted_fallback() {
        let h = home("hangs", "sleep 30\n");
        let t = Instant::now();
        assert_eq!(ask_in(&h, Duration::from_millis(300)), ("/usr/bin:/bin:/only/here".to_string(), 1));
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    }

    #[test]
    fn no_shell_is_a_counted_fallback() {
        let before = fallback::own::count();
        assert_eq!(path("/p", &|_| None, LIMIT), "/p");
        assert_eq!(fallback::own::count() - before, 1);
    }
}
