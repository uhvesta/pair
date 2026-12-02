//! The core as a reducer: `reduce(state, input) -> effects`.
//!
//! Everything that happens to the core is an [`Input`]: a message from the
//! editor, a tool call from the agent, or the clock moving. Everything it
//! does is an [`Effect`]: a message to the editor or a reply to a call. The
//! reducer reads time and disk only through its [`Env`], so a test drives
//! it with a test clock and an in-memory disk and checks each effect.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::actions::{self, Action, CURSOR_MARKER, Target};
use crate::allow::{self, Rule};
use crate::env::Env;
use crate::text::{self, Encoding, Pos, Range};
use crate::watch::{self, FsChange, Hunk, Watch};

/// Who to reply to. The runtime maps it to a connection and request id.
pub type CallId = u64;

/// Base delays, in milliseconds at speed 1.
pub mod cadence {
    pub const CHAR: u64 = 45;
    pub const NEWLINE: u64 = 150;
    pub const MOVE: u64 = 350;
    pub const SELECT: u64 = 450;
    pub const TYPE_FAST: u64 = 300;
    pub const DELETE: u64 = 350;
    pub const POINT: u64 = 1200;
    pub const HUNK: u64 = 700;
    pub const WATCH: u64 = 500;
    pub const LISTEN_TIMEOUT: u64 = 300_000;

    /// Typing speed multiplier for `wpm` words a minute (a word is 5
    /// characters, the usual convention). Speed 1 is 60000 / (5 × 45) ≈ 267 WPM.
    pub fn speed_for_wpm(wpm: f64) -> f64 {
        (wpm * 5.0 * CHAR as f64 / 60_000.0).clamp(MIN_SPEED, MAX_SPEED)
    }

    /// Words a minute at a speed multiplier, rounded.
    pub fn wpm_for_speed(speed: f64) -> u64 {
        (speed * 60_000.0 / (5.0 * CHAR as f64)).round() as u64
    }

    pub const MIN_SPEED: f64 = 0.1;
    pub const MAX_SPEED: f64 = 20.0;

    /// How long a narration stays the only thing happening.
    pub fn say(chars: usize) -> u64 {
        (chars as u64 * 18).clamp(900, 4500)
    }
}

/// More files than this changing in one scan are summarized, not replayed.
pub const BURST: usize = 5;
const MAX_OUTPUT: usize = 8000;
const MAX_DIFF: usize = 4000;
const MAX_READ_LINES: usize = 2000;

#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    /// A JSON-RPC message from the editor adapter.
    Editor(Value),
    EditorClosed,
    /// An agent tool call: `start`, `step`, `listen`, `read`, `end`.
    Agent {
        call: CallId,
        method: String,
        params: Value,
    },
    /// A test-control request for the editor (`test.<method>`).
    TestEditor {
        call: CallId,
        method: String,
        params: Value,
    },
    /// The clock moved; fire what is due.
    Tick,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// One JSON-RPC message to the editor.
    Editor(Value),
    Reply {
        call: CallId,
        result: Result<Value, String>,
    },
    /// The editor said hello: write the discovery file.
    Announce {
        editor: String,
    },
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    Agent,
    User,
}

