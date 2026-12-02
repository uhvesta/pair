//! Noticing files that change on disk without going through pair: an agent
//! running `sed -i`, a Python script, a formatter, `git checkout`.
//!
//! The watcher keeps a stamp and (for text files up to [`MAX_TEXT`]) the
//! content of every file that isn't ignored. Each scan compares stamps; a
//! changed stamp with changed content becomes a [`FsChange`] with the old and
//! new text, which the reducer turns into a replay, a conflict or a note.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::env::{Fs, Stamp};
use crate::text;

/// Files larger than this are noted, never replayed or kept in memory.
pub const MAX_TEXT: u64 = 512 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Watch {
    pub stamps: BTreeMap<PathBuf, Stamp>,
    /// Last known content of text files.
    pub contents: BTreeMap<PathBuf, String>,
    pub head: Option<Stamp>,
    pub ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsChange {
    pub path: PathBuf,
    pub kind: ChangeKind,
    pub old: Option<String>,
    /// `None` for deletions and for binary or large files.
    pub new: Option<String>,
    pub binary: bool,
    pub large: bool,
}

/// What one scan found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanResult {
    pub changes: Vec<FsChange>,
    pub git_head_moved: bool,
}

fn read_text(fs: &dyn Fs, path: &Path, stamp: Stamp) -> (Option<String>, bool, bool) {
    if stamp.len > MAX_TEXT {
        return (None, false, true);
    }
    match fs.read(path) {
        Ok(bytes) if text::looks_binary(&bytes) => (None, true, false),
        Ok(bytes) => (Some(String::from_utf8(bytes).unwrap_or_default()), false, false),
        Err(_) => (None, false, false),
    }
}

impl Watch {
    /// Record everything as it is now, reporting nothing.
    pub fn baseline(&mut self, fs: &dyn Fs, root: &Path) {
        self.stamps.clear();
        self.contents.clear();
        for (p, s) in fs.walk(root) {
            if let (Some(t), _, _) = read_text(fs, &p, s) {
                self.contents.insert(p.clone(), t);
            }
            self.stamps.insert(p, s);
        }
        self.head = fs.stamp(&root.join(".git").join("HEAD"));
        self.ready = true;
    }

    /// Compare the disk with the last scan and remember the new state.
    pub fn scan(&mut self, fs: &dyn Fs, root: &Path) -> ScanResult {
        if !self.ready {
            self.baseline(fs, root);
            return ScanResult::default();
        }
        let now: BTreeMap<PathBuf, Stamp> = fs.walk(root).into_iter().collect();
        let mut changes = Vec::new();
        for (p, s) in &now {
            if self.stamps.get(p) == Some(s) {
                continue;
            }
            let (new, binary, large) = read_text(fs, p, *s);
            let old = self.contents.get(p).cloned();
            let kind = if self.stamps.contains_key(p) { ChangeKind::Modified } else { ChangeKind::Created };
            // Touched but unchanged.
            if kind == ChangeKind::Modified && new.is_some() && old == new {
                continue;
            }
            match &new {
                Some(t) => {
                    self.contents.insert(p.clone(), t.clone());
                }
                None => {
                    self.contents.remove(p);
                }
            }
            changes.push(FsChange { path: p.clone(), kind, old, new, binary, large });
        }
        for p in self.stamps.keys() {
            if !now.contains_key(p) {
                let old = self.contents.remove(p);
                changes.push(FsChange {
                    path: p.clone(),
                    kind: ChangeKind::Deleted,
                    old,
                    new: None,
                    binary: false,
                    large: false,
                });
            }
        }
        self.stamps = now;
        let head = fs.stamp(&root.join(".git").join("HEAD"));
        let git_head_moved = head != self.head;
        self.head = head;
        ScanResult { changes, git_head_moved }
    }

    /// Forget what we knew of a file we just wrote ourselves, so the next
    /// scan doesn't report it.
    pub fn note_own_write(&mut self, fs: &dyn Fs, path: &Path, content: &str) {
        if let Some(s) = fs.stamp(path) {
            self.stamps.insert(path.to_path_buf(), s);
        }
        self.contents.insert(path.to_path_buf(), content.to_string());
    }
}

