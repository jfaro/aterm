//! Process inspection used to identify which agent owns a pane.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use crate::opencode;

const INTERPRETERS: [&str; 11] = [
    "node", "bun", "deno", "python", "python3", "ruby", "env", "sh", "bash", "zsh", "fish",
];

/// The members of one process group.
#[derive(Debug, Default, PartialEq)]
pub struct ProcessGroup {
    pub pids: Vec<i32>,

    /// Executable names (plus the script argument for interpreters such as
    /// `node /path/to/codex`).
    pub names: Vec<String>,
}

/// Maps each process group ID to its live (non-stopped, non-zombie) members.
pub fn process_groups() -> HashMap<i32, ProcessGroup> {
    let comm_out = match Command::new("ps")
        .args(["-A", "-o", "pgid=,pid=,stat=,comm="])
        .output()
    {
        Ok(output) if output.status.success() => output.stdout,
        _ => return HashMap::new(),
    };
    let args_out = match Command::new("ps").args(["-A", "-o", "pid=,args="]).output() {
        Ok(output) if output.status.success() => output.stdout,
        _ => Vec::new(),
    };

    parse_ps_with_argv(
        &String::from_utf8_lossy(&comm_out),
        &String::from_utf8_lossy(&args_out),
        proc_cmdline_args,
    )
}

/// Parse `ps -A -o pgid=,pid=,stat=,comm=` paired with `ps -A -o pid=,args=`.
///
/// Stopped (`T`) and zombie (`Z`) processes are skipped so a suspended agent
/// cannot shadow a live one in the same process group.
fn parse_ps_with_argv(
    comm_output: &str,
    args_output: &str,
    argv_for_pid: impl Fn(i32) -> Option<Vec<String>>,
) -> HashMap<i32, ProcessGroup> {
    let mut args_by_pid: HashMap<i32, &str> = HashMap::new();
    for line in args_output.lines() {
        let trimmed = line.trim_start();
        let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        if let Ok(pid) = pid_str.parse::<i32>() {
            args_by_pid.insert(pid, rest.trim_start());
        }
    }

    let mut groups: HashMap<i32, ProcessGroup> = HashMap::new();
    for line in comm_output.lines() {
        let trimmed = line.trim_start();
        let Some((pgid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some((pid_str, rest)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some((stat, comm)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        let (Ok(pgid), Ok(pid)) = (pgid_str.parse::<i32>(), pid_str.parse::<i32>()) else {
            continue;
        };
        if stat.starts_with('T') || stat.starts_with('Z') {
            continue;
        }
        let comm = comm.trim();
        if comm.is_empty() {
            continue;
        }

        let group = groups.entry(pgid).or_default();
        group.pids.push(pid);

        let base = executable_basename(comm);
        let tail_owned: Vec<String>;
        let tail_tokens: Vec<&str> = match argv_for_pid(pid) {
            Some(argv) => {
                tail_owned = argv;
                tail_owned.iter().map(String::as_str).collect()
            }
            None => {
                let full_args = args_by_pid.get(&pid).copied().unwrap_or("");
                tail_after_executable(comm, full_args)
                    .split_whitespace()
                    .collect()
            }
        };

        if base == "opencode" && opencode::is_subcommand_after_global_flags(&tail_tokens) {
            continue;
        }

        group.names.push(comm.to_owned());
        if INTERPRETERS.contains(&base)
            && let Some((script, rest)) = interpreter_target(base, &tail_tokens)
        {
            if executable_basename(script) == "opencode"
                && opencode::is_subcommand_after_global_flags(rest)
            {
                continue;
            }
            group.names.push(script.to_owned());
        }
    }

    groups
}

/// First target program and remaining arguments after an interpreter (skipping
/// `env` options and `VAR=val` assignments).
fn interpreter_target<'a>(base: &str, tokens: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    if base == "env" {
        let mut i = 0;
        while i < tokens.len() {
            let tok = tokens[i];
            if tok == "--" {
                i += 1;
                break;
            }
            if matches!(tok, "-u" | "-C" | "-S") {
                i += 2;
                continue;
            }
            if tok.starts_with('-') || tok.contains('=') {
                i += 1;
                continue;
            }
            break;
        }
        return tokens.get(i).map(|&target| (target, &tokens[i + 1..]));
    }
    tokens.split_first().map(|(&first, rest)| (first, rest))
}

/// On Linux, `/proc/<pid>/cmdline` gives NUL-separated argv, avoiding any
/// whitespace ambiguity for executable paths or arguments containing spaces.
#[cfg(target_os = "linux")]
fn proc_cmdline_args(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    parse_cmdline_bytes(&raw)
}

#[cfg(not(target_os = "linux"))]
fn proc_cmdline_args(_pid: i32) -> Option<Vec<String>> {
    None
}

/// Splits NUL-terminated `/proc/<pid>/cmdline` bytes into argv[1..], preserving
/// interior empty `""` arguments.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_cmdline_bytes(raw: &[u8]) -> Option<Vec<String>> {
    let trimmed = raw.strip_suffix(b"\0").unwrap_or(raw);
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned());
    parts.next()?;
    Some(parts.collect())
}

