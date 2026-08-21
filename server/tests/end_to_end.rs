//! End-to-end: Zed through to the Claude Code CLI.
//!
//! We stand in for Zed by writing LSP messages to stdin, and for the CLI by
//! opening a WebSocket and reading the notifications.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Value};
use zed_selection_bridge::ws;

use common::{full_line, span, Harness, ACTION_TITLE, MAIN_URI, SEND_TO_CLAUDE};

/// Stand in for the Claude Code CLI and open a WebSocket.
fn connect(port: u16, token: &str) -> std::io::Result<TcpStream> {
    connect_via("127.0.0.1", port, token)
}

fn connect_via(host: &str, port: u16, token: &str) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect((host, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let request = format!(
        "GET / HTTP/1.1\r\n\
         Host: {host}:{port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         x-claude-code-ide-authorization: {token}\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut status = String::new();
    reader.read_line(&mut status)?;
    if !status.contains("101") {
        return Err(std::io::Error::other(format!("not upgraded: {status:?}")));
    }
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line.trim_end().is_empty() {
            break;
        }
    }
    Ok(stream)
}

/// Request a subprotocol and read the raw response headers back.
fn handshake_headers(port: u16, token: &str, protocol: Option<&str>) -> Vec<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("cannot connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let mut request = format!(
        "GET / HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         x-claude-code-ide-authorization: {token}\r\n"
    );
    if let Some(protocol) = protocol {
        request.push_str(&format!("Sec-WebSocket-Protocol: {protocol}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end().to_string();
        if line.is_empty() {
            break;
        }
        headers.push(line);
    }
    headers
}

/// Read until the given notification arrives.
fn wait_for(stream: &mut TcpStream, method: &str) -> Value {
    for _ in 0..20 {
        match ws::read_message(stream).expect("WebSocket read failed") {
            Some(ws::Incoming::Text(text)) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["method"] == method {
                    return value;
                }
            }
            Some(_) => continue,
            None => panic!("the connection closed"),
        }
    }
    panic!("{method} never arrived");
}

fn wait_for_id(stream: &mut TcpStream, id: u64) -> Value {
    for _ in 0..20 {
        match ws::read_message(stream).expect("WebSocket read failed") {
            Some(ws::Incoming::Text(text)) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["id"] == id {
                    return value;
                }
            }
            Some(_) => continue,
            None => panic!("the connection closed"),
        }
    }
    panic!("no response for id={id}");
}

fn call_tool(cli: &mut TcpStream, id: u64, name: &str) -> Value {
    ws::write_text(
        cli,
        &json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": {} },
        })
        .to_string(),
    )
    .unwrap();
    let response = wait_for_id(cli, id);
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("no content");
    serde_json::from_str(text).expect("content is not JSON")
}

fn send_command(harness: &mut Harness, id: u64, uri: &str, range: Value) {
    harness.send(json!({
        "jsonrpc": "2.0", "id": id, "method": "workspace/executeCommand",
        "params": {
            "command": SEND_TO_CLAUDE,
            "arguments": [{ "uri": uri, "range": range }],
        },
    }));
}

/// Bring up a harness with a CLI already attached.
fn attached(label: &str) -> (Harness, TcpStream) {
    let mut harness = Harness::start(label);
    harness.initialize();
    let lock = harness.lock_file();
    let port = harness.lock_port();
    let cli = connect(port, lock["authToken"].as_str().unwrap()).expect("cannot connect");
    (harness, cli)
}

#[test]
fn lock_file_matches_claude_expectations() {
    let mut harness = Harness::start("lock");
    harness.initialize();

    let lock = harness.lock_file();
    assert_eq!(lock["ideName"], "Zed");
    assert_eq!(lock["transport"], "ws");
    assert_eq!(lock["workspaceFolders"][0], common::WORKSPACE);
    assert!(lock["pid"].as_u64().unwrap() > 0);
    assert_eq!(
        lock["authToken"].as_str().unwrap().len(),
        32,
        "the token is 16 bytes of hex"
    );
}

#[test]
fn wrong_token_is_rejected() {
    let mut harness = Harness::start("auth");
    harness.initialize();
    let lock = harness.lock_file();
    let port = harness.lock_port();

    assert!(connect(port, "deadbeef").is_err(), "a bad token was accepted");
    assert!(connect(port, lock["authToken"].as_str().unwrap()).is_ok());
}

