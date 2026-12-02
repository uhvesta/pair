//! Running the reducer for real.
//!
//! The editor spawns `pair core` and speaks NDJSON JSON-RPC over its stdio.
//! Agents (through `pair mcp`) and tests connect over TCP on 127.0.0.1 and
//! must first say hello with the instance's token. One task owns the
//! [`State`]: every input goes through [`Core::reduce`], every effect comes
//! back out here.
//!
//! With a virtual clock, time moves only when a test asks (`test.advance`),
//! and never while the editor owes us a reply, so a run is the same every
//! time no matter how fast the editor is.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::discovery::{self, AGENT_PROTOCOL, Instance};
use crate::engine::{CallId, Core, Effect, Input, PlayKind, State, Wait};
use crate::env::{Clock, Env, RealFs, SystemClock, TestClock};

pub struct Options {
    pub root: PathBuf,
    pub virtual_clock: bool,
    pub test_control: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Agent,
    Test,
}

enum Msg {
    EditorLine(String),
    EditorEof,
    Opened { conn: u64, tx: UnboundedSender<String> },
    Request { conn: u64, role: Role, id: Value, method: String, params: Value },
    Closed(u64),
    WaitTimeout(u64),
    Signal,
}

struct Advance {
    call: CallId,
    target: u64,
    until: Option<String>,
}

struct Waiter {
    call: CallId,
    cond: String,
}

struct Rt {
    core: Core,
    st: State,
    test_clock: Option<TestClock>,
    out: UnboundedSender<String>,
    conns: BTreeMap<u64, UnboundedSender<String>>,
    calls: BTreeMap<CallId, (u64, Value)>,
    next_call: CallId,
    advance: Option<Advance>,
    waiters: BTreeMap<u64, Waiter>,
    next_waiter: u64,
    port: u16,
    token: String,
    discovery_file: Option<PathBuf>,
    log: bool,
}

/// Whether a test condition holds.
fn holds(st: &State, cond: &str) -> Result<bool, String> {
    let wait = st.playing.as_ref().map(|p| &p.wait);
    Ok(match cond {
        "editor" => st.editor.is_some(),
        "session" => st.session.is_some(),
        "no_session" => st.session.is_none(),
        "step_pending" => st.queued.is_some(),
        "listen_pending" => st.listen.is_some(),
        "end_pending" => st.end_call.is_some(),
        "playing" => st.playing.is_some(),
        "idle" => st.playing.is_none() && st.queued.is_none() && st.replays.is_empty() && st.inflight() == 0,
        "command_requested" => matches!(wait, Some(Wait::Decision(_))),
        "command_running" => matches!(wait, Some(Wait::Output(_))),
        "replaying" => matches!(st.playing.as_ref().map(|p| &p.kind), Some(PlayKind::Replay { .. })),
        "external_pending" => st.externals.values().any(|e| e.user_action == "pending"),
        "paused" => st.paused,
        other => return Err(format!("unknown condition {other:?}")),
    })
}

fn snapshot(st: &State, now: u64) -> Value {
    let buffers: serde_json::Map<String, Value> =
        st.buffers.iter().map(|(p, b)| (p.display().to_string(), json!({"text": b.text, "dirty": b.dirty}))).collect();
    json!({
        "now": now,
        "inflight": st.inflight(),
        "session": st.session.as_ref().map(|s| s.id.clone()),
        "turn": match st.turn { crate::engine::Turn::Agent => "agent", crate::engine::Turn::User => "user" },
        "paused": st.paused,
        "playing": st.playing.as_ref().map(|p| json!({"kind": format!("{:?}", p.kind), "idx": p.idx, "of": p.actions.len(), "wait": format!("{:?}", p.wait)})),
        "queued": st.queued.is_some(),
        "listen_pending": st.listen.is_some(),
        "cursor": st.cursor.as_ref().map(|(p, o)| json!({"path": p, "offset": o})),
        "buffers": buffers,
        "allow_always": st.allow_always.iter().map(crate::allow::Rule::display).collect::<Vec<_>>(),
        "externals": st.externals.values().map(|e| json!({"id": e.id, "path": e.path, "user_action": e.user_action})).collect::<Vec<_>>(),
        "status": st.status,
    })
}

impl Rt {
    fn now(&self) -> u64 {
        self.core.env.clock.now_ms()
    }

    fn apply(&mut self, input: Input) {
        if self.log {
            eprintln!("pair core <- {input:?}");
        }
        let effects = self.core.reduce(&mut self.st, input);
        for e in effects {
            self.effect(e);
        }
    }

    fn effect(&mut self, e: Effect) {
        if self.log {
            eprintln!("pair core -> {e:?}");
        }
        match e {
            Effect::Editor(v) => {
                let _ = self.out.send(v.to_string());
            }
            Effect::Reply { call, result } => self.reply(call, result),
            Effect::Announce { editor } => {
                let inst = Instance {
                    pid: std::process::id(),
                    port: self.port,
                    token: self.token.clone(),
                    root: self.st.root.clone(),
                    editor,
                    protocol: AGENT_PROTOCOL.to_string(),
                };
                match discovery::write_instance(&inst) {
                    Ok(p) => self.discovery_file = Some(p),
                    Err(err) => eprintln!("pair: couldn't write the discovery file: {err}"),
                }
            }
            Effect::Exit => self.exit(0),
        }
    }

