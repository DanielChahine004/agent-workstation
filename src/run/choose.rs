//! The choice of back-end at start (design section 5): macOS runs `Posix`; Linux runs `Systemd` when `systemd --user` answers,
//! else `Posix`. `JOB_BACKEND=posix|systemd` forces one; a forced `systemd` that cannot be reached is an error.

use super::proc;
use super::systemd::Systemd;
use crate::core::config::real_env;
use crate::core::{userbus, Error, Result};
use std::time::Duration;

/// Environment variable that forces the back-end (`posix` or `systemd`; unset or empty means choose).
pub const ENV: &str = "JOB_BACKEND";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Systemd,
    Posix,
}

/// The back-end and the reason, for the first line of `job serve`, `job memguard` and `job install`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub kind: Kind,
    pub why: String,
}

impl Choice {
    pub fn line(&self) -> String {
        format!("back-end: {} ({})", if self.kind == Kind::Posix { "Posix" } else { "Systemd" }, self.why)
    }
}

/// What the machine says about systemd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemdState {
    /// `systemd --user` answers.
    Reachable,
    /// The machine did not boot with systemd (a container, a minimal image): no systemd to reach, which is a fact and not a fault.
    NotBooted,
    /// The machine runs systemd but `systemd --user` does not answer; the text is the cause.
    Unreachable(String),
    /// As `Unreachable`, and the cause is that there is no runtime folder to fill XDG_RUNTIME_DIR with; the text holds the fix.
    NoRuntimeDir(String),
}

/// Whether `systemd --user` answers. A machine that did not boot with systemd (no `/run/systemd/system`, the test `sd_booted()` makes) has none to reach.
pub fn systemd_state() -> Result<SystemdState> {
    if !cfg!(target_os = "linux") || !std::path::Path::new("/run/systemd/system").is_dir() {
        return Ok(SystemdState::NotBooted);
    }
    Ok(match proc::run(userbus::command("systemctl").args(["--user", "show", "-p", "Version", "--value"]), Some(Duration::from_secs(10))) {
        Ok(o) if o.succeeded() => SystemdState::Reachable,
        Ok(o) => {
            let said = format!("systemctl --user failed: {}", o.stderr.trim());
            match userbus::missing_vars(&real_env, userbus::uid()) {
                Err(cause) => SystemdState::NoRuntimeDir(format!("{cause} ({said})")),
                Ok(_) => SystemdState::Unreachable(said),
            }
        }
        Err(e) => SystemdState::Unreachable(e.to_string()),
    })
}

/// The decision itself, from its inputs: the forced value, whether this is macOS, and what systemd answered. A machine that runs
/// systemd but cannot reach `systemd --user` is an error whether or not a back-end is forced (a quiet switch to `Posix` would
/// start jobs outside the cgroups the other sessions' jobs use); `JOB_BACKEND=posix` is the explicit way to run without it.
pub fn decide(forced: Option<&str>, macos: bool, systemd: SystemdState) -> Result<Choice> {
    let pick = |kind, why: &str| Ok(Choice { kind, why: why.to_string() });
    let down = |why: &str| Error::Config(format!("{ENV}=systemd, but systemd --user is not reachable: {why}"));
    match forced.filter(|f| !f.is_empty()) {
        Some("posix") => pick(Kind::Posix, &format!("forced by {ENV}=posix")),
        Some("systemd") if macos => Err(Error::Config(format!("{ENV}=systemd: macOS has no systemd"))),
        Some("systemd") => match systemd {
            SystemdState::Reachable => pick(Kind::Systemd, &format!("forced by {ENV}=systemd")),
            SystemdState::NotBooted => Err(down("this machine did not boot with systemd")),
            SystemdState::Unreachable(why) | SystemdState::NoRuntimeDir(why) => Err(down(&why)),
        },
        Some(other) => Err(Error::Config(format!("{ENV}={other:?}: use `posix` or `systemd`"))),
        None if macos => pick(Kind::Posix, "macOS"),
        None => match systemd {
            SystemdState::Reachable => pick(Kind::Systemd, "systemd --user answers"),
            SystemdState::NotBooted => pick(Kind::Posix, "this machine did not boot with systemd"),
            SystemdState::Unreachable(why) => Err(Error::Config(format!("systemd --user is not reachable: {why}; fix it, or set {ENV}=posix to run jobs without systemd"))),
            SystemdState::NoRuntimeDir(why) => Err(Error::Config(format!("systemd --user is not reachable: {why}"))),
        },
    }
}

