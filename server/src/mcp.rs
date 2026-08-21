//! The MCP / JSON-RPC conversation with the Claude Code CLI.
//!
//! Split out from the transport so it can be tested without sockets.
//!
//! Two rules learned the hard way, both of which cost a connection:
//! an empty `tools/list` gets us dropped, and a tool we cannot answer honestly
//! must return an error rather than a plausible-looking lie.

use serde_json::{json, Value};

use crate::editor::{EditorState, Selection};
use crate::text::basename;

pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// What the MCP layer is allowed to know about the editor.
pub trait IdeState {
    /// Where the caret is now, selection or not.
    fn current_selection(&self) -> Option<Selection>;
    /// The last non-empty selection, even if the caret has moved away.
    fn latest_selection(&self) -> Option<Selection>;
    fn workspace_folders(&self) -> Vec<String>;
    /// URIs of the documents Zed has opened with us.
    fn open_files(&self) -> Vec<String>;
}

impl IdeState for EditorState {
    fn current_selection(&self) -> Option<Selection> {
        EditorState::current_selection(self)
    }

    fn latest_selection(&self) -> Option<Selection> {
        EditorState::latest_selection(self)
    }

    fn workspace_folders(&self) -> Vec<String> {
        EditorState::workspace_folders(self)
    }

    fn open_files(&self) -> Vec<String> {
        EditorState::open_files(self)
    }
}

/// The `selection_changed` payload. Sent on every selection change, and the
/// same shape `getCurrentSelection` hands back.
pub fn selection_changed_params(selection: &Selection) -> Value {
    json!({
        "text": selection.text,
        "filePath": selection.path,
        "fileUrl": selection.uri,
        "selection": {
            "start": { "line": selection.start.0, "character": selection.start.1 },
            "end": { "line": selection.end.0, "character": selection.end.1 },
            "isEmpty": selection.is_empty(),
        },
    })
}

/// The `at_mentioned` payload — what puts `@file#L15-16` in the CLI's prompt.
/// Line numbers stay zero-based, the same as claudecode.nvim sends.
pub fn at_mentioned_params(path: &str, line_start: u64, line_end: u64) -> Value {
    json!({
        "filePath": path,
        "lineStart": line_start,
        "lineEnd": line_end,
    })
}

/// Answer one message from the CLI. `None` means it was a notification.
pub fn handle_request(state: &dyn IdeState, text: &str) -> Option<Value> {
    let request: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[mcp] not valid JSON: {e}");
            return None;
        }
    };

    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    eprintln!(
        "[mcp] received method={method} id={}",
        request.get("id").unwrap_or(&Value::Null)
    );

    // No id means it is a notification; no reply expected.
    let id = request.get("id")?.clone();

    let result = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {
                "tools": { "listChanged": false },
                "prompts": { "listChanged": false },
                "logging": {},
            },
            "serverInfo": {
                "name": "zed-selection-bridge",
                "version": env!("CARGO_PKG_VERSION"),
            },
        }),
        "tools/list" => json!({ "tools": tool_list() }),
        "tools/call" => call_tool(state, &request),
        "prompts/list" => json!({ "prompts": [] }),
        "shutdown" => Value::Null,
        other => {
            eprintln!("[mcp] unsupported method: {other}");
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("unsupported method: {other}") },
            }));
        }
    };

    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Tools we can answer truthfully from what Zed tells us.
const SUPPORTED: &[(&str, &str)] = &[
    ("getCurrentSelection", "Return the current editor selection"),
    ("getLatestSelection", "Return the most recent selection"),
    ("getWorkspaceFolders", "Return the workspace paths"),
    ("getOpenEditors", "Return the documents Zed has open"),
];

/// Tools the CLI expects to exist but Zed gives us no way to serve. They are
/// still advertised — an empty list makes the CLI drop the connection — and
/// every call returns an error so the CLI is never misled.
const UNSUPPORTED: &[(&str, &str)] = &[
    ("getDiagnostics", "Not available from a Zed language server"),
    ("checkDocumentDirty", "Not available from a Zed language server"),
    ("openFile", "Not supported"),
    ("openDiff", "Not supported"),
    ("closeAllDiffTabs", "Not supported"),
    ("saveDocument", "Not supported"),
];

fn tool_list() -> Vec<Value> {
    let empty_input = json!({ "type": "object", "additionalProperties": false });
    SUPPORTED
        .iter()
        .chain(UNSUPPORTED.iter())
        .map(|(name, description)| {
            json!({
                "name": name,
                "description": description,
                "inputSchema": empty_input,
            })
        })
        .collect()
}

fn describe(selection: Option<Selection>) -> Value {
    selection
        .as_ref()
        .map(selection_changed_params)
        .unwrap_or_else(|| json!({ "text": "", "selection": { "isEmpty": true } }))
}

