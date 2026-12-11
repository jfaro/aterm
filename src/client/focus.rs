use std::ffi::CStr;
use std::fs::OpenOptions;
use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde::Serialize;

use crate::paths;
use crate::protocol::PaneId;

const TTY_BUF_LEN: usize = 1024;

#[derive(Serialize)]
struct FocusRecord<'a> {
    pid: u32,
    tty: Option<&'a str>,
    pane: Option<PaneId>,
}

/// Publishes an attached TUI client's focused pane to `<socket>.clients/<pid>.json`
/// and removes the file when dropped.
pub(super) struct FocusSidecar {
    dir: PathBuf,
    pid: u32,
    tty: Option<String>,
    last_synced: Option<Option<PaneId>>,
}

impl FocusSidecar {
    /// Creates a sidecar tracker for the current process in `dir`.
    pub(super) fn new(dir: PathBuf) -> Self {
        Self::with_identity(dir, std::process::id(), controlling_tty())
    }

    fn with_identity(dir: PathBuf, pid: u32, tty: Option<String>) -> Self {
        Self {
            dir,
            pid,
            tty,
            last_synced: None,
        }
    }

    /// Writes `<pid>.json` when `pane` changed since the last successful write.
    pub(super) fn sync(&mut self, pane: Option<PaneId>) {
        let _ = self.try_sync(pane);
    }

    fn try_sync(&mut self, pane: Option<PaneId>) -> std::io::Result<bool> {
        if self.last_synced == Some(pane) {
            return Ok(false);
        }
        self.write(pane)?;
        self.last_synced = Some(pane);
        Ok(true)
    }

    fn write(&self, pane: Option<PaneId>) -> std::io::Result<()> {
        paths::ensure_private_dir(&self.dir)?;
        let record = FocusRecord {
            pid: self.pid,
            tty: self.tty.as_deref(),
            pane,
        };
        let bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        let tmp = self.tmp_path();
        let result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            file.set_permissions(Permissions::from_mode(0o600))?;
            drop(file);
            std::fs::rename(&tmp, self.path())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn path(&self) -> PathBuf {
        self.dir.join(format!("{}.json", self.pid))
    }

    fn tmp_path(&self) -> PathBuf {
        self.dir.join(format!("{}.json.tmp", self.pid))
    }
}

impl Drop for FocusSidecar {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.path());
        let _ = std::fs::remove_file(self.tmp_path());
    }
}

fn controlling_tty() -> Option<String> {
    tty_for_fd(libc::STDIN_FILENO)
}

fn tty_for_fd(fd: libc::c_int) -> Option<String> {
    let mut buf = [0 as libc::c_char; TTY_BUF_LEN];
    // SAFETY: `buf` is a valid writable buffer of `buf.len()` bytes.
    let rc = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `ttyname_r` returned 0, so `buf` holds a NUL-terminated C string.
    let name = unsafe { CStr::from_ptr(buf.as_ptr()) };
    name.to_str().ok().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aterm-focus-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn sidecar_writes_updates_skips_unchanged_and_removes_on_drop() {
        let dir = temp_dir("lifecycle");
        let path = dir.join("4242.json");
        let tmp = dir.join("4242.json.tmp");
        let sibling = dir.join("9999.json");

        {
            let mut sidecar =
                FocusSidecar::with_identity(dir.clone(), 4242, Some("/dev/ttys032".into()));

            assert!(sidecar.try_sync(None).unwrap());
            assert!(!tmp.exists());
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let parsed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                parsed,
                json!({"pid": 4242, "tty": "/dev/ttys032", "pane": null})
            );

            assert!(!sidecar.try_sync(None).unwrap());

            assert!(sidecar.try_sync(Some(7)).unwrap());
            let parsed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                parsed,
                json!({"pid": 4242, "tty": "/dev/ttys032", "pane": 7})
            );

            assert!(!sidecar.try_sync(Some(7)).unwrap());

            assert!(sidecar.try_sync(None).unwrap());
            let parsed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                parsed,
                json!({"pid": 4242, "tty": "/dev/ttys032", "pane": null})
            );

            std::fs::write(&sibling, "{}").unwrap();
        }

        assert!(!path.exists());
        assert!(!tmp.exists());
        assert!(sibling.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sidecar_serializes_null_tty_when_absent() {
        let dir = temp_dir("null-tty");
        let path = dir.join("1234.json");

        {
            let mut sidecar = FocusSidecar::with_identity(dir.clone(), 1234, None);
            assert!(sidecar.try_sync(Some(3)).unwrap());
            let parsed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(parsed, json!({"pid": 1234, "tty": null, "pane": 3}));
        }

        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tty_for_fd_returns_none_for_invalid_fd() {
        assert_eq!(tty_for_fd(-1), None);
    }
}
