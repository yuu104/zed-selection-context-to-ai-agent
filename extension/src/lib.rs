//! The Zed extension itself. It has exactly one job: start the native
//! `zed-selection-bridge` binary as a language server.

use zed_extension_api::{
    self as zed, serde_json, settings::LspSettings, Command, LanguageServerId, Result, Worktree,
};

const BINARY: &str = "zed-selection-bridge";
const SERVER_ID: &str = "selection-bridge";

struct SelectionContextExtension;

impl zed::Extension for SelectionContextExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Command> {
        // Zed throws these away as soon as `binary.path` is set in
        // settings.json, so they are a fallback only. What matters travels in
        // the initialization options below.
        let mut args = vec!["--worktree".to_string(), worktree.root_path()];
        if !codex_enabled(worktree) {
            args.push("--no-codex".to_string());
        }

        Ok(Command {
            command: locate_binary(worktree)?,
            args,
            env: Default::default(),
        })
    }

    fn language_server_initialization_options(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Option<serde_json::Value>> {
        Ok(Some(serde_json::json!({
            "codex": { "enabled": codex_enabled(worktree) },
        })))
    }
}

/// Serving Codex means taking its socket, and whoever holds that socket routes
/// for every other editor that joins. Let people switch it off:
///
/// ```json
/// { "lsp": { "selection-bridge": { "settings": { "codex": { "enabled": false } } } } }
/// ```
fn codex_enabled(worktree: &Worktree) -> bool {
    let Ok(settings) = LspSettings::for_worktree(SERVER_ID, worktree) else {
        return true;
    };
    settings
        .settings
        .and_then(|settings| settings["codex"]["enabled"].as_bool())
        .unwrap_or(true)
}

/// Look in settings.json, then `$PATH`, then cargo's default bin directory.
///
/// A Zed launched from the GUI does not inherit the full login-shell `$PATH`,
/// so `cargo install` alone often leaves the binary undiscoverable.
fn locate_binary(worktree: &Worktree) -> Result<String> {
    let mut tried: Vec<String> = Vec::new();

    if let Ok(settings) = LspSettings::for_worktree(SERVER_ID, worktree) {
        if let Some(path) = settings.binary.and_then(|binary| binary.path) {
            return Ok(path);
        }
    }
    tried.push(format!("lsp.{SERVER_ID}.binary.path in settings.json"));

    if let Some(path) = worktree.which(BINARY) {
        return Ok(path);
    }
    tried.push("$PATH".to_string());

    // cargo's default install location, via the shell environment.
    let home = worktree
        .shell_env()
        .into_iter()
        .find(|(name, _)| name == "HOME")
        .map(|(_, value)| value);
    if let Some(home) = home {
        // We cannot stat it from inside the WASM sandbox; if the path is wrong
        // Zed surfaces the spawn failure, which is a clear enough error.
        return Ok(format!("{home}/.cargo/bin/{BINARY}"));
    }
    tried.push("$HOME/.cargo/bin".to_string());

    Err(format!(
        "{BINARY} not found. Looked in: {}. \
         Run `cargo install --path .` in server/, \
         or set lsp.{SERVER_ID}.binary.path in settings.json.",
        tried.join(" / ")
    ))
}

zed::register_extension!(SelectionContextExtension);
