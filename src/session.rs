//! Saved session format: the panes and folders restored on server startup.
//!
//! Each shipped format gets its own frozen struct in its own `vN` module.
//! Loading a file peeks at its `version`, deserializes into that version's
//! struct, then converts forward (`vN -> vN+1 -> ... -> current`) via `From`
//! impls, so an old file keeps loading even after the schema moves on.
//! `SavedSession` is always an alias for the current (latest) version.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

use crate::protocol::FolderInfo;
use crate::protocol::PaneInfo;

const CURRENT_VERSION: u32 = 1;

pub use v1::Session as SavedSession;

mod v1 {
    use super::FolderInfo;
    use super::PaneInfo;
    use serde::Deserialize;
    use serde::Serialize;

    pub const VERSION: u32 = 1;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Session {
        pub folders: Vec<FolderInfo>,
        pub panes: Vec<PaneInfo>,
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

    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&tagged)?)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)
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
        // Saved session is from this version of aterm. The conversion is a
        // no-op today, but becomes real once a v2 struct exists to convert into.
        #[allow(clippy::useless_conversion)]
        v1::VERSION => serde_json::from_slice::<v1::Session>(&bytes).map(Into::into),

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

    fn pane(archived: bool) -> PaneInfo {
        PaneInfo {
            id: 1,
            name: "p".into(),
            auto_named: true,
            command: "claude".into(),
            cwd: "/".into(),
            rows: 24,
            cols: 80,
            agent: Some("claude".into()),
            status: AgentState::Idle,
            status_since: 0,
            rule: None,
            folder: None,
            archived,
            agent_session: Some(
                "11111111-2222-4333-8444-555555555555"
                    .to_owned()
                    .try_into()
                    .unwrap(),
            ),
            agent_args: Some(vec!["--auto".into()]),
        }
    }

    #[test]
    fn session_round_trips_new_fields_and_old_files_load_without_them() {
        let dir = std::env::temp_dir().join(format!("aterm-session-test-{}", std::process::id()));
        let path = dir.join("session.json");

        save(vec![], vec![pane(true)], &path).unwrap();
        assert_eq!(load(&path).unwrap().panes, vec![pane(true)]);

        // A session saved by an older build has neither key.
        let mut old = serde_json::to_value(SavedSession {
            folders: vec![],
            panes: vec![pane(true)],
        })
        .unwrap();
        let old_pane = old["panes"][0].as_object_mut().unwrap();
        old_pane.remove("archived");
        old_pane.remove("agent_session");
        old_pane.remove("agent_args");
        std::fs::write(&path, old.to_string()).unwrap();
        let loaded = load(&path).unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!loaded.panes[0].archived);
        assert_eq!(loaded.panes[0].agent_session, None);
        assert_eq!(loaded.panes[0].agent_args, None);
    }

    #[test]
    fn legacy_claude_session_key_loads_as_agent_session() {
        let dir =
            std::env::temp_dir().join(format!("aterm-legacy-key-test-{}", std::process::id()));
        let path = dir.join("session.json");
        let mut file = serde_json::to_value(SavedSession {
            folders: vec![],
            panes: vec![pane(false)],
        })
        .unwrap();
        let old_pane = file["panes"][0].as_object_mut().unwrap();
        let id = old_pane.remove("agent_session").unwrap();
        old_pane.insert("claude_session".into(), id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, file.to_string()).unwrap();
        let loaded = load(&path);

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(loaded.unwrap().panes, vec![pane(false)]);
    }

    #[test]
    fn invalid_agent_session_drops_only_that_id() {
        let dir = std::env::temp_dir().join(format!("aterm-bad-id-test-{}", std::process::id()));
        let path = dir.join("session.json");
        let folder = FolderInfo {
            id: 7,
            name: "f".into(),
            collapsed: false,
        };
        let good = PaneInfo {
            id: 2,
            folder: Some(7),
            ..pane(false)
        };
        let mut file = serde_json::to_value(SavedSession {
            folders: vec![folder.clone()],
            panes: vec![pane(true), good.clone()],
        })
        .unwrap();
        file["panes"][0]["agent_session"] = "../../etc/passwd".into();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, file.to_string()).unwrap();
        let loaded = load(&path);

        std::fs::remove_dir_all(&dir).unwrap();
        let loaded = loaded.expect("one bad id must not fail the whole load");
        assert_eq!(loaded.folders, vec![folder]);
        assert_eq!(
            loaded.panes,
            vec![
                PaneInfo {
                    agent_session: None,
                    ..pane(true)
                },
                good
            ]
        );
    }
}
