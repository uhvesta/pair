# pair for VS Code

With pair, your coding agent (Claude Code, Codex, Copilot, OpenCode, Antigravity) works in your editor where you can watch it:

- **A second cursor.** The agent types at human pace in its own cursor and narrates what it's doing.
- **You can take over.** Type, speak or interrupt at any moment, and the agent stops and reads what you did.
- **Commands wait for you.** Before the agent runs a command, you choose: Run, Allow for session, Allow always, or Skip.
- **Outside edits show up too.** Edits the agent makes with shell tools (sed, scripts) are replayed in the editor, where you can keep or revert them.

## Setup

Install the `pair` binary, then run:

```sh
pair setup
```

This registers pair with your agents and installs this extension. Ask your agent to "pair with me". If VS Code isn't open on the project, the agent opens it.

## Commands

| Command | Default key |
|---|---|
| pair: Tell the agent… | ⌘⌥P / Ctrl+Alt+P |
| pair: Interrupt the agent | ⌘⌥Esc / Ctrl+Alt+Esc |
| pair: Pause / Resume playback | |
| pair: Take the turn / Hand the turn back | |
| pair: Show narration | |

## Settings

| Setting | Default | What it does |
|---|---|---|
| `pair.bin` | | Path to the `pair` binary |
| `pair.autostart` | on | Start pair when a folder opens |
| `pair.confirmCommands` | on | Ask before running a command the agent wants to run |
| `pair.autosave` | on | Save the files the agent edited |
| `pair.watch` | on | Replay changes made to files outside the editor |
| `pair.speed` | 1 | Playback speed |
