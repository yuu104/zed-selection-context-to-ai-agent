//! The Zed side of the bridge.
//!
//! Zed's extension API can neither read the selection nor register a command.
//! So we act as a language server: Zed sends `textDocument/codeAction` with a
//! range, which is where the selection comes from. "Send to Claude Code" is
//! offered as a code action, and choosing it comes back as
//! `workspace/executeCommand`.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::bridge::Bridge;
use crate::codex;
use crate::editor::{EditorState, Selection};
use crate::text::{line_range, mention_end_line, slice, truncate, uri_to_path};

const SEND_TO_CLAUDE: &str = "zedSelectionBridge.sendToClaude";
const ACTION_TITLE: &str = "Send to Claude Code";

const MESSAGE_WARNING: u8 = 2;
const MESSAGE_INFO: u8 = 3;

/// What to serve and where. Zed tells us on `initialize`; the command line is
/// only a fallback, because Zed drops an extension's arguments as soon as
/// `binary.path` is set in settings.json.
#[derive(Debug, Default, PartialEq)]
pub struct Config {
    pub workspace_folders: Vec<String>,
    pub codex: bool,
}

/// Built once `initialize` has told us what we are working on.
struct Session {
    editor: Arc<EditorState>,
    bridge: Arc<Bridge>,
}

pub struct Lsp {
    fallback: Config,
    session: Option<Session>,
    docs: HashMap<String, String>,
}

impl Lsp {
    pub fn new(fallback: Config) -> Self {
        Self {
            fallback,
            session: None,
            docs: HashMap::new(),
        }
    }

    pub fn run(mut self) -> io::Result<()> {
        let result = self.pump();
        // The accept threads hold an Arc, so Drop cannot be relied on to take
        // the lock file away.
        if let Some(session) = &self.session {
            session.bridge.remove_lock();
        }
        result
    }

