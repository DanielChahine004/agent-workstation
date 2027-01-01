//! `job`: the Rust workstation. Modules point down only: `cli` -> `loops` -> `web` -> `run` -> `core`.

pub mod cli;
pub mod agents;
pub mod core;
pub mod cmdcard;
pub mod gocard;
pub mod loops;
pub mod push;
pub mod review;
pub mod run;
pub mod web;

/// Wipes what it frees once the VPN sign-in view is used ([`crate::core::wipe`]).
#[global_allocator]
static ALLOCATOR: crate::core::wipe::Wiping = crate::core::wipe::Wiping;
