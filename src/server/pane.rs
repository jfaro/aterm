//! Pane runtime: the PTY, the child process and the terminal emulator fed by it.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use portable_pty::Child;
use portable_pty::CommandBuilder;
use portable_pty::MasterPty;
use portable_pty::PtySize;
use portable_pty::native_pty_system;

use super::history;
use super::history::EraseScanner;
use super::history::History;
use super::sync::ChunkKind;
use super::sync::SyncBuffer;
use super::tabs::TabMove;
use super::tabs::TabScanner;
use crate::protocol::PaneId;

const SCROLLBACK_LINES: usize = 10_000;

/// How long [`PaneRuntime::drop`] waits after `SIGHUP`/`SIGTERM` before
/// escalating to `SIGKILL`.
const GRACEFUL_KILL_TIMEOUT: Duration = Duration::from_millis(300);

/// Bounded wait after `SIGKILL` so the child and its process group are reaped
/// before archive returns.
const FORCE_KILL_WAIT: Duration = Duration::from_millis(200);

const KILL_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub type PtyWriter = Arc<Mutex<Box<dyn Write + Send>>>;

#[derive(Default)]
struct InputState {
    sync: SyncBuffer,
    erase_scanner: EraseScanner,
    tab_scanner: TabScanner,
}

/// Emulated terminal state of one pane. Shared between the PTY reader thread
/// (which feeds it) and the server (which reads snapshots from it).
pub struct Terminal {
    /// Emulator state; locked briefly for every write and read.
    /// Keeps no scrollback itself; rows that scroll off go to `TerminalCallbacks::history`.
    parser: Mutex<vt100::Parser<TerminalCallbacks>>,

    /// Bumped after every chunk of output; observers compare it to detect change.
    output_seq: AtomicU64,

    /// Input stream scanners and synchronized-output buffer. Lock order: always
    /// acquire `input` before `parser`, never `parser` before `input`.
    input: Mutex<InputState>,
}

/// Something to do to the emulator just past a sequence vt100 doesn't fully
/// handle.
enum Fixup {
    ClearHistory,
    Tab(TabMove),
}

/// Captures what vt100 doesn't track itself: the window title, replies to
/// terminal queries that programs block on at startup, and the history.
struct TerminalCallbacks {
    title: String,
    replies: Vec<u8>,
    history: History,

    /// Reused buffer for the row being added to `history`.
    row_text: String,

    /// Whether DEC synchronized output (mode 2026) is currently set.
    sync_active: bool,
}

impl vt100::Callbacks for TerminalCallbacks {
    fn on_scroll(&mut self, row: vt100::capture::RowContents<'_>, alternate_screen: bool) {
        // The alternate screen keeps no history.
        if alternate_screen {
            return;
        }
        self.row_text.clear();
        let mut state = vt100::capture::BasicFormattedCaptureState::new();
        let _ = row.write_formatted_basic(&mut self.row_text, &mut state);
        let wrapped = !starts_new_line(&row, &mut state);
        self.history.push(&self.row_text, wrapped);
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first_param = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, i2, c, first_param) {
            // Device status report: cursor position (1-based).
            (None, None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.replies
                    .extend(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
            }
            // Device status report: terminal OK.
            (None, None, 'n', 5) => self.replies.extend(b"\x1b[0n"),
            // Primary device attributes: claim a VT220-class terminal.
            (None, None, 'c', 0) => self.replies.extend(b"\x1b[?62;22c"),
            // XTVERSION: terminal name and version.
            (Some(b'>'), None, 'q', 0) => self
                .replies
                .extend(concat!("\x1bP>|aterm ", env!("CARGO_PKG_VERSION"), "\x1b\\").as_bytes()),
            // DEC synchronized output (mode 2026).
            (Some(b'?'), None, 'h', 2026) => self.sync_active = true,
            (Some(b'?'), None, 'l', 2026) => self.sync_active = false,
            // DECRQM: request DEC private mode status.
            (Some(b'?'), Some(b'$'), 'p', mode) => {
                let status = dec_mode_status(screen, mode, self.sync_active);
                self.replies
                    .extend(format!("\x1b[?{mode};{status}$y").into_bytes());
            }
            _ => {}
        }
    }
}

/// DECRQM status code for a DEC private mode: `1` set, `2` reset, `0` unrecognized.
fn dec_mode_status(screen: &vt100::Screen, mode: u16, sync_active: bool) -> u8 {
    let set = match mode {
        1 => screen.application_cursor(),
        9 => screen.mouse_protocol_mode() == vt100::MouseProtocolMode::Press,
        25 => !screen.hide_cursor(),
        47 | 1049 => screen.alternate_screen(),
        1000 => screen.mouse_protocol_mode() == vt100::MouseProtocolMode::PressRelease,
        1002 => screen.mouse_protocol_mode() == vt100::MouseProtocolMode::ButtonMotion,
        1003 => screen.mouse_protocol_mode() == vt100::MouseProtocolMode::AnyMotion,
        1005 => screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Utf8,
        1006 => screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr,
        2004 => screen.bracketed_paste(),
        2026 => sync_active,
        _ => return 0,
    };
    if set { 1 } else { 2 }
}

/// Whether the row after `row` starts a new line rather than continuing a soft
/// wrap. vt100 only exposes this as the newline it writes before the next row,
/// so write `row` again with the same state and stop at the first output.
fn starts_new_line(
    row: &vt100::capture::RowContents<'_>,
    state: &mut vt100::capture::BasicFormattedCaptureState,
) -> bool {
    struct FirstOutput(bool);
    impl std::fmt::Write for FirstOutput {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            if s.is_empty() {
                return Ok(());
            }
            self.0 = s.starts_with('\n');
            Err(std::fmt::Error)
        }
    }
    let mut probe = FirstOutput(false);
    let _ = row.write_formatted_basic(&mut probe, state);
    probe.0
}

