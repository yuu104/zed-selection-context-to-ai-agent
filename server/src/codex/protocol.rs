//! Codex's IPC envelopes and the `ide-context` payload.
//!
//! The socket is a router. Clients register with `initialize`; when a request
//! arrives the router asks each client "can you handle this?" and forwards the
//! original envelope to whoever says yes. A response must carry the same
//! `requestId` as the request, because the router relays it verbatim.

use serde_json::{json, Value};

use crate::editor::{EditorState, Selection};
use crate::text::basename;

/// What we call ourselves when registering.
pub const CLIENT_TYPE: &str = "zed";

/// The only method we serve.
pub const IDE_CONTEXT: &str = "ide-context";

/// One message off the wire, in the terms the protocol uses.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    /// The router wants to know whether we can serve `request`.
    DiscoveryRequest { request_id: String, request: Value },
    /// A request forwarded to us, or one sent directly by a peer.
    Request {
        request_id: String,
        method: String,
        params: Value,
    },
    Response {
        request_id: String,
        result_type: String,
        body: Value,
    },
    /// Discovery answer from a client we asked (router side).
    DiscoveryResponse {
        request_id: String,
        can_handle: bool,
    },
    Broadcast(Value),
    /// Something we do not model. Kept so the caller can log and carry on
    /// rather than dropping the connection.
    Other(Value),
}

pub fn parse(value: Value) -> Incoming {
    let request_id = value
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    match value.get("type").and_then(Value::as_str).unwrap_or_default() {
        "client-discovery-request" => Incoming::DiscoveryRequest {
            request_id,
            request: value.get("request").cloned().unwrap_or(Value::Null),
        },
        "client-discovery-response" => Incoming::DiscoveryResponse {
            request_id,
            can_handle: value["response"]["canHandle"].as_bool().unwrap_or(false),
        },
        "request" => Incoming::Request {
            request_id,
            method: value
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            params: value.get("params").cloned().unwrap_or(Value::Null),
        },
        "response" => Incoming::Response {
            request_id,
            result_type: value
                .get("resultType")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            body: value.clone(),
        },
        "broadcast" => Incoming::Broadcast(value),
        _ => Incoming::Other(value),
    }
}

pub fn initialize_request(request_id: &str) -> Value {
    json!({
        "type": "request",
        "requestId": request_id,
        "method": "initialize",
        "params": { "clientType": CLIENT_TYPE },
    })
}

pub fn discovery_response(request_id: &str, can_handle: bool) -> Value {
    json!({
        "type": "client-discovery-response",
        "requestId": request_id,
        "response": { "canHandle": can_handle },
    })
}

pub fn discovery_request(request_id: &str, request: &Value) -> Value {
    json!({
        "type": "client-discovery-request",
        "requestId": request_id,
        "request": request,
    })
}

pub fn success_response(request_id: &str, result: Value) -> Value {
    json!({
        "type": "response",
        "requestId": request_id,
        "resultType": "success",
        "result": result,
    })
}

pub fn error_response(request_id: &str, error: &str) -> Value {
    json!({
        "type": "response",
        "requestId": request_id,
        "resultType": "error",
        "error": error,
    })
}

/// The workspace root a request is asking about, if it named one.
pub fn requested_workspace(params: &Value) -> Option<&str> {
    params.get("workspaceRoot").and_then(Value::as_str)
}

/// The payload Codex splices into the next message it sends.
pub fn ide_context(editor: &EditorState) -> Value {
    let roots = editor.workspace_folders();
    let root = roots.first().map(String::as_str).unwrap_or("");

    let open_tabs: Vec<Value> = editor
        .open_files()
        .iter()
        .map(|uri| {
            let path = crate::text::uri_to_path(uri);
            json!({
                "label": basename(&path),
                "path": relative_path(root, &path),
                "fsPath": path,
            })
        })
        .collect();

    // `current`, not `latest`: Codex attaches this to every message it sends,
    // so a selection the user has already moved away from would ride along
    // silently and steer the agent at the wrong code.
    json!({
        "activeFile": editor.current_selection().map(|s| active_file(root, &s)),
        "openTabs": open_tabs,
    })
}

fn active_file(root: &str, selection: &Selection) -> Value {
    let range = json!({
        "start": { "line": selection.start.0, "character": selection.start.1 },
        "end": { "line": selection.end.0, "character": selection.end.1 },
    });
    json!({
        "label": selection.label(),
        "path": relative_path(root, &selection.path),
        "fsPath": selection.path,
        "selection": range,
        "activeSelectionContent": selection.text,
        "selections": [range],
    })
}

