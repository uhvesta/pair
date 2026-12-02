//! Reducer tests: a test clock, an in-memory disk, no editor, no sleeps.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::engine::{CallId, Core, Effect, Input, State};
use crate::env::{Clock, Env, MemFs, TestClock};

const ROOT: &str = "/proj";

/// Drives the reducer the way the runtime does, recording every effect.
struct Store {
    core: Core,
    st: State,
    clock: TestClock,
    fs: MemFs,
    /// Answer editor requests at once, as a well-behaved editor would.
    auto_ack: bool,
    editor_log: Vec<Value>,
    /// When each `editor_log` entry was sent.
    editor_at: Vec<u64>,
    replies: Vec<(CallId, Result<Value, String>)>,
    next_call: CallId,
}

impl Store {
    fn new() -> Self {
        let clock = TestClock::new();
        let fs = MemFs::new();
        let env =
            Env { clock: Arc::new(clock.clone()), fs: Arc::new(fs.clone()), allow_dir: PathBuf::from("/state/allow") };
        Store {
            core: Core::new(env),
            st: State::new(PathBuf::from(ROOT)),
            clock,
            fs,
            auto_ack: true,
            editor_log: Vec::new(),
            editor_at: Vec::new(),
            replies: Vec::new(),
            next_call: 1,
        }
    }

    /// A store with an editor connected and `files` open and saved.
    fn with_files(files: &[(&str, &str)]) -> Self {
        let mut s = Store::new();
        for (p, t) in files {
            s.fs.put(Path::new(ROOT).join(p), t);
        }
        let buffers: Vec<Value> = files.iter().map(|(p, t)| json!({"path": p, "text": t, "dirty": false})).collect();
        s.editor(json!({"jsonrpc": "2.0", "id": "init", "method": "initialize", "params": {
            "protocol": "pair.editor/1", "editor": "test", "root": ROOT, "position_encoding": "utf-8", "buffers": buffers}}));
        s.editor_log.clear();
        s.editor_at.clear();
        s
    }

    fn send(&mut self, input: Input) {
        let effects = self.core.reduce(&mut self.st, input);
        self.run_effects(effects);
        // Due-now wakes fire at once, as in the runtime.
        for _ in 0..10_000 {
            if self.st.next_wake().is_some_and(|w| w <= self.clock.now_ms()) {
                let fx = self.core.reduce(&mut self.st, Input::Tick);
                self.run_effects(fx);
            } else {
                break;
            }
        }
    }

    fn run_effects(&mut self, effects: Vec<Effect>) {
        for e in effects {
            match e {
                Effect::Editor(v) => {
                    self.editor_log.push(v.clone());
                    self.editor_at.push(self.clock.now_ms());
                    if self.auto_ack
                        && let Some(id) = v.get("id").cloned()
                    {
                        let result = self.ack(&v);
                        let fx = self
                            .core
                            .reduce(&mut self.st, Input::Editor(json!({"jsonrpc": "2.0", "id": id, "result": result})));
                        self.run_effects(fx);
                    }
                }
                Effect::Reply { call, result } => self.replies.push((call, result)),
                Effect::Announce { .. } | Effect::Exit => {}
            }
        }
    }

    /// What a fake editor answers.
    fn ack(&self, req: &Value) -> Value {
        let p = &req["params"];
        match req["method"].as_str().unwrap_or("") {
            "open_file" => {
                let path = p["path"].as_str().unwrap();
                let text = match (p.get("reload"), self.st.buffers.get(Path::new(path))) {
                    (None, Some(b)) => b.text.clone(),
                    _ => self.fs.get(path).unwrap_or_default(),
                };
                json!({"path": path, "text": text, "dirty": false})
            }
            _ => json!({}),
        }
    }

