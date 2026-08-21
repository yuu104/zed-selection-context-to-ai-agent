//! Bridges the selection in Zed to the Claude Code CLI.
//!
//! Zed launches this as a language server (LSP over stdio). At the same time it
//! writes `~/.claude/ide/<port>.lock` and listens on a WebSocket, so a `claude`
//! running in any terminal can attach with `/ide`.

use std::process::ExitCode;

use zed_selection_bridge::lsp::{self, Config};

fn main() -> ExitCode {
    let args = parse_args(std::env::args().skip(1));

    // Zed tells us the workspace on `initialize`. These are only used if it
    // does not, which is why the LSP loop owns startup from here on.
    let fallback = Config {
        workspace_folders: if args.worktrees.is_empty() {
            std::env::current_dir()
                .map(|p| vec![p.to_string_lossy().into_owned()])
                .unwrap_or_default()
        } else {
            args.worktrees
        },
        codex: args.codex,
    };

    match lsp::Lsp::new(fallback).run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[main] the LSP loop failed: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Command-line fallbacks. Zed drops an extension's arguments as soon as
/// `binary.path` is set in settings.json, so nothing important may live here.
struct Args {
    worktrees: Vec<String>,
    codex: bool,
}

fn parse_args(args: impl Iterator<Item = String>) -> Args {
    let mut parsed = Args {
        worktrees: Vec::new(),
        codex: true,
    };
    let mut expecting_path = false;
    for arg in args {
        if expecting_path {
            parsed.worktrees.push(arg);
            expecting_path = false;
        } else if arg == "--worktree" {
            expecting_path = true;
        } else if let Some(path) = arg.strip_prefix("--worktree=") {
            parsed.worktrees.push(path.to_string());
        } else if arg == "--no-codex" {
            parsed.codex = false;
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::parse_args;

    fn parse(args: &[&str]) -> super::Args {
        parse_args(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn parses_both_worktree_forms() {
        let parsed = parse(&["--worktree", "/a", "--worktree=/b", "--debug"]);
        assert_eq!(parsed.worktrees, vec!["/a".to_string(), "/b".to_string()]);
    }

    #[test]
    fn ignores_unknown_args() {
        assert!(parse(&["--debug", "hybrid"]).worktrees.is_empty());
    }

    #[test]
    fn codex_is_on_unless_switched_off() {
        assert!(parse(&["--worktree", "/a"]).codex);
        assert!(!parse(&["--worktree", "/a", "--no-codex"]).codex);
    }
}