    fn exit(&mut self, code: i32) -> ! {
        if let Some(p) = self.discovery_file.take() {
            let _ = std::fs::remove_file(p);
        }
        std::process::exit(code)
    }

    fn reply(&mut self, call: CallId, result: Result<Value, String>) {
        let Some((conn, id)) = self.calls.remove(&call) else { return };
        let Some(tx) = self.conns.get(&conn) else { return };
        let msg = match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
        };
        let _ = tx.send(msg.to_string());
    }

    fn new_call(&mut self, conn: u64, id: Value) -> CallId {
        let c = self.next_call;
        self.next_call += 1;
        self.calls.insert(c, (conn, id));
        c
    }

    fn on_request(&mut self, conn: u64, role: Role, id: Value, method: &str, params: Value, tx: &UnboundedSender<Msg>) {
        let call = self.new_call(conn, id);
        match method {
            "ping" => self.reply(call, Ok(json!({}))),
            "start" | "step" | "listen" | "read" | "end" => {
                self.apply(Input::Agent { call, method: method.to_string(), params });
            }
            _ if role != Role::Test => self.reply(call, Err(format!("unknown method {method}"))),
            "test.editor" => {
                let m = params.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                let p = params.get("params").cloned().unwrap_or(json!({}));
                self.apply(Input::TestEditor { call, method: m, params: p });
            }
            "test.state" => {
                let s = snapshot(&self.st, self.now());
                self.reply(call, Ok(s));
            }
            "test.advance" => {
                let Some(clock) = &self.test_clock else {
                    return self.reply(call, Err("the core is not on a virtual clock".into()));
                };
                if self.advance.is_some() {
                    return self.reply(call, Err("an advance is already running".into()));
                }
                let ms = params.get("ms").and_then(Value::as_u64).unwrap_or(0);
                let until = params.get("until").and_then(Value::as_str).map(str::to_string);
                if let Some(u) = &until
                    && let Err(e) = holds(&self.st, u)
                {
                    return self.reply(call, Err(e));
                }
                let target = clock.now_ms() + ms;
                self.advance = Some(Advance { call, target, until });
            }
            "test.wait_for" => {
                let cond = params.get("cond").and_then(Value::as_str).unwrap_or("").to_string();
                match holds(&self.st, &cond) {
                    Err(e) => self.reply(call, Err(e)),
                    Ok(true) => self.reply(call, Ok(json!({"now": self.now()}))),
                    Ok(false) => {
                        let w = self.next_waiter;
                        self.next_waiter += 1;
                        self.waiters.insert(w, Waiter { call, cond });
                        // Waiting on another process, so real time is fine here.
                        let ms = params.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                            let _ = tx.send(Msg::WaitTimeout(w));
                        });
                    }
                }
            }
            _ => self.reply(call, Err(format!("unknown method {method}"))),
        }
    }

    /// Fire what is due, move a pending advance along, wake waiters.
    fn settle(&mut self) {
        for _ in 0..1_000_000 {
            let now = self.now();
            if self.st.next_wake().is_some_and(|w| w <= now) {
                self.apply(Input::Tick);
                continue;
            }
            let Some(adv) = &self.advance else { break };
            if let Some(u) = &adv.until
                && holds(&self.st, u).unwrap_or(false)
            {
                let adv = self.advance.take().expect("advance");
                self.reply(adv.call, Ok(json!({"now": now})));
                continue;
            }
            if self.st.inflight() > 0 {
                break;
            }
            let clock = self.test_clock.clone().expect("virtual clock");
            match self.st.next_wake() {
                Some(w) if w <= adv.target => {
                    clock.set(w.max(now));
                    self.apply(Input::Tick);
                }
                _ => {
                    let adv = self.advance.take().expect("advance");
                    clock.set(adv.target.max(now));
                    let result = match &adv.until {
                        Some(u) => {
                            Err(format!("reached t={} without {u:?}: {}", adv.target, snapshot(&self.st, adv.target)))
                        }
                        None => Ok(json!({"now": adv.target})),
                    };
                    self.reply(adv.call, result);
                }
            }
        }
        let ready: Vec<u64> =
            self.waiters.iter().filter(|(_, w)| holds(&self.st, &w.cond).unwrap_or(true)).map(|(k, _)| *k).collect();
        for k in ready {
            if let Some(w) = self.waiters.remove(&k) {
                let now = self.now();
                self.reply(w.call, Ok(json!({"now": now})));
            }
        }
    }
}