    fn editor(&mut self, msg: Value) {
        self.send(Input::Editor(msg));
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.editor(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn call(&mut self, method: &str, params: Value) -> CallId {
        let call = self.next_call;
        self.next_call += 1;
        self.send(Input::Agent { call, method: method.into(), params });
        call
    }

    /// The reply to `call`, which must have arrived.
    fn reply(&mut self, call: CallId) -> Value {
        let i = self.replies.iter().position(|(c, _)| *c == call).unwrap_or_else(|| panic!("no reply to call {call}"));
        let (_, r) = self.replies.remove(i);
        r.unwrap_or_else(|e| panic!("call {call} failed: {e}"))
    }

    fn replied(&self, call: CallId) -> bool {
        self.replies.iter().any(|(c, _)| *c == call)
    }

    fn start(&mut self) {
        let c = self.call("start", json!({"task": "test"}));
        assert_eq!(self.reply(c)["status"], "started");
        self.editor_log.clear();
        self.editor_at.clear();
    }

    /// Move the clock as the runtime's virtual advance does.
    fn advance(&mut self, ms: u64) {
        let target = self.clock.now_ms() + ms;
        while let Some(w) = self.st.next_wake().filter(|w| *w <= target) {
            self.clock.set(w.max(self.clock.now_ms()));
            self.send(Input::Tick);
        }
        self.clock.set(target);
    }

    fn sent(&self, method: &str) -> Vec<&Value> {
        self.editor_log.iter().filter(|v| v["method"] == method).collect()
    }

    fn text(&self, p: &str) -> &str {
        &self.st.buffers[&Path::new(ROOT).join(p)].text
    }
}

#[test]
fn types_at_human_pace_with_one_undo_step_per_edit() {
    let mut s = Store::with_files(&[("a.rs", "fn main() {}\n")]);
    s.start();
    let c =
        s.call("step", json!({"actions": [{"type": "type", "file": "a.rs", "line": 1, "col": 12, "text": "ab\nc"}]}));
    assert_eq!(s.reply(c)["status"], "playing");
    // The file is open already but not in front: it is opened first.
    assert_eq!(s.sent("open_file").len(), 1);
    s.advance(1000);
    let edits: Vec<(String, String, bool)> = s
        .sent("apply_edit")
        .iter()
        .map(|e| {
            (
                e["params"]["text"].as_str().unwrap().to_string(),
                e["params"]["undo"].as_str().unwrap().to_string(),
                e["params"]["last"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        edits,
        vec![
            ("a".into(), "new".into(), false),
            ("b".into(), "join".into(), false),
            ("\n".into(), "join".into(), false),
            ("c".into(), "join".into(), true),
        ]
    );
    assert_eq!(s.text("a.rs"), "fn main() {ab\nc}\n");
    // The first character goes at once; then 45 ms per char, 150 after a newline.
    let times: Vec<u64> =
        s.editor_log.iter().zip(&s.editor_at).filter(|(v, _)| v["method"] == "apply_edit").map(|(_, t)| *t).collect();
    assert_eq!(times, vec![0, 45, 90, 240]);
    // Autosave after the batch.
    assert_eq!(s.sent("save_files").len(), 1);
}

#[test]
fn cadence_after_a_newline_is_slower() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    s.call("step", json!({"actions": [{"type": "type", "file": "a.rs", "line": 1, "text": "x\ny"}]}));
    let at = |s: &Store| s.sent("apply_edit").len();
    assert_eq!(at(&s), 1);
    s.advance(45);
    assert_eq!(at(&s), 2); // the newline
    s.advance(149);
    assert_eq!(at(&s), 2);
    s.advance(1);
    assert_eq!(at(&s), 3);
}

#[test]
fn preemption_stops_the_batch_and_discards_the_queued_one() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    let one = s.call("step", json!({"actions": [{"type": "type", "file": "a.rs", "line": 1, "text": "hello world"}, {"type": "say", "text": "done"}]}));
    assert_eq!(s.reply(one)["status"], "playing");
    let two = s.call("step", json!({"actions": [{"type": "say", "text": "next"}]}));
    assert!(!s.replied(two), "the second batch waits behind the first");
    s.advance(100); // three characters
    assert_eq!(s.text("a.rs"), "hel\n");
    // The human types.
    s.notify("buffer_changed", json!({"path": "a.rs", "origin": "user", "dirty": true,
        "changes": [{"range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 3}}, "text": "!"}]}));
    let r = s.reply(two);
    assert_eq!(r["status"], "interrupted");
    assert_eq!(r["interrupted"]["reason"], "user_edit");
    assert_eq!(r["interrupted"]["discarded"], json!([{"type": "say", "text": "next"}]));
    assert_eq!(r["interrupted"]["unplayed"][0]["typed_so_far"], "hel");
    assert_eq!(r["interrupted"]["unplayed"][1]["type"], "say");
    assert!(
        r["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "user_edit" && e["diff"].as_str().unwrap().contains("+hel!"))
    );
    assert!(s.st.playing.is_none());
    s.advance(1000);
    assert_eq!(s.text("a.rs"), "hel!\n", "nothing more is typed");
    // The agent goes on normally.
    let three = s.call("step", json!({"actions": [{"type": "say", "text": "ok"}]}));
    assert_eq!(s.reply(three)["status"], "playing");
}

#[test]
fn preemption_without_a_queued_batch_is_reported_by_the_next_call() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    let one = s.call(
        "step",
        json!({"actions": [{"type": "say", "text": "a long explanation"}, {"type": "say", "text": "more"}]}),
    );
    s.reply(one);
    s.notify("interrupt", json!({}));
    let two = s.call("step", json!({"actions": [{"type": "say", "text": "x"}]}));
    let r = s.reply(two);
    assert_eq!(r["status"], "interrupted");
    assert_eq!(r["interrupted"]["reason"], "user_interrupt");
    assert_eq!(r["interrupted"]["discarded"], json!([{"type": "say", "text": "x"}]));
    assert_eq!(r["interrupted"]["unplayed"][0]["text"], "more");
}

#[test]
fn edits_from_the_editor_echoing_the_agent_do_not_preempt() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    let one = s.call("step", json!({"actions": [{"type": "type_fast", "file": "a.rs", "line": 1, "text": "x"}, {"type": "say", "text": "hm"}]}));
    s.reply(one);
    s.notify("buffer_changed", json!({"path": "a.rs", "origin": "agent", "text": "x\n"}));
    assert!(s.st.playing.is_some());
}

#[test]
fn queued_step_replies_when_it_starts_playing() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    let one = s.call("step", json!({"actions": [{"type": "say", "text": "first"}]}));
    s.reply(one);
    let two = s.call("step", json!({"actions": [{"type": "say", "text": "second"}]}));
    assert!(!s.replied(two));
    s.advance(899);
    assert!(!s.replied(two));
    s.advance(1);
    let r = s.reply(two);
    assert_eq!(r["status"], "playing");
    assert_eq!(r["previous"]["status"], "done");
    let narr: Vec<&str> = s.sent("narrate").iter().map(|n| n["params"]["text"].as_str().unwrap()).collect();
    assert_eq!(narr, vec!["first", "second"]);
}

#[test]
fn a_run_asks_first_and_allow_always_is_remembered() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    let one = s.call("step", json!({"actions": [{"type": "run", "command": "cargo test"}]}));
    s.reply(one);
    let req = s.sent("request_command");
    assert_eq!(req.len(), 1);
    assert_eq!(req[0]["params"]["rule"], "cargo test");
    let id = req[0]["params"]["request_id"].as_str().unwrap().to_string();
    assert!(s.sent("run_command").is_empty(), "nothing runs before the human decides");
    s.advance(60_000);
    assert!(s.sent("run_command").is_empty());
    s.notify("command_decision", json!({"request_id": id, "decision": "allow_always"}));
    assert_eq!(s.sent("run_command").len(), 1);
    let saved = s.fs.get(crate::allow::allow_file(Path::new("/state/allow"), Path::new(ROOT))).unwrap();
    assert!(saved.contains("\"cargo\", \"test\""), "{saved}");
    let l = s.call("listen", json!({}));
    s.notify("command_output", json!({"request_id": id, "exit_code": 0, "output": "ok\n"}));
    let r = s.reply(l);
    let ev = r["events"].as_array().unwrap().iter().find(|e| e["kind"] == "command").unwrap().clone();
    assert_eq!(ev["decision"], "allowed_always");
    assert_eq!(ev["exit_code"], 0);
    assert_eq!(ev["saved_rule"], "cargo test");

    // Next time it runs without asking, even in a new core.
    let s2 = Store::with_files(&[("a.rs", "\n")]);
    s2.fs.put(crate::allow::allow_file(Path::new("/state/allow"), Path::new(ROOT)), saved);
    let mut s2 = {
        // Re-initialize so the rules load from this disk.
        let fs = s2.fs.clone();
        let mut n = Store::new();
        n.fs = fs.clone();
        n.core = Core::new(Env {
            clock: Arc::new(n.clock.clone()),
            fs: Arc::new(fs),
            allow_dir: PathBuf::from("/state/allow"),
        });
        n.editor(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"editor": "t", "buffers": []}}));
        n
    };
    s2.start();
    let c = s2.call("step", json!({"actions": [{"type": "run", "command": "cargo  test"}, {"type": "run", "command": "cargo test && rm -rf x"}]}));
    s2.reply(c);
    assert!(s2.sent("request_command").is_empty());
    let run = s2.sent("run_command");
    assert_eq!(run.len(), 1);
    let id = run[0]["params"]["request_id"].as_str().unwrap().to_string();
    s2.notify("command_output", json!({"request_id": id, "exit_code": 0, "output": ""}));
    // The compound command asks, despite the rule.
    let req = s2.sent("request_command");
    assert_eq!(req.len(), 1);
    assert_eq!(req[0]["params"]["can_allow"], false);
}

#[test]
fn skip_and_allow_for_session() {
    let mut s = Store::with_files(&[]);
    s.start();
    let c = s.call("step", json!({"actions": [{"type": "run", "command": "ls"}, {"type": "run", "command": "ls"}, {"type": "say", "text": "x"}]}));
    s.reply(c);
    let id = s.sent("request_command")[0]["params"]["request_id"].as_str().unwrap().to_string();
    s.notify("command_decision", json!({"request_id": id, "decision": "allow_session"}));
    let id = s.sent("run_command")[0]["params"]["request_id"].as_str().unwrap().to_string();
    s.notify("command_output", json!({"request_id": id, "exit_code": 0, "output": ""}));
    assert_eq!(s.sent("request_command").len(), 1, "the second ls runs by the session rule");
    assert_eq!(s.sent("run_command").len(), 2);
    assert!(s.fs.get(crate::allow::allow_file(Path::new("/state/allow"), Path::new(ROOT))).is_none());

    let c = s.call("step", json!({"actions": [{"type": "run", "command": "make"}]}));
    s.notify(
        "command_output",
        json!({"request_id": s.sent("run_command")[1]["params"]["request_id"], "exit_code": 0, "output": ""}),
    );
    s.advance(5000);
    s.reply(c);
    let id = s.sent("request_command")[1]["params"]["request_id"].as_str().unwrap().to_string();
    s.notify("command_decision", json!({"request_id": id, "decision": "skip"}));
    assert_eq!(s.sent("run_command").len(), 2);
    let l = s.call("listen", json!({}));
    let r = s.reply(l);
    assert!(r["events"].as_array().unwrap().iter().any(|e| e["decision"] == "skipped"));
}

#[test]
fn confirmation_can_be_turned_off_by_the_editor() {
    let mut s = Store::new();
    s.editor(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"editor": "t", "settings": {"confirm_commands": false}}}));
    s.start();
    let c = s.call("step", json!({"actions": [{"type": "run", "command": "ls"}]}));
    s.reply(c);
    assert!(s.sent("request_command").is_empty());
    assert_eq!(s.sent("run_command").len(), 1);
}

