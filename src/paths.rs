use std::ffi::OsStr;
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
        None => default_runtime_dir().join("aterm.sock"),
    }
}

/// Path to the ATERM server logs.
pub fn log_path() -> PathBuf {
    socket_path().with_extension("log")
}

/// `<socket>.opencode`: one `<pid>.json` per running OpenCode TUI.
pub fn opencode_registry_dir() -> PathBuf {
    socket_sidecar_dir(".opencode")
}

/// `<socket>.clients`: one `<pid>.json` per attached TUI client.
pub fn client_registry_dir() -> PathBuf {
    socket_sidecar_dir(".clients")
}

fn socket_sidecar_dir(suffix: &str) -> PathBuf {
    let mut dir = socket_path().into_os_string();
    dir.push(suffix);
    PathBuf::from(dir)
}

/// Path to the saved session (panes, folders), restored on server startup.
/// Unlike the socket, this must survive a reboot, so it lives outside `/tmp`.
/// `ATERM_SESSION_FILE` overrides the default, mainly for tests. Relative
/// overrides are resolved against the current directory so an auto-spawned
/// daemon (whose cwd is `/`) opens the same file.
pub fn session_path() -> PathBuf {
    match std::env::var_os("ATERM_SESSION_FILE") {
        Some(path) => resolve_path(PathBuf::from(path)),
        None => default_state_dir().join("session.json"),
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

/// Removes `<pid>.json` sidecar files in `dir` whose process is no longer alive.
pub fn prune_stale_entries(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let Some(pid) = path
            .file_stem()
            .and_then(OsStr::to_str)
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|&pid| pid > 0)
        else {
            continue;
        };
        // SAFETY: signal 0 checks whether `pid` exists without sending a signal.
        let missing = unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if missing {
            let _ = std::fs::remove_file(path);
        }
    }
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
    fn prune_stale_entries_drops_dead_pids_only() {
        let live_pid = std::process::id() as i32;
        let dead_pid = i32::MAX;
        let dir = std::env::temp_dir().join(format!("aterm-paths-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let live_file = dir.join(format!("{live_pid}.json"));
        let dead_file = dir.join(format!("{dead_pid}.json"));
        let tmp_file = dir.join(format!("{dead_pid}.json.tmp"));
        let other_file = dir.join("notes.json");
        std::fs::write(&live_file, "{}").unwrap();
        std::fs::write(&dead_file, "{}").unwrap();
        std::fs::write(&tmp_file, "{}").unwrap();
        std::fs::write(&other_file, "{}").unwrap();

        prune_stale_entries(&dir);

        assert!(live_file.exists());
        assert!(!dead_file.exists());
        assert!(tmp_file.exists());
        assert!(other_file.exists());
        std::fs::remove_dir_all(&dir).unwrap();

        prune_stale_entries(&dir);
    }
}
