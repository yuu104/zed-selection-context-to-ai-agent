//! Transport and state for the Claude Code CLI connection.
//!
//! The CLI looks for `~/.claude/ide/<port>.lock`, reads the port and token from
//! it, and opens a WebSocket. We listen, hold the editor state the CLI can ask
//! about, and push notifications.

use std::fs;
use std::io::BufReader;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::editor::{EditorState, Selection};
use crate::guard::Counted;
use crate::hash::random_token;
use crate::mcp;
use crate::ws;

const IDE_NAME: &str = "Zed";

/// How long we are willing to wait on a single write to a client.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// A connection that opens and then says nothing must not hold a thread.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Ceiling on connections being served at once. Only this user can reach the
/// port, but a runaway local process should not be able to exhaust threads.
const MAX_CONNECTIONS: usize = 16;

struct Client {
    id: u64,
    writer: TcpStream,
}

pub struct Bridge {
    port: u16,
    token: String,
    lock_path: PathBuf,
    editor: Arc<EditorState>,
    clients: Mutex<Vec<Client>>,
    next_client_id: AtomicU64,
    live_connections: Arc<AtomicUsize>,
}

impl Bridge {
    /// Claim a port, write the lock file, and start accepting connections.
    pub fn start(editor: Arc<EditorState>) -> std::io::Result<Arc<Self>> {
        let workspace_folders = editor.workspace_folders();
        let ide_dir = ide_dir()?;
        fs::create_dir_all(&ide_dir)?;
        fs::set_permissions(&ide_dir, fs::Permissions::from_mode(0o700))?;
        remove_stale_locks(&ide_dir);

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let token = random_token();
        let lock_path = ide_dir.join(format!("{port}.lock"));

        write_lock_file(&lock_path, port, &token, &workspace_folders)?;
        eprintln!("[bridge] port={port} lock={}", lock_path.display());

        let bridge = Arc::new(Self {
            port,
            token,
            lock_path,
            editor,
            clients: Mutex::new(Vec::new()),
            next_client_id: AtomicU64::new(1),
            live_connections: Arc::new(AtomicUsize::new(0)),
        });

        // The CLI may resolve `localhost` to `::1`, so listen on both loopback
        // addresses. Both stay loopback-only; carry on if one is unavailable.
        let mut listeners = vec![listener];
        match TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port)) {
            Ok(v6) => listeners.push(v6),
            Err(e) => eprintln!("[bridge] no IPv6 listener (continuing with IPv4): {e}"),
        }
        for listener in &listeners {
            eprintln!("[bridge] listening on {:?}", listener.local_addr());
        }

        for listener in listeners {
            let accept_bridge = Arc::clone(&bridge);
            thread::spawn(move || accept_bridge.accept_loop(listener));
        }

        Ok(bridge)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Delete the lock file. The accept threads hold an `Arc`, so `Drop` cannot
    /// be relied on — `main` calls this explicitly on the way out.
    pub fn remove_lock(&self) {
        if let Err(e) = fs::remove_file(&self.lock_path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("[bridge] cannot remove lock file: {e}");
            }
        }
    }

    /// How many CLIs are connected. Never claim "sent" when this is zero.
    pub fn client_count(&self) -> usize {
        self.clients.lock().map(|c| c.len()).unwrap_or(0)
    }

    /// Remember the selection, then broadcast it. Even if the CLI misses the
    /// notification it can still fetch the value via `getCurrentSelection`.
    pub fn update_selection(&self, selection: &Selection) {
        self.editor.record_selection(selection.clone());
        self.notify("selection_changed", mcp::selection_changed_params(selection));
    }

    /// Put `@file#L15-16` into the CLI's prompt.
    pub fn send_mention(&self, path: &str, line_start: u64, line_end: u64) {
        self.notify(
            "at_mentioned",
            mcp::at_mentioned_params(path, line_start, line_end),
        );
    }

    /// Broadcast a JSON-RPC notification, dropping clients we cannot write to.
    pub fn notify(&self, method: &str, params: Value) {
        let message = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        })
        .to_string();

        let Ok(mut clients) = self.clients.lock() else {
            return;
        };
        clients.retain_mut(|client| match ws::write_text(&mut client.writer, &message) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[bridge] write to client {} failed: {e}", client.id);
                false
            }
        });
    }

    fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!("[bridge] accept failed: {e}");
                    continue;
                }
            };

            // Refuse before spawning, so an unauthenticated flood cannot make
            // us create threads without limit.
            if self.live_connections.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                eprintln!("[bridge] refusing {:?}: too many connections", stream.peer_addr());
                continue;
            }

            eprintln!("[bridge] connection from {:?}", stream.peer_addr());
            let guard = Counted::acquire(Arc::clone(&self.live_connections));
            let bridge = Arc::clone(&self);
            thread::spawn(move || {
                let _guard = guard;
                bridge.serve(stream);
            });
        }
    }

    fn serve(self: Arc<Self>, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let peer = stream.peer_addr().ok();

        let writer = match stream.try_clone() {
            Ok(w) => w,
            Err(e) => {
                eprintln!("[bridge] cannot clone stream: {e}");
                return;
            }
        };
        // Without this, a client that stops reading fills the socket buffer and
        // `write_all` blocks forever — on the LSP main thread, which would hang
        // Zed. Time out instead and let `notify` drop the client.
        if let Err(e) = writer.set_write_timeout(Some(WRITE_TIMEOUT)) {
            eprintln!("[bridge] cannot set the write timeout: {e}");
        }
        // Bound the handshake only; the message loop below needs to block.
        let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));

        let mut reader = BufReader::new(stream);

        if let Err(e) = ws::accept(&mut reader, &self.token) {
            eprintln!("[bridge] handshake rejected {peer:?}: {e}");
            return;
        }
        let _ = reader.get_ref().set_read_timeout(None);

        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut clients) = self.clients.lock() {
            clients.push(Client { id, writer });
        }
        eprintln!("[bridge] client {id} connected {peer:?}");

        loop {
            match ws::read_message(&mut reader) {
                Ok(Some(ws::Incoming::Text(text))) => {
                    if let Some(response) = mcp::handle_request(self.editor.as_ref(), &text) {
                        self.send_to(id, &response.to_string());
                    }
                }
                Ok(Some(ws::Incoming::Ping(payload))) => {
                    if let Ok(mut clients) = self.clients.lock() {
                        if let Some(c) = clients.iter_mut().find(|c| c.id == id) {
                            let _ = ws::write_frame(&mut c.writer, ws::OP_PONG, &payload);
                        }
                    }
                }
                Ok(Some(ws::Incoming::Pong)) => {}
                Ok(Some(ws::Incoming::Close)) | Ok(None) => break,
                Err(e) => {
                    eprintln!("[bridge] read error on client {id}: {e}");
                    break;
                }
            }
        }

        if let Ok(mut clients) = self.clients.lock() {
            clients.retain(|c| c.id != id);
        }
        eprintln!("[bridge] client {id} disconnected");
    }

    fn send_to(&self, id: u64, message: &str) {
        let Ok(mut clients) = self.clients.lock() else {
            return;
        };
        if let Some(client) = clients.iter_mut().find(|c| c.id == id) {
            if let Err(e) = ws::write_text(&mut client.writer, message) {
                eprintln!("[bridge] reply to client {id} failed: {e}");
            }
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn ide_dir() -> std::io::Result<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir).join("ide"));
        }
    }
    let home = std::env::var("HOME")
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::NotFound, "HOME is not set"))?;
    Ok(PathBuf::from(home).join(".claude").join("ide"))
}

