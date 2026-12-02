//! End-to-end harness and the editor adapter conformance suite.
//!
//! A [`Session`] is one editor (the Rust fake, Neovim or VS Code) with pair
//! running in a scratch project, plus two clients of its core: a test client
//! that drives the virtual clock and plays the human, and a real `pair mcp`
//! process playing the agent. Every adapter must pass the same
//! [`conformance`] cases.
//!
//! Nothing here sleeps to wait for the system under test: time is virtual,
//! and "until X" waits are answered by the core when X holds.

pub mod conformance;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use pair_core::client::Client;
use pair_core::discovery::Instance;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Semaphore, oneshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorKind {
    Fake,
    Nvim,
    Vscode,
}

impl EditorKind {
    pub fn name(self) -> &'static str {
        match self {
            EditorKind::Fake => "fake",
            EditorKind::Nvim => "nvim",
            EditorKind::Vscode => "vscode",
        }
    }
}

/// Heavy editors start a few at a time.
fn gate(kind: EditorKind) -> &'static Semaphore {
    static NVIM: Semaphore = Semaphore::const_new(4);
    static VSCODE: Semaphore = Semaphore::const_new(2);
    static FAKE: Semaphore = Semaphore::const_new(64);
    match kind {
        EditorKind::Fake => &FAKE,
        EditorKind::Nvim => &NVIM,
        EditorKind::Vscode => &VSCODE,
    }
}

fn repo_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PAIR_REPO_DIR") {
        return PathBuf::from(d);
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn abs(p: PathBuf) -> PathBuf {
    if p.is_absolute() { p } else { std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p) }
}

/// Where an editor binary and its adapter are, or why the test can't run.
pub fn locate(kind: EditorKind) -> Result<(PathBuf, PathBuf), String> {
    let (bin, adapter) = match kind {
        EditorKind::Fake => return Ok((PathBuf::new(), PathBuf::new())),
        EditorKind::Nvim => {
            let bin = std::env::var_os("PAIR_NVIM").map(PathBuf::from).or_else(|| which("nvim"));
            let adapter =
                std::env::var_os("PAIR_NVIM_PLUGIN").map_or_else(|| repo_dir().join("editors/nvim"), PathBuf::from);
            (bin, adapter)
        }
        EditorKind::Vscode => {
            let mac = PathBuf::from("/Applications/Visual Studio Code.app/Contents/MacOS/Code");
            let bin = std::env::var_os("PAIR_VSCODE").map(PathBuf::from).or_else(|| mac.exists().then_some(mac));
            let adapter =
                std::env::var_os("PAIR_VSCODE_EXT").map_or_else(|| repo_dir().join("editors/vscode"), PathBuf::from);
            (bin, adapter)
        }
    };
    let bin = bin.ok_or_else(|| format!("{} not found (set PAIR_{})", kind.name(), kind.name().to_uppercase()))?;
    // The real path: VS Code finds its app bundle from where its binary is,
    // and a symlinked path (Bazel's runfiles) leads it astray.
    let bin = abs(bin);
    Ok((std::fs::canonicalize(&bin).unwrap_or(bin), abs(adapter)))
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|f| f.is_file()))
}

/// Whether to skip a test for an editor that isn't installed. Bazel sets
/// `PAIR_REQUIRE_EDITORS=1` (it downloads them), so there they never skip.
pub fn skip(kind: EditorKind) -> bool {
    match locate(kind) {
        Ok(_) => false,
        Err(why) if std::env::var("PAIR_REQUIRE_EDITORS").is_ok_and(|v| v == "1") => panic!("{why}"),
        Err(why) => {
            eprintln!("SKIPPED: {why}");
            true
        }
    }
}

