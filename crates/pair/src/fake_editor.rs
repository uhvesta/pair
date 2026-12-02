//! `pair fake-editor`: a headless editor adapter in Rust.
//!
//! It spawns `pair core` like the real adapters do, keeps buffers in memory,
//! saves to disk, runs commands, and answers the `test.*` hooks. The
//! conformance suite runs against it first: it is the reference
//! implementation of the editor protocol.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use pair_core::text::{self, Encoding, Range};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

const ENC: Encoding = Encoding::Utf16;

struct Buf {
    text: String,
    dirty: bool,
    version: u64,
    /// Text before each undo step.
    undo: Vec<String>,
}

#[derive(Default)]
struct Ui {
    cursor: Value,
    highlights: BTreeMap<String, Value>,
    narrations: Vec<Value>,
    status: Value,
    commands: BTreeMap<String, Value>,
    externals: Vec<Value>,
    terminal: String,
}

struct Fake {
    root: PathBuf,
    bufs: BTreeMap<PathBuf, Buf>,
    ui: Ui,
    out: UnboundedSender<Value>,
    next_id: u64,
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

impl Fake {
    fn notify(&self, method: &str, params: Value) {
        let _ = self.out.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn path(&self, p: &str) -> PathBuf {
        let p = Path::new(p);
        if p.is_absolute() { p.to_path_buf() } else { self.root.join(p) }
    }

    fn open(&mut self, path: &Path, reload: bool) -> &mut Buf {
        if reload || !self.bufs.contains_key(path) {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let fresh = !self.bufs.contains_key(path);
            let b = self.bufs.entry(path.to_path_buf()).or_insert(Buf {
                text: String::new(),
                dirty: false,
                version: 0,
                undo: Vec::new(),
            });
            b.text = text;
            b.dirty = false;
            b.version += 1;
            if fresh {
                let (t, v) = (b.text.clone(), b.version);
                self.notify("buffer_opened", json!({"path": path, "text": t, "dirty": false, "version": v}));
            }
        }
        self.bufs.get_mut(path).expect("open")
    }

    fn save(&mut self, path: &Path) -> Result<()> {
        let Some(b) = self.bufs.get_mut(path) else { return Ok(()) };
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(path, &b.text)?;
        b.dirty = false;
        let t = b.text.clone();
        self.notify("buffer_saved", json!({"path": path, "text": t}));
        Ok(())
    }

    fn state(&self) -> Value {
        let buffers: serde_json::Map<String, Value> = self
            .bufs
            .iter()
            .map(|(p, b)| {
                (p.display().to_string(), json!({"text": b.text, "dirty": b.dirty, "undo_depth": b.undo.len()}))
            })
            .collect();
        json!({
            "editor": "fake",
            "buffers": buffers,
            "cursor": self.ui.cursor,
            "highlights": self.ui.highlights,
            "narrations": self.ui.narrations,
            "status": self.ui.status,
            "commands": self.ui.commands,
            "externals": self.ui.externals,
            "terminal": self.ui.terminal,
        })
    }

    fn user_edit(&mut self, p: &Value) -> Result<Value, String> {
        let path = self.path(s(p, "path"));
        let new = s(p, "text").to_string();
        let b = self.open(&path, false);
        let range: Range = match p.get("range") {
            Some(r) => serde_json::from_value(r.clone()).map_err(|e| e.to_string())?,
            None => {
                // Append at the end by default.
                let end = text::pos_of(&b.text, b.text.len(), ENC);
                Range { start: end, end }
            }
        };
        let st = text::offset_of(&b.text, range.start, ENC);
        let en = text::offset_of(&b.text, range.end, ENC).max(st);
        b.undo.push(b.text.clone());
        b.text.replace_range(st..en, &new);
        b.dirty = true;
        b.version += 1;
        let (t, v) = (b.text.clone(), b.version);
        self.notify(
            "buffer_changed",
            json!({"path": path, "version": v, "origin": "user", "dirty": true, "changes": [{"range": range, "text": new}]}),
        );
        Ok(json!({"text": t}))
    }

    fn user_action(&mut self, p: &Value) -> Result<Value, String> {
        match s(p, "action") {
            "message" => self.notify("user_message", json!({"text": s(p, "text")})),
            "interrupt" => self.notify("interrupt", json!({})),
            "pause" => self.notify("pause", json!({})),
            "speed" => self.notify("set_speed", json!({"wpm": p.get("wpm").cloned().unwrap_or(Value::Null)})),
            "resume" => self.notify("resume", json!({})),
            "turn" => self.notify("turn_change", json!({"turn": s(p, "turn")})),
            "decide" => {
                let id = match p.get("request_id").and_then(Value::as_str) {
                    Some(id) => id.to_string(),
                    None => self
                        .ui
                        .commands
                        .iter()
                        .rev()
                        .find(|(_, c)| c["state"] == "requested")
                        .map(|(k, _)| k.clone())
                        .ok_or("no command is waiting for a decision")?,
                };
                if let Some(c) = self.ui.commands.get_mut(&id) {
                    c["state"] = json!("decided");
                }
                self.notify("command_decision", json!({"request_id": id, "decision": s(p, "decision")}));
            }
            "external" => {
                let id = match p.get("id").and_then(Value::as_u64) {
                    Some(id) => id,
                    None => self
                        .ui
                        .externals
                        .iter()
                        .rev()
                        .find(|e| e["kind"] == "show")
                        .and_then(|e| e["id"].as_u64())
                        .ok_or("no outside change is showing")?,
                };
                self.notify("external_decision", json!({"id": id, "decision": s(p, "decision")}));
            }
            "save" => {
                let path = self.path(s(p, "path"));
                self.save(&path).map_err(|e| e.to_string())?;
            }
            "open" => {
                let path = self.path(s(p, "path"));
                self.open(&path, false);
            }
            "viewport" => {
                self.notify("viewport_away", json!({"away": p.get("away").and_then(Value::as_bool).unwrap_or(false)}))
            }
            other => return Err(format!("unknown user action {other:?}")),
        }
        Ok(json!({}))
    }

    fn undo(&mut self, p: &Value) -> Result<Value, String> {
        let path = self.path(s(p, "path"));
        let b = self.bufs.get_mut(&path).ok_or("file not open")?;
        let prev = b.undo.pop().ok_or("nothing to undo")?;
        b.text = prev;
        b.version += 1;
        b.dirty = true;
        let (t, v) = (b.text.clone(), b.version);
        self.notify("buffer_changed", json!({"path": path, "version": v, "origin": "user", "dirty": true, "text": t}));
        Ok(json!({"text": t}))
    }

    fn request(&mut self, method: &str, p: &Value, cmd_tx: &UnboundedSender<Value>) -> Result<Value, String> {
        match method {
            "open_file" => {
                let path = self.path(s(p, "path"));
                let reload = p.get("reload").and_then(Value::as_bool).unwrap_or(false);
                let b = self.open(&path, reload);
                Ok(json!({"path": path, "text": b.text, "dirty": b.dirty, "version": b.version}))
            }
            "apply_edit" => {
                let path = self.path(s(p, "path"));
                let range: Range = serde_json::from_value(p["range"].clone()).map_err(|e| e.to_string())?;
                let new = s(p, "text").to_string();
                let b = self.open(&path, false);
                if s(p, "undo") != "join" || b.undo.is_empty() {
                    b.undo.push(b.text.clone());
                }
                let st = text::offset_of(&b.text, range.start, ENC);
                let en = text::offset_of(&b.text, range.end, ENC).max(st);
                b.text.replace_range(st..en, &new);
                b.dirty = true;
                b.version += 1;
                let v = b.version;
                self.notify(
                    "buffer_changed",
                    json!({"path": path, "version": v, "origin": "agent", "dirty": true, "changes": [{"range": range, "text": new}]}),
                );
                Ok(json!({"version": v}))
            }
            "save_files" | "save_file" => {
                let paths: Vec<PathBuf> = match p.get("paths").and_then(Value::as_array) {
                    Some(a) => a.iter().filter_map(Value::as_str).map(|x| self.path(x)).collect(),
                    None => vec![self.path(s(p, "path"))],
                };
                for path in paths {
                    self.save(&path).map_err(|e| e.to_string())?;
                }
                Ok(json!({}))
            }
            "test.get_state" => Ok(self.state()),
            "test.user_edit" => self.user_edit(p),
            "test.user_action" => self.user_action(p),
            "test.undo" => self.undo(p),
            "test.quit" => {
                // After the reply is out.
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    std::process::exit(0)
                });
                Ok(json!({}))
            }
            "test.run" => {
                // Run a command as the human would in a terminal: for outside edits.
                let out = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(s(p, "command"))
                    .current_dir(&self.root)
                    .output()
                    .map_err(|e| e.to_string())?;
                Ok(json!({"exit_code": out.status.code()}))
            }
            _ if method.starts_with("test.") => Err(format!("unknown test hook {method}")),
            _ => {
                self.notification(method, p, cmd_tx);
                Ok(json!({}))
            }
        }
    }

