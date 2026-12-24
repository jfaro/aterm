use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::path::PathBuf;

/// Socket the server listens on. `ATERM_SOCKET` overrides the default so
/// multiple independent servers (e.g. tests) can coexist. Relative overrides
/// are resolved against the current directory so panes in other directories
/// find the same socket.
pub fn socket_path() -> PathBuf {
    match std::env::var_os("ATERM_SOCKET") {
        Some(path) => resolve_path(PathBuf::from(path)),
        None => default_socket_path(),
    }
}

/// Path to the ATERM server logs.
pub fn log_path() -> PathBuf {
    socket_path().with_extension("log")
}

/// `<socket>.opencode`: one `<pid>.json` per running OpenCode TUI.
pub fn opencode_registry_dir() -> PathBuf {
    let mut dir = socket_path().into_os_string();
    dir.push(".opencode");
    PathBuf::from(dir)
}

/// Path to the saved session (panes, folders), restored on server startup.
///
/// The default server saves outside `/tmp` so sessions survive a reboot. A
/// custom `ATERM_SOCKET` without `ATERM_SESSION_FILE` saves next to the socket
/// so isolated/dev servers never load or overwrite the default session.
pub fn session_path() -> PathBuf {
    if let Some(path) = std::env::var_os("ATERM_SESSION_FILE") {
        return resolve_path(PathBuf::from(path));
    }
    default_session_path(&socket_path())
}

fn default_socket_path() -> PathBuf {
    default_runtime_dir().join("aterm.sock")
}

fn default_session_path(socket: &Path) -> PathBuf {
    if socket == default_socket_path() {
        default_state_dir().join("session.json")
    } else {
        socket.with_extension("session.json")
    }
}

fn resolve_path(path: PathBuf) -> PathBuf {
    if path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        cwd.join(path)
    } else {
        path
    }
}

/// Creates `dir` (if missing) readable only by the current user.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Kept under `/tmp` rather than `$TMPDIR` because macOS `$TMPDIR` paths can
/// exceed the 104-byte limit on Unix socket paths.
fn default_runtime_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/aterm-{uid}"))
}

/// `$XDG_STATE_HOME/aterm`, or `~/.local/state/aterm` if unset.
fn default_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("aterm");
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
    home.join(".local/state/aterm")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_session_path_isolates_custom_sockets() {
        assert_eq!(
            default_session_path(&default_socket_path()),
            default_state_dir().join("session.json")
        );
        assert_eq!(
            default_session_path(Path::new("/tmp/aterm-dev/s.sock")),
            PathBuf::from("/tmp/aterm-dev/s.session.json")
        );
    }
}
