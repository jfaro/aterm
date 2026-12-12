//! The aterm server: owns every pane and serves the JSON socket API.

mod history;
mod pane;
mod state;
mod sync;
mod tabs;

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::mpsc;

use crate::agent::LiveObservation;
use crate::agent::LiveSession;
use crate::agent::ResumableAgent;
use crate::agent::ResumeAction;
use crate::agent::SessionId;
use crate::detect::AgentState;
use crate::detect::Detection;
use crate::detect::Detectors;
use crate::detect::Manifest;
use crate::detect::Snapshot;
use crate::detect::process;
use crate::keys;
use crate::opencode;
use crate::paths;
use crate::protocol::ClientId;
use crate::protocol::ClientInfo;
use crate::protocol::Event;
use crate::protocol::FolderInfo;
use crate::protocol::PaneId;
use crate::protocol::PaneInfo;
use crate::protocol::PaneState;
use crate::protocol::Request;
use crate::protocol::Response;
use crate::protocol::ServerMessage;
use crate::protocol::events;
use crate::protocol::methods;
use crate::protocol::params::ClientFocusParams;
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
use crate::protocol::params::ResizeParams;
use crate::protocol::params::SendKeysParams;
use crate::protocol::params::SendTextParams;
use crate::protocol::params::SetFolderCollapsedParams;
use crate::protocol::params::SetSeenParams;
use crate::protocol::params::UnarchivePaneParams;
use crate::protocol::params::WaitParams;
use crate::protocol::unix_millis;
use crate::session;
use crate::session::SavedSession;
use pane::PaneRuntime;
use pane::PtyWriter;
use pane::SpawnMode;
use pane::SpawnSpec;
use pane::Terminal;
use state::AppState;
use state::no_such_folder;
use state::no_such_pane;
use state::pane_is_archived;

const OUTPUT_TICK: Duration = Duration::from_millis(16);
/// Detection runs every this many output ticks (~250ms).
const DETECT_EVERY: u64 = 15;
/// Detection is forced even without new output every this many ticks (~2s),
/// so agents started in a quiet pane are still noticed.
const FORCE_DETECT_EVERY: u64 = 120;
/// The session is autosaved every this many output ticks (~10s), so a crash
/// or `SIGKILL` loses at most a few seconds of state.
const AUTOSAVE_EVERY: u64 = 625;
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

pub async fn run(fresh: bool) -> Result<()> {
    let socket = paths::socket_path();
    prepare_socket(&socket)?;
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("failed to bind {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    eprintln!("aterm server listening on {}", socket.display());

    let server = Arc::new(Server::new(socket.clone()));
    opencode::prune_stale_entries(&paths::opencode_registry_dir());
    if !fresh && let Some(saved) = session::load(&paths::session_path()) {
        server.restore(saved);
    }

    let monitor_server = Arc::clone(&server);
    let monitor_handle = std::thread::Builder::new()
        .name("monitor".into())
        .spawn(move || monitor(&monitor_server))?;

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to install SIGTERM handler")?;
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    tokio::spawn(handle_client(Arc::clone(&server), stream));
                }
                Err(err) => eprintln!("accept failed: {err}"),
            },
            _ = server.shutdown.notified() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
        }
    }

    // Let in-flight responses (e.g. to `server.stop`) reach their clients.
    tokio::time::sleep(Duration::from_millis(50)).await;
    server.stopping.store(true, Ordering::Release);
    let _ = tokio::task::spawn_blocking(move || monitor_handle.join()).await;
    let final_server = Arc::clone(&server);
    let _ = tokio::task::spawn_blocking(move || {
        final_server.detect(&mut HashMap::new(), &mut HashMap::new(), true);
        final_server.save_session();
        let runtimes: Vec<PaneRuntime> = final_server
            .inner
            .lock()
            .unwrap()
            .runtimes
            .drain()
            .map(|(_, runtime)| runtime)
            .collect();
        PaneRuntime::terminate_all(runtimes);
    })
    .await;
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

/// Ensures the socket directory exists privately and no live server owns the socket.
fn prepare_socket(socket: &Path) -> Result<()> {
    if let Some(dir) = socket.parent() {
        paths::ensure_private_dir(dir)?;
    }
    if socket.exists() {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            bail!("a server is already running on {}", socket.display());
        }
        std::fs::remove_file(socket).context("failed to remove stale socket")?;
    }
    Ok(())
}

struct Server {
    inner: Mutex<Inner>,
    /// Serializes session snapshots and writes to disk. Lock order: always
    /// acquire `save_lock` before `inner`, never `inner` before `save_lock`.
    save_lock: Mutex<()>,
    events: broadcast::Sender<Event>,
    detectors: Detectors,
    socket: PathBuf,
    shutdown: Notify,
    stopping: AtomicBool,
}

#[derive(Default)]
struct Inner {
    state: AppState,
    runtimes: HashMap<PaneId, PaneRuntime>,
    clients: HashMap<ClientId, ClientInfo>,
    next_client_id: ClientId,
}

struct ClientRegistration {
    server: Arc<Server>,
    id: ClientId,
}

impl Drop for ClientRegistration {
    fn drop(&mut self) {
        let mut inner = self
            .server
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.clients.remove(&self.id);
    }
}

impl Inner {
    fn runtime(&self, id: PaneId) -> Result<&PaneRuntime> {
        if let Some(runtime) = self.runtimes.get(&id) {
            return Ok(runtime);
        }
        match self.state.get(id) {
            Some(pane) if pane.state == PaneState::Archived => Err(pane_is_archived(id)),
            _ => Err(no_such_pane(id)),
        }
    }
}

struct RuntimeProbe {
    id: PaneId,
    terminal: Arc<Terminal>,
    pgid: Option<i32>,
    known_session: Option<SessionId>,
    live_cwd: Option<String>,
}