/// Without echoing the requested subprotocol, Node's ws client closes the
/// connection right away with "Server sent no subprotocol".
#[test]
fn echoes_requested_subprotocol() {
    let mut harness = Harness::start("subprotocol");
    harness.initialize();
    let lock = harness.lock_file();
    let port = harness.lock_port();
    let token = lock["authToken"].as_str().unwrap();

    let headers = handshake_headers(port, token, Some("mcp"));
    assert!(headers[0].contains("101"), "got: {headers:?}");
    assert!(
        headers
            .iter()
            .any(|h| h.eq_ignore_ascii_case("Sec-WebSocket-Protocol: mcp")),
        "the subprotocol was not echoed: {headers:?}"
    );

    let headers = handshake_headers(port, token, None);
    assert!(
        !headers
            .iter()
            .any(|h| h.to_ascii_lowercase().starts_with("sec-websocket-protocol")),
        "echoed a subprotocol that was never requested: {headers:?}"
    );
}

/// The CLI may resolve `localhost` to `::1`, which an IPv4-only listener misses.
#[test]
fn accepts_ipv6_loopback() {
    let mut harness = Harness::start("ipv6");
    harness.initialize();
    let lock = harness.lock_file();
    let port = harness.lock_port();
    let token = lock["authToken"].as_str().unwrap();

    assert!(connect_via("127.0.0.1", port, token).is_ok(), "IPv4 failed");
    assert!(connect_via("::1", port, token).is_ok(), "IPv6 failed");
    assert!(
        connect_via("localhost", port, token).is_ok(),
        "localhost failed"
    );
}

/// The CLI checks the tool list after connecting; an empty list gets us dropped.
#[test]
fn tools_answer_claudes_queries() {
    let (mut harness, mut cli) = attached("tools");

    ws::write_text(
        &mut cli,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
    )
    .unwrap();
    let listed = wait_for_id(&mut cli, 1);
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools is not an array")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or(""))
        .collect();
    assert!(names.contains(&"getCurrentSelection"), "got: {names:?}");
    assert!(names.contains(&"getDiagnostics"), "got: {names:?}");
    assert!(names.contains(&"getWorkspaceFolders"), "got: {names:?}");

    harness.select(2, MAIN_URI, span(0, 0, 7));
    let payload = call_tool(&mut cli, 3, "getCurrentSelection");
    assert_eq!(payload["text"], "fn main");

    let folders = call_tool(&mut cli, 4, "getWorkspaceFolders");
    assert_eq!(folders["rootPath"], common::WORKSPACE);
}

#[test]
fn selection_and_send_reach_the_cli() {
    let (mut harness, mut cli) = attached("send");

    ws::write_text(
        &mut cli,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" },
        })
        .to_string(),
    )
    .unwrap();
    let hello = wait_for_id(&mut cli, 1);
    assert_eq!(hello["result"]["protocolVersion"], "2024-11-05");

    // In `    println!("hi");`, character 4 is `p` and 19 is just past the `;`.
    let range = span(1, 4, 19);
    harness.select(2, MAIN_URI, range.clone());

    let selection = wait_for(&mut cli, "selection_changed");
    assert_eq!(selection["params"]["text"], "println!(\"hi\");");
    assert_eq!(
        selection["params"]["filePath"],
        "/tmp/example-project/src/main.rs"
    );
    assert_eq!(selection["params"]["selection"]["isEmpty"], false);

    send_command(&mut harness, 3, MAIN_URI, range);

    let mention = wait_for(&mut cli, "at_mentioned");
    assert_eq!(
        mention["params"]["filePath"],
        "/tmp/example-project/src/main.rs"
    );
    assert_eq!(mention["params"]["lineStart"], 1);
    assert_eq!(mention["params"]["lineEnd"], 1);

    let feedback = harness.recv();
    assert_eq!(feedback["method"], "window/showMessage");
    assert_eq!(feedback["params"]["type"], 3, "should be Info");
    let text = feedback["params"]["message"].as_str().unwrap();
    assert!(text.contains("Sent to Claude Code"), "got: {text}");
    assert!(text.contains("main.rs:2-2"), "got: {text}");
}

/// Zed reports a whole-line selection as ending at character 0 of the next
/// line. Passing that through verbatim tells the CLI one line too many.
#[test]
fn whole_line_selection_does_not_claim_an_extra_line() {
    let (mut harness, mut cli) = attached("wholeline");

    send_command(&mut harness, 2, MAIN_URI, full_line(1));

    let mention = wait_for(&mut cli, "at_mentioned");
    assert_eq!(mention["params"]["lineStart"], 1);
    assert_eq!(
        mention["params"]["lineEnd"], 1,
        "line 2 alone was selected, so the range must not reach line 3"
    );

    let feedback = harness.recv();
    let text = feedback["params"]["message"].as_str().unwrap();
    assert!(text.contains("main.rs:2-2"), "got: {text}");
}

