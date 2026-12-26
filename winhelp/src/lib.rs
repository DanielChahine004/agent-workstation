//! Windows helper (plan/specs/winhelp_design_out.md, first version; plan/specs/winhelp_review2.md for its place at sign-in). While the
//! dashboard's Linux distribution is stopped it listens on the dashboard's own port, on this PC's loopback address only, and answers
//! with one page: "Linux is stopped", since when, the record of what happened, and a Start Linux button. It closes the port as soon as
//! Linux runs, so the dashboard (through WSL's port forwarding) takes it back.
//!
//! Its place: a Startup shortcut of its own, beside the unchanged one that keeps WSL running. It never starts, owns or stops that
//! keeper, and starts Linux only on a Start request, with a hidden `wsl.exe` of its own. If the helper is missing, blocked or ends, the
//! PC behaves as it does without it.
//!
//! Flow: `serve::run` owns one `Helper` and the listener. Every 500 ms it asks the `Platform` whether Linux runs (`Helper::tick`); the
//! answer says whether to hold the port. Each connection is read on its own thread and handed to the loop, which answers it from
//! `Helper::answer`. A Start request drops the listener first, then starts Linux.
//!
//! Windows calls live only in `win.rs`; everything else runs (and is tested) on any system through the `Platform` trait.

pub mod helper;
pub mod http;
pub mod page;
pub mod record;
pub mod serve;
pub mod token;
#[cfg(windows)]
pub mod win;

/// This build's version: the same as the `job` binary it ships with (tests/version.rs).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Seconds since 1970 (UTC). The page turns them into local time in the browser, so the helper needs no time-zone data.
pub type UnixSecs = i64;

pub fn now() -> UnixSecs {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("the clock is after 1970").as_secs() as i64
}

/// A moment on the monotonic clock, as whole seconds after the helper's own origin. Only `Mono::since` (from a `std::time::Instant`)
/// and tests make one, so a wall-clock time cannot be passed where a duration is measured: every wait and limit of the helper (the
/// first minute, the start wait, a token's life) is on this clock, and a change of the PC's clock moves none of them (review 4, 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mono(u64);

impl Mono {
    pub fn since(origin: std::time::Instant) -> Mono {
        Mono(origin.elapsed().as_secs())
    }
    /// Seconds from `earlier` to this moment; 0 if `earlier` is later.
    pub fn secs_after(self, earlier: Mono) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
    pub fn plus(self, secs: u64) -> Mono {
        Mono(self.0.saturating_add(secs))
    }
    #[cfg(test)]
    pub fn at(secs: u64) -> Mono {
        Mono(secs)
    }
}

/// One moment on both clocks: `wall` for the record and the page only, `mono` for every duration.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub wall: UnixSecs,
    pub mono: Mono,
}

/// Win32's ERROR_NO_MORE_FILES: the only way a process list ends complete.
pub const ERROR_NO_MORE_FILES: i32 = 18;

/// Whether a process list that stopped with this last error is whole (review 4, 1): only ERROR_NO_MORE_FILES ends it; any other stop
/// is an error, which counts as up.
pub fn list_complete(last_error: Option<i32>) -> Result<(), String> {
    match last_error {
        Some(ERROR_NO_MORE_FILES) => Ok(()),
        Some(c) => Err(format!("the process list stopped early (Windows error {c})")),
        None => Err("the process list stopped early, with no Windows error".into()),
    }
}

/// The helper holds the port only for WSL 2 (review 4, 8): a WSL 1 distribution runs with no machine process, so it would read as
/// down while it runs. Ok only when a distribution is registered and every one is version 2; otherwise the reason not to hold.
pub fn all_wsl2(ds: &[(String, Option<u32>)]) -> Result<(), String> {
    if ds.is_empty() {
        return Err("no WSL distribution is registered".into());
    }
    for (name, v) in ds {
        match v {
            Some(2) => {}
            Some(v) => return Err(format!("{name} is WSL {v}, which runs with no machine process, so the helper cannot tell whether it runs")),
            None => return Err(format!("the WSL version of {name} cannot be read")),
        }
    }
    Ok(())
}

/// Whether Linux runs, as far as the helper can prove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linux {
    Up,
    Down,
}

/// What the helper needs from the system. The Windows one is `win::Windows`; tests use a fake.
pub trait Platform {
    /// Whether Linux runs (`linux_from_processes`); an error counts as up.
    fn linux(&mut self) -> Result<Linux, String>;
    /// Start a hidden `wsl.exe --exec sleep infinity` of the helper's own (which starts Linux and keeps it running). `Some` is a fact
    /// about the start for the record (an earlier one of its own still hanging).
    fn start_linux(&mut self) -> Result<Option<String>, String>;
    /// The programs that started `wsl.exe` in the last few seconds (not the helper's own), for the record when Linux came up
    /// without a request: each as "Parent.exe" or "Grandparent.exe > Parent.exe".
    fn recent_starters(&mut self) -> Vec<String>;
}

/// Whether Linux runs, from the names of the running processes, failing towards "up" (review 3): Down only when no WSL machine
/// process is there at all, neither `vmmemWSL` (WSL 2.x) nor `vmmem` (older WSL; also Windows Sandbox and other Hyper-V machines).
/// The cost, accepted: another distribution, or a Sandbox, keeping a machine up while the dashboard's distribution is stopped means
/// no page. `Helper::tick` adds the rest of the proof (two reads in a row, not in the first minute); a failed snapshot is an error,
/// which counts as up there.
pub fn linux_from_processes<'a>(names: impl IntoIterator<Item = &'a str>) -> Linux {
    let vm = names.into_iter().any(|n| {
        let n = n.trim_end_matches(".exe");
        n.eq_ignore_ascii_case("vmmemWSL") || n.eq_ignore_ascii_case("vmmem")
    });
    if vm {
        Linux::Up
    } else {
        Linux::Down
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn down_only_with_no_machine_process() {
        assert_eq!(linux_from_processes(["System", "vmmemWSL", "wslservice"]), Linux::Up);
        assert_eq!(linux_from_processes(["vmmem.exe"]), Linux::Up, "a Sandbox's machine counts as up: no page rather than a wrong one");
        assert_eq!(linux_from_processes(["VMMEMWSL"]), Linux::Up);
        assert_eq!(linux_from_processes(["wslservice", "wslhost", "wslrelay", "wsl", "System"]), Linux::Down, "WSL's service and tools are no running machine");
    }

    /// Review 4, 1: a list cut short (any error but its end) is no proof.
    #[test]
    fn only_the_lists_end_completes_it() {
        assert_eq!(list_complete(Some(ERROR_NO_MORE_FILES)), Ok(()));
        assert!(list_complete(Some(24)).is_err(), "ERROR_BAD_LENGTH");
        assert!(list_complete(Some(5)).is_err());
        assert!(list_complete(None).is_err());
    }

    /// Review 4, 8: only WSL 2 everywhere lets "no machine process" mean down.
    #[test]
    fn wsl1_or_unknown_never_lets_the_port_be_held() {
        let d = |n: &str, v| (n.to_string(), v);
        assert_eq!(all_wsl2(&[d("Ubuntu", Some(2)), d("Debian", Some(2))]), Ok(()));
        assert!(all_wsl2(&[d("Ubuntu", Some(2)), d("Old", Some(1))]).unwrap_err().contains("Old is WSL 1"));
        assert!(all_wsl2(&[d("Ubuntu", None)]).is_err());
        assert!(all_wsl2(&[]).is_err());
    }
}
