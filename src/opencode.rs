//! OpenCode sessions: which one a pane is running, and how to resume it.
//!
//! OpenCode keeps every session in `<data>/opencode.db` (table `session_v2`)
//! and sets the window title of its TUI to `OC | <session title>`, following
//! the focused tab. Neither the TUI nor its server records which session a
//! process shows, so a pane's session is the one whose title and directory
//! match the pane. The database is read with the `sqlite3` command line tool
//! (read-only, safe beside the running server's WAL) instead of an embedded
//! SQLite library.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use crate::agent::SessionId;
use crate::shell::shell_join;
use crate::shell::shell_split;

const TITLE_PREFIX: &str = "OC | ";

/// OpenCode's database: `$XDG_DATA_HOME/opencode/opencode.db`, else
/// `~/.local/share/opencode/opencode.db`.
pub fn database() -> PathBuf {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::var_os("HOME")
            .map_or_else(|| PathBuf::from("/"), PathBuf::from)
            .join(".local/share"),
    };
    data.join("opencode/opencode.db")
}

/// The session an OpenCode pane with window title `window_title` shows right
/// now. `None` for an untitled session or the start screen, whose window
/// title is plain `OpenCode`.
///
/// Sessions that share a title resolve to the one in `cwd`, else the most
/// recently updated.
pub fn live_session(db: &Path, window_title: &str, cwd: Option<&Path>) -> Option<SessionId> {
    let title = window_title.strip_prefix(TITLE_PREFIX)?;
    if title.is_empty() {
        return None;
    }
    let rows = query(
        db,
        &format!(
            "select id, directory from session_v2 where hex(title) = '{}' \
             order by time_updated desc",
            hex(title)
        ),
    )?;
    let cwd = cwd.map(|cwd| cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()));
    let in_cwd = |row: &&serde_json::Value| {
        cwd.as_deref()
            .is_some_and(|cwd| row["directory"].as_str().map(Path::new) == Some(cwd))
    };
    let row = rows.iter().find(in_cwd).or(rows.first())?;
    SessionId::try_from(row["id"].as_str()?.to_owned()).ok()
}

/// The title of session `session`. `None` when it has none yet.
pub fn conversation_title(db: &Path, session: &SessionId) -> Option<String> {
    let rows = query(
        db,
        &format!("select title from session_v2 where id = '{session}'"),
    )?;
    let title = rows.first()?["title"].as_str()?.to_owned();
    (!title.trim().is_empty()).then_some(title)
}

/// Rows of `sql` against the database at `db`. `None` when `sqlite3` is
/// missing, the database is unreadable or the output is not JSON.
fn query(db: &Path, sql: &str) -> Option<Vec<serde_json::Value>> {
    let output = Command::new("sqlite3")
        .args(["-readonly", "-json", "-cmd", ".timeout 500"])
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    if output.stdout.iter().all(u8::is_ascii_whitespace) {
        return Some(Vec::new());
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// Upper-case hex of `text`, which is how SQLite's `hex()` renders a string,
/// so a title can be compared without quoting it into SQL.
fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02X}")).collect()
}

const CONVERSATION_FLAGS: [&str; 2] = ["c", "continue"];

const CONVERSATION_VALUE_FLAGS: [&str; 4] = ["s", "session", "p", "prompt"];

const KEPT_VALUE_FLAGS: [&str; 2] = ["server", "log-level"];

const SUBCOMMANDS: [&str; 16] = [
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
    "serve",
];

