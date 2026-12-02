//! Opening an editor for the agent when none runs pair in its project.
//!
//! The agent's `start` finds no editor covering its working directory, so
//! `pair mcp` opens one on the project root (by default VS Code, whose
//! extension starts pair by itself) and waits for that core to announce
//! itself in the discovery directory.
//!
//! `PAIR_EDITOR_CMD` replaces the command: a JSON array or a
//! space-separated line, where `{root}` stands for the project (appended
//! when absent), e.g. `["cursor", "{root}"]`. `PAIR_EDITOR=none` turns
//! launching off.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pair_core::discovery::{self, Instance};

/// The project an agent in `cwd` works on: the enclosing repository, or
/// `cwd` itself.
pub fn project_root(cwd: &Path) -> PathBuf {
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    cwd.ancestors().find(|d| d.join(".git").exists()).map_or_else(|| cwd.clone(), Path::to_path_buf)
}

pub fn enabled() -> bool {
    !std::env::var("PAIR_EDITOR").is_ok_and(|v| v == "none")
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|f| f.is_file()))
}

/// The VS Code command-line launcher.
pub fn vscode_cli() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PAIR_VSCODE_CLI") {
        return Some(PathBuf::from(p));
    }
    if let Some(p) = which("code") {
        return Some(p);
    }
    let home = discovery::home_dir();
    let candidates = [
        PathBuf::from("/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"),
        home.join("Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"),
        PathBuf::from("/usr/bin/code"),
        PathBuf::from("/usr/share/code/bin/code"),
        PathBuf::from("/snap/bin/code"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

/// `spec` (as in `PAIR_EDITOR_CMD`) with `{root}` filled in.
fn from_spec(spec: &str, root: &Path) -> Result<Vec<OsString>, String> {
    let parts: Vec<String> = if spec.trim_start().starts_with('[') {
        serde_json::from_str(spec).map_err(|e| format!("PAIR_EDITOR_CMD: {e}"))?
    } else {
        spec.split_whitespace().map(str::to_string).collect()
    };
    if parts.is_empty() {
        return Err("PAIR_EDITOR_CMD is empty".into());
    }
    let mut has_root = false;
    let mut out: Vec<OsString> = parts
        .iter()
        .map(|p| {
            // `{root}` may sit inside an argument (`--folder={root}`).
            let mut s = OsString::new();
            for (i, piece) in p.split("{root}").enumerate() {
                if i > 0 {
                    has_root = true;
                    s.push(root);
                }
                s.push(piece);
            }
            s
        })
        .collect();
    if !has_root {
        out.push(root.as_os_str().to_owned());
    }
    Ok(out)
}

fn command(root: &Path) -> Result<Vec<OsString>, String> {
    if let Ok(spec) = std::env::var("PAIR_EDITOR_CMD") {
        return from_spec(&spec, root);
    }
    let code = vscode_cli().ok_or(
        "no editor runs pair here and VS Code wasn't found. Open the project in your editor (VS Code with the pair extension, \
         or Neovim with :PairStart), or set PAIR_EDITOR_CMD.",
    )?;
    Ok(vec![code.into_os_string(), root.as_os_str().to_owned()])
}

/// Tell editors started outside a shell (from the Dock, by `code`) where
/// this binary is: `<state dir>/bin`.
pub fn remember_bin() {
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let path = discovery::state_dir().join("bin");
    let data = exe.to_string_lossy();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(&*data) {
        let _ = discovery::write_atomic(&path, data.as_bytes(), Some(0o600));
    }
}

/// The running core whose project covers `cwd`.
pub fn running(cwd: &Path) -> Option<Instance> {
    discovery::covering(cwd, &discovery::list_instances())
}

/// Open an editor on `root` and wait for its pair core.
pub async fn open(root: &Path) -> Result<Instance, String> {
    let argv = command(root)?;
    remember_bin();
    let timeout = std::env::var("PAIR_LAUNCH_TIMEOUT_S").ok().and_then(|s| s.parse().ok()).unwrap_or(90u64);
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // An agent inside VS Code may run us with this set; it would make
        // Electron a plain Node.js.
        .env_remove("ELECTRON_RUN_AS_NODE");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group: the editor outlives this MCP server.
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("couldn't run {}: {e}", Path::new(&argv[0]).display()))?;
    let pid = child.id();
    // Reap it whenever it exits (a launcher like `code` exits at once).
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });

    let deadline = Instant::now() + Duration::from_secs(timeout);
    loop {
        if let Some(i) = running(root) {
            return Ok(i);
        }
        if let Ok(Ok(st)) = rx.try_recv()
            && !st.success()
        {
            return Err(format!("{} exited ({st}) without starting pair", Path::new(&argv[0]).display()));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "opened {} (pid {pid}) on {}, but pair didn't start there within {timeout}s. Is the pair extension installed? \
                 `pair setup` installs it; or run \"pair: Start\" in that window.",
                Path::new(&argv[0]).file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                root.display()
            ));
        }
        // Waiting on another process to start up: polling is all there is.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_cmd_fills_in_root() {
        let r = Path::new("/p q");
        let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            from_spec(r#"["cursor", "--folder={root}", "-n"]"#, r).unwrap(),
            os(&["cursor", "--folder=/p q", "-n"])
        );
        assert_eq!(from_spec("codium --new-window", r).unwrap(), os(&["codium", "--new-window", "/p q"]));
        assert!(from_spec("  ", r).is_err());
        assert!(from_spec("[1]", r).is_err());
    }

    #[test]
    fn project_root_is_the_repository() {
        let d = std::env::temp_dir().join(format!("pair-root-{}", std::process::id()));
        std::fs::create_dir_all(d.join("repo/.git")).unwrap();
        std::fs::create_dir_all(d.join("repo/src/deep")).unwrap();
        std::fs::create_dir_all(d.join("plain/x")).unwrap();
        let real = std::fs::canonicalize(&d).unwrap();
        assert_eq!(project_root(&d.join("repo/src/deep")), real.join("repo"));
        assert_eq!(project_root(&d.join("plain/x")), real.join("plain/x"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
