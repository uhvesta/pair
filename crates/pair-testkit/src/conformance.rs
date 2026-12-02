//! What every editor adapter must do, end to end: `pair mcp` (the agent)
//! → core → adapter → editor, with the test playing the human through the
//! adapter's `test.*` hooks.
//!
//! The adapter's `test.get_state` returns at least:
//! `{buffers: {<abs path>: {text, dirty}}, cursor: {path, pos} | null,
//!   highlights: {<id>: {...}}, narrations: [{text, kind}],
//!   commands: {<request_id>: {state, ...}}, externals: [{kind, id, ...}]}`.

use std::future::Future;
use std::pin::Pin;

use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};

use crate::{Launch, Session};

type CaseFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

pub struct Case {
    pub name: &'static str,
    pub launch: fn() -> Launch<'static>,
    pub run: for<'a> fn(&'a Session) -> CaseFuture<'a>,
}

macro_rules! case {
    ($name:ident, $launch:expr, $body:ident) => {
        Case { name: stringify!($name), launch: $launch, run: |s| Box::pin($body(s)) }
    };
}

pub static CASES: &[Case] = &[
    case!(handshake, || Launch { files: &[("a.txt", "one\n")], open: &["a.txt"], ..Launch::default() }, handshake),
    case!(
        cadence_and_single_undo,
        || Launch { files: &[("main.rs", "fn main() {}\n")], open: &["main.rs"], ..Launch::default() },
        cadence_and_single_undo
    ),
    case!(preemption, || Launch { files: &[("a.txt", "\n")], open: &["a.txt"], ..Launch::default() }, preemption),
    case!(
        narrate_point_select,
        || Launch { files: &[("a.py", "def f():\n    return 1\n")], ..Launch::default() },
        narrate_point_select
    ),
    case!(run_confirmation, || Launch { files: &[("a.txt", "\n")], ..Launch::default() }, run_confirmation),
    case!(
        listen_and_turns,
        || Launch { files: &[("a.txt", "x\n")], open: &["a.txt"], ..Launch::default() },
        listen_and_turns
    ),
    case!(
        outside_edit_replay,
        || Launch { files: &[("conf.txt", "a\nmax: 10,\nc\n")], open: &["conf.txt"], ..Launch::default() },
        outside_edit_replay
    ),
    case!(
        read_and_end,
        || Launch { files: &[("a.txt", "one\ntwo\n")], open: &["a.txt"], ..Launch::default() },
        read_and_end
    ),
    case!(typing_speed, || Launch { files: &[("a.txt", "\n")], open: &["a.txt"], ..Launch::default() }, typing_speed),
];

fn status(r: &Value) -> &str {
    r["status"].as_str().unwrap_or("")
}

fn has_event(r: &Value, kind: &str) -> bool {
    r["events"].as_array().is_some_and(|e| e.iter().any(|e| e["kind"] == kind))
}

async fn start(s: &Session) -> Result<Value> {
    let r = s.tool("start", json!({"task": "conformance"})).await?;
    ensure!(status(&r) == "started", "start: {r}");
    Ok(r)
}

async fn handshake(s: &Session) -> Result<()> {
    let tools = s.agent.rpc("tools/list", json!({})).await?;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .ok_or(anyhow!("{tools}"))?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    ensure!(names == ["start", "step", "listen", "read", "end"], "tools: {names:?}");
    let core = s.core_state().await?;
    ensure!(core["session"].is_null(), "{core}");
    let r = start(s).await?;
    ensure!(r["turn"] == "agent", "{r}");
    let core = s.core_state().await?;
    ensure!(core["session"].is_string(), "{core}");
    // The core knows the open buffer from the editor's initialize.
    ensure!(core["buffers"][s.path("a.txt")]["text"] == "one\n", "{core}");
    let ed = s.editor_state().await?;
    ensure!(ed["buffers"][s.path("a.txt")]["text"] == "one\n", "{ed}");
    // Discovery file: private, and a wrong token is refused.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let f = s.state_dir.join("instances").join(format!("{}.json", s.instance.pid));
        let mode = std::fs::metadata(&f)?.permissions().mode() & 0o777;
        ensure!(mode == 0o600, "discovery file mode {mode:o}");
    }
    let mut bad = s.instance.clone();
    bad.token = "0".repeat(64);
    let refused = pair_core::client::Client::connect(&bad, "agent").await;
    ensure!(refused.is_err(), "a wrong token was accepted");
    Ok(())
}

