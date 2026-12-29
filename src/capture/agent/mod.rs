//! What a coding agent reads a capture through: CLI readers, MCP and the skill.

pub mod cli;
mod mcp;

pub use mcp::serve;

/// The guide `dictator-capture skill` prints.
pub const SKILL: &str = include_str!("../../../skills/dictator-capture/SKILL.md");