async fn connection(
    stream: TcpStream,
    conn: u64,
    token: String,
    root: PathBuf,
    test_control: bool,
    tx: UnboundedSender<Msg>,
) {
    let _ = stream.set_nodelay(true);
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    let hello = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await;
    let Ok(Ok(Some(hello))) = hello else { return };
    let hello: Value = serde_json::from_str(&hello).unwrap_or(Value::Null);
    let given = hello.get("token").and_then(Value::as_str).unwrap_or("");
    let role = match hello.get("role").and_then(Value::as_str) {
        Some("test") if test_control => Some(Role::Test),
        Some("agent") | None => Some(Role::Agent),
        _ => None,
    };
    let protocol_ok = hello.get("protocol").and_then(Value::as_str).is_none_or(|p| p == AGENT_PROTOCOL);
    let err = if !discovery::tokens_equal(given, &token) {
        Some("bad token")
    } else if role.is_none() {
        Some("role not allowed")
    } else if !protocol_ok {
        Some("unsupported protocol; this core speaks pair.agent/1")
    } else {
        None
    };
    if let Some(e) = err {
        let _ = w.write_all(format!("{}\n", json!({"ok": false, "error": e})).as_bytes()).await;
        return;
    }
    let role = role.expect("role");
    let ok = json!({"ok": true, "protocol": AGENT_PROTOCOL, "root": root});
    if w.write_all(format!("{ok}\n").as_bytes()).await.is_err() {
        return;
    }
    let (out_tx, mut out_rx) = unbounded_channel::<String>();
    let _ = tx.send(Msg::Opened { conn, tx: out_tx });
    tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if w.write_all(line.as_bytes()).await.is_err() || w.write_all(b"\n").await.is_err() {
                break;
            }
        }
    });
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let _ = tx.send(Msg::Request { conn, role, id, method, params });
    }
    let _ = tx.send(Msg::Closed(conn));
}

/// Run a core until the editor goes away.
pub async fn run(opts: Options) -> anyhow::Result<()> {
    let root = std::fs::canonicalize(&opts.root).unwrap_or(opts.root.clone());
    let system = SystemClock::new();
    let start = tokio::time::Instant::from_std(system.start());
    let test_clock = opts.virtual_clock.then(TestClock::new);
    let clock: Arc<dyn Clock> = match &test_clock {
        Some(t) => Arc::new(t.clone()),
        None => Arc::new(system),
    };
    let env = Env { clock, fs: Arc::new(RealFs), allow_dir: discovery::state_dir().join("allow") };

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = discovery::random_token();

    let (tx, mut rx) = unbounded_channel::<Msg>();
    let (out_tx, mut out_rx) = unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            let _ = stdout.write_all(line.as_bytes()).await;
            let _ = stdout.write_all(b"\n").await;
            let _ = stdout.flush().await;
        }
    });
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if !l.trim().is_empty() {
                    let _ = tx.send(Msg::EditorLine(l));
                }
            }
            let _ = tx.send(Msg::EditorEof);
        });
    }
    {
        let tx = tx.clone();
        let token = token.clone();
        let root = root.clone();
        let test_control = opts.test_control;
        tokio::spawn(async move {
            let mut n = 0u64;
            while let Ok((stream, _)) = listener.accept().await {
                n += 1;
                tokio::spawn(connection(stream, n, token.clone(), root.clone(), test_control, tx.clone()));
            }
        });
    }
    #[cfg(unix)]
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
                return;
            };
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            let _ = tx.send(Msg::Signal);
        });
    }

    let mut rt = Rt {
        core: Core::new(env),
        st: State::new(root),
        test_clock,
        out: out_tx,
        conns: BTreeMap::new(),
        calls: BTreeMap::new(),
        next_call: 1,
        advance: None,
        waiters: BTreeMap::new(),
        next_waiter: 1,
        port,
        token,
        discovery_file: None,
        log: std::env::var_os("PAIR_LOG").is_some(),
    };

    loop {
        let wake = if rt.test_clock.is_some() { None } else { rt.st.next_wake() };
        let msg = match wake {
            Some(ms) => {
                let at = start + Duration::from_millis(ms);
                tokio::select! {
                    m = rx.recv() => m,
                    _ = tokio::time::sleep_until(at) => None,
                }
            }
            None => rx.recv().await,
        };
        match msg {
            None => rt.apply(Input::Tick),
            Some(Msg::EditorLine(l)) => match serde_json::from_str::<Value>(&l) {
                Ok(v) => rt.apply(Input::Editor(v)),
                Err(e) => eprintln!("pair: bad message from the editor: {e}"),
            },
            Some(Msg::EditorEof) => rt.apply(Input::EditorClosed),
            Some(Msg::Opened { conn, tx }) => {
                rt.conns.insert(conn, tx);
            }
            Some(Msg::Request { conn, role, id, method, params }) => {
                rt.on_request(conn, role, id, &method, params, &tx)
            }
            Some(Msg::Closed(conn)) => {
                rt.conns.remove(&conn);
            }
            Some(Msg::WaitTimeout(w)) => {
                if let Some(w) = rt.waiters.remove(&w) {
                    let snap = snapshot(&rt.st, rt.now());
                    rt.reply(w.call, Err(format!("timed out waiting for {:?}: {snap}", w.cond)));
                }
            }
            Some(Msg::Signal) => rt.exit(130),
        }
        rt.settle();
    }
}