pub struct AnsiSnapshot {
    /// Bytes that redraw the viewed screen.
    pub ansi: Vec<u8>,

    /// Lines scrolled back into the history, after clamping.
    pub scrollback: usize,

    /// Whether the program is on the alternate screen, which has no history.
    pub alternate_screen: bool,
}

impl Terminal {
    fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: Mutex::new(vt100::Parser::new_with_callbacks(
                crate::non_zero(rows),
                crate::non_zero(cols),
                0,
                TerminalCallbacks {
                    title: String::new(),
                    replies: Vec::new(),
                    history: History::new(SCROLLBACK_LINES),
                    row_text: String::new(),
                    sync_active: false,
                },
            )),
            output_seq: AtomicU64::new(0),
            input: Mutex::default(),
        }
    }

    /// Feeds PTY output in and returns any replies owed to the program.
    fn process(&self, bytes: &[u8]) -> Vec<u8> {
        self.process_at(bytes, Instant::now())
    }

    /// Feeds PTY output stamped with `now`, buffering synchronized frames until
    /// `CSI ? 2026 l` or timeout.
    fn process_at(&self, bytes: &[u8], now: Instant) -> Vec<u8> {
        let mut input = self.input.lock().unwrap();
        let InputState {
            sync,
            erase_scanner,
            tab_scanner,
        } = &mut *input;
        let mut replies = Vec::new();
        sync.push(bytes, now, |slice, kind| {
            self.apply_slice(erase_scanner, tab_scanner, slice, kind, &mut replies);
        });
        replies
    }

    /// Flushes a buffered synchronized frame if its deadline has passed.
    pub fn flush_expired(&self) -> Vec<u8> {
        self.flush_expired_at(Instant::now())
    }

    /// Flushes a buffered synchronized frame whose deadline has passed as of `now`.
    fn flush_expired_at(&self, now: Instant) -> Vec<u8> {
        let mut input = self.input.lock().unwrap();
        match input.sync.flush_expired(now) {
            Some(buf) => self.apply_flushed(&mut input, &buf),
            None => Vec::new(),
        }
    }

    /// Flushes any buffered synchronized frame unconditionally.
    pub fn flush(&self) -> Vec<u8> {
        let mut input = self.input.lock().unwrap();
        match input.sync.flush() {
            Some(buf) => self.apply_flushed(&mut input, &buf),
            None => Vec::new(),
        }
    }

    fn apply_flushed(&self, input: &mut InputState, buf: &[u8]) -> Vec<u8> {
        if buf.is_empty() {
            self.parser.lock().unwrap().callbacks_mut().sync_active = false;
            return Vec::new();
        }
        let mut replies = Vec::new();
        self.apply_slice(
            &mut input.erase_scanner,
            &mut input.tab_scanner,
            buf,
            ChunkKind::ForcedFlush,
            &mut replies,
        );
        replies
    }

    /// Applies one byte slice through the scanners and emulator under a single
    /// `parser` lock hold, bumping `output_seq` once after releasing `parser`.
    fn apply_slice(
        &self,
        erase_scanner: &mut EraseScanner,
        tab_scanner: &mut TabScanner,
        bytes: &[u8],
        kind: ChunkKind,
        replies: &mut Vec<u8>,
    ) {
        let mut fixups: Vec<(usize, Fixup)> = erase_scanner
            .ends(bytes)
            .into_iter()
            .map(|end| (end, Fixup::ClearHistory))
            .collect();
        fixups.extend(
            tab_scanner
                .moves(bytes)
                .into_iter()
                .map(|(end, tab)| (end, Fixup::Tab(tab))),
        );
        fixups.sort_by_key(|(end, _)| *end);

        let mut parser = self.parser.lock().unwrap();
        let mut start = 0;
        for (end, fixup) in fixups {
            parser.process(&bytes[start..end]);
            match fixup {
                Fixup::ClearHistory => parser.callbacks_mut().history.clear(),
                Fixup::Tab(tab) => {
                    let (_, col) = parser.screen().cursor_position();
                    let (_, cols) = parser.screen().size();
                    let target = tab.target(col, cols.get());
                    parser.process(format!("\x1b[{}G", target + 1).as_bytes());
                }
            }
            start = end;
        }
        parser.process(&bytes[start..]);
        if matches!(kind, ChunkKind::ForcedFlush) {
            parser.callbacks_mut().sync_active = false;
        }
        replies.append(&mut parser.callbacks_mut().replies);
        drop(parser);
        self.output_seq.fetch_add(1, Ordering::Release);
    }

    pub fn output_seq(&self) -> u64 {
        self.output_seq.load(Ordering::Acquire)
    }

    pub fn text(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }

    /// Bytes that recreate the screen (contents, cursor, input modes) on a
    /// blank terminal of the same size, viewed `scrollback` lines up into the
    /// history. The offset is clamped to the history available.
    pub fn ansi(&self, scrollback: usize) -> AnsiSnapshot {
        let parser = self.parser.lock().unwrap();
        let screen = parser.screen();
        let history = &parser.callbacks().history;
        let alternate_screen = screen.alternate_screen();
        // The alternate screen has no history.
        let scrollback = if alternate_screen {
            0
        } else {
            scrollback.min(history.len())
        };
        let ansi = if scrollback == 0 {
            screen.state_formatted()
        } else {
            history_view(screen, history, scrollback)
        };
        AnsiSnapshot {
            ansi: ansi.into_bytes(),
            scrollback,
            alternate_screen,
        }
    }

    /// Window title set by the program via OSC 0/2.
    pub fn title(&self) -> String {
        self.parser.lock().unwrap().callbacks().title.clone()
    }

    /// Window title and visible rows, as consumed by detection.
    pub fn detection_snapshot(&self) -> (String, Vec<String>) {
        let parser = self.parser.lock().unwrap();
        let screen = parser.screen();
        let (_, cols) = screen.size();
        let lines = screen
            .rows(0, cols.get())
            .map(|row| row.trim_end().to_owned())
            .collect();
        (parser.callbacks().title.clone(), lines)
    }

    pub fn application_cursor(&self) -> bool {
        self.parser.lock().unwrap().screen().application_cursor()
    }

    /// Whether the program enabled bracketed paste (DEC mode 2004).
    pub fn bracketed_paste(&self) -> bool {
        self.parser.lock().unwrap().screen().bracketed_paste()
    }

    fn resize(&self, rows: u16, cols: u16) -> Vec<u8> {
        let mut input = self.input.lock().unwrap();
        let replies = input
            .sync
            .flush()
            .map(|buf| self.apply_flushed(&mut input, &buf))
            .unwrap_or_default();
        // Rows pushed off the top by a shrink go to the history.
        self.parser
            .lock()
            .unwrap()
            .set_size(crate::non_zero(rows), crate::non_zero(cols));
        drop(input);
        self.output_seq.fetch_add(1, Ordering::Release);
        replies
    }
}