#[test]
fn listen_wakes_on_a_message_and_times_out() {
    let mut s = Store::with_files(&[]);
    s.start();
    let l = s.call("listen", json!({}));
    s.advance(10_000);
    assert!(!s.replied(l));
    s.notify("user_message", json!({"text": "use a BTreeMap"}));
    let r = s.reply(l);
    assert_eq!(r["status"], "ok");
    assert_eq!(r["events"][0]["text"], "use a BTreeMap");
    let l = s.call("listen", json!({"timeout_s": 2}));
    s.advance(1999);
    assert!(!s.replied(l));
    s.advance(1);
    assert_eq!(s.reply(l)["status"], "timeout");
}

#[test]
fn the_user_turn_blocks_steps_until_handed_back() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    s.notify("turn_change", json!({"turn": "user"}));
    let c = s.call("step", json!({"actions": [{"type": "say", "text": "x"}]}));
    let r = s.reply(c);
    assert_eq!(r["status"], "user_turn");
    let l = s.call("listen", json!({}));
    s.notify("buffer_changed", json!({"path": "a.rs", "origin": "user", "text": "mine\n", "dirty": true}));
    assert!(!s.replied(l), "edits alone don't end the human's turn");
    s.notify("turn_change", json!({"turn": "agent"}));
    let r = s.reply(l);
    let kinds: Vec<&str> = r["events"].as_array().unwrap().iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["turn_change", "user_edit"]);
    assert_eq!(r["turn"], "agent");
}