impl RuntimeProbe {
    fn capture(id: PaneId, runtime: &PaneRuntime, known_session: Option<SessionId>) -> Self {
        Self {
            id,
            terminal: Arc::clone(&runtime.terminal),
            pgid: runtime.foreground_pgid(),
            known_session,
            live_cwd: runtime
                .pid()
                .and_then(pane::live_cwd)
                .map(|cwd| cwd.display().to_string()),
        }
    }
}

struct RuntimeObservation<'a> {
    manifest: Option<&'a Manifest>,
    obs: LiveObservation,
    title: String,
    has_live_session: bool,
}

impl Server {
    fn new(socket: PathBuf) -> Self {
        Self {
            inner: Mutex::default(),
            save_lock: Mutex::new(()),
            events: broadcast::channel(1024).0,
            detectors: Detectors::builtin(),
            socket,
            shutdown: Notify::new(),
            stopping: AtomicBool::new(false),
        }
    }

    fn register_client(self: &Arc<Self>) -> ClientRegistration {
        let mut inner = self.inner.lock().unwrap();
        inner.next_client_id += 1;
        let id = inner.next_client_id;
        ClientRegistration {
            server: Arc::clone(self),
            id,
        }
    }

    fn set_client_focus(&self, id: ClientId, params: ClientFocusParams) {
        let mut inner = self.inner.lock().unwrap();
        inner.clients.insert(
            id,
            ClientInfo {
                id,
                tty: params.tty,
                pane: params.pane,
            },
        );
    }

    fn list_clients(&self) -> Vec<ClientInfo> {
        let inner = self.inner.lock().unwrap();
        let mut clients: Vec<ClientInfo> = inner.clients.values().cloned().collect();
        clients.sort_by_key(|client| client.id);
        clients
    }

    fn emit(&self, event: &str, data: Value) {
        // An error only means nobody is subscribed.
        let _ = self.events.send(Event {
            event: event.to_owned(),
            data,
        });
    }

    fn pane_info(&self, id: PaneId) -> Result<PaneInfo> {
        let inner = self.inner.lock().unwrap();
        inner.state.get(id).cloned().ok_or_else(|| no_such_pane(id))
    }

    fn terminal(&self, id: PaneId) -> Result<Arc<Terminal>> {
        Ok(Arc::clone(
            &self.inner.lock().unwrap().runtime(id)?.terminal,
        ))
    }

    fn create_pane(&self, params: CreatePaneParams) -> Result<PaneInfo> {
        let command = params.command.filter(|c| !c.trim().is_empty());
        let cwd = params
            .cwd
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir())
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/"));
        let rows = params.rows.unwrap_or(DEFAULT_ROWS).max(2);
        let cols = params.cols.unwrap_or(DEFAULT_COLS).max(10);

        let mut inner = self.inner.lock().unwrap();
        if let Some(folder) = params.folder.filter(|&f| !inner.state.has_folder(Some(f))) {
            return Err(no_such_folder(folder));
        }
        let id = inner.state.allocate_id();
        let runtime = PaneRuntime::spawn(SpawnSpec {
            id,
            mode: command
                .as_deref()
                .map_or(SpawnMode::Shell, SpawnMode::Command),
            cwd: &cwd,
            rows,
            cols,
            socket: self.socket.clone(),
        })?;
        let command = command.unwrap_or_else(|| "shell".into());
        let name = params.name.filter(|name| !name.trim().is_empty());
        let info = PaneInfo {
            id,
            auto_named: name.is_none(),
            name: name.unwrap_or_else(|| state::program_name(&command)),
            command,
            cwd: cwd.display().to_string(),
            rows,
            cols,
            agent: None,
            status: AgentState::Unknown,
            status_since: unix_millis(SystemTime::now()),
            rule: None,
            folder: params.folder,
            state: PaneState::Active,
            agent_session: None,
            agent_args: None,
            resume_command: None,
        };
        inner.state.insert(info.clone());
        inner.runtimes.insert(id, runtime);
        drop(inner);

