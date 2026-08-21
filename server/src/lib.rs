//! Bridges the selection in Zed to the Claude Code CLI and to Codex.
//! Exposed as a library so both the binary and the integration tests can use it.

pub mod bridge;
pub mod codex;
pub mod editor;
pub mod guard;
pub mod hash;
pub mod lsp;
pub mod mcp;
pub mod text;
pub mod ws;
