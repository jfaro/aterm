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

    parse_ps(
        &String::from_utf8_lossy(&comm_out),
        &String::from_utf8_lossy(&args_out),
    )
}

/// Parse `ps -A -o pgid=,pid=,stat=,comm=` paired with `ps -A -o pid=,args=`.
///
/// Stopped (`T`) and zombie (`Z`) processes are skipped so a suspended agent
/// cannot shadow a live one in the same process group.
fn parse_ps(comm_output: &str, args_output: &str) -> HashMap<i32, ProcessGroup> {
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
        let tail_tokens: Vec<&str> = match proc_cmdline_args(pid) {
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
            && let Some(script) = tail_tokens.first()
        {
            group.names.push((*script).to_owned());
        }
    }

    groups
}

/// On Linux, `/proc/<pid>/cmdline` gives NUL-separated argv, avoiding any
/// whitespace ambiguity for executable paths or arguments containing spaces.
#[cfg(target_os = "linux")]
fn proc_cmdline_args(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut parts = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned());
    parts.next()?;
    Some(parts.collect())
}

#[cfg(not(target_os = "linux"))]
fn proc_cmdline_args(_pid: i32) -> Option<Vec<String>> {
    None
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
    // (such as `/opt/With Spaces/opencode serve`), take the last `/{base}`
    // before any flag token so directories ending in `/{base} ` do not misfire.
    if clean_args.starts_with('/') || clean_args.starts_with("./") || clean_args.starts_with("../")
    {
        let base = executable_basename(comm);
        let needle = format!("/{base}");
        let search_end = clean_args.find(" -").unwrap_or(clean_args.len());
        let prefix = &clean_args[..search_end];
        let mut last_match = None;
        let mut offset = 0;
        while let Some(pos) = prefix[offset..].find(&needle) {
            let after = offset + pos + needle.len();
            let rest = &clean_args[after..];
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                last_match = Some(rest.trim_start());
            }
            offset = after;
        }
        if let Some(tail) = last_match {
            return tail;
        }
    }
    clean_args
        .split_once(char::is_whitespace)
        .map_or("", |(_, rest)| rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::parse_ps;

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
    }
}
