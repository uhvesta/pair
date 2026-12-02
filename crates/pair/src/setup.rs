//! `pair setup`: register `pair mcp` with every coding agent installed.
//!
//! Each agent keeps MCP servers in its own config file. Setup changes only
//! the `pair` entry: everything else in the file is kept as it was (JSON key
//! order and values; TOML formatting and comments too). It writes a
//! `.pair-backup` copy first, replaces the file atomically, and does nothing
//! when the entry is already right. A JSON file with comments is never
//! rewritten: setup prints the entry to paste instead.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use pair_core::discovery::{home_dir, write_atomic};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    /// `<key>.pair` in a JSON object.
    Json(&'static str),
    CodexToml,
}

struct Agent {
    name: &'static str,
    label: &'static str,
    path: PathBuf,
    format: Format,
    /// Whether the agent looks installed.
    present: bool,
}

fn agents(home: &Path) -> Vec<Agent> {
    let vscode_user = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Code/User")
    } else if cfg!(windows) {
        std::env::var_os("APPDATA").map_or_else(|| home.join("AppData/Roaming"), PathBuf::from).join("Code/User")
    } else {
        home.join(".config/Code/User")
    };
    let a = |name, label, path: PathBuf, format, marker: PathBuf| Agent {
        name,
        label,
        present: path.exists() || marker.exists(),
        path,
        format,
    };
    vec![
        a("claude", "Claude Code", home.join(".claude.json"), Format::Json("mcpServers"), home.join(".claude")),
        a("codex", "Codex", home.join(".codex/config.toml"), Format::CodexToml, home.join(".codex")),
        a(
            "agy",
            "Antigravity (AGY)",
            home.join(".gemini/config/mcp_config.json"),
            Format::Json("mcpServers"),
            home.join(".gemini"),
        ),
        a(
            "opencode",
            "OpenCode",
            home.join(".config/opencode/opencode.json"),
            Format::Json("mcp"),
            home.join(".config/opencode"),
        ),
        a(
            "copilot-cli",
            "GitHub Copilot CLI",
            home.join(".copilot/mcp-config.json"),
            Format::Json("mcpServers"),
            home.join(".copilot"),
        ),
        a(
            "copilot",
            "GitHub Copilot (VS Code)",
            vscode_user.join("mcp.json"),
            Format::Json("servers"),
            vscode_user.clone(),
        ),
    ]
}

fn entry(agent: &str, bin: &str) -> Value {
    match agent {
        "opencode" => json!({"type": "local", "command": [bin, "mcp"], "enabled": true}),
        "copilot" => json!({"type": "stdio", "command": bin, "args": ["mcp"]}),
        "copilot-cli" => json!({"type": "local", "command": bin, "args": ["mcp"], "tools": ["*"]}),
        "claude" => json!({"type": "stdio", "command": bin, "args": ["mcp"], "env": {}}),
        _ => json!({"command": bin, "args": ["mcp"]}),
    }
}

pub struct Options {
    pub agents: Option<Vec<String>>,
    pub dry_run: bool,
    pub uninstall: bool,
    pub bin: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Written,
    Unchanged,
    Absent,
    Manual(String),
}

fn has_comments(s: &str) -> bool {
    // Outside strings, `//` or `/*` means JSONC.
    let mut in_str = false;
    let mut esc = false;
    let b = s.as_bytes();
    for i in 0..b.len() {
        let c = b[i];
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
        } else if c == b'"' {
            in_str = true;
        } else if c == b'/' && matches!(b.get(i + 1), Some(b'/' | b'*')) {
            return true;
        }
    }
    false
}

fn update_json(old: Option<&str>, key: &str, entry: Option<&Value>) -> Result<Option<String>, String> {
    let mut root: Value = match old {
        Some(s) if s.trim().is_empty() => json!({}),
        Some(s) if has_comments(s) => return Err("the file has comments".into()),
        Some(s) => serde_json::from_str(s).map_err(|e| format!("not valid JSON ({e})"))?,
        None => json!({}),
    };
    let obj = root.as_object_mut().ok_or("the file isn't a JSON object")?;
    let servers = obj.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
    let servers = servers.as_object_mut().ok_or(format!("`{key}` isn't an object"))?;
    match entry {
        Some(e) => {
            if servers.get("pair") == Some(e) {
                return Ok(None);
            }
            servers.insert("pair".into(), e.clone());
        }
        None => {
            if servers.remove("pair").is_none() {
                return Ok(None);
            }
        }
    }
    let mut s = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    s.push('\n');
    Ok(Some(s))
}

