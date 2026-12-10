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

/// The entry of the OpenCode TUI among `pids`. `None` when the plugin is not
/// installed or no TUI among `pids` has published one.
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

const CONVERSATION_FLAGS: [&str; 3] = ["c", "continue", "no-continue"];

const CONVERSATION_VALUE_FLAGS: [&str; 4] = ["s", "session", "p", "prompt"];

const KEPT_BOOL_FLAGS: [&str; 12] = [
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

const KEPT_VALUE_FLAGS: [&str; 3] = ["server", "log-level", "completions"];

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

/// Whether `tokens` (the arguments after the `opencode` executable) invoke a
/// non-TUI subcommand such as `serve` or `run`.
///
/// Only known non-prompt flags are skipped before checking `SUBCOMMANDS`,
/// because `ps` flattens argv on whitespace and scanning past
/// `--prompt "please run tests"` would misread prompt words as subcommands.
pub fn is_subcommand_after_global_flags(tokens: &[&str]) -> bool {
    let mut iter = tokens.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            return false;
        }
        let Some(name) = flag_name(arg) else {
            return SUBCOMMANDS.contains(&arg);
        };
        let has_value = arg.contains('=');
        if KEPT_BOOL_FLAGS.contains(&name) {
            if !has_value && iter.peek().is_some_and(|next| is_bool_value(next)) {
                iter.next();
            }
            continue;
        }
        if KEPT_VALUE_FLAGS.contains(&name) {
            if !has_value {
                iter.next();
            }
            continue;
        }
        return false;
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
    pane_cwd: &Path,
) -> String {
    let program = opencode_program(pane_command);
    let mut argv = match launch_args {
        Some(args) => launch_flags(&program, args, None),
        None => launch_argv(pane_command, pane_cwd),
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
        let path = Path::new(program);
        // A relative path with `/` (like `./tools/opencode`) breaks if OpenCode
        // chdir'd to a positional project directory; fall back to `opencode`.
        if path.is_absolute() || !program.contains('/') {
            return program.clone();
        }
    }
    "opencode".to_owned()
}

fn launch_argv(pane_command: &str, pane_cwd: &Path) -> Vec<String> {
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
    let program = opencode_program(pane_command);
    // Without plugin `launch_args`, keep a relative positional directory only
    // when it still exists under `pane_cwd` (e.g. `fish -c` keeps the launch
    // cwd, whereas `bash`/`zsh` exec into OpenCode and `pane_cwd` already
    // points inside the subdirectory).
    launch_flags(&program, args, Some(pane_cwd))
}

/// `program` with the launch flags among `args` that survive a restore.
fn launch_flags(
    program: &str,
    args: &[String],
    check_relative_under: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![program.to_owned()];
    argv.extend(sanitize_flags(args, check_relative_under));
    argv
}

