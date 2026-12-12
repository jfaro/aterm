//! Resumable coding agents: common session-id validation and dispatch.

use std::fmt;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

use crate::agy;
use crate::claude;
use crate::detect::AgentState;
use crate::opencode;
use crate::paths;
use crate::protocol::PaneInfo;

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

/// Command or shell launched when restoring or unarchiving a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeAction {
    /// Launches an interactive shell (`$SHELL`).
    Shell,

    /// Runs a command line directly via `$SHELL -c`.
    Command(String),

    /// Runs a command line via `$SHELL -c`, then hands off to `$SHELL`.
    CommandThenShell(String),
}

impl ResumeAction {
    /// Derives the resume action for `pane` in `cwd`.
    pub fn for_pane(pane: &PaneInfo, cwd: &Path) -> Self {
        let resumable = pane
            .agent
            .as_deref()
            .and_then(ResumableAgent::from_manifest_id);
        let from_shell = pane.command == "shell";
        match (resumable, from_shell) {
            (Some(agent), _) => {
                let cmd = agent.restore_command(
                    pane.agent_session.as_ref(),
                    &pane.command,
                    pane.agent_args.as_deref(),
                    cwd,
                );
                if from_shell {
                    Self::CommandThenShell(cmd)
                } else {
                    Self::Command(cmd)
                }
            }
            (None, true) => Self::Shell,
            (None, false) => Self::Command(pane.command.clone()),
        }
    }

    /// True when resuming `pane` opens a plain interactive shell without
    /// running any command or resumable agent.
    pub fn is_plain_shell(pane: &PaneInfo) -> bool {
        pane.command == "shell"
            && pane
                .agent
                .as_deref()
                .and_then(ResumableAgent::from_manifest_id)
                .is_none()
    }

    /// True when resuming opens a plain interactive shell rather than a command.
    pub fn is_shell(&self) -> bool {
        matches!(self, Self::Shell)
    }

    /// Single-line command describing what this action launches.
    pub fn display_command(&self) -> String {
        let shell = std::env::var("SHELL").ok();
        self.display_command_with_shell(shell.as_deref())
    }

    fn display_command_with_shell(&self, shell: Option<&str>) -> String {
        match self {
            Self::Command(line) | Self::CommandThenShell(line) => line.clone(),
            Self::Shell => shell
                .and_then(|s| Path::new(s).file_name())
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("sh")
                .to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PaneState;

    const A: &str = "11111111-2222-4333-8444-555555555555";
    const OPENCODE: &str = "ses_da31779aeffeoahL7CeyadTFj8";

    fn sample_pane(agent: Option<&str>, command: &str) -> PaneInfo {
        PaneInfo {
            id: 1,
            name: "p".into(),
            auto_named: true,
            command: command.into(),
            cwd: "/work/repo".into(),
            rows: 24,
            cols: 80,
            agent: agent.map(str::to_owned),
            status: AgentState::Unknown,
            status_since: 0,
            rule: None,
            folder: None,
            state: PaneState::Archived,
            agent_session: None,
            agent_args: None,
            resume_command: None,
        }
    }

    #[test]
    fn resume_action_matches_agent_direct_command_and_shell_panes() {
        let cwd = Path::new("/nonexistent");
        let mut oc = sample_pane(Some("opencode"), "shell");
        oc.agent_session = Some(SessionId::try_from(OPENCODE.to_owned()).unwrap());
        oc.agent_args = Some(vec!["--auto".into()]);
        let action = ResumeAction::for_pane(&oc, cwd);
        assert_eq!(
            action,
            ResumeAction::CommandThenShell(format!("opencode -s {OPENCODE} --auto"))
        );
        assert!(!action.is_shell());
        assert_eq!(
            action.display_command(),
            format!("opencode -s {OPENCODE} --auto")
        );

        let direct = sample_pane(None, "htop");
        let action = ResumeAction::for_pane(&direct, cwd);
        assert_eq!(action, ResumeAction::Command("htop".into()));
        assert!(!action.is_shell());
        assert_eq!(action.display_command(), "htop");

        let shell = sample_pane(None, "shell");
        let action = ResumeAction::for_pane(&shell, cwd);
        assert_eq!(action, ResumeAction::Shell);
        assert!(action.is_shell());
        assert_eq!(
            action.display_command_with_shell(Some("/opt/homebrew/bin/fish")),
            "fish"
        );
        assert_eq!(action.display_command_with_shell(None), "sh");
    }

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