async fn cadence_and_single_undo(s: &Session) -> Result<()> {
    start(s).await?;
    let before = s.buffer("main.rs").await?;
    let r = s
        .tool("step", json!({"actions": [{"type": "type", "file": "main.rs", "line": 1, "col": 12, "text": "ab\nc"}]}))
        .await?;
    ensure!(status(&r) == "playing", "{r}");
    // Typing starts at once, one character at a time: 45 ms, 150 after a newline.
    s.advance(0).await?;
    ensure!(s.buffer("main.rs").await? == "fn main() {a}\n", "t=0: {:?}", s.buffer("main.rs").await?);
    s.advance(44).await?;
    ensure!(s.buffer("main.rs").await? == "fn main() {a}\n", "t=44");
    s.advance(1).await?;
    ensure!(s.buffer("main.rs").await? == "fn main() {ab}\n", "t=45");
    s.advance(45).await?;
    ensure!(s.buffer("main.rs").await? == "fn main() {ab\n}\n", "t=90");
    s.advance(149).await?;
    ensure!(s.buffer("main.rs").await? == "fn main() {ab\n}\n", "t=239");
    s.advance(1).await?;
    let after = s.buffer("main.rs").await?;
    ensure!(after == "fn main() {ab\nc}\n", "t=240: {after:?}");
    // Autosaved when the batch is done.
    s.advance_until("idle", 5_000).await?;
    let disk = std::fs::read_to_string(s.root.join("main.rs"))?;
    ensure!(disk == after, "saved: {disk:?}");
    // One undo takes the whole typed edit back.
    let undone = s.undo("main.rs").await?;
    ensure!(undone == before, "one undo gave {undone:?}, wanted {before:?}");
    Ok(())
}