        self.emit(events::PANE_CREATED, json!({ "pane": id, "info": info }));
        Ok(info)
    }

    fn close_pane(&self, id: PaneId) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.state.remove(id).ok_or_else(|| no_such_pane(id))?;
        let runtime = inner.runtimes.remove(&id);
        drop(inner);
        self.save_session();
        self.emit(events::PANE_CLOSED, json!({ "pane": id }));
        drop(runtime);
        Ok(())
    }

    fn resize_pane(&self, params: ResizeParams) -> Result<PaneInfo> {
        let (rows, cols) = (params.rows.max(2), params.cols.max(10));
        let mut inner = self.inner.lock().unwrap();
        let Inner {
            state, runtimes, ..
        } = &mut *inner;
        let info = state
            .get_mut(params.pane)
            .ok_or_else(|| no_such_pane(params.pane))?;
        if let Some(runtime) = runtimes.get(&params.pane) {
            runtime.resize(rows, cols)?;
        }
        info.rows = rows;
        info.cols = cols;
        let info = info.clone();
        drop(inner);
        self.emit(
            events::PANE_UPDATED,
            json!({ "pane": info.id, "info": info }),
        );
        Ok(info)
    }

    /// Renames a pane; a missing or blank name returns it to automatic naming.
    fn rename_pane(&self, params: RenamePaneParams) -> Result<PaneInfo> {
        let name = params.name.filter(|name| !name.trim().is_empty());
        let mut inner = self.inner.lock().unwrap();
        let title = inner
            .runtimes
            .get(&params.pane)
            .map(|runtime| runtime.terminal.title())
            .unwrap_or_default();
        let info = inner
            .state
            .rename(params.pane, name, &title)
            .ok_or_else(|| no_such_pane(params.pane))?
            .clone();
        drop(inner);
        self.emit(
            events::PANE_UPDATED,
            json!({ "pane": info.id, "info": info }),
        );
        Ok(info)
    }

    fn set_pane_seen(&self, params: SetSeenParams) -> Result<PaneInfo> {
        let info = self
            .inner
            .lock()
            .unwrap()
            .state
            .set_seen(params.pane, params.seen)?
            .clone();
        self.save_session();
        self.emit(
            events::PANE_UPDATED,
            json!({ "pane": info.id, "info": info }),
        );
        Ok(info)
    }

    fn archive_pane(&self, id: PaneId) -> Result<PaneInfo> {
        let probe = {
            let inner = self.inner.lock().unwrap();
            let pane = inner.state.get(id).ok_or_else(|| no_such_pane(id))?;
            if pane.state == PaneState::Archived {
                return Ok(pane.clone());
            }
            inner
                .runtimes
                .get(&id)
                .map(|runtime| RuntimeProbe::capture(id, runtime, pane.agent_session.clone()))
        };

        // Run one final forced observation outside the lock so latest cwd,
        // agent session, launch args, and title are captured before killing.
        let final_obs = probe.map(|probe| {
            let groups = process::process_groups();
            let observed = self.observe_runtime(&probe, &groups, true);
            (probe, observed)
        });

        let (info, runtime) = {
            let mut inner = self.inner.lock().unwrap();
            let current = inner.state.get(id).ok_or_else(|| no_such_pane(id))?;
            if current.state == PaneState::Archived {
                return Ok(current.clone());
            }
            if let Some((probe, observed)) = final_obs
                && inner
                    .runtimes
                    .get(&id)
                    .is_some_and(|rt| Arc::ptr_eq(&rt.terminal, &probe.terminal))
            {
                if let Some(manifest) = observed.manifest {
                    let owner = manifest.id.clone();
                    if let Some(pane) = inner.state.get_mut(id) {
                        pane.agent = Some(owner.clone());
                    }
                    inner.state.set_agent_resume(
                        id,
                        owner,
                        observed.obs.session,
                        observed.obs.args,
                    );
                }
                if let Some(cwd) = probe.live_cwd {
                    inner.state.set_cwd(id, cwd);
                }
                if !observed.title.is_empty() {
                    inner.state.refresh_auto_name(id, &observed.title);
                }
            }
            let pane = inner.state.archive(id, unix_millis(SystemTime::now()))?;
            pane.resume_command =
                Some(ResumeAction::for_pane(pane, Path::new(&pane.cwd)).display_command());
            let info = pane.clone();
            let runtime = inner.runtimes.remove(&id);
            (info, runtime)
        };

        self.save_session();
        self.emit(events::PANE_UPDATED, json!({ "pane": id, "info": info }));
        // Drop outside `inner` so process-group termination never blocks other RPCs.
        drop(runtime);
        Ok(info)
    }

    fn unarchive_pane(&self, params: UnarchivePaneParams) -> Result<PaneInfo> {
        let info = {
            let mut inner = self.inner.lock().unwrap();
            let pane = inner
                .state
                .get(params.pane)
                .cloned()
                .ok_or_else(|| no_such_pane(params.pane))?;
            if pane.state != PaneState::Archived {
                bail!("pane {} is not archived", params.pane);
            }
            let cwd = resolve_cwd(&pane.cwd);
            let action = ResumeAction::for_pane(&pane, &cwd);
            let mode = if params.shell {
                SpawnMode::Shell
            } else {
                spawn_mode(&action)
            };
            let runtime = PaneRuntime::spawn(SpawnSpec {
                id: pane.id,
                mode,
                cwd: &cwd,
                rows: pane.rows,
                cols: pane.cols,
                socket: self.socket.clone(),
            })?;
            inner.state.set_cwd(params.pane, cwd.display().to_string());
            let info = inner
                .state
                .unarchive(params.pane, params.shell, unix_millis(SystemTime::now()))?
                .clone();
            if !params.shell && !action.is_shell() {
                inner.state.preserve_auto_name(params.pane);
            }
            inner.runtimes.insert(params.pane, runtime);
            info
        };

        self.save_session();
        self.emit(
            events::PANE_UPDATED,
            json!({ "pane": info.id, "info": info }),
        );
        Ok(info)
    }

    fn move_pane(&self, params: MovePaneParams) -> Result<Value> {
        // Reorder the pane in the shared state.
        let (folder, index) = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(Some(folder)) = params.folder
                && !inner.state.has_folder(Some(folder))
            {
                return Err(no_such_folder(folder));
            }
            inner
                .state
                .move_to(params.pane, params.folder, params.index)
                .ok_or_else(|| no_such_pane(params.pane))?
        };

        // Tell clients to refresh their pane lists.
        let moved = json!({ "pane": params.pane, "folder": folder, "index": index });
        self.emit(events::PANE_MOVED, moved.clone());

        Ok(moved)
    }

    fn focus_pane(&self, id: PaneId) -> Result<()> {
        let expanded = {
            let mut inner = self.inner.lock().unwrap();
            let folder = inner.state.get(id).ok_or_else(|| no_such_pane(id))?.folder;
            match folder.filter(|&fid| inner.state.folder(fid).is_some_and(|f| f.collapsed)) {
                Some(fid) => inner.state.set_folder_collapsed(fid, false).ok(),
                None => None,
            }
        };
        if let Some(info) = expanded {
            self.emit(
                events::FOLDER_UPDATED,
                json!({ "folder": info.id, "info": info }),
            );
        }
        self.emit(events::PANE_FOCUSED, json!({ "pane": id }));
        Ok(())
    }

    fn move_folder(&self, params: MoveFolderParams) -> Result<Value> {
        let index = self
            .inner
            .lock()
            .unwrap()
            .state
            .move_folder(params.folder, params.delta as isize)?;
        let moved = json!({ "folder": params.folder, "index": index });
        self.emit(events::FOLDER_MOVED, moved.clone());
        Ok(moved)
    }

    fn create_folder(&self, params: FolderNameParams) -> Result<FolderInfo> {
        let info = self
            .inner
            .lock()
            .unwrap()
            .state
            .create_folder(&params.name)?;
        self.emit(
            events::FOLDER_CREATED,
            json!({ "folder": info.id, "info": info }),
        );
        Ok(info)
    }

    fn rename_folder(&self, params: RenameFolderParams) -> Result<FolderInfo> {
        let info = self
            .inner
            .lock()
            .unwrap()
            .state
            .rename_folder(params.folder, &params.name)?;
        self.emit(
            events::FOLDER_UPDATED,
            json!({ "folder": info.id, "info": info }),
        );
        Ok(info)
    }

    fn set_folder_collapsed(&self, params: SetFolderCollapsedParams) -> Result<FolderInfo> {
        let info = self
            .inner
            .lock()
            .unwrap()
            .state
            .set_folder_collapsed(params.folder, params.collapsed)?;
        self.emit(
            events::FOLDER_UPDATED,
            json!({ "folder": info.id, "info": info }),
        );
        Ok(info)
    }

    /// Deletes a folder, moving its panes to the top level rather than closing them.
    fn delete_folder(&self, params: FolderParams) -> Result<()> {
        let moved = self
            .inner
            .lock()
            .unwrap()
            .state
            .delete_folder(params.folder)?;
        self.emit(events::FOLDER_DELETED, json!({ "folder": params.folder }));
        for pane in moved {
            self.emit(events::PANE_MOVED, json!({ "pane": pane, "folder": null }));
        }
        Ok(())
    }

    /// Writes to a pane off the async runtime: a child that stops reading its
    /// input must not stall the server.
    async fn write_to_pane(&self, id: PaneId, bytes: Vec<u8>) -> Result<()> {
        let writer = self.inner.lock().unwrap().runtime(id)?.writer();
        tokio::task::spawn_blocking(move || {
            let mut writer = writer.lock().unwrap();
            writer.write_all(&bytes)?;
            writer.flush()
        })
        .await?
        .context("failed to write to pane")
    }

    /// Removes panes whose process has exited.
    fn reap_exited(&self) {
        let exited: Vec<(PaneId, u32)> = {
            let mut inner = self.inner.lock().unwrap();
            let exited: Vec<_> = inner
                .runtimes
                .iter_mut()
                .filter_map(|(id, runtime)| runtime.try_exit_code().map(|code| (*id, code)))
                .collect();
            for (id, _) in &exited {
                inner.state.remove(*id);
                inner.runtimes.remove(id);
            }
            exited
        };
        for (id, code) in exited {
            self.emit(events::PANE_EXITED, json!({ "pane": id, "code": code }));
        }
    }

    /// Observes one runtime's foreground process group, resumable agent
    /// metadata, and window title.
    fn observe_runtime<'a>(
        &'a self,
        probe: &RuntimeProbe,
        groups: &HashMap<i32, process::ProcessGroup>,
        lookup_session: bool,
    ) -> RuntimeObservation<'a> {
        let group = probe.pgid.and_then(|pgid| groups.get(&pgid));
        let manifest = group.and_then(|group| {
            self.detectors
                .identify(group.names.iter().map(String::as_str))
        });
        let resumable = manifest.and_then(|m| ResumableAgent::from_manifest_id(&m.id));
        let pids = group.map_or(&[][..], |group| &group.pids);
        let obs = resumable
            .map(|resumable| resumable.observe(pids, lookup_session, probe.known_session.as_ref()));
        let has_live_session = match &obs {
            Some(obs) if obs.refreshed => matches!(obs.session, LiveSession::Active(_)),
            Some(_) => probe.known_session.is_some(),
            None => false,
        };
        let obs = obs.unwrap_or_default();
        let title = obs.title.clone().unwrap_or_else(|| probe.terminal.title());
        RuntimeObservation {
            manifest,
            obs,
            title,
            has_live_session,
        }
    }

    /// Re-detects the agent and status of panes with new output (or all panes
    /// when `force`), emitting an event for each change.
    ///
    /// `live_in` maps each pane to the process group its `agent_session` was
    /// last seen live in, so a relaunched agent is never named after the
    /// previous process's conversation.
    fn detect(
        &self,
        last_seq: &mut HashMap<PaneId, u64>,
        live_in: &mut HashMap<PaneId, i32>,
        force: bool,
    ) {
        let candidates: Vec<RuntimeProbe> = {
            let inner = self.inner.lock().unwrap();
            inner
                .runtimes
                .iter()
                .filter(|(id, runtime)| {
                    force || last_seq.get(*id) != Some(&runtime.terminal.output_seq())
                })
                .map(|(&id, runtime)| {
                    let known_session = inner
                        .state
                        .get(id)
                        .and_then(|pane| pane.agent_session.clone());
                    RuntimeProbe::capture(id, runtime, known_session)
                })
                .collect()
        };
        if candidates.is_empty() {
            return;
        }

        let groups = process::process_groups();
        for probe in candidates {
            let id = probe.id;
            let seq = probe.terminal.output_seq();
            let confirmed = probe.known_session.is_some()
                && probe
                    .pgid
                    .is_some_and(|pgid| live_in.get(&id) == Some(&pgid));
            let lookup = force || !confirmed;
            let observed = self.observe_runtime(&probe, &groups, lookup);
            let agent = observed.manifest.map(|m| m.id.clone());
            let detection = match observed.manifest {
                Some(manifest) => match observed.obs.status {
                    Some(state) => Detection {
                        state,
                        rule: (state != AgentState::Idle).then(|| "plugin".into()),
                    },
                    None => {
                        let (title, lines) = probe.terminal.detection_snapshot();
                        manifest.detect(&Snapshot {
                            title: &title,
                            lines: &lines,
                        })
                    }
                },
                None => Detection {
                    state: AgentState::Unknown,
                    rule: None,
                },
            };

            let (same_runtime, status_changed, updated) = {
                let mut inner = self.inner.lock().unwrap();
                if !inner
                    .runtimes
                    .get(&id)
                    .is_some_and(|rt| Arc::ptr_eq(&rt.terminal, &probe.terminal))
                {
                    (false, false, None)
                } else {
                    let status_changed = inner.state.apply_detection(
                        id,
                        agent.clone(),
                        detection.clone(),
                        unix_millis(SystemTime::now()),
                    );
                    let resume_changed = if let Some(owner) = agent.clone() {
                        inner.state.set_agent_resume(
                            id,
                            owner,
                            observed.obs.session,
                            observed.obs.args,
                        )
                    } else {
                        false
                    };
                    if let Some(cwd) = probe.live_cwd {
                        inner.state.set_cwd(id, cwd);
                    }
                    let renamed = inner.state.refresh_auto_name(id, &observed.title);
                    let updated = (renamed || resume_changed)
                        .then(|| inner.state.get(id).cloned())
                        .flatten();
                    (true, status_changed, updated)
                }
            };
            if !same_runtime {
                last_seq.remove(&id);
                live_in.remove(&id);
                continue;
            }
            last_seq.insert(id, seq);
            match (observed.has_live_session, probe.pgid) {
                (true, Some(pgid)) => live_in.insert(id, pgid),
                _ => live_in.remove(&id),
            };
            if status_changed {
                self.emit(
                    events::PANE_AGENT_STATUS_CHANGED,
                    json!({ "pane": id, "agent": agent, "status": detection.state }),
                );
            }
            if let Some(info) = updated {
                self.emit(events::PANE_UPDATED, json!({ "pane": id, "info": info }));
            }
        }
    }

    /// Every folder and pane, with each pane's `cwd` refreshed from `/proc`
    /// where the runtime is still alive, in the order [`AppState::list`] and
    /// [`AppState::folders`] already hand back.
    fn snapshot(&self) -> SavedSession {
        let inner = self.inner.lock().unwrap();
        let folders = inner.state.folders();
        let panes = inner
            .state
            .list_for_save()
            .into_iter()
            .map(|mut pane| {
                if let Some(pid) = inner.runtimes.get(&pane.id).and_then(PaneRuntime::pid)
                    && let Some(cwd) = pane::live_cwd(pid)
                {
                    pane.cwd = cwd.display().to_string();
                }
                pane
            })
            .collect();
        SavedSession { folders, panes }
    }

    /// Writes the current session to disk. Failures are logged, not fatal:
    /// losing the save is better than crashing a running server over it.
    fn save_session(&self) {
        let _guard = self.save_lock.lock().unwrap();
        let saved = self.snapshot();
        if let Err(err) = session::save(saved.folders, saved.panes, &paths::session_path()) {
            eprintln!("aterm: failed to save session: {err}");
        }
    }

    /// Recreates every saved folder and pane, best-effort: a pane whose
    /// directory is gone or whose command fails to spawn is skipped, logged,
    /// and doesn't stop the rest of the session from loading.
    fn restore(&self, saved: SavedSession) {
        let mut inner = self.inner.lock().unwrap();

        let mut folder_ids = HashMap::new();
        for folder in saved.folders {
            match inner.state.create_folder(&folder.name) {
                Ok(created) => {
                    folder_ids.insert(folder.id, created.id);
                    if folder.collapsed {
                        let _ = inner.state.set_folder_collapsed(created.id, true);
                    }
                }
                Err(err) => eprintln!("aterm: failed to restore folder {:?}: {err}", folder.name),
            }
        }

        for pane in saved.panes {
            let folder = pane.folder.and_then(|old| folder_ids.get(&old).copied());
            let id = inner.state.allocate_id();

            if pane.state == PaneState::Archived {
                let resume_command =
                    Some(ResumeAction::for_pane(&pane, Path::new(&pane.cwd)).display_command());
                let info = PaneInfo {
                    id,
                    folder,
                    status: AgentState::Unknown,
                    status_since: unix_millis(SystemTime::now()),
                    rule: None,
                    resume_command,
                    ..pane
                };
                inner.state.insert(info);
                continue;
            }

            let cwd = resolve_cwd(&pane.cwd);
            let action = ResumeAction::for_pane(&pane, &cwd);
            let runtime = match PaneRuntime::spawn(SpawnSpec {
                id,
                mode: spawn_mode(&action),
                cwd: &cwd,
                rows: pane.rows,
                cols: pane.cols,
                socket: self.socket.clone(),
            }) {
                Ok(runtime) => runtime,
                Err(err) => {
                    eprintln!("aterm: failed to restore pane {:?}: {err}", pane.name);
                    continue;
                }
            };

            let info = PaneInfo {
                id,
                name: pane.name,
                auto_named: pane.auto_named,
                command: pane.command,
                cwd: cwd.display().to_string(),
                rows: pane.rows,
                cols: pane.cols,
                agent: None,
                status: AgentState::Unknown,
                status_since: unix_millis(SystemTime::now()),
                rule: None,
                folder,
                state: pane.state,
                agent_session: None,
                agent_args: None,
                resume_command: None,
            };
            inner.state.insert(info);
            if !action.is_shell() {
                inner.state.preserve_auto_name(id);
            }
            if let Some(agent) = pane.agent {
                let session = pane
                    .agent_session
                    .map_or(LiveSession::Unknown, LiveSession::Active);
                inner
                    .state
                    .set_agent_resume(id, agent, session, pane.agent_args);
            }
            inner.runtimes.insert(id, runtime);
        }
    }
}

