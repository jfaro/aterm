//! Saved session format: the panes and folders restored on server startup.
//!
//! Each shipped format gets its own frozen struct in its own `vN` module.
//! Loading a file peeks at its `version`, deserializes into that version's
//! struct, then converts forward (`vN -> vN+1 -> ... -> current`) via `From`
//! impls, so an old file keeps loading even after the schema moves on.
//! `SavedSession` is always an alias for the current (latest) version.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde::Serialize;

use crate::protocol::FolderInfo;
use crate::protocol::PaneInfo;

const CURRENT_VERSION: u32 = v2::VERSION;

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

pub use v2::Session as SavedSession;

mod v1 {
    use serde::Deserialize;
    use serde::Serialize;

    use crate::agent::SessionId;
    use crate::detect::AgentState;
    use crate::protocol::FolderId;
    use crate::protocol::FolderInfo;
    use crate::protocol::PaneId;
    use crate::protocol::lenient_session;

    pub const VERSION: u32 = 1;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct PaneInfo {
        pub id: PaneId,
        pub name: String,
        pub auto_named: bool,
        pub command: String,
        pub cwd: String,
        pub rows: u16,
        pub cols: u16,
        pub agent: Option<String>,
        pub status: AgentState,
        pub status_since: u64,
        pub rule: Option<String>,
        #[serde(default)]
        pub folder: Option<FolderId>,
        #[serde(default)]
        pub archived: bool,
        #[serde(
            default,
            alias = "claude_session",
            deserialize_with = "lenient_session",
            skip_serializing_if = "Option::is_none"
        )]
        pub agent_session: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent_args: Option<Vec<String>>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Session {
        pub folders: Vec<FolderInfo>,
        pub panes: Vec<PaneInfo>,
    }
}

mod v2 {
    use serde::Deserialize;
    use serde::Serialize;

    use super::FolderInfo;
    use super::PaneInfo;
    use super::v1;
    use crate::protocol::PaneState;

    pub const VERSION: u32 = 2;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Session {
        pub folders: Vec<FolderInfo>,
        pub panes: Vec<PaneInfo>,
    }

    impl From<v1::PaneInfo> for PaneInfo {
        fn from(old: v1::PaneInfo) -> Self {
            Self {
                id: old.id,
                name: old.name,
                auto_named: old.auto_named,
                command: old.command,
                cwd: old.cwd,
                rows: old.rows,
                cols: old.cols,
                agent: old.agent,
                status: old.status,
                status_since: old.status_since,
                rule: old.rule,
                folder: old.folder,
                state: if old.archived {
                    PaneState::Seen
                } else {
                    PaneState::Active
                },
                agent_session: old.agent_session,
                agent_args: old.agent_args,
                resume_command: None,
            }
        }
    }

    impl From<v1::Session> for Session {
        fn from(old: v1::Session) -> Self {
            Self {
                folders: old.folders,
                panes: old.panes.into_iter().map(Into::into).collect(),
            }
        }
    }
}

/// Just enough of the file to read `version` before picking which struct to
/// deserialize the rest into. Unrecognized fields are ignored, as always.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default = "default_version")]
    version: u32,
}

/// Files saved before `version` existed are from the first shipped format.
fn default_version() -> u32 {
    v1::VERSION
}