async fn preemption(s: &Session) -> Result<()> {
    start(s).await?;
    let one = s
        .tool("step", json!({"actions": [{"type": "type", "file": "a.txt", "line": 1, "text": "hello world"}, {"type": "say", "text": "done"}]}))
        .await?;
    ensure!(status(&one) == "playing", "{one}");
    let human = async {
        s.wait_for("step_pending").await?;
        s.advance(0).await?;
        s.advance(100).await?; // h e l
        let t = s.buffer("a.txt").await?;
        ensure!(t == "hel\n", "typed so far: {t:?}");
        let at = json!({"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 3}});
        s.user_edit("a.txt", Some(at), "!").await?;
        anyhow::Ok(())
    };
    let (two, h) = tokio::join!(s.tool("step", json!({"actions": [{"type": "say", "text": "next"}]})), human);
    h?;
    let two = two?;
    ensure!(status(&two) == "interrupted", "{two}");
    let i = &two["interrupted"];
    ensure!(i["reason"] == "user_edit", "{two}");
    ensure!(i["discarded"] == json!([{"type": "say", "text": "next"}]), "{two}");
    ensure!(i["unplayed"][0]["typed_so_far"] == "hel", "{two}");
    ensure!(i["unplayed"][1]["type"] == "say", "{two}");
    let edit = two["events"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["kind"] == "user_edit")
        .ok_or(anyhow!("no user_edit event: {two}"))?;
    ensure!(edit["diff"].as_str().unwrap_or("").contains("+hel!"), "{edit}");
    s.advance(2_000).await?;
    ensure!(s.buffer("a.txt").await? == "hel!\n", "nothing more is typed");
    let three = s.tool("step", json!({"actions": [{"type": "say", "text": "ok"}]})).await?;
    ensure!(status(&three) == "playing", "{three}");
    Ok(())
}

async fn narrate_point_select(s: &Session) -> Result<()> {
    start(s).await?;
    let r = s
        .tool(
            "step",
            json!({"actions": [
                {"type": "say", "text": "This returns a constant."},
                {"type": "point", "file": "a.py", "find": "return 1", "label": "here"},
                {"type": "select", "file": "a.py", "find": "1", "nth": 1},
                {"type": "type", "text": "42"}
            ]}),
        )
        .await?;
    ensure!(status(&r) == "playing", "{r}");
    s.advance(0).await?;
    let ed = s.editor_state().await?;
    let said = ed["narrations"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|n| n["text"] == "This returns a constant." && n["kind"] == "say");
    ensure!(said, "narrations: {}", ed["narrations"]);
    // say: max(chars × 18, 900) ms; then point opens the file and shows a highlight.
    s.advance(900).await?;
    let ed = s.editor_state().await?;
    ensure!(ed["highlights"]["point"]["kind"] == "point", "highlights: {}", ed["highlights"]);
    s.advance_until("idle", 10_000).await?;
    let ed = s.editor_state().await?;
    ensure!(ed["highlights"].get("point").is_none_or(Value::is_null), "the point stays: {}", ed["highlights"]);
    ensure!(s.buffer("a.py").await? == "def f():\n    return 42\n", "{}", s.buffer("a.py").await?);
    ensure!(ed["cursor"]["path"] == s.path("a.py"), "cursor: {}", ed["cursor"]);
    ensure!(ed["cursor"]["pos"] == json!({"line": 1, "character": 13}), "cursor after typing: {}", ed["cursor"]);
    Ok(())
}

async fn run_confirmation(s: &Session) -> Result<()> {
    start(s).await?;
    let r = s.tool("step", json!({"actions": [{"type": "run", "command": "echo pair-ran"}]})).await?;
    ensure!(status(&r) == "playing", "{r}");
    s.advance_until("command_requested", 5_000).await?;
    let ed = s.editor_state().await?;
    let req = ed["commands"]
        .as_object()
        .and_then(|m| m.values().find(|c| c["state"] == "requested"))
        .ok_or(anyhow!("no request shown: {ed}"))?;
    ensure!(req["command"] == "echo pair-ran" && req["can_allow"] == true, "{req}");
    // Nothing runs before the human decides, however long they take.
    s.advance(60_000).await?;
    ensure!(s.core_state().await?["playing"]["wait"].as_str().unwrap_or("").contains("Decision"), "still waiting");
    s.user("decide", json!({"decision": "allow_always"})).await?;
    let l = s.tool("listen", json!({"timeout_s": 600})).await?;
    let cmd = l["events"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["kind"] == "command")
        .ok_or(anyhow!("no command event: {l}"))?;
    ensure!(cmd["decision"] == "allowed_always" && cmd["exit_code"] == 0, "{cmd}");
    ensure!(cmd["output"].as_str().unwrap_or("").contains("pair-ran"), "{cmd}");
    s.advance_until("idle", 5_000).await?;
    // Remembered on disk, privately; the same command now runs without asking.
    let core = s.core_state().await?;
    ensure!(core["allow_always"] == json!(["echo pair-ran"]), "{core}");
    let allow_dir = s.state_dir.join("allow");
    let file = std::fs::read_dir(&allow_dir)?.flatten().next().ok_or(anyhow!("no allow file"))?.path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file)?.permissions().mode() & 0o777;
        ensure!(mode == 0o600, "allow file mode {mode:o}");
    }
    s.tool("step", json!({"actions": [{"type": "run", "command": "echo pair-ran"}]})).await?;
    let l = s.tool("listen", json!({"timeout_s": 600})).await?;
    let cmd = l["events"].as_array().into_iter().flatten().find(|e| e["kind"] == "command").ok_or(anyhow!("{l}"))?;
    ensure!(cmd["decision"] == "allowed_by_rule", "{cmd}");
    s.advance_until("idle", 5_000).await?;
    // Skip: the agent hears it was skipped, nothing runs.
    s.tool("step", json!({"actions": [{"type": "run", "command": "touch should-not-exist"}]})).await?;
    s.advance_until("command_requested", 5_000).await?;
    s.user("decide", json!({"decision": "skip"})).await?;
    let l = s.tool("listen", json!({})).await?;
    let skipped =
        l["events"].as_array().into_iter().flatten().any(|e| e["kind"] == "command" && e["decision"] == "skipped");
    ensure!(skipped, "{l}");
    s.advance_until("idle", 5_000).await?;
    ensure!(!s.root.join("should-not-exist").exists(), "a skipped command ran");
    Ok(())
}

