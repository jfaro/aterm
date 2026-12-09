//! Antigravity CLI (`agy`) conversations: which one a pane is running, and how
//! to resume it.
//!
//! `agy` holds an open file lock on `<data>/presence/<session id>.lock` for as
//! long as a conversation is live, stores each conversation at
//! `<data>/conversations/<session id>.db`, and writes its title (generated,
//! or set with `/rename`) to `<data>/annotations/<session id>.pbtxt`.

use std::path::Path;
use std::path::PathBuf;

use crate::agent::SessionId;
use crate::shell::shell_join;
use crate::shell::shell_split;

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

/// The title of conversation `session`. `None` when it has none yet.
pub fn conversation_title(data_dir: &Path, session: &SessionId) -> Option<String> {
    let annotation =
        std::fs::read_to_string(data_dir.join(format!("annotations/{session}.pbtxt"))).ok()?;
    annotation.lines().find_map(|line| {
        let value = line.trim().strip_prefix("title")?.trim_start();
        unquote(value.strip_prefix(':')?.trim())
    })
}

/// Decodes a protobuf text-format string literal such as `"a \"b\" \303\251"`.
fn unquote(literal: &str) -> Option<String> {
    let mut input = literal.as_bytes().strip_prefix(b"\"")?.iter().copied();
    let mut bytes = Vec::new();
    loop {
        let byte = match input.next()? {
            b'"' => break,
            b'\\' => match input.next()? {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'x' => {
                    let hex = [input.next()?, input.next()?];
                    u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
                }
                first @ b'0'..=b'7' => {
                    let octal = [first, input.next()?, input.next()?];
                    u8::from_str_radix(std::str::from_utf8(&octal).ok()?, 8).ok()?
                }
                escaped => escaped,
            },
            byte => byte,
        };
        bytes.push(byte);
    }
    let title = String::from_utf8_lossy(&bytes).into_owned();
    (!title.trim().is_empty()).then_some(title)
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

const CONVERSATION_FLAGS: [&str; 3] = ["c", "continue", "new-project"];

const CONVERSATION_VALUE_FLAGS: [&str; 8] = [
    "r",
    "resume",
    "conversation",
    "i",
    "prompt-interactive",
    "p",
    "print",
    "prompt",
];

const BOOLEAN_FLAGS: [&str; 5] = [
    "dangerously-skip-permissions",
    "disable-slash-commands",
    "remote-agent",
    "remote-control",
    "sandbox",
];

const KEPT_VALUE_FLAGS: [&str; 12] = [
    "model",
    "effort",
    "mode",
    "add-dir",
    "agent",
    "project",
    "settings",
    "log-file",
    "input-format",
    "output-format",
    "json-schema",
    "print-timeout",
];

/// Command that brings back an `agy` pane's own conversation.
///
/// The launch flags in `pane_command` are kept, minus any that select a
/// conversation or carry a prompt, and minus positional prompt arguments. A `pane_command` that is not an `agy` invocation (such as
/// `shell`, when `agy` was typed into a shell) restores plain `agy`.
///
/// - Known id with a conversation file: `--resume` it, keeping the same id.
/// - Otherwise no conversation flag: `--continue` would match an ancestor
///   workspace's conversation and hijack an unrelated one.
pub fn restore_command(data_dir: &Path, session: Option<&SessionId>, pane_command: &str) -> String {
    let mut argv = launch_argv(pane_command);
    if let Some(id) = session
        && data_dir
            .join("conversations")
            .join(format!("{id}.db"))
            .is_file()
    {
        argv.insert(1, "--resume".to_owned());
        argv.insert(2, id.to_string());
    }
    shell_join(&argv)
}

fn launch_argv(pane_command: &str) -> Vec<String> {
    let plain = || vec!["agy".to_owned()];
    let Some(words) = shell_split(pane_command) else {
        return plain();
    };
    let Some((program, args)) = words.split_first() else {
        return plain();
    };
    if Path::new(program).file_name() != Some("agy".as_ref()) {
        return plain();
    }

    let mut argv = vec![program.clone()];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let Some(name) = flag_name(arg) else {
            continue;
        };
        let has_value = arg.contains('=');
        if CONVERSATION_FLAGS.contains(&name) {
            continue;
        }
        if CONVERSATION_VALUE_FLAGS.contains(&name) {
            if !has_value {
                args.next();
            }
            continue;
        }
        if is_attached_short_value(arg) {
            continue;
        }
        argv.push(arg.clone());
        if !has_value
            && !BOOLEAN_FLAGS.contains(&name)
            && let Some(value) = args.next()
        {
            argv.push(value.clone());
        }
    }
    argv
}

