use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_workspace_fs::{RootIdentity, WorkspaceFs, WorkspaceRoot};
use serde::Serialize;

/// Cache key binding one workspace root identity to one embedding backend identity.
#[derive(Debug, Clone)]
pub struct SearchRuntimeCacheKey {
    pub workspace: RootIdentity,
    pub workspace_label: PathBuf,
    pub embedding_identity: String,
}

impl PartialEq for SearchRuntimeCacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.workspace == other.workspace && self.embedding_identity == other.embedding_identity
    }
}
impl Eq for SearchRuntimeCacheKey {}
impl Hash for SearchRuntimeCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.workspace.hash(state);
        self.embedding_identity.hash(state);
    }
}

impl SearchRuntimeCacheKey {
    pub fn new(
        workspace: &WorkspaceFs,
        workspace_label: &Path,
        embedding_identity: impl Into<String>,
    ) -> Self {
        Self {
            workspace: workspace.identity(),
            workspace_label: workspace_label.to_path_buf(),
            embedding_identity: embedding_identity.into(),
        }
    }
}

/// Serialized status view of a single [`SearchRuntimeCacheKey`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchRuntimeCacheKeyStatus {
    pub workspace: String,
    pub embedding_identity: String,
}

impl From<&SearchRuntimeCacheKey> for SearchRuntimeCacheKeyStatus {
    fn from(key: &SearchRuntimeCacheKey) -> Self {
        Self {
            workspace: key.workspace_label.display().to_string(),
            embedding_identity: key.embedding_identity.clone(),
        }
    }
}

/// Summary status of cached embedding generators held by [`SearchRuntimeCache`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchRuntimeCacheStatus {
    pub entry_count: usize,
    pub keys: Vec<SearchRuntimeCacheKeyStatus>,
}

/// Cached per-workspace embedding generator entry.
#[derive(Clone)]
pub struct SearchRuntimeCacheEntry {
    pub embedding_generator: EmbeddingGenerator,
}

/// One cache slot: a loaded value, or a load in flight that followers wait on.
enum Slot<V> {
    Ready(V),
    Loading(Arc<LoadDone>),
}

impl<V> Slot<V> {
    fn ready(&self) -> Option<&V> {
        match self {
            Self::Ready(value) => Some(value),
            Self::Loading(_) => None,
        }
    }
}

/// Completion signal of one in-flight load.
#[derive(Default)]
struct LoadDone {
    done: Mutex<bool>,
    changed: Condvar,
}

impl LoadDone {
    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = self
                .changed
                .wait(done)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn finish(&self) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }
}

type Slots<K, V> = Mutex<HashMap<K, Slot<V>>>;

/// Single-flight get-or-load per key (P10 R3). The slot mutex is held only to read or change a
/// slot, never while `load` runs; followers of an in-flight load wait for it to finish and read the
/// slot again. A failed (or panicking) load caches nothing, so the next caller loads again; a slot
/// invalidated during its load is not refilled by that load.
fn get_or_load<K: Clone + Eq + Hash, V: Clone>(
    slots: &Slots<K, V>,
    key: &K,
    load: impl FnOnce() -> Result<V, String>,
) -> Result<V, String> {
    let own = loop {
        let in_flight = {
            let mut slots = slots.lock().unwrap_or_else(PoisonError::into_inner);
            match slots.get(key) {
                Some(Slot::Ready(value)) => return Ok(value.clone()),
                Some(Slot::Loading(done)) => Arc::clone(done),
                None => {
                    let own = Arc::new(LoadDone::default());
                    slots.insert(key.clone(), Slot::Loading(Arc::clone(&own)));
                    break own;
                }
            }
        };
        in_flight.wait();
    };
    let finish = FinishLoad { slots, key, own };
    let loaded = load();
    if let Ok(value) = &loaded {
        finish.store(value.clone());
    }
    loaded
}

/// Settles the leader's slot when its load ends (also on panic): a still-`Loading` own slot is
/// removed, and every follower is woken.
struct FinishLoad<'a, K: Eq + Hash, V> {
    slots: &'a Slots<K, V>,
    key: &'a K,
    own: Arc<LoadDone>,
}

impl<K: Eq + Hash, V> FinishLoad<'_, K, V> {
    fn store(&self, value: V) {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.get_mut(self.key)
            && matches!(slot, Slot::Loading(done) if Arc::ptr_eq(done, &self.own))
        {
            *slot = Slot::Ready(value);
        }
    }
}

impl<K: Eq + Hash, V> Drop for FinishLoad<'_, K, V> {
    fn drop(&mut self) {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(slots.get(self.key), Some(Slot::Loading(done)) if Arc::ptr_eq(done, &self.own))
        {
            slots.remove(self.key);
        }
        drop(slots);
        self.own.finish();
    }
}

/// Process-shared single-flight cache of loaded embedding generators and BM25 source-defect loop guards.
#[derive(Clone, Default)]
pub struct SearchRuntimeCache {
    entries: Arc<Slots<SearchRuntimeCacheKey, SearchRuntimeCacheEntry>>,
    bm25_failed_fingerprints: Arc<Mutex<HashMap<RootIdentity, String>>>,
}