fn write_lock_file(
    path: &PathBuf,
    port: u16,
    token: &str,
    workspace_folders: &[String],
) -> std::io::Result<()> {
    let contents = json!({
        "pid": std::process::id(),
        "workspaceFolders": workspace_folders,
        "ideName": IDE_NAME,
        "transport": "ws",
        "authToken": token,
    })
    .to_string();

    // Write to a temp file and rename, so a CLI reading concurrently never
    // sees half a JSON document.
    let tmp = path.with_extension(format!("lock.tmp{port}"));
    fs::write(&tmp, contents)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)
}

/// Clean up lock files left behind by earlier Zed sessions.
///
/// Zed sometimes SIGKILLs language servers, in which case our cleanup never
/// runs. A port nothing listens on means that process is gone.
fn remove_stale_locks(ide_dir: &PathBuf) {
    let Ok(entries) = fs::read_dir(ide_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("lock") {
            continue;
        }
        let Some(port) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u16>().ok())
        else {
            continue;
        };
        // Only ever touch our own lock files.
        let is_ours = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("ideName").and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|name| name == IDE_NAME);
        if !is_ours {
            continue;
        }

        let alive =
            TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(120))
                .is_ok();
        if !alive {
            eprintln!("[bridge] removing stale lock: {}", path.display());
            let _ = fs::remove_file(&path);
        }
    }
}
