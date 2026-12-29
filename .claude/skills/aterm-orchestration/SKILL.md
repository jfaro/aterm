---
name: aterm-orchestration
description: Spawn and drive sibling coding-agent panes from inside an aterm pane - creating new panes, sending them text/keys, waiting on agent status, and reading their output. Use whenever the user asks to open/spawn/start a new agent, pane, or terminal, to split off a sub-task into another pane, or to check on/message a sibling pane, and ATERM_SOCKET is set in the environment.
---

# aterm orchestration

If the `ATERM_SOCKET` environment variable is set, you are running inside an
`aterm` pane, and the `aterm` CLI on `PATH` lets you create and control
sibling panes (including other agents) in the same session. `ATERM_PANE`
holds your own pane id.

Check first: `echo "$ATERM_SOCKET" "$ATERM_PANE"`. If `ATERM_SOCKET` is
unset, this skill doesn't apply — you're not inside aterm.

## Spawning a new agent pane

```sh
aterm pane create -- claude            # prints the new pane's id, e.g. "4"
aterm pane create -- agy
aterm pane create -- opencode          # add --auto to auto-approve permissions
aterm pane create --folder 1 -- claude # start it inside folder 1 instead of top level
aterm pane create --cwd /path/to/repo -- claude
```

`codex`, `agy` and `opencode` work with the same CLI and the same `aterm agent wait`.
To let `agy` load this skill, symlink it into
`~/.gemini/config/skills/aterm-orchestration`.

The words after `--` are joined with spaces into one shell command line, so
pass an argument holding spaces or JSON inside a single quoted string:

```sh
aterm pane create -- "agy --settings '{\"toolPermission\":\"request-review\"}'"
```

`agy` asks whether to trust a directory it hasn't opened before, which shows
as `blocked`. `aterm pane send-keys 4 enter` trusts it.

`opencode` takes its own flags after `--` like any command. `--standalone`
gives it a private server instead of the shared background service, and
`--server <url>` attaches to a specific one. When connected to the shared
background service, tool shells inherit the service's environment rather than
the pane's `ATERM_SOCKET` and `ATERM_PANE`; pass `--standalone` when an
OpenCode agent needs its own pane's `ATERM_*` variables. It shows `blocked`
for a permission prompt (`enter` allows once) and for a question prompt
(`enter` picks the highlighted answer).

Use a folder to group a task's panes together (`aterm folder create <name>`
prints a folder id).

## Sending it work

```sh
aterm pane send-text 4 'fix the failing test in src/foo.rs' --enter
aterm pane send-keys 4 down enter      # reply to a prompt, navigate a menu, etc.
```

## Waiting for it and reading results

```sh
aterm agent wait 4 --status idle --timeout 600   # blocks until the agent goes idle (or times out)
aterm pane read 4 --lines 50                      # read its terminal output
```

A prompt sent to `opencode` takes a moment to show as `working`, so `agent
wait --status idle` right after `send-text` can return at once. Wait for
`working` first, then `idle`:

```sh
aterm pane send-text 4 'refactor foo' --enter
aterm agent wait 4 --status working --timeout 30
aterm agent wait 4 --status idle --timeout 600
```

Agent status is one of `working`, `blocked`, `idle`. Poll with `aterm pane
read` or `aterm pane list` instead of guessing timing.

`aterm pane read` returns only the visible screen. For a result longer than
a screen, ask the agent to write it to a file and read the file. For
`opencode`, `opencode session export <session id>` prints the whole
conversation as JSON, with the id from `aterm pane list --json`
(`agent_session`).

## Resuming

After a server restart, aterm brings every `claude`, `agy` and `opencode` pane
back into its own conversation. Resume one by hand with `opencode -s <session
id>`. The pane's `agent_session` holds the id once the agent has a session,
which for `opencode` is when the first prompt is sent. `opencode` panes need
the `aterm-session` plugin installed:

```sh
ln -s <aterm checkout>/plugins/opencode/aterm-session ~/.config/opencode/plugins/aterm-session
```

## Cleaning up

```sh
aterm pane close 4
```

## Notes

- Everything here is also available as a socket API (NDJSON over
  `$ATERM_SOCKET`) if a raw script is more convenient than shelling out to
  the CLI — see `docs/socket-api.md` in the aterm repo for the
  method table.
- Don't spawn a pane for work you can just do yourself in-process; reach for
  this when the task is genuinely a separate, parallel, or long-running
  agent run (e.g. a background investigation, a second agent working a
  different part of the repo).
- `aterm pane list` / `aterm folder list` show what already exists before
  you create more panes.
