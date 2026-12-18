//! `job`: the Rust workstation. Modules point down only: `cli` -> `web` -> `run` -> `core`.

pub mod cli;
pub mod agents;
pub mod core;
pub mod gocard;
pub mod push;
pub mod run;
pub mod web;
