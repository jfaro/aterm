//! OpenCode sessions: reading the TUI plugin registry, pruning stale entries,
//! filtering non-TUI subcommands, and resuming conversations.

use std::ffi::OsStr;
use std::path::Path;

use serde::Deserialize;

use crate::agent::LiveSession;
use crate::agent::SessionId;
use crate::detect::AgentState;
use crate::shell::shell_join;
use crate::shell::shell_split;

/// What the `aterm-session` plugin publishes for one OpenCode TUI.
#[derive(Deserialize)]
struct Entry {
    /// `None` on the start screen, before any session exists. Parsed as a raw
    /// string so an unexpected id never discards `status`, `title`, or `args`.
    #[serde(rename = "sessionId")]
    session_id: Option<String>,

    /// `None` until OpenCode has titled the session.
    #[serde(default)]
    title: Option<String>,

    /// Allowlisted launch arguments of the TUI process.
    #[serde(default)]
    args: Option<Vec<String>>,

    /// Agent state reported by the TUI (`working`, `blocked`, `idle`).
    #[serde(default)]
    status: Option<String>,
}

/// One atomic observation read from a running OpenCode TUI's plugin record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub session: LiveSession,
    pub title: Option<String>,
    pub args: Option<Vec<String>>,
    pub status: Option<AgentState>,
}

/// Reads one consistent observation from the first matching OpenCode TUI among
/// `pids`. Returns `None` when no plugin record exists.
pub fn observe(registry: &Path, pids: &[i32]) -> Option<Observation> {
    let entry = entry(registry, pids)?;
    let session = match entry.session_id {
        Some(raw) => SessionId::try_from(raw).map_or(LiveSession::Unknown, LiveSession::Active),
        None => LiveSession::None,
    };
    let title = match &session {
        LiveSession::Active(_) => entry.title,
        LiveSession::None | LiveSession::Unknown => None,
    };
    let args = entry.args.map(|args| sanitize_flags(&args, None));
    let status = match entry.status.as_deref() {
        Some("working") => Some(AgentState::Working),
        Some("blocked") => Some(AgentState::Blocked),
        Some("idle") => Some(AgentState::Idle),
        _ => None,
    };
    Some(Observation {
        session,
        title,
        args,
        status,
    })
}

fn entry(registry: &Path, pids: &[i32]) -> Option<Entry> {
    pids.iter().find_map(|pid| {
        let path = registry.join(format!("{pid}.json"));
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    })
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

const GLOBAL_BOOL_FLAGS: [&str; 12] = [
    "standalone",
    "no-standalone",
    "auto",
    "no-auto",
    "print-logs",
    "no-print-logs",
    "wizard",
    "no-wizard",
    "yolo",
    "no-yolo",
    "dangerously-skip-permissions",
    "no-dangerously-skip-permissions",
];

const GLOBAL_VALUE_FLAGS: [&str; 3] = ["server", "log-level", "completions"];

const BOOL_VALUES: [&str; 10] = [
    "true", "false", "yes", "no", "on", "off", "1", "0", "y", "n",
];

const SUBCOMMANDS: [&str; 20] = [
    "upgrade",
    "update",
    "uninstall",
    "acp",
    "api",
    "debug",
    "auth",
    "login",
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

fn is_bool_value(token: &str) -> bool {
    BOOL_VALUES
        .iter()
        .any(|value| token.eq_ignore_ascii_case(value))
}

/// Whether `tokens` (arguments after the `opencode` executable) invoke a
/// non-TUI subcommand such as `serve` or `run`.
///
/// Only known non-prompt flags are skipped before checking `SUBCOMMANDS`,
/// because `ps` flattens argv on whitespace and scanning past `--prompt`
/// could misread prompt words as subcommands.
pub fn is_subcommand_after_global_flags(tokens: &[&str]) -> bool {
    let mut iter = tokens.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            return false;
        }
        let Some(name) = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .map(|n| n.split_once('=').map_or(n, |(n, _)| n))
        else {
            return SUBCOMMANDS.contains(&arg);
        };
        let has_value = arg.contains('=');
        if GLOBAL_BOOL_FLAGS.contains(&name) {
            if !has_value && iter.peek().is_some_and(|next| is_bool_value(next)) {
                iter.next();
            }
            continue;
        }
        if GLOBAL_VALUE_FLAGS.contains(&name) {
            if !has_value {
                iter.next();
            }
            continue;
        }
        return false;
    }
    false
}

const SKIP_VALUE_FLAGS: [&str; 4] = ["prompt", "session", "log-level", "completions"];

const FALSE_VALUES: [&str; 5] = ["false", "no", "off", "0", "n"];

