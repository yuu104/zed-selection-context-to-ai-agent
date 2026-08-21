//! End-to-end: Zed through to the Codex CLI.
//!
//! Codex's transport is a Unix socket at a fixed path, and its CLI can only be
//! a client. So there are two shapes to prove out: we own the socket and route,
//! or somebody else owns it and we join as a client.

mod common;

use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use zed_selection_bridge::codex::frame::{read_frame, write_frame};

use common::{span, Harness, MAIN_URI, WORKSPACE};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Stand in for `codex-tui`: connect, register, then ask for context.
struct Cli {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Cli {
    fn connect(path: &PathBuf) -> Self {
        let stream = UnixStream::connect(path).expect("cannot connect to the router");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        }
    }

    fn send(&mut self, value: Value) {
        write_frame(&mut self.writer, &value).expect("cannot write a frame");
    }

    fn recv(&mut self) -> Value {
        read_frame(&mut self.reader)
            .expect("read failed")
            .expect("the router closed the connection")
    }

    fn register(&mut self) -> String {
        self.send(json!({
            "type": "request",
            "requestId": "init-1",
            "method": "initialize",
            "params": { "clientType": "codex-tui" },
        }));
        let response = self.recv();
        assert_eq!(response["resultType"], "success", "got: {response}");
        response["result"]["clientId"]
            .as_str()
            .expect("no clientId")
            .to_string()
    }

    /// Ask until somebody can serve it. A client that has only just joined the
    /// router may not have registered yet, and the answer would be a spurious
    /// `no-client-found`.
    fn ide_context_eventually(&mut self, workspace: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let response = self.ide_context(&format!("retry-{attempt}"), workspace);
            if response["resultType"] == "success" || Instant::now() >= deadline {
                return response;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Ask for context and read past anything the router says in the meantime.
    fn ide_context(&mut self, request_id: &str, workspace: &str) -> Value {
        self.send(json!({
            "type": "request",
            "requestId": request_id,
            "sourceClientId": "codex-tui",
            "version": 0,
            "method": "ide-context",
            "params": { "workspaceRoot": workspace },
        }));
        for _ in 0..10 {
            let value = self.recv();
            if value["type"] == "response" && value["requestId"] == request_id {
                return value;
            }
        }
        panic!("no response for {request_id}");
    }
}

/// With nobody else on the socket we must take it, because the Codex CLI cannot
/// route on its own — otherwise `/ide` has no one to talk to at all.
#[test]
fn serves_context_when_it_owns_the_socket() {
    let mut harness = Harness::start("codex-router");
    harness.initialize();
    harness.select(2, MAIN_URI, span(1, 4, 19));

    let socket = harness.wait_for_codex_socket();
    let mut cli = Cli::connect(&socket);
    cli.register();

    let response = cli.ide_context("r1", WORKSPACE);
    assert_eq!(response["resultType"], "success", "got: {response}");

    let context = &response["result"]["ideContext"];
    let active = &context["activeFile"];
    assert_eq!(active["label"], "main.rs");
    assert_eq!(active["path"], "src/main.rs");
    assert_eq!(active["fsPath"], "/tmp/example-project/src/main.rs");
    assert_eq!(active["activeSelectionContent"], "println!(\"hi\");");
    assert_eq!(active["selection"]["start"]["line"], 1);
    assert_eq!(active["selection"]["end"]["character"], 19);
    assert_eq!(context["openTabs"][0]["label"], "main.rs");
}

/// A request for someone else's workspace must be declined, not answered with
/// our selection.
#[test]
fn declines_another_workspace() {
    let mut harness = Harness::start("codex-otherws");
    harness.initialize();
    harness.select(2, MAIN_URI, span(1, 4, 19));

    let socket = harness.wait_for_codex_socket();
    let mut cli = Cli::connect(&socket);
    cli.register();

    let response = cli.ide_context("r2", "/somewhere/else");
    assert_eq!(response["resultType"], "error", "got: {response}");
    assert_eq!(response["error"], "no-client-found");
}

/// Codex attaches this to every message it sends. A selection the user has
/// already moved away from would ride along silently and steer the agent at
/// the wrong code.
#[test]
fn context_follows_the_cursor_not_the_last_selection() {
    let mut harness = Harness::start("codex-stale");
    harness.initialize();
    harness.select(2, MAIN_URI, span(1, 4, 19));
    // The caret moves off the selection, onto another line.
    harness.select(3, MAIN_URI, span(2, 0, 0));

    let socket = harness.wait_for_codex_socket();
    let mut cli = Cli::connect(&socket);
    cli.register();

    let response = cli.ide_context("r4", WORKSPACE);
    let active = &response["result"]["ideContext"]["activeFile"];
    assert_eq!(
        active["activeSelectionContent"], "",
        "a stale selection was reported: {active}"
    );
    assert_eq!(active["selection"]["start"]["line"], 2);
    assert_eq!(active["selection"]["end"]["line"], 2);
}

/// Owning Codex's socket means routing for every other editor that joins, so
/// it has to be possible to stay out of it.
#[test]
fn stays_off_the_socket_when_disabled() {
    let harness = Harness::start_with_args("codex-off", &["--no-codex"]);
    assert!(
        !harness.codex_socket_appears(Duration::from_secs(3)),
        "took the socket even though Codex support was switched off"
    );
}

/// The real path: Zed drops our arguments once `binary.path` is set, so the
/// switch has to arrive in the initialization options instead.
#[test]
fn initialization_options_can_switch_codex_off() {
    let mut harness = Harness::start("codex-off-init");
    harness.initialize_with(json!({
        "capabilities": {},
        "rootUri": "file:///tmp/example-project",
        "initializationOptions": { "codex": { "enabled": false } },
    }));

    assert!(
        !harness.codex_socket_appears(Duration::from_secs(3)),
        "the initialization options were ignored"
    );
}

/// Zed reports the workspace on `initialize`. That has to be what we serve,
/// because our own arguments may never arrive.
#[test]
fn the_workspace_comes_from_initialize() {
    let mut harness = Harness::start("codex-ws");
    harness.initialize_with(json!({
        "capabilities": {},
        "workspaceFolders": [{ "uri": "file:///tmp/example-project", "name": "example" }],
    }));
    harness.send(json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": {
            "uri": MAIN_URI, "languageId": "rust", "version": 1,
            "text": "fn main() {}\n",
        }},
    }));
    harness.select(2, MAIN_URI, span(0, 0, 7));

    let socket = harness.wait_for_codex_socket();
    let mut cli = Cli::connect(&socket);
    cli.register();

    let response = cli.ide_context("r5", WORKSPACE);
    assert_eq!(
        response["resultType"], "success",
        "the workspace from initialize was not served: {response}"
    );
}

