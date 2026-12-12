use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use serde_json::Value;
use serde_json::json;

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

const FAKE_OPENCODE_SCRIPT: &str = r#"#!/bin/sh
set -eu
if [ "${FAKE_OC_TRAP_SIGNALS:-0}" = "1" ]; then
  trap '' HUP TERM
fi
STATE_DIR="$FAKE_OC_STATE_DIR"
mkdir -p "$STATE_DIR"

SID=""
PREV=""
for arg in "$@"; do
  if [ "$PREV" = "-s" ]; then
    SID="$arg"
    break
  fi
  PREV="$arg"
done

RESUMED=0
if [ -z "$SID" ]; then
  N=1
  while ! mkdir "$STATE_DIR/seq_$N" 2>/dev/null; do
    N=$((N + 1))
  done
  SID="ses_fake_${N}"
  TITLE="Task ${N}"
  printf '%s' "$TITLE" > "$STATE_DIR/${SID}.title"
else
  RESUMED=1
  TITLE=$(cat "$STATE_DIR/${SID}.title" 2>/dev/null || printf 'Resumed')
fi

printf '%s|%s|%s\n' "$$" "$(pwd)" "$*" >> "$STATE_DIR/invocations.log"

if [ "$RESUMED" = "1" ] && [ -n "${FAKE_OC_RESUME_DELAY:-}" ]; then
  sleep "$FAKE_OC_RESUME_DELAY"
fi

REG_DIR="${ATERM_SOCKET}.opencode"
mkdir -p "$REG_DIR"
ARGS_JSON="[]"
for arg in "$@"; do
  if [ "$arg" = "--auto" ]; then
    ARGS_JSON='["--auto"]'
  fi
done

TMP="$REG_DIR/$$.json.tmp"
printf '{"sessionId":"%s","title":"%s","args":%s,"status":"idle"}\n' "$SID" "$TITLE" "$ARGS_JSON" > "$TMP"
mv "$TMP" "$REG_DIR/$$.json"

sleep 300
"#;

/// Isolated workspace under `/tmp` (short path so macOS Unix socket 104-byte
/// limit is never exceeded) with automatic cleanup on drop.
struct TestEnv {
    root: PathBuf,
    socket: PathBuf,
    session_file: PathBuf,
    bin_dir: PathBuf,
    state_dir: PathBuf,
    work_dir: PathBuf,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let seq = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/at-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        let state_dir = root.join("oc-state");
        let work_dir = root.join("work");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let fake_oc = bin_dir.join("opencode");
        fs::write(&fake_oc, FAKE_OPENCODE_SCRIPT).unwrap();
        fs::set_permissions(&fake_oc, fs::Permissions::from_mode(0o755)).unwrap();

        let canonical_root = fs::canonicalize(&root).unwrap();
        Self {
            socket: root.join("s.sock"),
            session_file: root.join("session.json"),
            bin_dir: canonical_root.join("bin"),
            state_dir: canonical_root.join("oc-state"),
            work_dir: canonical_root.join("work"),
            root,
        }
    }

    fn start_server(&self, fresh: bool, extra_env: &[(&str, &str)]) -> TestServer {
        let existing_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let path = format!("{}:{existing_path}", self.bin_dir.display());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aterm"));
        cmd.arg("server");
        if fresh {
            cmd.arg("--fresh");
        }
        cmd.env("ATERM_SOCKET", &self.socket)
            .env("ATERM_SESSION_FILE", &self.session_file)
            .env("SHELL", "/bin/sh")
            .env("PATH", path)
            .env("FAKE_OC_STATE_DIR", &self.state_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("failed to spawn aterm server");

        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(&self.socket) {
                break stream;
            }
            assert!(
                Instant::now() < deadline,
                "aterm server did not bind {}",
                self.socket.display()
            );
            thread::sleep(Duration::from_millis(25));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        TestServer {
            child,
            client: RpcClient::from_stream(stream),
        }
    }

    fn invocations(&self) -> Vec<(i32, String, String)> {
        let log = self.state_dir.join("invocations.log");
        let Ok(contents) = fs::read_to_string(log) else {
            return Vec::new();
        };
        contents
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, '|');
                let pid = parts.next()?.parse::<i32>().ok()?;
                let cwd = parts.next()?.to_owned();
                let args = parts.next()?.to_owned();
                Some((pid, cwd, args))
            })
            .collect()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct RpcClient {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
}