/// Writes `session` to `path` atomically: a reader never sees a half-written file.
pub fn save(folders: Vec<FolderInfo>, panes: Vec<PaneInfo>, path: &Path) -> std::io::Result<()> {
    #[derive(Serialize)]
    struct Tagged<'a> {
        version: u32,
        #[serde(flatten)]
        session: &'a SavedSession,
    }

    let session = SavedSession { folders, panes };

    let tagged = Tagged {
        version: CURRENT_VERSION,
        session: &session,
    };

    if let Some(dir) = path.parent() {
        crate::paths::ensure_private_dir(dir)?;
    }

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session.json");
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    let result = (|| {
        std::fs::write(&tmp, serde_json::to_vec_pretty(&tagged)?)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Read and migrate a saved session from `path`.
///
/// Returns `None` for a missing file, a file from a newer, unsupported version,
/// or any I/O or parse error. The caller always falls back to an empty session.
pub fn load(path: &Path) -> Option<SavedSession> {
    // Check for a saved session.
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            eprintln!("failed to read {}: {err}", path.display());
            return None;
        }
    };

    // Parse the session envelope to read the session version.
    let envelope: Envelope = match serde_json::from_slice(&bytes) {
        Ok(envelope) => envelope,
        Err(err) => {
            eprintln!("failed to parse {}: {err}", path.display());
            return None;
        }
    };

    // Parse the session data using the recorded version.
    let session = match envelope.version {
        v1::VERSION => serde_json::from_slice::<v1::Session>(&bytes).map(Into::into),
        v2::VERSION => serde_json::from_slice::<v2::Session>(&bytes),

        // Saved session is from a newer version of aterm.
        v if v > CURRENT_VERSION => {
            let path = path.display();
            eprintln!("{path} is from a newer version of aterm (format {v})");
            return None;
        }

        // Saved session is from an old version of aterm.
        v => {
            let path = path.display();
            eprintln!("{path} has an unrecognized session format ({v})");
            return None;
        }
    };

    match session {
        Ok(session) => Some(session),
        Err(err) => {
            eprintln!("failed to load {}: {err}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::AgentState;
    use crate::protocol::PaneState;

    fn pane(state: PaneState) -> PaneInfo {
        PaneInfo {
            id: 1,
            name: "Fix auth".into(),
            auto_named: true,
            command: "opencode --auto".into(),
            cwd: "/work/aterm".into(),
            rows: 24,
            cols: 80,
            agent: Some("opencode".into()),
            status: if state == PaneState::Archived {
                AgentState::Unknown
            } else {
                AgentState::Idle
            },
            status_since: 0,
            rule: None,
            folder: Some(7),
            state,
            agent_session: Some(
                "ses_da31779aeffeoahL7CeyadTFj8"
                    .to_owned()
                    .try_into()
                    .unwrap(),
            ),
            agent_args: Some(vec!["--auto".into()]),
            resume_command: None,
        }
    }

    fn temp_path(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("aterm-session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.json");
        (dir, path)
    }

    #[test]
    fn v1_session_migrates_archived_flag_to_seen_and_active() {
        let (dir, path) = temp_path("v1-migrate");
        let v1_json = serde_json::json!({
            "version": 1,
            "folders": [{ "id": 1, "name": "work", "collapsed": false }],
            "panes": [
                {
                    "id": 1,
                    "name": "seen-pane",
                    "auto_named": false,
                    "command": "claude",
                    "cwd": "/repo",
                    "rows": 24,
                    "cols": 80,
                    "agent": "claude",
                    "status": "idle",
                    "status_since": 100,
                    "rule": null,
                    "folder": 1,
                    "archived": true,
                    "agent_session": "11111111-2222-4333-8444-555555555555",
                    "agent_args": ["--auto"]
                },
                {
                    "id": 2,
                    "name": "active-explicit",
                    "auto_named": true,
                    "command": "shell",
                    "cwd": "/repo",
                    "rows": 24,
                    "cols": 80,
                    "agent": null,
                    "status": "unknown",
                    "status_since": 0,
                    "rule": null,
                    "folder": null,
                    "archived": false
                },
                {
                    "id": 3,
                    "name": "active-omitted",
                    "auto_named": true,
                    "command": "shell",
                    "cwd": "/repo",
                    "rows": 24,
                    "cols": 80,
                    "agent": null,
                    "status": "unknown",
                    "status_since": 0,
                    "rule": null,
                    "folder": null
                }
            ]
        });
        std::fs::write(&path, v1_json.to_string()).unwrap();

        let loaded = load(&path).expect("v1 session should migrate");
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(loaded.panes.len(), 3);
        assert_eq!(loaded.panes[0].state, PaneState::Seen);
        assert_eq!(loaded.panes[1].state, PaneState::Active);
        assert_eq!(loaded.panes[2].state, PaneState::Active);
    }

    #[test]
    fn v2_session_round_trips_active_seen_and_archived_panes() {
        let (dir, path) = temp_path("v2-roundtrip");
        let folder = FolderInfo {
            id: 7,
            name: "work".into(),
            collapsed: true,
        };
        let panes = vec![
            PaneInfo {
                id: 1,
                ..pane(PaneState::Active)
            },
            PaneInfo {
                id: 2,
                name: "Reviewed".into(),
                auto_named: false,
                ..pane(PaneState::Seen)
            },
            PaneInfo {
                id: 3,
                name: "Paused task".into(),
                auto_named: true,
                cwd: "/work/other".into(),
                ..pane(PaneState::Archived)
            },
        ];

        save(vec![folder.clone()], panes.clone(), &path).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let loaded = load(&path).expect("v2 session should load");
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(raw["version"], 2);
        assert_eq!(loaded.folders, vec![folder]);
        assert_eq!(loaded.panes, panes);
    }

    #[test]
    fn legacy_claude_session_key_loads_as_agent_session() {
        let (dir, path) = temp_path("legacy-key");
        let v1_json = serde_json::json!({
            "folders": [],
            "panes": [{
                "id": 1,
                "name": "p",
                "auto_named": true,
                "command": "claude",
                "cwd": "/",
                "rows": 24,
                "cols": 80,
                "agent": "claude",
                "status": "idle",
                "status_since": 0,
                "rule": null,
                "folder": null,
                "archived": false,
                "claude_session": "11111111-2222-4333-8444-555555555555"
            }]
        });
        std::fs::write(&path, v1_json.to_string()).unwrap();

        let loaded = load(&path).expect("legacy v1 file should load");
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(loaded.panes[0].state, PaneState::Active);
        assert_eq!(
            loaded.panes[0]
                .agent_session
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("11111111-2222-4333-8444-555555555555")
        );
    }

    #[test]
    fn invalid_agent_session_on_archived_pane_drops_only_that_id() {
        let (dir, path) = temp_path("bad-id");
        let folder = FolderInfo {
            id: 7,
            name: "f".into(),
            collapsed: false,
        };
        let archived = pane(PaneState::Archived);
        let good = PaneInfo {
            id: 2,
            ..pane(PaneState::Active)
        };
        save(
            vec![folder.clone()],
            vec![archived.clone(), good.clone()],
            &path,
        )
        .unwrap();
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["panes"][0]["agent_session"] = "../../etc/passwd".into();
        std::fs::write(&path, raw.to_string()).unwrap();

        let loaded = load(&path);
        std::fs::remove_dir_all(&dir).unwrap();

        let loaded = loaded.expect("one bad id must not fail the whole load");
        assert_eq!(loaded.folders, vec![folder]);
        assert_eq!(
            loaded.panes,
            vec![
                PaneInfo {
                    agent_session: None,
                    ..archived
                },
                good
            ]
        );
    }
}
