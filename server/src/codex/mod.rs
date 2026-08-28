//! Serving Zed's selection to Codex.
//!
//! Codex's CLI pulls context over a Unix socket and can only ever be a client.
//! So we take the socket when it is free and route, and join as a client when
//! someone else already owns it.
//!
//! Which socket is not quite fixed: Codex prefers one under `CODEX_HOME` and
//! falls back to the temp directory when that path is too long to bind. We
//! follow the same order, or an account with a long `CODEX_HOME` is left with
//! no bridge at all.

pub mod broker;
pub mod client;
pub mod frame;
pub mod protocol;
pub mod table;

use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::editor::EditorState;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);

/// The longest a Unix socket path can be. `sun_path` holds 104 bytes on macOS
/// and 108 on Linux, the trailing NUL included; the smaller figure keeps both
/// platforms in step.
const MAX_SOCKET_PATH: usize = 103;

/// Where Codex looks for the router, in the order it tries.
///
/// `$CODEX_HOME/ipc/ipc.sock` is the one Codex prefers, and it is not always
/// usable: Orca hands every account a `CODEX_HOME` of its own under
/// `~/Library/Application Support`, which lands well past `sun_path`. Codex
/// falls back to a socket in the temp directory when that happens, so we have
/// to know the same fallback or the two never meet.
pub fn socket_candidates() -> Vec<PathBuf> {
    candidates_from(
        codex_home().as_deref(),
        &std::env::temp_dir(),
        current_uid(),
    )
}

/// The first candidate a socket can actually be bound at.
pub fn socket_path() -> Option<PathBuf> {
    socket_candidates().into_iter().find(|path| fits_sun_path(path))
}

fn candidates_from(codex_home: Option<&Path>, temp_dir: &Path, uid: u32) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(home) = codex_home {
        candidates.push(home.join("ipc").join("ipc.sock"));
    }
    candidates.push(temp_dir.join("codex-ipc").join(fallback_name(uid)));
    candidates
}

fn codex_home() -> Option<PathBuf> {
    let home = std::env::var("CODEX_HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|home| !home.is_empty())
                .map(|home| format!("{home}/.codex"))
        })?;
    Some(PathBuf::from(home))
}

/// The temp directory is shared, so the socket in it is named after the uid.
/// Codex only looks for the unsuffixed name when it runs as root.
fn fallback_name(uid: u32) -> String {
    match uid {
        0 => "ipc.sock".to_string(),
        uid => format!("ipc-{uid}.sock"),
    }
}

fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    // Asking for our own uid cannot fail and touches nothing else.
    unsafe { getuid() }
}

fn fits_sun_path(path: &Path) -> bool {
    path.as_os_str().len() <= MAX_SOCKET_PATH
}

/// Start serving Codex in the background. Failures are logged, never fatal:
/// Claude Code must keep working even if Codex is unavailable.
pub fn start(editor: Arc<EditorState>) {
    let mut usable = None;
    for candidate in socket_candidates() {
        if fits_sun_path(&candidate) {
            usable = Some(candidate);
            break;
        }
        // Worth saying out loud: this is the one Codex asks for first, and a
        // silent skip here looks exactly like Codex support never starting.
        eprintln!(
            "[codex] skipping {} ({} bytes; a Unix socket path has to fit in {MAX_SOCKET_PATH})",
            candidate.display(),
            candidate.as_os_str().len(),
        );
    }
    let Some(path) = usable else {
        eprintln!("[codex] no usable socket path; Codex support is off");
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
        // 0700, because Codex refuses a socket sitting in a directory anyone
        // else can write to — and the temp-directory fallback is shared.
        if let Err(e) = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
        {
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

    #[test]
    fn codex_home_comes_first_and_the_temp_directory_second() {
        let home = Path::new("/home/me/.codex");
        let candidates = candidates_from(Some(home), Path::new("/tmp"), 501);
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/home/me/.codex/ipc/ipc.sock"),
                PathBuf::from("/tmp/codex-ipc/ipc-501.sock"),
            ]
        );
    }

    /// Without a home there is still somewhere to serve from.
    #[test]
    fn the_temp_directory_stands_alone() {
        let candidates = candidates_from(None, Path::new("/tmp"), 501);
        assert_eq!(candidates, vec![PathBuf::from("/tmp/codex-ipc/ipc-501.sock")]);
    }

    /// Codex names the temp-directory socket after the uid, and drops the
    /// suffix only for root. Getting this wrong means binding a path nobody
    /// asks for.
    #[test]
    fn the_fallback_is_named_after_the_uid() {
        assert_eq!(fallback_name(501), "ipc-501.sock");
        assert_eq!(fallback_name(0), "ipc.sock");
    }

    /// The bug this fixes: Orca gives every account its own `CODEX_HOME` deep
    /// under `~/Library/Application Support`, and the socket under it is 124
    /// bytes — past `sun_path`, so `bind` fails with `EINVAL` and Codex
    /// support used to stop for good.
    #[test]
    fn a_codex_home_too_long_to_bind_is_skipped() {
        let home = Path::new(
            "/Users/someone/Library/Application Support/orca/codex-accounts/\
             9022587a-55e4-4ab1-a065-90ce519b127a/home",
        );
        let candidates = candidates_from(Some(home), Path::new("/tmp"), 501);
        assert!(!fits_sun_path(&candidates[0]), "the premise no longer holds");
        assert_eq!(
            candidates.into_iter().find(|path| fits_sun_path(path)),
            Some(PathBuf::from("/tmp/codex-ipc/ipc-501.sock")),
        );
    }

    #[test]
    fn a_path_that_fits_exactly_is_still_usable() {
        let longest = PathBuf::from("a".repeat(MAX_SOCKET_PATH));
        assert!(fits_sun_path(&longest));
        assert!(!fits_sun_path(&longest.join("b")));
    }
}
