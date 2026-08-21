//! Shared harness for the integration tests.
//!
//! Both agents are driven by standing in for Zed on stdio and for the CLI on
//! its own transport. The harness isolates `CLAUDE_CONFIG_DIR` and
//! `CODEX_HOME` so a test never touches the real ones — Codex in particular
//! would otherwise fight the developer's own editor for the router socket.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const SEND_TO_CLAUDE: &str = "zedSelectionBridge.sendToClaude";
pub const ACTION_TITLE: &str = "Send to Claude Code";
pub const WORKSPACE: &str = "/tmp/example-project";
pub const MAIN_URI: &str = "file:///tmp/example-project/src/main.rs";
pub const SAMPLE: &str = "fn main() {\n    println!(\"hi\");\n}\n";

pub struct Harness {
    child: Child,
    pub config_dir: PathBuf,
    codex_home: PathBuf,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl Harness {
    pub fn start(label: &str) -> Self {
        Self::start_with(label, |_| {})
    }

    /// `seed` runs against the config directory before the server boots.
    pub fn start_with(label: &str, seed: impl FnOnce(&PathBuf)) -> Self {
        Self::start_full(label, WORKSPACE, None, &[], seed)
    }

    pub fn start_with_args(label: &str, extra: &[&str]) -> Self {
        Self::start_full(label, WORKSPACE, None, extra, |_| {})
    }

    /// Start with its own workspace, sharing a `CODEX_HOME` with someone else.
    /// Codex's socket has one owner, so this is how two projects end up on one
    /// router — the situation that has to keep working.
    pub fn start_sharing(label: &str, workspace: &str, codex_home: &Path) -> Self {
        Self::start_full(label, workspace, Some(codex_home), &[], |_| {})
    }

    fn start_full(
        label: &str,
        workspace: &str,
        codex_home: Option<&Path>,
        extra: &[&str],
        seed: impl FnOnce(&PathBuf),
    ) -> Self {
        // Deliberately not `std::env::temp_dir()`: on macOS that is a long
        // `/var/folders/...` path, and a Unix socket path has to fit in
        // ~104 bytes (SUN_LEN). Codex's socket lives under this directory.
        let config_dir = PathBuf::from(format!("/tmp/zsb-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&config_dir);
        std::fs::create_dir_all(&config_dir).expect("cannot create the temp directory");
        seed(&config_dir);

        let codex_home = codex_home.unwrap_or(config_dir.as_path()).to_path_buf();
        let mut child = Command::new(env!("CARGO_BIN_EXE_zed-selection-bridge"))
            .arg("--worktree")
            .arg(workspace)
            .args(extra)
            .env("CLAUDE_CONFIG_DIR", &config_dir)
            .env("CODEX_HOME", &codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("cannot start the binary");

        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            config_dir,
            codex_home,
            stdin,
            stdout,
        }
    }

    pub fn send(&mut self, value: Value) {
        let body = value.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        self.stdin.write_all(body.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    pub fn recv(&mut self) -> Value {
        let mut length = None;
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "the server exited without saying anything");
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse::<usize>().ok();
                }
            }
        }
        let mut body = vec![0u8; length.expect("missing Content-Length")];
        self.stdout.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// Bring the server up to the point where it has a document and a session.
    pub fn initialize(&mut self) {
        self.initialize_with(json!({ "capabilities": {} }));
    }

    /// Same, but with `initialize` params of your own — that is where Zed puts
    /// the workspace and our initialization options in real use.
    pub fn initialize_with(&mut self, params: Value) {
        self.send(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": params,
        }));
        let response = self.recv();
        assert_eq!(
            response["result"]["capabilities"]["executeCommandProvider"]["commands"][0],
            SEND_TO_CLAUDE
        );

        self.send(json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": {
                "uri": MAIN_URI, "languageId": "rust", "version": 1, "text": SAMPLE,
            }},
        }));
    }

    /// Report a selection to the server, and wait for its reply.
    pub fn select(&mut self, id: u64, uri: &str, range: Value) {
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "range": range,
                "context": { "diagnostics": [] },
            },
        }));
        self.recv();
    }

    /// Wait for the Claude lock file and return its contents.
    pub fn lock_file(&self) -> Value {
        let ide_dir = self.config_dir.join("ide");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(entries) = std::fs::read_dir(&ide_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("lock") {
                        continue;
                    }
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            return value;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the lock file was never created");
    }

    pub fn lock_port(&self) -> u16 {
        let ide_dir = self.config_dir.join("ide");
        std::fs::read_dir(ide_dir)
            .unwrap()
            .flatten()
            .find_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("lock") {
                    return None;
                }
                path.file_stem()?.to_str()?.parse::<u16>().ok()
            })
            .expect("cannot read the port")
    }

    pub fn codex_socket(&self) -> PathBuf {
        self.codex_home.join("ipc").join("ipc.sock")
    }

    /// Wait until the Codex socket is accepting connections.
    pub fn wait_for_codex_socket(&self) -> PathBuf {
        let path = self.codex_socket();
        assert!(
            self.codex_socket_appears(Duration::from_secs(10)),
            "nothing is listening on {}",
            path.display()
        );
        path
    }

    /// Whether the Codex socket comes up within `window`. Unlike
    /// `wait_for_codex_socket` this reports rather than fails, so a test can
    /// assert the socket is *not* taken.
    pub fn codex_socket_appears(&self, window: Duration) -> bool {
        let path = self.codex_socket();
        let deadline = Instant::now() + window;
        while Instant::now() < deadline {
            if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.config_dir);
    }
}

pub fn full_line(line: u64) -> Value {
    json!({
        "start": { "line": line, "character": 0 },
        "end": { "line": line + 1, "character": 0 },
    })
}

pub fn span(line: u64, from: u64, to: u64) -> Value {
    json!({
        "start": { "line": line, "character": from },
        "end": { "line": line, "character": to },
    })
}