fn resolve_cwd(raw: &str) -> PathBuf {
    let cwd = PathBuf::from(raw);
    if cwd.is_dir() {
        cwd
    } else {
        std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
    }
}

fn spawn_mode(action: &ResumeAction) -> SpawnMode<'_> {
    match action {
        ResumeAction::Shell => SpawnMode::Shell,
        ResumeAction::Command(line) => SpawnMode::Command(line),
        ResumeAction::CommandThenShell(line) => SpawnMode::CommandThenShell(line),
    }
}

/// Background loop: throttled output notifications, detection and reaping.
fn monitor(server: &Server) {
    let mut emitted_seq: HashMap<PaneId, u64> = HashMap::new();
    let mut detected_seq: HashMap<PaneId, u64> = HashMap::new();
    let mut session_live_in: HashMap<PaneId, i32> = HashMap::new();
    let mut tick: u64 = 0;

    while !server.stopping.load(Ordering::Acquire) {
        std::thread::sleep(OUTPUT_TICK);
        tick += 1;

        let terminals: Vec<(PaneId, Arc<Terminal>, PtyWriter)> = {
            let inner = server.inner.lock().unwrap();
            inner
                .runtimes
                .iter()
                .map(|(id, rt)| (*id, Arc::clone(&rt.terminal), rt.writer()))
                .collect()
        };
        for (id, terminal, writer) in &terminals {
            let replies = terminal.flush_expired();
            pane::write_replies(writer, &replies);
            let seq = terminal.output_seq();
            if emitted_seq.insert(*id, seq) != Some(seq) {
                server.emit(events::PANE_OUTPUT_CHANGED, json!({ "pane": id }));
            }
        }
        emitted_seq.retain(|id, _| terminals.iter().any(|(live, _, _)| live == id));
        detected_seq.retain(|id, _| terminals.iter().any(|(live, _, _)| live == id));
        session_live_in.retain(|id, _| terminals.iter().any(|(live, _, _)| live == id));

        if tick.is_multiple_of(DETECT_EVERY) {
            server.reap_exited();
            server.detect(
                &mut detected_seq,
                &mut session_live_in,
                tick.is_multiple_of(FORCE_DETECT_EVERY),
            );
        }
        if tick.is_multiple_of(AUTOSAVE_EVERY) {
            opencode::prune_stale_entries(&paths::opencode_registry_dir());
            server.save_session();
        }
    }
}