fn update_toml(old: Option<&str>, bin: &str, install: bool) -> Result<Option<String>, String> {
    use toml_edit::{Array, DocumentMut, Item, Table, value};
    let mut doc: DocumentMut = old.unwrap_or("").parse().map_err(|e| format!("not valid TOML ({e})"))?;
    if !install {
        let removed =
            doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut).and_then(|t| t.remove("pair")).is_some();
        return Ok(removed.then(|| doc.to_string()));
    }
    if !doc.contains_key("mcp_servers") {
        let mut t = Table::new();
        t.set_implicit(true);
        doc.insert("mcp_servers", Item::Table(t));
    }
    let servers = doc["mcp_servers"].as_table_like_mut().ok_or("`mcp_servers` isn't a table")?;
    let current = servers.get("pair").and_then(Item::as_table_like);
    let same = current.is_some_and(|t| {
        t.get("command").and_then(Item::as_str) == Some(bin)
            && t.get("args")
                .and_then(Item::as_array)
                .is_some_and(|a| a.iter().map(|v| v.as_str()).collect::<Vec<_>>() == vec![Some("mcp")])
    });
    if same {
        return Ok(None);
    }
    let mut t = Table::new();
    t["command"] = value(bin);
    let mut args = Array::new();
    args.push("mcp");
    t["args"] = value(args);
    servers.insert("pair", Item::Table(t));
    Ok(Some(doc.to_string()))
}

fn apply(agent: &Agent, bin: &str, opts: &Options) -> Result<Outcome> {
    let old = match std::fs::read_to_string(&agent.path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| agent.path.display().to_string()),
    };
    if opts.uninstall && old.is_none() {
        return Ok(Outcome::Absent);
    }
    let e = entry(agent.name, bin);
    let new = match agent.format {
        Format::Json(key) => update_json(old.as_deref(), key, (!opts.uninstall).then_some(&e)),
        Format::CodexToml => update_toml(old.as_deref(), bin, !opts.uninstall),
    };
    let new = match new {
        Ok(Some(n)) => n,
        Ok(None) => return Ok(if opts.uninstall { Outcome::Absent } else { Outcome::Unchanged }),
        Err(why) => {
            let snippet = match agent.format {
                Format::Json(key) => serde_json::to_string_pretty(&json!({key: {"pair": e}}))?,
                Format::CodexToml => format!("[mcp_servers.pair]\ncommand = {bin:?}\nargs = [\"mcp\"]"),
            };
            return Ok(Outcome::Manual(format!("{why}; add this yourself:\n{snippet}")));
        }
    };
    if !opts.dry_run {
        if let Some(old) = &old {
            let backup = PathBuf::from(format!("{}.pair-backup", agent.path.display()));
            write_atomic(&backup, old.as_bytes(), Some(0o600))?;
        }
        // A new file is private; an existing one keeps its mode.
        let mode = if old.is_none() { Some(0o600) } else { None };
        write_atomic(&agent.path, new.as_bytes(), mode).with_context(|| agent.path.display().to_string())?;
    }
    Ok(Outcome::Written)
}

fn default_bin() -> Result<String> {
    let exe = std::env::current_exe()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Ok(exe.to_string_lossy().into_owned())
}

pub fn run(opts: Options) -> Result<()> {
    let home = home_dir();
    let bin = match &opts.bin {
        Some(b) => b.clone(),
        None => default_bin()?,
    };
    let all = agents(&home);
    if let Some(names) = &opts.agents {
        for n in names {
            if n != "vscode" && !all.iter().any(|a| a.name == n) {
                bail!(
                    "unknown agent {n:?}; known: {}, vscode",
                    all.iter().map(|a| a.name).collect::<Vec<_>>().join(", ")
                );
            }
        }
    }
    let chosen: Vec<&Agent> = all
        .iter()
        .filter(|a| match &opts.agents {
            Some(names) => names.iter().any(|n| n == a.name),
            None => a.present,
        })
        .collect();
    let want_vscode = match &opts.agents {
        Some(names) => names.iter().any(|n| n == "vscode"),
        None => crate::launch::vscode_cli().is_some(),
    };
    if chosen.is_empty() && !want_vscode {
        println!(
            "No supported agents found. Name them with --agents claude,codex,agy,opencode,copilot-cli,copilot,vscode."
        );
        return Ok(());
    }
    let pretty = |p: &Path| match p.strip_prefix(&home) {
        Ok(r) => format!("~/{}", r.display()),
        Err(_) => p.display().to_string(),
    };
    let mut failed = false;
    for a in chosen {
        let verb = match (opts.dry_run, opts.uninstall) {
            (true, false) => "would register in",
            (true, true) => "would remove from",
            (false, false) => "registered in",
            (false, true) => "removed from",
        };
        match apply(a, &bin, &opts) {
            Ok(Outcome::Written) => println!("{:<26} {verb} {}", a.label, pretty(&a.path)),
            Ok(Outcome::Unchanged) => println!("{:<26} already registered in {}", a.label, pretty(&a.path)),
            Ok(Outcome::Absent) => println!("{:<26} not registered in {}", a.label, pretty(&a.path)),
            Ok(Outcome::Manual(m)) => {
                failed = true;
                println!("{:<26} left {} alone: {m}", a.label, pretty(&a.path));
            }
            Err(e) => {
                failed = true;
                println!("{:<26} failed: {e:#}", a.label);
            }
        }
    }
    if want_vscode {
        match vscode_extension(&opts) {
            Ok(m) => println!("{:<26} {m}", "VS Code extension"),
            Err(e) => {
                failed = true;
                println!("{:<26} failed: {e:#}", "VS Code extension");
            }
        }
    }
    if !opts.dry_run && !opts.uninstall {
        crate::launch::remember_bin();
    }
    if failed {
        bail!("some agents need attention (see above)");
    }
    Ok(())
}