async fn listen_and_turns(s: &Session) -> Result<()> {
    start(s).await?;
    let human = async {
        s.wait_for("listen_pending").await?;
        s.advance(10_000).await?;
        s.user("message", json!({"text": "use a BTreeMap"})).await?;
        anyhow::Ok(())
    };
    let (l, h) = tokio::join!(s.tool("listen", json!({})), human);
    h?;
    let l = l?;
    ensure!(status(&l) == "ok", "{l}");
    ensure!(l["events"][0]["kind"] == "user_message" && l["events"][0]["text"] == "use a BTreeMap", "{l}");

    // The human takes the turn: steps wait; their edits are reported when they hand it back.
    s.user("turn", json!({"turn": "user"})).await?;
    let r = s.tool("step", json!({"actions": [{"type": "say", "text": "x"}]})).await?;
    ensure!(status(&r) == "user_turn", "{r}");
    let human = async {
        s.wait_for("listen_pending").await?;
        s.user_edit("a.txt", None, "mine\n").await?;
        s.advance(1_000).await?;
        let core = s.core_state().await?;
        ensure!(core["listen_pending"] == true, "edits alone don't end the human's turn");
        s.user("turn", json!({"turn": "agent"})).await?;
        anyhow::Ok(())
    };
    let (l, h) = tokio::join!(s.tool("listen", json!({})), human);
    h?;
    let l = l?;
    ensure!(l["turn"] == "agent", "{l}");
    ensure!(has_event(&l, "turn_change") && has_event(&l, "user_edit"), "{l}");
    Ok(())
}

async fn outside_edit_replay(s: &Session) -> Result<()> {
    start(s).await?;
    s.advance(1_000).await?;
    // An agent's `sed -i`, behind the editor's back.
    std::fs::write(s.root.join("conf.txt"), "a\nmax: 32,\nc\n")?;
    s.advance_until("external_pending", 10_000).await?;
    // The replay: reload, then each hunk highlighted in turn.
    s.advance_until("idle", 10_000).await?;
    let ed = s.editor_state().await?;
    ensure!(ed["buffers"][s.path("conf.txt")]["text"] == "a\nmax: 32,\nc\n", "reloaded: {ed}");
    let shown = ed["externals"].as_array().into_iter().flatten().any(|e| e["kind"] == "show");
    ensure!(shown, "externals: {}", ed["externals"]);
    s.user("external", json!({"decision": "revert"})).await?;
    s.advance_until("idle", 5_000).await?;
    let r = s.tool("step", json!({"actions": [{"type": "say", "text": "noted"}]})).await?;
    let ev = r["events"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["kind"] == "external_change")
        .ok_or(anyhow!("no external_change: {r}"))?;
    let reverted = r["events"].as_array().into_iter().flatten().any(|e| e["user_action"] == "reverted");
    ensure!(reverted, "{r}");
    ensure!(ev["diff"].as_str().unwrap_or("").contains("+max: 32,"), "{ev}");
    ensure!(std::fs::read_to_string(s.root.join("conf.txt"))? == "a\nmax: 10,\nc\n", "reverted on disk");
    s.advance_until("idle", 5_000).await?;
    ensure!(s.buffer("conf.txt").await? == "a\nmax: 10,\nc\n", "reverted in the editor");
    // Our own revert is not another outside change.
    s.advance(3_000).await?;
    let core = s.core_state().await?;
    ensure!(core["externals"].as_array().is_none_or(|e| e.iter().all(|x| x["user_action"] != "pending")), "{core}");
    Ok(())
}

