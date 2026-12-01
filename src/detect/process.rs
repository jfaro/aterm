//! Process inspection used to identify which agent owns a pane.

use std::collections::HashMap;
use std::process::Command;

/// The members of one process group.
#[derive(Debug, Default, PartialEq)]
pub struct ProcessGroup {
    pub pids: Vec<i32>,

    /// For every process, both argv[0] and argv[1], so that agents launched
    /// through an interpreter (`node /path/to/codex`) are still found.
    pub names: Vec<String>,
}

/// Maps each process group ID to its members.
pub fn process_groups() -> HashMap<i32, ProcessGroup> {
    let output = match Command::new("ps")
        .args(["-A", "-o", "pgid=,pid=,args="])
        .output()
    {
        Ok(output) if output.status.success() => output.stdout,
        _ => return HashMap::new(),
    };

    parse_ps(&String::from_utf8_lossy(&output))
}

/// Parse `ps -A -o pgid=,pid=,args=` to a map from process group ID to its members.
///
/// Lines that don't start with a valid pgid and pid are skipped.
fn parse_ps(output: &str) -> HashMap<i32, ProcessGroup> {
    let mut groups: HashMap<i32, ProcessGroup> = HashMap::new();

    for line in output.lines() {
        // Parse the process group ID, process ID and args.
        let mut fields = line.split_whitespace();
        let (Some(Ok(pgid)), Some(Ok(pid))) =
            (fields.next().map(str::parse), fields.next().map(str::parse))
        else {
            continue;
        };

        // Multiple processes can share a pgid, so members accumulate across lines.
        let group = groups.entry(pgid).or_default();
        group.pids.push(pid);
        group.names.extend(fields.take(2).map(str::to_owned));
    }

    groups
}

#[cfg(test)]
mod tests {
    use super::parse_ps;

    #[test]
    fn groups_programs_by_pgid() {
        let groups = parse_ps(
            "  101   101 -zsh\n  202   202 /opt/bin/claude --resume\n  202   203 bash -c ls\n  bogus\n",
        );
        assert_eq!(groups[&101].pids, vec![101]);
        assert_eq!(groups[&101].names, vec!["-zsh"]);
        assert_eq!(groups[&202].pids, vec![202, 203]);
        assert_eq!(
            groups[&202].names,
            vec!["/opt/bin/claude", "--resume", "bash", "-c"]
        );
        assert_eq!(groups.len(), 2);
    }
}