async fn handle_client(server: Arc<Server>, stream: UnixStream) {
    let registration = server.register_client();
    let (read_half, mut write_half) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMessage>();
    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let mut line = serde_json::to_string(&message).expect("messages always serialize");
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    let mut tasks = Vec::new();
    let mut lines = BufReader::new(read_half).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(err) => {
                let _ = tx.send(error_response(0, anyhow!("malformed request: {err}")));
                continue;
            }
        };
        let id = request.id;
        match request.method.as_str() {
            methods::EVENTS_SUBSCRIBE => {
                tasks.push(tokio::spawn(forward_events(
                    server.events.subscribe(),
                    tx.clone(),
                )));
                let _ = tx.send(ok_response(id, json!({})));
            }
            // Waiting must not block later requests on the same connection.
            methods::AGENT_WAIT => {
                let (server, tx) = (Arc::clone(&server), tx.clone());
                tasks.push(tokio::spawn(async move {
                    let result = parse(request.params).map(|p| wait_for_status(server, p));
                    let response = match result {
                        Ok(wait) => to_response(id, wait.await),
                        Err(err) => error_response(id, err),
                    };
                    let _ = tx.send(response);
                }));
            }
            // Everything else runs in order, so keystrokes are never reordered.
            _ => {
                let result =
                    dispatch(&server, registration.id, &request.method, request.params).await;
                let _ = tx.send(to_response(id, result));
            }
        }
    }

    for task in tasks {
        task.abort();
    }
    writer.abort();
}