/// Install (or remove) the VS Code extension built into this binary, with
/// VS Code's own command-line tool (`PAIR_VSCODE_CLI` names another).
fn vscode_extension(opts: &Options) -> Result<String> {
    let Some(code) = crate::launch::vscode_cli() else { bail!("VS Code's `code` command wasn't found") };
    let code_cmd = || {
        let mut c = std::process::Command::new(&code);
        c.env_remove("ELECTRON_RUN_AS_NODE");
        c
    };
    let (id, version) = (crate::vsix::id(), crate::vsix::version());
    let listed = code_cmd()
        .args(["--list-extensions", "--show-versions"])
        .output()
        .context("running `code --list-extensions`")?;
    let listed = String::from_utf8_lossy(&listed.stdout).to_lowercase();
    let installed: Option<&str> = listed.lines().find_map(|l| l.strip_prefix(&format!("{id}@")));
    match (opts.uninstall, installed) {
        (true, None) => return Ok("not installed".into()),
        (false, Some(v)) if v == version => return Ok(format!("{id} {version} already installed")),
        _ if opts.dry_run => {
            return Ok(format!("would {} {id} {version}", if opts.uninstall { "uninstall" } else { "install" }));
        }
        _ => {}
    }
    let out = if opts.uninstall {
        code_cmd().args(["--uninstall-extension", &id]).output()?
    } else {
        let dir = std::env::temp_dir().join(format!("pair-vsix-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("pair-{version}.vsix"));
        std::fs::write(&file, crate::vsix::build())?;
        let out = code_cmd().arg("--install-extension").arg(&file).arg("--force").output()?;
        let _ = std::fs::remove_dir_all(&dir);
        out
    };
    if !out.status.success() {
        bail!("`code` failed: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    Ok(format!("{} {id} {version}", if opts.uninstall { "uninstalled" } else { "installed" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_keeps_other_keys_and_order() {
        let old = r#"{"z": 1, "mcpServers": {"other": {"command": "x"}}, "a": [1, 2]}"#;
        let e = json!({"command": "/bin/pair", "args": ["mcp"]});
        let new = update_json(Some(old), "mcpServers", Some(&e)).unwrap().unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v["mcpServers"]["other"]["command"], "x");
        assert_eq!(v["mcpServers"]["pair"], e);
        assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["z", "mcpServers", "a"]);
        assert_eq!(update_json(Some(&new), "mcpServers", Some(&e)).unwrap(), None);
        let removed = update_json(Some(&new), "mcpServers", None).unwrap().unwrap();
        let v: Value = serde_json::from_str(&removed).unwrap();
        assert!(v["mcpServers"].get("pair").is_none());
        assert!(update_json(Some("{// c\n}"), "servers", Some(&e)).is_err());
        assert!(!has_comments(r#"{"url": "http://x"}"#));
    }

    #[test]
    fn copilot_cli_uses_its_own_config() {
        let home = Path::new("/h");
        let a = agents(home).into_iter().find(|a| a.name == "copilot-cli").unwrap();
        assert_eq!(a.path, home.join(".copilot/mcp-config.json"));
        assert!(matches!(a.format, Format::Json("mcpServers")));
        let e = entry("copilot-cli", "/bin/pair");
        assert_eq!(e, json!({"type": "local", "command": "/bin/pair", "args": ["mcp"], "tools": ["*"]}));
    }

    #[test]
    fn toml_keeps_comments() {
        let old = "# mine\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"x\" # keep\n";
        let new = update_toml(Some(old), "/bin/pair", true).unwrap().unwrap();
        assert!(new.starts_with("# mine\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"x\" # keep\n"), "{new}");
        assert!(new.contains("[mcp_servers.pair]\ncommand = \"/bin/pair\"\nargs = [\"mcp\"]"), "{new}");
        assert_eq!(update_toml(Some(&new), "/bin/pair", true).unwrap(), None);
        let removed = update_toml(Some(&new), "/bin/pair", false).unwrap().unwrap();
        assert_eq!(removed, old);
    }
}