    fn pump(&mut self) -> io::Result<()> {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        let stdout = io::stdout();
        let mut writer = stdout.lock();

        while let Some(message) = read_message(&mut reader)? {
            let method = message
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let id = message.get("id").cloned();
            let params = message.get("params").cloned().unwrap_or(Value::Null);

            if method == "exit" {
                return Ok(());
            }

            let result = self.handle(&method, &params, &mut writer)?;
            // A request always gets a reply, even when we have nothing to say.
            if let Some(id) = id {
                write_message(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result.unwrap_or(Value::Null),
                    }),
                )?;
            }
        }

        Ok(())
    }

    fn handle(
        &mut self,
        method: &str,
        params: &Value,
        writer: &mut impl Write,
    ) -> io::Result<Option<Value>> {
        match method {
            "initialize" => {
                self.begin(params);
                Ok(Some(json!({
                "capabilities": {
                    "textDocumentSync": { "openClose": true, "change": 1 },
                    "codeActionProvider": {
                        "codeActionKinds": ["refactor", "quickfix", ""],
                        "resolveProvider": false,
                    },
                    "executeCommandProvider": { "commands": [SEND_TO_CLAUDE] },
                },
                "serverInfo": {
                    "name": "zed-selection-bridge",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                })))
            }

            "textDocument/didOpen" => {
                let doc = &params["textDocument"];
                if let (Some(uri), Some(text)) = (doc["uri"].as_str(), doc["text"].as_str()) {
                    self.docs.insert(uri.to_string(), text.to_string());
                    self.publish_open_files();
                }
                Ok(None)
            }

            "textDocument/didChange" => {
                // textDocumentSync = Full, so the last change is the whole text.
                let uri = params["textDocument"]["uri"].as_str();
                let text = params["contentChanges"]
                    .as_array()
                    .and_then(|changes| changes.last())
                    .and_then(|change| change["text"].as_str());
                if let (Some(uri), Some(text)) = (uri, text) {
                    self.docs.insert(uri.to_string(), text.to_string());
                }
                Ok(None)
            }

            "textDocument/didClose" => {
                if let Some(uri) = params["textDocument"]["uri"].as_str() {
                    self.docs.remove(uri);
                    self.publish_open_files();
                }
                Ok(None)
            }

            "textDocument/codeAction" => Ok(Some(self.code_action(params))),

            "workspace/executeCommand" => {
                self.execute_command(params, writer)?;
                Ok(Some(Value::Null))
            }

            "shutdown" => Ok(Some(Value::Null)),

            _ => Ok(None),
        }
    }

    /// Start the agents now that we know the workspace. Everything here comes
    /// from the `initialize` request, which arrives whatever settings.json does
    /// to our command line.
    fn begin(&mut self, params: &Value) {
        if self.session.is_some() {
            // A second `initialize` must not start a second bridge: we would
            // then hold two lock files and register twice with Codex's router.
            eprintln!("[lsp] already started; ignoring a repeat initialize");
            return;
        }

        let config = resolve_config(params, &self.fallback);
        eprintln!(
            "[lsp] serving {:?} (codex: {})",
            config.workspace_folders, config.codex
        );

        let editor = Arc::new(EditorState::new(config.workspace_folders));
        let bridge = match Bridge::start(Arc::clone(&editor)) {
            Ok(bridge) => bridge,
            Err(e) => {
                eprintln!("[lsp] cannot serve Claude Code: {e}");
                return;
            }
        };

        // Codex runs in the background. It must never take Claude Code down
        // with it, so every failure in there is logged and swallowed.
        if config.codex {
            codex::start(Arc::clone(&editor));
        } else {
            eprintln!("[lsp] Codex support is switched off");
        }

        self.session = Some(Session { editor, bridge });
    }

    fn publish_open_files(&self) {
        let Some(session) = &self.session else {
            return;
        };
        let mut files: Vec<String> = self.docs.keys().cloned().collect();
        // A stable order, so `getOpenEditors` does not shuffle between calls.
        files.sort();
        session.editor.set_open_files(files);
    }

    /// Zed calls this whenever the cursor or selection moves, so this is also
    /// where the live selection gets pushed to the CLI.
    fn code_action(&self, params: &Value) -> Value {
        let Some(uri) = params["textDocument"]["uri"].as_str() else {
            return json!([]);
        };
        let range = &params["range"];

        self.notify_selection(uri, range);

        // No logging here: code actions arrive on every keystroke.
        json!([{
            "title": ACTION_TITLE,
            "kind": "refactor",
            "command": {
                "title": ACTION_TITLE,
                "command": SEND_TO_CLAUDE,
                "arguments": [{ "uri": uri, "range": range }],
            },
        }])
    }

    fn notify_selection(&self, uri: &str, range: &Value) {
        let Some(session) = &self.session else {
            return;
        };
        let text = self
            .docs
            .get(uri)
            .map(|doc| truncate(slice(doc, range)))
            .unwrap_or_default();
        let (start, end) = line_range(range);

        session.bridge.update_selection(&Selection {
            uri: uri.to_string(),
            path: uri_to_path(uri),
            text,
            start,
            end,
        });
    }

    fn execute_command(&self, params: &Value, writer: &mut impl Write) -> io::Result<()> {
        if params["command"].as_str() != Some(SEND_TO_CLAUDE) {
            return Ok(());
        }
        let Some(session) = &self.session else {
            return show_message(writer, MESSAGE_WARNING, "The bridge is still starting up.");
        };
        let Some(argument) = params["arguments"].as_array().and_then(|a| a.first()) else {
            return Ok(());
        };
        let Some(uri) = argument["uri"].as_str() else {
            return Ok(());
        };
        let path = uri_to_path(uri);
        let (start, end) = line_range(&argument["range"]);
        let last_line = mention_end_line(start, end);

        if session.bridge.client_count() == 0 {
            return show_message(
                writer,
                MESSAGE_WARNING,
                "Claude Code is not connected. Run /ide in your terminal.",
            );
        }

        session.bridge.send_mention(&path, start.0, last_line);

        eprintln!("[lsp] sent {path} L{}-{}", start.0 + 1, last_line + 1);
        show_message(
            writer,
            MESSAGE_INFO,
            &format!(
                "Sent to Claude Code — {}:{}-{}",
                crate::text::basename(&path),
                start.0 + 1,
                last_line + 1
            ),
        )
    }
}