/// With no selection yet, the answer must still be well formed — Codex reads
/// `activeFile` as optional.
#[test]
fn reports_no_active_file_before_anything_is_selected() {
    let mut harness = Harness::start("codex-noselect");
    harness.initialize();

    let socket = harness.wait_for_codex_socket();
    let mut cli = Cli::connect(&socket);
    cli.register();

    let response = cli.ide_context("r3", WORKSPACE);
    assert_eq!(response["resultType"], "success", "got: {response}");
    let context = &response["result"]["ideContext"];
    assert!(context["activeFile"].is_null(), "got: {context}");
    assert_eq!(context["openTabs"][0]["path"], "src/main.rs");
}

/// The VS Code Codex extension owns the socket whenever it is running. In that
/// case we must join it as a client and answer its discovery questions.
#[test]
fn joins_a_router_that_already_owns_the_socket() {
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<Value>();

    let mut harness = Harness::start_with("codex-client", move |config_dir| {
        let ipc = config_dir.join("ipc");
        std::fs::create_dir_all(&ipc).unwrap();
        let listener = UnixListener::bind(ipc.join("ipc.sock")).expect("cannot bind");
        thread::spawn(move || pretend_to_be_a_router(listener, go_rx, done_tx));
    });

    harness.initialize();
    harness.select(2, MAIN_URI, span(1, 4, 19));
    go_tx.send(()).expect("the fake router went away");

    let report = done_rx
        .recv_timeout(TIMEOUT)
        .expect("the client never completed the exchange");

    assert_eq!(
        report["initialize"]["params"]["clientType"], "zed",
        "registered under the wrong name: {report}"
    );
    assert_eq!(
        report["discovery"]["response"]["canHandle"], true,
        "declined a workspace it serves: {report}"
    );
    assert_eq!(report["response"]["requestId"], "r9", "got: {report}");
    assert_eq!(report["response"]["resultType"], "success");
    assert_eq!(
        report["response"]["result"]["ideContext"]["activeFile"]["activeSelectionContent"],
        "println!(\"hi\");"
    );
}