impl SearchRuntimeCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn entries(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<SearchRuntimeCacheKey, Slot<SearchRuntimeCacheEntry>>>
    {
        // Slots are replaced whole and no loader runs under this mutex, so a poisoned map is
        // still consistent.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn failed_bm25_fingerprints(&self) -> std::sync::MutexGuard<'_, HashMap<RootIdentity, String>> {
        self.bm25_failed_fingerprints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Record the workspace source fingerprint for which on-demand BM25 indexing failed or stayed
    /// incomplete (e.g. a broken source file), preventing infinite rebuild loops on repeated reads
    /// until the source fingerprint changes or the cache is reset.
    pub fn record_failed_bm25_fingerprint(&self, identity: RootIdentity, fingerprint: String) {
        self.failed_bm25_fingerprints()
            .insert(identity, fingerprint);
    }

    /// True when on-demand BM25 indexing already failed for this exact workspace fingerprint.
    pub fn is_failed_bm25_fingerprint(&self, identity: RootIdentity, fingerprint: &str) -> bool {
        self.failed_bm25_fingerprints()
            .get(&identity)
            .is_some_and(|recorded| recorded == fingerprint)
    }

    /// Clear any recorded BM25 failure fingerprint for `identity` (e.g. after a successful index).
    pub fn clear_failed_bm25_fingerprint(&self, identity: RootIdentity) {
        self.failed_bm25_fingerprints().remove(&identity);
    }

    pub fn get(&self, key: &SearchRuntimeCacheKey) -> Option<SearchRuntimeCacheEntry> {
        self.entries().get(key).and_then(Slot::ready).cloned()
    }

    pub fn insert(&self, key: SearchRuntimeCacheKey, entry: SearchRuntimeCacheEntry) {
        self.entries().insert(key, Slot::Ready(entry));
    }

    /// Drop the workspace's entries (a load in flight for it is not cached); returns the number
    /// of loaded entries dropped.
    pub fn invalidate_workspace(&self, workspace: &Path) -> usize {
        let Ok(root) = WorkspaceRoot::open(workspace) else {
            return 0;
        };
        self.invalidate_workspace_root(&root.handle())
    }

    /// Clear the captured root, even if its display label names a different directory now.
    pub fn invalidate_workspace_root(&self, workspace: &WorkspaceFs) -> usize {
        let identity = workspace.identity();
        self.clear_failed_bm25_fingerprint(identity);
        let mut entries = self.entries();
        let before = entries
            .values()
            .filter(|slot| slot.ready().is_some())
            .count();
        entries.retain(|key, _| key.workspace != identity);
        before
            - entries
                .values()
                .filter(|slot| slot.ready().is_some())
                .count()
    }

    pub fn invalidate_all(&self) -> usize {
        self.failed_bm25_fingerprints().clear();
        let mut entries = self.entries();
        let count = entries
            .values()
            .filter(|slot| slot.ready().is_some())
            .count();
        entries.clear();
        count
    }

    pub fn len(&self) -> usize {
        self.entries()
            .values()
            .filter(|slot| slot.ready().is_some())
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn keys(&self) -> Vec<SearchRuntimeCacheKey> {
        let mut keys = self
            .entries()
            .iter()
            .filter(|(_, slot)| slot.ready().is_some())
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        keys.sort_by(|a, b| {
            a.workspace_label
                .cmp(&b.workspace_label)
                .then_with(|| a.embedding_identity.cmp(&b.embedding_identity))
        });
        keys
    }

    pub fn status(&self) -> SearchRuntimeCacheStatus {
        let keys = self
            .keys()
            .iter()
            .map(SearchRuntimeCacheKeyStatus::from)
            .collect::<Vec<_>>();
        SearchRuntimeCacheStatus {
            entry_count: keys.len(),
            keys,
        }
    }

    /// Get the cached query/prompt embedding generator for
    /// `(workspace, backend identity)`, or build one and cache it.
    /// The generator is cloned out (cheap `Arc` clone); the embedding model is
    /// loaded at most once per key, also under concurrent shared-lock readers: a
    /// caller that finds a load in flight waits for it instead of loading again
    /// (single flight; no cache mutex is held while the model loads). Used by the
    /// search-family endpoints so they don't reload the model on every call.
    pub fn get_or_create_generator(
        &self,
        workspace: &Path,
        backend: &EmbeddingBackend,
    ) -> Result<EmbeddingGenerator, String> {
        let root = WorkspaceRoot::open(workspace)
            .map_err(|error| error.to_string())?
            .handle();
        self.get_or_create_generator_root(&root, workspace, backend)
    }

    /// As [`get_or_create_generator`](Self::get_or_create_generator), keyed by the caller's
    /// already-admitted root (the guard's), never by re-opening a path that may name another root now.
    pub fn get_or_create_generator_root(
        &self,
        workspace: &WorkspaceFs,
        label: &Path,
        backend: &EmbeddingBackend,
    ) -> Result<EmbeddingGenerator, String> {
        let workspace_label = std::path::absolute(label).unwrap_or_else(|_| label.to_path_buf());
        let cache_id = format!("profile={};{}", backend.profile.name(), backend.identity());
        let key = SearchRuntimeCacheKey::new(workspace, &workspace_label, cache_id);
        get_or_load(&self.entries, &key, || {
            EmbeddingGenerator::with_backend(backend.clone())
                .map(|embedding_generator| SearchRuntimeCacheEntry {
                    embedding_generator,
                })
                .map_err(|e| e.to_string())
        })
        .map(|entry| entry.embedding_generator)
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/search_cache_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../tests/search_cache_tests.rs"]
mod tests;