/// Codex reports `path` relative to the workspace and `fsPath` absolute.
pub fn relative_path(root: &str, path: &str) -> String {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return path.to_string();
    }
    path.strip_prefix(root)
        .map(|rest| rest.trim_start_matches('/').to_string())
        .filter(|rest| !rest.is_empty())
        .unwrap_or_else(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor_with_selection() -> EditorState {
        let editor = EditorState::new(vec!["/work/project".to_string()]);
        editor.record_selection(Selection {
            uri: "file:///work/project/src/main.rs".to_string(),
            path: "/work/project/src/main.rs".to_string(),
            text: "fn main".to_string(),
            start: (1, 2),
            end: (3, 4),
        });
        editor.set_open_files(vec![
            "file:///work/project/src/main.rs".to_string(),
            "file:///work/project/README.md".to_string(),
        ]);
        editor
    }

    #[test]
    fn strips_the_workspace_root() {
        assert_eq!(relative_path("/work/project", "/work/project/src/a.rs"), "src/a.rs");
        assert_eq!(relative_path("/work/project/", "/work/project/a.rs"), "a.rs");
        // The root itself has no relative form; keep it absolute.
        assert_eq!(relative_path("/work/project", "/work/project"), "/work/project");
        // Outside the workspace stays absolute.
        assert_eq!(relative_path("/work/project", "/etc/hosts"), "/etc/hosts");
        assert_eq!(relative_path("", "/etc/hosts"), "/etc/hosts");
    }

    #[test]
    fn context_describes_the_active_file() {
        let context = ide_context(&editor_with_selection());
        let active = &context["activeFile"];
        assert_eq!(active["label"], "main.rs");
        assert_eq!(active["path"], "src/main.rs");
        assert_eq!(active["fsPath"], "/work/project/src/main.rs");
        assert_eq!(active["activeSelectionContent"], "fn main");
        assert_eq!(active["selection"]["start"]["line"], 1);
        assert_eq!(active["selection"]["end"]["character"], 4);
        // The range also appears in `selections`, which is what multi-cursor
        // clients populate.
        assert_eq!(active["selections"][0], active["selection"]);
    }

    #[test]
    fn context_lists_open_tabs() {
        let context = ide_context(&editor_with_selection());
        let tabs = context["openTabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0]["label"], "main.rs");
        assert_eq!(tabs[0]["path"], "src/main.rs");
        assert_eq!(tabs[1]["path"], "README.md");
    }

    /// The caret moving off a selection must be reported as it is, not as the
    /// selection the user made earlier.
    #[test]
    fn context_follows_the_cursor_rather_than_the_last_selection() {
        let editor = editor_with_selection();
        editor.record_selection(Selection {
            uri: "file:///work/project/README.md".to_string(),
            path: "/work/project/README.md".to_string(),
            text: String::new(),
            start: (4, 0),
            end: (4, 0),
        });

        let context = ide_context(&editor);
        let active = &context["activeFile"];
        assert_eq!(active["label"], "README.md", "reported a stale file");
        assert_eq!(active["activeSelectionContent"], "");
        assert_eq!(active["selection"]["start"]["line"], 4);
        assert_eq!(active["selection"]["end"]["line"], 4);
    }

    #[test]
    fn no_selection_means_no_active_file() {
        let editor = EditorState::new(vec!["/work/project".to_string()]);
        let context = ide_context(&editor);
        assert!(context["activeFile"].is_null());
        assert_eq!(context["openTabs"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn parses_a_discovery_request() {
        let value = json!({
            "type": "client-discovery-request",
            "requestId": "d1",
            "request": { "type": "request", "requestId": "r1", "method": IDE_CONTEXT },
        });
        match parse(value) {
            Incoming::DiscoveryRequest { request_id, request } => {
                assert_eq!(request_id, "d1");
                assert_eq!(request["method"], IDE_CONTEXT);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parses_a_forwarded_request() {
        let value = json!({
            "type": "request",
            "requestId": "r1",
            "sourceClientId": "codex-tui",
            "method": IDE_CONTEXT,
            "params": { "workspaceRoot": "/work/project" },
        });
        match parse(value) {
            Incoming::Request { request_id, method, params } => {
                assert_eq!(request_id, "r1");
                assert_eq!(method, IDE_CONTEXT);
                assert_eq!(requested_workspace(&params), Some("/work/project"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parses_a_discovery_answer() {
        match parse(discovery_response("d1", true)) {
            Incoming::DiscoveryResponse { request_id, can_handle } => {
                assert_eq!(request_id, "d1");
                assert!(can_handle);
            }
            other => panic!("unexpected: {other:?}"),
        }
        match parse(discovery_response("d2", false)) {
            Incoming::DiscoveryResponse { can_handle, .. } => assert!(!can_handle),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn unknown_envelopes_are_kept_rather_than_fatal() {
        assert!(matches!(
            parse(json!({ "type": "something-new" })),
            Incoming::Other(_)
        ));
    }

    #[test]
    fn a_response_must_reuse_the_request_id() {
        // The router relays responses keyed by requestId, so reusing it is not
        // cosmetic — a fresh id would be dropped as unknown.
        let response = success_response("r1", json!({ "ideContext": {} }));
        assert_eq!(response["requestId"], "r1");
        assert_eq!(response["resultType"], "success");
    }
}
