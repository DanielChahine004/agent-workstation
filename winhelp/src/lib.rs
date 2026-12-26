//! Windows helper (plan/specs/winhelp_design_out.md, first version). While Linux (WSL) is stopped it listens on the dashboard's own
//! port, on this PC's loopback address only, and answers with one page: "Linux is stopped", since when, the record of what happened, and a
//! Start Linux button. It closes the port as soon as Linux runs, so the dashboard (through WSL's port forwarding) takes it back.
//!
//! What it does by itself: at start (sign-in) it starts the hidden `wsl.exe` that keeps Linux running, as the old Startup entry did. After
//! that it never starts Linux without a tap on its page, and it never stops Linux.
//!
//! Flow: `serve::run` owns one `Helper` and the listener. Every 500 ms it asks the `Platform` whether Linux runs (`Helper::tick`); the
//! answer says whether to hold the port. Each connection is read on its own thread and handed to the loop, which answers it from
//! `Helper::answer`. A Start tap drops the listener first, then starts Linux.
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

/// Whether the Linux virtual machine runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linux {
    Up,
    Down,
}

/// What the helper needs from the system. The Windows one is `win::Windows`; tests use a fake.
pub trait Platform {
    /// Whether the Linux virtual machine runs, read without calling `wsl.exe` (which would start it).
    fn linux(&mut self) -> Result<Linux, String>;
    /// Start the hidden `wsl.exe` that keeps Linux running (and so starts it), unless the one started before still runs.
    fn start_linux(&mut self) -> Result<(), String>;
    /// The programs that started `wsl.exe` in the last few seconds (not the helper's own), for the record when Linux came up
    /// without a tap: each as "Parent.exe" or "Grandparent.exe > Parent.exe".
    fn recent_starters(&mut self) -> Vec<String>;
}