fn is_false_value(token: &str) -> bool {
    FALSE_VALUES
        .iter()
        .any(|value| token.eq_ignore_ascii_case(value))
}

/// Command that brings back an OpenCode pane's own session.
///
/// Keeps only allowlisted launch flags (`--standalone`, `--auto`, `--server`
/// without credentials, and an optional start directory) from `launch_args`
/// when reported by the plugin, else from `pane_command`. Never falls back to
/// `--continue`, which could hijack another pane's session.
pub fn restore_command(
    session: Option<&SessionId>,
    pane_command: &str,
    launch_args: Option<&[String]>,
    pane_cwd: &Path,
) -> String {
    let program = opencode_program(pane_command);
    let mut argv = vec![program];
    match launch_args {
        Some(args) => argv.extend(sanitize_flags(args, None)),
        None => {
            if let Some(words) = shell_split(pane_command)
                && let Some((prog, args)) = words.split_first()
                && Path::new(prog).file_name() == Some("opencode".as_ref())
            {
                argv.extend(sanitize_flags(args, Some(pane_cwd)));
            }
        }
    }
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
        let path = Path::new(program);
        // A relative path with `/` (like `./tools/opencode`) breaks if OpenCode
        // chdir'd to a positional project directory; fall back to `opencode`.
        if path.is_absolute() || !program.contains('/') {
            return program.clone();
        }
    }
    "opencode".to_owned()
}

/// Allowlists only flags worth replaying on restore (`--standalone`, `--auto`,
/// `--server` without credentials, and a start directory). Drops prompts,
/// sessions, bundled short flags, and unknown flags.
fn sanitize_flags(args: &[String], check_relative_under: Option<&Path>) -> Vec<String> {
    let mut kept = Vec::new();
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let (name, value) = match rest.split_once('=') {
                Some((name, val)) => (name, Some(val)),
                None => (rest, None),
            };
            if name == "standalone" || name == "auto" {
                let explicit =
                    value.or_else(|| iter.next_if(|next| is_bool_value(next)).map(String::as_str));
                if !explicit.is_some_and(is_false_value) {
                    kept.push(format!("--{name}"));
                }
                continue;
            }
            if name == "server" {
                let url = value.or_else(|| iter.next().map(String::as_str));
                if let Some(url) = url {
                    kept.push("--server".to_owned());
                    kept.push(strip_url_credentials(url));
                }
                continue;
            }
            if value.is_none()
                && (SKIP_VALUE_FLAGS.contains(&name)
                    || ((GLOBAL_BOOL_FLAGS.contains(&name)
                        || matches!(name, "continue" | "no-continue"))
                        && iter.peek().is_some_and(|next| is_bool_value(next))))
            {
                iter.next();
            }
            continue;
        }
        if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
            if !short.contains('=') {
                match short.chars().last() {
                    Some('p' | 's') => {
                        iter.next();
                    }
                    Some('c') if iter.peek().is_some_and(|next| is_bool_value(next)) => {
                        iter.next();
                    }
                    _ => {}
                }
            }
            continue;
        }
        if SUBCOMMANDS.contains(&arg.as_str()) {
            return Vec::new();
        }
        let keep_dir = match check_relative_under {
            None => true,
            Some(cwd) => Path::new(arg).is_absolute() || cwd.join(arg).is_dir(),
        };
        if keep_dir {
            kept.push(arg.clone());
        }
    }
    kept
}

