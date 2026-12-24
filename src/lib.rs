//! `job`: the Rust workstation. Modules point down only: `cli` -> `loops` -> `web` -> `run` -> `core`.

pub mod cli;
pub mod agents;
pub mod core;
pub mod cmdcard;
pub mod gocard;
pub mod loops;
pub mod push;
pub mod run;
pub mod web;
