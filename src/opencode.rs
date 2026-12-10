//! OpenCode sessions: reading the TUI plugin registry, pruning stale entries,
//! filtering non-TUI subcommands, and resuming conversations.

use std::ffi::OsStr;
use std::path::Path;

use serde::Deserialize;

use crate::agent::LiveSession;
use crate::agent::SessionId;
use crate::detect::AgentState;

/// What the `aterm-session` plugin publishes for one OpenCode TUI.
#[derive(Deserialize)]
struct Entry {
    /// `None` on the start screen, before any session exists. Parsed as a raw
    /// string so an unexpected id never discards `status` or `title`.
    #[serde(rename = "sessionId")]
    session_id: Option<String>,

    /// `None` until OpenCode has titled the session.
    #[serde(default)]
    title: Option<String>,

    /// Agent state reported by the TUI (`working`, `blocked`, `idle`).
    #[serde(default)]
    status: Option<String>,
}

/// One atomic observation read from a running OpenCode TUI's plugin record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub session: LiveSession,
    pub title: Option<String>,
    pub status: Option<AgentState>,
}

/// Reads one consistent observation from the first matching OpenCode TUI among
/// `pids`. Returns `None` when no plugin record exists.
pub fn observe(registry: &Path, pids: &[i32]) -> Option<Observation> {
    let entry = entry(registry, pids)?;
    let session = match entry.session_id {
        Some(raw) => SessionId::try_from(raw).map_or(LiveSession::Unknown, LiveSession::Active),
        None => LiveSession::None,
    };
    let title = match &session {
        LiveSession::Active(_) => entry.title,
        LiveSession::None | LiveSession::Unknown => None,
    };
    let status = match entry.status.as_deref() {
        Some("working") => Some(AgentState::Working),
        Some("blocked") => Some(AgentState::Blocked),
        Some("idle") => Some(AgentState::Idle),
        _ => None,
    };
    Some(Observation {
        session,
        title,
        status,
    })
}

fn entry(registry: &Path, pids: &[i32]) -> Option<Entry> {
    pids.iter().find_map(|pid| {
        let path = registry.join(format!("{pid}.json"));
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    })
}

/// Removes registry files whose OpenCode process is no longer alive.
pub fn prune_stale_entries(registry: &Path) {
    let Ok(entries) = std::fs::read_dir(registry) else {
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

const GLOBAL_BOOL_FLAGS: [&str; 12] = [
    "standalone",
    "no-standalone",
    "auto",
    "no-auto",
    "print-logs",
    "no-print-logs",
    "wizard",
    "no-wizard",
    "yolo",
    "no-yolo",
    "dangerously-skip-permissions",
    "no-dangerously-skip-permissions",
];

const GLOBAL_VALUE_FLAGS: [&str; 3] = ["server", "log-level", "completions"];

const BOOL_VALUES: [&str; 10] = [
    "true", "false", "yes", "no", "on", "off", "1", "0", "y", "n",
];

const SUBCOMMANDS: [&str; 20] = [
    "upgrade",
    "update",
    "uninstall",
    "acp",
    "api",
    "debug",
    "auth",
    "login",
    "mcp",
    "plugin",
    "models",
    "stats",
    "mini",
    "run",
    "session",
    "service",
    "reload",
    "machine",
    "pair",
    "serve",
];

fn is_bool_value(token: &str) -> bool {
    BOOL_VALUES
        .iter()
        .any(|value| token.eq_ignore_ascii_case(value))
}

/// Whether `tokens` (arguments after the `opencode` executable) invoke a
/// non-TUI subcommand such as `serve` or `run`.
///
/// Only known non-prompt flags are skipped before checking `SUBCOMMANDS`,
/// because `ps` flattens argv on whitespace and scanning past `--prompt`
/// could misread prompt words as subcommands.
pub fn is_subcommand_after_global_flags(tokens: &[&str]) -> bool {
    let mut iter = tokens.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            return false;
        }
        let Some(name) = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .map(|n| n.split_once('=').map_or(n, |(n, _)| n))
        else {
            return SUBCOMMANDS.contains(&arg);
        };
        let has_value = arg.contains('=');
        if GLOBAL_BOOL_FLAGS.contains(&name) {
            if !has_value && iter.peek().is_some_and(|next| is_bool_value(next)) {
                iter.next();
            }
            continue;
        }
        if GLOBAL_VALUE_FLAGS.contains(&name) {
            if !has_value {
                iter.next();
            }
            continue;
        }
        return false;
    }
    false
}