/// One changed region, in the new text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Hunk {
    /// First new line, zero based.
    pub start: u32,
    /// How many lines of the new text it covers (0 for a pure deletion).
    pub added: Vec<String>,
    /// The old lines it replaced.
    pub removed: Vec<String>,
}

/// Line hunks turning `old` into `new`.
pub fn hunks(old: &str, new: &str) -> Vec<Hunk> {
    use similar::{DiffTag, TextDiff};
    let diff = TextDiff::from_lines(old, new);
    let mut out = Vec::new();
    for op in diff.ops() {
        if op.tag() == DiffTag::Equal {
            continue;
        }
        let old_r = op.old_range();
        let new_r = op.new_range();
        let strip = |s: &str| s.strip_suffix('\n').unwrap_or(s).to_string();
        let removed = diff.old_slices()[old_r].iter().map(|s| strip(s)).collect();
        let added = diff.new_slices()[new_r.clone()].iter().map(|s| strip(s)).collect();
        out.push(Hunk { start: new_r.start as u32, added, removed });
    }
    out
}

/// A short unified diff, for reports.
pub fn unified(old: &str, new: &str, path: &str, max_chars: usize) -> String {
    let diff = similar::TextDiff::from_lines(old, new);
    let mut s = diff.unified_diff().context_radius(1).header(&format!("a/{path}"), &format!("b/{path}")).to_string();
    if s.len() > max_chars {
        let cut = text::clamp_boundary(&s, max_chars);
        s.truncate(cut);
        s.push_str("\n… (diff truncated)\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MemFs;

    #[test]
    fn scans_report_modified_created_deleted_and_skip_ignored() {
        let fs = MemFs::new();
        let root = Path::new("/p");
        fs.put("/p/a.rs", "one\ntwo\n");
        fs.put("/p/b.rs", "b\n");
        fs.put("/p/target/x", "built");
        fs.ignore("target/x");
        let mut w = Watch::default();
        assert_eq!(w.scan(&fs, root), ScanResult::default());

        fs.put("/p/a.rs", "one\nTWO\n");
        fs.put("/p/c.rs", "new\n");
        fs.put("/p/target/x", "rebuilt");
        fs.put("/p/b.rs", "b\n"); // touched, same content
        let r = w.scan(&fs, root);
        let kinds: Vec<_> = r.changes.iter().map(|c| (c.path.to_str().unwrap(), c.kind.clone())).collect();
        assert_eq!(kinds, vec![("/p/a.rs", ChangeKind::Modified), ("/p/c.rs", ChangeKind::Created)]);
        assert_eq!(r.changes[0].old.as_deref(), Some("one\ntwo\n"));
        assert_eq!(r.changes[0].new.as_deref(), Some("one\nTWO\n"));
        assert!(w.scan(&fs, root).changes.is_empty());
    }

    #[test]
    fn binary_and_own_writes() {
        let fs = MemFs::new();
        let root = Path::new("/p");
        fs.put("/p/a.rs", "x\n");
        let mut w = Watch::default();
        w.scan(&fs, root);
        fs.put("/p/logo.png", [0u8, 1, 2]);
        let r = w.scan(&fs, root);
        assert!(r.changes[0].binary && r.changes[0].new.is_none());
        fs.put("/p/a.rs", "y\n");
        w.note_own_write(&fs, Path::new("/p/a.rs"), "y\n");
        assert!(w.scan(&fs, root).changes.is_empty());
    }

    #[test]
    fn hunks_cover_replacements_insertions_and_deletions() {
        let old = "a\nmax_burst: 10,\nc\nd\n";
        let new = "a\nmax_burst: 32,\nc\njitter: 2\nd\n";
        let h = hunks(old, new);
        assert_eq!(h.len(), 2);
        assert_eq!(
            h[0],
            Hunk { start: 1, added: vec!["max_burst: 32,".into()], removed: vec!["max_burst: 10,".into()] }
        );
        assert_eq!(h[1], Hunk { start: 3, added: vec!["jitter: 2".into()], removed: vec![] });
        let h = hunks("a\nb\n", "a\n");
        assert_eq!(h, vec![Hunk { start: 1, added: vec![], removed: vec!["b".into()] }]);
        assert!(unified("a\n", "b\n", "f", 1000).contains("-a\n+b"));
    }
}
