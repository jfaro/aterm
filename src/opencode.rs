//! OpenCode sessions: which one a pane is running, and how to resume it.
//!
//! OpenCode records neither the session a TUI shows nor which TUI runs it.
//! The `aterm-session` TUI plugin (`plugins/opencode/aterm-session`) publishes
//! that as `<registry>/<pid>.json`, where the registry is
//! [`crate::paths::opencode_registry_dir`] and the pid is the TUI's.

use std::ffi::OsStr;
use std::path::Path;

use serde::Deserialize;

use crate::agent::LiveSession;
use crate::agent::SessionId;
use crate::detect::AgentState;
use crate::shell::shell_join;
use crate::shell::shell_split;

/// What the plugin publishes for one OpenCode TUI.
#[derive(Deserialize)]
struct Entry {
    /// `None` on the start screen, before any session exists. Parsed as a raw
    /// string so an unexpected id never discards `status`, `title`, or `args`.
    #[serde(rename = "sessionId")]
    session_id: Option<String>,

    /// `None` until OpenCode has titled the session.
    #[serde(default)]
    title: Option<String>,

    /// Command line arguments of the TUI process.
    #[serde(default)]
    args: Option<Vec<String>>,

    /// Agent state reported by the TUI (`working`, `blocked`, `idle`).
    #[serde(default)]
    status: Option<String>,
}

/// The entry of the OpenCode TUI among `pids`. `None` when the plugin is not
/// installed or no TUI among `pids` has published one.
fn entry(registry: &Path, pids: &[i32]) -> Option<Entry> {
    pids.iter().find_map(|pid| {
        let path = registry.join(format!("{pid}.json"));
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    })
}

/// The session the OpenCode TUI among `pids` shows right now.
pub fn live_session(registry: &Path, pids: &[i32]) -> LiveSession {
    match entry(registry, pids) {
        Some(Entry {
            session_id: Some(raw),
            ..
        }) => SessionId::try_from(raw).map_or(LiveSession::Unknown, LiveSession::Active),
        Some(Entry {
            session_id: None, ..
        }) => LiveSession::None,
        None => LiveSession::Unknown,
    }
}

/// The agent status reported by the OpenCode TUI among `pids`.
pub fn live_status(registry: &Path, pids: &[i32]) -> Option<AgentState> {
    match entry(registry, pids)?.status.as_deref() {
        Some("working") => Some(AgentState::Working),
        Some("blocked") => Some(AgentState::Blocked),
        Some("idle") => Some(AgentState::Idle),
        _ => None,
    }
}

/// Removes registry files whose OpenCode process is no longer alive.
pub fn prune_stale_entries(registry: &Path) {
    let Ok(entries) = std::fs::read_dir(registry) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let Some(pid) = path
            .file_stem()
            .and_then(OsStr::to_str)
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|&pid| pid > 0)
        else {
            continue;
        };
        // SAFETY: signal 0 checks whether `pid` exists without sending a signal.
        let missing = unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if missing {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Sanitized launch arguments reported by the OpenCode TUI among `pids`.
/// Session/prompt flags and URL credentials are stripped before persisting.
pub fn launch_args(registry: &Path, pids: &[i32]) -> Option<Vec<String>> {
    let args = entry(registry, pids)?.args?;
    Some(sanitize_flags(&args))
}

/// The title of `session`, shown by the OpenCode TUI among `pids`. `None`
/// until OpenCode has titled it, or when that TUI shows another session.
pub fn conversation_title(registry: &Path, pids: &[i32], session: &SessionId) -> Option<String> {
    let entry = entry(registry, pids)?;
    let shown = entry
        .session_id
        .and_then(|raw| SessionId::try_from(raw).ok())?;
    if &shown != session {
        return None;
    }
    entry.title
}

const CONVERSATION_FLAGS: [&str; 2] = ["c", "continue"];

const CONVERSATION_VALUE_FLAGS: [&str; 4] = ["s", "session", "p", "prompt"];

const KEPT_VALUE_FLAGS: [&str; 3] = ["server", "log-level", "completions"];

const SUBCOMMANDS: [&str; 19] = [
    "upgrade",
    "update",
    "uninstall",
    "acp",
    "api",
    "debug",
    "auth",
    "mcp",
    "plugin",
    "models",
    "stats",
    "mini",
    "run",
    "session",
    "service",
    "reload",
    "machine",
    "pair",
    "serve",
];

/// Whether `args` (everything after the `opencode` executable) invoke a
/// non-TUI subcommand such as `serve` or `run`.
pub fn is_subcommand_args(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            return false;
        }
        let Some(name) = flag_name(arg) else {
            return SUBCOMMANDS.contains(&arg);
        };
        if !arg.contains('=')
            && (CONVERSATION_VALUE_FLAGS.contains(&name) || KEPT_VALUE_FLAGS.contains(&name))
        {
            iter.next();
        }
    }
    false
}