/// Command that brings back an OpenCode pane's own session.
///
/// The launch flags in `pane_command` are kept, minus any that select a
/// session or carry a prompt. A `pane_command` that is not an `opencode` TUI
/// launch (such as `shell`, when `opencode` was typed into a shell) restores
/// plain `opencode`.
///
/// - Known id: `-s` it, keeping the same id.
/// - Otherwise no session flag: `--continue` would match another pane's
///   session in the same project and hijack it.
pub fn restore_command(session: Option<&SessionId>, pane_command: &str) -> String {
    let mut argv = launch_argv(pane_command);
    if let Some(id) = session {
        argv.insert(1, "-s".to_owned());
        argv.insert(2, id.to_string());
    }
    shell_join(&argv)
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

    let mut argv = vec![program.clone()];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let Some(name) = flag_name(arg) else {
            if SUBCOMMANDS.contains(&arg.as_str()) {
                return plain();
            }
            argv.push(arg.clone());
            continue;
        };
        let has_value = arg.contains('=');
        if CONVERSATION_FLAGS.contains(&name) {
            continue;
        }
        if CONVERSATION_VALUE_FLAGS.contains(&name) {
            if !has_value {
                args.next();
            }
            continue;
        }
        argv.push(arg.clone());
        if !has_value
            && KEPT_VALUE_FLAGS.contains(&name)
            && let Some(value) = args.next()
        {
            argv.push(value.clone());
        }
    }
    argv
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

    fn temp_db(test: &str, rows: &[(&str, &str, &str)]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aterm-opencode-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let mut sql = String::from(
            "create table session_v2 (id text primary key, directory text not null, \
             title text, time_updated integer not null);",
        );
        for (time, (id, directory, title)) in rows.iter().enumerate() {
            sql += &format!(
                "insert into session_v2 values ('{id}', '{directory}', '{}', {time});",
                title.replace('\'', "''")
            );
        }
        let status = Command::new("sqlite3").arg(&db).arg(sql).status().unwrap();
        assert!(status.success());
        db
    }

    #[test]
    fn live_session_follows_the_window_title() {
        let title = "it's \"quoted\"; drop table x -- café";
        let db = temp_db(
            "title",
            &[
                (A, "/work/a", title),
                (B, "/work/b", "Other"),
                ("ses_000000000000000000000000ab", "/work/a", ""),
            ],
        );

        assert_eq!(
            live_session(&db, &format!("OC | {title}"), None),
            Some(id(A))
        );
        assert_eq!(live_session(&db, "OC | Other", None), Some(id(B)));
        assert_eq!(live_session(&db, "OC | Missing", None), None);
        assert_eq!(live_session(&db, "OpenCode", None), None);
        assert_eq!(live_session(&db, "OC | ", None), None);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[test]
    fn live_session_prefers_the_panes_directory_over_recency() {
        let db = temp_db("cwd", &[(A, "/work/a", "Same"), (B, "/work/b", "Same")]);

        assert_eq!(
            live_session(&db, "OC | Same", Some(Path::new("/work/a"))),
            Some(id(A))
        );
        assert_eq!(
            live_session(&db, "OC | Same", Some(Path::new("/work/c"))),
            Some(id(B))
        );
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[test]
    fn conversation_title_reads_the_session_row() {
        let db = temp_db("conv", &[(A, "/work/a", "Fix bug"), (B, "/work/a", "")]);

        assert_eq!(conversation_title(&db, &id(A)).as_deref(), Some("Fix bug"));
        assert_eq!(conversation_title(&db, &id(B)), None);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[test]
    fn restore_keeps_launch_flags_and_resumes_own_session() {
        assert_eq!(
            restore_command(
                Some(&id(A)),
                "opencode --standalone --auto --server http://h:1"
            ),
            format!("opencode -s {A} --standalone --auto --server http://h:1")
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
                restore_command(Some(&id(A)), command),
                format!("opencode -s {A} --auto"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_without_a_session_never_continues() {
        assert_eq!(
            restore_command(None, "opencode -c --auto"),
            "opencode --auto"
        );
        assert_eq!(restore_command(None, "shell"), "opencode");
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
                restore_command(Some(&id(A)), command),
                format!("opencode -s {A}"),
                "{command}"
            );
        }
    }

    #[test]
    fn restore_keeps_the_start_directory() {
        assert_eq!(
            restore_command(Some(&id(A)), "opencode '/work/my repo' --auto"),
            format!("opencode -s {A} '/work/my repo' --auto")
        );
    }
}
