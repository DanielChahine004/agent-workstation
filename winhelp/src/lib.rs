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
    /// Start a hidden `wsl.exe --exec sleep infinity` of the helper's own (which starts Linux and keeps it running).
    fn start_linux(&mut self) -> Result<(), String>;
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
}
