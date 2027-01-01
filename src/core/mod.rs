//! Shared base: config, state files, job records, time.

pub mod aside;
pub mod away;
pub mod batch;
pub mod config;
pub mod error;
pub mod exe;
pub mod exit_cause;
pub mod fallback;
pub mod loginenv;
pub mod people;
pub mod pyjson;
pub mod random;
pub mod record;
pub mod slots;
pub mod session;
pub mod state;
pub mod tap_only;
pub mod testrun;
pub mod tree;
pub mod units;
pub mod userbus;
pub mod versions;
pub mod waititem;
pub mod when;
pub mod wipe;

#[cfg(test)]
pub(crate) mod testutil;

pub use error::{Error, Result};