#[test]
fn end_waits_for_the_batch_then_narrates_the_summary() {
    let mut s = Store::with_files(&[]);
    s.start();
    let c = s.call("step", json!({"actions": [{"type": "say", "text": "x"}]}));
    s.reply(c);
    let e = s.call("end", json!({"summary": "Added the cache."}));
    assert!(!s.replied(e));
    s.advance(900);
    let r = s.reply(e);
    assert_eq!(r["status"], "ended");
    assert!(s.sent("narrate").iter().any(|n| n["params"]["text"] == "Added the cache."));
    assert!(s.st.session.is_none());
    let c = s.call("step", json!({"actions": []}));
    assert!(s.replies.iter().any(|(id, r)| *id == c && r.is_err()));
}

#[test]
fn read_numbers_lines_from_the_editor_or_the_disk() {
    let mut s = Store::with_files(&[("a.rs", "one\ntwo\nthree\n")]);
    s.fs.put("/proj/b.rs", "disk\n");
    s.notify("buffer_changed", json!({"path": "a.rs", "origin": "user", "text": "one\nTWO\nthree\n", "dirty": true}));
    let c = s.call("read", json!({"file": "a.rs", "from_line": 2, "to_line": 3}));
    let r = s.reply(c);
    assert_eq!(r["text"], "2: TWO\n3: three\n");
    assert_eq!(r["unsaved_changes"], true);
    let c = s.call("read", json!({"file": "b.rs"}));
    assert_eq!(s.reply(c)["text"], "1: disk\n");
}

