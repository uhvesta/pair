# pair

slop fork of `https://github.com/faiface/ai-pair`

pair lets your coding agent work in your editor while you watch. It moves a second cursor and types at a human pace, narrating as it goes. You can take over at any moment.

It works with these agents:

- Claude Code
- Codex
- GitHub Copilot, in VS Code and the Copilot CLI
- OpenCode
- Antigravity

It works in Neovim and VS Code.

- **A second cursor.** The agent types in its own cursor, one batch of actions at a time, and says what it is doing.
- **You can take over.** If you type, send a message or interrupt, the agent stops at once and is told what you did.
- **One undo per edit.** Each of the agent's edits is a single undo step.
- **Commands wait for you.** Before the agent runs a shell command, you choose: Run, Allow for session, Allow always, or Skip.
- **Outside edits show up too.** Agents also edit files with `sed`, scripts and other shell tools. pair notices those changes on disk and replays them in the editor, where you keep or revert them.

## Install

pair is a single Rust binary that needs no Node.js. To build it:

```sh
cargo install --path crates/pair    # or: bazel build //crates/pair
```

Then register it with your agents and install the VS Code extension:

```sh
pair setup             # every agent it finds, plus VS Code
pair setup --dry-run   # show what it would change
pair setup --agents claude,codex
pair setup --uninstall
```

`pair setup` only adds or removes the `pair` entry in each agent's config and never changes your other settings. It is safe to run again. The agent configs it edits are:

- `~/.claude.json`
- `~/.codex/config.toml`
- `~/.gemini/config/mcp_config.json`
- `~/.config/opencode/opencode.json`
- `~/.copilot/mcp-config.json`, for the GitHub Copilot CLI
- VS Code's user `mcp.json`, for GitHub Copilot

The names `--agents` accepts are `claude`, `codex`, `agy`, `opencode`, `copilot-cli`, `copilot` (Copilot in VS Code) and `vscode` (the extension).

To install the Neovim plugin, add `editors/nvim` to your runtimepath, for example with lazy.nvim:

```lua
{ dir = "/path/to/pair/editors/nvim", config = function() require("pair").setup() end }
```

## Use

Try it without an agent first: `pair demo` pairs you with a scripted agent in a scratch project.

`pair instances` lists the editors running pair. `pair allow list` and `pair allow revoke N` manage the commands you allowed always.


Ask your agent to "pair with me on …". It calls pair's `start` tool and then plays its work in your editor.

In Neovim, run `:PairStart` in the project. These commands are also available: `:PairStop`, `:PairSay`, `:PairInterrupt`, `:PairPause`, `:PairResume`, `:PairTurn` and `:PairLog`.

In VS Code, the extension starts pair when a folder opens. The commands are under **pair:** in the Command Palette.

### Typing speed

Set how fast the agent types, in words a minute (a word is 5 characters). Narration, pauses and cursor moves scale along with it. A speed you set takes precedence over any speed the agent asks for.

| Editor | How |
|---|---|
| VS Code | Run **pair: Set typing speed…** for 50, 100, 150, 200, 300 WPM or a custom number. You can also set `pair.typingSpeed` in Settings. `0` lets the agent choose. |
| Neovim | Run `:PairSpeed 120`, or `:PairSpeed` with no number to pick from a menu, or `:PairSpeed default`. To set it at startup, use `require("pair").setup({ settings = { wpm = 120 } })`. |

The status line shows the current speed. The default is about 270 WPM.

### Agents open the editor

If no editor is running pair for the agent's project, `start` opens VS Code on the repository root and waits for the extension to connect. To control this:

| Setting | Effect |
|---|---|
| `PAIR_EDITOR_CMD='["cursor", "{root}"]'` | Opens a different editor. `{root}` is replaced with the project path, which is appended if `{root}` is missing. |
| `PAIR_EDITOR=none` | Never opens an editor. |
| `open_editor: false` in a `start` call | Doesn't open one for that call. |

### Environment

| Variable | Default | Meaning |
|---|---|---|
| `PAIR_STATE_DIR` | `~/.ai-pair` | Discovery files, saved "Allow always" rules, and the path of the `pair` binary. |
| `PAIR_LOG=1` | off | Logs to stderr. |
| `PAIR_LAUNCH_TIMEOUT_S` | 90 | How long `start` waits for an editor it opened. |
| `PAIR_VSCODE_CLI` | found | VS Code's `code` command. |

## How it works

```
agent ──MCP──▶ pair mcp ──▶ pair core ◀── editor (Neovim plugin / VS Code extension)
```

- **The core.** The editor starts `pair core` for the project. The core is a deterministic reducer: it holds the session, the timing (how fast characters, newlines and moves play), preemption and undo grouping, and nothing in it is specific to an editor.
- **The editor adapter.** Each editor implements one small, versioned protocol (`pair.editor/1`), and a shared conformance suite checks every adapter against it.
- **Connections.** Each core announces itself in a file only you can read (mode `0600`). Every local connection must present that core's random token.

See [docs/protocol.md](docs/protocol.md) for the protocol details.

## Develop

```sh
bazel test //...      # everything, including the Neovim and VS Code end-to-end tests
cargo test            # the same tests, using the editors installed on your machine
```

- **Pinned toolchains.** Bazel downloads its own Rust toolchain, LLVM toolchain, Neovim and VS Code, each pinned by version and SHA-256, so `bazel test //...` doesn't depend on what's installed.
- **Real editors.** The end-to-end tests open real editors. On macOS, VS Code windows appear briefly while they run. On Linux without a display, they need `xvfb-run`.
- **No real waiting.** Tests run on a virtual clock and never wait in real time.
- **Watch a session.** `crates/pair/tests/showcase.rs` plays a longer session in a small multi-file project. To watch it in real time at 100 WPM, run `PAIR_WATCH=1 cargo test -p pair --test showcase vscode`. Set `PAIR_WATCH_WPM=50` to make it slower.

[CONTRIBUTING.md](CONTRIBUTING.md) covers the layout and how to add an editor.

## License

[MIT](LICENSE)