/// Bytes that draw the screen `scrollback` rows up into `history`, on a blank
/// terminal of the same size: history rows on top, then the top of the live
/// screen. Soft-wrapped rows flow into the next row, as vt100 itself draws
/// them, so a client still joins them when copying.
fn history_view(screen: &vt100::Screen, history: &History, scrollback: usize) -> String {
    let (rows, cols) = screen.size();
    let (rows, cols) = (usize::from(rows.get()), cols.get());
    let from_history = scrollback.min(rows);
    let first = history.len() - scrollback;

    let mut out = String::from("\x1b[?25l\x1b[m\x1b[H\x1b[J");
    // The previous row filled the width and soft-wraps into this one.
    let mut flow = false;
    for i in 0..from_history {
        let (line, wrapped) = history.line(first + i);
        let clipped = history::clip(line, cols);
        if !flow {
            let _ = write!(out, "\x1b[{};1H", i + 1);
        }
        out.push_str("\x1b[m");
        out.push_str(clipped.text);
        if clipped.unclosed_hyperlink {
            out.push_str("\x1b]8;;\x1b\\");
        }
        // A row cut short by a narrower pane no longer continues into the next.
        flow = wrapped && clipped.width == cols && clipped.text.len() == line.len();
    }
    // vt100 draws a row that continues a wrap without moving the cursor first,
    // except the top row, which it draws as if nothing came before it. That only
    // lines up if the top row starts with a printed character.
    let top_starts_with_text = screen.cell(0, 0).is_some_and(|cell| cell.has_contents());
    for (r, row) in screen
        .rows_formatted(0, cols)
        .take(rows - from_history)
        .enumerate()
    {
        if !(flow && (r > 0 || top_starts_with_text)) {
            let _ = write!(out, "\x1b[{};1H", from_history + r + 1);
        }
        out.push_str("\x1b[m");
        out.push_str(&row);
        flow = screen.row_wrapped(r as u16);
    }
    out.push_str("\x1b[m\x1b]8;;\x1b\\");
    out.push_str(&screen.input_mode_formatted());
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum SpawnMode<'a> {
    Shell,
    Command(&'a str),
    /// A command line, then the user's interactive shell once it exits.
    CommandThenShell(&'a str),
}

impl SpawnMode<'_> {
    fn shell_line(&self, shell: &str) -> Option<String> {
        match self {
            Self::Shell => None,
            Self::Command(line) => Some((*line).to_owned()),
            Self::CommandThenShell(line) => {
                Some(format!("{line}; exec {}", crate::shell::shell_quote(shell)))
            }
        }
    }
}

pub struct SpawnSpec<'a> {
    pub id: PaneId,
    pub mode: SpawnMode<'a>,
    pub cwd: &'a Path,
    pub rows: u16,
    pub cols: u16,
    pub socket: PathBuf,
}

pub struct PaneRuntime {
    pub terminal: Arc<Terminal>,
    writer: PtyWriter,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    exited: bool,
    terminated: bool,
}

impl PaneRuntime {
    /// Starts `spec.mode` in a new PTY. A command runs via `$SHELL -c` so it
    /// gets the same PATH and quoting rules as typing it.
    pub fn spawn(spec: SpawnSpec) -> Result<Self> {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: spec.rows,
                cols: spec.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open pty")?;

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut command = CommandBuilder::new(&shell);
        if let Some(line) = spec.mode.shell_line(&shell) {
            command.args(["-c", &line]);
        }
        command.cwd(spec.cwd);
        command.env("TERM", "xterm-256color");
        if let Some(value) = default_force_hyperlink(std::env::var_os("FORCE_HYPERLINK").as_deref())
        {
            command.env("FORCE_HYPERLINK", value);
        }
        command.env("ATERM_PANE", spec.id.to_string());
        command.env("ATERM_SOCKET", &spec.socket);

        let child = pty
            .slave
            .spawn_command(command)
            .context("failed to spawn process")?;
        drop(pty.slave);

        let reader = pty.master.try_clone_reader()?;
        let writer: PtyWriter = Arc::new(Mutex::new(pty.master.take_writer()?));
        let terminal = Arc::new(Terminal::new(spec.rows, spec.cols));

        let thread_terminal = Arc::clone(&terminal);
        let thread_writer = Arc::clone(&writer);
        std::thread::Builder::new()
            .name(format!("pty-reader-{}", spec.id))
            .spawn(move || pump_output(reader, &thread_terminal, &thread_writer))?;

        Ok(Self {
            terminal,
            writer,
            master: pty.master,
            child,
            exited: false,
            terminated: false,
        })
    }

