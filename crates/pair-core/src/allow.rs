//! Which commands may run without asking.
//!
//! "Allow for session" and "Allow always" both remember the command's argv.
//! A rule matches a command whose argv equals it, or starts with it when the
//! rule is a prefix rule. Commands that chain, pipe, substitute or redirect
//! (`;`, `&&`, `||`, `|`, `&`, `$(`, backticks, `<`, `>`, newlines) never
//! match a rule: they always ask.
//!
//! "Allow always" rules live in `<state dir>/allow/<project hash>.toml`,
//! mode 0600, outside the repository.

use std::path::{Path, PathBuf};

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

use crate::env::Fs;

/// Whether a command does more than run one program.
pub fn is_compound(cmd: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\'') => quote = None,
            (Some('\''), _) => {}
            (Some('"'), '"') => quote = None,
            (Some('"'), '`') => return true,
            (Some('"'), '$') if chars.peek() == Some(&'(') => return true,
            (Some('"'), '\\') => {
                chars.next();
            }
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '\\') => {
                chars.next();
            }
            (None, ';' | '&' | '|' | '<' | '>' | '`' | '\n' | '(' | ')') => return true,
            (None, '$') if chars.peek() == Some(&'(') => return true,
            _ => {}
        }
    }
    quote.is_some()
}

/// Split a simple command into words, as `sh` would without expansions.
/// `None` for compound commands.
pub fn argv(cmd: &str) -> Option<Vec<String>> {
    if is_compound(cmd) {
        return None;
    }
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    in_word = true;
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    if words.is_empty() { None } else { Some(words) }
}

/// One remembered permission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub argv: Vec<String>,
    /// Also match longer commands that start with `argv`.
    pub prefix: bool,
}

impl Rule {
    pub fn matches(&self, cmd: &[String]) -> bool {
        if self.prefix {
            cmd.len() >= self.argv.len() && cmd[..self.argv.len()] == self.argv[..]
        } else {
            cmd == self.argv.as_slice()
        }
    }

    pub fn display(&self) -> String {
        let mut s = self
            .argv
            .iter()
            .map(|w| {
                if w.is_empty() || w.chars().any(|c| c.is_whitespace() || "'\"\\$`".contains(c)) {
                    format!("'{}'", w.replace('\'', "'\\''"))
                } else {
                    w.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        if self.prefix {
            s.push_str(" …");
        }
        s
    }
}

/// Whether any rule lets `cmd` run.
pub fn allowed(rules: &[Rule], cmd: &str) -> bool {
    match argv(cmd) {
        Some(a) => rules.iter().any(|r| r.matches(&a)),
        None => false,
    }
}

pub fn allow_file(allow_dir: &Path, root: &Path) -> PathBuf {
    allow_dir.join(format!("{}.toml", crate::discovery::project_hash(root)))
}

/// Read a project's rules. A missing or unreadable file has none.
pub fn load(fs: &dyn Fs, allow_dir: &Path, root: &Path) -> Vec<Rule> {
    let Ok(data) = fs.read(&allow_file(allow_dir, root)) else {
        return Vec::new();
    };
    let Ok(doc) = String::from_utf8_lossy(&data).parse::<DocumentMut>() else {
        return Vec::new();
    };
    let Some(rules) = doc.get("rule").and_then(Item::as_array_of_tables) else {
        return Vec::new();
    };
    rules
        .iter()
        .filter_map(|t| {
            let argv: Vec<String> =
                t.get("argv")?.as_array()?.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
            if argv.is_empty() {
                return None;
            }
            let prefix = t.get("prefix").and_then(Item::as_bool).unwrap_or(false);
            Some(Rule { argv, prefix })
        })
        .collect()
}

/// Write a project's rules whole.
pub fn save(fs: &dyn Fs, allow_dir: &Path, root: &Path, rules: &[Rule]) -> std::io::Result<()> {
    let mut doc = DocumentMut::new();
    doc.decor_mut().set_prefix(
        "# Commands pair may run in this project without asking (\"Allow always\").\n# Manage with `pair allow list` and `pair allow revoke <n>`.\n",
    );
    doc["root"] = value(root.to_string_lossy().as_ref());
    let mut arr = ArrayOfTables::new();
    for r in rules {
        let mut t = Table::new();
        let mut a = Array::new();
        for w in &r.argv {
            a.push(w.as_str());
        }
        t["argv"] = value(a);
        if r.prefix {
            t["prefix"] = value(true);
        }
        arr.push(t);
    }
    doc["rule"] = Item::ArrayOfTables(arr);
    let path = allow_file(allow_dir, root);
    // The real disk writes with mode 0600 via `discovery::write_atomic`.
    fs.write(&path, doc.to_string().as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            let _ = std::fs::set_permissions(allow_dir, std::fs::Permissions::from_mode(0o700));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MemFs;

    #[test]
    fn compound_commands_never_match() {
        for c in [
            "cargo test; rm -rf /",
            "cargo test && echo",
            "a | b",
            "a > out",
            "echo $(whoami)",
            "echo `id`",
            "sleep 1 &",
            "echo \"$(id)\"",
            "a\nb",
            "echo 'unterminated",
        ] {
            assert!(is_compound(c), "{c}");
            assert!(argv(c).is_none(), "{c}");
        }
        assert!(!is_compound("echo 'a;b' \"c|d\""));
        assert_eq!(argv("echo 'a;b' \"c|d\" e\\ f").unwrap(), vec!["echo", "a;b", "c|d", "e f"]);
    }

    #[test]
    fn rules_match_exactly_or_by_prefix() {
        let exact = Rule { argv: vec!["cargo".into(), "test".into()], prefix: false };
        let prefix = Rule { prefix: true, ..exact.clone() };
        assert!(allowed(std::slice::from_ref(&exact), "cargo  test"));
        assert!(!allowed(std::slice::from_ref(&exact), "cargo test -p core"));
        assert!(allowed(std::slice::from_ref(&prefix), "cargo test -p core"));
        assert!(!allowed(std::slice::from_ref(&prefix), "cargo test; rm x"));
        assert!(!allowed(std::slice::from_ref(&prefix), "cargo build"));
        assert_eq!(prefix.display(), "cargo test …");
    }

    #[test]
    fn rules_round_trip_through_the_allow_file() {
        let fs = MemFs::new();
        let dir = Path::new("/state/allow");
        let root = Path::new("/proj");
        assert!(load(&fs, dir, root).is_empty());
        let rules = vec![
            Rule { argv: vec!["cargo".into(), "test".into()], prefix: false },
            Rule { argv: vec!["echo".into(), "a b".into()], prefix: true },
        ];
        save(&fs, dir, root, &rules).unwrap();
        assert_eq!(load(&fs, dir, root), rules);
        let text = fs.get(allow_file(dir, root)).unwrap();
        assert!(text.contains("argv = [\"cargo\", \"test\"]"), "{text}");
    }
}
