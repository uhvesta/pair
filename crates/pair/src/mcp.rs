//! `pair mcp`: the MCP server agents launch (stdio).
//!
//! It holds no state. It answers the MCP handshake itself and forwards each
//! tool call to the pair core of the editor the agent works in, found
//! through the discovery files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pair_core::client::Client;
use pair_core::discovery;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::sync::mpsc::unbounded_channel;

const PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const LATEST: &str = "2025-06-18";

const INSTRUCTIONS: &str = "pair lets you work in the human's editor, visibly, at human pace: you \
move a second cursor, type, select, point, narrate and run commands while they watch, and they can \
take over at any moment. Call `start` once, then `step` with small batches of actions (a few lines \
of typing, one idea at a time) narrated with `say`. `step` returns as soon as the batch starts \
playing; you may prepare and send the next batch, which waits for the first to finish. If the human \
types, speaks or interrupts, playback stops, your next batch is discarded and the reply says \
`interrupted` with what did not play: read their edits and messages in `events` before going on. \
Use `listen` to wait for the human, `read` to see a file as it is in the editor (unsaved changes \
included), and `end` with a short summary when done. Prefer editing through `step` over shell \
tools like sed: shell edits still show up, but only as highlights after the fact.";

const START_PROMPT: &str = "Pair with me in my editor using the pair tools. Call `start` first. \
Work in small, narrated steps (`say` what you are about to do, then do it), keep each `step` to one \
idea, and stop to `listen` when you need my input or when I interrupt. Edit through `step` rather \
than shell tools so I can follow. When done, call `end` with a short summary.";

fn target_props() -> Value {
    json!({
        "file": {"type": "string", "description": "Path relative to the project root (or absolute). Defaults to the file the agent cursor is in."},
        "line": {"type": "integer", "minimum": 1, "description": "1-based line."},
        "col": {"type": "integer", "minimum": 1, "description": "1-based column in characters."},
        "end_line": {"type": "integer", "minimum": 1, "description": "Range end line (inclusive when end_col is absent)."},
        "end_col": {"type": "integer", "minimum": 1, "description": "Range end column (exclusive)."},
        "find": {"type": "string", "description": "Exact text to find; the first match at or after the agent cursor, wrapping."},
        "nth": {"type": "integer", "minimum": 1, "description": "Use the nth match of `find` instead."},
        "at": {"type": "string", "enum": ["start", "end"], "description": "For points from `find`: start (default) or end of the match."}
    })
}

pub fn tools() -> Value {
    let mut action_props = target_props();
    let extra = json!({
        "type": {"type": "string", "enum": ["say", "move", "select", "type", "type_fast", "delete", "point", "run"]},
        "text": {"type": "string", "description": "say: what to tell the human. type/type_fast: text to insert; put ▌ where the cursor should rest afterwards."},
        "label": {"type": "string", "description": "point: a short label shown at the spot."},
        "command": {"type": "string", "description": "run: a shell command, run in the editor's terminal after the human confirms."},
        "cwd": {"type": "string", "description": "run: working directory, relative to the project root."}
    });
    for (k, v) in extra.as_object().unwrap() {
        action_props[k] = v.clone();
    }
    json!([
        {
            "name": "start",
            "title": "Start pairing",
            "description": "Join the human's editor (opening VS Code on the project if no editor runs pair there). Returns the project root, open files, the agent cursor, and whether commands need confirmation. Call once before other tools.",
            "inputSchema": {"type": "object", "properties": {
                "task": {"type": "string", "description": "One line on what you are about to do, shown to the human."},
                "cwd": {"type": "string", "description": "Your working directory, to pick the right editor when several run pair."},
                "open_editor": {"type": "boolean", "description": "Open the editor on the project if none runs pair there (default true)."},
                "speed": {"type": "number", "minimum": 0.1, "maximum": 20, "description": "Playback speed multiplier (1 = default human pace)."}
            }}
        },
        {
            "name": "step",
            "title": "Play actions",
            "description": "Play a batch of actions in the editor at human pace. Returns when the batch starts playing (status `playing`), or `interrupted` if the human preempted you (with `unplayed` and `discarded` actions), or `user_turn` if the human holds the turn. One batch can wait behind the playing one. Actions: say {text} narrates; move {target} moves the agent cursor; select {target range} highlights; type {text, target?} types at the cursor or selection, char by char (one undo step); type_fast {text, target?} inserts at once; delete {range?} deletes the selection or range; point {target, label?} draws attention; run {command, cwd?} runs a shell command after the human confirms. Targets: file, line, col, end_line, end_col, find, nth, at. A line range without columns covers whole lines.",
            "inputSchema": {"type": "object", "required": ["actions"], "properties": {
                "actions": {"type": "array", "items": {"type": "object", "required": ["type"], "properties": action_props}}
            }}
        },
        {
            "name": "listen",
            "title": "Wait for the human",
            "description": "Wait until the current batch has played and the human says something, hands the turn back, interrupts or a command finishes; or until the timeout. Returns the events since the last report (edits as diffs, messages, command output, outside file changes).",
            "inputSchema": {"type": "object", "properties": {
                "timeout_s": {"type": "number", "minimum": 1, "description": "Give up after this many seconds (default 300)."}
            }}
        },
        {
            "name": "read",
            "title": "Read a file",
            "description": "Read a file as the editor has it, unsaved changes included, with line numbers.",
            "inputSchema": {"type": "object", "required": ["file"], "properties": {
                "file": {"type": "string"},
                "from_line": {"type": "integer", "minimum": 1},
                "to_line": {"type": "integer", "minimum": 1}
            }}
        },
        {
            "name": "end",
            "title": "End pairing",
            "description": "Finish the session after the current batch plays, showing the human a short summary.",
            "inputSchema": {"type": "object", "properties": {
                "summary": {"type": "string", "description": "What you did, in a sentence or two."}
            }}
        }
    ])
}