async fn forward_events(
    mut events: broadcast::Receiver<Event>,
    tx: mpsc::UnboundedSender<ServerMessage>,
) {
    loop {
        match events.recv().await {
            Ok(event) => {
                if tx.send(ServerMessage::Event(event)).is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn run_blocking<T, F>(server: &Arc<Server>, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Server) -> Result<T> + Send + 'static,
{
    let server = Arc::clone(server);
    tokio::task::spawn_blocking(move || f(&server)).await?
}

async fn dispatch(
    server: &Arc<Server>,
    client_id: ClientId,
    method: &str,
    params: Value,
) -> Result<Value> {
    match method {
        methods::SERVER_PING => Ok(json!({ "version": env!("CARGO_PKG_VERSION") })),
        methods::SERVER_STOP => {
            server.shutdown.notify_one();
            Ok(json!({}))
        }
        methods::CLIENT_SET_FOCUS => {
            server.set_client_focus(client_id, parse(params)?);
            Ok(json!({}))
        }
        methods::CLIENT_LIST => Ok(json!(server.list_clients())),
        methods::PANE_CREATE => Ok(json!(server.create_pane(parse(params)?)?)),
        methods::PANE_LIST => Ok(json!(server.inner.lock().unwrap().state.list())),
        methods::PANE_GET => {
            let p: PaneParams = parse(params)?;
            Ok(json!(server.pane_info(p.pane)?))
        }
        methods::PANE_READ => {
            let p: ReadParams = parse(params)?;
            let terminal = server.terminal(p.pane)?;
            Ok(match p.format {
                ReadFormat::Text => json!({ "text": last_lines(&terminal.text(), p.lines) }),
                ReadFormat::Ansi => {
                    let snapshot = terminal.ansi(p.scrollback);
                    json!({
                        "ansi": String::from_utf8_lossy(&snapshot.ansi),
                        "scrollback": snapshot.scrollback,
                        "alternate_screen": snapshot.alternate_screen,
                    })
                }
            })
        }
        methods::PANE_SEND_TEXT => {
            let p: SendTextParams = parse(params)?;
            server.write_to_pane(p.pane, p.text.into_bytes()).await?;
            Ok(json!({}))
        }
        methods::PANE_PASTE => {
            let p: SendTextParams = parse(params)?;
            // Wrap in markers only if this pane's program asked for them.
            let bracketed = server.terminal(p.pane)?.bracketed_paste();
            server
                .write_to_pane(p.pane, keys::encode_paste(&p.text, bracketed))
                .await?;
            Ok(json!({}))
        }
        methods::PANE_SEND_KEYS => {
            let p: SendKeysParams = parse(params)?;
            let application_cursor = server.terminal(p.pane)?.application_cursor();
            let mut bytes = Vec::new();
            for key in &p.keys {
                bytes.extend(
                    keys::encode(key, application_cursor)
                        .ok_or_else(|| anyhow!("unknown key {key:?}"))?,
                );
            }
            server.write_to_pane(p.pane, bytes).await?;
            Ok(json!({}))
        }
        methods::PANE_RESIZE => Ok(json!(server.resize_pane(parse(params)?)?)),
        methods::PANE_RENAME => Ok(json!(server.rename_pane(parse(params)?)?)),
        methods::PANE_SET_SEEN => {
            let p: SetSeenParams = parse(params)?;
            Ok(json!(
                run_blocking(server, move |s| s.set_pane_seen(p)).await?
            ))
        }
        methods::PANE_ARCHIVE => {
            let p: PaneParams = parse(params)?;
            Ok(json!(
                run_blocking(server, move |s| s.archive_pane(p.pane)).await?
            ))
        }
        methods::PANE_UNARCHIVE => {
            let p: UnarchivePaneParams = parse(params)?;
            Ok(json!(
                run_blocking(server, move |s| s.unarchive_pane(p)).await?
            ))
        }
        methods::PANE_MOVE => server.move_pane(parse(params)?),
        methods::PANE_FOCUS => {
            let p: PaneParams = parse(params)?;
            server.focus_pane(p.pane)?;
            Ok(json!({}))
        }
        methods::FOLDER_LIST => Ok(json!(server.inner.lock().unwrap().state.folders())),
        methods::FOLDER_CREATE => Ok(json!(server.create_folder(parse(params)?)?)),
        methods::FOLDER_RENAME => Ok(json!(server.rename_folder(parse(params)?)?)),
        methods::FOLDER_SET_COLLAPSED => Ok(json!(server.set_folder_collapsed(parse(params)?)?)),
        methods::FOLDER_MOVE => server.move_folder(parse(params)?),
        methods::FOLDER_DELETE => {
            server.delete_folder(parse(params)?)?;
            Ok(json!({}))
        }
        methods::PANE_CLOSE => {
            let p: PaneParams = parse(params)?;
            run_blocking(server, move |s| s.close_pane(p.pane)).await?;
            Ok(json!({}))
        }
        _ => bail!("unknown method {method:?}"),
    }
}

async fn wait_for_status(server: Arc<Server>, params: WaitParams) -> Result<Value> {
    // Subscribe before checking, so a change between the two can't be missed.
    let mut events = server.events.subscribe();
    let current = server.pane_info(params.pane)?;
    if current.state == PaneState::Archived {
        return Err(pane_is_archived(params.pane));
    }
    if current.status == params.status {
        return Ok(json!(current));
    }

    let pane = json!(params.pane);
    let status = json!(params.status);
    let wait = async {
        loop {
            match events.recv().await {
                Ok(event) if event.data["pane"] == pane => match event.event.as_str() {
                    events::PANE_AGENT_STATUS_CHANGED if event.data["status"] == status => {
                        let info = server.pane_info(params.pane)?;
                        if info.state == PaneState::Archived {
                            return Err(pane_is_archived(params.pane));
                        }
                        return Ok(json!(info));
                    }
                    events::PANE_UPDATED => {
                        if server.pane_info(params.pane)?.state == PaneState::Archived {
                            return Err(pane_is_archived(params.pane));
                        }
                    }
                    events::PANE_EXITED | events::PANE_CLOSED => {
                        bail!("pane {} went away while waiting", params.pane)
                    }
                    _ => {}
                },
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let info = server.pane_info(params.pane)?;
                    if info.state == PaneState::Archived {
                        return Err(pane_is_archived(params.pane));
                    }
                    if info.status == params.status {
                        return Ok(json!(info));
                    }
                }
                Err(broadcast::error::RecvError::Closed) => bail!("server is shutting down"),
            }
        }
    };

    match params.timeout_ms {
        Some(ms) => tokio::time::timeout(Duration::from_millis(ms), wait)
            .await
            .map_err(|_| {
                anyhow!(
                    "timed out waiting for pane {} to be {:?}",
                    params.pane,
                    params.status
                )
            })?,
        None => wait.await,
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).context("invalid params")
}

fn to_response(id: u64, result: Result<Value>) -> ServerMessage {
    match result {
        Ok(value) => ok_response(id, value),
        Err(err) => error_response(id, err),
    }
}

fn ok_response(id: u64, result: Value) -> ServerMessage {
    ServerMessage::Response(Response {
        id,
        result: Some(result),
        error: None,
    })
}

fn error_response(id: u64, err: anyhow::Error) -> ServerMessage {
    ServerMessage::Response(Response {
        id,
        result: None,
        error: Some(format!("{err:#}")),
    })
}

/// The last `count` lines of `text`, ignoring trailing blank lines.
fn last_lines(text: &str, count: Option<usize>) -> String {
    let Some(count) = count else {
        return text.to_owned();
    };
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_lines_ignores_trailing_blank_lines() {
        assert_eq!(last_lines("a\nb\nc\n\n\n", Some(2)), "b\nc");
        assert_eq!(last_lines("a\nb", Some(10)), "a\nb");
        assert_eq!(last_lines("a\n", None), "a\n");
    }

    #[test]
    fn restore_returns_shell_launched_panes_to_their_shell() {
        let shell_agent = ResumeAction::CommandThenShell("claude --continue".into());
        assert_eq!(
            spawn_mode(&shell_agent),
            SpawnMode::CommandThenShell("claude --continue")
        );
        let direct_agent = ResumeAction::Command("claude --continue".into());
        assert_eq!(
            spawn_mode(&direct_agent),
            SpawnMode::Command("claude --continue")
        );
        assert_eq!(spawn_mode(&ResumeAction::Shell), SpawnMode::Shell);
        let direct = ResumeAction::Command("htop".into());
        assert_eq!(spawn_mode(&direct), SpawnMode::Command("htop"));
    }

    #[test]
    fn move_tells_absent_folder_from_top_level() {
        let folder = |params| parse::<MovePaneParams>(params).unwrap().folder;
        assert_eq!(folder(json!({ "pane": 1, "index": 0 })), None);
        assert_eq!(
            folder(json!({ "pane": 1, "index": 0, "folder": null })),
            Some(None)
        );
        assert_eq!(
            folder(json!({ "pane": 1, "index": 0, "folder": 2 })),
            Some(Some(2))
        );
    }

    #[test]
    fn focus_pane_expands_collapsed_folder_and_emits_event() {
        let server = Server::new(PathBuf::from("/tmp/aterm-test.sock"));
        let folder = server
            .create_folder(FolderNameParams {
                name: "work".into(),
            })
            .unwrap();
        server
            .set_folder_collapsed(SetFolderCollapsedParams {
                folder: folder.id,
                collapsed: true,
            })
            .unwrap();
        {
            let mut inner = server.inner.lock().unwrap();
            let id = inner.state.allocate_id();
            inner.state.insert(PaneInfo {
                id,
                auto_named: true,
                name: "sh".into(),
                command: "shell".into(),
                cwd: "/".into(),
                rows: 24,
                cols: 80,
                agent: None,
                status: AgentState::Unknown,
                status_since: 0,
                rule: None,
                folder: Some(folder.id),
                state: PaneState::Active,
                agent_session: None,
                agent_args: None,
                resume_command: None,
            });
        }
        let mut rx = server.events.subscribe();

        assert!(server.focus_pane(999).is_err());
        server.focus_pane(1).unwrap();

        let first = rx.try_recv().unwrap();
        assert_eq!(first.event, events::FOLDER_UPDATED);
        assert_eq!(first.data["info"]["collapsed"], false);

        let second = rx.try_recv().unwrap();
        assert_eq!(second.event, events::PANE_FOCUSED);
        assert_eq!(second.data["pane"], 1);

        server.focus_pane(1).unwrap();
        let third = rx.try_recv().unwrap();
        assert_eq!(third.event, events::PANE_FOCUSED);
        assert_eq!(third.data["pane"], 1);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn client_set_focus_registers_updates_and_lists_sorted_by_id() {
        let server = Arc::new(Server::new(PathBuf::from("/tmp/aterm-test.sock")));
        let first = server.register_client();
        let transient = server.register_client();
        let second = server.register_client();

        assert!(server.list_clients().is_empty());

        dispatch(
            &server,
            second.id,
            methods::CLIENT_SET_FOCUS,
            json!({ "tty": "/dev/ttys002", "pane": 2 }),
        )
        .await
        .unwrap();
        dispatch(
            &server,
            first.id,
            methods::CLIENT_SET_FOCUS,
            json!({ "tty": "/dev/ttys001", "pane": null }),
        )
        .await
        .unwrap();
        dispatch(
            &server,
            first.id,
            methods::CLIENT_SET_FOCUS,
            json!({ "tty": "/dev/ttys001", "pane": 1 }),
        )
        .await
        .unwrap();

        let listed: Vec<ClientInfo> = serde_json::from_value(
            dispatch(&server, transient.id, methods::CLIENT_LIST, json!({}))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            listed,
            vec![
                ClientInfo {
                    id: first.id,
                    tty: Some("/dev/ttys001".into()),
                    pane: Some(1),
                },
                ClientInfo {
                    id: second.id,
                    tty: Some("/dev/ttys002".into()),
                    pane: Some(2),
                },
            ]
        );
    }

    #[test]
    fn dropping_client_registration_removes_client_immediately() {
        let server = Arc::new(Server::new(PathBuf::from("/tmp/aterm-test.sock")));
        let first = server.register_client();
        let second = server.register_client();

        server.set_client_focus(
            first.id,
            ClientFocusParams {
                tty: Some("/dev/ttys001".into()),
                pane: Some(1),
            },
        );
        server.set_client_focus(
            second.id,
            ClientFocusParams {
                tty: None,
                pane: Some(2),
            },
        );
        assert_eq!(server.list_clients().len(), 2);

        drop(first);
        assert_eq!(
            server.list_clients(),
            vec![ClientInfo {
                id: second.id,
                tty: None,
                pane: Some(2),
            }]
        );

        drop(second);
        assert!(server.list_clients().is_empty());
    }
}
