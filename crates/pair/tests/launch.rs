//! An agent that starts pairing where no editor runs pair gets one opened
//! for it: `start` launches the editor on the project (by default VS Code)
//! and connects once that editor's core announces itself.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use pair_core::client::Client;
use pair_core::discovery::Instance;
use pair_testkit::{
    EditorKind, Mcp, VSCODE_FLAGS, locate, pair_bin, reap, scratch_dir, short_dir, skip, vscode_argv, vscode_cli,
    vscode_profile,
};
use serde_json::{Value, json};

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

fn instances(state: &Path) -> Vec<Instance> {
    let Ok(rd) = std::fs::read_dir(state.join("instances")) else { return vec![] };
    rd.flatten().filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()).collect()
}

/// A scratch project in a git repository, opened from a subdirectory.
struct Project {
    scratch: PathBuf,
    root: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new(label: &str) -> Result<Project> {
        let scratch = scratch_dir(label)?;
        let root = scratch.join("repo");
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::write(root.join("src/a.txt"), "one\n")?;
        let state = scratch.join("state");
        std::fs::create_dir_all(&state)?;
        Ok(Project { scratch, root, state })
    }

    /// The agent's `pair mcp`, working in `repo/src`.
    async fn agent(&self, bin: &Path, editor_cmd: Option<&Value>) -> Result<Mcp> {
        let cmd = editor_cmd.map(Value::to_string);
        let mut env: Vec<(&str, &OsStr)> = vec![
            ("PAIR_BIN", bin.as_os_str()),
            ("PAIR_CLOCK", OsStr::new("virtual")),
            ("PAIR_TEST_CONTROL", OsStr::new("1")),
        ];
        match &cmd {
            Some(c) => env.push(("PAIR_EDITOR_CMD", OsStr::new(c))),
            None => env.push(("PAIR_EDITOR", OsStr::new("none"))),
        }
        Mcp::spawn_with(bin, &self.root.join("src"), &self.state, &env).await
    }

    async fn test_client(&self) -> Result<Client> {
        let i = instances(&self.state)
            .into_iter()
            .find(|i| i.root == self.root)
            .ok_or_else(|| anyhow!("no instance for the project"))?;
        Client::connect(&i, "test").await.map_err(|e| anyhow!(e))
    }

    fn cleanup(&self) {
        if std::env::var_os("PAIR_KEEP_SCRATCH").is_none() {
            let _ = std::fs::remove_dir_all(&self.scratch);
        }
    }
}

/// Type into a file as the agent and see the editor's buffer change.
async fn drive(agent: &Mcp, test: &Client, root: &Path) -> Result<()> {
    let r = agent
        .tool("step", json!({"actions": [{"type": "type", "file": "src/a.txt", "line": 1, "col": 4, "text": "!"}]}))
        .await?;
    r.map_err(|e| anyhow!("step: {e}"))?;
    test.call("test.advance", json!({"ms": 60_000, "until": "idle"})).await.map_err(|e| anyhow!(e))?;
    let st = test.call("test.editor", json!({"method": "get_state", "params": {}})).await.map_err(|e| anyhow!(e))?;
    let text = &st["buffers"][root.join("src/a.txt").display().to_string()]["text"];
    if text != "one!\n" {
        bail!("buffer is {text}, wanted \"one!\\n\": {st}");
    }
    Ok(())
}

#[test]
fn start_opens_an_editor_on_the_project() {
    let bin = pair_bin(env!("CARGO_BIN_EXE_pair"));
    let p = Project::new("launch-fake").unwrap();
    rt().block_on(async {
        let cmd = json!([bin, "fake-editor", "--root", "{root}"]);
        let agent = p.agent(&bin, Some(&cmd)).await?;
        let r = agent.tool("start", json!({"task": "launch"})).await?.map_err(|e| anyhow!("start: {e}"))?;
        assert_eq!(r["status"], "started", "{r}");
        assert_eq!(r["editor"], "fake", "{r}");
        // The repository, not the agent's subdirectory.
        assert_eq!(r["root"], json!(p.root), "{r}");

        let test = p.test_client().await?;
        drive(&agent, &test, &p.root).await?;

        // A second `start` joins the same editor rather than opening another.
        agent.tool("start", json!({})).await?.map_err(|e| anyhow!(e))?;
        assert_eq!(instances(&p.state).len(), 1);

        // Editors started outside a shell find `pair` through the state dir.
        let remembered = std::fs::read_to_string(p.state.join("bin"))?;
        assert_eq!(Path::new(&remembered), std::fs::canonicalize(&bin)?);

        let _ = test.call("test.editor", json!({"method": "quit", "params": {}})).await;
        anyhow::Ok(())
    })
    .unwrap();
    p.cleanup();
}