fn call_tool(state: &dyn IdeState, request: &Value) -> Value {
    let name = request["params"]["name"].as_str().unwrap_or("");

    let payload = match name {
        // The two names mean different things, so answer them differently.
        "getCurrentSelection" => describe(state.current_selection()),
        "getLatestSelection" => describe(state.latest_selection()),
        "getWorkspaceFolders" => json!({
            "folders": state.workspace_folders(),
            "rootPath": state.workspace_folders().first(),
        }),
        "getOpenEditors" => json!({
            "tabs": state
                .open_files()
                .iter()
                .map(|uri| json!({ "uri": uri, "label": basename(uri) }))
                .collect::<Vec<_>>(),
        }),
        other => {
            let reason = UNSUPPORTED
                .iter()
                .find(|(name, _)| *name == other)
                .map(|(_, reason)| (*reason).to_string())
                .unwrap_or_else(|| format!("unknown tool: {other}"));
            eprintln!("[mcp] declining {other}: {reason}");
            // MCP's way of failing a call. Better than inventing an answer the
            // CLI would then act on.
            return json!({
                "content": [{ "type": "text", "text": reason }],
                "isError": true,
            });
        }
    };

    json!({
        "content": [{ "type": "text", "text": payload.to_string() }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        current: Option<Selection>,
        latest: Option<Selection>,
        folders: Vec<String>,
        open: Vec<String>,
    }

    impl Fake {
        fn empty() -> Self {
            Self {
                current: None,
                latest: None,
                folders: vec!["/work/project".to_string()],
                open: Vec::new(),
            }
        }
    }

    impl IdeState for Fake {
        fn current_selection(&self) -> Option<Selection> {
            self.current.clone()
        }

        fn latest_selection(&self) -> Option<Selection> {
            self.latest.clone()
        }
        fn workspace_folders(&self) -> Vec<String> {
            self.folders.clone()
        }
        fn open_files(&self) -> Vec<String> {
            self.open.clone()
        }
    }

    fn call(state: &dyn IdeState, name: &str) -> Value {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": {} },
        });
        handle_request(state, &request.to_string()).expect("expected a reply")
    }

    /// The payload is JSON encoded inside the content text.
    fn payload(response: &Value) -> Value {
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("no content");
        serde_json::from_str(text).expect("content is not JSON")
    }

    #[test]
    fn introduces_itself_with_the_expected_protocol() {
        let response = handle_request(
            &Fake::empty(),
            &json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize" }).to_string(),
        )
        .unwrap();
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    /// An empty list makes the CLI hang up, so this must never be empty.
    #[test]
    fn advertises_every_tool_the_cli_looks_for() {
        let response = handle_request(
            &Fake::empty(),
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        )
        .unwrap();
        let names: Vec<String> = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();

        assert!(!names.is_empty());
        for (expected, _) in SUPPORTED.iter().chain(UNSUPPORTED.iter()) {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }
    }

    #[test]
    fn notifications_get_no_reply() {
        assert!(handle_request(
            &Fake::empty(),
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        )
        .is_none());
    }

    #[test]
    fn malformed_json_is_ignored_rather_than_fatal() {
        assert!(handle_request(&Fake::empty(), "{not json").is_none());
    }

    #[test]
    fn unknown_method_returns_an_error_not_a_result() {
        let response = handle_request(
            &Fake::empty(),
            &json!({ "jsonrpc": "2.0", "id": 7, "method": "nope" }).to_string(),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32601);
        assert!(response.get("result").is_none());
    }

    fn a_selection() -> Selection {
        Selection {
            uri: "file:///work/project/src/main.rs".to_string(),
            path: "/work/project/src/main.rs".to_string(),
            text: "fn main".to_string(),
            start: (0, 0),
            end: (0, 7),
        }
    }

    /// `getCurrentSelection` and `getLatestSelection` are different questions:
    /// where the caret is now, and what was last actually selected.
    #[test]
    fn current_and_latest_are_answered_separately() {
        let cursor = Selection {
            text: String::new(),
            start: (9, 1),
            end: (9, 1),
            ..a_selection()
        };
        let state = Fake {
            current: Some(cursor),
            latest: Some(a_selection()),
            ..Fake::empty()
        };

        let current = payload(&call(&state, "getCurrentSelection"));
        assert_eq!(current["selection"]["isEmpty"], true);
        assert_eq!(current["selection"]["start"]["line"], 9);

        let latest = payload(&call(&state, "getLatestSelection"));
        assert_eq!(latest["text"], "fn main");
        assert_eq!(latest["selection"]["isEmpty"], false);
    }

    #[test]
    fn reports_no_selection_as_empty_rather_than_failing() {
        let response = call(&Fake::empty(), "getCurrentSelection");
        assert!(response["result"]["isError"].is_null());
        assert_eq!(payload(&response)["selection"]["isEmpty"], true);
    }

    #[test]
    fn reports_workspace_and_open_files() {
        let state = Fake {
            open: vec!["file:///work/project/src/main.rs".to_string()],
            ..Fake::empty()
        };
        assert_eq!(
            payload(&call(&state, "getWorkspaceFolders"))["rootPath"],
            "/work/project"
        );
        let tabs = payload(&call(&state, "getOpenEditors"));
        assert_eq!(tabs["tabs"][0]["label"], "main.rs");
    }

    /// Answering "no diagnostics" or "not dirty" would be a lie the CLI acts on.
    #[test]
    fn declines_tools_it_cannot_answer_honestly() {
        for (name, _) in UNSUPPORTED {
            let response = call(&Fake::empty(), name);
            assert_eq!(
                response["result"]["isError"], true,
                "{name} answered instead of declining"
            );
        }
    }

    #[test]
    fn selection_payload_flags_a_real_selection() {
        let params = selection_changed_params(&a_selection());
        assert_eq!(params["text"], "fn main");
        assert_eq!(params["filePath"], "/work/project/src/main.rs");
        assert_eq!(params["selection"]["isEmpty"], false);
        assert_eq!(params["selection"]["end"]["character"], 7);
    }

    #[test]
    fn unknown_tool_is_declined_too() {
        let response = call(&Fake::empty(), "somethingElse");
        assert_eq!(response["result"]["isError"], true);
    }
}