#[test]
fn invalid_actions_are_rejected_whole() {
    let mut s = Store::with_files(&[]);
    s.start();
    let c = s.call("step", json!({"actions": [{"type": "say", "text": "x"}, {"type": "move", "lien": 3}]}));
    let (_, r) = s.replies.pop().unwrap();
    let _ = c;
    assert!(r.unwrap_err().contains("action 1"));
    assert!(s.st.playing.is_none());
}

#[test]
fn a_failed_action_stops_the_batch_and_says_why() {
    let mut s = Store::with_files(&[("a.rs", "x\n")]);
    s.start();
    let c = s.call(
        "step",
        json!({"actions": [{"type": "move", "file": "a.rs", "find": "nope"}, {"type": "say", "text": "after"}]}),
    );
    s.reply(c);
    let c = s.call("step", json!({"actions": []}));
    let r = s.reply(c);
    assert_eq!(r["status"], "interrupted");
    assert!(r["interrupted"]["reason"].as_str().unwrap().contains("text not found"));
    assert!(r["events"].as_array().unwrap().iter().any(|e| e["kind"] == "action_failed"));
}

#[test]
fn outside_changes_are_replayed_and_can_be_reverted() {
    let mut s = Store::with_files(&[("a.rs", "a\nmax: 10,\nc\n")]);
    s.start();
    s.advance(500); // baseline scan has run at initialize; nothing changed
    assert!(s.sent("show_external").is_empty());
    // An agent's `sed -i`.
    s.fs.put("/proj/a.rs", "a\nmax: 32,\nc\n");
    s.advance(500);
    assert_eq!(s.sent("open_file").last().unwrap()["params"]["reload"], true);
    let show = s.sent("show_external");
    assert_eq!(show.len(), 1);
    assert_eq!(show[0]["params"]["attribution"], "agent shell (likely)");
    assert_eq!(show[0]["params"]["hunks"][0]["removed"], json!(["max: 10,"]));
    assert!(s.sent("render_highlight").iter().any(|h| h["params"]["kind"] == "external"));
    assert_eq!(s.text("a.rs"), "a\nmax: 32,\nc\n");
    let id = show[0]["params"]["id"].as_u64().unwrap();
    // A step waits behind the replay.
    let c = s.call("step", json!({"actions": [{"type": "say", "text": "x"}]}));
    assert!(!s.replied(c));
    s.notify("external_decision", json!({"id": id, "decision": "revert"}));
    assert_eq!(s.fs.get("/proj/a.rs").unwrap(), "a\nmax: 10,\nc\n");
    let r = s.reply(c);
    let ev: Vec<&Value> = r["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "external_change" || e["kind"] == "external_decision")
        .collect();
    assert_eq!(ev[0]["user_action"], "reverted");
    assert!(ev[0]["diff"].as_str().unwrap().contains("+max: 32,"));
    // Our own revert isn't reported as another outside change.
    s.advance(2000);
    assert_eq!(s.sent("show_external").len(), 1);
}

#[test]
fn saves_are_not_outside_changes_but_dirty_buffers_conflict() {
    let mut s = Store::with_files(&[("a.rs", "a\n"), ("b.rs", "b\n")]);
    s.start();
    // The human edits and saves a.rs.
    s.notify("buffer_changed", json!({"path": "a.rs", "origin": "user", "text": "A\n", "dirty": true}));
    s.fs.put("/proj/a.rs", "A\n");
    s.notify("buffer_saved", json!({"path": "a.rs", "text": "A\n"}));
    // b.rs has unsaved edits when something rewrites it.
    s.notify("buffer_changed", json!({"path": "b.rs", "origin": "user", "text": "mine\n", "dirty": true}));
    s.fs.put("/proj/b.rs", "theirs\n");
    s.advance(600);
    assert!(s.sent("show_external").is_empty());
    let conflict = s.sent("external_conflict");
    assert_eq!(conflict.len(), 1);
    assert_eq!(conflict[0]["params"]["path"], "/proj/b.rs");
}

#[test]
fn many_files_at_once_are_summarized() {
    let files: Vec<(String, String)> = (0..8).map(|i| (format!("f{i}.rs"), "x\n".to_string())).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let mut s = Store::with_files(&refs);
    s.start();
    for (f, _) in &files {
        s.fs.put(Path::new(ROOT).join(f), "y\n");
    }
    s.advance(500);
    assert!(s.sent("show_external").is_empty());
    let sum = s.sent("external_summary");
    assert_eq!(sum[0]["params"]["count"], 8);
}

#[test]
fn speed_scales_every_delay() {
    let mut s = Store::with_files(&[]);
    let c = s.call("start", json!({"speed": 2.0}));
    s.reply(c);
    let c = s.call("step", json!({"actions": [{"type": "say", "text": "a"}, {"type": "say", "text": "b"}]}));
    s.reply(c);
    s.advance(449);
    assert_eq!(s.sent("narrate").iter().filter(|n| n["params"]["kind"] == "say").count(), 1);
    s.advance(1);
    assert_eq!(s.sent("narrate").iter().filter(|n| n["params"]["kind"] == "say").count(), 2);
}

#[test]
fn time_does_not_pass_while_the_editor_owes_a_reply() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.auto_ack = false;
    s.start();
    let c = s.call("step", json!({"actions": [{"type": "type", "file": "a.rs", "line": 1, "text": "ab"}]}));
    s.reply(c);
    let open = s.sent("open_file")[0].clone();
    assert_eq!(s.st.inflight(), 1);
    // Playback waits for the editor; nothing else is typed meanwhile.
    s.advance(5000);
    assert!(s.sent("apply_edit").is_empty());
    let result = s.ack(&open);
    s.editor(json!({"jsonrpc": "2.0", "id": open["id"], "result": result}));
    assert_eq!(s.sent("apply_edit").len(), 1);
}

#[test]
fn the_cursor_marker_places_the_cursor() {
    let mut s = Store::with_files(&[("a.rs", "\n")]);
    s.start();
    let c = s.call("step", json!({"actions": [{"type": "type_fast", "file": "a.rs", "line": 1, "text": "f(▌)"}]}));
    s.reply(c);
    assert_eq!(s.text("a.rs"), "f()\n");
    assert_eq!(s.st.cursor.as_ref().unwrap().1, 2);
    let c = s.call("step", json!({"actions": [{"type": "type", "text": "x"}]}));
    s.advance(1000);
    s.reply(c);
    assert_eq!(s.text("a.rs"), "f(x)\n");
}

#[test]
fn select_then_type_replaces_and_delete_removes_lines() {
    let mut s = Store::with_files(&[("a.rs", "let x = 10;\nkeep\ndrop\n")]);
    s.start();
    let c = s.call(
        "step",
        json!({"actions": [
            {"type": "select", "file": "a.rs", "find": "10"},
            {"type": "type_fast", "text": "32"},
            {"type": "delete", "line": 3}
        ]}),
    );
    s.reply(c);
    s.advance(5000);
    assert_eq!(s.text("a.rs"), "let x = 32;\nkeep\n");
}
