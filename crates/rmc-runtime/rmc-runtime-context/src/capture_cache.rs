//! Bounded stat-validated cache for parsed `unit-inputs/<key>.json` capture files.
//!
//! Avoids re-reading, re-hashing, and re-parsing `unit-inputs` JSON on sequential MCP calls.
//! Applies the same 2-second "racy git" guard as `StatDigestCache`: files modified within
//! [`RACY_WINDOW_NS`] of lookup or observation time are never cached or served.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rmc_graph_build::UnitInputSet;
use rmc_workspace_fs::{FileIdentity, FileKind, HostRel, HostRoot, MAX_READ_BYTES};

pub(crate) const CAPTURE_CACHE_CAPACITY: usize = 16;
pub(crate) const RACY_WINDOW_NS: i128 = 2_000_000_000;

/// Parsed capture payload memoized across freshness probes.
#[derive(Clone, Debug)]
pub(crate) struct ParsedCaptureFile {
    pub(crate) raw_digest: [u8; 32],
    pub(crate) inputs: UnitInputSet,
    pub(crate) canonical_digest: [u8; 32],
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CaptureKey {
    path: PathBuf,
    device: u64,
    inode: u64,
}

struct CachedCapture {
    key: CaptureKey,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    observed_at_ns: i128,
    value: Arc<ParsedCaptureFile>,
}

/// Bounded LRU cache of parsed capture files keyed by `(path, dev, ino, mtime_ns, ctime_ns, len)`.
pub(crate) struct CaptureFileCache {
    capacity: usize,
    entries: Mutex<Vec<CachedCapture>>,
}

impl CaptureFileCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    pub(crate) fn shared() -> &'static Self {
        static SHARED: OnceLock<CaptureFileCache> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(CAPTURE_CACHE_CAPACITY))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<CachedCapture>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn get(
        &self,
        path: &Path,
        identity: FileIdentity,
    ) -> Option<Arc<ParsedCaptureFile>> {
        self.get_at(path, identity, now_ns())
    }

    pub(crate) fn get_at(
        &self,
        path: &Path,
        identity: FileIdentity,
        now_ns: i128,
    ) -> Option<Arc<ParsedCaptureFile>> {
        if !is_settled(identity, now_ns) {
            return None;
        }
        let mut entries = self.lock();
        let pos = entries.iter().position(|entry| {
            entry.key.path == path
                && entry.key.device == identity.device()
                && entry.key.inode == identity.inode()
        })?;
        let matches = entries[pos].size == identity.size()
            && entries[pos].mtime_ns == identity.mtime_ns()
            && entries[pos].ctime_ns == identity.ctime_ns()
            && entries[pos]
                .observed_at_ns
                .checked_sub(identity.mtime_ns())
                .is_some_and(|age| age >= RACY_WINDOW_NS);
        if !matches {
            entries.remove(pos);
            return None;
        }
        let entry = entries.remove(pos);
        let hit = Arc::clone(&entry.value);
        entries.insert(0, entry);
        Some(hit)
    }

    pub(crate) fn insert_at(
        &self,
        path: &Path,
        identity: FileIdentity,
        value: Arc<ParsedCaptureFile>,
        now_ns: i128,
    ) -> bool {
        let mut entries = self.lock();
        entries.retain(|entry| entry.key.path != path);
        if !is_settled(identity, now_ns) || self.capacity == 0 {
            return false;
        }
        entries.insert(
            0,
            CachedCapture {
                key: CaptureKey {
                    path: path.to_path_buf(),
                    device: identity.device(),
                    inode: identity.inode(),
                },
                size: identity.size(),
                mtime_ns: identity.mtime_ns(),
                ctime_ns: identity.ctime_ns(),
                observed_at_ns: now_ns,
                value,
            },
        );
        while entries.len() > self.capacity {
            entries.pop();
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// Stat an absolute capture file through its pinned parent directory without following symlinks.
///
/// Returns `None` on missing files or any path/root error so the caller falls through to
/// `rmc_workspace_fs::read_absolute_file_optional`, which preserves canonical error mapping.
pub(crate) fn stat_absolute_file_optional(path: &Path) -> Option<FileIdentity> {
    if !path.is_absolute() {
        return None;
    }
    let (parent, name) = (path.parent()?, path.file_name()?);
    let parent = HostRoot::open(parent).ok()?.handle();
    let name = HostRel::from_path(Path::new(name)).ok()?;
    parent.stat_optional(&name).ok().flatten()
}

fn is_settled(identity: FileIdentity, now_ns: i128) -> bool {
    if identity.file_type() != FileKind::Regular || identity.size() > MAX_READ_BYTES as u64 {
        return false;
    }
    let mtime = identity.mtime_ns();
    if mtime <= 0 || now_ns <= 0 {
        return false;
    }
    now_ns
        .checked_sub(mtime)
        .is_some_and(|age| age >= RACY_WINDOW_NS)
}

pub(crate) fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as i128)
}

#[cfg(test)]
#[path = "../tests/capture_cache-tests.rs"]
mod tests;