    fn notification(&mut self, method: &str, p: &Value, cmd_tx: &UnboundedSender<Value>) {
        match method {
            "render_cursor" => {
                self.ui.cursor =
                    if p["path"].is_null() { Value::Null } else { json!({"path": p["path"], "pos": p["pos"]}) };
            }
            "render_highlight" => {
                let id = s(p, "id").to_string();
                if p["range"].is_null() {
                    self.ui.highlights.remove(&id);
                } else {
                    self.ui.highlights.insert(id, p.clone());
                }
            }
            "narrate" => self.ui.narrations.push(json!({"text": p["text"], "kind": p["kind"]})),
            "set_status" => self.ui.status = p.clone(),
            "request_command" => {
                let mut c = p.clone();
                c["state"] = json!("requested");
                self.ui.commands.insert(s(p, "request_id").to_string(), c);
            }
            "command_cancelled" => {
                if let Some(c) = self.ui.commands.get_mut(s(p, "request_id")) {
                    c["state"] = json!("cancelled");
                }
            }
            "run_command" => {
                let id = s(p, "request_id").to_string();
                let entry = self.ui.commands.entry(id.clone()).or_insert_with(|| p.clone());
                entry["state"] = json!("running");
                let cmd = s(p, "command").to_string();
                let cwd = p.get("cwd").and_then(Value::as_str).map_or_else(|| self.root.clone(), PathBuf::from);
                self.ui.terminal.push_str(&format!("$ {cmd}\n"));
                let tx = cmd_tx.clone();
                tokio::spawn(async move {
                    let out =
                        Command::new("sh").arg("-c").arg(&cmd).current_dir(cwd).stdin(Stdio::null()).output().await;
                    let (code, text) = match out {
                        Ok(o) => {
                            let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
                            t.push_str(&String::from_utf8_lossy(&o.stderr));
                            (json!(o.status.code()), t)
                        }
                        Err(e) => (Value::Null, e.to_string()),
                    };
                    let _ = tx.send(json!({"request_id": id, "exit_code": code, "output": text}));
                });
            }
            "show_external" => {
                let mut e = p.clone();
                e["kind"] = json!("show");
                self.ui.externals.push(e);
            }
            "external_conflict" | "external_summary" | "external_note" | "external_replayed" | "external_resolved" => {
                let mut e = p.clone();
                e["kind"] = json!(method.trim_start_matches("external_"));
                self.ui.externals.push(e);
            }
            _ => {}
        }
    }
}