/// The flag name of `arg` without leading dashes or `=value`. `None` for a
/// positional argument.
fn flag_name(arg: &str) -> Option<&str> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    Some(name.split_once('=').map_or(name, |(name, _)| name))
}

/// `-r<id>`, `-p<text>` or `-i<text>`: a short value flag with its value
/// attached.
fn is_attached_short_value(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    let name = rest.split_once('=').map_or(rest, |(name, _)| name);
    !rest.starts_with('-')
        && rest.len() > 1
        && ["r", "p", "i"].iter().any(|flag| rest.starts_with(flag))
        && !KEPT_VALUE_FLAGS.contains(&name)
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
    fn conversation_title_reads_annotation() {
        let dir = temp_data("title");
        std::fs::create_dir_all(dir.join("annotations")).unwrap();
        let annotation = dir.join(format!("annotations/{A}.pbtxt"));

        assert_eq!(conversation_title(&dir, &id(A)), None);
        std::fs::write(&annotation, r#"title:"2.22.10""#).unwrap();
        assert_eq!(conversation_title(&dir, &id(A)).as_deref(), Some("2.22.10"));
        std::fs::write(&annotation, "title:  \"say \\\"hi\\\" caf\\303\\251\"\n").unwrap();
        assert_eq!(
            conversation_title(&dir, &id(A)).as_deref(),
            Some("say \"hi\" café")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn restore_with_db(test: &str, session: &str, pane_command: &str) -> String {
        let dir = temp_data(test);
        std::fs::write(dir.join(format!("conversations/{A}.db")), "").unwrap();
        let restored = restore_command(&dir, Some(&id(session)), pane_command);
        std::fs::remove_dir_all(&dir).unwrap();
        restored
    }

    #[test]
    fn restore_keeps_launch_flags_and_resumes_own_conversation() {
        assert_eq!(
            restore_with_db(
                "flags",
                A,
                "agy --model gemini-4-neon-low --dangerously-skip-permissions"
            ),
            format!("agy --resume {A} --model gemini-4-neon-low --dangerously-skip-permissions")
        );
    }

    #[test]
    fn restore_replaces_conversation_flags() {
        let stale = "00000000-0000-4000-8000-000000000000";
        assert_eq!(
            restore_with_db(
                "replace",
                A,
                &format!("agy -c --resume {stale} --model gemini-4-neon-high")
            ),
            format!("agy --resume {A} --model gemini-4-neon-high")
        );
        assert_eq!(
            restore_with_db(
                "equals",
                A,
                &format!("agy --conversation={stale} --add-dir '/tmp/my dir'")
            ),
            format!("agy --resume {A} --add-dir '/tmp/my dir'")
        );
    }

    #[test]
    fn restore_without_conversation_file_never_continues() {
        let dir = temp_data("no-file");
        let command = "agy --model gemini-4-neon-low";

        assert_eq!(restore_command(&dir, None, command), command);
        assert_eq!(restore_command(&dir, Some(&id(B)), command), command);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_from_shell_pane_launches_plain_agy() {
        let dir = temp_data("shell");
        std::fs::write(dir.join(format!("conversations/{A}.db")), "").unwrap();

        assert_eq!(
            restore_command(&dir, Some(&id(A)), "shell"),
            format!("agy --resume {A}")
        );
        assert_eq!(restore_command(&dir, None, "shell"), "agy");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_drops_prompts_and_terminator_but_keeps_flag_values() {
        for (command, kept) in [
            (
                "agy --model gemini-4-neon-low -- \"fix bug\"",
                "--model gemini-4-neon-low",
            ),
            (
                "agy --dangerously-skip-permissions \"fix bug\"",
                "--dangerously-skip-permissions",
            ),
            (
                "agy --effort high \"fix bug\" --sandbox",
                "--effort high --sandbox",
            ),
        ] {
            assert_eq!(
                restore_with_db("prompt", A, command),
                format!("agy --resume {A} {kept}"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_strips_prompt_and_conversation_forms() {
        for command in [
            "agy -i \"fix bug\"",
            "agy --prompt-interactive=\"fix bug\"",
            "agy -p hi",
            "agy --continue=true",
            "agy -resume old",
            "agy -rOLD",
        ] {
            assert_eq!(
                restore_with_db("strip", A, command),
                format!("agy --resume {A}"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_falls_back_to_plain_agy_for_shell_syntax() {
        for command in [
            "agy --model x && echo hi",
            "agy --add-dir $HOME/p",
            "FOO=1 agy --model x",
        ] {
            assert_eq!(
                restore_with_db("syntax", A, command),
                format!("agy --resume {A}"),
                "{command}"
            );
        }
    }
}