/// Command that brings back an OpenCode pane's own session.
///
/// The launch flags are kept, minus any that select a session or carry a
/// prompt. They come from `launch_args`, as the TUI reported them, else from
/// `pane_command`. A `pane_command` that is not an `opencode` TUI launch
/// (such as `shell`, when `opencode` was typed into a shell) restores plain
/// `opencode`.
///
/// - Known id: `-s` it, keeping the same id.
/// - Otherwise no session flag: `--continue` would match another pane's
///   session in the same project and hijack it.
pub fn restore_command(
    session: Option<&SessionId>,
    pane_command: &str,
    launch_args: Option<&[String]>,
) -> String {
    let program = opencode_program(pane_command);
    let mut argv = match launch_args {
        Some(args) => launch_flags(&program, args),
        None => launch_argv(pane_command),
    };
    if let Some(id) = session {
        argv.insert(1, "-s".to_owned());
        argv.insert(2, id.to_string());
    }
    shell_join(&argv)
}

fn opencode_program(pane_command: &str) -> String {
    if let Some(words) = shell_split(pane_command)
        && let Some(program) = words.first()
        && Path::new(program).file_name() == Some("opencode".as_ref())
    {
        return program.clone();
    }
    "opencode".to_owned()
}

fn launch_argv(pane_command: &str) -> Vec<String> {
    let plain = || vec!["opencode".to_owned()];
    let Some(words) = shell_split(pane_command) else {
        return plain();
    };
    let Some((program, args)) = words.split_first() else {
        return plain();
    };
    if Path::new(program).file_name() != Some("opencode".as_ref()) {
        return plain();
    }
    launch_flags(program, args)
}

/// `program` with the launch flags among `args` that survive a restore.
fn launch_flags(program: &str, args: &[String]) -> Vec<String> {
    let mut argv = vec![program.to_owned()];
    argv.extend(sanitize_flags(args));
    argv
}

/// Strips session/prompt flags, subcommands, and URL credentials from `args`.
fn sanitize_flags(args: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let Some(name) = flag_name(arg) else {
            if SUBCOMMANDS.contains(&arg.as_str()) {
                return Vec::new();
            }
            kept.push(arg.clone());
            continue;
        };
        let has_value = arg.contains('=');
        if CONVERSATION_FLAGS.contains(&name) {
            continue;
        }
        if CONVERSATION_VALUE_FLAGS.contains(&name) {
            if !has_value {
                iter.next();
            }
            continue;
        }
        if name == "server" && has_value {
            if let Some((prefix, url)) = arg.split_once('=') {
                kept.push(format!("{prefix}={}", strip_url_credentials(url)));
            }
            continue;
        }
        kept.push(arg.clone());
        if !has_value
            && KEPT_VALUE_FLAGS.contains(&name)
            && let Some(value) = iter.next()
        {
            if name == "server" {
                kept.push(strip_url_credentials(value));
            } else {
                kept.push(value.clone());
            }
        }
    }
    kept
}

