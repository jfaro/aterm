//! Agents whose conversations aterm can resume after a server restart.

use std::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::agy;
use crate::claude;
use crate::detect::AgentState;
use crate::opencode;
use crate::paths;

/// Result of querying a running agent for its active conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveSession {
    /// The agent is showing this conversation.
    Active(SessionId),

    /// The agent explicitly reported it is not showing a conversation.
    None,

    /// The agent does not report a live session, or its record is absent.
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

    /// Whether querying [`Self::live_session`] is cheap enough to run on every
    /// output tick rather than only on forced ticks, so route changes like
    /// `/new` are noticed immediately.
    pub fn fast_live_session(self) -> bool {
        matches!(self, Self::OpenCode)
    }

    /// The conversation the agent process among `pids` is running right now.
    pub fn live_session(self, pids: &[i32]) -> LiveSession {
        match self {
            Self::Claude => claude::live_session(&claude::config_dir(), pids)
                .map_or(LiveSession::Unknown, LiveSession::Active),
            Self::Agy => agy::live_session(&agy::data_dir(), pids)
                .map_or(LiveSession::Unknown, LiveSession::Active),
            Self::OpenCode => opencode::live_session(&paths::opencode_registry_dir(), pids),
        }
    }

    /// The agent status reported directly by the process among `pids`, when
    /// available, supplementing screen-based manifest rules.
    pub fn live_status(self, pids: &[i32]) -> Option<AgentState> {
        match self {
            Self::Claude | Self::Agy => None,
            Self::OpenCode => opencode::live_status(&paths::opencode_registry_dir(), pids),
        }
    }

    /// The title of `session`, which the agent process among `pids` is
    /// running, for agents that keep it out of the window title. Claude sets
    /// the window title itself, so this is `None`.
    pub fn conversation_title(self, pids: &[i32], session: &SessionId) -> Option<String> {
        match self {
            Self::Claude => None,
            Self::Agy => agy::conversation_title(&agy::data_dir(), session),
            Self::OpenCode => {
                opencode::conversation_title(&paths::opencode_registry_dir(), pids, session)
            }
        }
    }

    /// The arguments the agent process among `pids` was launched with, for
    /// agents that report them, so a pane started from a shell restores with
    /// the same flags.
    pub fn launch_args(self, pids: &[i32]) -> Option<Vec<String>> {
        match self {
            Self::Claude | Self::Agy => None,
            Self::OpenCode => opencode::launch_args(&paths::opencode_registry_dir(), pids),
        }
    }

    /// Command that brings back a pane's own conversation.
    ///
    /// `pane_command` is how the pane was launched and `launch_args` what
    /// [`Self::launch_args`] reported; `agy` and `opencode` keep their flags.
    pub fn restore_command(
        self,
        session: Option<&SessionId>,
        pane_command: &str,
        launch_args: Option<&[String]>,
    ) -> String {
        match self {
            Self::Claude => claude::restore_command(&claude::config_dir(), session),
            Self::Agy => agy::restore_command(&agy::data_dir(), session, pane_command),
            Self::OpenCode => opencode::restore_command(session, pane_command, launch_args),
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