fn forced() -> Result<Option<String>> {
    match std::env::var(ENV) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(Error::Config(format!("{ENV}: {e}"))),
    }
}

/// Choose from this process's environment. With `check_support`, a `Systemd` choice first requires that `systemd --user` answers,
/// systemd 246 or newer, cgroup v2 and the `cpu` and `memory` controllers (the missing item is named in the error; no fallback to
/// `Posix`). Without it (a server that shows jobs on a machine without systemd), a forced `systemd` is taken as asked, and each
/// step that needs a unit fails with systemd's own error.
pub fn choose(check_support: bool) -> Result<Choice> {
    let forced = forced()?;
    let unset = forced.as_deref().is_none_or(str::is_empty);
    let wants_probe = unset || (check_support && forced.as_deref() == Some("systemd"));
    // the probe runs a command, so it is skipped when it cannot change the answer
    let reachable = if wants_probe && !cfg!(target_os = "macos") { systemd_state()? } else { SystemdState::Reachable };
    let c = decide(forced.as_deref(), cfg!(target_os = "macos"), reachable)?;
    if c.kind == Kind::Systemd && check_support {
        Systemd::check_support()?;
    }
    Ok(c)
}

/// The back-end of a runner: `Posix` when its launcher set [`ENV`]`=posix` in the runner's environment, else `Systemd`.
pub fn runner_kind() -> Result<Kind> {
    match forced()?.as_deref() {
        Some("posix") => Ok(Kind::Posix),
        None | Some("") | Some("systemd") => Ok(Kind::Systemd),
        Some(other) => Err(Error::Config(format!("{ENV}={other:?}: use `posix` or `systemd`"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(forced: Option<&str>, macos: bool, sd: SystemdState) -> Result<Kind> {
        decide(forced, macos, sd).map(|c| c.kind)
    }

    fn down(why: &str) -> SystemdState {
        SystemdState::Unreachable(why.into())
    }

    #[test]
    fn the_choice_follows_design_section_5() {
        assert_eq!(kind(None, true, SystemdState::Reachable).unwrap(), Kind::Posix, "macOS -> Posix, even if something answers");
        assert_eq!(kind(None, false, SystemdState::Reachable).unwrap(), Kind::Systemd);
        let c = decide(None, false, SystemdState::NotBooted).unwrap();
        assert_eq!(c.kind, Kind::Posix);
        assert!(c.line().contains("did not boot with systemd"), "{}", c.line());
        assert_eq!(kind(Some(""), false, SystemdState::Reachable).unwrap(), Kind::Systemd, "empty means unset");
    }

    #[test]
    fn an_unreachable_systemd_that_is_not_forced_stops_naming_the_cause_and_the_way_out() {
        // stage 6a review: this case quietly chose Posix, whose records then marked every running systemd job lost
        let e = kind(None, false, down("no bus")).unwrap_err().to_string();
        assert!(e.contains("no bus") && e.contains("JOB_BACKEND=posix") && e.contains("not reachable"), "{e}");
    }

    #[test]
    fn a_forced_choice_is_obeyed_and_a_forced_unreachable_systemd_is_an_error() {
        assert_eq!(kind(Some("posix"), false, SystemdState::Reachable).unwrap(), Kind::Posix);
        assert_eq!(kind(Some("posix"), false, down("down")).unwrap(), Kind::Posix);
        assert_eq!(kind(Some("systemd"), false, SystemdState::Reachable).unwrap(), Kind::Systemd);
        let e = kind(Some("systemd"), false, down("no bus")).unwrap_err().to_string();
        assert!(e.contains("JOB_BACKEND=systemd") && e.contains("not reachable") && e.contains("no bus"), "{e}");
        assert!(kind(Some("systemd"), false, SystemdState::NotBooted).is_err());
        assert!(kind(Some("systemd"), true, SystemdState::Reachable).unwrap_err().to_string().contains("macOS has no systemd"));
        assert!(kind(Some("launchd"), false, SystemdState::Reachable).unwrap_err().to_string().contains("use `posix` or `systemd`"));
    }
}