impl Turn {
    fn as_str(self) -> &'static str {
        match self {
            Turn::Agent => "agent",
            Turn::User => "user",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub text: String,
    pub dirty: bool,
    /// Text before the first user edit not yet reported to the agent.
    pub user_base: Option<String>,
    /// Content of the last save, as the editor reported it.
    pub saved: Option<String>,
    /// The last change came from disk (the editor reloaded the file).
    pub reloaded: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub id: String,
    pub task: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub speed: f64,
    /// The human chose the speed (`wpm`, `set_speed`): the agent's `start`
    /// can't change it.
    pub speed_by_user: bool,
    pub confirm_commands: bool,
    pub autosave: bool,
    pub watch: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { speed: 1.0, speed_by_user: false, confirm_commands: true, autosave: true, watch: true }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypeState {
    path: PathBuf,
    chars: Vec<char>,
    marker: Option<usize>,
    start: usize,
    replace_end: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Wait {
    None,
    Editor(u64),
    Decision(String),
    Output(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlayKind {
    Agent { batch: u64 },
    Replay { change: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Playback {
    pub kind: PlayKind,
    pub actions: Vec<Action>,
    pub idx: usize,
    pub typed: usize,
    pub type_state: Option<TypeState>,
    pub next_at: Option<u64>,
    pub wait: Wait,
    /// Delay to wait once the editor acknowledges.
    pub after: u64,
    pub touched: BTreeSet<PathBuf>,
    pub replay_step: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Queued {
    pub call: CallId,
    pub batch: u64,
    pub actions: Vec<Action>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct External {
    pub id: u64,
    pub path: PathBuf,
    pub old: Option<String>,
    pub new: String,
    pub hunks: Vec<Hunk>,
    pub attribution: String,
    pub user_action: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    pub command: String,
    pub cwd: PathBuf,
    pub decision: Option<String>,
    pub saved_rule: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Pending {
    Play,
    Open,
    Save,
    Reload,
    Test(CallId),
}

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub root: PathBuf,
    pub editor: Option<String>,
    pub encoding: Encoding,
    pub settings: Settings,
    pub next_id: u64,
    pub pending: BTreeMap<u64, Pending>,
    pub buffers: BTreeMap<PathBuf, Buffer>,
    pub cursor: Option<(PathBuf, usize)>,
    pub selection: Option<(PathBuf, usize, usize)>,
    pub session: Option<Session>,
    pub sessions: u64,
    pub turn: Turn,
    pub paused: bool,
    pub viewport_away: bool,
    pub playing: Option<Playback>,
    pub queued: Option<Queued>,
    pub next_batch: u64,
    pub last_batch: Option<Value>,
    pub replays: VecDeque<External>,
    pub externals: BTreeMap<u64, External>,
    pub next_change: u64,
    pub events: Vec<Value>,
    pub wake: bool,
    pub user_edited: BTreeSet<PathBuf>,
    pub pending_interrupt: Option<Value>,
    pub listen: Option<(CallId, u64)>,
    pub end_call: Option<(CallId, Option<String>)>,
    pub allow_session: Vec<Rule>,
    pub allow_always: Vec<Rule>,
    pub commands: BTreeMap<String, Command>,
    pub next_command: u64,
    pub running: Option<String>,
    pub watch: Watch,
    pub watch_next: u64,
    pub status: Value,
}

impl State {
    pub fn new(root: PathBuf) -> Self {
        State {
            root,
            editor: None,
            encoding: Encoding::Utf16,
            settings: Settings::default(),
            next_id: 1,
            pending: BTreeMap::new(),
            buffers: BTreeMap::new(),
            cursor: None,
            selection: None,
            session: None,
            sessions: 0,
            turn: Turn::Agent,
            paused: false,
            viewport_away: false,
            playing: None,
            queued: None,
            next_batch: 1,
            last_batch: None,
            replays: VecDeque::new(),
            externals: BTreeMap::new(),
            next_change: 1,
            events: Vec::new(),
            wake: false,
            user_edited: BTreeSet::new(),
            pending_interrupt: None,
            listen: None,
            end_call: None,
            allow_session: Vec::new(),
            allow_always: Vec::new(),
            commands: BTreeMap::new(),
            next_command: 1,
            running: None,
            watch: Watch::default(),
            watch_next: 0,
            status: Value::Null,
        }
    }

    /// Editor requests awaiting a reply.
    pub fn inflight(&self) -> usize {
        self.pending.len()
    }

    /// Whether an agent batch plays or waits to.
    pub fn busy(&self) -> bool {
        self.queued.is_some() || matches!(&self.playing, Some(p) if matches!(p.kind, PlayKind::Agent { .. }))
    }

    /// When the reducer next wants a [`Input::Tick`].
    pub fn next_wake(&self) -> Option<u64> {
        let mut t: Option<u64> = None;
        let mut take = |x: u64| t = Some(t.map_or(x, |y| y.min(x)));
        if let Some(p) = &self.playing
            && !self.paused
            && p.wait == Wait::None
            && let Some(at) = p.next_at
        {
            take(at);
        }
        if self.editor.is_some() && self.settings.watch {
            take(self.watch_next);
        }
        if let Some((_, at)) = self.listen {
            take(at);
        }
        t
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).map_or_else(|_| p.display().to_string(), |r| r.display().to_string())
    }

    fn resolve(&self, s: &str) -> PathBuf {
        let p = Path::new(s);
        let joined = if p.is_absolute() { p.to_path_buf() } else { self.root.join(p) };
        normalize(&joined)
    }

    fn delay(&self, base: u64) -> u64 {
        ((base as f64) / self.settings.speed.clamp(cadence::MIN_SPEED, cadence::MAX_SPEED)).round() as u64
    }

    fn cursor_in(&self, path: &Path) -> usize {
        match &self.cursor {
            Some((p, o)) if p == path => *o,
            _ => 0,
        }
    }
}

/// Lexically remove `.` and `..`.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The core. It holds its dependencies; all state is in [`State`].
pub struct Core {
    pub env: Env,
}

struct Fx<'a> {
    out: &'a mut Vec<Effect>,
}

impl Fx<'_> {
    fn notify(&mut self, method: &str, params: Value) {
        self.out.push(Effect::Editor(json!({"jsonrpc": "2.0", "method": method, "params": params})));
    }
    fn reply(&mut self, call: CallId, result: Result<Value, String>) {
        self.out.push(Effect::Reply { call, result });
    }
}

fn request(st: &mut State, fx: &mut Fx, method: &str, params: Value, kind: Pending) -> u64 {
    let id = st.next_id;
    st.next_id += 1;
    st.pending.insert(id, kind);
    fx.out.push(Effect::Editor(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})));
    id
}

fn respond(fx: &mut Fx, id: &Value, result: Result<Value, String>) {
    let msg = match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
    };
    fx.out.push(Effect::Editor(msg));
}

fn str_param<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

impl Core {
    pub fn new(env: Env) -> Self {
        Core { env }
    }

    fn now(&self) -> u64 {
        self.env.clock.now_ms()
    }

    pub fn reduce(&self, st: &mut State, input: Input) -> Vec<Effect> {
        let mut out = Vec::new();
        let mut fx = Fx { out: &mut out };
        match input {
            Input::Editor(msg) => self.on_editor(st, &mut fx, msg),
            Input::EditorClosed => fx.out.push(Effect::Exit),
            Input::Agent { call, method, params } => self.on_agent(st, &mut fx, call, &method, params),
            Input::TestEditor { call, method, params } => {
                request(st, &mut fx, &format!("test.{method}"), params, Pending::Test(call));
            }
            Input::Tick => self.on_tick(st, &mut fx),
        }
        self.pump(st, &mut fx);
        out
    }

    // MARK: - Editor messages

    fn on_editor(&self, st: &mut State, fx: &mut Fx, msg: Value) {
        let method = msg.get("method").and_then(Value::as_str).map(str::to_string);
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match (method, id) {
            (Some(m), Some(id)) => {
                let r = self.on_editor_request(st, fx, &m, &params);
                respond(fx, &id, r);
            }
            (Some(m), None) => self.on_editor_notification(st, fx, &m, &params),
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else { return };
                let result = match msg.get("error") {
                    Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("editor error").to_string()),
                    None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                };
                self.on_editor_response(st, fx, id, result);
            }
            (None, None) => {}
        }
    }

    fn on_editor_request(&self, st: &mut State, fx: &mut Fx, method: &str, p: &Value) -> Result<Value, String> {
        match method {
            "initialize" => {
                let name = str_param(p, "editor").unwrap_or("editor").to_string();
                st.encoding = match str_param(p, "position_encoding") {
                    Some("utf-8") => Encoding::Utf8,
                    _ => Encoding::Utf16,
                };
                if let Some(s) = p.get("settings") {
                    if let Some(b) = s.get("confirm_commands").and_then(Value::as_bool) {
                        st.settings.confirm_commands = b;
                    }
                    if let Some(b) = s.get("autosave").and_then(Value::as_bool) {
                        st.settings.autosave = b;
                    }
                    if let Some(b) = s.get("watch").and_then(Value::as_bool) {
                        st.settings.watch = b;
                    }
                    if let Some(x) = s.get("speed").and_then(Value::as_f64) {
                        st.settings.speed = x.clamp(cadence::MIN_SPEED, cadence::MAX_SPEED);
                    }
                    if let Some(w) = s.get("wpm").and_then(Value::as_f64).filter(|w| *w > 0.0) {
                        st.settings.speed = cadence::speed_for_wpm(w);
                        st.settings.speed_by_user = true;
                    }
                }
                for b in p.get("buffers").and_then(Value::as_array).into_iter().flatten() {
                    self.open_buffer(st, b);
                }
                st.editor = Some(name.clone());
                st.allow_always = allow::load(self.env.fs.as_ref(), &self.env.allow_dir, &st.root);
                if st.settings.watch && !st.watch.ready {
                    st.watch.baseline(self.env.fs.as_ref(), &st.root);
                }
                st.watch_next = self.now() + cadence::WATCH;
                fx.out.push(Effect::Announce { editor: name });
                self.set_status(st, fx);
                Ok(json!({
                    "protocol": crate::discovery::EDITOR_PROTOCOL,
                    "core_version": env!("CARGO_PKG_VERSION"),
                    "root": st.root,
                }))
            }
            _ => Err(format!("unknown method {method}")),
        }
    }

    fn open_buffer(&self, st: &mut State, b: &Value) {
        let Some(path) = str_param(b, "path") else { return };
        let path = st.resolve(path);
        let text = str_param(b, "text").unwrap_or("").to_string();
        let dirty = b.get("dirty").and_then(Value::as_bool).unwrap_or(false);
        let saved = if dirty { None } else { Some(text.clone()) };
        st.buffers.insert(path, Buffer { text, dirty, user_base: None, saved, reloaded: false });
    }

    fn on_editor_notification(&self, st: &mut State, fx: &mut Fx, method: &str, p: &Value) {
        match method {
            "buffer_opened" => self.open_buffer(st, p),
            "buffer_closed" => {
                if let Some(path) = str_param(p, "path") {
                    let path = st.resolve(path);
                    if !st.user_edited.contains(&path) {
                        st.buffers.remove(&path);
                    }
                }
            }
            "buffer_saved" => {
                let Some(path) = str_param(p, "path") else { return };
                let path = st.resolve(path);
                if let Some(b) = st.buffers.get_mut(&path) {
                    if let Some(t) = str_param(p, "text") {
                        b.text = t.to_string();
                    }
                    b.saved = Some(b.text.clone());
                    b.dirty = false;
                    b.reloaded = false;
                }
            }
            "buffer_changed" => self.on_buffer_changed(st, fx, p),
            "user_message" => {
                let text = str_param(p, "text").unwrap_or("").to_string();
                self.push_event(st, json!({"kind": "user_message", "text": text}), true);
                self.preempt(st, fx, "user_message");
            }
            "interrupt" => {
                self.push_event(st, json!({"kind": "interrupt"}), true);
                self.preempt(st, fx, "user_interrupt");
            }
            "set_speed" => {
                // `wpm` (words a minute) or `speed` (a multiplier); 0 or
                // null gives the choice back to the agent, at speed 1.
                let wpm = p.get("wpm").and_then(Value::as_f64).filter(|w| *w > 0.0);
                let speed = p.get("speed").and_then(Value::as_f64).filter(|x| *x > 0.0);
                match wpm.map(cadence::speed_for_wpm).or(speed) {
                    Some(x) => {
                        st.settings.speed = x.clamp(cadence::MIN_SPEED, cadence::MAX_SPEED);
                        st.settings.speed_by_user = true;
                    }
                    None => {
                        st.settings.speed = 1.0;
                        st.settings.speed_by_user = false;
                    }
                }
                let wpm = cadence::wpm_for_speed(st.settings.speed);
                self.push_event(st, json!({"kind": "speed", "wpm": wpm, "speed": st.settings.speed}), false);
                self.set_status(st, fx);
            }
            "pause" => {
                if !st.paused {
                    st.paused = true;
                    self.push_event(st, json!({"kind": "paused"}), false);
                    self.set_status(st, fx);
                }
            }
            "resume" => {
                if st.paused {
                    st.paused = false;
                    let now = self.now();
                    if let Some(pb) = &mut st.playing
                        && let Some(at) = pb.next_at
                    {
                        pb.next_at = Some(at.max(now));
                    }
                    self.push_event(st, json!({"kind": "resumed"}), false);
                    self.set_status(st, fx);
                }
            }
            "turn_change" => {
                let turn = if str_param(p, "turn") == Some("user") { Turn::User } else { Turn::Agent };
                if turn != st.turn {
                    st.turn = turn;
                    self.push_event(st, json!({"kind": "turn_change", "turn": turn.as_str()}), true);
                    if turn == Turn::User {
                        self.preempt(st, fx, "user_took_turn");
                    }
                    self.set_status(st, fx);
                }
            }
            "viewport_away" => {
                let away = p.get("away").and_then(Value::as_bool).unwrap_or(false);
                if away != st.viewport_away {
                    st.viewport_away = away;
                    self.push_event(st, json!({"kind": "viewport", "user_watching": !away}), false);
                }
            }
            "command_decision" => self.on_command_decision(st, fx, p),
            "command_output" => self.on_command_output(st, p),
            "external_decision" => self.on_external_decision(st, fx, p),
            _ => {}
        }
    }

    fn on_buffer_changed(&self, st: &mut State, fx: &mut Fx, p: &Value) {
        let Some(path) = str_param(p, "path") else { return };
        let path = st.resolve(path);
        let origin = str_param(p, "origin").unwrap_or("user");
        if origin == "agent" {
            return;
        }
        let enc = st.encoding;
        let dirty = p.get("dirty").and_then(Value::as_bool);
        let Some(buf) = st.buffers.get_mut(&path) else {
            // A buffer we never saw: take the full text if given.
            if let Some(t) = str_param(p, "text") {
                st.buffers.insert(
                    path.clone(),
                    Buffer {
                        text: t.to_string(),
                        dirty: dirty.unwrap_or(true),
                        user_base: None,
                        saved: None,
                        reloaded: origin == "disk",
                    },
                );
            }
            if origin == "user" {
                st.user_edited.insert(path);
                self.preempt(st, fx, "user_edit");
            }
            return;
        };
        if origin == "user" && buf.user_base.is_none() {
            buf.user_base = Some(buf.text.clone());
        }
        let mut shifts: Vec<(usize, usize, usize)> = Vec::new();
        if let Some(t) = str_param(p, "text") {
            shifts.push((0, buf.text.len(), t.len()));
            buf.text = t.to_string();
        }
        for c in p.get("changes").and_then(Value::as_array).into_iter().flatten() {
            let Ok(range) = serde_json::from_value::<Range>(c.get("range").cloned().unwrap_or(Value::Null)) else {
                continue;
            };
            let new = str_param(c, "text").unwrap_or("");
            let s = text::offset_of(&buf.text, range.start, enc);
            let e = text::offset_of(&buf.text, range.end, enc).max(s);
            buf.text.replace_range(s..e, new);
            shifts.push((s, e, new.len()));
        }
        if let Some(d) = dirty {
            buf.dirty = d;
        }
        buf.reloaded = origin == "disk";
        for (s, e, n) in shifts {
            if let Some((cp, co)) = &mut st.cursor
                && *cp == path
            {
                *co = text::shift(*co, s, e, n);
            }
            if let Some((sp, ss, se)) = &mut st.selection
                && *sp == path
            {
                *ss = text::shift(*ss, s, e, n);
                *se = text::shift(*se, s, e, n);
            }
        }
        if origin == "user" {
            st.user_edited.insert(path);
            self.preempt(st, fx, "user_edit");
        }
    }

    fn on_editor_response(&self, st: &mut State, fx: &mut Fx, id: u64, result: Result<Value, String>) {
        let Some(kind) = st.pending.remove(&id) else { return };
        match kind {
            Pending::Test(call) => fx.reply(call, result),
            Pending::Open | Pending::Reload => {
                if let Ok(r) = &result {
                    self.take_opened(st, r);
                }
            }
            Pending::Save => {}
            Pending::Play => {
                if let Ok(r) = &result {
                    self.take_opened(st, r);
                }
                let now = self.now();
                let Some(pb) = &mut st.playing else { return };
                if pb.wait != Wait::Editor(id) {
                    return;
                }
                match result {
                    Ok(_) => {
                        pb.wait = Wait::None;
                        pb.next_at = Some(now + pb.after);
                        pb.after = 0;
                    }
                    Err(e) => self.preempt(st, fx, &format!("editor_error: {e}")),
                }
            }
        }
    }

    /// An `open_file` reply carries the buffer's text.
    fn take_opened(&self, st: &mut State, r: &Value) {
        if let (Some(path), Some(t)) = (str_param(r, "path"), str_param(r, "text")) {
            let path = st.resolve(path);
            let dirty = r.get("dirty").and_then(Value::as_bool).unwrap_or(false);
            let b = st.buffers.entry(path).or_insert_with(|| Buffer {
                text: String::new(),
                dirty,
                user_base: None,
                saved: None,
                reloaded: false,
            });
            b.text = t.to_string();
            b.dirty = dirty;
            if !dirty {
                b.saved = Some(b.text.clone());
            }
        }
    }

    // MARK: - Agent calls

    fn on_agent(&self, st: &mut State, fx: &mut Fx, call: CallId, method: &str, p: Value) {
        if st.editor.is_none() {
            fx.reply(call, Err("the editor has not finished connecting".into()));
            return;
        }
        if method != "start" && method != "read" && st.session.is_none() {
            fx.reply(call, Err("no pair session: call `start` first".into()));
            return;
        }
        match method {
            "start" => self.start(st, fx, call, &p),
            "step" => self.step(st, fx, call, &p),
            "listen" => {
                if let Some(info) = st.pending_interrupt.take() {
                    let r = self.report(st, "interrupted", Some(info));
                    fx.reply(call, Ok(r));
                    return;
                }
                let timeout =
                    p.get("timeout_s").and_then(Value::as_f64).map_or(cadence::LISTEN_TIMEOUT, |s| (s * 1000.0) as u64);
                if let Some((old, _)) = st.listen.take() {
                    fx.reply(old, Err("replaced by a newer listen".into()));
                }
                st.listen = Some((call, self.now() + timeout));
            }
            "read" => fx.reply(call, self.read(st, &p)),
            "end" => {
                let summary = str_param(&p, "summary").map(str::to_string);
                if let Some(q) = st.queued.take() {
                    let r = self.report(st, "ended", None);
                    fx.reply(q.call, Ok(r));
                }
                st.end_call = Some((call, summary));
            }
            _ => fx.reply(call, Err(format!("unknown tool {method}"))),
        }
    }

    fn start(&self, st: &mut State, fx: &mut Fx, call: CallId, p: &Value) {
        if st.session.is_some() {
            self.stop_everything(st, fx, "replaced_by_new_session");
        }
        st.sessions += 1;
        let task = str_param(p, "task").map(str::to_string);
        st.session = Some(Session { id: format!("s{}", st.sessions), task: task.clone() });
        if let Some(speed) = p.get("speed").and_then(Value::as_f64)
            && !st.settings.speed_by_user
        {
            st.settings.speed = speed.clamp(cadence::MIN_SPEED, cadence::MAX_SPEED);
        }
        st.turn = Turn::Agent;
        st.events.clear();
        st.wake = false;
        st.user_edited.clear();
        st.pending_interrupt = None;
        st.allow_session.clear();
        for b in st.buffers.values_mut() {
            b.user_base = None;
        }
        let text = match &task {
            Some(t) => format!("Agent joined: {t}"),
            None => "Agent joined.".to_string(),
        };
        fx.notify("narrate", json!({"text": text, "kind": "system"}));
        self.set_status(st, fx);
        let open: Vec<String> = st.buffers.keys().map(|k| st.rel(k)).collect();
        let r = json!({
            "status": "started",
            "session": st.session.as_ref().map(|s| s.id.clone()),
            "root": st.root,
            "editor": st.editor,
            "open_files": open,
            "cursor": self.cursor_json(st),
            "turn": st.turn.as_str(),
            "speed": st.settings.speed,
            "wpm": cadence::wpm_for_speed(st.settings.speed),
            "speed_set_by_human": st.settings.speed_by_user,
            "confirm_commands": st.settings.confirm_commands,
            "allow_always": st.allow_always.iter().map(Rule::display).collect::<Vec<_>>(),
        });
        fx.reply(call, Ok(r));
    }

    fn step(&self, st: &mut State, fx: &mut Fx, call: CallId, p: &Value) {
        let parsed = actions::parse_actions(p.get("actions").unwrap_or(&Value::Null));
        let acts = match parsed {
            Ok(a) => a,
            Err(e) => return fx.reply(call, Err(e)),
        };
        if let Some(mut info) = st.pending_interrupt.take() {
            info["discarded"] = serde_json::to_value(&acts).unwrap_or_default();
            let r = self.report(st, "interrupted", Some(info));
            return fx.reply(call, Ok(r));
        }
        if st.turn == Turn::User {
            let mut r = self.report(st, "user_turn", None);
            r["discarded"] = serde_json::to_value(&acts).unwrap_or_default();
            r["hint"] = json!("The human has the turn. Call listen() and wait for them to hand it back.");
            return fx.reply(call, Ok(r));
        }
        if st.queued.is_some() {
            return fx.reply(call, Err("a step is already waiting to play; wait for it to return".into()));
        }
        if st.end_call.is_some() {
            return fx.reply(call, Err("the session is ending".into()));
        }
        let batch = st.next_batch;
        st.next_batch += 1;
        if st.playing.is_none() && st.replays.is_empty() {
            if acts.is_empty() {
                let r = self.report(st, "idle", None);
                return fx.reply(call, Ok(r));
            }
            self.begin_agent(st, fx, batch, acts);
            let mut r = self.report(st, "playing", None);
            r["batch"] = json!(batch);
            fx.reply(call, Ok(r));
        } else {
            // One-batch lookahead: this one plays when the current one ends.
            st.queued = Some(Queued { call, batch, actions: acts });
        }
    }

    fn read(&self, st: &State, p: &Value) -> Result<Value, String> {
        let file = str_param(p, "file").ok_or("`file` is required")?;
        let path = st.resolve(file);
        let (text, open, dirty) = match st.buffers.get(&path) {
            Some(b) => (b.text.clone(), true, b.dirty),
            None => {
                let bytes = self.env.fs.read(&path).map_err(|e| format!("{file}: {e}"))?;
                if text::looks_binary(&bytes) {
                    return Err(format!("{file} is binary"));
                }
                (String::from_utf8_lossy(&bytes).into_owned(), false, false)
            }
        };
        let lines = text::agent_lines(&text);
        let total = lines.len();
        let from = p.get("from_line").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
        let to = p
            .get("to_line")
            .and_then(Value::as_u64)
            .map_or(total, |t| t as usize)
            .min(total)
            .min(from + MAX_READ_LINES - 1);
        let width = to.max(1).to_string().len();
        let body: String =
            (from..=to).filter_map(|n| lines.get(n - 1).map(|l| format!("{n:>width$}: {l}\n"))).collect();
        Ok(json!({
            "file": st.rel(&path),
            "total_lines": total,
            "from_line": from,
            "to_line": to,
            "open_in_editor": open,
            "unsaved_changes": dirty,
            "text": body,
        }))
    }

    // MARK: - Reports

    fn push_event(&self, st: &mut State, ev: Value, wake: bool) {
        if st.session.is_none() {
            return;
        }
        st.events.push(ev);
        st.wake |= wake;
    }

    fn flush_user_edits(&self, st: &mut State) {
        let edited = std::mem::take(&mut st.user_edited);
        for path in edited {
            let rel = st.rel(&path);
            let Some(b) = st.buffers.get_mut(&path) else { continue };
            let Some(base) = b.user_base.take() else {
                st.events.push(json!({"kind": "user_edit", "file": rel}));
                continue;
            };
            if base != b.text {
                let diff = watch::unified(&base, &b.text, &rel, MAX_DIFF);
                st.events.push(json!({"kind": "user_edit", "file": rel, "diff": diff}));
            }
        }
    }

    fn cursor_json(&self, st: &State) -> Value {
        match &st.cursor {
            Some((p, o)) => {
                let (line, col) = st.buffers.get(p).map_or((1, 1), |b| text::agent_pos_of(&b.text, *o));
                json!({"file": st.rel(p), "line": line, "col": col})
            }
            None => Value::Null,
        }
    }

    fn report(&self, st: &mut State, status: &str, interruption: Option<Value>) -> Value {
        self.flush_user_edits(st);
        let events = std::mem::take(&mut st.events);
        st.wake = false;
        let mut r = Map::new();
        r.insert("status".into(), json!(status));
        r.insert("turn".into(), json!(st.turn.as_str()));
        if let Some(i) = interruption {
            r.insert("interrupted".into(), i);
        }
        if let Some(lb) = st.last_batch.take() {
            r.insert("previous".into(), lb);
        }
        r.insert("cursor".into(), self.cursor_json(st));
        if st.paused {
            r.insert("paused".into(), json!(true));
        }
        r.insert("events".into(), Value::Array(events));
        Value::Object(r)
    }

    fn set_status(&self, st: &mut State, fx: &mut Fx) {
        let state = if st.session.is_none() {
            "idle"
        } else if st.paused {
            "paused"
        } else if let Some(pb) = &st.playing {
            match (&pb.kind, &pb.wait) {
                (_, Wait::Decision(_)) => "awaiting_command",
                (_, Wait::Output(_)) => "running_command",
                (PlayKind::Replay { .. }, _) => "replaying",
                _ => "playing",
            }
        } else {
            "waiting"
        };
        let mut s = json!({
            "session": st.session.as_ref().map(|s| s.id.clone()),
            "turn": st.turn.as_str(),
            "state": state,
            "wpm": cadence::wpm_for_speed(st.settings.speed),
        });
        if let Some(pb) = &st.playing
            && let PlayKind::Agent { batch } = pb.kind
        {
            s["batch"] =
                json!({"id": batch, "action": pb.idx + 1, "of": pb.actions.len(), "queued": st.queued.is_some()});
        }
        if s != st.status {
            st.status = s.clone();
            fx.notify("set_status", s);
        }
    }

    // MARK: - Preemption

    fn describe_unplayed(&self, pb: &Playback) -> Vec<Value> {
        pb.actions
            .iter()
            .enumerate()
            .skip(pb.idx)
            .map(|(i, a)| {
                let mut v = serde_json::to_value(a).unwrap_or_default();
                v["index"] = json!(i);
                if i == pb.idx
                    && pb.typed > 0
                    && let Some(ts) = &pb.type_state
                {
                    let done: String = ts.chars[..pb.typed.min(ts.chars.len())].iter().collect();
                    v["typed_so_far"] = json!(done);
                }
                v
            })
            .collect()
    }

    /// The human acted: stop the agent. The batch playing stops where it is,
    /// the one waiting behind it is discarded, and the agent hears why.
    fn preempt(&self, st: &mut State, fx: &mut Fx, reason: &str) {
        let mut info = json!({"reason": reason});
        let mut stopped = false;
        if let Some(pb) = st.playing.take() {
            match pb.kind {
                PlayKind::Agent { batch } => {
                    stopped = true;
                    info["batch"] = json!(batch);
                    info["unplayed"] = json!(self.describe_unplayed(&pb));
                    if let Wait::Decision(req) = &pb.wait {
                        fx.notify("command_cancelled", json!({"request_id": req}));
                        st.commands.remove(req);
                    }
                    self.autosave(st, fx, &pb.touched);
                    self.clear_marks(st, fx);
                }
                PlayKind::Replay { change } => {
                    // Any keystroke skips the replay to its result.
                    self.finish_replay(st, fx, change);
                    st.playing = None;
                }
            }
        }
        if let Some(q) = st.queued.take() {
            stopped = true;
            info["discarded"] = serde_json::to_value(&q.actions).unwrap_or_default();
            let r = self.report(st, "interrupted", Some(info));
            fx.reply(q.call, Ok(r));
        } else if stopped {
            st.pending_interrupt = Some(info);
            st.wake = true;
        }
        if stopped {
            fx.notify("narrate", json!({"text": "Stopped — you have it.", "kind": "system"}));
        }
        self.set_status(st, fx);
    }

    fn stop_everything(&self, st: &mut State, fx: &mut Fx, reason: &str) {
        self.preempt(st, fx, reason);
        st.pending_interrupt = None;
        if let Some((call, _)) = st.listen.take() {
            fx.reply(call, Err(reason.to_string()));
        }
        if let Some((call, _)) = st.end_call.take() {
            fx.reply(call, Err(reason.to_string()));
        }
    }

    fn clear_marks(&self, st: &mut State, fx: &mut Fx) {
        if let Some((p, _, _)) = st.selection.take() {
            fx.notify("render_highlight", json!({"id": "selection", "path": p, "range": null}));
        }
    }

    fn autosave(&self, st: &mut State, fx: &mut Fx, touched: &BTreeSet<PathBuf>) {
        if !st.settings.autosave {
            return;
        }
        let dirty: Vec<PathBuf> =
            touched.iter().filter(|p| st.buffers.get(*p).is_some_and(|b| b.dirty)).cloned().collect();
        if !dirty.is_empty() {
            request(st, fx, "save_files", json!({"paths": dirty}), Pending::Save);
        }
    }

    // MARK: - Playback

    fn begin_agent(&self, st: &mut State, fx: &mut Fx, batch: u64, acts: Vec<Action>) {
        st.playing = Some(Playback {
            kind: PlayKind::Agent { batch },
            actions: acts,
            idx: 0,
            typed: 0,
            type_state: None,
            next_at: Some(self.now()),
            wait: Wait::None,
            after: 0,
            touched: BTreeSet::new(),
            replay_step: 0,
        });
        self.set_status(st, fx);
    }

    fn on_tick(&self, st: &mut State, fx: &mut Fx) {
        let now = self.now();
        if let Some((call, at)) = st.listen
            && now >= at
        {
            st.listen = None;
            let r = self.report(st, "timeout", None);
            fx.reply(call, Ok(r));
        }
        if st.editor.is_some() && st.settings.watch && now >= st.watch_next {
            st.watch_next = now + cadence::WATCH;
            let res = st.watch.scan(self.env.fs.as_ref(), &st.root);
            self.on_scan(st, fx, res);
        }
        // Run every playback unit that is due, in order.
        for _ in 0..10_000 {
            let due = matches!(&st.playing, Some(pb) if !st.paused && pb.wait == Wait::None && pb.next_at.is_some_and(|t| t <= now));
            if !due {
                break;
            }
            self.play_unit(st, fx);
        }
    }

    fn play_unit(&self, st: &mut State, fx: &mut Fx) {
        let Some(pb) = &st.playing else { return };
        match pb.kind {
            PlayKind::Replay { change } => return self.replay_unit(st, fx, change),
            PlayKind::Agent { .. } => {}
        }
        if pb.idx >= pb.actions.len() {
            return self.finish_playback(st, fx);
        }
        let action = pb.actions[pb.idx].clone();
        let res = match &action {
            Action::Say { text } => {
                fx.notify("narrate", json!({"text": text, "kind": "say"}));
                Ok(Unit::Next(st.delay(cadence::say(text.chars().count()))))
            }
            Action::Move { to } => self.unit_move(st, fx, to),
            Action::Select { range } => self.unit_select(st, fx, range),
            Action::Type { text, at } => self.unit_type(st, fx, text, at, false),
            Action::TypeFast { text, at } => self.unit_type(st, fx, text, at, true),
            Action::Delete { range } => self.unit_delete(st, fx, range),
            Action::Point { label, to } => self.unit_point(st, fx, to, label.as_deref()),
            Action::Run { command, cwd } => self.unit_run(st, fx, command, cwd.as_deref()),
        };
        let now = self.now();
        match res {
            Err(e) => {
                let idx = st.playing.as_ref().map_or(0, |p| p.idx);
                self.push_event(
                    st,
                    json!({"kind": "action_failed", "index": idx, "action": action, "error": e}),
                    false,
                );
                self.preempt(st, fx, &format!("action {idx} failed: {e}"));
            }
            Ok(unit) => {
                let Some(pb) = &mut st.playing else { return };
                match unit {
                    Unit::Next(d) => {
                        pb.idx += 1;
                        pb.typed = 0;
                        pb.type_state = None;
                        pb.next_at = Some(now + d);
                    }
                    Unit::NextAfterAck(id, d) => {
                        pb.idx += 1;
                        pb.typed = 0;
                        pb.type_state = None;
                        pb.wait = Wait::Editor(id);
                        pb.after = d;
                    }
                    Unit::SameAfterAck(id, d) => {
                        pb.wait = Wait::Editor(id);
                        pb.after = d;
                    }
                    Unit::Same(d) => pb.next_at = Some(now + d),
                    Unit::Block(w) => {
                        pb.wait = w;
                        pb.next_at = Some(now);
                    }
                }
                self.set_status(st, fx);
            }
        }
    }

    /// Make `path` the file in front, opening it if needed. `Some(id)` when
    /// we must wait for the editor first.
    fn ensure_front(&self, st: &mut State, fx: &mut Fx, path: &Path) -> Option<u64> {
        let front = st.cursor.as_ref().map(|(p, _)| p.as_path()) == Some(path);
        if front && st.buffers.contains_key(path) {
            return None;
        }
        if !st.buffers.contains_key(path) && self.env.fs.read(path).is_err() {
            // New file: the editor creates it.
        }
        let off = if st.buffers.contains_key(path) { st.cursor_in(path) } else { 0 };
        st.cursor = Some((path.to_path_buf(), off));
        let id = request(st, fx, "open_file", json!({"path": path}), Pending::Play);
        Some(id)
    }

    fn target_file(&self, st: &State, t: &Target) -> Result<PathBuf, String> {
        match &t.file {
            Some(f) => Ok(st.resolve(f)),
            None => st
                .cursor
                .as_ref()
                .map(|(p, _)| p.clone())
                .ok_or_else(|| "no file yet: give `file` (or `move` to one first)".to_string()),
        }
    }

    fn render_cursor(&self, st: &State, fx: &mut Fx) {
        if let Some((p, o)) = &st.cursor
            && let Some(b) = st.buffers.get(p)
        {
            let pos = text::pos_of(&b.text, *o, st.encoding);
            fx.notify("render_cursor", json!({"path": p, "pos": pos, "label": "pair"}));
        }
    }

    fn wire_range(&self, st: &State, path: &Path, s: usize, e: usize) -> Range {
        let t = st.buffers.get(path).map_or("", |b| b.text.as_str());
        Range { start: text::pos_of(t, s, st.encoding), end: text::pos_of(t, e, st.encoding) }
    }

    fn unit_move(&self, st: &mut State, fx: &mut Fx, to: &Target) -> Result<Unit, String> {
        let path = self.target_file(st, to)?;
        if let Some(id) = self.ensure_front(st, fx, &path) {
            return Ok(Unit::SameAfterAck(id, 0));
        }
        let b = st.buffers.get(&path).ok_or("file is not open")?;
        let off = to.resolve_point(&b.text, st.cursor_in(&path))?;
        st.cursor = Some((path.clone(), off));
        if st.selection.as_ref().is_some_and(|(p, _, _)| *p == path) {
            self.clear_marks(st, fx);
        }
        self.render_cursor(st, fx);
        Ok(Unit::Next(st.delay(cadence::MOVE)))
    }

    fn unit_select(&self, st: &mut State, fx: &mut Fx, t: &Target) -> Result<Unit, String> {
        let path = self.target_file(st, t)?;
        if let Some(id) = self.ensure_front(st, fx, &path) {
            return Ok(Unit::SameAfterAck(id, 0));
        }
        let b = st.buffers.get(&path).ok_or("file is not open")?;
        let (s, e) = t.resolve_range(&b.text, st.cursor_in(&path), None)?;
        st.selection = Some((path.clone(), s, e));
        st.cursor = Some((path.clone(), e));
        let range = self.wire_range(st, &path, s, e);
        fx.notify("render_highlight", json!({"id": "selection", "path": path, "range": range, "kind": "select"}));
        self.render_cursor(st, fx);
        Ok(Unit::Next(st.delay(cadence::SELECT)))
    }

    fn unit_type(&self, st: &mut State, fx: &mut Fx, raw: &str, at: &Target, fast: bool) -> Result<Unit, String> {
        let (typed, has_state) = st.playing.as_ref().map_or((0, false), |p| (p.typed, p.type_state.is_some()));
        if !has_state {
            let path = self.target_file(st, at)?;
            if let Some(id) = self.ensure_front(st, fx, &path) {
                return Ok(Unit::SameAfterAck(id, 0));
            }
            let b = st.buffers.get(&path).ok_or("file is not open")?;
            let cursor = st.cursor_in(&path);
            let (start, replace_end) = if at.line.is_some() || at.find.is_some() {
                let o = at.resolve_point(&b.text, cursor)?;
                (o, o)
            } else {
                match &st.selection {
                    Some((p, s, e)) if *p == path => (*s, *e),
                    _ => (cursor, cursor),
                }
            };
            let marker = raw.chars().position(|c| c == CURSOR_MARKER);
            let chars: Vec<char> = raw.chars().filter(|c| *c != CURSOR_MARKER).collect();
            let pb = st.playing.as_mut().expect("playing");
            pb.type_state = Some(TypeState { path, chars, marker, start, replace_end });
        }
        let pb = st.playing.as_ref().expect("playing");
        let ts = pb.type_state.clone().expect("type state");
        let path = ts.path.clone();
        if fast || ts.chars.is_empty() {
            let s: String = ts.chars.iter().collect();
            let id = self.apply_edit(st, fx, &path, ts.start, ts.replace_end, &s, true, true);
            let end = ts.start + s.len();
            let rest = ts.marker.map_or(end, |m| ts.start + ts.chars[..m].iter().map(|c| c.len_utf8()).sum::<usize>());
            st.cursor = Some((path, rest));
            st.selection = None;
            self.render_cursor(st, fx);
            return Ok(Unit::NextAfterAck(id, st.delay(cadence::TYPE_FAST)));
        }
        let ch = ts.chars[typed];
        let cur = st.cursor_in(&path);
        let (s, e) = if typed == 0 { (ts.start, ts.replace_end) } else { (cur, cur) };
        let last = typed + 1 == ts.chars.len();
        let id = self.apply_edit(st, fx, &path, s, e, &ch.to_string(), typed == 0, last);
        let mut new_cursor = s + ch.len_utf8();
        if typed == 0 {
            st.selection = None;
        }
        if last && let Some(m) = ts.marker {
            new_cursor = ts.start + ts.chars[..m].iter().map(|c| c.len_utf8()).sum::<usize>();
        }
        st.cursor = Some((path, new_cursor));
        self.render_cursor(st, fx);
        let d = st.delay(if ch == '\n' { cadence::NEWLINE } else { cadence::CHAR });
        let pb = st.playing.as_mut().expect("playing");
        pb.typed += 1;
        if last { Ok(Unit::NextAfterAck(id, d)) } else { Ok(Unit::SameAfterAck(id, d)) }
    }

    /// Change the mirror and tell the editor. `new_stop` starts an undo
    /// step; `last` closes it: one agent edit is one undo step.
    #[allow(clippy::too_many_arguments)]
    fn apply_edit(
        &self,
        st: &mut State,
        fx: &mut Fx,
        path: &Path,
        s: usize,
        e: usize,
        new: &str,
        new_stop: bool,
        last: bool,
    ) -> u64 {
        let range = self.wire_range(st, path, s, e);
        if let Some(b) = st.buffers.get_mut(path) {
            b.text.replace_range(s..e, new);
            b.dirty = true;
            b.reloaded = false;
        }
        if let Some(pb) = &mut st.playing {
            pb.touched.insert(path.to_path_buf());
        }
        request(
            st,
            fx,
            "apply_edit",
            json!({"path": path, "range": range, "text": new, "undo": if new_stop {"new"} else {"join"}, "last": last}),
            Pending::Play,
        )
    }

    fn unit_delete(&self, st: &mut State, fx: &mut Fx, t: &Target) -> Result<Unit, String> {
        let path = self.target_file(st, t)?;
        if let Some(id) = self.ensure_front(st, fx, &path) {
            return Ok(Unit::SameAfterAck(id, 0));
        }
        let b = st.buffers.get(&path).ok_or("file is not open")?;
        let sel = st.selection.as_ref().filter(|(p, _, _)| *p == path).map(|(_, s, e)| (*s, *e));
        let (s, e) = t.resolve_range(&b.text, st.cursor_in(&path), sel)?;
        if sel.is_some() {
            self.clear_marks(st, fx);
        }
        let id = self.apply_edit(st, fx, &path, s, e, "", true, true);
        st.cursor = Some((path, s));
        self.render_cursor(st, fx);
        Ok(Unit::NextAfterAck(id, st.delay(cadence::DELETE)))
    }

    fn unit_point(&self, st: &mut State, fx: &mut Fx, t: &Target, label: Option<&str>) -> Result<Unit, String> {
        let path = self.target_file(st, t)?;
        if let Some(id) = self.ensure_front(st, fx, &path) {
            return Ok(Unit::SameAfterAck(id, 0));
        }
        let pb = st.playing.as_ref().expect("playing");
        if pb.typed == 0 {
            let b = st.buffers.get(&path).ok_or("file is not open")?;
            let cursor = st.cursor_in(&path);
            let (s, e) = if t.find.is_some()
                || t.end_line.is_some()
                || t.end_col.is_some()
                || (t.line.is_some() && t.col.is_none())
            {
                t.resolve_range(&b.text, cursor, None)?
            } else {
                let o = t.resolve_point(&b.text, cursor)?;
                (o, o)
            };
            let range = self.wire_range(st, &path, s, e);
            fx.notify(
                "render_highlight",
                json!({"id": "point", "path": path, "range": range, "kind": "point", "label": label}),
            );
            st.playing.as_mut().expect("playing").typed = 1;
            return Ok(Unit::Same(st.delay(cadence::POINT)));
        }
        fx.notify("render_highlight", json!({"id": "point", "path": path, "range": null}));
        Ok(Unit::Next(0))
    }

    fn unit_run(&self, st: &mut State, fx: &mut Fx, command: &str, cwd: Option<&str>) -> Result<Unit, String> {
        let cwd = cwd.map_or_else(|| st.root.clone(), |c| st.resolve(c));
        let pb = st.playing.as_ref().expect("playing");
        if pb.typed == 0 {
            // First, save what the agent changed so the command sees it.
            let touched = pb.touched.clone();
            st.playing.as_mut().expect("playing").typed = 1;
            let dirty: Vec<PathBuf> =
                touched.iter().filter(|p| st.buffers.get(*p).is_some_and(|b| b.dirty)).cloned().collect();
            if !dirty.is_empty() {
                let id = request(st, fx, "save_files", json!({"paths": dirty}), Pending::Play);
                return Ok(Unit::SameAfterAck(id, 0));
            }
        }
        let req = format!("c{}", st.next_command);
        st.next_command += 1;
        let mut c = Command { command: command.to_string(), cwd: cwd.clone(), decision: None, saved_rule: None };
        let rules: Vec<Rule> = st.allow_session.iter().chain(st.allow_always.iter()).cloned().collect();
        if !st.settings.confirm_commands {
            c.decision = Some("auto".into());
        } else if allow::allowed(&rules, command) {
            c.decision = Some("allowed_by_rule".into());
        }
        let decided = c.decision.is_some();
        st.commands.insert(req.clone(), c);
        if decided {
            fx.notify("run_command", json!({"request_id": req, "command": command, "cwd": cwd}));
            st.running = Some(command.to_string());
            return Ok(Unit::Block(Wait::Output(req)));
        }
        let rule = allow::argv(command).map(|a| Rule { argv: a, prefix: false }.display());
        fx.notify(
            "request_command",
            json!({"request_id": req, "command": command, "cwd": cwd, "can_allow": rule.is_some(), "rule": rule}),
        );
        Ok(Unit::Block(Wait::Decision(req)))
    }

    fn on_command_decision(&self, st: &mut State, fx: &mut Fx, p: &Value) {
        let Some(req) = str_param(p, "request_id").map(str::to_string) else { return };
        let waiting = matches!(&st.playing, Some(pb) if pb.wait == Wait::Decision(req.clone()));
        if !waiting {
            return;
        }
        let Some(mut c) = st.commands.get(&req).cloned() else { return };
        let decision = str_param(p, "decision").unwrap_or("skip");
        let argv = allow::argv(&c.command);
        let decision = match (decision, &argv) {
            ("run", _) => "run",
            ("allow_session", Some(a)) => {
                st.allow_session.push(Rule { argv: a.clone(), prefix: false });
                "allowed_for_session"
            }
            ("allow_always", Some(a)) => {
                let rule = Rule { argv: a.clone(), prefix: false };
                c.saved_rule = Some(rule.display());
                if !st.allow_always.contains(&rule) {
                    st.allow_always.push(rule);
                }
                if let Err(e) = allow::save(self.env.fs.as_ref(), &self.env.allow_dir, &st.root, &st.allow_always) {
                    fx.notify("narrate", json!({"text": format!("Couldn't save the rule: {e}"), "kind": "system"}));
                }
                "allowed_always"
            }
            // Compound commands can't be allowed by a rule; run them once.
            ("allow_session" | "allow_always", None) => "run",
            _ => "skip",
        };
        c.decision = Some(decision.to_string());
        st.commands.insert(req.clone(), c.clone());
        let now = self.now();
        if decision == "skip" {
            self.push_event(st, json!({"kind": "command", "command": c.command, "decision": "skipped"}), true);
            st.commands.remove(&req);
            if let Some(pb) = &mut st.playing {
                pb.wait = Wait::None;
                pb.idx += 1;
                pb.typed = 0;
                pb.next_at = Some(now);
            }
        } else {
            fx.notify("run_command", json!({"request_id": req, "command": c.command, "cwd": c.cwd}));
            st.running = Some(c.command.clone());
            if let Some(pb) = &mut st.playing {
                pb.wait = Wait::Output(req);
            }
        }
        self.set_status(st, fx);
    }

    fn on_command_output(&self, st: &mut State, p: &Value) {
        let Some(req) = str_param(p, "request_id").map(str::to_string) else { return };
        let Some(c) = st.commands.remove(&req) else { return };
        st.running = None;
        let mut output = str_param(p, "output").unwrap_or("").to_string();
        if output.len() > MAX_OUTPUT {
            let cut = text::clamp_boundary(&output, output.len() - MAX_OUTPUT);
            output = format!("… (truncated)\n{}", &output[cut..]);
        }
        let mut ev = json!({
            "kind": "command",
            "command": c.command,
            "decision": c.decision,
            "exit_code": p.get("exit_code").cloned().unwrap_or(Value::Null),
            "output": output,
        });
        if let Some(r) = c.saved_rule {
            ev["saved_rule"] = json!(r);
        }
        self.push_event(st, ev, true);
        let now = self.now();
        if let Some(pb) = &mut st.playing
            && pb.wait == Wait::Output(req)
        {
            pb.wait = Wait::None;
            pb.idx += 1;
            pb.typed = 0;
            pb.next_at = Some(now);
        }
    }

    fn finish_playback(&self, st: &mut State, fx: &mut Fx) {
        let Some(pb) = st.playing.take() else { return };
        if let PlayKind::Agent { batch } = pb.kind {
            st.last_batch = Some(json!({"batch": batch, "status": "done", "actions": pb.actions.len()}));
            self.autosave(st, fx, &pb.touched);
            self.clear_marks(st, fx);
        }
        self.start_next(st, fx);
    }

    fn start_next(&self, st: &mut State, fx: &mut Fx) {
        if st.playing.is_some() {
            return;
        }
        if let Some(ext) = st.replays.pop_front() {
            st.playing = Some(Playback {
                kind: PlayKind::Replay { change: ext.id },
                actions: Vec::new(),
                idx: 0,
                typed: 0,
                type_state: None,
                next_at: Some(self.now()),
                wait: Wait::None,
                after: 0,
                touched: BTreeSet::new(),
                replay_step: 0,
            });
            st.externals.insert(ext.id, ext);
            self.set_status(st, fx);
            return;
        }
        if let Some(q) = st.queued.take() {
            if q.actions.is_empty() {
                let r = self.report(st, "idle", None);
                fx.reply(q.call, Ok(r));
            } else {
                self.begin_agent(st, fx, q.batch, q.actions);
                let mut r = self.report(st, "playing", None);
                r["batch"] = json!(q.batch);
                fx.reply(q.call, Ok(r));
            }
        }
        self.set_status(st, fx);
    }

    // MARK: - Changes made outside pair

    fn on_scan(&self, st: &mut State, fx: &mut Fx, res: watch::ScanResult) {
        let mut real: Vec<FsChange> = Vec::new();
        for c in res.changes {
            if let (Some(b), Some(new)) = (st.buffers.get(&c.path), &c.new) {
                let ours = b.saved.as_deref().is_some_and(|s| text::same_content(s, new))
                    || (!b.reloaded && text::same_content(&b.text, new));
                if ours {
                    continue;
                }
            }
            real.push(c);
        }
        if real.is_empty() && !res.git_head_moved {
            return;
        }
        if st.session.is_none() {
            return;
        }
        let attribution = match &st.running {
            Some(cmd) => format!("pair run: {cmd}"),
            None if st.turn == Turn::Agent => "agent shell (likely)".to_string(),
            None => "outside pair".to_string(),
        };
        if res.git_head_moved || real.len() > BURST {
            let files: Vec<String> = real.iter().map(|c| st.rel(&c.path)).collect();
            let reason = if res.git_head_moved { "git" } else { "burst" };
            fx.notify(
                "external_summary",
                json!({"reason": reason, "count": files.len(), "files": files.iter().take(20).collect::<Vec<_>>()}),
            );
            self.push_event(
                st,
                json!({"kind": "external_change", "summary": reason, "files": files, "replayed": false, "attribution": attribution}),
                false,
            );
            return;
        }
        for c in real {
            let id = st.next_change;
            st.next_change += 1;
            let rel = st.rel(&c.path);
            let kind = match c.kind {
                watch::ChangeKind::Created => "created",
                watch::ChangeKind::Modified => "modified",
                watch::ChangeKind::Deleted => "deleted",
            };
            let Some(new) = c.new.clone().filter(|_| c.kind != watch::ChangeKind::Deleted) else {
                let why = if c.binary {
                    "binary"
                } else if c.large {
                    "large"
                } else {
                    kind
                };
                fx.notify("external_note", json!({"id": id, "path": c.path, "change": kind, "reason": why}));
                self.push_event(
                    st,
                    json!({"kind": "external_change", "id": id, "file": rel, "change": kind, "replayed": false, "note": why, "attribution": attribution}),
                    false,
                );
                continue;
            };
            if st.buffers.get(&c.path).is_some_and(|b| b.dirty) {
                fx.notify("external_conflict", json!({"id": id, "path": c.path}));
                self.push_event(
                    st,
                    json!({"kind": "external_change", "id": id, "file": rel, "change": kind, "replayed": false, "user_action": "conflict", "attribution": attribution,
                           "note": "the human has unsaved edits in this file; they decide which to keep"}),
                    false,
                );
                continue;
            }
            let old = c.old.clone().unwrap_or_default();
            let hunks = watch::hunks(&old, &new);
            st.replays.push_back(External {
                id,
                path: c.path,
                old: c.old,
                new,
                hunks,
                attribution: attribution.clone(),
                user_action: "pending".into(),
            });
        }
        self.start_next(st, fx);
    }

    fn replay_unit(&self, st: &mut State, fx: &mut Fx, change: u64) {
        let Some(ext) = st.externals.get(&change).cloned() else {
            st.playing = None;
            return self.start_next(st, fx);
        };
        let step = st.playing.as_ref().map_or(0, |p| p.replay_step);
        let now = self.now();
        let n = ext.hunks.len();
        if step == 0 {
            let id = request(st, fx, "open_file", json!({"path": ext.path, "reload": true}), Pending::Play);
            let pb = st.playing.as_mut().expect("playing");
            pb.replay_step = 1;
            pb.wait = Wait::Editor(id);
            pb.after = 0;
            return;
        }
        if step == 1 {
            let hunks: Vec<Value> = ext
                .hunks
                .iter()
                .map(|h| json!({"line": h.start, "added": h.added.len(), "removed": h.removed}))
                .collect();
            fx.notify(
                "show_external",
                json!({"id": change, "path": ext.path, "hunks": hunks, "attribution": ext.attribution,
                       "added": ext.hunks.iter().map(|h| h.added.len()).sum::<usize>(),
                       "removed": ext.hunks.iter().map(|h| h.removed.len()).sum::<usize>()}),
            );
            fx.notify("narrate", json!({"text": format!("{} changed on disk outside pair ({}).", st.rel(&ext.path), ext.attribution), "kind": "system"}));
            st.cursor = Some((ext.path.clone(), st.cursor_in(&ext.path)));
        }
        let hunk_idx = step - 1;
        if hunk_idx < n {
            let h = &ext.hunks[hunk_idx];
            let (s, e) = match st.buffers.get(&ext.path) {
                Some(b) => {
                    let s = text::offset_of(&b.text, Pos { line: h.start, character: 0 }, st.encoding);
                    let e = text::offset_of(
                        &b.text,
                        Pos { line: h.start + h.added.len() as u32, character: 0 },
                        st.encoding,
                    );
                    (s, e)
                }
                None => (0, 0),
            };
            st.cursor = Some((ext.path.clone(), s));
            self.render_cursor(st, fx);
            let range = self.wire_range(st, &ext.path, s, e);
            fx.notify("render_highlight", json!({"id": format!("external-{change}-{hunk_idx}"), "path": ext.path, "range": range, "kind": "external", "label": format!("hunk {}/{}", hunk_idx + 1, n)}));
            let d = st.delay(cadence::HUNK);
            let pb = st.playing.as_mut().expect("playing");
            pb.replay_step += 1;
            pb.next_at = Some(now + d);
            return;
        }
        self.finish_replay(st, fx, change);
        st.playing = None;
        self.start_next(st, fx);
    }

    fn finish_replay(&self, st: &mut State, fx: &mut Fx, change: u64) {
        let Some(ext) = st.externals.get(&change).cloned() else { return };
        let rel = st.rel(&ext.path);
        let old = ext.old.clone().unwrap_or_default();
        let diff = watch::unified(&old, &ext.new, &rel, MAX_DIFF);
        self.push_event(
            st,
            json!({"kind": "external_change", "id": change, "file": rel, "change": if ext.old.is_some() {"modified"} else {"created"},
                   "hunks": ext.hunks.len(), "replayed": true, "user_action": ext.user_action, "attribution": ext.attribution, "diff": diff}),
            false,
        );
        fx.notify("external_replayed", json!({"id": change, "path": ext.path}));
    }

    fn on_external_decision(&self, st: &mut State, fx: &mut Fx, p: &Value) {
        let Some(id) = p.get("id").and_then(Value::as_u64) else { return };
        let decision = str_param(p, "decision").unwrap_or("keep");
        let replaying = matches!(&st.playing, Some(pb) if pb.kind == PlayKind::Replay { change: id });
        if decision == "show_instantly" {
            if replaying {
                self.finish_replay(st, fx, id);
                st.playing = None;
                self.start_next(st, fx);
            }
            return;
        }
        let Some(ext) = st.externals.get_mut(&id) else { return };
        if ext.user_action != "pending" {
            return;
        }
        let ext_path = ext.path.clone();
        let old = ext.old.clone();
        ext.user_action = if decision == "revert" { "reverted".into() } else { "kept".into() };
        let action = ext.user_action.clone();
        if decision == "revert"
            && let Some(old) = &old
            && self.env.fs.write(&ext_path, old.as_bytes()).is_ok()
        {
            st.watch.note_own_write(self.env.fs.as_ref(), &ext_path, old);
            if let Some(b) = st.buffers.get_mut(&ext_path) {
                b.saved = Some(old.clone());
            }
            request(st, fx, "open_file", json!({"path": ext_path, "reload": true}), Pending::Reload);
        }
        if replaying {
            self.finish_replay(st, fx, id);
            st.playing = None;
            self.start_next(st, fx);
        }
        let rel = st.rel(&ext_path);
        self.push_event(st, json!({"kind": "external_decision", "id": id, "file": rel, "user_action": action}), true);
        fx.notify("external_resolved", json!({"id": id, "path": ext_path, "user_action": action}));
    }

    // MARK: - Waiters

    /// Answer `listen` and `end` once they can be answered.
    fn pump(&self, st: &mut State, fx: &mut Fx) {
        if st.busy() {
            return;
        }
        if let Some((call, summary)) = st.end_call.take() {
            if let Some((l, _)) = st.listen.take() {
                fx.reply(l, Err("the session ended".into()));
            }
            if let Some(s) = &summary {
                fx.notify("narrate", json!({"text": s, "kind": "summary"}));
            }
            fx.notify("render_cursor", json!({"path": null}));
            self.clear_marks(st, fx);
            st.pending_interrupt = None;
            let r = self.report(st, "ended", None);
            st.session = None;
            st.cursor = None;
            st.turn = Turn::Agent;
            self.set_status(st, fx);
            fx.reply(call, Ok(r));
            return;
        }
        if let Some((call, _)) = st.listen {
            if let Some(info) = st.pending_interrupt.take() {
                st.listen = None;
                let r = self.report(st, "interrupted", Some(info));
                fx.reply(call, Ok(r));
            } else if st.wake {
                st.listen = None;
                let r = self.report(st, "ok", None);
                fx.reply(call, Ok(r));
            }
        }
    }
}

enum Unit {
    /// Action done; next action after the delay.
    Next(u64),
    /// Action done once the editor acknowledges; then the delay.
    NextAfterAck(u64, u64),
    /// More of this action once the editor acknowledges; then the delay.
    SameAfterAck(u64, u64),
    /// More of this action after the delay.
    Same(u64),
    /// Wait for the human or a command.
    Block(Wait),
}