    pub fn writer(&self) -> PtyWriter {
        Arc::clone(&self.writer)
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let replies = self.terminal.resize(rows, cols);
        write_replies(&self.writer, &replies);
        Ok(())
    }

    /// Process group currently in the foreground of the PTY.
    pub fn foreground_pgid(&self) -> Option<i32> {
        self.master.process_group_leader()
    }

    /// OS pid of the pane's child, if it hasn't exited.
    pub fn pid(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// Exit code once the child has exited, without blocking.
    pub fn try_exit_code(&mut self) -> Option<u32> {
        let code = self
            .child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.exit_code());
        if code.is_some() {
            self.exited = true;
        }
        code
    }

    /// Terminates every runtime concurrently under a single graceful/force
    /// timeout window so stopping multiple stubborn panes does not serialize waits.
    pub fn terminate_all(mut runtimes: Vec<Self>) {
        Self::terminate_slice(&mut runtimes);
    }

    fn terminate_slice(runtimes: &mut [Self]) {
        if runtimes.iter().all(|rt| rt.exited || rt.terminated) {
            return;
        }

        let procs = all_pid_pgids();
        let targets: Vec<(usize, Vec<i32>)> = runtimes
            .iter()
            .enumerate()
            .filter(|(_, rt)| !rt.exited && !rt.terminated)
            .map(|(idx, rt)| (idx, rt.teardown_pgids(&procs)))
            .collect();

        for (_, pgids) in &targets {
            for &pgid in pgids {
                signal_group(pgid, libc::SIGHUP);
                signal_group(pgid, libc::SIGTERM);
            }
        }

        if !wait_all_until_gone(runtimes, &targets, GRACEFUL_KILL_TIMEOUT) {
            for (idx, pgids) in &targets {
                if is_runtime_gone(&mut runtimes[*idx], pgids) {
                    continue;
                }
                for &pgid in pgids {
                    if group_alive(pgid) {
                        signal_group(pgid, libc::SIGKILL);
                    }
                }
                if !runtimes[*idx].exited {
                    let _ = runtimes[*idx].child.kill();
                }
            }
            wait_all_until_gone(runtimes, &targets, FORCE_KILL_WAIT);
        }

        for (idx, _) in &targets {
            runtimes[*idx].terminated = true;
        }
    }

    fn teardown_pgids(&self, procs: &[(i32, i32)]) -> Vec<i32> {
        // SAFETY: `getpgrp` has no preconditions and cannot fail.
        let own_pgid = unsafe { libc::getpgrp() };
        let child_pid = self
            .child
            .process_id()
            .and_then(|pid| i32::try_from(pid).ok());
        let mut pgids = Vec::with_capacity(2);
        let mut push = |candidate: i32| {
            if candidate > 0 && candidate != own_pgid && !pgids.contains(&candidate) {
                pgids.push(candidate);
            }
        };
        if let Some(pgid) = self.foreground_pgid() {
            push(pgid);
        }
        if let Some(pid) = child_pid {
            push(pid);
            for &(other_pid, other_pgid) in procs {
                // SAFETY: `getsid` is a read-only syscall; errors return -1.
                if other_pid > 0 && unsafe { libc::getsid(other_pid) } == pid {
                    push(other_pgid);
                }
            }
        }
        pgids
    }
}

fn default_force_hyperlink(existing: Option<&OsStr>) -> Option<&'static str> {
    existing.is_none().then_some("1")
}

fn is_runtime_gone(rt: &mut PaneRuntime, pgids: &[i32]) -> bool {
    if !rt.exited && rt.child.try_wait().ok().flatten().is_some() {
        rt.exited = true;
    }
    rt.exited && pgids.iter().all(|&pgid| !group_alive(pgid))
}

fn wait_all_until_gone(
    runtimes: &mut [PaneRuntime],
    targets: &[(usize, Vec<i32>)],
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if targets
            .iter()
            .all(|(idx, pgids)| is_runtime_gone(&mut runtimes[*idx], pgids))
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(KILL_POLL_INTERVAL);
    }
}

/// Lists `(pid, pgid)` for live processes visible to `ps`.
fn all_pid_pgids() -> Vec<(i32, i32)> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,pgid="])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse::<i32>().ok()?;
            let pgid = parts.next()?.parse::<i32>().ok()?;
            Some((pid, pgid))
        })
        .collect()
}

