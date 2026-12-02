//! `pair`: human-paced AI pair programming in your editor.

mod fake_editor;
mod launch;
mod mcp;
mod setup;
mod vsix;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use pair_core::env::RealFs;
use pair_core::{allow, discovery};

const USAGE: &str = "pair: human-paced AI pair programming in Neovim and VS Code

Usage:
  pair setup [--agents a,b] [--dry-run] [--uninstall] [--bin PATH]
                         Register `pair mcp` with Claude Code, Codex, AGY,
                         OpenCode and GitHub Copilot, CLI and VS Code (only
                         the `pair` entry),
                         and install the VS Code extension (`vscode`)
  pair vsix [--out FILE] Write the VS Code extension package
  pair mcp               The MCP server agents launch (stdio)
  pair core [--root DIR] The core an editor launches (NDJSON on stdio)
  pair instances         List editors running pair
  pair allow list [--root DIR]
  pair allow revoke N [--root DIR]
                         Commands that run without asking (\"Allow always\")
  pair demo [DIR]        Pair with a scripted agent in a scratch project
  pair --version

Environment: PAIR_STATE_DIR (default ~/.ai-pair), PAIR_LOG=1 logs to stderr,
PAIR_EDITOR_CMD (the editor an agent's `start` opens; default VS Code),
PAIR_EDITOR=none (never open one).";

struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        match self.0.iter().position(|a| a == name) {
            Some(i) => {
                self.0.remove(i);
                true
            }
            None => false,
        }
    }

    fn value(&mut self, name: &str) -> Result<Option<String>> {
        let eq = format!("{name}=");
        if let Some(i) = self.0.iter().position(|a| a.starts_with(&eq)) {
            return Ok(Some(self.0.remove(i)[eq.len()..].to_string()));
        }
        match self.0.iter().position(|a| a == name) {
            Some(i) if i + 1 < self.0.len() => {
                self.0.remove(i);
                Ok(Some(self.0.remove(i)))
            }
            Some(_) => bail!("{name} needs a value"),
            None => Ok(None),
        }
    }

    fn done(self) -> Result<Vec<String>> {
        if let Some(f) = self.0.iter().find(|a| a.starts_with("--")) {
            bail!("unknown option {f}\n\n{USAGE}");
        }
        Ok(self.0)
    }
}

fn root_arg(args: &mut Args) -> Result<PathBuf> {
    let root = match args.value("--root")? {
        Some(r) => PathBuf::from(r),
        None => std::env::current_dir()?,
    };
    std::fs::canonicalize(&root).with_context(|| format!("no such directory: {}", root.display()))
}

fn env_on(name: &str, on: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == on)
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().enable_all().build()?)
}

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pair: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<()> {
    let mut raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() {
        println!("{USAGE}");
        return Ok(());
    }
    let cmd = raw.remove(0);
    let mut args = Args(raw);
    match cmd.as_str() {
        "-h" | "--help" | "help" => println!("{USAGE}"),
        "-V" | "--version" | "version" => println!("pair {}", env!("CARGO_PKG_VERSION")),
        "core" => {
            let root = root_arg(&mut args)?;
            let virtual_clock = args.flag("--virtual-clock") || env_on("PAIR_CLOCK", "virtual");
            let test_control = args.flag("--test-control") || env_on("PAIR_TEST_CONTROL", "1");
            args.done()?;
            runtime()?.block_on(pair_core::runtime::run(pair_core::runtime::Options {
                root,
                virtual_clock,
                test_control,
            }))?;
        }
        "mcp" => {
            args.done()?;
            runtime()?.block_on(mcp::run())?;
        }
        "setup" => {
            let agents = args
                .value("--agents")?
                .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect());
            let opts = setup::Options {
                agents,
                dry_run: args.flag("--dry-run"),
                uninstall: args.flag("--uninstall"),
                bin: args.value("--bin")?,
            };
            args.done()?;
            setup::run(opts)?;
        }
        "vsix" => {
            let out = args
                .value("--out")?
                .map_or_else(|| PathBuf::from(format!("pair-{}.vsix", vsix::version())), PathBuf::from);
            args.done()?;
            std::fs::write(&out, vsix::build()).with_context(|| out.display().to_string())?;
            println!("{}", out.display());
        }
        "instances" => {
            args.done()?;
            let all = discovery::list_instances();
            if all.is_empty() {
                println!("No editor is running pair.");
            }
            for (_, i) in all {
                println!("{:>7}  {:<7} 127.0.0.1:{:<5}  {}", i.pid, i.editor, i.port, i.root.display());
            }
        }
        "allow" => {
            let sub = if args.0.is_empty() { "list".to_string() } else { args.0.remove(0) };
            let root = root_arg(&mut args)?;
            let rest = args.done()?;
            let dir = discovery::state_dir().join("allow");
            let mut rules = allow::load(&RealFs, &dir, &root);
            match sub.as_str() {
                "list" => {
                    if rules.is_empty() {
                        println!("No commands are always allowed in {}.", root.display());
                    }
                    for (n, r) in rules.iter().enumerate() {
                        println!("{:>3}  {}", n + 1, r.display());
                    }
                }
                "revoke" => {
                    let n: usize =
                        rest.first().context("which rule? see `pair allow list`")?.parse().context("a rule number")?;
                    if n == 0 || n > rules.len() {
                        bail!("no rule {n}; see `pair allow list`");
                    }
                    let r = rules.remove(n - 1);
                    allow::save(&RealFs, &dir, &root, &rules)?;
                    println!("Revoked: {}", r.display());
                }
                other => bail!("unknown `pair allow {other}`; use list or revoke"),
            }
        }
        "demo" => {
            let rest = args.done()?;
            demo(rest.first().map(PathBuf::from))?;
        }
        "fake-editor" => {
            let root = root_arg(&mut args)?;
            let mut open = Vec::new();
            while let Some(f) = args.value("--open")? {
                open.push(f);
            }
            args.done()?;
            runtime()?.block_on(fake_editor::run(root, open))?;
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
    Ok(())
}

/// A scratch project and the steps to watch pair work without an agent.
fn demo(dir: Option<PathBuf>) -> Result<()> {
    let dir = match dir {
        Some(d) => d,
        None => std::env::temp_dir().join("pair-demo"),
    };
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("fizzbuzz.py");
    if !file.exists() {
        std::fs::write(
            &file,
            "def fizzbuzz(n):\n    pass\n\n\nif __name__ == \"__main__\":\n    for i in range(1, 16):\n        print(fizzbuzz(i))\n",
        )?;
    }
    let bin = std::env::current_exe()?;
    println!(
        "Demo project: {}

1. Open it:  nvim {}   (then :PairStart)   or   code {}
2. In another terminal, in that folder, start your agent (after `{} setup`)
   and ask it: \"use /start to implement fizzbuzz with me\".

Type while it works to take over; it stops and reads what you did.",
        dir.display(),
        file.display(),
        dir.display(),
        bin.display()
    );
    Ok(())
}
