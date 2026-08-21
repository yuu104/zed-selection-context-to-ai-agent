//! Codex IPC router: the sockets around `table::Table`.
//!
//! Only one process can own `~/.codex/ipc/ipc.sock`, and the Codex CLI is a
//! client only — it cannot route. So if nobody has claimed the socket, we take
//! it, otherwise Codex's `/ide` has nobody to talk to at all.
//!
//! Every decision lives in `table`, which knows nothing about sockets. This
//! file reads frames, hands them over, and carries out the actions it gets
//! back. Our own provider connects here as an ordinary client.

use std::collections::HashMap;
use std::io::{self, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::codex::frame::{read_frame, write_frame};
use crate::codex::protocol::{self, Incoming};
use crate::codex::table::{Action, Table};
use crate::guard::Counted;
use crate::hash::uuid_v4;

const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SWEEP_INTERVAL: Duration = Duration::from_millis(250);

/// A connection that never registers must not hold a thread for good.
const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_CLIENTS: usize = 32;

type Writer = Arc<Mutex<UnixStream>>;

pub struct Router {
    table: Mutex<Table>,
    writers: Mutex<HashMap<u64, Writer>>,
    next_conn: AtomicU64,
    live: Arc<AtomicUsize>,
}

impl Router {
    pub fn start(listener: UnixListener) -> Arc<Self> {
        let router = Arc::new(Self {
            table: Mutex::new(Table::new(
                Box::new(uuid_v4),
                DISCOVERY_TIMEOUT,
                REQUEST_TIMEOUT,
            )),
            writers: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            live: Arc::new(AtomicUsize::new(0)),
        });

        let sweeper = Arc::clone(&router);
        thread::spawn(move || loop {
            thread::sleep(SWEEP_INTERVAL);
            let actions = match sweeper.table.lock() {
                Ok(mut table) => table.expire(Instant::now()),
                Err(_) => break,
            };
            sweeper.carry_out(actions);
        });

        let accepting = Arc::clone(&router);
        thread::spawn(move || accepting.accept_loop(listener));

        router
    }

    fn accept_loop(self: Arc<Self>, listener: UnixListener) {
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!("[codex-router] accept failed: {e}");
                    continue;
                }
            };
            if self.live.load(Ordering::Relaxed) >= MAX_CLIENTS {
                eprintln!("[codex-router] refusing a connection: too many clients");
                continue;
            }

            let held = Counted::acquire(Arc::clone(&self.live));
            let router = Arc::clone(&self);
            thread::spawn(move || {
                let _held = held;
                router.serve(stream);
            });
        }
    }

    fn serve(&self, stream: UnixStream) {
        let conn = self.next_conn.fetch_add(1, Ordering::Relaxed);

        let writer = match stream.try_clone() {
            Ok(w) => {
                let _ = w.set_write_timeout(Some(WRITE_TIMEOUT));
                Arc::new(Mutex::new(w))
            }
            Err(e) => {
                eprintln!("[codex-router] cannot clone stream: {e}");
                return;
            }
        };
        if let Ok(mut writers) = self.writers.lock() {
            writers.insert(conn, writer);
        }

        // Registered clients may sit idle for hours; unregistered ones may not.
        let _ = stream.set_read_timeout(Some(REGISTER_TIMEOUT));
        let mut registered = false;
        let mut reader = BufReader::new(stream);

        loop {
            match read_frame(&mut reader) {
                Ok(Some(value)) => {
                    let actions = self.decide(conn, value);
                    if !registered && actions.iter().any(|a| a == &Action::Registered { conn }) {
                        registered = true;
                        let _ = reader.get_ref().set_read_timeout(None);
                    }
                    self.carry_out(actions);
                }
                Ok(None) => break,
                Err(e) if is_timeout(&e) => {
                    // Registered clients have no read timeout set, so this can
                    // only be a connection that never introduced itself.
                    eprintln!("[codex-router] dropping connection {conn}: never registered");
                    break;
                }
                Err(e) => {
                    eprintln!("[codex-router] read error on connection {conn}: {e}");
                    break;
                }
            }
        }

        if let Ok(mut writers) = self.writers.lock() {
            writers.remove(&conn);
        }
        let actions = match self.table.lock() {
            Ok(mut table) => table.disconnect(conn, Instant::now()),
            Err(_) => Vec::new(),
        };
        self.carry_out(actions);
    }

    fn decide(&self, conn: u64, value: Value) -> Vec<Action> {
        let Ok(mut table) = self.table.lock() else {
            return Vec::new();
        };
        let now = Instant::now();

        match protocol::parse(value.clone()) {
            Incoming::Request {
                request_id, method, params,
            } if method == "initialize" => {
                let client_type = params
                    .get("clientType")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                table.register(conn, &request_id, client_type)
            }

            Incoming::Request { request_id, .. } => table.request(conn, &request_id, value, now),

            Incoming::DiscoveryResponse {
                request_id,
                can_handle,
            } => table.discovery_answer(&request_id, can_handle, now),

            Incoming::Response { request_id, .. } => table.response(&request_id, value),

            Incoming::Broadcast(_) => table.broadcast(conn, value),

            // Only a router sends these, and we are the router.
            Incoming::DiscoveryRequest { .. } => {
                eprintln!("[codex-router] a client sent a discovery request; ignoring");
                Vec::new()
            }

            Incoming::Other(value) => {
                eprintln!("[codex-router] unknown envelope: {}", value["type"]);
                Vec::new()
            }
        }
    }

    /// Collect the writers first, then send. Holding the map while writing
    /// would let one stalled client freeze the whole router for seconds.
    fn carry_out(&self, actions: Vec<Action>) {
        let sends: Vec<(Writer, Value)> = {
            let Ok(writers) = self.writers.lock() else {
                return;
            };
            actions
                .into_iter()
                .filter_map(|action| match action {
                    Action::Send { conn, message } => writers
                        .get(&conn)
                        .map(|writer| (Arc::clone(writer), message)),
                    Action::Registered { .. } => None,
                })
                .collect()
        };

        for (writer, message) in sends {
            let Ok(mut stream) = writer.lock() else {
                continue;
            };
            if let Err(e) = write_frame(&mut *stream, &message) {
                eprintln!("[codex-router] send failed: {e}");
            }
        }
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Take the socket if it is free, or hand back the error if someone owns it.
pub fn bind(path: &std::path::Path) -> io::Result<UnixListener> {
    match UnixListener::bind(path) {
        Ok(listener) => Ok(listener),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            // A leftover socket file looks exactly like a live one. The only
            // way to tell them apart is to try connecting.
            if UnixStream::connect(path).is_ok() {
                return Err(e);
            }
            eprintln!("[codex-router] removing a dead socket at {}", path.display());
            std::fs::remove_file(path)?;
            UnixListener::bind(path)
        }
        Err(e) => Err(e),
    }
}