impl RpcClient {
    fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).expect("connect to server socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        Self::from_stream(stream)
    }

    fn from_stream(stream: UnixStream) -> Self {
        let reader_stream = stream.try_clone().unwrap();
        Self {
            writer: stream,
            reader: BufReader::new(reader_stream),
            next_id: 0,
        }
    }

    fn call_raw(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "id": id, "method": method, "params": params });
        writeln!(self.writer, "{req}").unwrap();
        self.writer.flush().unwrap();

        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).expect("read response");
            assert!(n > 0, "server closed connection waiting for {method}");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error").and_then(Value::as_str) {
                    return Err(err.to_owned());
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.call_raw(method, params)
            .unwrap_or_else(|err| panic!("{method} failed: {err}"))
    }
}

struct TestServer {
    child: Child,
    client: RpcClient,
}

impl TestServer {
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.client.call(method, params)
    }

    fn call_raw(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.client.call_raw(method, params)
    }

    fn stop(mut self) {
        let _ = self.client.call_raw("server.stop", json!({}));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.child.try_wait().unwrap().is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("server did not exit after server.stop");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn sigkill(mut self) {
        let pid = self.child.id() as i32;
        // SAFETY: sending SIGKILL to our own spawned test child process.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 probes whether `pid` exists without sending a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn pid_is_esrch(pid: i32) -> bool {
    // SAFETY: signal 0 probes whether `pid` exists without sending a signal.
    let err = unsafe { libc::kill(pid, 0) };
    err == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn wait_until<T>(timeout: Duration, mut pred: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = pred() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_opencode(server: &mut TestServer, pane: u64) -> Value {
    wait_until(Duration::from_secs(10), || {
        let info = server.call("pane.get", json!({ "pane": pane }));
        let is_oc = info["agent"].as_str() == Some("opencode");
        let has_session = info["agent_session"].as_str().is_some();
        let has_title = info["name"]
            .as_str()
            .is_some_and(|n| n.starts_with("Task "));
        (is_oc && has_session && has_title).then_some(info)
    })
}

#[test]
fn archive_kills_shell_and_foreground_child_and_blocks_pty_rpcs() {
    let env = TestEnv::new("kill");
    let mut server = env.start_server(true, &[]);

    let created = server.call(
        "pane.create",
        json!({ "cwd": env.work_dir.display().to_string(), "rows": 24, "cols": 80 }),
    );
    let pane = created["id"].as_u64().unwrap();

    let pid_file = env.root.join("child.pid");
    let cmd = format!(
        "sh -c 'echo $$ > \"{}\"; exec sleep 300'",
        pid_file.display()
    );
    server.call("pane.send_text", json!({ "pane": pane, "text": cmd }));
    server.call("pane.send_keys", json!({ "pane": pane, "keys": ["enter"] }));

    let child_pid: i32 = wait_until(Duration::from_secs(5), || {
        fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    });
    assert!(
        pid_alive(child_pid),
        "child pid {child_pid} should be alive"
    );

    let archived = server.call("pane.archive", json!({ "pane": pane }));
    assert_eq!(archived["state"], "archived");
    assert!(
        pid_is_esrch(child_pid),
        "foreground child pid {child_pid} must be dead (ESRCH) after archive"
    );

    // PTY RPCs and agent.wait fail fast on an archived pane.
    for (method, params) in [
        ("pane.read", json!({ "pane": pane })),
        ("pane.send_text", json!({ "pane": pane, "text": "hi" })),
        ("pane.send_keys", json!({ "pane": pane, "keys": ["enter"] })),
        ("pane.paste", json!({ "pane": pane, "text": "hi" })),
        (
            "agent.wait",
            json!({ "pane": pane, "status": "idle", "timeout_ms": 5000 }),
        ),
    ] {
        assert!(
            server.call_raw(method, params).is_err(),
            "{method} should fail on archived pane"
        );
    }

    // pane.resize succeeds and updates stored rows/cols while archived.
    let resized = server.call(
        "pane.resize",
        json!({ "pane": pane, "rows": 42, "cols": 132 }),
    );
    assert_eq!(resized["rows"], 42);
    assert_eq!(resized["cols"], 132);
    let fetched = server.call("pane.get", json!({ "pane": pane }));
    assert_eq!(fetched["rows"], 42);
    assert_eq!(fetched["cols"], 132);

    server.stop();
}

#[test]
fn unarchive_resumes_exact_opencode_session_and_preserves_title() {
    let env = TestEnv::new("resume");
    let mut server = env.start_server(true, &[("FAKE_OC_RESUME_DELAY", "0.4")]);

    let created = server.call(
        "pane.create",
        json!({
            "command": "opencode --auto",
            "cwd": env.work_dir.display().to_string(),
            "rows": 24,
            "cols": 80,
        }),
    );
    let pane = created["id"].as_u64().unwrap();

    let detected = wait_for_opencode(&mut server, pane);
    let session_id = detected["agent_session"].as_str().unwrap().to_owned();
    let title = detected["name"].as_str().unwrap().to_owned();
    let first_inv = env.invocations();
    assert_eq!(first_inv.len(), 1);
    let first_pid = first_inv[0].0;
    assert!(pid_alive(first_pid));

    let archived = server.call("pane.archive", json!({ "pane": pane }));
    assert_eq!(archived["state"], "archived");
    assert_eq!(archived["agent"], "opencode");
    assert_eq!(archived["agent_session"], session_id);
    assert_eq!(
        archived["resume_command"],
        format!("opencode -s {session_id} --auto")
    );
    assert!(
        pid_is_esrch(first_pid),
        "fake opencode must exit on archive"
    );

    server.call(
        "pane.resize",
        json!({ "pane": pane, "rows": 37, "cols": 111 }),
    );

    let woke = server.call("pane.unarchive", json!({ "pane": pane, "shell": false }));
    assert_eq!(woke["state"], "active");
    assert_eq!(woke["name"], title);
    assert_eq!(woke["rows"], 37);
    assert_eq!(woke["cols"], 111);
    assert!(woke.get("resume_command").is_none());

    // Poll while fake opencode delays writing its sidecar to ensure the title
    // never flashes to "shell" or "opencode".
    for _ in 0..8 {
        let info = server.call("pane.get", json!({ "pane": pane }));
        assert_eq!(info["name"], title, "title flashed while resuming: {info}");
        thread::sleep(Duration::from_millis(50));
    }

    let resumed = wait_for_opencode(&mut server, pane);
    assert_eq!(resumed["state"], "active");
    assert_eq!(resumed["name"], title);
    assert_eq!(resumed["agent_session"], session_id);

    let invocations = env.invocations();
    assert_eq!(invocations.len(), 2);
    let (_, cwd, args) = &invocations[1];
    assert_eq!(
        fs::canonicalize(cwd).unwrap(),
        fs::canonicalize(&env.work_dir).unwrap()
    );
    assert_eq!(args, &format!("-s {session_id} --auto"));

    server.stop();
}

#[test]
fn unarchive_to_plain_shell_skips_agent_resume_and_clears_metadata() {
    let env = TestEnv::new("shell");
    let mut server = env.start_server(true, &[]);

    let created = server.call(
        "pane.create",
        json!({
            "command": "opencode --auto",
            "cwd": env.work_dir.display().to_string(),
        }),
    );
    let pane = created["id"].as_u64().unwrap();
    wait_for_opencode(&mut server, pane);
    assert_eq!(env.invocations().len(), 1);

    server.call("pane.archive", json!({ "pane": pane }));
    let woke = server.call("pane.unarchive", json!({ "pane": pane, "shell": true }));
    assert_eq!(woke["state"], "active");
    assert!(woke["agent"].is_null());
    assert!(woke["agent_session"].is_null());

    server.call(
        "pane.send_text",
        json!({ "pane": pane, "text": "echo PLAIN_SHELL_READY" }),
    );
    server.call("pane.send_keys", json!({ "pane": pane, "keys": ["enter"] }));

    wait_until(Duration::from_secs(5), || {
        let read = server.call("pane.read", json!({ "pane": pane }));
        read["text"]
            .as_str()
            .is_some_and(|t| t.contains("PLAIN_SHELL_READY"))
            .then_some(())
    });

    assert_eq!(
        env.invocations().len(),
        1,
        "fake opencode must not be invoked when unarchiving to plain shell"
    );

    server.stop();
}

#[test]
fn server_stop_and_restart_preserves_active_seen_and_archived_panes() {
    let env = TestEnv::new("restart");
    let mut server = env.start_server(true, &[]);

    let folder = server.call("folder.create", json!({ "name": "work" }));
    let folder_id = folder["id"].as_u64().unwrap();
    let cwd_str = env.work_dir.display().to_string();

    // 1: Active fake-opencode pane.
    let p_active = server.call(
        "pane.create",
        json!({ "command": "opencode --auto", "cwd": cwd_str, "folder": folder_id }),
    )["id"]
        .as_u64()
        .unwrap();
    let info_active = wait_for_opencode(&mut server, p_active);

    // 2: Seen fake-opencode pane.
    let p_seen = server.call(
        "pane.create",
        json!({ "command": "opencode --auto", "cwd": cwd_str, "folder": folder_id }),
    )["id"]
        .as_u64()
        .unwrap();
    let info_seen = wait_for_opencode(&mut server, p_seen);
    let seen_res = server.call("pane.set_seen", json!({ "pane": p_seen, "seen": true }));
    assert_eq!(seen_res["state"], "seen");

    // 3: Archived shell-launched fake-opencode pane (auto_named: true).
    let p_arch_shell = server.call(
        "pane.create",
        json!({ "cwd": cwd_str, "folder": folder_id }),
    )["id"]
        .as_u64()
        .unwrap();
    server.call(
        "pane.send_text",
        json!({ "pane": p_arch_shell, "text": "opencode --auto" }),
    );
    server.call(
        "pane.send_keys",
        json!({ "pane": p_arch_shell, "keys": ["enter"] }),
    );
    wait_for_opencode(&mut server, p_arch_shell);
    let info_arch_shell = server.call("pane.archive", json!({ "pane": p_arch_shell }));
    assert_eq!(info_arch_shell["state"], "archived");
    assert_eq!(info_arch_shell["auto_named"], true);

    // 4: Archived direct-command fake-opencode pane (command != "shell").
    let p_arch_direct = server.call(
        "pane.create",
        json!({ "command": "opencode --auto", "cwd": cwd_str, "folder": folder_id }),
    )["id"]
        .as_u64()
        .unwrap();
    wait_for_opencode(&mut server, p_arch_direct);
    let info_arch_direct = server.call("pane.archive", json!({ "pane": p_arch_direct }));
    assert_eq!(info_arch_direct["state"], "archived");
    assert_ne!(info_arch_direct["command"], "shell");

    assert_eq!(env.invocations().len(), 4);
    server.stop();

    // Inspect saved v2 session.json: derived resume_command is never persisted.
    let saved: Value = serde_json::from_slice(&fs::read(&env.session_file).unwrap()).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["panes"].as_array().unwrap().len(), 4);
    for saved_pane in saved["panes"].as_array().unwrap() {
        assert!(
            saved_pane.get("resume_command").is_none(),
            "session.json must not store derived resume_command: {saved_pane}"
        );
    }

    // Start a fresh server process restoring the same session file.
    let mut server2 = env.start_server(false, &[]);

    // Active and Seen panes respawn (2 new invocations = 6 total).
    wait_until(Duration::from_secs(10), || {
        (env.invocations().len() >= 6).then_some(())
    });
    // Wait briefly to confirm archived panes do NOT spawn anything.
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        env.invocations().len(),
        6,
        "archived panes must not spawn processes on restore"
    );

    let panes = server2.call("pane.list", json!({}));
    let panes = panes.as_array().unwrap();
    assert_eq!(panes.len(), 4);

    assert_eq!(panes[0]["state"], "active");
    assert_eq!(panes[1]["state"], "seen");
    assert_eq!(panes[2]["state"], "archived");
    assert_eq!(panes[3]["state"], "archived");

    // Verify both archived panes kept exact metadata and freshly derived resume_command.
    for (restored, original) in [
        (&panes[2], &info_arch_shell),
        (&panes[3], &info_arch_direct),
    ] {
        assert_eq!(restored["name"], original["name"]);
        assert_eq!(restored["folder"], original["folder"]);
        assert_eq!(restored["cwd"], original["cwd"]);
        assert_eq!(restored["agent"], "opencode");
        assert_eq!(restored["agent_session"], original["agent_session"]);
        assert_eq!(restored["agent_args"], original["agent_args"]);
        assert_eq!(restored["resume_command"], original["resume_command"]);
    }

    // Active and seen panes kept their own sessions.
    assert_eq!(panes[0]["agent_session"], info_active["agent_session"]);
    assert_eq!(panes[1]["agent_session"], info_seen["agent_session"]);

    // Unarchiving each restored archived pane spawns its exact resume command.
    for (pane_val, expected_session) in [
        (
            &panes[2],
            info_arch_shell["agent_session"].as_str().unwrap(),
        ),
        (
            &panes[3],
            info_arch_direct["agent_session"].as_str().unwrap(),
        ),
    ] {
        let id = pane_val["id"].as_u64().unwrap();
        let before = env.invocations().len();
        let woke = server2.call("pane.unarchive", json!({ "pane": id, "shell": false }));
        assert_eq!(woke["state"], "active");
        wait_until(Duration::from_secs(5), || {
            (env.invocations().len() > before).then_some(())
        });
        let invs = env.invocations();
        assert_eq!(
            invs.last().unwrap().2,
            format!("-s {expected_session} --auto")
        );
    }

    server2.stop();
}

#[test]
fn sigkill_crash_recovery_preserves_archived_pane_without_spawning() {
    let env = TestEnv::new("sigkill");
    let mut server = env.start_server(true, &[]);

    let pane = server.call(
        "pane.create",
        json!({
            "command": "opencode --auto",
            "cwd": env.work_dir.display().to_string(),
        }),
    )["id"]
        .as_u64()
        .unwrap();
    let detected = wait_for_opencode(&mut server, pane);
    let session_id = detected["agent_session"].as_str().unwrap().to_owned();

    let archived = server.call("pane.archive", json!({ "pane": pane }));
    assert_eq!(archived["state"], "archived");
    assert_eq!(env.invocations().len(), 1);

    // Immediately SIGKILL well before the 10s autosave.
    server.sigkill();

    let mut server2 = env.start_server(false, &[]);
    thread::sleep(Duration::from_millis(400));

    let panes = server2.call("pane.list", json!({}));
    let panes = panes.as_array().unwrap();
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0]["state"], "archived");
    assert_eq!(panes[0]["agent"], "opencode");
    assert_eq!(panes[0]["agent_session"], session_id);
    assert_eq!(
        env.invocations().len(),
        1,
        "archived pane restored after SIGKILL must not spawn a process"
    );

    server2.stop();
}

