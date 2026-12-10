//! Agents whose conversations aterm can resume after a server restart.

use std::fmt;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

use crate::agy;
use crate::claude;
use crate::detect::AgentState;
use crate::opencode;
use crate::paths;

/// Result of querying a running agent for its active conversation.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum LiveSession {
    /// The agent is showing this conversation.
    Active(SessionId),

    /// The agent explicitly reported it is not showing a conversation.
    None,

    /// The agent does not report a live session, or its record is absent.
    #[default]
    Unknown,
}

/// An agent conversation id: a UUID (Claude, agy) or an OpenCode id starting
/// with `ses` followed by ASCII alphanumerics, `_`, or `-` (for example
/// `ses_da31779aeffeoahL7CeyadTFj8` or a custom `ses_myfeature`). Both are
/// safe to put on a shell command line and in a file name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl TryFrom<String> for SessionId {
    type Error = String;

    fn try_from(id: String) -> Result<Self, String> {
        if is_uuid(&id) || is_opencode_id(&id) {
            Ok(Self(id))
        } else {
            Err(format!("not a session id: {id:?}"))
        }
    }
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn is_opencode_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(rest) = bytes.strip_prefix(b"ses") else {
        return false;
    };
    !rest.is_empty()
        && bytes.len() <= 128
        && rest
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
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

/// An agent that keeps per-conversation state aterm can resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumableAgent {
    Claude,
    Agy,
    OpenCode,
}

/// One consistent snapshot of live metadata queried from a resumable agent.
#[derive(Debug, Default)]
pub struct LiveObservation {
    pub session: LiveSession,
    pub title: Option<String>,
    pub args: Option<Vec<String>>,
    pub status: Option<AgentState>,
    /// Whether `session` reflects a fresh lookup (as opposed to keeping a
    /// previously confirmed session without re-querying).
    pub refreshed: bool,
}

impl ResumableAgent {
    /// The resumable agent behind a detection manifest id, if any.
    pub fn from_manifest_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "agy" => Some(Self::Agy),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    /// Reads one consistent snapshot of live metadata for the agent among
    /// `pids`. For OpenCode this reads the plugin sidecar once; for Claude and
    /// `agy` it queries the session only when `lookup_session` is true.
    pub fn observe(
        self,
        pids: &[i32],
        lookup_session: bool,
        known_session: Option<&SessionId>,
    ) -> LiveObservation {
        match self {
            Self::Claude => {
                if !lookup_session {
                    return LiveObservation::default();
                }
                let session = claude::live_session(&claude::config_dir(), pids)
                    .map_or(LiveSession::Unknown, LiveSession::Active);
                LiveObservation {
                    session,
                    refreshed: true,
                    ..LiveObservation::default()
                }
            }
            Self::Agy => {
                let data_dir = agy::data_dir();
                let (session, refreshed) = if lookup_session {
                    (
                        agy::live_session(&data_dir, pids)
                            .map_or(LiveSession::Unknown, LiveSession::Active),
                        true,
                    )
                } else {
                    (LiveSession::Unknown, false)
                };
                let active = if refreshed {
                    match &session {
                        LiveSession::Active(id) => Some(id),
                        LiveSession::None | LiveSession::Unknown => None,
                    }
                } else {
                    known_session
                };
                let title = active.and_then(|id| agy::conversation_title(&data_dir, id));
                LiveObservation {
                    session,
                    title,
                    refreshed,
                    ..LiveObservation::default()
                }
            }
            Self::OpenCode => {
                let Some(obs) = opencode::observe(&paths::opencode_registry_dir(), pids) else {
                    return LiveObservation {
                        refreshed: true,
                        ..LiveObservation::default()
                    };
                };
                LiveObservation {
                    session: obs.session,
                    title: obs.title,
                    args: obs.args,
                    status: obs.status,
                    refreshed: true,
                }
            }
        }
    }

    /// Command that brings back a pane's own conversation.
    ///
    /// `pane_command` is how the pane was launched and `launch_args` the
    /// sanitized flags reported by [`Self::observe`]; `agy` and `opencode`
    /// keep their flags.
    pub fn restore_command(
        self,
        session: Option<&SessionId>,
        pane_command: &str,
        launch_args: Option<&[String]>,
        pane_cwd: &Path,
    ) -> String {
        match self {
            Self::Claude => claude::restore_command(&claude::config_dir(), session),
            Self::Agy => agy::restore_command(&agy::data_dir(), session, pane_command),
            Self::OpenCode => {
                opencode::restore_command(session, pane_command, launch_args, pane_cwd)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "11111111-2222-4333-8444-555555555555";
    const OPENCODE: &str = "ses_da31779aeffeoahL7CeyadTFj8";

    #[test]
    fn session_id_must_be_a_uuid_or_an_opencode_id() {
        for good in [A, OPENCODE, "ses_myfeature", "ses_review-1"] {
            assert_eq!(
                SessionId::try_from(good.to_owned()).unwrap().to_string(),
                good
            );
        }
        let overlong = format!("ses_{}", "a".repeat(125));
        for bad in [
            "",
            "latest",
            "ses",
            &A[1..],
            &format!("{A}; rm -rf ~"),
            &A.replace('-', "x"),
            &format!("{OPENCODE}; rm -rf ~"),
            "ses_da31779aeffeoahL7Cey/../../x",
            "ses_da31779aeffeoahL7Cey$(id)xx",
            "ses_aaaaaaaaaaébbbbbbbbbbbbbb",
            "xxx_da31779aeffeoahL7CeyadTFj8",
            &overlong,
        ] {
            assert!(SessionId::try_from(bad.to_owned()).is_err(), "{bad:?}");
        }
    }
}