/// Strips session/prompt flags (including bundled short flags such as `-cp`
/// and `-cs=val`), subcommands, and URL credentials from `args`.
fn sanitize_flags(args: &[String], check_relative_under: Option<&Path>) -> Vec<String> {
    let mut kept = Vec::new();
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let (name, has_value) = match rest.split_once('=') {
                Some((name, _)) => (name, true),
                None => (rest, false),
            };
            if CONVERSATION_FLAGS.contains(&name) {
                if !has_value && iter.peek().is_some_and(|next| is_bool_value(next)) {
                    iter.next();
                }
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
            if !has_value && KEPT_BOOL_FLAGS.contains(&name) {
                if let Some(value) = iter.next_if(|next| is_bool_value(next)) {
                    kept.push(value.clone());
                }
            } else if !has_value
                && KEPT_VALUE_FLAGS.contains(&name)
                && let Some(value) = iter.next()
            {
                if name == "server" {
                    kept.push(strip_url_credentials(value));
                } else {
                    kept.push(value.clone());
                }
            }
            continue;
        }
        if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
            let (letters, eq_tail) = match short.split_once('=') {
                Some((letters, val)) => (letters, Some(val)),
                None => (short, None),
            };
            // Handle single and bundled short flags such as `-c`, `-p`, `-cp`, `-cp=val`, `-cs=val`.
            let mut remaining = String::new();
            let mut consume_next = false;
            let mut dropped_eq = false;
            let mut chars = letters.chars().peekable();
            while let Some(ch) = chars.next() {
                let is_last = chars.peek().is_none();
                let mut buf = [0u8; 4];
                let name: &str = ch.encode_utf8(&mut buf);
                if CONVERSATION_FLAGS.contains(&name) {
                    if is_last {
                        if eq_tail.is_some() {
                            dropped_eq = true;
                        } else if iter.peek().is_some_and(|next| is_bool_value(next)) {
                            consume_next = true;
                        }
                    }
                    continue;
                }
                if CONVERSATION_VALUE_FLAGS.contains(&name) {
                    if eq_tail.is_some() {
                        dropped_eq = true;
                    } else if is_last {
                        consume_next = true;
                    }
                    break;
                }
                remaining.push(ch);
            }
            if !remaining.is_empty() {
                if let Some(val) = eq_tail.filter(|_| !dropped_eq) {
                    kept.push(format!("-{remaining}={val}"));
                } else {
                    kept.push(format!("-{remaining}"));
                }
            }
            if consume_next {
                iter.next();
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
    fn observe_reads_the_entry_of_a_pid_in_the_group() {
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
                (12, r#"{"sessionId":null,"title":"Stale","status":"idle"}"#),
            ],
        );

        let obs_a = observe(&dir, &[1, 10, 2]).unwrap();
        assert_eq!(obs_a.session, LiveSession::Active(id(A)));
        assert_eq!(obs_a.title.as_deref(), Some("Fix bug"));
        assert_eq!(obs_a.args, Some(vec!["--auto".to_owned()]));
        assert_eq!(obs_a.status, Some(AgentState::Working));

        let obs_b = observe(&dir, &[11]).unwrap();
        assert_eq!(obs_b.session, LiveSession::Active(id(B)));
        assert_eq!(obs_b.args, None);
        assert_eq!(obs_b.status, Some(AgentState::Blocked));

        let obs_home = observe(&dir, &[12]).unwrap();
        assert_eq!(obs_home.session, LiveSession::None);
        assert_eq!(obs_home.title, None);
        assert_eq!(obs_home.status, Some(AgentState::Idle));

        assert_eq!(observe(&dir, &[99]), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn observe_ignores_an_invalid_id_without_dropping_status_or_args() {
        let dir = registry(
            "invalid",
            &[(
                10,
                r#"{"sessionId":"../../x","title":"Ignored","status":"working","args":["--auto","-p","secret"]}"#,
            )],
        );

        let obs = observe(&dir, &[10]).unwrap();
        assert_eq!(obs.session, LiveSession::Unknown);
        assert_eq!(obs.title, None);
        assert_eq!(obs.status, Some(AgentState::Working));
        assert_eq!(obs.args, Some(vec!["--auto".to_owned()]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn observe_strips_prompts_and_server_credentials() {
        let dir = registry(
            "sanitize",
            &[(
                10,
                r#"{"sessionId":null,"args":["--auto","false","-p","secret","-cp=bundled","-cs=ses_old","--continue","true","--server","http://user:pw@127.0.0.1:49374?user=a@b","--server=user:pw@127.0.0.1:49374#a@b"]}"#,
            )],
        );

        let obs = observe(&dir, &[10]).unwrap();
        assert_eq!(
            obs.args,
            Some(vec![
                "--auto".to_owned(),
                "false".to_owned(),
                "--server".to_owned(),
                "http://127.0.0.1:49374?user=a@b".to_owned(),
                "--server=127.0.0.1:49374#a@b".to_owned(),
            ])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_keeps_absolute_binary_path_and_falls_back_for_relative_path() {
        let args = ["--auto"].map(str::to_owned);
        let cwd = Path::new("/nonexistent");
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "/opt/oc-dev/bin/opencode --auto",
                Some(&args),
                cwd
            ),
            format!("/opt/oc-dev/bin/opencode -s {A} --auto")
        );
        assert_eq!(
            restore_command(Some(&id(A)), "./tools/opencode sub", Some(&args), cwd),
            format!("opencode -s {A} --auto")
        );
    }

    #[test]
    fn restore_strips_bundled_short_flags_and_handles_relative_dirs_by_cwd() {
        let missing_cwd = Path::new("/nonexistent");
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "opencode -cp 'delete prod' --auto false",
                None,
                missing_cwd
            ),
            format!("opencode -s {A} --auto false")
        );
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "opencode '-cp=delete prod' -cs=ses_old --auto",
                None,
                missing_cwd
            ),
            format!("opencode -s {A} --auto")
        );
        assert_eq!(
            restore_command(Some(&id(A)), "opencode sub --auto", None, missing_cwd),
            format!("opencode -s {A} --auto")
        );

        // Under fish (which keeps launch cwd), `sub` still exists under pane_cwd and is kept.
        let base = std::env::temp_dir().join(format!("aterm-fish-sub-{}", std::process::id()));
        std::fs::create_dir_all(base.join("sub")).unwrap();
        assert_eq!(
            restore_command(Some(&id(A)), "opencode sub --auto", None, &base),
            format!("opencode -s {A} sub --auto")
        );
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn subcommand_after_global_flags_detects_non_tui_invocations() {
        assert!(is_subcommand_after_global_flags(&[
            "serve", "--port", "49500"
        ]));
        assert!(is_subcommand_after_global_flags(&[
            "--print-logs",
            "false",
            "serve",
            "--port",
            "49501"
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
        assert!(!is_subcommand_after_global_flags(&["/work"]));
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
    fn restore_keeps_launch_flags_and_resumes_own_session() {
        let cwd = Path::new("/nonexistent");
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "opencode --standalone --auto --server http://h:1",
                None,
                cwd
            ),
            format!("opencode -s {A} --standalone --auto --server http://h:1")
        );
    }

    #[test]
    fn restore_prefers_the_flags_the_tui_reported_over_the_pane_command() {
        let args = ["--standalone", "-c", "--model=x", "/work/my repo"].map(str::to_owned);
        let cwd = Path::new("/nonexistent");

        assert_eq!(
            restore_command(Some(&id(A)), "shell", Some(&args), cwd),
            format!("opencode -s {A} --standalone --model=x '/work/my repo'")
        );
        assert_eq!(
            restore_command(Some(&id(A)), "opencode --auto", Some(&[]), cwd),
            format!("opencode -s {A}")
        );
    }

    #[test]
    fn restore_replaces_session_and_prompt_flags() {
        let cwd = Path::new("/nonexistent");
        for command in [
            "opencode -c --auto",
            "opencode --continue --auto",
            "opencode -s old --auto",
            "opencode --session=old --auto",
            "opencode --prompt 'fix bug' --auto",
            "opencode -p hi --auto",
        ] {
            assert_eq!(
                restore_command(Some(&id(A)), command, None, cwd),
                format!("opencode -s {A} --auto"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_without_a_session_never_continues() {
        let cwd = Path::new("/nonexistent");
        assert_eq!(
            restore_command(None, "opencode -c --auto", None, cwd),
            "opencode --auto"
        );
        assert_eq!(restore_command(None, "shell", None, cwd), "opencode");
    }

    #[test]
    fn restore_from_shell_or_subcommand_launches_plain_opencode() {
        let cwd = Path::new("/nonexistent");
        for command in [
            "shell",
            "opencode run 'fix bug'",
            "opencode --auto serve",
            "opencode --auto && echo hi",
            "FOO=1 opencode",
        ] {
            assert_eq!(
                restore_command(Some(&id(A)), command, None, cwd),
                format!("opencode -s {A}"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_keeps_the_start_directory() {
        let cwd = Path::new("/nonexistent");
        assert_eq!(
            restore_command(Some(&id(A)), "opencode '/work/my repo' --auto", None, cwd),
            format!("opencode -s {A} '/work/my repo' --auto")
        );
    }
}