/// Removes `user:pass@` from a URL authority so credentials are never saved.
fn strip_url_credentials(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let authority_start = scheme_end + 3;
    let rest = &url[authority_start..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return url.to_owned();
    };
    format!("{}{}", &url[..authority_start], &rest[at + 1..])
}

/// The flag name of `arg` without leading dashes or `=value`. `None` for a
/// positional argument.
fn flag_name(arg: &str) -> Option<&str> {
    let name = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    Some(name.split_once('=').map_or(name, |(name, _)| name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "ses_da31779aeffeoahL7CeyadTFj8";
    const B: &str = "ses_da30ce44cffezATEb5Fpkk7aJl";

    fn id(id: &str) -> SessionId {
        SessionId::try_from(id.to_owned()).unwrap()
    }

    fn registry(test: &str, entries: &[(i32, &str)]) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aterm-opencode-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (pid, json) in entries {
            std::fs::write(dir.join(format!("{pid}.json")), json).unwrap();
        }
        dir
    }

    #[test]
    fn live_session_reads_the_entry_of_a_pid_in_the_group() {
        let dir = registry(
            "live",
            &[
                (
                    10,
                    &format!(
                        r#"{{"sessionId":"{A}","title":"Fix bug","args":["--auto"],"status":"working"}}"#
                    ),
                ),
                (
                    11,
                    &format!(r#"{{"sessionId":"{B}","title":"Fix bug","status":"blocked"}}"#),
                ),
                (12, r#"{"sessionId":null,"title":null,"status":"idle"}"#),
            ],
        );

        assert_eq!(live_session(&dir, &[1, 10, 2]), LiveSession::Active(id(A)));
        assert_eq!(live_session(&dir, &[11]), LiveSession::Active(id(B)));
        assert_eq!(live_session(&dir, &[12]), LiveSession::None);
        assert_eq!(live_session(&dir, &[99]), LiveSession::Unknown);
        assert_eq!(launch_args(&dir, &[10]), Some(vec!["--auto".to_owned()]));
        assert_eq!(launch_args(&dir, &[11]), None);
        assert_eq!(live_status(&dir, &[10]), Some(AgentState::Working));
        assert_eq!(live_status(&dir, &[11]), Some(AgentState::Blocked));
        assert_eq!(live_status(&dir, &[12]), Some(AgentState::Idle));
        assert_eq!(live_status(&dir, &[99]), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_session_ignores_an_entry_with_an_invalid_id_without_dropping_status() {
        let dir = registry(
            "invalid",
            &[(
                10,
                r#"{"sessionId":"../../x","title":null,"status":"working","args":["--auto","-p","secret"]}"#,
            )],
        );

        assert_eq!(live_session(&dir, &[10]), LiveSession::Unknown);
        assert_eq!(live_status(&dir, &[10]), Some(AgentState::Working));
        assert_eq!(launch_args(&dir, &[10]), Some(vec!["--auto".to_owned()]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launch_args_strips_prompts_and_server_credentials() {
        let dir = registry(
            "sanitize",
            &[(
                10,
                r#"{"sessionId":null,"args":["--auto","-p","secret","--server","http://user:pw@127.0.0.1:49374/api"]}"#,
            )],
        );

        assert_eq!(
            launch_args(&dir, &[10]),
            Some(vec![
                "--auto".to_owned(),
                "--server".to_owned(),
                "http://127.0.0.1:49374/api".to_owned(),
            ])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_keeps_explicit_opencode_binary_path_with_plugin_args() {
        let args = ["--auto"].map(str::to_owned);
        assert_eq!(
            restore_command(Some(&id(A)), "/opt/oc-dev/bin/opencode --auto", Some(&args)),
            format!("/opt/oc-dev/bin/opencode -s {A} --auto")
        );
    }

    #[test]
    fn subcommand_args_detects_non_tui_invocations() {
        assert!(is_subcommand_args(&["serve", "--port", "49500"]));
        assert!(is_subcommand_args(&["--auto", "run", "hello"]));
        assert!(is_subcommand_args(&["reload"]));
        assert!(!is_subcommand_args(&[]));
        assert!(!is_subcommand_args(&["--standalone", "--auto"]));
        assert!(!is_subcommand_args(&[
            "--server",
            "http://127.0.0.1:1",
            "/work"
        ]));
    }

    #[test]
    fn prune_stale_entries_drops_dead_pids_only() {
        let live_pid = std::process::id() as i32;
        let dead_pid = i32::MAX;
        let dir = registry(
            "prune",
            &[
                (live_pid, r#"{"sessionId":null,"title":null}"#),
                (dead_pid, r#"{"sessionId":null,"title":null}"#),
            ],
        );
        let tmp_file = dir.join(format!("{dead_pid}.json.tmp"));
        std::fs::write(&tmp_file, "{}").unwrap();

        prune_stale_entries(&dir);

        assert!(dir.join(format!("{live_pid}.json")).exists());
        assert!(!dir.join(format!("{dead_pid}.json")).exists());
        assert!(tmp_file.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conversation_title_belongs_to_the_session_the_tui_shows() {
        let dir = registry(
            "title",
            &[
                (10, &format!(r#"{{"sessionId":"{A}","title":"Fix bug"}}"#)),
                (11, &format!(r#"{{"sessionId":"{B}","title":null}}"#)),
            ],
        );

        assert_eq!(
            conversation_title(&dir, &[10], &id(A)).as_deref(),
            Some("Fix bug")
        );
        assert_eq!(conversation_title(&dir, &[10], &id(B)), None);
        assert_eq!(conversation_title(&dir, &[11], &id(B)), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_keeps_launch_flags_and_resumes_own_session() {
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "opencode --standalone --auto --server http://h:1",
                None
            ),
            format!("opencode -s {A} --standalone --auto --server http://h:1")
        );
    }

    #[test]
    fn restore_prefers_the_flags_the_tui_reported_over_the_pane_command() {
        let args = ["--standalone", "-c", "--model=x", "/work/my repo"].map(str::to_owned);

        assert_eq!(
            restore_command(Some(&id(A)), "shell", Some(&args)),
            format!("opencode -s {A} --standalone --model=x '/work/my repo'")
        );
        assert_eq!(
            restore_command(Some(&id(A)), "opencode --auto", Some(&[])),
            format!("opencode -s {A}")
        );
    }

    #[test]
    fn restore_replaces_session_and_prompt_flags() {
        for command in [
            "opencode -c --auto",
            "opencode --continue --auto",
            "opencode -s old --auto",
            "opencode --session=old --auto",
            "opencode --prompt 'fix bug' --auto",
            "opencode -p hi --auto",
        ] {
            assert_eq!(
                restore_command(Some(&id(A)), command, None),
                format!("opencode -s {A} --auto"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_without_a_session_never_continues() {
        assert_eq!(
            restore_command(None, "opencode -c --auto", None),
            "opencode --auto"
        );
        assert_eq!(restore_command(None, "shell", None), "opencode");
    }

    #[test]
    fn restore_from_shell_or_subcommand_launches_plain_opencode() {
        for command in [
            "shell",
            "opencode run 'fix bug'",
            "opencode --auto serve",
            "opencode --auto && echo hi",
            "FOO=1 opencode",
        ] {
            assert_eq!(
                restore_command(Some(&id(A)), command, None),
                format!("opencode -s {A}"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_keeps_the_start_directory() {
        assert_eq!(
            restore_command(Some(&id(A)), "opencode '/work/my repo' --auto", None),
            format!("opencode -s {A} '/work/my repo' --auto")
        );
    }
}
