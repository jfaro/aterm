//! One-shot commands: thin wrappers over the socket API.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::Subcommand;
use serde_json::Value;

use crate::detect::AgentState;
use crate::protocol::ClientInfo;
use crate::protocol::FolderId;
use crate::protocol::FolderInfo;
use crate::protocol::PaneId;
use crate::protocol::PaneInfo;
use crate::protocol::PaneState;
use crate::protocol::methods;
use crate::protocol::params::CreatePaneParams;
use crate::protocol::params::FolderNameParams;
use crate::protocol::params::FolderParams;
use crate::protocol::params::MoveFolderParams;
use crate::protocol::params::MovePaneParams;
use crate::protocol::params::PaneParams;
use crate::protocol::params::ReadFormat;
use crate::protocol::params::ReadParams;
use crate::protocol::params::RenameFolderParams;
use crate::protocol::params::RenamePaneParams;
use crate::protocol::params::SendKeysParams;
use crate::protocol::params::SendTextParams;
use crate::protocol::params::SetSeenParams;
use crate::protocol::params::UnarchivePaneParams;
use crate::protocol::params::WaitParams;
use crate::rpc::Connection;

#[derive(Subcommand)]
pub enum Command {
    /// Run the server in the foreground (normally started automatically).
    Server {
        /// What to do with the server; omit to run it.
        #[command(subcommand)]
        action: Option<ServerAction>,

        /// Start without restoring the previously saved session.
        #[arg(long)]
        fresh: bool,
    },

    /// Create, inspect and drive panes.
    Pane {
        #[command(subcommand)]
        action: PaneAction,
    },

    /// Create and manage the sidebar folders that group panes.
    Folder {
        #[command(subcommand)]
        action: FolderAction,
    },

    /// Wait on agent status.
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },

    /// Inspect attached TUI clients.
    Client {
        #[command(subcommand)]
        action: ClientAction,
    },

    /// Stream server events as JSON lines.
    Events,
}

#[derive(Subcommand)]
pub enum ServerAction {
    /// Stop the running server and every pane in it.
    Stop,
}

#[derive(Subcommand)]
pub enum PaneAction {
    /// Start a pane running COMMAND (or your shell).
    Create {
        /// Name shown in the sidebar; defaults to following the window title.
        #[arg(long)]
        name: Option<String>,

        /// Working directory; defaults to the current one.
        #[arg(long)]
        cwd: Option<PathBuf>,

        /// Folder to put the pane in; defaults to the top level.
        #[arg(long)]
        folder: Option<FolderId>,

        /// Command line to run, e.g. `claude --resume`.
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },

    /// List panes.
    List {
        /// Print full pane details as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Print a pane's visible screen.
    Read {
        /// Pane to read.
        pane: PaneId,

        /// Only the last N non-blank lines.
        #[arg(long)]
        lines: Option<usize>,

        /// Include colors and cursor state as ANSI escapes.
        #[arg(long)]
        ansi: bool,
    },

    /// Type literal text into a pane.
    SendText {
        /// Pane to type into.
        pane: PaneId,

        /// Text to type, sent as-is.
        text: String,

        /// Press enter afterwards.
        #[arg(long)]
        enter: bool,
    },

    /// Press named keys, e.g. `enter`, `ctrl-c`, `alt-left`, `up`.
    SendKeys {
        /// Pane to send the keys to.
        pane: PaneId,

        /// Keys to press, in order.
        #[arg(required = true)]
        keys: Vec<String>,
    },

    /// Rename a pane.
    Rename {
        /// Pane to rename.
        pane: PaneId,

        /// New name; omit it to go back to automatic naming.
        name: Option<String>,
    },

    /// Mark a live pane as seen: its idle green dot becomes a gray `○` until
    /// the agent starts working again.
    Seen {
        /// Pane to mark seen.
        pane: PaneId,
    },

    /// Clear a live pane's seen state.
    Unseen {
        /// Pane to mark active.
        pane: PaneId,
    },

    /// Archive a pane: stop its process and PTY while keeping metadata to
    /// resume it later.
    Archive {
        /// Pane to archive.
        pane: PaneId,
    },

    /// Resume an archived pane (or reopen it as a plain shell with `--shell`).
    Unarchive {
        /// Pane to resume.
        pane: PaneId,

        /// Open a plain shell instead of resuming the saved agent/command.
        #[arg(long)]
        shell: bool,
    },

    /// Move a pane to another position in the sidebar.
    Move {
        /// Pane to move.
        pane: PaneId,

        /// New position within the pane's folder (or the top level), counting from 1.
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        position: u32,

        /// Move the pane into this folder first.
        #[arg(long, conflicts_with = "top_level")]
        folder: Option<FolderId>,

        /// Move the pane out of its folder to the top level first.
        #[arg(long)]
        top_level: bool,
    },

    /// Focus a pane in attached TUI clients, expanding its folder if collapsed.
    Focus {
        /// Pane to focus.
        pane: PaneId,
    },

    /// Kill a pane's process and remove it.
    Close {
        /// Pane to close.
        pane: PaneId,
    },
}

#[derive(Subcommand)]
pub enum FolderAction {
    /// Create an empty folder, printing its id.
    Create {
        /// Name shown in the sidebar.
        name: String,
    },

