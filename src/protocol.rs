//! Wire protocol: newline-delimited JSON over a Unix socket.
//!
//! Clients send [`Request`]s. The server answers each with a [`Response`]
//! carrying the same `id`, and pushes [`Event`]s to clients that called
//! `events.subscribe`.

use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::agent::SessionId;
use crate::detect::AgentState;

pub type PaneId = u32;
pub type FolderId = u32;
pub type ClientId = u64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub event: String,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Response(Response),
    Event(Event),
}

/// Lifecycle state of a pane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneState {
    /// Running pane showing live status.
    #[default]
    Active,

    /// Running pane acknowledged by the user; idle green dot muted until the
    /// agent starts working again.
    Seen,

    /// Stopped pane with its process and PTY dropped; metadata is preserved
    /// for one-keystroke resume.
    Archived,
}

/// Runtime facts about a pane, shared by the server and every client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneInfo {
    /// Unique for the server's lifetime; never reused.
    pub id: PaneId,

    /// Display name: chosen by the user, or derived automatically while
    /// `auto_named` is set.
    pub name: String,

    /// True while `name` tracks the pane's window title, agent or command;
    /// false once the user has named the pane.
    pub auto_named: bool,

    /// Command line the pane was started with, or `shell`.
    pub command: String,

    /// Working directory the pane was started in.
    pub cwd: String,

    /// Terminal height in rows.
    pub rows: u16,

    /// Terminal width in columns.
    pub cols: u16,

    /// Manifest id of the agent in the foreground, if one was identified.
    pub agent: Option<String>,

    /// What the agent is doing, or `Unknown` when no agent was identified.
    pub status: AgentState,

    /// When `status` (or `agent`) last changed, in Unix milliseconds.
    pub status_since: u64,

    /// Id of the detection rule that produced `status`, for debugging manifests.
    pub rule: Option<String>,

    /// Sidebar folder holding the pane, or `None` at the top level.
    #[serde(default)]
    pub folder: Option<FolderId>,

    /// Lifecycle state: live (`active`), live-acknowledged (`seen`), or stopped (`archived`).
    #[serde(default)]
    pub state: PaneState,

    /// Agent conversation last seen running in the pane, resumed on restore
    /// so panes sharing a directory each get their own back.
    #[serde(
        default,
        alias = "claude_session",
        deserialize_with = "lenient_session",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_session: Option<SessionId>,

    /// Arguments the agent in `agent_session` was launched with, replayed on
    /// restore, for agents that report them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_args: Option<Vec<String>>,

    /// Command that resuming an archived pane will run, computed by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
}

/// Drops a non-UUID saved id so one corrupt entry does not fail the whole load.
pub(crate) fn lenient_session<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SessionId>, D::Error> {
    let Some(raw) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let id = serde_json::from_value(raw.clone());
    if id.is_err() {
        eprintln!("aterm: ignoring invalid saved agent_session {raw}");
    }
    Ok(id.ok())
}

/// A named sidebar folder grouping panes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderInfo {
    /// Unique for the server's lifetime; never reused.
    pub id: FolderId,

    /// Display name, never blank.
    pub name: String,

    /// Whether the folder's panes are hidden in the sidebar.
    #[serde(default)]
    pub collapsed: bool,
}

/// An attached TUI client reporting its focused pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// Unique for the server's lifetime; never reused.
    pub id: ClientId,

    /// Controlling terminal device path, if stdin is a TTY.
    pub tty: Option<String>,

    /// Pane currently focused by this client, or `None` when no pane exists.
    pub pane: Option<PaneId>,
}

/// Milliseconds since the Unix epoch, saturating at zero for pre-epoch clocks.
pub fn unix_millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// RPC method names, called by clients and matched on by the server's dispatch.
pub mod methods {
    // Event actions.
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";

    // Server actions.
    pub const SERVER_PING: &str = "server.ping";
    pub const SERVER_STOP: &str = "server.stop";

    // Agent actions.
    pub const AGENT_WAIT: &str = "agent.wait";

    // Pane actions.
    pub const PANE_CREATE: &str = "pane.create";
    pub const PANE_LIST: &str = "pane.list";
    pub const PANE_GET: &str = "pane.get";
    pub const PANE_READ: &str = "pane.read";
    pub const PANE_SEND_TEXT: &str = "pane.send_text";
    pub const PANE_PASTE: &str = "pane.paste";
    pub const PANE_SEND_KEYS: &str = "pane.send_keys";
    pub const PANE_RESIZE: &str = "pane.resize";
    pub const PANE_RENAME: &str = "pane.rename";
    pub const PANE_SET_SEEN: &str = "pane.set_seen";
    pub const PANE_ARCHIVE: &str = "pane.archive";
    pub const PANE_UNARCHIVE: &str = "pane.unarchive";
    pub const PANE_MOVE: &str = "pane.move";
    pub const PANE_FOCUS: &str = "pane.focus";
    pub const PANE_CLOSE: &str = "pane.close";

