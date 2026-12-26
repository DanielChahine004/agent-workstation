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

/// Whether the dashboard's Linux distribution runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linux {
    Up,
    Down,
}

/// What the helper needs from the system. The Windows one is `win::Windows`; tests use a fake.
pub trait Platform {
    /// Whether the dashboard's distribution runs (`vm_may_run`, then `distro_running`).
    fn linux(&mut self) -> Result<Linux, String>;
    /// Start a hidden `wsl.exe --exec sleep infinity` of the helper's own (which starts Linux and keeps it running).
    fn start_linux(&mut self) -> Result<(), String>;
    /// The programs that started `wsl.exe` in the last few seconds (not the helper's own), for the record when Linux came up
    /// without a request: each as "Parent.exe" or "Grandparent.exe > Parent.exe".
    fn recent_starters(&mut self) -> Vec<String>;
}

/// Whether a WSL virtual machine may run, from the names of the running processes: `vmmemWSL` (WSL 2.x) or `vmmem` (older WSL, and
/// also Windows Sandbox and other Hyper-V machines). With neither, no distribution runs, and `wsl.exe` is not asked: while the machine
/// is stopped the helper never calls `wsl.exe` at all. With one, `distro_running` decides (review 2, R10: the machine can run for
/// another distribution, or be a Sandbox).
pub fn vm_may_run<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    names.into_iter().any(|n| {
        let n = n.trim_end_matches(".exe");
        n.eq_ignore_ascii_case("vmmemWSL") || n.eq_ignore_ascii_case("vmmem")
    })
}

/// Whether `distro` (any distribution when `None`) is in the output of `wsl.exe --list --running --quiet`: UTF-16LE, one name per
/// line (tested on this project's PC, 26 Dec 2026: `Ubuntu\r\n`, exit 0). A line that is no distribution's name, such as a message
/// saying none runs, matches nothing.
pub fn distro_running(out: &[u8], distro: Option<&str>) -> Result<bool, String> {
    if !out.len().is_multiple_of(2) {
        return Err(format!("wsl.exe --list --running gave {} bytes, not UTF-16", out.len()));
    }
    let units: Vec<u16> = out.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    let text = String::from_utf16(&units).map_err(|e| format!("wsl.exe --list --running is not UTF-16: {e}"))?;
    let mut names = text.lines().map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0')).filter(|l| !l.is_empty());
    Ok(match distro {
        Some(d) => names.any(|n| n.eq_ignore_ascii_case(d)),
        None => names.any(|n| !n.contains(' ')), // fallback: with no distribution named, any running one counts; a message has spaces, a name has none
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    #[test]
    fn the_machine_may_run_only_with_its_memory_process() {
        assert!(vm_may_run(["System", "vmmemWSL", "wslservice"]));
        assert!(vm_may_run(["vmmem.exe"]));
        assert!(!vm_may_run(["wslservice", "wslhost", "wslrelay", "wsl"]), "WSL's service and tools are no running machine");
        assert!(!vm_may_run([]));
    }

    /// Review 2, R10: the machine running is not enough; the dashboard's distribution must be in the running list.
    #[test]
    fn the_distribution_must_be_in_the_running_list() {
        assert_eq!(distro_running(&utf16("Ubuntu\r\n"), Some("Ubuntu")), Ok(true));
        assert_eq!(distro_running(&utf16("Debian\r\n"), Some("Ubuntu")), Ok(false), "another distribution keeps the machine up");
        assert_eq!(distro_running(&utf16("Debian\r\nubuntu\r\n"), Some("Ubuntu")), Ok(true));
        assert_eq!(distro_running(&utf16(""), Some("Ubuntu")), Ok(false), "a Sandbox's vmmem, no distribution");
        assert_eq!(distro_running(&utf16("There are no running distributions.\r\n"), None), Ok(false));
        assert_eq!(distro_running(&utf16("Ubuntu\r\n"), None), Ok(true));
        assert!(distro_running(b"abc", Some("Ubuntu")).is_err());
    }
}
