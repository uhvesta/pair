//! Where running cores announce themselves, and the per-instance token.
//!
//! Each core writes `<state dir>/instances/<pid>.json`, mode 0600, holding
//! its port, its random token and the project root. `pair mcp` reads these
//! to find the editor for the agent's working directory, and must present
//! the token on every connection.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const EDITOR_PROTOCOL: &str = "pair.editor/1";
pub const AGENT_PROTOCOL: &str = "pair.agent/1";

/// `$PAIR_STATE_DIR`, or `~/.ai-pair`.
pub fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PAIR_STATE_DIR") {
        return PathBuf::from(d);
    }
    home_dir().join(".ai-pair")
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

/// A running core, as its discovery file describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instance {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub root: PathBuf,
    pub editor: String,
    pub protocol: String,
}

/// 32 random bytes, hex encoded.
pub fn random_token() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("the OS random source failed");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Compare secrets without stopping at the first difference.
pub fn tokens_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// FNV-1a: a stable name for a project's allow file.
pub fn project_hash(root: &Path) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in root.to_string_lossy().as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Make a private directory (0700) and its parents.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    set_mode(dir, 0o700)
}

/// Replace `path` whole: write a temporary file beside it, then rename.
/// `mode` sets the permissions; `None` keeps the old file's, if any.
pub fn write_atomic(path: &Path, data: &[u8], mode: Option<u32>) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}.pair-tmp-{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let keep = std::fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o7777);
        if let Some(m) = mode.or(keep) {
            set_mode(&tmp, m)?;
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    std::fs::rename(&tmp, path)
}

pub fn instances_dir() -> PathBuf {
    state_dir().join("instances")
}

/// Announce a core. Returns the file to remove on exit.
pub fn write_instance(inst: &Instance) -> io::Result<PathBuf> {
    let dir = instances_dir();
    ensure_private_dir(&state_dir())?;
    ensure_private_dir(&dir)?;
    let path = dir.join(format!("{}.json", inst.pid));
    let data = serde_json::to_vec_pretty(inst).map_err(io::Error::other)?;
    write_atomic(&path, &data, Some(0o600))?;
    Ok(path)
}

/// Every announced core, unreadable files skipped.
pub fn list_instances() -> Vec<(PathBuf, Instance)> {
    let Ok(rd) = std::fs::read_dir(instances_dir()) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, Instance)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let data = std::fs::read(&p).ok()?;
            let inst = serde_json::from_slice(&data).ok()?;
            Some((p, inst))
        })
        .collect();
    out.sort_by_key(|(_, i)| i.pid);
    out
}

/// The instance for a working directory: the one whose root holds `cwd`
/// most closely, else the only one running.
/// The instance whose project holds `cwd` (the innermost, if nested).
pub fn covering(cwd: &Path, all: &[(PathBuf, Instance)]) -> Option<Instance> {
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    all.iter()
        .filter(|(_, i)| cwd.starts_with(&i.root))
        .max_by_key(|(_, i)| i.root.components().count())
        .map(|(_, i)| i.clone())
}

pub fn pick_instance(cwd: &Path, all: &[(PathBuf, Instance)]) -> Result<Instance, String> {
    if let Some(i) = covering(cwd, all) {
        return Ok(i);
    }
    match all {
        [] => Err(
            "no editor is running pair. Open the project in Neovim (:PairStart) or VS Code (the pair extension) first."
                .into(),
        ),
        [(_, only)] => Ok(only.clone()),
        many => Err(format!(
            "{} editors run pair and none has {} open: {}. Pass `cwd` to start.",
            many.len(),
            cwd.display(),
            many.iter().map(|(_, i)| i.root.display().to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(pid: u32, root: &str) -> (PathBuf, Instance) {
        (
            PathBuf::from(format!("{pid}.json")),
            Instance {
                pid,
                port: 1,
                token: "t".into(),
                root: PathBuf::from(root),
                editor: "x".into(),
                protocol: EDITOR_PROTOCOL.into(),
            },
        )
    }

    #[test]
    fn picks_the_closest_root() {
        let all = vec![inst(1, "/nonexistent/a"), inst(2, "/nonexistent/a/b")];
        assert_eq!(pick_instance(Path::new("/nonexistent/a/b/c"), &all).unwrap().pid, 2);
        assert_eq!(pick_instance(Path::new("/nonexistent/a/x"), &all).unwrap().pid, 1);
        assert!(pick_instance(Path::new("/elsewhere"), &all).is_err());
        assert_eq!(pick_instance(Path::new("/elsewhere"), &all[..1]).unwrap().pid, 1);
        assert!(pick_instance(Path::new("/elsewhere"), &[]).is_err());
    }

    #[test]
    fn tokens() {
        let t = random_token();
        assert_eq!(t.len(), 64);
        assert_ne!(t, random_token());
        assert!(tokens_equal(&t, &t.clone()));
        assert!(!tokens_equal(&t, &random_token()));
        assert!(!tokens_equal("a", "ab"));
        assert_eq!(project_hash(Path::new("/x")), project_hash(Path::new("/x")));
    }
}