fn signal_group(pgid: i32, signal: libc::c_int) {
    // SAFETY: caller verified `pgid > 0` and not our own process group.
    unsafe {
        libc::kill(-pgid, signal);
    }
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 probes the process group without delivering a signal.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

impl Drop for PaneRuntime {
    fn drop(&mut self) {
        Self::terminate_slice(std::slice::from_mut(self));
    }
}

/// The pane's current working directory, read live from `/proc`. `None` if
/// the process has exited.
#[cfg(target_os = "linux")]
pub fn live_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// The pane's current working directory, read from the kernel via
/// `proc_pidinfo`. `None` if the process has exited.
#[cfg(target_os = "macos")]
pub fn live_cwd(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: `info` points to `size` writable bytes. On success the kernel
    // fills the whole `proc_vnodepathinfo`.
    let written = unsafe {
        libc::proc_pidinfo(
            pid.try_into().ok()?,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    // The kernel does not promise a NUL, so bound the search by the buffer.
    let bytes = info.pvi_cdir.vip_path.as_flattened();
    let bytes = unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<u8>(), bytes.len()) };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let path = &bytes[..end];
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

/// Other systems have no portable way to read another process's cwd.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn live_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

/// Writes terminal query replies back to the child PTY if non-empty.
pub fn write_replies(writer: &PtyWriter, replies: &[u8]) {
    if replies.is_empty() {
        return;
    }
    let mut writer = writer.lock().unwrap();
    let _ = writer.write_all(replies).and_then(|_| writer.flush());
}

fn pump_output(mut reader: Box<dyn Read + Send>, terminal: &Terminal, writer: &PtyWriter) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => {
                let replies = terminal.flush();
                write_replies(writer, &replies);
                break;
            }
            Ok(n) => {
                let replies = terminal.process(&buf[..n]);
                write_replies(writer, &replies);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::time::Duration;
    use std::time::Instant;

    use super::super::sync::SYNC_TIMEOUT;
    use super::SCROLLBACK_LINES;
    use super::SpawnMode;
    use super::Terminal;
    use super::default_force_hyperlink;
    use crate::non_zero;

    /// Output covering what history views must reproduce: SGR colors (16, 256
    /// and RGB) left on across line ends, bold, italic, underline and inverse,
    /// backgrounds filled to the edge, wide characters, soft-wrapped lines,
    /// OSC 8 hyperlinks (combined with SGR and soft-wrapped across rows),
    /// tabs, blank lines, and an alternate-screen session that must stay out of
    /// the history.
    fn mixed_output(lines: usize, rows: usize, cols: usize) -> Vec<u8> {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let mut out = String::new();
        for i in 0..lines {
            let word = ["pane", "scrollback", "row", "cell", "agent", "build"][next(6) as usize];
            match next(14) {
                0 => out.push_str(&format!("{word} {i} plain text")),
                // Left on: colors the next lines too until a later reset.
                1 => out.push_str(&format!("\x1b[31m{word} red and left on")),
                2 => out.push_str(&format!("\x1b[1;38;5;{}m{word}\x1b[0m tail", next(256))),
                3 => out.push_str(&format!("\x1b[48;2;34;92;43m+ {word} filled\x1b[K\x1b[0m")),
                4 => out.push_str(&format!("构建 {word} ✅ 成功")),
                5 => {
                    let len = cols * (1 + next(3) as usize) + next(cols as u64) as usize;
                    let text: String = (0..len).map(|j| (b'a' + (j % 26) as u8) as char).collect();
                    out.push_str(&format!("\x1b[36m{text}\x1b[0m"));
                }
                // A wide character that lands on the right edge.
                6 => out.push_str(&format!("{}构x", "w".repeat(cols - 1))),
                7 => out.push_str(&format!("\x1b[3;4;7m{word}\x1b[23;24;27m normal")),
                8 => out.push_str(&format!("\t{word}\t\x1b[0m{i}")),
                9 => out.push_str(&"=".repeat(cols)),
                10 => {}
                // SGR combined with OSC 8, including an SGR reset mid-link.
                11 => out.push_str(&format!(
                    "\x1b]8;id=sgr{i};https://example.com/{word};n={i}\x1b\\\x1b[1;34m{word}\x1b[0m link\x1b]8;;\x1b\\ tail"
                )),
                // Soft-wrapped multiline OSC 8 hyperlink with explicit and synthesized IDs.
                12 => {
                    let len = cols + 1 + next(cols as u64) as usize;
                    let text: String = (0..len).map(|j| (b'a' + (j % 26) as u8) as char).collect();
                    if i.is_multiple_of(2) {
                        out.push_str(&format!(
                            "\x1b]8;id=wrap{i};https://example.com/wrap/{i}\x1b\\\x1b[32m{text}\x1b]8;;\x1b\\\x1b[0m"
                        ));
                    } else {
                        out.push_str(&format!(
                            "\x1b]8;;https://example.com/auto/{i}\x1b\\{text}\x1b]8;;\x1b\\"
                        ));
                    }
                }
                _ => out.push_str(&format!("\x1b[0m    {word} indented")),
            }
            out.push_str("\r\n");
            if i == lines / 2 {
                out.push_str("\x1b[?1049h\x1b[H");
                for j in 0..rows * 3 {
                    out.push_str(&format!("alternate {j}\r\n"));
                }
                out.push_str("\x1b[?1049l");
            }
        }
        out.into_bytes()
    }

    /// vt100 can keep history itself; it is the reference for history views.
    fn reference(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(non_zero(rows), non_zero(cols), SCROLLBACK_LINES)
    }

    fn feed(terminal: &Terminal, reference: &mut vt100::Parser, bytes: &[u8]) {
        // Odd chunk sizes split escape sequences across reads.
        for chunk in bytes.chunks(4093) {
            terminal.process(chunk);
            reference.process(chunk);
        }
    }

    /// Draws both sides' `pane.read` bytes the way the client does, on a fresh
    /// parser, and compares every cell, hyperlink, and soft-wrap flag at each offset.
    fn assert_history_views_match(terminal: &Terminal, reference: &mut vt100::Parser, step: usize) {
        let (rows, cols) = reference.screen().size();
        reference.screen_mut().set_scrollback(usize::MAX);
        let max = reference.screen().scrollback();
        reference.screen_mut().set_scrollback(0);
        assert_eq!(terminal.ansi(usize::MAX).scrollback, max);

        let draw = |bytes: &[u8]| {
            let mut client = vt100::Parser::new(rows, cols, 0);
            client.process(bytes);
            client
        };
        let mut diffs = Vec::new();
        let offsets = (0..=max)
            .step_by(step)
            .chain(max.saturating_sub(usize::from(rows.get()))..=max);
        for k in offsets {
            reference.screen_mut().set_scrollback(k);
            let want = draw(reference.screen().state_formatted().as_bytes());
            reference.screen_mut().set_scrollback(0);
            let snapshot = terminal.ansi(k);
            assert_eq!(snapshot.scrollback, k);
            let got = draw(&snapshot.ansi);
            let (want, got) = (want.screen(), got.screen());
            for row in 0..rows.get() {
                if want.row_wrapped(row) != got.row_wrapped(row) {
                    diffs.push(format!(
                        "offset {k} row {row}: wrapped {}",
                        want.row_wrapped(row)
                    ));
                }
                for col in 0..cols.get() {
                    let (a, b) = (want.cell(row, col).unwrap(), got.cell(row, col).unwrap());
                    let blank = |c: &vt100::Cell| c.contents().trim().is_empty();
                    let want_link = want.hyperlink(row, col);
                    let got_link = got.hyperlink(row, col);
                    // On a blank cell only the background, inverse and underline show.
                    let same = blank(a) == blank(b)
                        && (blank(a) || a.contents() == b.contents())
                        && a.bgcolor() == b.bgcolor()
                        && a.inverse() == b.inverse()
                        && a.underline() == b.underline()
                        && (blank(a)
                            || (a.fgcolor() == b.fgcolor()
                                && a.bold() == b.bold()
                                && a.dim() == b.dim()
                                && a.italic() == b.italic()))
                        && a.is_wide() == b.is_wide()
                        && want_link == got_link;
                    if !same {
                        diffs.push(format!(
                            "offset {k} row {row} col {col}: want {a:?} ({want_link:?}) got {b:?} ({got_link:?})"
                        ));
                    }
                }
            }
        }
        assert!(
            diffs.is_empty(),
            "{} differences, first: {:#?}",
            diffs.len(),
            &diffs[..diffs.len().min(5)]
        );
    }

    #[test]
    fn history_views_match_vt100s_own_scrollback() {
        let (rows, cols) = (6, 20);
        let terminal = Terminal::new(rows, cols);
        let mut reference = reference(rows, cols);
        feed(
            &terminal,
            &mut reference,
            &mixed_output(300, rows.into(), cols.into()),
        );
        assert_history_views_match(&terminal, &mut reference, 1);
    }

    #[test]
    fn history_views_match_at_full_size_past_the_line_limit() {
        let (rows, cols) = (77, 205);
        let terminal = Terminal::new(rows, cols);
        let mut reference = reference(rows, cols);
        feed(
            &terminal,
            &mut reference,
            &mixed_output(10_500, rows.into(), cols.into()),
        );
        assert_history_views_match(&terminal, &mut reference, 37);
    }

    #[test]
    fn history_views_match_after_narrowing() {
        let (rows, cols) = (8, 40);
        let terminal = Terminal::new(rows, cols);
        let mut reference = reference(rows, cols);
        feed(
            &terminal,
            &mut reference,
            &mixed_output(120, rows.into(), cols.into()),
        );
        terminal.resize(rows, 25);
        reference
            .screen_mut()
            .set_size(non_zero(rows), non_zero(25));
        feed(
            &terminal,
            &mut reference,
            &mixed_output(50, rows.into(), 25),
        );
        assert_history_views_match(&terminal, &mut reference, 1);
    }

    #[test]
    fn history_preserves_wrapped_osc8_hyperlinks_and_clips_without_bleed() {
        let terminal = Terminal::new(3, 12);
        terminal.process(
            b"\x1b]8;id=w1;https://wrap.example/path;a=1\x1b\\abcdefghijklmno\x1b]8;;\x1b\\\r\n\
              \x1b]8;;https://auto.example\x1b\\123456789012345\x1b]8;;\x1b\\\r\n\
              plain row\r\n\
              live 1\r\n\
              live 2\r\n\
              live 3",
        );

        let full = terminal.ansi(5);
        assert_eq!(full.scrollback, 5);
        let mut wide = vt100::Parser::new(non_zero(3), non_zero(12), 0);
        wide.process(&full.ansi);
        let wide_screen = wide.screen();
        assert_eq!(wide_screen.active_hyperlink(), None);
        assert!(wide_screen.row_wrapped(0));
        let explicit = vt100::Hyperlink::new("w1", "https://wrap.example/path;a=1");
        for col in 0..12 {
            assert_eq!(wide_screen.hyperlink(0, col), Some(&explicit));
        }
        for col in 0..3 {
            assert_eq!(wide_screen.hyperlink(1, col), Some(&explicit));
        }
        assert_eq!(wide_screen.hyperlink(1, 3), None);

        // Next wrapped link starts on row 2 and wraps onto row 3 (view at offset 3).
        let mid = terminal.ansi(3);
        let mut wide_mid = vt100::Parser::new(non_zero(3), non_zero(12), 0);
        wide_mid.process(&mid.ansi);
        let mid_screen = wide_mid.screen();
        assert_eq!(mid_screen.active_hyperlink(), None);
        assert!(mid_screen.row_wrapped(0));
        let auto_link = mid_screen
            .hyperlink(0, 0)
            .expect("synthesized link")
            .clone();
        assert_eq!(auto_link.uri(), "https://auto.example");
        assert!(!auto_link.id().is_empty());
        for col in 0..12 {
            assert_eq!(mid_screen.hyperlink(0, col), Some(&auto_link));
        }
        for col in 0..3 {
            assert_eq!(mid_screen.hyperlink(1, col), Some(&auto_link));
        }
        assert_eq!(mid_screen.hyperlink(1, 3), None);
        for col in 0..12 {
            assert_eq!(mid_screen.hyperlink(2, col), None);
        }

        // Narrowing clips stored OSC 8 rows mid-hyperlink without bleeding into later rows.
        terminal.resize(3, 6);
        let narrowed = terminal.ansi(3);
        let mut narrow = vt100::Parser::new(non_zero(3), non_zero(6), 0);
        narrow.process(&narrowed.ansi);
        let narrow_screen = narrow.screen();
        assert_eq!(narrow_screen.active_hyperlink(), None);
        assert!(!narrow_screen.row_wrapped(0));
        for col in 0..6 {
            assert_eq!(narrow_screen.hyperlink(0, col), Some(&auto_link));
        }
        for col in 0..3 {
            assert_eq!(narrow_screen.hyperlink(1, col), Some(&auto_link));
        }
        for col in 3..6 {
            assert_eq!(narrow_screen.hyperlink(1, col), None);
        }
        for col in 0..6 {
            assert_eq!(narrow_screen.hyperlink(2, col), None);
        }
    }

    /// vt100 0.16 drew a soft-wrapped history row that is now narrower than the
    /// pane with the next row run onto its end. Rows now stay as they were.
    #[test]
    fn widening_keeps_history_rows_apart() {
        let terminal = Terminal::new(2, 4);
        terminal.process(b"abcdefgh\r\nend\r\n");
        terminal.resize(2, 10);
        let mut client = vt100::Parser::new(non_zero(2), non_zero(10), 0);
        client.process(&terminal.ansi(3).ansi);
        let rows: Vec<String> = client.screen().rows(0, 10).collect();
        assert_eq!(rows, ["abcd", "efgh"]);
    }

    #[test]
    fn erase_saved_lines_clears_history() {
        let terminal = Terminal::new(3, 20);
        terminal.process(b"one\r\ntwo\r\nthree\r\nfour\r\n");
        assert_eq!(terminal.ansi(100).scrollback, 2);
        // What `clear` prints, split across reads, then more output.
        terminal.process(b"\x1b[H\x1b[2J\x1b[");
        terminal.process(b"3Jfive\r\nsix\r\nseven\r\neight");
        let snapshot = terminal.ansi(100);
        assert_eq!(snapshot.scrollback, 1);
        let view = String::from_utf8_lossy(&snapshot.ansi);
        assert!(view.contains("five") && !view.contains("two"), "{view:?}");
    }

    #[test]
    fn shrinking_the_height_moves_top_rows_into_history() {
        let terminal = Terminal::new(4, 20);
        terminal.process(b"one\r\ntwo\r\nthree\r\nfour");
        terminal.resize(2, 20);
        let (_, lines) = terminal.detection_snapshot();
        assert_eq!(lines, vec!["three", "four"]);
        let snapshot = terminal.ansi(2);
        assert_eq!(snapshot.scrollback, 2);
        assert!(String::from_utf8_lossy(&snapshot.ansi).contains("one"));
    }

    #[test]
    fn alternate_screen_has_no_history() {
        let terminal = Terminal::new(3, 20);
        terminal.process(b"a\r\nb\r\nc\r\nd\x1b[?1049h");
        let snapshot = terminal.ansi(5);
        assert!(snapshot.alternate_screen);
        assert_eq!(snapshot.scrollback, 0);
    }

    #[test]
    fn live_cwd_reads_this_process() {
        let cwd = super::live_cwd(std::process::id()).map(|p| p.canonicalize().unwrap());
        assert_eq!(
            cwd,
            Some(std::env::current_dir().unwrap().canonicalize().unwrap())
        );
    }

    #[test]
    fn moves_the_cursor_by_tab_stops() {
        let terminal = Terminal::new(2, 40);
        terminal.process(b"abcdefghijkl\x1b[");
        terminal.process(b"Z|\r\n\x1b[2I|");
        let replies = terminal.process(b"\x1b[6n");
        assert_eq!(terminal.text().lines().next(), Some("abcdefgh|jkl"));
        assert_eq!(replies, b"\x1b[2;18R");

        let wide = Terminal::new(2, 105);
        wide.process(&[b'x'; 105]);
        assert_eq!(wide.process(b"\x1b[Z\x1b[6n"), b"\x1b[1;97R");
    }

    #[test]
    fn answers_cursor_position_queries() {
        let terminal = Terminal::new(10, 40);
        let replies = terminal.process(b"\x1b[3;5Hhi\x1b[6n");
        assert_eq!(replies, b"\x1b[3;7R");
        assert!(terminal.text().contains("hi"));
    }

    #[test]
    fn answers_xtversion_queries() {
        let terminal = Terminal::new(10, 40);
        let expected = format!("\x1bP>|aterm {}\x1b\\", env!("CARGO_PKG_VERSION"));
        let replies = terminal.process(b"\x1b[>0q\x1b[>q\x1b[>1q");
        assert_eq!(replies, format!("{expected}{expected}").into_bytes());
    }

    #[test]
    fn default_force_hyperlink_respects_existing_env() {
        assert_eq!(default_force_hyperlink(None), Some("1"));
        assert_eq!(default_force_hyperlink(Some(OsStr::new("0"))), None);
        assert_eq!(default_force_hyperlink(Some(OsStr::new("false"))), None);
        assert_eq!(default_force_hyperlink(Some(OsStr::new(""))), None);
    }

    #[test]
    fn positions_with_hvp() {
        let terminal = Terminal::new(3, 10);
        terminal.process(b"\x1b[2;4fhi\x1b[1;1fok");
        let (_, lines) = terminal.detection_snapshot();
        assert_eq!(lines, vec!["ok", "   hi", ""]);

        // A sequence split across reads still lands.
        terminal.process(b"\x1b[3;");
        terminal.process(b"2fyo");
        let (_, lines) = terminal.detection_snapshot();
        assert_eq!(lines[2], " yo");
    }

    #[test]
    fn tracks_title_and_trims_rows() {
        let terminal = Terminal::new(3, 20);
        terminal.process(b"\x1b]2;working\x07hello   ");
        let (title, lines) = terminal.detection_snapshot();
        assert_eq!(title, "working");
        assert_eq!(lines, vec!["hello", "", ""]);
    }

    #[test]
    fn reads_scrollback_without_disturbing_the_live_screen() {
        let terminal = Terminal::new(2, 20);
        terminal.process(b"one\r\ntwo\r\nthree\r\nfour");

        let snapshot = terminal.ansi(1);
        assert_eq!(snapshot.scrollback, 1);
        assert!(String::from_utf8_lossy(&snapshot.ansi).contains("two"));
        assert_eq!(terminal.ansi(100).scrollback, 2);

        let (_, lines) = terminal.detection_snapshot();
        assert_eq!(lines, vec!["three", "four"]);
    }

    #[test]
    fn paste_follows_the_pane_bracketed_mode() {
        // The same path pane.paste uses: the pane's mode 2004 flag plus encode_paste.
        let terminal = Terminal::new(2, 20);
        let text = "one\ntwo";

        assert_eq!(
            crate::keys::encode_paste(text, terminal.bracketed_paste()),
            b"one\rtwo"
        );

        terminal.process(b"\x1b[?2004h");
        assert_eq!(
            crate::keys::encode_paste(text, terminal.bracketed_paste()),
            b"\x1b[200~one\rtwo\x1b[201~"
        );

        terminal.process(b"\x1b[?2004l");
        assert_eq!(
            crate::keys::encode_paste(text, terminal.bracketed_paste()),
            b"one\rtwo"
        );
    }

    #[test]
    fn command_then_shell_hands_the_pane_to_the_quoted_shell() {
        assert_eq!(
            SpawnMode::CommandThenShell("claude --continue").shell_line("/opt/my shell/fish"),
            Some("claude --continue; exec '/opt/my shell/fish'".to_owned())
        );
    }

    #[test]
    fn synchronized_output_holds_screen_and_seq_until_end() {
        let terminal = Terminal::new(4, 20);
        let t0 = Instant::now();
        terminal.process_at(b"before\x1b[?2026h", t0);
        let seq = terminal.output_seq();

        terminal.process_at(b"\x1b[2J\x1b[Hhalf", t0);
        assert_eq!(terminal.text(), "before");
        assert_eq!(terminal.output_seq(), seq);

        terminal.process_at(b" frame\x1b[?2026l", t0);
        assert_eq!(terminal.text(), "half frame");
        assert_eq!(terminal.output_seq(), seq + 1);

        // A complete synchronized frame increments output_seq once, not twice.
        terminal.process_at(b"\x1b[?2026h\x1b[2J\x1b[Hnext\x1b[?2026l", t0);
        assert_eq!(terminal.text(), "next");
        assert_eq!(terminal.output_seq(), seq + 2);
    }

    #[test]
    fn expired_synchronized_output_flushes_via_flush_expired_at() {
        let terminal = Terminal::new(4, 20);
        let t0 = Instant::now();
        terminal.process_at(b"before\x1b[?2026h\x1b[2J\x1b[Hstuck\x1b[?2026$p", t0);
        let seq = terminal.output_seq();

        assert!(
            terminal
                .flush_expired_at(t0 + SYNC_TIMEOUT - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(terminal.text(), "before");
        assert_eq!(terminal.output_seq(), seq);

        let replies = terminal.flush_expired_at(t0 + SYNC_TIMEOUT);
        assert_eq!(replies, b"\x1b[?2026;1$y");
        assert_eq!(terminal.text(), "stuck");
        assert_eq!(terminal.output_seq(), seq + 1);
        assert_eq!(
            terminal.process_at(b"\x1b[?2026$p", t0 + SYNC_TIMEOUT),
            b"\x1b[?2026;2$y"
        );
    }

    #[test]
    fn decrqm_reports_supported_modes_and_rejects_unknown() {
        let terminal = Terminal::new(4, 20);
        assert_eq!(
            terminal
                .process(b"\x1b[?2026$p\x1b[?2004$p\x1b[?1049$p\x1b[?25$p\x1b[?1$p\x1b[?2027$p"),
            b"\x1b[?2026;2$y\x1b[?2004;2$y\x1b[?1049;2$y\x1b[?25;1$y\x1b[?1;2$y\x1b[?2027;0$y"
        );

        assert_eq!(
            terminal.process(
                b"\x1b[?2004h\x1b[?1049h\x1b[?25l\x1b[?1h\x1b[?2004$p\x1b[?1049$p\x1b[?25$p\x1b[?1$p"
            ),
            b"\x1b[?2004;1$y\x1b[?1049;1$y\x1b[?25;2$y\x1b[?1;1$y"
        );

        assert_eq!(
            terminal.process(b"\x1b[?2026h\x1b[?2026$p\x1b[?2026l\x1b[?2026$p"),
            b"\x1b[?2026;1$y\x1b[?2026;2$y"
        );
    }
}