pub async fn run(root: PathBuf, open: Vec<String>) -> Result<()> {
    let root = std::fs::canonicalize(&root).with_context(|| root.display().to_string())?;
    let exe = std::env::var_os("PAIR_BIN").map_or_else(std::env::current_exe, |b| Ok(PathBuf::from(b)))?;
    let mut child = Command::new(exe)
        .arg("core")
        .arg("--root")
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("couldn't start pair core")?;
    let mut core_in = child.stdin.take().expect("stdin");
    let core_out = child.stdout.take().expect("stdout");

    let (out_tx, mut out_rx) = unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Some(v) = out_rx.recv().await {
            if core_in.write_all(format!("{v}\n").as_bytes()).await.is_err() {
                break;
            }
            let _ = core_in.flush().await;
        }
    });
    let (cmd_tx, mut cmd_rx) = unbounded_channel::<Value>();
    let mut fake = Fake { root: root.clone(), bufs: BTreeMap::new(), ui: Ui::default(), out: out_tx, next_id: 1 };

    let mut buffers = Vec::new();
    for f in open {
        let path = fake.path(&f);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        buffers.push(json!({"path": path, "text": text, "dirty": false}));
        fake.bufs.insert(path, Buf { text, dirty: false, version: 1, undo: Vec::new() });
    }
    // Editors read settings from their own config; tests pass them in PAIR_SETTINGS.
    let settings: Value =
        std::env::var("PAIR_SETTINGS").ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    let id = fake.next_id;
    fake.next_id += 1;
    let _ = fake.out.send(json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
        "protocol": pair_core::discovery::EDITOR_PROTOCOL,
        "editor": "fake",
        "root": root,
        "position_encoding": "utf-16",
        "buffers": buffers,
        "settings": settings,
    }}));

    let mut lines = BufReader::new(core_out).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                let Some(method) = msg.get("method").and_then(Value::as_str) else { continue };
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                match msg.get("id") {
                    Some(id) => {
                        let r = fake.request(method, &params, &cmd_tx);
                        let reply = match r {
                            Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
                            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
                        };
                        let _ = fake.out.send(reply);
                    }
                    None => fake.notification(method, &params, &cmd_tx),
                }
            }
            Some(done) = cmd_rx.recv() => {
                let id = s(&done, "request_id").to_string();
                if let Some(c) = fake.ui.commands.get_mut(&id) {
                    c["state"] = json!("done");
                    c["exit_code"] = done["exit_code"].clone();
                }
                fake.ui.terminal.push_str(s(&done, "output"));
                fake.notify("command_output", done);
            }
        }
    }
    let _ = child.wait().await;
    Ok(())
}
