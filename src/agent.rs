//! Agents whose conversations aterm can resume after a server restart.

use std::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::agy;
use crate::claude;

/// An agent conversation id. Always a UUID, so it is safe to put on a shell
/// command line and in a file name.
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
            Err(format!("not a session id: {id:?}"))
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

/// An agent that keeps per-conversation state aterm can resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumableAgent {
    Claude,
    Agy,
}

impl ResumableAgent {
    /// The resumable agent behind a detection manifest id, if any.
    pub fn from_manifest_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }

    /// The conversation the agent process among `pids` is running right now.
    pub fn live_session(self, pids: &[i32]) -> Option<SessionId> {
        match self {
            Self::Claude => claude::live_session(&claude::config_dir(), pids),
            Self::Agy => agy::live_session(&agy::data_dir(), pids),
        }
    }

    /// The conversation's title, for agents that keep it out of the window
    /// title. Claude sets the window title itself, so this is `None`.
    pub fn conversation_title(self, session: &SessionId) -> Option<String> {
        match self {
            Self::Claude => None,
            Self::Agy => agy::conversation_title(&agy::data_dir(), session),
        }
    }

    /// Command that brings back a pane's own conversation.
    ///
    /// `pane_command` is how the pane was launched; `agy` keeps its flags.
    pub fn restore_command(self, session: Option<&SessionId>, pane_command: &str) -> String {
        match self {
            Self::Claude => claude::restore_command(&claude::config_dir(), session),
            Self::Agy => agy::restore_command(&agy::data_dir(), session, pane_command),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "11111111-2222-4333-8444-555555555555";

    #[test]
    fn session_id_must_be_a_uuid() {
        assert_eq!(SessionId::try_from(A.to_owned()).unwrap().to_string(), A);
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
}
