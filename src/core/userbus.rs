//! Reaching the user's systemd from a process started without XDG_RUNTIME_DIR (a plain shell, a hook): every `systemctl --user`
//! and `systemd-run --user` call takes its environment from here, so the variable is filled in one place.

use super::config::real_env;
use super::fallback;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;

/// Test runs only (`JOBRS_TEST_UNITS` set): the folder that stands in for `/run/user`.
pub const TEST_BASE_ENV: &str = "JOBRS_TEST_RUNTIME_BASE";

/// The environment reader: the process's own, or a test's.
pub type Get<'a> = &'a dyn Fn(&str) -> Option<String>;

/// This user's id.
pub fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn base(get: Get) -> PathBuf {
    let test = get("JOBRS_TEST_UNITS").filter(|v| !v.is_empty()).and_then(|_| get(TEST_BASE_ENV));
    // fallback: not a test run, so the folder is the system's own
    test.map_or_else(|| PathBuf::from("/run/user"), PathBuf::from)
}

/// The variables a user-manager call needs on top of its environment: none when XDG_RUNTIME_DIR is set and not empty, else
/// XDG_RUNTIME_DIR (and DBUS_SESSION_BUS_ADDRESS when unset and the socket exists). The error names the cause and the fix.
pub fn missing_vars(get: Get, uid: u32) -> Result<Vec<(&'static str, String)>, String> {
    let set = |name: &str| get(name).is_some_and(|v| !v.is_empty());
    if set("XDG_RUNTIME_DIR") {
        return Ok(vec![]);
    }
    let dir = base(get).join(uid.to_string());
    let shown = dir.display().to_string();
    let bad = |cause: String| format!("XDG_RUNTIME_DIR is not set and {shown} {cause}. Fix: export XDG_RUNTIME_DIR={shown}, or enable lingering (`sudo loginctl enable-linger $USER`)");
    let meta = std::fs::metadata(&dir).map_err(|e| bad(if e.kind() == std::io::ErrorKind::NotFound { "does not exist".into() } else { format!("cannot be read: {e}") }))?;
    if !meta.is_dir() {
        return Err(bad("is not a folder".into()));
    }
    if meta.uid() != uid {
        return Err(bad(format!("is owned by user id {}, not {uid}", meta.uid())));
    }
    let bus = dir.join("bus");
    let mut vars = vec![("XDG_RUNTIME_DIR", shown.clone())];
    if !set("DBUS_SESSION_BUS_ADDRESS") && bus.exists() {
        vars.push(("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", bus.display())));
    }
    Ok(vars)
}

/// [`missing_vars`], logged once per process when it fills something.
pub fn filled_vars(get: Get, uid: u32) -> Result<Vec<(&'static str, String)>, String> {
    let vars = missing_vars(get, uid)?;
    if !vars.is_empty() {
        let used: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
        fallback::used_once("userbus", "user bus", "XDG_RUNTIME_DIR is not set", &used.join(" "));
    }
    Ok(vars)
}

/// The XDG_RUNTIME_DIR that this process's user-manager calls get, if there is one.
pub fn runtime_dir() -> Option<String> {
    // fallback: no usable folder gives None; the systemd probe in `run::choose` names the cause
    let vars = filled_vars(&real_env, uid()).unwrap_or_default();
    let filled = vars.into_iter().find(|(k, _)| *k == "XDG_RUNTIME_DIR").map(|(_, v)| v);
    filled.or_else(|| real_env("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()))
}

/// A `systemctl` or `systemd-run` command with the user bus variables filled in.
pub fn command(program: &str) -> Command {
    let mut c = Command::new(program);
    // fallback: with no usable folder the call runs as it is and fails; the probe in `run::choose` names the cause
    c.envs(filled_vars(&real_env, uid()).unwrap_or_default());
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, String)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone())
    }

    #[test]
    fn a_folder_of_another_user_or_a_file_is_refused_by_name() {
        let base = crate::core::testutil::scratch("userbus");
        let pairs = [("JOBRS_TEST_UNITS", "1".to_string()), (TEST_BASE_ENV, base.display().to_string())];
        let other = uid() + 1;
        std::fs::create_dir(base.join(other.to_string())).unwrap();
        let e = missing_vars(&env(&pairs), other).unwrap_err();
        assert!(e.contains(&format!("is owned by user id {}, not {other}", uid())), "{e}");
        std::fs::write(base.join(uid().to_string()), "").unwrap();
        let e = missing_vars(&env(&pairs), uid()).unwrap_err();
        assert!(e.contains("is not a folder"), "{e}");
    }

    #[test]
    fn the_base_override_needs_a_test_run() {
        let pairs = [(TEST_BASE_ENV, "/elsewhere".to_string())];
        assert_eq!(base(&env(&pairs)), PathBuf::from("/run/user"));
    }
}