/// The two tools answer different questions: where the caret is now, and what
/// was last actually selected. Zed asks for code actions on every cursor move,
/// so both have to survive that.
#[test]
fn current_and_latest_selection_are_answered_separately() {
    let (mut harness, mut cli) = attached("cursor");

    harness.select(2, MAIN_URI, span(0, 0, 7));
    harness.select(3, MAIN_URI, span(2, 1, 1));

    // Both changes are reported, in order: the selection, then the bare cursor.
    let selected = wait_for(&mut cli, "selection_changed");
    assert_eq!(selected["params"]["selection"]["isEmpty"], false);
    let cursor = wait_for(&mut cli, "selection_changed");
    assert_eq!(cursor["params"]["selection"]["isEmpty"], true);

    let current = call_tool(&mut cli, 9, "getCurrentSelection");
    assert_eq!(
        current["selection"]["isEmpty"], true,
        "current should follow the caret"
    );
    assert_eq!(current["selection"]["start"]["line"], 2);

    let latest = call_tool(&mut cli, 10, "getLatestSelection");
    assert_eq!(
        latest["text"], "fn main",
        "the cursor move erased the remembered selection"
    );
}

/// A client that stops reading must be dropped, not allowed to block the LSP
/// loop. Without a write timeout this hangs Zed's language server for good.
#[test]
fn a_stalled_client_is_dropped_instead_of_blocking_zed() {
    let (tx, rx) = mpsc::channel();

    std::thread::spawn(move || {
        let (mut harness, stalled) = attached("stalled");
        // Never read from it again.
        let _stalled = stalled;

        let big = "x".repeat(120) + "\n";
        let big = big.repeat(3000);
        harness.send(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": {
                "uri": "file:///tmp/example-project/big.txt",
                "languageId": "plaintext", "version": 1, "text": big,
            }},
        }));

        // Push far more than any socket buffer can hold. If the write blocks
        // forever, `select` never returns and the timeout below fails the test.
        for id in 100..400 {
            harness.select(
                id,
                "file:///tmp/example-project/big.txt",
                json!({
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 2999, "character": 0 },
                }),
            );
        }

        send_command(
            &mut harness,
            999,
            "file:///tmp/example-project/big.txt",
            span(0, 0, 3),
        );
        let feedback = harness.recv();
        let _ = tx.send(
            feedback["params"]["message"]
                .as_str()
                .unwrap_or("")
                .to_string(),
        );
    });

    let message = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the LSP loop stayed blocked on a client that stopped reading");
    assert!(
        message.contains("not connected"),
        "the stalled client was never dropped: {message}"
    );
}

/// Edits reach us as full-text didChange, so the cached document must follow.
#[test]
fn selection_reflects_edits_made_after_open() {
    let (mut harness, mut cli) = attached("didchange");

    harness.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": MAIN_URI, "version": 2 },
            "contentChanges": [{ "text": "fn other() {}\n" }],
        },
    }));
    harness.select(2, MAIN_URI, span(0, 3, 8));

    let selection = wait_for(&mut cli, "selection_changed");
    assert_eq!(
        selection["params"]["text"], "other",
        "the cached document was not updated by didChange"
    );
}

/// `getOpenEditors` must describe reality, not a hardcoded empty list.
#[test]
fn open_editors_track_open_and_close() {
    let (mut harness, mut cli) = attached("openeditors");

    let tabs = call_tool(&mut cli, 10, "getOpenEditors");
    assert_eq!(tabs["tabs"][0]["label"], "main.rs", "got: {tabs}");

    harness.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": MAIN_URI } },
    }));
    // Round-trip a request so the notification is known to be processed.
    harness.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown" }));
    harness.recv();

    let tabs = call_tool(&mut cli, 11, "getOpenEditors");
    assert_eq!(
        tabs["tabs"].as_array().unwrap().len(),
        0,
        "the closed document is still listed: {tabs}"
    );
}

/// Answering "no diagnostics" would be a lie the CLI acts on.
#[test]
fn unanswerable_tools_report_an_error() {
    let (_harness, mut cli) = attached("declines");

    for (id, name) in [(20, "getDiagnostics"), (21, "checkDocumentDirty")] {
        ws::write_text(
            &mut cli,
            &json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": name, "arguments": {} },
            })
            .to_string(),
        )
        .unwrap();
        let response = wait_for_id(&mut cli, id);
        assert_eq!(
            response["result"]["isError"], true,
            "{name} answered instead of declining"
        );
    }
}