/// Plays the part of the Codex VS Code extension: accept a client, register it,
/// ask whether it can serve `ide-context`, forward the request, and report what
/// came back. Assertions happen on the test thread, so nothing is hidden here.
fn pretend_to_be_a_router(
    listener: UnixListener,
    go: mpsc::Receiver<()>,
    done: mpsc::Sender<Value>,
) {
    // Whoever owns the socket also gets probed: a would-be router connects
    // once just to see whether anybody is home, then hangs up. Skip those and
    // wait for a connection that actually registers.
    let (mut writer, mut reader, initialize) = loop {
        let (stream, _) = listener.accept().expect("nobody connected");
        // A probe connection is already closed by the time we get here, so even
        // setting an option on it fails. That is the signal to move on.
        if stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .is_err()
        {
            continue;
        }
        let Ok(writer) = stream.try_clone() else {
            continue;
        };
        let mut reader = BufReader::new(stream);

        match read_frame(&mut reader) {
            Ok(Some(value)) => break (writer, reader, value),
            Ok(None) => continue,
            Err(e) => {
                eprintln!("[fake-router] ignoring a connection that said nothing: {e}");
                continue;
            }
        }
    };
    write_frame(
        &mut writer,
        &json!({
            "type": "response",
            "requestId": initialize["requestId"],
            "resultType": "success",
            "method": "initialize",
            "handledByClientId": "fake-client",
            "result": { "clientId": "fake-client" },
        }),
    )
    .unwrap();

    // Wait until the test has reported a selection.
    if go.recv().is_err() {
        return;
    }

    let request = json!({
        "type": "request",
        "requestId": "r9",
        "sourceClientId": "codex-tui",
        "version": 0,
        "method": "ide-context",
        "params": { "workspaceRoot": WORKSPACE },
    });
    write_frame(
        &mut writer,
        &json!({
            "type": "client-discovery-request",
            "requestId": "d9",
            "request": request,
        }),
    )
    .unwrap();
    let discovery = read_frame(&mut reader).unwrap().expect("no discovery answer");

    write_frame(&mut writer, &request).unwrap();
    let response = read_frame(&mut reader).unwrap().expect("no response");

    let _ = done.send(json!({
        "initialize": initialize,
        "discovery": discovery,
        "response": response,
    }));
}

/// Codex's socket has a single owner, so two open projects end up on one
/// router: the first to start routes, and the second can only join as a
/// client. Both still have to be reachable, each for its own workspace.
///
/// This is the shape that failed in real use — one project answered and the
/// other was silently absent.
#[test]
fn two_projects_share_one_router() {
    let shared = PathBuf::from(format!("/tmp/zsb-{}-shared", std::process::id()));
    let _ = std::fs::remove_dir_all(&shared);
    std::fs::create_dir_all(&shared).expect("cannot create the shared home");

    // Whoever starts first takes the socket.
    let mut first = Harness::start_sharing("share-a", "/tmp/project-a", &shared);
    first.initialize_with(json!({
        "capabilities": {},
        "workspaceFolders": [{ "uri": "file:///tmp/project-a", "name": "a" }],
    }));
    let socket = first.wait_for_codex_socket();

    // The second can only join as a client.
    let mut second = Harness::start_sharing("share-b", "/tmp/project-b", &shared);
    second.initialize_with(json!({
        "capabilities": {},
        "workspaceFolders": [{ "uri": "file:///tmp/project-b", "name": "b" }],
    }));

    let mut cli = Cli::connect(&socket);
    cli.register();

    let routed = cli.ide_context_eventually("/tmp/project-a");
    assert_eq!(
        routed["resultType"], "success",
        "the router could not serve its own workspace: {routed}"
    );

    let joined = cli.ide_context_eventually("/tmp/project-b");
    assert_eq!(
        joined["resultType"], "success",
        "the project that joined as a client was never reachable: {joined}"
    );

    // And a workspace nobody serves is still refused.
    let unknown = cli.ide_context("r-none", "/tmp/project-c");
    assert_eq!(unknown["resultType"], "error", "answered for a stranger");

    drop(first);
    drop(second);
    let _ = std::fs::remove_dir_all(&shared);
}
