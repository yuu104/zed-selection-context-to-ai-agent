//! Serving Zed's selection to Codex.
//!
//! Codex's CLI pulls context over a Unix socket at a fixed path, and it can
//! only be a client. So we take the socket when it is free and route, and join
//! as a client when someone else already owns it.

pub mod broker;
pub mod client;
pub mod frame;
pub mod protocol;
pub mod table;

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::editor::EditorState;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);

/// Where Codex expects the router to listen.
pub fn socket_path() -> Option<PathBuf> {
    let home = std::env::var("CODEX_HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|home| format!("{home}/.codex"))
        })?;
    Some(PathBuf::from(home).join("ipc").join("ipc.sock"))
}

/// Start serving Codex in the background. Failures are logged, never fatal:
/// Claude Code must keep working even if Codex is unavailable.
pub fn start(editor: Arc<EditorState>) {
    let Some(path) = socket_path() else {
        eprintln!("[codex] cannot determine the socket path; Codex support is off");
        return;
    };
    thread::spawn(move || run(path, editor));
}

/// What came of one attempt to attach.
enum Outcome {
    /// We were connected and then lost it. Normal; try again shortly.
    Served,
    /// Something transient. Back off and try again.
    Retry,
    /// Retrying cannot help. Stop, and say why once.
    GiveUp(String),
}

fn run(path: PathBuf, editor: Arc<EditorState>) {
    let mut delay = FIRST_RETRY;
    loop {
        match attach(&path, &editor) {
            Outcome::Served => delay = FIRST_RETRY,
            Outcome::Retry => {
                // Backing off matters: without it a transient failure turns
                // into a log line every second forever.
                eprintln!("[codex] retrying in {}s", delay.as_secs());
                delay = (delay * 2).min(MAX_RETRY);
            }
            Outcome::GiveUp(reason) => {
                eprintln!("[codex] giving up on Codex support: {reason}");
                return;
            }
        }
        thread::sleep(delay);
    }
}

fn attach(path: &Path, editor: &Arc<EditorState>) -> Outcome {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Outcome::GiveUp(format!("cannot create {}: {e}", parent.display()));
        }
    }

    match broker::bind(path) {
        Ok(listener) => {
            eprintln!("[codex] routing on {}", path.display());
            broker::Router::start(listener);
        }
        Err(e) if is_permanent(&e) => {
            return Outcome::GiveUp(format!(
                "cannot use {} ({e}); a Unix socket path has to fit in about 100 bytes",
                path.display()
            ));
        }
        Err(e) => eprintln!("[codex] another router owns the socket ({e}); joining it"),
    }

    match UnixStream::connect(path) {
        Ok(stream) => {
            if let Err(e) = client::serve(stream, Arc::clone(editor)) {
                eprintln!("[codex] client stopped: {e}");
            }
            // The router we joined went away, or ours did. Going round again is
            // also how we take over the socket when another editor closes.
            Outcome::Served
        }
        Err(e) if is_permanent(&e) => {
            Outcome::GiveUp(format!("cannot connect to {} ({e})", path.display()))
        }
        Err(e) => {
            eprintln!(
                "[codex] cannot connect to {} ({e})",
                path.display()
            );
            Outcome::Retry
        }
    }
}

/// Errors no amount of waiting will fix.
///
/// Only the socket path being too long qualifies. Everything else has to be
/// retried, because who owns this socket changes over the life of a session:
/// an editor closes, its router goes with it, and whoever is left has to step
/// in. Treating a refusal as final leaves an instance silently absent for as
/// long as Zed stays open — which is exactly the bug this replaced.
fn is_permanent(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidInput
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(kind: io::ErrorKind) -> io::Error {
        io::Error::new(kind, "test")
    }

    #[test]
    fn only_an_unusable_path_is_permanent() {
        assert!(is_permanent(&error(io::ErrorKind::InvalidInput)));
    }

    /// Every one of these can clear up on its own once the socket changes hands.
    #[test]
    fn everything_else_is_worth_retrying() {
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::AddrInUse,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::NotFound,
            io::ErrorKind::WouldBlock,
        ] {
            assert!(!is_permanent(&error(kind)), "gave up on {kind:?}");
        }
    }

    #[test]
    fn the_socket_path_follows_codex_home() {
        let path = socket_path().expect("no path");
        assert!(path.ends_with("ipc/ipc.sock"), "got {path:?}");
    }
}