pub fn scratch_dir(label: &str) -> Result<PathBuf> {
    static N: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var_os("TEST_TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let d = base.join(format!("pair-e2e-{}-{}-{label}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    if d.exists() {
        std::fs::remove_dir_all(&d)?;
    }
    std::fs::create_dir_all(&d)?;
    Ok(std::fs::canonicalize(&d)?)
}

/// A fresh directory with a short path, for things that hold a Unix socket.
pub fn short_dir() -> Result<PathBuf> {
    static N: AtomicU64 = AtomicU64::new(0);
    let d = PathBuf::from(format!("/tmp/pair-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    if d.exists() {
        std::fs::remove_dir_all(&d)?;
    }
    std::fs::create_dir_all(&d)?;
    Ok(std::fs::canonicalize(&d)?)
}

/// End every process whose command line mentions `marker` (a scratch path
/// unique to one test). It gives them 5 s to exit by themselves (after the
/// editor was told to quit), then kills them outright: a TERM would let
/// VS Code's main process outlive a renderer and report its death in a
/// dialog.
pub fn reap(marker: &Path) {
    let pids = || -> Vec<u32> {
        std::process::Command::new("pgrep")
            .arg("-f")
            .arg(marker)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().filter_map(|p| p.parse().ok()).collect())
            .unwrap_or_default()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut left = pids();
    while !left.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        left = pids();
    }
    // Lowest pid first: the main process started before its helpers.
    left.sort_unstable();
    for pid in left {
        let _ = std::process::Command::new("kill").arg("-KILL").arg(pid.to_string()).status();
    }
}

/// Flags for a VS Code that leaves the user's own setup alone and asks
/// nothing (with `--user-data-dir` and `--extensions-dir`). Secrets go to a
/// mock keychain (macOS) or a plain store (Linux), never the user's
/// keychain: that would ask for one where there's none (a test's HOME) and
/// leave a key behind where there is.
pub const VSCODE_FLAGS: &[&str] = &[
    "--disable-workspace-trust",
    "--skip-welcome",
    "--skip-release-notes",
    "--disable-telemetry",
    "--disable-updates",
    "--no-sandbox",
    "--disable-gpu",
    "--use-mock-keychain",
    "--password-store=basic",
];

/// The command line that starts VS Code's `app` binary. On Linux without a
/// display, it runs under `xvfb-run`, a virtual X server.
pub fn vscode_argv(app: &Path) -> Vec<PathBuf> {
    let headless = cfg!(target_os = "linux")
        && std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none();
    match which("xvfb-run") {
        Some(x) if headless => vec![x, "-a".into(), app.to_path_buf()],
        _ => vec![app.to_path_buf()],
    }
}

/// Settings for a throwaway VS Code profile in `user` (a `--user-data-dir`).
pub fn vscode_profile(user: &Path) -> Result<()> {
    std::fs::create_dir_all(user.join("User"))?;
    std::fs::write(
        user.join("User/settings.json"),
        serde_json::to_string_pretty(&json!({
            "security.workspace.trust.enabled": false,
            "telemetry.telemetryLevel": "off",
            "update.mode": "none",
            "extensions.autoUpdate": false,
            "extensions.autoCheckUpdates": false,
            "workbench.startupEditor": "none",
            "workbench.tips.enabled": false,
            "window.restoreWindows": "none",
            "files.hotExit": "off",
            "chat.disableAIFeatures": true,
            "git.enabled": false
        }))?,
    )?;
    Ok(())
}

/// VS Code's command-line tool next to its app binary (macOS bundle or the
/// Linux archive layout).
pub fn vscode_cli(app: &Path) -> PathBuf {
    let mac = app.parent().and_then(Path::parent).map(|contents| contents.join("Resources/app/bin/code"));
    match mac {
        Some(p) if p.is_file() => p,
        _ => app.parent().map_or_else(|| PathBuf::from("code"), |d| d.join("bin/code")),
    }
}

/// `pair mcp`, spoken to as an agent would.
pub struct Mcp {
    child: Child,
    stdin: Mutex<ChildStdin>,
    waiting: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next: AtomicU64,
}

impl Mcp {
    pub async fn spawn(bin: &Path, cwd: &Path, state_dir: &Path) -> Result<Mcp> {
        Mcp::spawn_with(bin, cwd, state_dir, &[]).await
    }

    /// With extra environment, e.g. `PAIR_EDITOR_CMD` for an agent that
    /// opens the editor itself.
    pub async fn spawn_with(bin: &Path, cwd: &Path, state_dir: &Path, env: &[(&str, &std::ffi::OsStr)]) -> Result<Mcp> {
        let mut child = Command::new(bin)
            .arg("mcp")
            .current_dir(cwd)
            .env("PAIR_STATE_DIR", state_dir)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("couldn't start pair mcp")?;
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let waiting: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
        let w = waiting.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let Some(id) = v.get("id").and_then(Value::as_u64) else { continue };
                if let Some(tx) = w.lock().unwrap().remove(&id) {
                    let _ = tx.send(v);
                }
            }
        });
        let m = Mcp { child, stdin: Mutex::new(stdin), waiting, next: AtomicU64::new(1) };
        let init = m
            .rpc("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "pair-testkit", "version": "0"}}))
            .await?;
        if init.get("result").is_none() {
            bail!("initialize failed: {init}");
        }
        m.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        Ok(m)
    }

    async fn send(&self, v: Value) -> Result<()> {
        let mut w = self.stdin.lock().await;
        w.write_all(format!("{v}\n").as_bytes()).await?;
        w.flush().await?;
        Ok(())
    }

    /// One JSON-RPC exchange; the whole response.
    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
        tokio::time::timeout(Duration::from_secs(60), rx)
            .await
            .map_err(|_| anyhow!("no reply to {method} in 60s"))?
            .map_err(|_| anyhow!("pair mcp exited"))
    }

    /// Call a tool. Ok with its structured result, Err with the error text.
    pub async fn tool(&self, name: &str, args: Value) -> Result<Result<Value, String>> {
        let r = self.rpc("tools/call", json!({"name": name, "arguments": args})).await?;
        let res = r.get("result").ok_or_else(|| anyhow!("tools/call failed: {r}"))?;
        if res["isError"] == true {
            return Ok(Err(res["content"][0]["text"].as_str().unwrap_or("").to_string()));
        }
        Ok(Ok(res["structuredContent"].clone()))
    }

    pub fn kill(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// An editor with pair running in a scratch project.
pub struct Session {
    pub kind: EditorKind,
    pub root: PathBuf,
    pub state_dir: PathBuf,
    pub bin: PathBuf,
    pub instance: Instance,
    pub test: Client,
    pub agent: Mcp,
    editor: Child,
    scratch: PathBuf,
    /// VS Code's user data dir, kept short (see `short_dir`).
    short: Option<PathBuf>,
    real_clock: bool,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

pub struct Launch<'a> {
    pub files: &'a [(&'a str, &'a str)],
    /// Files open in the editor at start.
    pub open: &'a [&'a str],
    pub settings: Value,
    /// Use this state dir (to share allow rules between sessions).
    pub state_dir: Option<PathBuf>,
    /// Play in real time, for a human to watch (`PAIR_WATCH=1`), instead of
    /// on the virtual clock.
    pub real_clock: bool,
}

