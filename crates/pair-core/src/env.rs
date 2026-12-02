//! Dependencies of the reducer: the clock and the filesystem.
//!
//! As in a TCA reducer, the core holds its dependencies, so the live runtime
//! hands it the system clock and the real disk and a test hands it a
//! [`TestClock`] and a [`MemFs`]. Nothing in the reducer reads the time or
//! the disk any other way.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Milliseconds on some monotonic clock.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Wall time since the core started.
pub struct SystemClock(Instant);

impl SystemClock {
    pub fn new() -> Self {
        SystemClock(Instant::now())
    }
    /// The instant `now_ms` counts from.
    pub fn start(&self) -> Instant {
        self.0
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

/// A clock that moves only when told to.
#[derive(Clone, Default)]
pub struct TestClock(Arc<AtomicU64>);

impl TestClock {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
    pub fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// What changes when a file changes: compared between scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub mtime_ns: u128,
    pub len: u64,
}

/// The disk, as the core needs it.
pub trait Fs: Send + Sync {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    fn write(&self, path: &Path, data: &[u8]) -> io::Result<()>;
    /// Every file under `root` that is not ignored (`.gitignore`, `.ignore`,
    /// `.git/info/exclude`), without `.git` itself.
    fn walk(&self, root: &Path) -> Vec<(PathBuf, Stamp)>;
    /// One file's stamp, ignored or not.
    fn stamp(&self, path: &Path) -> Option<Stamp>;
}

/// The real disk.
pub struct RealFs;

fn stamp_of(meta: &std::fs::Metadata) -> Stamp {
    let mtime_ns =
        meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    Stamp { mtime_ns, len: meta.len() }
}

impl Fs for RealFs {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        crate::discovery::write_atomic(path, data, None)
    }

    fn walk(&self, root: &Path) -> Vec<(PathBuf, Stamp)> {
        let mut out = Vec::new();
        let walker = ignore::WalkBuilder::new(root)
            .hidden(false)
            .git_ignore(true)
            .git_exclude(true)
            .git_global(false)
            .require_git(false)
            .parents(false)
            .filter_entry(|e| e.file_name() != ".git")
            .build();
        for entry in walker.flatten() {
            if entry.file_type().is_some_and(|t| t.is_file())
                && let Ok(meta) = entry.metadata()
            {
                out.push((entry.into_path(), stamp_of(&meta)));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    fn stamp(&self, path: &Path) -> Option<Stamp> {
        std::fs::metadata(path).ok().map(|m| stamp_of(&m))
    }
}

/// An in-memory disk for reducer tests. `ignored` names path suffixes
/// `walk` leaves out, standing in for `.gitignore`.
#[derive(Clone, Default)]
pub struct MemFs {
    inner: Arc<Mutex<MemInner>>,
}

#[derive(Default)]
struct MemInner {
    files: BTreeMap<PathBuf, (Vec<u8>, u64)>,
    tick: u64,
    ignored: Vec<String>,
}

impl MemFs {
    pub fn new() -> Self {
        Self::default()
    }
    /// Write as an outside process would.
    pub fn put(&self, path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
        let mut g = self.inner.lock().unwrap();
        g.tick += 1;
        let t = g.tick;
        g.files.insert(path.as_ref().to_path_buf(), (data.as_ref().to_vec(), t));
    }
    pub fn get(&self, path: impl AsRef<Path>) -> Option<String> {
        let g = self.inner.lock().unwrap();
        g.files.get(path.as_ref()).map(|(d, _)| String::from_utf8_lossy(d).into_owned())
    }
    pub fn ignore(&self, suffix: &str) {
        self.inner.lock().unwrap().ignored.push(suffix.to_string());
    }
}

impl Fs for MemFs {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let g = self.inner.lock().unwrap();
        g.files
            .get(path)
            .map(|(d, _)| d.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path.display().to_string()))
    }
    fn write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.put(path, data);
        Ok(())
    }
    fn walk(&self, root: &Path) -> Vec<(PathBuf, Stamp)> {
        let g = self.inner.lock().unwrap();
        g.files
            .iter()
            .filter(|(p, _)| p.starts_with(root))
            .filter(|(p, _)| !p.components().any(|c| c.as_os_str() == ".git"))
            .filter(|(p, _)| {
                let s = p.to_string_lossy();
                !g.ignored.iter().any(|i| s.ends_with(i.as_str()))
            })
            .map(|(p, (d, t))| (p.clone(), Stamp { mtime_ns: *t as u128, len: d.len() as u64 }))
            .collect()
    }
    fn stamp(&self, path: &Path) -> Option<Stamp> {
        let g = self.inner.lock().unwrap();
        g.files.get(path).map(|(d, t)| Stamp { mtime_ns: *t as u128, len: d.len() as u64 })
    }
}

/// Everything the reducer depends on.
#[derive(Clone)]
pub struct Env {
    pub clock: Arc<dyn Clock>,
    pub fs: Arc<dyn Fs>,
    /// Where `Allow always` rules live (`<state dir>/allow`).
    pub allow_dir: PathBuf,
}