#[test]
fn start_reports_a_missing_editor_when_told_not_to_open_one() {
    let bin = pair_bin(env!("CARGO_BIN_EXE_pair"));
    let p = Project::new("launch-off").unwrap();
    rt().block_on(async {
        // PAIR_EDITOR=none
        let agent = p.agent(&bin, None).await?;
        let e = agent.tool("start", json!({})).await?.expect_err("no editor to join");
        assert!(e.contains("no editor is running pair"), "{e}");

        // open_editor: false
        let cmd = json!([bin, "fake-editor", "--root", "{root}"]);
        let agent = p.agent(&bin, Some(&cmd)).await?;
        let e = agent.tool("start", json!({"open_editor": false})).await?.expect_err("no editor to join");
        assert!(e.contains("no editor is running pair"), "{e}");
        assert!(instances(&p.state).is_empty());

        // Other tools never open one.
        let e = agent.tool("read", json!({"file": "src/a.txt"})).await?.expect_err("no editor");
        assert!(e.contains("no editor is running pair"), "{e}");
        anyhow::Ok(())
    })
    .unwrap();
    p.cleanup();
}

#[test]
fn start_reports_an_editor_that_never_starts_pair() {
    let bin = pair_bin(env!("CARGO_BIN_EXE_pair"));
    let p = Project::new("launch-dud").unwrap();
    rt().block_on(async {
        // An "editor" that exits at once without pair.
        let agent = p.agent(&bin, Some(&json!(["false"]))).await?;
        let e = agent.tool("start", json!({})).await?.expect_err("it never starts");
        assert!(e.contains("exited"), "{e}");
        anyhow::Ok(())
    })
    .unwrap();
    p.cleanup();
}

/// The real thing: `pair vsix` builds the extension, VS Code installs it
/// into a throwaway profile, and an agent's `start` opens VS Code on the
/// project, where the installed extension starts pair by itself.
#[test]
fn start_opens_vscode_with_the_installed_extension() {
    if skip(EditorKind::Vscode) {
        return;
    }
    let bin = pair_bin(env!("CARGO_BIN_EXE_pair"));
    let (app, _) = locate(EditorKind::Vscode).unwrap();
    let p = Project::new("launch-vscode").unwrap();
    let user = short_dir().unwrap();
    let r = rt().block_on(async {
        vscode_profile(&user)?;
        let exts = p.scratch.join("extensions");
        let vsix = p.scratch.join("pair.vsix");
        let out = std::process::Command::new(&bin).arg("vsix").arg("--out").arg(&vsix).output()?;
        assert!(out.status.success(), "pair vsix: {out:?}");
        let out = std::process::Command::new(vscode_cli(&app))
            .env_remove("ELECTRON_RUN_AS_NODE")
            .arg(format!("--user-data-dir={}", user.display()))
            .arg(format!("--extensions-dir={}", exts.display()))
            .arg("--install-extension")
            .arg(&vsix)
            .output()
            .context("code --install-extension")?;
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && said.contains("successfully installed"), "install: {said}");

        let mut cmd: Vec<String> = vscode_argv(&app).iter().map(|a| a.display().to_string()).collect();
        cmd.extend([
            "--new-window".into(),
            format!("--user-data-dir={}", user.display()),
            format!("--extensions-dir={}", exts.display()),
        ]);
        cmd.extend(VSCODE_FLAGS.iter().map(|f| f.to_string()));
        cmd.push("{root}".into());
        let agent = p.agent(&bin, Some(&json!(cmd))).await?;
        let r = tokio::time::timeout(Duration::from_secs(120), agent.tool("start", json!({"task": "launch"})))
            .await
            .map_err(|_| anyhow!("start timed out"))??
            .map_err(|e| anyhow!("start: {e}"))?;
        assert_eq!(r["editor"], "vscode", "{r}");
        assert_eq!(r["root"], json!(p.root), "{r}");

        let test = p.test_client().await?;
        test.call("test.wait_for", json!({"cond": "editor", "timeout_ms": 60_000})).await.map_err(|e| anyhow!(e))?;
        drive(&agent, &test, &p.root).await?;
        let _ = test.call("test.editor", json!({"method": "quit", "params": {}})).await;
        anyhow::Ok(())
    });
    // Whatever happened, no VS Code is left behind.
    reap(&user);
    let _ = std::fs::remove_dir_all(&user);
    p.cleanup();
    r.unwrap();
}