#[test]
fn agent_wait_aborts_promptly_when_pane_is_archived_while_waiting() {
    let env = TestEnv::new("wait");
    let mut server = env.start_server(true, &[]);

    let pane = server.call(
        "pane.create",
        json!({ "cwd": env.work_dir.display().to_string() }),
    )["id"]
        .as_u64()
        .unwrap();

    let socket = env.socket.clone();
    let waiter = thread::spawn(move || {
        let mut client = RpcClient::connect(&socket);
        let start = Instant::now();
        let res = client.call_raw(
            "agent.wait",
            json!({ "pane": pane, "status": "idle", "timeout_ms": 15000 }),
        );
        (res, start.elapsed())
    });

    thread::sleep(Duration::from_millis(200));
    server.call("pane.archive", json!({ "pane": pane }));

    let (result, elapsed) = waiter.join().expect("waiter thread panicked");
    assert!(
        result.is_err(),
        "agent.wait should fail when pane is archived"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "agent.wait took too long to abort: {elapsed:?}"
    );

    server.stop();
}

#[test]
fn concurrent_set_seen_and_archive_writes_valid_session_json() {
    let env = TestEnv::new("concurrent-save");
    let mut server = env.start_server(true, &[]);

    let mut panes = Vec::new();
    for _ in 0..8 {
        let id = server.call(
            "pane.create",
            json!({ "cwd": env.work_dir.display().to_string() }),
        )["id"]
            .as_u64()
            .unwrap();
        panes.push(id);
    }

    let handles: Vec<_> = panes
        .iter()
        .enumerate()
        .map(|(idx, &pane)| {
            let socket = env.socket.clone();
            thread::spawn(move || {
                let mut client = RpcClient::connect(&socket);
                for step in 0..5 {
                    client.call(
                        "pane.set_seen",
                        json!({ "pane": pane, "seen": step % 2 == 0 }),
                    );
                }
                if idx % 2 == 0 {
                    client.call("pane.archive", json!({ "pane": pane }));
                } else {
                    client.call("pane.set_seen", json!({ "pane": pane, "seen": true }));
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().expect("client thread panicked");
    }

    let saved: Value = serde_json::from_slice(&fs::read(&env.session_file).unwrap())
        .expect("session.json must parse cleanly after concurrent saves");
    let saved_panes = saved["panes"].as_array().unwrap();
    assert_eq!(saved_panes.len(), panes.len());
    for (idx, pane_val) in saved_panes.iter().enumerate() {
        let expected = if idx % 2 == 0 { "archived" } else { "seen" };
        assert_eq!(
            pane_val["state"], expected,
            "pane {idx} final state mismatch"
        );
    }

    let leftover_tmps: Vec<_> = fs::read_dir(&env.root)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("tmp"))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "unexpected leftover temp files: {leftover_tmps:?}"
    );

    server.stop();
}

#[test]
fn archived_pane_cwd_survives_restart_while_directory_is_missing() {
    let env = TestEnv::new("missing-cwd");
    let ephemeral_dir = env.work_dir.join("ephemeral-worktree");
    fs::create_dir_all(&ephemeral_dir).unwrap();
    let ephemeral_str = ephemeral_dir.display().to_string();

    let mut server = env.start_server(true, &[]);
    let pane = server.call("pane.create", json!({ "cwd": ephemeral_str }))["id"]
        .as_u64()
        .unwrap();
    let archived = server.call("pane.archive", json!({ "pane": pane }));
    assert_eq!(archived["state"], "archived");
    assert_eq!(archived["cwd"], ephemeral_str);
    server.stop();

    // Remove the directory before restarting the server.
    fs::remove_dir_all(&ephemeral_dir).unwrap();
    assert!(!ephemeral_dir.exists());

    let mut server2 = env.start_server(false, &[]);
    let panes = server2.call("pane.list", json!({}));
    let restored = &panes.as_array().unwrap()[0];
    assert_eq!(restored["state"], "archived");
    assert_eq!(
        restored["cwd"], ephemeral_str,
        "archived pane cwd must survive restart even while directory is absent"
    );

    // Recreate the directory, then unarchive and verify the shell starts inside it.
    fs::create_dir_all(&ephemeral_dir).unwrap();
    let restored_id = restored["id"].as_u64().unwrap();
    let woke = server2.call(
        "pane.unarchive",
        json!({ "pane": restored_id, "shell": false }),
    );
    assert_eq!(woke["state"], "active");
    assert_eq!(woke["cwd"], ephemeral_str);

    let pwd_file = env.root.join("woke.pwd");
    server2.call(
        "pane.send_text",
        json!({ "pane": restored_id, "text": format!("pwd > \"{}\"", pwd_file.display()) }),
    );
    server2.call(
        "pane.send_keys",
        json!({ "pane": restored_id, "keys": ["enter"] }),
    );
    let actual_cwd = wait_until(Duration::from_secs(5), || {
        fs::read_to_string(&pwd_file)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    });
    assert_eq!(
        fs::canonicalize(&actual_cwd).unwrap(),
        fs::canonicalize(&ephemeral_dir).unwrap()
    );

    server2.stop();
}

#[test]
fn archive_sigkill_escalation_and_immediate_unarchive_keeps_agent_wait_working() {
    let env = TestEnv::new("trap-unarchive");
    let mut server = env.start_server(true, &[("FAKE_OC_TRAP_SIGNALS", "1")]);

    let pane = server.call(
        "pane.create",
        json!({
            "command": "opencode --auto",
            "cwd": env.work_dir.display().to_string(),
        }),
    )["id"]
        .as_u64()
        .unwrap();
    wait_for_opencode(&mut server, pane);
    let first_pid = env.invocations()[0].0;
    assert!(pid_alive(first_pid));

    // Archive on one connection while another immediately unarchives and calls agent.wait
    // as soon as state flips to archived (before the 300ms SIGKILL escalation finishes).
    let archive_socket = env.socket.clone();
    let archiver = thread::spawn(move || {
        let mut client = RpcClient::connect(&archive_socket);
        client.call("pane.archive", json!({ "pane": pane }))
    });

    let wake_socket = env.socket.clone();
    let waker = thread::spawn(move || {
        let mut client = RpcClient::connect(&wake_socket);
        wait_until(Duration::from_secs(5), || {
            let info = client.call("pane.get", json!({ "pane": pane }));
            (info["state"] == "archived").then_some(())
        });
        let woke = client.call("pane.unarchive", json!({ "pane": pane, "shell": false }));
        let waited = client.call(
            "agent.wait",
            json!({ "pane": pane, "status": "idle", "timeout_ms": 10000 }),
        );
        (woke, waited)
    });

    let archived = archiver.join().expect("archiver thread panicked");
    let (woke, waited) = waker.join().expect("waker thread panicked");

    assert_eq!(archived["state"], "archived");
    assert!(
        pid_is_esrch(first_pid),
        "SIGKILL escalation must kill trap '' HUP TERM child {first_pid}"
    );
    assert_eq!(woke["state"], "active");
    assert_eq!(waited["state"], "active");
    assert_eq!(waited["status"], "idle");

    server.stop();
}

#[test]
fn archive_kills_background_job_in_pty_session() {
    let env = TestEnv::new("bg-job");
    let mut server = env.start_server(true, &[]);

    let pane = server.call(
        "pane.create",
        json!({ "cwd": env.work_dir.display().to_string() }),
    )["id"]
        .as_u64()
        .unwrap();

    let pid_file = env.root.join("bg.pid");
    let cmd = format!(
        "set -m; sh -c 'trap \"\" HUP TERM; echo $$ > \"{}\"; exec sleep 300' &",
        pid_file.display()
    );
    server.call("pane.send_text", json!({ "pane": pane, "text": cmd }));
    server.call("pane.send_keys", json!({ "pane": pane, "keys": ["enter"] }));

    let bg_pid: i32 = wait_until(Duration::from_secs(5), || {
        fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    });
    assert!(pid_alive(bg_pid), "background job {bg_pid} should be alive");

    let archived = server.call("pane.archive", json!({ "pane": pane }));
    assert_eq!(archived["state"], "archived");
    assert!(
        pid_is_esrch(bg_pid),
        "background job {bg_pid} in PTY session must exit on archive"
    );

    server.stop();
}

#[test]
fn plain_shell_auto_name_resets_after_unarchive_and_restart() {
    let env = TestEnv::new("shell-name");
    let mut server = env.start_server(true, &[]);

    let pane = server.call(
        "pane.create",
        json!({ "cwd": env.work_dir.display().to_string() }),
    )["id"]
        .as_u64()
        .unwrap();

    server.call(
        "pane.send_text",
        json!({ "pane": pane, "text": r#"printf '\033]2;vim notes.md\007'"# }),
    );
    server.call("pane.send_keys", json!({ "pane": pane, "keys": ["enter"] }));
    wait_until(Duration::from_secs(5), || {
        let info = server.call("pane.get", json!({ "pane": pane }));
        (info["name"] == "vim notes.md").then_some(())
    });

    // Archive keeps the captured name on the archived card.
    let archived = server.call("pane.archive", json!({ "pane": pane }));
    assert_eq!(archived["name"], "vim notes.md");

    // Unarchiving a plain shell does not pin the stale title.
    server.call("pane.unarchive", json!({ "pane": pane, "shell": false }));
    wait_until(Duration::from_secs(5), || {
        let info = server.call("pane.get", json!({ "pane": pane }));
        (info["name"] == "shell").then_some(())
    });

    // Same behavior across server stop & restart for a live plain shell.
    server.call(
        "pane.send_text",
        json!({ "pane": pane, "text": r#"printf '\033]2;vim notes.md\007'"# }),
    );
    server.call("pane.send_keys", json!({ "pane": pane, "keys": ["enter"] }));
    wait_until(Duration::from_secs(5), || {
        let info = server.call("pane.get", json!({ "pane": pane }));
        (info["name"] == "vim notes.md").then_some(())
    });
    server.stop();

    let mut server2 = env.start_server(false, &[]);
    let panes = server2.call("pane.list", json!({}));
    let restored_id = panes.as_array().unwrap()[0]["id"].as_u64().unwrap();
    wait_until(Duration::from_secs(5), || {
        let info = server2.call("pane.get", json!({ "pane": restored_id }));
        (info["name"] == "shell").then_some(())
    });

    server2.stop();
}

#[test]
fn server_stop_terminates_stubborn_panes_concurrently() {
    let env = TestEnv::new("stop-concurrent");
    let mut server = env.start_server(true, &[]);

    let mut pids = Vec::new();
    for i in 0..5 {
        let pid_file = env.root.join(format!("stubborn-{i}.pid"));
        let cmd = format!(
            "sh -c 'trap \"\" HUP TERM; echo $$ > \"{}\"; exec sleep 300'",
            pid_file.display()
        );
        server.call(
            "pane.create",
            json!({
                "command": cmd,
                "cwd": env.work_dir.display().to_string(),
            }),
        );
        let pid: i32 = wait_until(Duration::from_secs(5), || {
            fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse().ok())
        });
        assert!(pid_alive(pid), "stubborn child {pid} should be alive");
        pids.push(pid);
    }

    let start = Instant::now();
    server.stop();
    let elapsed = start.elapsed();

    for pid in pids {
        assert!(
            pid_is_esrch(pid),
            "stubborn child {pid} must be killed on server.stop"
        );
    }
    // Serial termination of 5 stubborn panes takes >= 5 * 300ms = 1500ms.
    assert!(
        elapsed < Duration::from_millis(1400),
        "server.stop should terminate panes concurrently, took {elapsed:?}"
    );
}