async fn read_and_end(s: &Session) -> Result<()> {
    start(s).await?;
    let at = json!({"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}});
    s.user_edit("a.txt", Some(at), "TWO").await?;
    let r = s.tool("read", json!({"file": "a.txt", "from_line": 2})).await?;
    ensure!(r["text"] == "2: TWO\n", "{r}");
    ensure!(r["unsaved_changes"] == true, "{r}");
    s.tool("step", json!({"actions": [{"type": "say", "text": "wrapping up"}]})).await?;
    let human = async {
        s.wait_for("end_pending").await?;
        s.advance_until("no_session", 10_000).await?;
        anyhow::Ok(())
    };
    let (e, h) = tokio::join!(s.tool("end", json!({"summary": "Renamed two."})), human);
    h?;
    let e = e?;
    ensure!(status(&e) == "ended", "{e}");
    let ed = s.editor_state().await?;
    let summary = ed["narrations"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|n| n["text"] == "Renamed two." && n["kind"] == "summary");
    ensure!(summary, "narrations: {}", ed["narrations"]);
    ensure!(ed["cursor"].is_null(), "the agent cursor is gone: {}", ed["cursor"]);
    let after = s.agent.tool("step", json!({"actions": []})).await?;
    ensure!(after.is_err(), "a step after end should fail");
    Ok(())
}

/// The human sets the typing speed in words a minute; the agent can't
/// override it, and clearing it gives the choice back.
async fn typing_speed(s: &Session) -> Result<()> {
    // 100 WPM is 500 characters a minute: one every 120 ms.
    s.user("speed", json!({"wpm": 100})).await?;
    let r = s.tool("start", json!({"task": "speed", "speed": 5})).await?;
    ensure!(r["wpm"] == 100 && r["speed_set_by_human"] == true, "start: {r}");
    s.tool("step", json!({"actions": [{"type": "type", "file": "a.txt", "line": 1, "col": 1, "text": "abc"}]})).await?;
    s.advance(0).await?;
    ensure!(s.buffer("a.txt").await? == "a\n", "t=0");
    s.advance(119).await?;
    ensure!(s.buffer("a.txt").await? == "a\n", "t=119: {:?}", s.buffer("a.txt").await?);
    s.advance(1).await?;
    ensure!(s.buffer("a.txt").await? == "ab\n", "t=120: {:?}", s.buffer("a.txt").await?);
    s.advance_until("idle", 5_000).await?;
    // Cleared: back to the default 45 ms a character.
    s.user("speed", json!({"wpm": null})).await?;
    // `listen` times out on the virtual clock, so move it along meanwhile.
    let (l, adv) = tokio::join!(s.tool("listen", json!({"timeout_s": 1})), async {
        s.wait_for("listen_pending").await?;
        s.advance(1_000).await
    });
    adv?;
    let l = l?;
    let ev = l["events"].as_array().into_iter().flatten().find(|e| e["kind"] == "speed").cloned();
    ensure!(ev.is_some_and(|e| e["wpm"] == 267), "the agent hears about the change: {l}");
    s.tool("step", json!({"actions": [{"type": "type", "file": "a.txt", "line": 1, "col": 4, "text": "de"}]})).await?;
    s.advance(0).await?;
    s.advance(44).await?;
    ensure!(s.buffer("a.txt").await? == "abcd\n", "t=44: {:?}", s.buffer("a.txt").await?);
    s.advance(1).await?;
    ensure!(s.buffer("a.txt").await? == "abcde\n", "t=45: {:?}", s.buffer("a.txt").await?);
    Ok(())
}
