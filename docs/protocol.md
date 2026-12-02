# pair protocols

pair has three parts, and two protocols between them:

```
agent ──MCP (stdio)──▶ pair mcp ──pair.agent/1 (TCP, 127.0.0.1)──▶ pair core ◀──pair.editor/1 (stdio)── editor
```

- **The editor** (Neovim plugin or VS Code extension) starts `pair core --root <project>` and speaks **`pair.editor/1`** over its stdin and stdout.
- **The core** holds all session state and timing. It does not depend on any editor. It listens on `127.0.0.1` and announces itself in a discovery file.
- **The agent** launches `pair mcp`, which finds the core for the agent's working directory and relays MCP tool calls to it over **`pair.agent/1`**.

Both protocols are NDJSON: one JSON-RPC 2.0 message per line (the `"jsonrpc": "2.0"` field may be left out). After v1, changes are additive only. A breaking change gets a new protocol name (`pair.editor/2`).

## Discovery

Each core writes `<state dir>/instances/<pid>.json` with mode `0600`. The state dir is `$PAIR_STATE_DIR`, or `~/.ai-pair` if unset.

```json
{"pid": 4242, "port": 50123, "token": "<64 hex chars>", "root": "/home/me/proj", "editor": "vscode", "protocol": "pair.editor/1"}
```

The core removes the file when it exits. `pair mcp` picks the core whose `root` contains the agent's working directory. If none does, and the tool is `start`, it opens an editor (see the [README](../README.md#agents-open-the-editor)).

`<state dir>/bin` holds the absolute path of the `pair` binary, for editors started without a shell's `PATH`.

## `pair.agent/1` (agent connections)

The first line a client sends is a hello carrying the instance's token:

```json
{"token": "<token>", "role": "agent", "protocol": "pair.agent/1"}
```

- The core answers `{"ok": true, "protocol": "pair.agent/1", "root": "..."}`, or `{"ok": false, "error": "..."}` and then closes the connection.
- `role: "test"` is accepted only when the core runs with `PAIR_TEST_CONTROL=1`.
- After the hello, the methods are the MCP tools: `start`, `step`, `listen`, `read` and `end`. Their parameters and results are documented by `pair mcp`'s `tools/list`.

## `pair.editor/1` (the editor adapter)

### Handshake

The editor sends the `initialize` request first:

```json
{"id": 1, "method": "initialize", "params": {
  "protocol": "pair.editor/1",
  "editor": "vscode",
  "root": "/home/me/proj",
  "position_encoding": "utf-16",
  "buffers": [{"path": "/home/me/proj/a.rs", "text": "...", "dirty": false}],
  "settings": {"confirm_commands": true, "autosave": true, "watch": true, "wpm": 120}
}}
```

- `position_encoding` is the unit of a line's columns: `utf-8` for Neovim, `utf-16` for VS Code. Lines are 0-based.
- `settings.wpm` is the human's typing speed, in words a minute (5 characters a word). Every delay scales with it, and the agent can't change it. Leave it out to let the agent choose. Speed 1, the default, is about 267 WPM: 45 ms a character. `settings.speed` is the same choice as a multiplier.
- The result is `{"protocol": "pair.editor/1", "core_version": "...", "root": "..."}`.

### Editor → core notifications

| Method | Params | Meaning |
|---|---|---|
| `buffer_opened` | `path, text, dirty` | A file was opened. |
| `buffer_closed` | `path` | A file was closed. |
| `buffer_saved` | `path, text?` | A file was saved. |
| `buffer_changed` | `path, text, dirty, origin` | The text changed. `origin` is `user`, `agent` (the editor applying `apply_edit`) or `disk`. A `user` change preempts the agent. |
| `user_message` | `text` | The human said something to the agent. Preempts. |
| `interrupt` | | Stop the agent now. Preempts. |
| `pause`, `resume` | | Pause or resume playback. |
| `set_speed` | `wpm` (or `speed`) | The human changes the typing speed, effective from the next character. `null` gives the choice back to the agent. The agent hears it as a `speed` event. |
| `turn_change` | `turn: "user" \| "agent"` | The human takes or hands back the turn. |
| `viewport_away` | `away` | Whether the human scrolled or switched away from where the agent is working. |
| `command_decision` | `request_id, decision` | Answers `request_command`. `decision` is `run`, `allow_session`, `allow_always` or `skip`. |
| `command_output` | `request_id, output, exit_code` | A command the editor ran for `run_command` finished; `output` is all it printed. |
| `external_decision` | `id, decision: "keep" \| "revert"` | Answers `external_conflict` or `show_external`. |

### Core → editor requests

| Method | Params | Result |
|---|---|---|
| `open_file` | `path, reload?` | `{path, text, dirty, version}`. Show the file. `reload` re-reads it from disk. |
| `apply_edit` | `path, range, text, undo: "new" \| "join", last` | `{version}`. Replace `range` (`{start: {line, col}, end: {line, col}}`) with `text`. `undo: "join"` merges the edit into the previous undo step, so one agent edit is one undo step. |
| `save_files` | `paths` | `{}`. Save these buffers. |
| `test.<hook>` | | Test-only (see below). |

### Core → editor notifications

| Method | Params |
|---|---|
| `render_cursor` | `path, pos, label`: draw the agent's cursor. `path: null` hides it. |
| `render_highlight` | `id, path, range, kind, label?`: draw or (with `range: null`) clear a highlight. |
| `narrate` | `text, kind: "say" \| "system"`: show the agent's narration. |
| `set_status` | `state, turn, session, wpm, batch?`: for a status line. |
| `request_command` | `request_id, command, cwd, can_allow, rule`: ask the human to Run, Allow for session, Allow always or Skip. |
| `run_command` | `request_id, command, cwd`: run it in a terminal and report `command_output`. |
| `command_cancelled` | `request_id` |
| `show_external`, `external_conflict`, `external_summary`, `external_note`, `external_replayed`, `external_resolved` | A file changed on disk outside the editor. The core replays the change hunk by hunk, and the human keeps or reverts it. |

### Ordering

When an editor request causes notifications, the adapter sends those notifications before it replies to the request. For example, `apply_edit` produces `buffer_changed` with `origin: "agent"`. This keeps the core's view of every buffer exact, without timing guesses.

### Test hooks

With `PAIR_TEST_CONTROL=1`, a `test` client can drive the core directly:

| Method | What it does |
|---|---|
| `test.advance {ms, until?}` | Moves the virtual clock (`PAIR_CLOCK=virtual`) forward. |
| `test.wait_for {cond, timeout_ms}` | Waits for a condition to hold. |
| `test.state` | Returns the core's state. |
| `test.editor {method, params}` | Calls `test.<method>` on the editor. |

Every adapter implements these editor hooks:

| Hook | What it does |
|---|---|
| `get_state` | Returns buffers, cursor, highlights and narration. |
| `user_edit` | Types as the human would. |
| `user_action` | Presses a button: message, interrupt, command decision, and so on. |
| `undo` | Performs one undo. |
| `quit` | Quits the editor. |

### Conformance

An adapter conforms when it passes `pair-testkit`'s conformance cases (`crates/pair-testkit/src/conformance.rs`). Add a test file that lists every case, as `crates/pair/tests/conformance_nvim.rs` does. The fake editor (`pair fake-editor`) is the reference adapter.
