//! Codex IPC client: registers with the router and serves `ide-context`.
//!
//! This runs in both modes. When we are the router we still connect to our own
//! socket as a client, so the provider logic lives in exactly one place.

use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::codex::frame::{read_frame, write_frame};
use crate::codex::protocol::{self, Incoming};
use crate::editor::EditorState;
use crate::hash::uuid_v4;

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Register, then answer requests until the router goes away.
pub fn serve(stream: UnixStream, editor: Arc<EditorState>) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    // A router that stops reading must not be able to block us forever.
    let _ = writer.set_write_timeout(Some(WRITE_TIMEOUT));
    let mut reader = BufReader::new(stream);

    let register_id = uuid_v4();
    write_frame(&mut writer, &protocol::initialize_request(&register_id))?;
    eprintln!("[codex] registering as {}", protocol::CLIENT_TYPE);

    while let Some(value) = read_frame(&mut reader)? {
        for reply in handle(&editor, value) {
            write_frame(&mut writer, &reply)?;
        }
    }

    eprintln!("[codex] the router closed the connection");
    Ok(())
}

/// What to send back for one incoming message. Pure, so it can be tested
/// without a socket.
pub fn handle(editor: &EditorState, value: Value) -> Vec<Value> {
    match protocol::parse(value) {
        // "Can you serve this?" — only if it is the method we implement and
        // the workspace is one of ours.
        Incoming::DiscoveryRequest {
            request_id,
            request,
        } => {
            let can_handle = can_handle(editor, &request);
            vec![protocol::discovery_response(&request_id, can_handle)]
        }

        Incoming::Request {
            request_id,
            method,
            params,
        } => {
            if method != protocol::IDE_CONTEXT {
                eprintln!("[codex] declining method {method}");
                return vec![protocol::error_response(
                    &request_id,
                    "no-handler-for-request",
                )];
            }
            match protocol::requested_workspace(&params) {
                Some(root) if !editor.serves_workspace(root) => {
                    eprintln!("[codex] declining workspace {root}");
                    vec![protocol::error_response(
                        &request_id,
                        "client-cannot-handle-request",
                    )]
                }
                _ => {
                    let context = protocol::ide_context(editor);
                    eprintln!("[codex] served ide-context");
                    vec![protocol::success_response(
                        &request_id,
                        serde_json::json!({ "ideContext": context }),
                    )]
                }
            }
        }

        // Our own registration being acknowledged.
        Incoming::Response {
            result_type, body, ..
        } => {
            if result_type == "success" {
                eprintln!(
                    "[codex] registered as client {}",
                    body["result"]["clientId"]
                );
            } else {
                eprintln!("[codex] registration failed: {}", body["error"]);
            }
            Vec::new()
        }

        Incoming::Broadcast(_) | Incoming::DiscoveryResponse { .. } => Vec::new(),

        Incoming::Other(value) => {
            eprintln!("[codex] ignoring envelope: {}", value["type"]);
            Vec::new()
        }
    }
}

fn can_handle(editor: &EditorState, request: &Value) -> bool {
    if request.get("method").and_then(Value::as_str) != Some(protocol::IDE_CONTEXT) {
        return false;
    }
    match protocol::requested_workspace(&request["params"]) {
        Some(root) => editor.serves_workspace(root),
        // No root named means "whoever can" — we can.
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Selection;
    use serde_json::json;

    fn editor() -> EditorState {
        let editor = EditorState::new(vec!["/work/project".to_string()]);
        editor.record_selection(Selection {
            uri: "file:///work/project/src/main.rs".to_string(),
            path: "/work/project/src/main.rs".to_string(),
            text: "fn main".to_string(),
            start: (0, 0),
            end: (0, 7),
        });
        editor
    }

    fn discovery(method: &str, root: &str) -> Value {
        json!({
            "type": "client-discovery-request",
            "requestId": "d1",
            "request": {
                "type": "request",
                "requestId": "r1",
                "method": method,
                "params": { "workspaceRoot": root },
            },
        })
    }

    #[test]
    fn accepts_discovery_for_our_workspace() {
        let replies = handle(&editor(), discovery(protocol::IDE_CONTEXT, "/work/project"));
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["response"]["canHandle"], true);
        assert_eq!(replies[0]["requestId"], "d1");
    }

    #[test]
    fn declines_discovery_for_another_workspace() {
        let replies = handle(&editor(), discovery(protocol::IDE_CONTEXT, "/work/other"));
        assert_eq!(replies[0]["response"]["canHandle"], false);
    }

    #[test]
    fn declines_discovery_for_methods_we_do_not_serve() {
        let replies = handle(&editor(), discovery("git-status", "/work/project"));
        assert_eq!(replies[0]["response"]["canHandle"], false);
    }

    #[test]
    fn serves_the_forwarded_request() {
        let request = json!({
            "type": "request",
            "requestId": "r1",
            "method": protocol::IDE_CONTEXT,
            "params": { "workspaceRoot": "/work/project" },
        });
        let replies = handle(&editor(), request);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["requestId"], "r1", "the id must be reused");
        assert_eq!(replies[0]["resultType"], "success");
        assert_eq!(
            replies[0]["result"]["ideContext"]["activeFile"]["activeSelectionContent"],
            "fn main"
        );
    }

    #[test]
    fn refuses_a_request_for_another_workspace() {
        let request = json!({
            "type": "request",
            "requestId": "r2",
            "method": protocol::IDE_CONTEXT,
            "params": { "workspaceRoot": "/somewhere/else" },
        });
        let replies = handle(&editor(), request);
        assert_eq!(replies[0]["resultType"], "error");
        assert_eq!(replies[0]["error"], "client-cannot-handle-request");
    }

    #[test]
    fn refuses_methods_we_do_not_implement() {
        let request = json!({
            "type": "request",
            "requestId": "r3",
            "method": "open-file",
            "params": {},
        });
        let replies = handle(&editor(), request);
        assert_eq!(replies[0]["error"], "no-handler-for-request");
    }

    #[test]
    fn unknown_envelopes_produce_no_reply() {
        assert!(handle(&editor(), json!({ "type": "whatever" })).is_empty());
        assert!(handle(&editor(), json!({ "type": "broadcast" })).is_empty());
    }
}
