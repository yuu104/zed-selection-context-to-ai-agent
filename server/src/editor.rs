//! What we know about the editor, in editor terms.
//!
//! Claude Code and Codex want the same facts in different shapes, so the facts
//! live here and each protocol module does its own formatting.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::text::basename;

/// One selection as Zed reported it. Positions are LSP-style: zero-based line,
/// UTF-16 code units for the character.
#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub uri: String,
    pub path: String,
    pub text: String,
    pub start: (u64, u64),
    pub end: (u64, u64),
}

impl Selection {
    /// A bare cursor, rather than a real selection.
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn label(&self) -> &str {
        basename(&self.path)
    }
}

pub struct EditorState {
    /// As Zed gave them to us — this is what we report to the agents.
    workspace_folders: Vec<String>,
    /// Resolved through symlinks, for deciding whether a request is ours.
    canonical_folders: Vec<PathBuf>,
    /// Where the caret is right now, selection or not.
    current: Mutex<Option<Selection>>,
    /// The most recent *non-empty* selection, which outlives cursor movement.
    latest: Mutex<Option<Selection>>,
    /// URIs of the documents Zed has opened with us.
    open_files: Mutex<Vec<String>>,
}

impl EditorState {
    pub fn new(workspace_folders: Vec<String>) -> Self {
        let canonical_folders = workspace_folders.iter().map(|f| canonical(f)).collect();
        Self {
            workspace_folders,
            canonical_folders,
            current: Mutex::new(None),
            latest: Mutex::new(None),
            open_files: Mutex::new(Vec::new()),
        }
    }

    pub fn workspace_folders(&self) -> Vec<String> {
        self.workspace_folders.clone()
    }

    /// Whether we can speak for the given workspace root. Codex routes its
    /// context request by root, so this decides whether we answer at all.
    ///
    /// Paths are resolved first: on macOS the same directory is reachable as
    /// both `/tmp/x` and `/private/tmp/x`, and a plain string compare would
    /// refuse a workspace that is in fact ours.
    pub fn serves_workspace(&self, root: &str) -> bool {
        let root = canonical(root);
        self.canonical_folders
            .iter()
            .any(|folder| root == *folder || root.starts_with(folder))
    }

    /// Record what Zed reported. Empty ranges update `current` but must not
    /// erase `latest`: Zed asks for code actions on every cursor move, and the
    /// selection the user actually made a moment ago is still the interesting
    /// one when an agent asks later.
    pub fn record_selection(&self, selection: Selection) {
        let is_empty = selection.is_empty();
        if !is_empty {
            if let Ok(mut latest) = self.latest.lock() {
                *latest = Some(selection.clone());
            }
        }
        if let Ok(mut current) = self.current.lock() {
            *current = Some(selection);
        }
    }

    /// Where the caret is now. May be an empty range.
    pub fn current_selection(&self) -> Option<Selection> {
        self.current.lock().ok().and_then(|s| s.clone())
    }

    /// The last real selection, even if the caret has since moved away.
    pub fn latest_selection(&self) -> Option<Selection> {
        self.latest.lock().ok().and_then(|s| s.clone())
    }

    pub fn set_open_files(&self, files: Vec<String>) {
        if let Ok(mut open) = self.open_files.lock() {
            *open = files;
        }
    }

    pub fn open_files(&self) -> Vec<String> {
        self.open_files.lock().map(|f| f.clone()).unwrap_or_default()
    }
}

/// Resolve a path as far as the filesystem allows, falling back to the text.
/// A worktree can name a directory that no longer exists.
fn canonical(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(strip_trailing_slash(path)))
}

fn strip_trailing_slash(path: &str) -> &str {
    if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    }
}

/// Exposed for the protocol modules, which report paths relative to a root.
pub fn is_within(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(start: (u64, u64), end: (u64, u64)) -> Selection {
        Selection {
            uri: "file:///work/project/src/main.rs".to_string(),
            path: "/work/project/src/main.rs".to_string(),
            text: "fn main".to_string(),
            start,
            end,
        }
    }

    #[test]
    fn a_cursor_is_not_a_selection() {
        assert!(selection((3, 1), (3, 1)).is_empty());
        assert!(!selection((3, 1), (3, 8)).is_empty());
    }

    #[test]
    fn cursor_moves_do_not_erase_the_latest_selection() {
        let state = EditorState::new(vec!["/work/project".to_string()]);
        state.record_selection(selection((0, 0), (0, 7)));
        state.record_selection(selection((5, 2), (5, 2)));

        let latest = state.latest_selection().expect("nothing was remembered");
        assert_eq!(latest.end, (0, 7), "the cursor move overwrote it");
    }

    /// Codex attaches context to every message, so "current" has to mean now.
    #[test]
    fn current_follows_the_cursor() {
        let state = EditorState::new(vec!["/work/project".to_string()]);
        state.record_selection(selection((0, 0), (0, 7)));
        state.record_selection(selection((5, 2), (5, 2)));

        let current = state.current_selection().expect("no current position");
        assert_eq!(current.start, (5, 2));
        assert!(current.is_empty(), "current should report the bare cursor");
    }

    #[test]
    fn nothing_is_reported_before_anything_happens() {
        let state = EditorState::new(vec!["/work/project".to_string()]);
        assert!(state.current_selection().is_none());
        assert!(state.latest_selection().is_none());
    }

    #[test]
    fn matches_its_own_workspace_and_nested_paths() {
        let state = EditorState::new(vec!["/work/project".to_string()]);
        assert!(state.serves_workspace("/work/project"));
        assert!(state.serves_workspace("/work/project/"));
        assert!(state.serves_workspace("/work/project/src"));
    }

    #[test]
    fn refuses_other_workspaces() {
        let state = EditorState::new(vec!["/work/project".to_string()]);
        assert!(!state.serves_workspace("/work/other"));
        // A textual prefix that is not a path boundary must not match.
        assert!(!state.serves_workspace("/work/project-two"));
        assert!(!state.serves_workspace("/"));
    }

    /// On macOS `/tmp` is a symlink to `/private/tmp`, so the same directory
    /// arrives spelled two different ways.
    #[test]
    fn resolves_symlinked_paths() {
        let root = std::env::temp_dir();
        let Ok(resolved) = std::fs::canonicalize(&root) else {
            return; // nothing to compare on this platform
        };
        if resolved == root {
            return; // temp_dir is already canonical here
        }

        let state = EditorState::new(vec![root.to_string_lossy().into_owned()]);
        assert!(
            state.serves_workspace(&resolved.to_string_lossy()),
            "the same directory spelled differently was refused"
        );
    }

    #[test]
    fn label_is_the_file_name() {
        assert_eq!(selection((0, 0), (0, 1)).label(), "main.rs");
    }
}
