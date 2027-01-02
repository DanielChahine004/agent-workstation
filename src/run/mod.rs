//! Job running: the `Backend` trait and its `Systemd` back-end, the `_exec` runner, memory start check, GPU queue,
//! stop/pause/resume. Depends on `core` only.

pub mod backend;
pub mod backfill;
pub mod choose;
pub mod cgroup;
pub mod commit;
pub mod control;
pub mod diskfloor;
pub mod diskio;
pub mod diskwarn;
pub mod env;
#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod memadmit_tests;
pub mod exec;
pub mod gpu;
pub mod gpuauto;
pub mod gpuidle;
pub mod jobscan;
pub mod launch;
pub mod linklost;
pub mod longwait;
pub mod lockout;
pub mod memcap;
pub mod memcheck;
pub mod memguard;
pub mod memlog;
pub mod notmoved;
pub mod on;
pub mod owncpu;
#[cfg(test)]
mod owncpu_tests;
pub mod oom;
pub mod platform;
pub mod posix;
pub mod preflight;
pub mod proc;
pub mod progcheck;
pub mod ptable;
pub mod queuewatch;
pub mod quiet;
pub mod reason;
pub mod review;
pub mod sealstat;
pub mod slots;
pub mod survivors;
pub mod systemd;
