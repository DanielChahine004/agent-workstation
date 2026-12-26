//! Named slots (`job run --slot NAME`): the types and the config's `[slots.NAME]` tables. The wait itself is `run::slots`.

use super::{Error, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// A slot's name: lower-case letters, digits, `-` and `_`, starting with a letter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SlotName(String);

impl SlotName {
    pub fn parse(s: &str) -> Result<SlotName> {
        let ok = s.starts_with(|c: char| c.is_ascii_lowercase()) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !ok {
            return Err(Error::Parse(format!("bad slot name {s:?}: lower-case letters, digits, - and _, starting with a letter")));
        }
        Ok(SlotName(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The variable that gives a job its slot's index; its folder is this plus `_PATH`.
    pub fn env_var(&self) -> String {
        format!("JOB_SLOT_{}", self.0.to_ascii_uppercase().replace('-', "_"))
    }
}

impl std::fmt::Display for SlotName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which of a name's slots, from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SlotIndex(pub u32);

/// One `[slots.NAME]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotDef {
    /// How many jobs hold one at once (at least 1).
    pub count: u32,
    /// The folder of each slot, `count` of them, or none.
    pub paths: Vec<PathBuf>,
}

pub type Slots = BTreeMap<SlotName, SlotDef>;