/// Prefer what `initialize` says; fall back to the command line.
fn resolve_config(params: &Value, fallback: &Config) -> Config {
    let mut folders: Vec<String> = params["workspaceFolders"]
        .as_array()
        .map(|folders| {
            folders
                .iter()
                .filter_map(|folder| folder["uri"].as_str())
                .map(uri_to_path)
                .collect()
        })
        .unwrap_or_default();

    if folders.is_empty() {
        if let Some(root) = params["rootUri"].as_str() {
            folders.push(uri_to_path(root));
        }
    }
    if folders.is_empty() {
        if let Some(root) = params["rootPath"].as_str() {
            folders.push(root.to_string());
        }
    }
    if folders.is_empty() {
        folders = fallback.workspace_folders.clone();
    }

    let codex = params["initializationOptions"]["codex"]["enabled"]
        .as_bool()
        .unwrap_or(fallback.codex);

    Config {
        workspace_folders: folders,
        codex,
    }
}

fn show_message(writer: &mut impl Write, kind: u8, message: &str) -> io::Result<()> {
    write_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": { "type": kind, "message": message },
        }),
    )
}

// ---- LSP framing ----

fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;

    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok();
            }
        }
    }

    let Some(len) = content_length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length",
        ));
    };

    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let value =
        serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

fn write_message(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    let body = value.to_string();
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body.as_bytes())?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fallback() -> Config {
        Config {
            workspace_folders: vec!["/from/args".to_string()],
            codex: true,
        }
    }

    #[test]
    fn workspace_folders_come_from_initialize() {
        let params = json!({
            "workspaceFolders": [
                { "uri": "file:///work/one", "name": "one" },
                { "uri": "file:///work/two", "name": "two" },
            ],
        });
        assert_eq!(
            resolve_config(&params, &fallback()).workspace_folders,
            vec!["/work/one".to_string(), "/work/two".to_string()]
        );
    }

    #[test]
    fn root_uri_is_used_when_there_are_no_folders() {
        let params = json!({ "rootUri": "file:///work/only" });
        assert_eq!(
            resolve_config(&params, &fallback()).workspace_folders,
            vec!["/work/only".to_string()]
        );
    }

    /// Zed drops an extension's arguments once `binary.path` is set, so the
    /// command line can only ever be a fallback.
    #[test]
    fn the_command_line_is_the_last_resort() {
        let resolved = resolve_config(&json!({}), &fallback());
        assert_eq!(resolved.workspace_folders, vec!["/from/args".to_string()]);
        assert!(resolved.codex);
    }

    #[test]
    fn codex_can_be_switched_off_through_initialization_options() {
        let params = json!({
            "rootUri": "file:///work/only",
            "initializationOptions": { "codex": { "enabled": false } },
        });
        assert!(!resolve_config(&params, &fallback()).codex);
    }

    #[test]
    fn framing_roundtrip() {
        let mut buffer = Vec::new();
        write_message(&mut buffer, &json!({ "method": "ping" })).unwrap();

        let mut cursor = io::Cursor::new(buffer);
        let read = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(read["method"], "ping");
    }

    #[test]
    fn missing_content_length_is_an_error() {
        let mut cursor = io::Cursor::new(b"X-Other: 1\r\n\r\n".to_vec());
        assert!(read_message(&mut cursor).is_err());
    }

    #[test]
    fn eof_ends_the_loop() {
        let mut cursor = io::Cursor::new(Vec::new());
        assert!(read_message(&mut cursor).unwrap().is_none());
    }
}