/// Removes `user:pass@` from a URL authority (schemed or schemeless) so
/// credentials are never saved.
fn strip_url_credentials(url: &str) -> String {
    let authority_start = url.find("://").map_or(0, |i| i + 3);
    let rest = &url[authority_start..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return url.to_owned();
    };
    format!("{}{}", &url[..authority_start], &rest[at + 1..])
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
    fn observe_reads_session_title_and_status() {
        let dir = registry(
            "live",
            &[
                (
                    10,
                    &format!(r#"{{"sessionId":"{A}","title":"Fix bug","status":"working"}}"#),
                ),
                (
                    11,
                    &format!(r#"{{"sessionId":"{B}","title":null,"status":"blocked"}}"#),
                ),
                (12, r#"{"sessionId":null,"title":"Stale","status":"idle"}"#),
            ],
        );

        let obs_a = observe(&dir, &[1, 10, 2]).unwrap();
        assert_eq!(obs_a.session, LiveSession::Active(id(A)));
        assert_eq!(obs_a.title.as_deref(), Some("Fix bug"));
        assert_eq!(obs_a.status, Some(AgentState::Working));

        let obs_b = observe(&dir, &[11]).unwrap();
        assert_eq!(obs_b.session, LiveSession::Active(id(B)));
        assert_eq!(obs_b.status, Some(AgentState::Blocked));

        let obs_home = observe(&dir, &[12]).unwrap();
        assert_eq!(obs_home.session, LiveSession::None);
        assert_eq!(obs_home.title, None);
        assert_eq!(obs_home.status, Some(AgentState::Idle));

        assert_eq!(observe(&dir, &[99]), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn observe_ignores_invalid_id_without_dropping_status() {
        let dir = registry(
            "invalid",
            &[(
                10,
                r#"{"sessionId":"../../x","title":"Ignored","status":"working"}"#,
            )],
        );

        let obs = observe(&dir, &[10]).unwrap();
        assert_eq!(obs.session, LiveSession::Unknown);
        assert_eq!(obs.title, None);
        assert_eq!(obs.status, Some(AgentState::Working));
        std::fs::remove_dir_all(dir).unwrap();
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
    fn subcommand_after_global_flags_detects_non_tui_invocations() {
        assert!(is_subcommand_after_global_flags(&[
            "serve", "--port", "49500"
        ]));
        assert!(is_subcommand_after_global_flags(&[
            "--print-logs",
            "false",
            "serve"
        ]));
        assert!(is_subcommand_after_global_flags(&[
            "--standalone",
            "run",
            "hello"
        ]));
        assert!(is_subcommand_after_global_flags(&[
            "--server",
            "http://127.0.0.1:4096",
            "run",
            "hello"
        ]));
        assert!(is_subcommand_after_global_flags(&["login"]));
        assert!(!is_subcommand_after_global_flags(&[
            "--prompt", "please", "run", "tests"
        ]));
        assert!(!is_subcommand_after_global_flags(&[
            "--standalone",
            "--auto"
        ]));
    }

    #[test]
    fn restore_resumes_own_session_and_keeps_allowlisted_flags() {
        let cwd = Path::new("/nonexistent");
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "opencode --standalone --auto --server 'http://user:pw@h:1?x=a@b' '/work/my repo'",
                None,
                cwd,
            ),
            format!(
                "opencode -s {A} --standalone --auto --server 'http://h:1?x=a@b' '/work/my repo'"
            )
        );
        assert_eq!(
            restore_command(None, "opencode -c --auto", None, cwd),
            "opencode --auto"
        );
        assert_eq!(restore_command(None, "shell", None, cwd), "opencode");
    }

    #[test]
    fn restore_strips_prompts_sessions_bundled_flags_and_falsy_booleans() {
        let cwd = Path::new("/nonexistent");
        for command in [
            "opencode -c --auto",
            "opencode --continue true --auto",
            "opencode -s old --auto",
            "opencode --session=old --auto",
            "opencode -p hi --auto",
            "opencode -cp 'delete prod' --auto",
            "opencode '-cp=delete prod' -cs=ses_old --auto",
        ] {
            assert_eq!(
                restore_command(Some(&id(A)), command, None, cwd),
                format!("opencode -s {A} --auto"),
                "{command}"
            );
        }
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "opencode --auto false --server user:pw@127.0.0.1:49374#a@b",
                None,
                cwd,
            ),
            format!("opencode -s {A} --server '127.0.0.1:49374#a@b'")
        );
    }

    #[test]
    fn restore_prefers_plugin_args_keeps_absolute_binary_and_checks_relative_dir() {
        let cwd = Path::new("/nonexistent");
        let args = ["--standalone", "-c", "/work/my repo"].map(str::to_owned);
        assert_eq!(
            restore_command(Some(&id(A)), "shell", Some(&args), cwd),
            format!("opencode -s {A} --standalone '/work/my repo'")
        );
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "/opt/oc-dev/bin/opencode --auto",
                Some(&["--auto".to_owned()]),
                cwd,
            ),
            format!("/opt/oc-dev/bin/opencode -s {A} --auto")
        );
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "./tools/opencode sub",
                Some(&["--auto".to_owned()]),
                cwd,
            ),
            format!("opencode -s {A} --auto")
        );
        assert_eq!(
            restore_command(Some(&id(A)), "opencode sub --auto", None, cwd),
            format!("opencode -s {A} --auto")
        );

        let base = std::env::temp_dir().join(format!("aterm-fish-sub-{}", std::process::id()));
        std::fs::create_dir_all(base.join("sub")).unwrap();
        assert_eq!(
            restore_command(Some(&id(A)), "opencode sub --auto", None, &base),
            format!("opencode -s {A} sub --auto")
        );
        std::fs::remove_dir_all(base).unwrap();
    }
}
