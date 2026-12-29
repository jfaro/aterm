# Socket API

The socket API uses a single JSON object per line.

## Methods

Requests are formed as follows.

```json
{"id": <ID>, "method": <METHOD>, "params": <PARAMS>}
```

Responses are formed as follows.

```json
{"id": <ID>, "result": <RESULT>}
{"id": <ID>, "error": "<RESULT>"}
```

| method            | params                                       |
| ----------------- | -------------------------------------------- |
| `server.ping`     |                                              |
| `server.stop`     |                                              |
| `pane.create`     | `command?`, `cwd?`, `name?`, `rows?`, `cols?`, `folder?` |
| `pane.list`       |                                              |
| `pane.get`        | `pane`                                       |
| `pane.read`       | `pane`, `format?: text\|ansi`, `lines?`      |
| `pane.send_text`  | `pane`, `text`                               |
| `pane.paste`      | `pane`, `text` (wraps in bracketed-paste markers if the program enabled them; newlines become Enter; control characters other than tab, newline and CR are dropped) |
| `pane.send_keys`  | `pane`, `keys: [..]`                         |
| `pane.resize`     | `pane`, `rows`, `cols`                       |
| `pane.rename`     | `pane`, `name?` (omit or blank to auto-name) |
| `pane.set_seen`   | `pane`, `seen`                               |
| `pane.archive`    | `pane`                                       |
| `pane.unarchive`  | `pane`, `shell?` (boolean, default `false`)  |
| `pane.move`       | `pane`, `index` (0-based within the group, clamped), `folder?` (omit to stay, `null` for the top level) |
| `pane.focus`      | `pane` (focuses in attached TUI clients, expanding its folder if collapsed) |
| `pane.close`      | `pane`                                       |
| `folder.list`     |                                              |
| `folder.create`   | `name` (not blank)                           |
| `folder.rename`   | `folder`, `name` (not blank)                 |
| `folder.set_collapsed` | `folder`, `collapsed`                  |
| `folder.move`     | `folder`, `delta` (negative for up, positive for down) |
| `folder.delete`   | `folder` (its panes move to the top level)   |
| `client.list`     |                                              |
| `client.set_focus`| `tty?`, `pane?` (registers/updates this connection's focused pane) |
| `agent.wait`      | `pane`, `status`, `timeout_ms?`              |
| `events.subscribe`|                                              |

## Events

Call `events.subscribe` to receive events on the same connection.

```json
{"event": <EVENT>, "data": <DATA>}
```

| event                       | data                                      | sent when                                       |
| --------------------------- | ----------------------------------------- | ----------------------------------------------- |
| `pane.created`              | `pane`, `info`                            | a pane is created                               |
| `pane.updated`              | `pane`, `info`                            | the details of a pane change                    |
| `pane.moved`                | `pane`, `folder`, `index?`                | a pane moves, or the folder of a pane is deleted (no `index`) |
| `pane.focused`              | `pane`                                    | `pane.focus` is called                          |
| `pane.output_changed`       | `pane`                                    | a pane produces output (throttled)              |
| `pane.agent_status_changed` | `pane`, `agent`, `status`                 | the detected agent status changes               |
| `pane.exited`               | `pane`, `code`                            | the process in a pane exits                     |
| `pane.closed`               | `pane`                                    | a pane is closed                                |
| `folder.created`            | `folder`, `info`                          | a folder is created                             |
| `folder.updated`            | `folder`, `info`                          | a folder is renamed, collapsed or expanded      |
| `folder.moved`              | `folder`, `index`                         | a folder moves                                  |
| `folder.deleted`            | `folder`                                  | a folder is deleted                             |

`pane` and `folder` are IDs. `info` holds the full details of the pane or folder.

## Attached clients

Each TUI client calls `client.set_focus` to report the client's terminal
(`tty`) and focused pane. `client.list` returns the clients that are currently connected.
The server removes a client when the client disconnects.