    // Folder actions.
    pub const FOLDER_LIST: &str = "folder.list";
    pub const FOLDER_CREATE: &str = "folder.create";
    pub const FOLDER_RENAME: &str = "folder.rename";
    pub const FOLDER_SET_COLLAPSED: &str = "folder.set_collapsed";
    pub const FOLDER_MOVE: &str = "folder.move";
    pub const FOLDER_DELETE: &str = "folder.delete";

    // Client actions.
    pub const CLIENT_SET_FOCUS: &str = "client.set_focus";
    pub const CLIENT_LIST: &str = "client.list";
}

/// Request param shapes, shared by clients (which build and serialize them)
/// and the server's dispatch (which deserializes them), so the two sides
/// can't drift apart on field names or shapes.
pub mod params {
    use serde::Deserialize;
    use serde::Serialize;

    use super::FolderId;
    use super::PaneId;
    use crate::detect::AgentState;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct PaneParams {
        pub pane: PaneId,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct CreatePaneParams {
        pub command: Option<String>,
        pub cwd: Option<String>,
        pub name: Option<String>,
        pub rows: Option<u16>,
        pub cols: Option<u16>,
        pub folder: Option<FolderId>,
    }

    #[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum ReadFormat {
        #[default]
        Text,
        Ansi,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ReadParams {
        pub pane: PaneId,
        #[serde(default)]
        pub format: ReadFormat,
        pub lines: Option<usize>,
        #[serde(default)]
        pub scrollback: usize,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SendTextParams {
        pub pane: PaneId,
        pub text: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SendKeysParams {
        pub pane: PaneId,
        pub keys: Vec<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ResizeParams {
        pub pane: PaneId,
        pub rows: u16,
        pub cols: u16,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RenamePaneParams {
        pub pane: PaneId,
        pub name: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SetSeenParams {
        pub pane: PaneId,
        pub seen: bool,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct UnarchivePaneParams {
        pub pane: PaneId,
        #[serde(default)]
        pub shell: bool,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct MovePaneParams {
        pub pane: PaneId,
        pub index: usize,

        /// Absent keeps the pane in its group; `null` is the top level.
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        pub folder: Option<Option<FolderId>>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct FolderParams {
        pub folder: FolderId,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct FolderNameParams {
        pub name: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RenameFolderParams {
        pub folder: FolderId,
        pub name: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SetFolderCollapsedParams {
        pub folder: FolderId,
        pub collapsed: bool,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct MoveFolderParams {
        pub folder: FolderId,
        pub delta: i32,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct WaitParams {
        pub pane: PaneId,
        pub status: AgentState,
        pub timeout_ms: Option<u64>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ClientFocusParams {
        pub tty: Option<String>,
        pub pane: Option<PaneId>,
    }

    /// Wraps a field that is present, even as `null`, in `Some`, so that with
    /// `#[serde(default)]` an absent field is told apart from a `null` one.
    fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: Deserialize<'de>,
    {
        T::deserialize(deserializer).map(Some)
    }
}

pub mod events {
    pub const PANE_CREATED: &str = "pane.created";
    pub const PANE_UPDATED: &str = "pane.updated";
    pub const PANE_MOVED: &str = "pane.moved";
    pub const PANE_FOCUSED: &str = "pane.focused";
    pub const PANE_OUTPUT_CHANGED: &str = "pane.output_changed";
    pub const PANE_AGENT_STATUS_CHANGED: &str = "pane.agent_status_changed";
    pub const PANE_EXITED: &str = "pane.exited";
    pub const PANE_CLOSED: &str = "pane.closed";
    pub const FOLDER_CREATED: &str = "folder.created";
    pub const FOLDER_UPDATED: &str = "folder.updated";
    pub const FOLDER_MOVED: &str = "folder.moved";
    pub const FOLDER_DELETED: &str = "folder.deleted";
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn server_messages_round_trip() {
        let response = ServerMessage::Response(Response {
            id: 7,
            result: Some(json!({"ok": true})),
            error: None,
        });
        let event = ServerMessage::Event(Event {
            event: events::PANE_CLOSED.into(),
            data: json!({"pane": 3}),
        });

        let response_line = serde_json::to_string(&response).unwrap();
        let event_line = serde_json::to_string(&event).unwrap();

        assert!(matches!(
            serde_json::from_str(&response_line).unwrap(),
            ServerMessage::Response(Response { id: 7, .. })
        ));
        assert!(matches!(
            serde_json::from_str(&event_line).unwrap(),
            ServerMessage::Event(Event { ref event, .. }) if event == events::PANE_CLOSED
        ));
    }

    #[test]
    fn error_response_has_no_result() {
        let line = r#"{"id":1,"error":"no such pane"}"#;
        let ServerMessage::Response(response) = serde_json::from_str(line).unwrap() else {
            panic!("expected response");
        };
        assert_eq!(response.error.as_deref(), Some("no such pane"));
        assert!(response.result.is_none());
    }
}