struct Relay {
    client: Mutex<Option<Arc<Client>>>,
    cwd: PathBuf,
}

impl Relay {
    /// The core to talk to. On `start` (`launch`), an editor is opened on
    /// the project when none runs pair there.
    async fn client(&self, cwd: Option<&Path>, launch: bool) -> Result<Arc<Client>, String> {
        let mut g = self.client.lock().await;
        if let Some(c) = g.as_ref()
            && !c.is_closed()
            && cwd.is_none()
        {
            return Ok(c.clone());
        }
        let cwd = cwd.unwrap_or(&self.cwd);
        let all = discovery::list_instances();
        let inst = match discovery::covering(cwd, &all) {
            Some(i) => i,
            None if launch && crate::launch::enabled() => {
                crate::launch::open(&crate::launch::project_root(cwd)).await?
            }
            None => discovery::pick_instance(cwd, &all)?,
        };
        let c = Arc::new(Client::connect(&inst, "agent").await?);
        *g = Some(c.clone());
        Ok(c)
    }

    async fn call_tool(&self, name: &str, args: Value) -> Value {
        if !matches!(name, "start" | "step" | "listen" | "read" | "end") {
            return tool_error(format!("unknown tool {name}"));
        }
        let cwd = (name == "start").then(|| args.get("cwd").and_then(Value::as_str).map(PathBuf::from)).flatten();
        let launch = name == "start" && args.get("open_editor").and_then(Value::as_bool) != Some(false);
        let client = match self.client(cwd.as_deref(), launch).await {
            Ok(c) => c,
            Err(e) => return tool_error(e),
        };
        match client.call(name, args).await {
            Ok(r) => json!({
                "content": [{"type": "text", "text": serde_json::to_string_pretty(&r).unwrap_or_default()}],
                "structuredContent": r,
                "isError": false
            }),
            Err(e) => tool_error(e),
        }
    }
}

fn tool_error(e: String) -> Value {
    json!({"content": [{"type": "text", "text": e}], "isError": true})
}

fn handle_local(method: &str, params: &Value) -> Option<Result<Value, (i64, String)>> {
    Some(match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(LATEST);
            let version = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { LATEST };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}, "prompts": {}},
                "serverInfo": {"name": "pair", "title": "pair", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "prompts/list" => Ok(json!({"prompts": [{
            "name": "start",
            "title": "Pair with me",
            "description": "Start a pair programming session in the editor.",
            "arguments": [{"name": "task", "description": "What to work on", "required": false}]
        }]})),
        "prompts/get" => {
            if params.get("name").and_then(Value::as_str) != Some("start") {
                return Some(Err((-32602, "unknown prompt".into())));
            }
            let mut text = START_PROMPT.to_string();
            if let Some(t) = params.pointer("/arguments/task").and_then(Value::as_str) {
                text.push_str(&format!("\n\nThe task: {t}"));
            }
            Ok(
                json!({"description": "Pair with me", "messages": [{"role": "user", "content": {"type": "text", "text": text}}]}),
            )
        }
        "resources/list" => Ok(json!({"resources": []})),
        _ => return None,
    })
}

pub async fn run() -> anyhow::Result<()> {
    let relay = Arc::new(Relay { client: Mutex::new(None), cwd: std::env::current_dir()? });
    let (out_tx, mut out_rx) = unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(v) = out_rx.recv().await {
            let _ = stdout.write_all(format!("{v}\n").as_bytes()).await;
            let _ = stdout.flush().await;
        }
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = out_tx
                    .send(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}}));
                continue;
            }
        };
        let Some(id) = msg.get("id").cloned() else { continue }; // notifications
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        if method == "tools/call" {
            let relay = relay.clone();
            let out = out_tx.clone();
            tokio::spawn(async move {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let result = relay.call_tool(name, args).await;
                let _ = out.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
            });
            continue;
        }
        let reply = match handle_local(&method, &params) {
            Some(Ok(r)) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Some(Err((code, m))) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}),
            None => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}})
            }
        };
        let _ = out_tx.send(reply);
    }
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}