fn executable_basename(comm: &str) -> &str {
    let base = Path::new(comm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(comm);
    base.strip_prefix('-').unwrap_or(base)
}

fn tail_after_executable<'a>(comm: &str, full_args: &'a str) -> &'a str {
    let clean_comm = comm.strip_prefix('-').unwrap_or(comm);
    let clean_args = full_args.strip_prefix('-').unwrap_or(full_args);
    if let Some(rest) = clean_args.strip_prefix(clean_comm)
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return rest.trim_start();
    }
    // When `comm` is a basename and `args` begins with a path containing spaces
    // (such as `/opt/With Spaces/opencode serve`), find `/{base}` followed by
    // whitespace or end. Keep advancing only if the next token is a relative
    // path continuation containing `/{base}` (e.g. `/opt/opencode dev/opencode`).
    if clean_args.starts_with('/') || clean_args.starts_with("./") || clean_args.starts_with("../")
    {
        let base = executable_basename(comm);
        let needle = format!("/{base}");
        let mut offset = 0;
        while let Some(pos) = clean_args[offset..].find(&needle) {
            let after = offset + pos + needle.len();
            let rest = &clean_args[after..];
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                let tail = rest.trim_start();
                let next_tok = tail.split_whitespace().next().unwrap_or("");
                let continues_path = !next_tok.starts_with('/')
                    && !next_tok.starts_with('-')
                    && next_tok.ends_with(&needle);
                if !continues_path {
                    return tail;
                }
            }
            offset = after;
        }
    }
    clean_args
        .split_once(char::is_whitespace)
        .map_or("", |(_, rest)| rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::parse_cmdline_bytes;
    use super::parse_ps_with_argv;

    fn parse_ps(comm: &str, args: &str) -> std::collections::HashMap<i32, super::ProcessGroup> {
        parse_ps_with_argv(comm, args, |_| None)
    }

    #[test]
    fn groups_programs_by_pgid() {
        let comm = "  101   101 S    -zsh\n  202   202 S+   /opt/bin/claude\n  202   203 S+   node\n  bogus\n";
        let args = "  101 -zsh\n  202 /opt/bin/claude --resume\n  203 node /opt/bin/codex --flag\n";
        let groups = parse_ps(comm, args);
        assert_eq!(groups[&101].pids, vec![101]);
        assert_eq!(groups[&101].names, vec!["-zsh"]);
        assert_eq!(groups[&202].pids, vec![202, 203]);
        assert_eq!(
            groups[&202].names,
            vec!["/opt/bin/claude", "node", "/opt/bin/codex"]
        );
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn skips_stopped_processes_non_interpreter_args_and_opencode_subcommands() {
        let comm = concat!(
            "  10 101 T+   /Users/me/My App Dir/opencode\n",
            "  10 102 S+   /Users/me/My App Dir/opencode\n",
            "  20 201 S+   vi\n",
            "  30 301 S+   /Users/me/Application Support/dx/opencode\n",
            "  40 401 S+   opencode\n",
            "  50 501 S+   /Users/me/Application Support/dx/opencode\n",
            "  60 601 S+   opencode\n",
            "  70 701 S+   node\n",
            "  80 801 S+   bash\n",
            "  90 901 S+   opencode\n",
            " 100 1001 S+  /Users/me/Application Support/dx/opencode\n",
            " 110 1101 S+  node\n",
            " 120 1201 S+  opencode\n",
            " 130 1301 S+  opencode\n",
            " 140 1401 S+  node\n",
            " 150 1501 S+  env\n",
        );
        let args = concat!(
            "  101 /Users/me/My App Dir/opencode -s old\n",
            "  102 /Users/me/My App Dir/opencode --auto\n",
            "  201 vi opencode\n",
            "  301 /Users/me/Application Support/dx/opencode serve --port 49500\n",
            "  401 /opt/With Spaces/opencode serve --port 49501\n",
            "  501 /Users/me/Application Support/dx/opencode --prompt please run tests\n",
            "  601 /opt/opencode dev/opencode serve --port 49502\n",
            "  701 /opt/node tools/node /opt/bin/codex\n",
            "  801 -bash /opt/bin/codex /bin/bash\n",
            "  901 oc --prompt /tmp/opencode serve\n",
            " 1001 /Users/me/Application Support/dx/opencode --print-logs serve --port 49503\n",
            " 1101 /usr/local/bin/node /opt/bin/codex /work/node\n",
            " 1201 /usr/local/bin/opencode run /Users/me/opencode\n",
            " 1301 /opt/My - App/opencode serve --port 49500\n",
            " 1401 node /opt/bin/opencode serve --port 49500\n",
            " 1501 env FOO=1 opencode run hi\n",
        );
        let groups = parse_ps(comm, args);
        assert_eq!(groups[&10].pids, vec![102]);
        assert_eq!(groups[&10].names, vec!["/Users/me/My App Dir/opencode"]);
        assert_eq!(groups[&20].names, vec!["vi"]);
        assert!(groups[&30].names.is_empty());
        assert!(groups[&40].names.is_empty());
        assert_eq!(
            groups[&50].names,
            vec!["/Users/me/Application Support/dx/opencode"]
        );
        assert!(groups[&60].names.is_empty());
        assert_eq!(groups[&70].names, vec!["node", "/opt/bin/codex"]);
        assert_eq!(groups[&80].names, vec!["bash", "/opt/bin/codex"]);
        assert_eq!(groups[&90].names, vec!["opencode"]);
        assert!(groups[&100].names.is_empty());
        assert_eq!(groups[&110].names, vec!["node", "/opt/bin/codex"]);
        assert!(groups[&120].names.is_empty());
        assert!(groups[&130].names.is_empty());
        assert_eq!(groups[&140].names, vec!["node"]);
        assert_eq!(groups[&150].names, vec!["env"]);
    }

    #[test]
    fn parse_cmdline_bytes_preserves_interior_empty_arguments() {
        assert_eq!(
            parse_cmdline_bytes(b"opencode\0--log-level\0\0serve\0"),
            Some(vec![
                "--log-level".to_owned(),
                String::new(),
                "serve".to_owned()
            ])
        );
        assert_eq!(
            parse_cmdline_bytes(b"node\0\0/opt/bin/codex\0"),
            Some(vec![String::new(), "/opt/bin/codex".to_owned()])
        );
    }
}