    /// List folders.
    List {
        /// Print folders as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Rename a folder.
    Rename {
        /// Folder to rename.
        folder: FolderId,

        /// New name.
        name: String,
    },

    /// Delete a folder, moving its panes to the top level.
    Delete {
        /// Folder to delete.
        folder: FolderId,
    },

    /// Move a folder up or down in the sidebar; a no-op at either end.
    Move {
        /// Folder to move.
        folder: FolderId,

        /// Places to move, negative for up and positive for down, e.g. `-1` or `1`.
        delta: i32,
    },
}

#[derive(Subcommand)]
pub enum AgentAction {
    /// Block until the agent in PANE reaches STATUS.
    Wait {
        /// Pane whose agent to watch.
        pane: PaneId,

        /// Status to wait for.
        #[arg(long, value_enum)]
        status: AgentState,

        /// Give up after this many seconds.
        #[arg(long)]
        timeout: Option<f64>,
    },
}

#[derive(Subcommand)]
pub enum ClientAction {
    /// List attached TUI clients.
    List {
        /// Print clients as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Server { action, fresh } => handle_server_command(action, fresh).await,
        Command::Pane { action } => handle_pane_command(action).await,
        Command::Folder { action } => handle_folder_command(action).await,
        Command::Client { action } => handle_client_command(action).await,
        Command::Agent {
            action:
                AgentAction::Wait {
                    pane,
                    status,
                    timeout,
                },
        } => {
            let (conn, _) = Connection::connect_or_spawn().await?;
            let timeout_ms = timeout.map(|secs| (secs * 1000.0) as u64);
            let info: PaneInfo = conn
                .call_as(
                    methods::AGENT_WAIT,
                    WaitParams {
                        pane,
                        status,
                        timeout_ms,
                    },
                )
                .await?;
            println!("{}", serde_json::to_string(&info)?);
            Ok(())
        }
        Command::Events => {
            let (conn, mut events) = Connection::connect_or_spawn().await?;
            conn.call(methods::EVENTS_SUBSCRIBE, ()).await?;
            while let Some(event) = events.recv().await {
                println!("{}", serde_json::to_string(&event)?);
            }
            Ok(())
        }
    }
}

async fn handle_server_command(action: Option<ServerAction>, fresh: bool) -> Result<()> {
    if let Some(ServerAction::Stop) = action {
        let (conn, _) = Connection::connect().await?;
        conn.call(methods::SERVER_STOP, ()).await?;
        return Ok(());
    }

    crate::server::run(fresh).await
}

async fn handle_pane_command(action: PaneAction) -> Result<()> {
    let (conn, _) = Connection::connect_or_spawn().await?;
    pane(&conn, action).await
}

async fn handle_folder_command(action: FolderAction) -> Result<()> {
    let (conn, _) = Connection::connect_or_spawn().await?;
    folder(&conn, action).await
}

async fn handle_client_command(action: ClientAction) -> Result<()> {
    let (conn, _) = Connection::connect_or_spawn().await?;
    match action {
        ClientAction::List { json } => {
            let clients: Vec<ClientInfo> = conn.call_as(methods::CLIENT_LIST, ()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&clients)?);
            } else {
                print_client_table(&clients);
            }
        }
    }
    Ok(())
}

