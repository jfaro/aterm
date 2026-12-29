# aterm

A minimal terminal multiplexer for coding agents.

`aterm` runs agents (or any command) in panes, detects whether each agent is
working, blocked or idle, and exposes every pane over a socket API so
agents can orchestrate each other.

## Usage

Use the following to list available commands.

```sh
aterm --help
```

Processes inside a pane will have the `ATERM_PANE` and `ATERM_SOCKET` environment variables set, so agents can drive other panes.

```sh
# Attach to the TUI.
aterm

# Start a pane, prints its ID.
aterm pane create -- claude

# List open panes.
aterm pane list

# Print the last 20 lines of pane 1.
aterm pane read 1 --lines 20

# Type a prompt into pane 1 and press enter.
aterm pane send-text 1 'fix the failing test' --enter

# Wait up to 10 minutes for the agent in pane 1 to become idle.
aterm agent wait 1 --status idle --timeout 600

# Stop the server and every pane.
aterm server stop
```

### TUI keys

Use the `ctrl-b` prefix (similar to `tmux`) to access TUI key commands.

Use `ctrl-b ?` to show every available key.

| key       | action                                 |
| --------- | -------------------------------------- |
| `c` / `a` | new shell pane / new pane with command |
| `f`       | new folder                             |
| `n` / `p` | next / previous pane or folder         |
| `J` / `K` | move pane or folder down / up          |
| `r`       | rename pane or folder                  |
| `z`       | mark pane seen or unseen               |
| `Z`       | archive or resume pane                 |
| `x`       | close pane or delete folder            |
| `d`       | detach (panes keep running)            |

## Architecture

![Clients connect over a Unix socket to the server, which owns the state, monitor and panes](docs/architecture.svg)

The server owns the panes and agent status, and the TUI is a client.
Agent status comes from matching each pane's screen and window title against TOML rules.

- [Socket API](docs/socket-api.md)
- [Detection manifests](docs/detection-manifests.md)

## Claude Code skill

The `aterm-orchestration` skill teaches Claude Code to spawn and drive other
panes. Link the skill into your personal skills directory to use it in every
project.

```sh
mkdir -p ~/.claude/skills
ln -s "$(pwd)/.claude/skills/aterm-orchestration" ~/.claude/skills/aterm-orchestration
```

## Development

```sh
# Enter nix dev shell.
nix develop

# Build and run unit tests.
cargo test

# Run aterm isolated from your real server.
ATERM_SOCKET=/tmp/aterm-dev/s.sock cargo run
```

The server logs to `aterm.log` next to its socket (`/tmp/aterm-$UID/` by default).
