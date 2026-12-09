//! Antigravity CLI (`agy`) conversations: which one a pane is running, and how
//! to resume it.
//!
//! `agy` holds an open file lock on `<data>/presence/<session id>.lock` for as
//! long as a conversation is live, and stores each conversation at
//! `<data>/conversations/<session id>.db`.

use std::path::Path;
use std::path::PathBuf;

use crate::agent::SessionId;

/// `agy`'s data directory: `ANTIGRAVITY_APP_DATA_DIR`, else
/// `~/.gemini/antigravity-cli`.
pub fn data_dir() -> PathBuf {
    match std::env::var_os("ANTIGRAVITY_APP_DATA_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::var_os("HOME")
            .map_or_else(|| PathBuf::from("/"), PathBuf::from)
            .join(".gemini/antigravity-cli"),
    }
}

/// The conversation the `agy` process among `pids` holds a presence lock on
/// right now. `None` when no such lock is open.
pub fn live_session(data_dir: &Path, pids: &[i32]) -> Option<SessionId> {
    let presence_dir = data_dir.join("presence");
    let presence_dir = presence_dir.canonicalize().unwrap_or(presence_dir);

    pids.iter().find_map(|&pid| {
        open_paths(pid).into_iter().find_map(|path| {
            if path.parent() != Some(presence_dir.as_path()) {
                return None;
            }
            let name = path.file_name()?.to_str()?;
            SessionId::try_from(name.strip_suffix(".lock")?.to_owned()).ok()
        })
    })
}

/// Paths of the files process `pid` has open. Empty when the process is gone.
#[cfg(target_os = "linux")]
fn open_paths(pid: i32) -> Vec<PathBuf> {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    fds.flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .collect()
}

/// `struct vnode_fdinfowithpath` from `<sys/proc_info.h>`, which `libc` lacks.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodeFdInfoWithPath {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
    pvip: libc::vnode_info_path,
}

/// `PROC_PIDFDVNODEPATHINFO` from `<sys/proc_info.h>`, which `libc` lacks.
#[cfg(target_os = "macos")]
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

/// Paths of the files process `pid` has open. Empty when the process is gone.
#[cfg(target_os = "macos")]
fn open_paths(pid: i32) -> Vec<PathBuf> {
    use std::ffi::CStr;
    use std::ffi::OsStr;
    use std::ffi::c_void;
    use std::mem::MaybeUninit;
    use std::mem::size_of;
    use std::os::unix::ffi::OsStrExt;

    const FD_HEADROOM: usize = 8;

    // SAFETY: a null buffer of size 0 only asks `proc_pidinfo` for the byte
    // size needed to list the descriptors of `pid`.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Vec::new();
    }
    let capacity = needed as usize / size_of::<libc::proc_fdinfo>() + FD_HEADROOM;
    let Ok(buf_len) = libc::c_int::try_from(capacity * size_of::<libc::proc_fdinfo>()) else {
        return Vec::new();
    };
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        capacity
    ];
    // SAFETY: `fds` is a writable buffer of exactly `buf_len` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast::<c_void>(),
            buf_len,
        )
    };
    if written <= 0 {
        return Vec::new();
    }
    fds.truncate(written as usize / size_of::<libc::proc_fdinfo>());

    fds.iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        .filter_map(|fd| {
            let mut info = MaybeUninit::<VnodeFdInfoWithPath>::uninit();
            let size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
            // SAFETY: `info` is a writable buffer of exactly `size` bytes.
            let read = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    info.as_mut_ptr().cast::<c_void>(),
                    size,
                )
            };
            if read != size {
                return None;
            }
            // SAFETY: the kernel filled all `size` bytes, checked above.
            let info = unsafe { info.assume_init() };
            let chars = info.pvip.vip_path.as_flattened();
            // SAFETY: `c_char` and `u8` have the same size and alignment.
            let bytes =
                unsafe { std::slice::from_raw_parts(chars.as_ptr().cast::<u8>(), chars.len()) };
            let path = CStr::from_bytes_until_nul(bytes).ok()?;
            Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn open_paths(_pid: i32) -> Vec<PathBuf> {
    Vec::new()
}

/// Command that brings back an `agy` pane's own conversation.
///
/// - Known id with a conversation file: `--resume` it, keeping the same id.
/// - Known id without one (never prompted): plain `agy`, since `--resume`
///   would fail on a missing conversation and close the pane.
/// - Unknown id (session saved before ids were tracked): `--continue`, the
///   most recent conversation.
pub fn restore_command(data_dir: &Path, session: Option<&SessionId>) -> String {
    let Some(id) = session else {
        return "agy --continue".to_owned();
    };
    if data_dir
        .join("conversations")
        .join(format!("{id}.db"))
        .is_file()
    {
        format!("agy --resume {id}")
    } else {
        "agy".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "11111111-2222-4333-8444-555555555555";
    const B: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

    fn id(id: &str) -> SessionId {
        SessionId::try_from(id.to_owned()).unwrap()
    }

    fn temp_data(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aterm-agy-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("presence")).unwrap();
        std::fs::create_dir_all(dir.join("conversations")).unwrap();
        dir
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn live_session_reads_open_presence_lock() {
        let dir = temp_data("live-session");
        let pid = std::process::id() as i32;
        let lock = std::fs::File::create(dir.join(format!("presence/{A}.lock"))).unwrap();

        assert_eq!(live_session(&dir, &[pid]), Some(id(A)));
        drop(lock);
        assert_eq!(live_session(&dir, &[pid]), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_resumes_each_panes_own_conversation() {
        let dir = temp_data("restore");
        std::fs::write(dir.join(format!("conversations/{A}.db")), "").unwrap();

        assert_eq!(
            restore_command(&dir, Some(&id(A))),
            format!("agy --resume {A}")
        );
        assert_eq!(restore_command(&dir, Some(&id(B))), "agy");
        assert_eq!(restore_command(&dir, None), "agy --continue");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
