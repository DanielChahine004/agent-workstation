//! Agents: the Claude Code sessions on this machine (the Map), the roster of standing sessions (`job who`), the read-only MCP server
//! (`job mcp`) and the hook endpoint. Read-only on Claude's own files.

pub mod b64;
pub mod docs;
pub mod local_agent;
pub mod mcp;
pub mod owners;
pub mod project;
pub mod provider;
pub mod review;
pub mod scan;
pub mod status;
pub mod text;
pub mod title;
pub mod transcript;
pub mod waits;
pub mod who;