async fn pane(conn: &Arc<Connection>, action: PaneAction) -> Result<()> {
    match action {
        PaneAction::Create {
            name,
            cwd,
            folder,
            command,
        } => {
            let cwd = match cwd {
                Some(dir) => Some(std::fs::canonicalize(dir)?),
                None => std::env::current_dir().ok(),
            };
            let command = (!command.is_empty()).then(|| command.join(" "));
            let info: PaneInfo = conn
                .call_as(
                    methods::PANE_CREATE,
                    CreatePaneParams {
                        command,
                        cwd: cwd.map(|dir| dir.display().to_string()),
                        name,
                        rows: None,
                        cols: None,
                        folder,
                    },
                )
                .await?;
            println!("{}", info.id);
        }
        PaneAction::List { json } => {
            let panes: Vec<PaneInfo> = conn.call_as(methods::PANE_LIST, ()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&panes)?);
            } else {
                print_pane_table(&panes);
            }
        }
        PaneAction::Read { pane, lines, ansi } => {
            let format = if ansi {
                ReadFormat::Ansi
            } else {
                ReadFormat::Text
            };
            let key = if ansi { "ansi" } else { "text" };
            let result = conn
                .call(
                    methods::PANE_READ,
                    ReadParams {
                        pane,
                        format,
                        lines,
                        scrollback: 0,
                    },
                )
                .await?;
            let body = result.get(key).and_then(Value::as_str).unwrap_or_default();
            println!("{body}");
        }
        PaneAction::SendText { pane, text, enter } => {
            conn.call(methods::PANE_SEND_TEXT, SendTextParams { pane, text })
                .await?;
            if enter {
                conn.call(
                    methods::PANE_SEND_KEYS,
                    SendKeysParams {
                        pane,
                        keys: vec!["enter".into()],
                    },
                )
                .await?;
            }
        }
        PaneAction::SendKeys { pane, keys } => {
            conn.call(methods::PANE_SEND_KEYS, SendKeysParams { pane, keys })
                .await?;
        }
        PaneAction::Seen { pane } => {
            conn.call(methods::PANE_SET_SEEN, SetSeenParams { pane, seen: true })
                .await?;
        }
        PaneAction::Unseen { pane } => {
            conn.call(methods::PANE_SET_SEEN, SetSeenParams { pane, seen: false })
                .await?;
        }
        PaneAction::Archive { pane } => {
            conn.call(methods::PANE_ARCHIVE, PaneParams { pane })
                .await?;
        }
        PaneAction::Unarchive { pane, shell } => {
            conn.call(methods::PANE_UNARCHIVE, UnarchivePaneParams { pane, shell })
                .await?;
        }
        PaneAction::Rename { pane, name } => {
            conn.call(methods::PANE_RENAME, RenamePaneParams { pane, name })
                .await?;
        }
        PaneAction::Move {
            pane,
            position,
            folder,
            top_level,
        } => {
            // An absent `folder` keeps the pane in its group; `null` is the top level.
            let folder = (folder.is_some() || top_level).then_some(folder);
            conn.call(
                methods::PANE_MOVE,
                MovePaneParams {
                    pane,
                    index: position as usize - 1,
                    folder,
                },
            )
            .await?;
        }
        PaneAction::Focus { pane } => {
            conn.call(methods::PANE_FOCUS, PaneParams { pane }).await?;
        }
        PaneAction::Close { pane } => {
            conn.call(methods::PANE_CLOSE, PaneParams { pane }).await?;
        }
    }
    Ok(())
}

async fn folder(conn: &Arc<Connection>, action: FolderAction) -> Result<()> {
    match action {
        FolderAction::Create { name } => {
            let info: FolderInfo = conn
                .call_as(methods::FOLDER_CREATE, FolderNameParams { name })
                .await?;
            println!("{}", info.id);
        }
        FolderAction::List { json } => {
            let folders: Vec<FolderInfo> = conn.call_as(methods::FOLDER_LIST, ()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&folders)?);
            } else {
                println!("{:<4} NAME", "ID");
                for folder in folders {
                    println!("{:<4} {}", folder.id, folder.name);
                }
            }
        }
        FolderAction::Rename { folder, name } => {
            conn.call(methods::FOLDER_RENAME, RenameFolderParams { folder, name })
                .await?;
        }
        FolderAction::Delete { folder } => {
            conn.call(methods::FOLDER_DELETE, FolderParams { folder })
                .await?;
        }
        FolderAction::Move { folder, delta } => {
            conn.call(methods::FOLDER_MOVE, MoveFolderParams { folder, delta })
                .await?;
        }
    }
    Ok(())
}

fn print_pane_table(panes: &[PaneInfo]) {
    println!(
        "{:<4} {:<16} {:<6} {:<8} {:<8} COMMAND",
        "ID", "NAME", "FOLDER", "AGENT", "STATUS"
    );
    for pane in panes {
        let status = serde_json::to_value(pane.status).ok();
        let status = status.as_ref().and_then(Value::as_str).unwrap_or("?");
        let status = match pane.state {
            PaneState::Archived => "archived".to_owned(),
            PaneState::Seen => format!("{status} (seen)"),
            PaneState::Active => status.to_owned(),
        };
        let folder = pane
            .folder
            .map_or_else(|| "-".to_owned(), |id| id.to_string());
        println!(
            "{:<4} {:<16} {:<6} {:<8} {:<8} {}",
            pane.id,
            pane.name,
            folder,
            pane.agent.as_deref().unwrap_or("-"),
            status,
            pane.command,
        );
    }
}

fn print_client_table(clients: &[ClientInfo]) {
    println!("{:<4} {:<6} TTY", "ID", "PANE");
    for client in clients {
        let pane = client
            .pane
            .map_or_else(|| "-".to_owned(), |id| id.to_string());
        println!(
            "{:<4} {:<6} {}",
            client.id,
            pane,
            client.tty.as_deref().unwrap_or("-"),
        );
    }
}
