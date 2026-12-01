//! Claude Code conversations: which one a pane is running, and how to resume it.
//!
//! Claude Code keeps a registry entry per live process at
//! `<config>/sessions/<pid>.json` whose `sessionId` follows `/clear`, `/resume`
//! and forks, and stores each conversation at
//! `<config>/projects/<encoded cwd>/<session id>.jsonl`.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

/// A Claude Code conversation id. Always a UUID, so it is safe to put on a
/// shell command line and in a file name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl TryFrom<String> for SessionId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, String> {
        let is_uuid = id.len() == 36
            && id.char_indices().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => c == '-',
                _ => c.is_ascii_hexdigit(),
            });
        if is_uuid {
            Ok(Self(id))
        } else {
            Err(format!("not a Claude session id: {id:?}"))
        }
    }
}

impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Claude Code's config directory: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn config_dir() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => std::env::var_os("HOME")
            .map_or_else(|| PathBuf::from("/"), PathBuf::from)
            .join(".claude"),
    }
}

/// The conversation the Claude process among `pids` is running right now,
/// read from its registry entry. `None` when no such entry exists, e.g. for
/// Claude Code versions without the registry.
pub fn live_session(config: &Path, pids: &[i32]) -> Option<SessionId> {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "sessionId")]
        session_id: SessionId,
    }

    pids.iter().find_map(|pid| {
        let path = config.join("sessions").join(format!("{pid}.json"));
        let entry: Entry = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        Some(entry.session_id)
    })
}

/// Command that brings back a Claude pane's own conversation.
///
/// - Known id with a transcript: `--resume` it, keeping the same id.
/// - Known id without one (never prompted): plain `claude`, since `--resume`
///   would exit with "No conversation found" and close the pane.
/// - Unknown id (session saved before ids were tracked, or no registry):
///   `--continue`, the most recent conversation in the directory.
pub fn restore_command(config: &Path, session: Option<&SessionId>) -> String {
    let Some(id) = session else {
        return "claude --continue".to_owned();
    };
    let transcript = format!("{id}.jsonl");
    let has_transcript = std::fs::read_dir(config.join("projects")).is_ok_and(|projects| {
        projects
            .flatten()
            .any(|project| project.path().join(&transcript).is_file())
    });
    if has_transcript {
        format!("claude --resume {id}")
    } else {
        "claude".to_owned()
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

    fn temp_config(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aterm-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        std::fs::create_dir_all(dir.join("projects/-work-repo")).unwrap();
        dir
    }

    #[test]
    fn session_id_must_be_a_uuid() {
        assert_eq!(id(A).to_string(), A);
        for bad in [
            "",
            "latest",
            &A[1..],
            &format!("{A}; rm -rf ~"),
            &A.replace('-', "x"),
        ] {
            assert!(SessionId::try_from(bad.to_owned()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn live_session_reads_only_the_panes_own_processes() {
        let config = temp_config("live-session");
        std::fs::write(
            config.join("sessions/200.json"),
            format!(r#"{{"sessionId":"{A}"}}"#),
        )
        .unwrap();
        std::fs::write(
            config.join("sessions/300.json"),
            format!(r#"{{"sessionId":"{B}"}}"#),
        )
        .unwrap();

        assert_eq!(live_session(&config, &[100, 200]), Some(id(A)));
        assert_eq!(live_session(&config, &[300]), Some(id(B)));
        assert_eq!(live_session(&config, &[100]), None);
        std::fs::remove_dir_all(&config).unwrap();
    }

    #[test]
    fn restore_resumes_each_panes_own_conversation() {
        let config = temp_config("restore");
        for session in [A, B] {
            std::fs::write(
                config.join(format!("projects/-work-repo/{session}.jsonl")),
                "",
            )
            .unwrap();
        }
        let never_prompted = id("00000000-0000-4000-8000-000000000000");

        assert_eq!(
            restore_command(&config, Some(&id(A))),
            format!("claude --resume {A}")
        );
        assert_eq!(
            restore_command(&config, Some(&id(B))),
            format!("claude --resume {B}")
        );
        assert_eq!(restore_command(&config, Some(&never_prompted)), "claude");
        assert_eq!(restore_command(&config, None), "claude --continue");
        std::fs::remove_dir_all(&config).unwrap();
    }
}