impl Default for Launch<'_> {
    fn default() -> Self {
        Launch { files: &[], open: &[], settings: json!({}), state_dir: None, real_clock: false }
    }
}

/// The `pair` binary under test.
pub fn pair_bin(fallback: &str) -> PathBuf {
    abs(std::env::var_os("PAIR_BIN").map_or_else(|| PathBuf::from(fallback), PathBuf::from))
}

impl Session {
    pub async fn launch(kind: EditorKind, bin: &Path, opts: Launch<'_>) -> Result<Session> {
        let permit = gate(kind).acquire().await?;
        let scratch = scratch_dir(kind.name())?;
        let mut short = None;
        let root = scratch.join("project");
        std::fs::create_dir_all(&root)?;
        for (name, text) in opts.files {
            let p = root.join(name);
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(p, text)?;
        }
        let state_dir = match opts.state_dir {
            Some(d) => d,
            None => scratch.join("state"),
        };
        std::fs::create_dir_all(&state_dir)?;
        let log = std::fs::File::create(scratch.join("editor.log"))?;
        let mut cmd = match kind {
            EditorKind::Fake => {
                let mut c = Command::new(bin);
                c.arg("fake-editor").arg("--root").arg(&root);
                for f in opts.open {
                    c.arg("--open").arg(f);
                }
                c
            }
            EditorKind::Nvim => {
                let (nvim, plugin) = locate(kind).map_err(|e| anyhow!(e))?;
                let mut c = Command::new(nvim);
                c.args(["--headless", "--clean", "-n", "-i", "NONE"])
                    .arg("--cmd")
                    .arg(format!("set rtp^={}", plugin.display()))
                    .arg("-c")
                    .arg("lua require('pair').start()");
                c.args(opts.open.iter().map(|f| root.join(f)));
                c
            }
            EditorKind::Vscode => {
                let (code, ext) = locate(kind).map_err(|e| anyhow!(e))?;
                // Electron puts its IPC socket in here, and macOS caps
                // socket paths at 103 bytes: TMPDIR is too deep for that.
                let user = short_dir()?;
                short = Some(user.clone());
                #[cfg(unix)]
                let _ = std::os::unix::fs::symlink(&user, scratch.join("vscode-user"));
                vscode_profile(&user)?;
                let argv = vscode_argv(&code);
                let mut c = Command::new(&argv[0]);
                c.args(&argv[1..])
                    .arg("--new-window")
                    .arg(format!("--user-data-dir={}", user.display()))
                    .arg(format!("--extensions-dir={}", scratch.join("vscode-ext").display()))
                    .arg(format!("--extensionDevelopmentPath={}", ext.display()))
                    .arg("--disable-extensions")
                    .args(VSCODE_FLAGS)
                    .arg(&root);
                c.args(opts.open.iter().map(|f| root.join(f)));
                c.env("PAIR_AUTOSTART", "1");
                c.env_remove("ELECTRON_RUN_AS_NODE");
                c
            }
        };
        cmd.current_dir(&root)
            .env("PAIR_BIN", bin)
            .env("PAIR_STATE_DIR", &state_dir)
            .env("PAIR_CLOCK", if opts.real_clock { "real" } else { "virtual" })
            .env("PAIR_TEST_CONTROL", "1")
            .env("PAIR_SETTINGS", opts.settings.to_string())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
        let mut editor = cmd.spawn().with_context(|| format!("couldn't start {}", kind.name()))?;

        // Wait for the core to announce itself: a process starting up, so
        // polling the file system is the only way to see it.
        let deadline = Instant::now() + Duration::from_secs(if kind == EditorKind::Vscode { 90 } else { 30 });
        let instances = state_dir.join("instances");
        let instance = loop {
            if let Some(st) = editor.try_wait()? {
                let log = std::fs::read_to_string(scratch.join("editor.log")).unwrap_or_default();
                bail!("{} exited ({st}) before pair started:\n{log}", kind.name());
            }
            let found = std::fs::read_dir(&instances).ok().and_then(|rd| {
                rd.flatten().find_map(|e| {
                    let data = std::fs::read(e.path()).ok()?;
                    serde_json::from_slice::<Instance>(&data).ok().filter(|i| i.root == root)
                })
            });
            if let Some(i) = found {
                break i;
            }
            if Instant::now() > deadline {
                let log = std::fs::read_to_string(scratch.join("editor.log")).unwrap_or_default();
                let _ = editor.start_kill();
                bail!("{} didn't start pair in time; editor log:\n{log}", kind.name());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let test = Client::connect(&instance, "test").await.map_err(|e| anyhow!(e))?;
        let agent = Mcp::spawn(bin, &root, &state_dir).await?;
        let s = Session {
            kind,
            root,
            state_dir,
            bin: bin.to_path_buf(),
            instance,
            test,
            agent,
            editor,
            scratch,
            short,
            real_clock: opts.real_clock,
            _permit: permit,
        };
        s.wait_for("editor").await?;
        Ok(s)
    }

    pub fn path(&self, rel: &str) -> String {
        self.root.join(rel).display().to_string()
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.test.call(method, params).await.map_err(|e| anyhow!("{method}: {e}"))
    }

    /// Move the virtual clock forward `ms`, firing everything due.
    pub async fn advance(&self, ms: u64) -> Result<u64> {
        let r = self.call("test.advance", json!({"ms": ms})).await?;
        Ok(r["now"].as_u64().unwrap_or(0))
    }

    /// Move the clock until `cond` holds, at most `ms`.
    pub async fn advance_until(&self, cond: &str, ms: u64) -> Result<u64> {
        let r = self.call("test.advance", json!({"ms": ms, "until": cond})).await?;
        Ok(r["now"].as_u64().unwrap_or(0))
    }

    /// Let time pass until `cond` holds, at most `ms` of play time: on the
    /// virtual clock by advancing it, on a real clock by waiting.
    pub async fn settle(&self, cond: &str, ms: u64) -> Result<()> {
        if self.real_clock {
            self.call("test.wait_for", json!({"cond": cond, "timeout_ms": ms + 30_000})).await?;
        } else {
            self.advance_until(cond, ms).await?;
            ensure!(self.holds(cond).await?, "{cond} didn't happen within {ms} ms");
        }
        Ok(())
    }

    /// Whether `cond` holds now.
    pub async fn holds(&self, cond: &str) -> Result<bool> {
        let r = self.call("test.wait_for", json!({"cond": cond, "timeout_ms": 0})).await;
        Ok(r.is_ok())
    }

    /// Wait (in real time) for something another process does.
    pub async fn wait_for(&self, cond: &str) -> Result<()> {
        let t = if self.kind == EditorKind::Vscode { 60_000 } else { 20_000 };
        self.call("test.wait_for", json!({"cond": cond, "timeout_ms": t})).await?;
        Ok(())
    }

    pub async fn core_state(&self) -> Result<Value> {
        self.call("test.state", json!({})).await
    }

    pub async fn editor(&self, method: &str, params: Value) -> Result<Value> {
        self.call("test.editor", json!({"method": method, "params": params})).await
    }

    pub async fn editor_state(&self) -> Result<Value> {
        self.editor("get_state", json!({})).await
    }

    /// A buffer's text as the editor has it.
    pub async fn buffer(&self, rel: &str) -> Result<String> {
        let st = self.editor_state().await?;
        let b = &st["buffers"][self.path(rel)];
        b["text"].as_str().map(str::to_string).ok_or_else(|| anyhow!("{rel} isn't open in the editor: {st}"))
    }

    pub async fn user_edit(&self, rel: &str, range: Option<Value>, text: &str) -> Result<Value> {
        let mut p = json!({"path": self.path(rel), "text": text});
        if let Some(r) = range {
            p["range"] = r;
        }
        self.editor("user_edit", p).await
    }

    pub async fn user(&self, action: &str, extra: Value) -> Result<Value> {
        let mut p = json!({"action": action});
        if let Value::Object(m) = extra {
            for (k, v) in m {
                p[k] = v;
            }
        }
        self.editor("user_action", p).await
    }

    pub async fn undo(&self, rel: &str) -> Result<String> {
        let r = self.editor("undo", json!({"path": self.path(rel)})).await?;
        Ok(r["text"].as_str().unwrap_or("").to_string())
    }

    pub async fn tool(&self, name: &str, args: Value) -> Result<Value> {
        self.agent.tool(name, args).await?.map_err(|e| anyhow!("{name} failed: {e}"))
    }

    /// The editor's log so far, for failure messages.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.scratch.join("editor.log")).unwrap_or_default()
    }

    pub async fn shutdown(mut self) -> Result<()> {
        self.agent.kill();
        if self.kind == EditorKind::Vscode {
            // Quitting lets Electron take its helpers down with it.
            let _ = self.test.call("test.editor", json!({"method": "quit", "params": {}})).await;
            let _ = tokio::time::timeout(Duration::from_secs(5), self.editor.wait()).await;
        }
        let _ = self.editor.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.editor.wait()).await;
        if let Some(d) = &self.short {
            // Electron's helper processes outlive a killed main process.
            let d = d.clone();
            let _ = tokio::task::spawn_blocking(move || reap(&d)).await;
        }
        if std::env::var_os("PAIR_KEEP_SCRATCH").is_none() {
            let _ = std::fs::remove_dir_all(&self.scratch);
            if let Some(d) = &self.short {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        Ok(())
    }
}

/// Run one conformance case against one editor, with the editor log on failure.
pub async fn run_case(kind: EditorKind, bin: &Path, case: &conformance::Case) -> Result<()> {
    let s = Session::launch(kind, bin, (case.launch)()).await?;
    let r = tokio::time::timeout(Duration::from_secs(180), (case.run)(&s)).await;
    let log = s.log();
    let r = match r {
        Ok(r) => r,
        Err(_) => Err(anyhow!("timed out")),
    };
    s.shutdown().await?;
    r.map_err(|e| anyhow!("{} on {}: {e:#}\n--- editor log ---\n{log}", case.name, kind.name()))
}

/// One `#[test]` per conformance case for an editor.
#[macro_export]
macro_rules! conformance_tests {
    ($kind:expr, $($name:ident),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                if $crate::skip($kind) {
                    return;
                }
                let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
                let bin = $crate::pair_bin(env!("CARGO_BIN_EXE_pair"));
                let case = $crate::conformance::CASES
                    .iter()
                    .find(|c| c.name == stringify!($name))
                    .expect("no such conformance case");
                rt.block_on($crate::run_case($kind, &bin, case)).unwrap();
            }
        )*
        #[test]
        fn every_case_has_a_test() {
            let mine = [$(stringify!($name)),*];
            for c in $crate::conformance::CASES {
                assert!(mine.contains(&c.name), "add {} to conformance_tests!", c.name);
            }
        }
    };
}

pub fn conformance_case_names() -> Vec<&'static str> {
    conformance::CASES.iter().map(|c| c.name).collect()
}