/// Command that brings back an OpenCode pane's own session.
pub fn restore_command(session: Option<&SessionId>) -> String {
    match session {
        Some(id) => format!("opencode -s {id}"),
        None => "opencode".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "ses_da31779aeffeoahL7CeyadTFj8";
    const B: &str = "ses_da30ce44cffezATEb5Fpkk7aJl";

    fn id(id: &str) -> SessionId {
        SessionId::try_from(id.to_owned()).unwrap()
    }

    fn registry(test: &str, entries: &[(i32, &str)]) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aterm-opencode-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (pid, json) in entries {
            std::fs::write(dir.join(format!("{pid}.json")), json).unwrap();
        }
        dir
    }

    #[test]
    fn observe_reads_session_title_and_status() {
        let dir = registry(
            "live",
            &[
                (
                    10,
                    &format!(r#"{{"sessionId":"{A}","title":"Fix bug","status":"working"}}"#),
                ),
                (
                    11,
                    &format!(r#"{{"sessionId":"{B}","title":null,"status":"blocked"}}"#),
                ),
                (12, r#"{"sessionId":null,"title":"Stale","status":"idle"}"#),
            ],
        );

        let obs_a = observe(&dir, &[1, 10, 2]).unwrap();
        assert_eq!(obs_a.session, LiveSession::Active(id(A)));
        assert_eq!(obs_a.title.as_deref(), Some("Fix bug"));
        assert_eq!(obs_a.status, Some(AgentState::Working));

        let obs_b = observe(&dir, &[11]).unwrap();
        assert_eq!(obs_b.session, LiveSession::Active(id(B)));
        assert_eq!(obs_b.status, Some(AgentState::Blocked));

        let obs_home = observe(&dir, &[12]).unwrap();
        assert_eq!(obs_home.session, LiveSession::None);
        assert_eq!(obs_home.title, None);
        assert_eq!(obs_home.status, Some(AgentState::Idle));

        assert_eq!(observe(&dir, &[99]), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn observe_ignores_invalid_id_without_dropping_status() {
        let dir = registry(
            "invalid",
            &[(
                10,
                r#"{"sessionId":"../../x","title":"Ignored","status":"working"}"#,
            )],
        );

        let obs = observe(&dir, &[10]).unwrap();
        assert_eq!(obs.session, LiveSession::Unknown);
        assert_eq!(obs.title, None);
        assert_eq!(obs.status, Some(AgentState::Working));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prune_stale_entries_drops_dead_pids_only() {
        let live_pid = std::process::id() as i32;
        let dead_pid = i32::MAX;
        let dir = registry(
            "prune",
            &[
                (live_pid, r#"{"sessionId":null,"title":null}"#),
                (dead_pid, r#"{"sessionId":null,"title":null}"#),
            ],
        );
        let tmp_file = dir.join(format!("{dead_pid}.json.tmp"));
        std::fs::write(&tmp_file, "{}").unwrap();

        prune_stale_entries(&dir);

        assert!(dir.join(format!("{live_pid}.json")).exists());
        assert!(!dir.join(format!("{dead_pid}.json")).exists());
        assert!(tmp_file.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn subcommand_after_global_flags_detects_non_tui_invocations() {
        assert!(is_subcommand_after_global_flags(&[
            "serve", "--port", "49500"
        ]));
        assert!(is_subcommand_after_global_flags(&[
            "--print-logs",
            "false",
            "serve"
        ]));
        assert!(is_subcommand_after_global_flags(&[
            "--standalone",
            "run",
            "hello"
        ]));
        assert!(is_subcommand_after_global_flags(&[
            "--server",
            "http://127.0.0.1:4096",
            "run",
            "hello"
        ]));
        assert!(is_subcommand_after_global_flags(&["login"]));
        assert!(!is_subcommand_after_global_flags(&[
            "--prompt", "please", "run", "tests"
        ]));
        assert!(!is_subcommand_after_global_flags(&[
            "--standalone",
            "--auto"
        ]));
    }

    #[test]
    fn restore_resumes_own_session_without_continue() {
        assert_eq!(restore_command(Some(&id(A))), format!("opencode -s {A}"));
        assert_eq!(restore_command(None), "opencode");
    }
}
