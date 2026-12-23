//! Bounded stat-validated cache for per-snapshot embedding coverage summaries.
//!
//! Keyed by `(workspace_identity, graph_id, snapshot_fingerprint)` and validated against
//! `embeddings.redb`'s live file identity (or absence). Applies the same 2-second "racy git"
//! bypass guard as `StatDigestCache` so freshly written `embeddings.redb` files are never served
//! from stale metadata.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rmc_graph_similarity::{SnapshotEmbedderSummary, summarize_snapshot_embeddings};
use rmc_graph_store::OpenedSnapshot;
use rmc_workspace_fs::{FileIdentity, FileKind, RootIdentity};

pub(crate) const EMBEDDER_SUMMARY_CACHE_CAPACITY: usize = 16;
pub(crate) const RACY_WINDOW_NS: i128 = 2_000_000_000;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct EmbedderSummaryKey {
    pub(crate) workspace: RootIdentity,
    pub(crate) graph_id: String,
    pub(crate) fingerprint: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EmbeddingsFileStamp {
    Absent,
    Present {
        device: u64,
        inode: u64,
        size: u64,
        mtime_ns: i128,
        ctime_ns: i128,
    },
}

impl EmbeddingsFileStamp {
    pub(crate) fn from_identity_opt(identity: Option<FileIdentity>) -> Option<Self> {
        match identity {
            None => Some(Self::Absent),
            Some(id) if id.file_type() == FileKind::Regular => Some(Self::Present {
                device: id.device(),
                inode: id.inode(),
                size: id.size(),
                mtime_ns: id.mtime_ns(),
                ctime_ns: id.ctime_ns(),
            }),
            Some(_) => None,
        }
    }
}

struct CachedEmbedderSummary {
    key: EmbedderSummaryKey,
    stamp: EmbeddingsFileStamp,
    observed_at_ns: i128,
    summary: Arc<SnapshotEmbedderSummary>,
}

/// Bounded LRU cache of `SnapshotEmbedderSummary` keyed by snapshot identity and validated
/// against `embeddings.redb` stat metadata with a 2-second racy-window guard.
pub(crate) struct EmbedderSummaryCache {
    capacity: usize,
    entries: Mutex<Vec<CachedEmbedderSummary>>,
}

impl EmbedderSummaryCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    pub(crate) fn shared() -> &'static Self {
        static SHARED: OnceLock<EmbedderSummaryCache> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(EMBEDDER_SUMMARY_CACHE_CAPACITY))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<CachedEmbedderSummary>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn get(
        &self,
        key: &EmbedderSummaryKey,
        stamp: EmbeddingsFileStamp,
    ) -> Option<Arc<SnapshotEmbedderSummary>> {
        self.get_at(key, stamp, now_ns())
    }

    pub(crate) fn get_at(
        &self,
        key: &EmbedderSummaryKey,
        stamp: EmbeddingsFileStamp,
        now_ns: i128,
    ) -> Option<Arc<SnapshotEmbedderSummary>> {
        if !is_settled_stamp(stamp, now_ns) {
            return None;
        }
        let mut entries = self.lock();
        let pos = entries.iter().position(|entry| entry.key == *key)?;
        let observed_settled = match stamp {
            EmbeddingsFileStamp::Absent => true,
            EmbeddingsFileStamp::Present { mtime_ns, .. } => entries[pos]
                .observed_at_ns
                .checked_sub(mtime_ns)
                .is_some_and(|age| age >= RACY_WINDOW_NS),
        };
        if entries[pos].stamp != stamp || !observed_settled {
            entries.remove(pos);
            return None;
        }
        let entry = entries.remove(pos);
        let hit = Arc::clone(&entry.summary);
        entries.insert(0, entry);
        Some(hit)
    }

    pub(crate) fn insert_at(
        &self,
        key: EmbedderSummaryKey,
        stamp: EmbeddingsFileStamp,
        summary: Arc<SnapshotEmbedderSummary>,
        now_ns: i128,
    ) -> bool {
        let mut entries = self.lock();
        entries.retain(|entry| entry.key != key);
        if !is_settled_stamp(stamp, now_ns) || self.capacity == 0 {
            return false;
        }
        entries.insert(
            0,
            CachedEmbedderSummary {
                key,
                stamp,
                observed_at_ns: now_ns,
                summary,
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

/// Return the cached or freshly computed [`SnapshotEmbedderSummary`] for a fresh snapshot.
///
/// Re-checks `embeddings.redb`'s file identity after computing so a summary observed across a
/// concurrent `write_embeddings_if_absent` is never stored under an outdated stamp.
pub(crate) fn cached_embedder_summary(
    snap: &OpenedSnapshot,
) -> anyhow::Result<Arc<SnapshotEmbedderSummary>> {
    let key = EmbedderSummaryKey {
        workspace: snap.workspace().identity(),
        graph_id: snap.graph_id().to_owned(),
        fingerprint: snap.fingerprint().to_owned(),
    };
    let stamp_before = EmbeddingsFileStamp::from_identity_opt(snap.embeddings_file_identity()?);
    if let Some(stamp) = stamp_before
        && let Some(hit) = EmbedderSummaryCache::shared().get(&key, stamp)
    {
        return Ok(hit);
    }

    let observed_before_ns = now_ns();
    let summary = Arc::new(summarize_snapshot_embeddings(snap)?);
    if let Some(before) = stamp_before
        && let Ok(after_id) = snap.embeddings_file_identity()
        && EmbeddingsFileStamp::from_identity_opt(after_id) == Some(before)
    {
        EmbedderSummaryCache::shared().insert_at(
            key,
            before,
            Arc::clone(&summary),
            observed_before_ns,
        );
    }
    Ok(summary)
}

fn is_settled_stamp(stamp: EmbeddingsFileStamp, now_ns: i128) -> bool {
    match stamp {
        EmbeddingsFileStamp::Absent => true,
        EmbeddingsFileStamp::Present { mtime_ns, .. } => {
            mtime_ns > 0
                && now_ns > 0
                && now_ns
                    .checked_sub(mtime_ns)
                    .is_some_and(|age| age >= RACY_WINDOW_NS)
        }
    }
}

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as i128)
}

#[cfg(test)]
#[path = "../tests/embedder_summary_cache-tests.rs"]
mod tests;