/// A huge selection must be capped before it goes on the wire.
#[test]
fn oversized_selection_is_truncated_on_the_wire() {
    let (mut harness, mut cli) = attached("truncate");
    let uri = "file:///tmp/example-project/big.txt";

    let line = "y".repeat(200) + "\n";
    let big = line.repeat(2000); // roughly 400KB
    harness.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": {
            "uri": uri, "languageId": "plaintext", "version": 1, "text": big,
        }},
    }));
    harness.select(
        2,
        uri,
        json!({
            "start": { "line": 0, "character": 0 },
            "end": { "line": 1999, "character": 0 },
        }),
    );

    let selection = wait_for(&mut cli, "selection_changed");
    let text = selection["params"]["text"].as_str().unwrap();
    assert!(!text.is_empty(), "nothing was sent");
    assert!(
        text.len() <= 64 * 1024,
        "sent {} bytes, above the cap",
        text.len()
    );
}

/// Junk from the CLI must not take the connection down with it.
#[test]
fn malformed_json_does_not_kill_the_connection() {
    let (_harness, mut cli) = attached("junk");

    ws::write_text(&mut cli, "{ this is not json").unwrap();
    ws::write_text(
        &mut cli,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" }).to_string(),
    )
    .unwrap();

    let listed = wait_for_id(&mut cli, 5);
    assert!(!listed["result"]["tools"].as_array().unwrap().is_empty());
}

/// Two terminals can be attached at once; both must be told.
#[test]
fn every_connected_client_receives_notifications() {
    let mut harness = Harness::start("multi");
    harness.initialize();
    let lock = harness.lock_file();
    let port = harness.lock_port();
    let token = lock["authToken"].as_str().unwrap();
    let mut first = connect(port, token).expect("cannot connect");
    let mut second = connect(port, token).expect("cannot connect");

    harness.select(2, MAIN_URI, span(0, 0, 7));

    for cli in [&mut first, &mut second] {
        let selection = wait_for(cli, "selection_changed");
        assert_eq!(selection["params"]["text"], "fn main");
    }
}

/// Zed SIGKILLs language servers, so lock files from dead sessions pile up.
#[test]
fn stale_lock_files_are_cleaned_up_on_start() {
    // Port 1 is privileged and nothing will be listening on it.
    let stale = |config_dir: &PathBuf| {
        let ide = config_dir.join("ide");
        std::fs::create_dir_all(&ide).unwrap();
        std::fs::write(
            ide.join("1.lock"),
            json!({
                "pid": 1, "workspaceFolders": ["/gone"], "ideName": "Zed",
                "transport": "ws", "authToken": "0".repeat(32),
            })
            .to_string(),
        )
        .unwrap();
        // Another editor's lock must be left alone.
        std::fs::write(
            ide.join("2.lock"),
            json!({
                "pid": 2, "workspaceFolders": ["/other"],
                "ideName": "Visual Studio Code", "transport": "ws",
                "authToken": "abc",
            })
            .to_string(),
        )
        .unwrap();
    };

    let mut harness = Harness::start_with("stale", stale);
    harness.initialize();
    harness.lock_file();

    let ide = harness.config_dir.join("ide");
    assert!(!ide.join("1.lock").exists(), "our dead lock was kept");
    assert!(
        ide.join("2.lock").exists(),
        "another editor's lock was deleted"
    );
}

/// A peer that never sends a newline must be cut off, not allowed to grow our
/// buffers without limit.
#[test]
fn an_endless_header_line_is_refused() {
    let mut harness = Harness::start("headerflood");
    harness.initialize();
    harness.lock_file();
    let port = harness.lock_port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("cannot connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\n").unwrap();

    let junk = vec![b'a'; 64 * 1024];
    let mut written = 0usize;
    while written < 1024 * 1024 {
        if stream.write_all(&junk).is_err() {
            break; // the server hung up, which is the point
        }
        written += junk.len();
    }

    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let response = String::from_utf8_lossy(&response);
    assert!(
        !response.contains("101"),
        "the flood was upgraded anyway: {response}"
    );
}

#[test]
fn warns_when_no_cli_is_connected() {
    let mut harness = Harness::start("nocli");
    harness.initialize();
    harness.lock_file();

    send_command(&mut harness, 2, MAIN_URI, span(0, 0, 3));

    let feedback = harness.recv();
    assert_eq!(feedback["method"], "window/showMessage");
    assert_eq!(feedback["params"]["type"], 2, "should be Warning");
    let text = feedback["params"]["message"].as_str().unwrap();
    assert!(text.contains("not connected"), "got: {text}");
}

/// Keeps `ACTION_TITLE` honest: the menu entry Zed shows is part of the
/// contract with the user, not an internal detail.
#[test]
fn the_code_action_is_offered_by_name() {
    let mut harness = Harness::start("title");
    harness.initialize();

    harness.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": MAIN_URI },
            "range": span(0, 0, 7),
            "context": { "diagnostics": [] },
        },
    }));
    let actions = harness.recv();
    assert_eq!(actions["result"][0]["title"], ACTION_TITLE);
    assert_eq!(actions["result"][0]["command"]["command"], SEND_TO_CLAUDE);
}
