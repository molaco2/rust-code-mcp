//! Bounded stat-validated cache of verified snapshot embedding unit metadata.
//!
//! Tracks which `(NodeId, unit_ordinal)` rows in `embeddings.redb` match the current snapshot's
//! rendered `EmbeddingInput` headers without decoding or retaining `Vec<f32>` payloads. Applies
//! the 2-second "racy git" guard so freshly modified `embeddings.redb` files are never cached or
//! served from stale metadata.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{EmbeddingUnitKind, INPUT_POLICY_VERSION, Node, NodeId, embedder_key};
use rmc_graph_store::{EmbeddingHeader, GraphReadTxn, OpenedSnapshot};
use rmc_workspace_fs::{FileIdentity, FileKind, RootIdentity};

use crate::cache::validate_embedding_inputs;
use crate::input::{EmbeddingInput, EmbeddingRenderContext};

/// Maximum number of `(snapshot, embedder)` entries retained in the process-wide LRU cache.
pub const VALID_UNITS_CACHE_CAPACITY: usize = 4;

/// 2-second "racy git" settlement guard before trusting `embeddings.redb` stat stamps.
pub const RACY_WINDOW_NS: i128 = 2_000_000_000;

/// Above this many requested nodes, live verification uses one header table scan instead of
/// per-unit table opens.
const LIVE_SCAN_THRESHOLD: usize = 64;

/// Compact metadata for one verified cached embedding unit (zero `Vec<f32>` retention).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedUnitMeta {
    pub unit_kind: EmbeddingUnitKind,
    pub unit_ordinal: u16,
    pub split_part: u16,
    pub split_total: u16,
    pub truncated: bool,
    pub input_hash: [u8; 16],
}

impl VerifiedUnitMeta {
    pub(crate) fn from_input(input: &EmbeddingInput) -> Self {
        Self {
            unit_kind: input.unit_kind,
            unit_ordinal: input.unit_ordinal,
            split_part: input.split_part,
            split_total: input.split_total,
            truncated: input.truncated,
            input_hash: input.input_hash,
        }
    }
}

/// Compact metadata for one missing or stale unit (no rendered source text retained).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedMissingUnit {
    pub unit: VerifiedUnitMeta,
    pub input_hash: [u8; 16],
}

/// Live file identity stamp for `embeddings.redb` (or its absence).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmbeddingsFileStamp {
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
    /// Convert a stat result into a cacheable stamp; returns `None` for non-regular files.
    pub fn from_identity_opt(identity: Option<FileIdentity>) -> Option<Self> {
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

/// Cache key binding verified unit headers to one immutable snapshot and embedder configuration.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct VerifiedUnitsCacheKey {
    pub workspace: RootIdentity,
    pub graph_id: String,
    pub fingerprint: String,
    pub embedder_version: String,
    pub input_policy_version: u16,
    pub dim: usize,
    pub max_len: usize,
}

impl VerifiedUnitsCacheKey {
    pub fn for_snapshot(snap: &OpenedSnapshot, backend: &EmbeddingBackend) -> Self {
        Self {
            workspace: snap.workspace().identity(),
            graph_id: snap.graph_id().to_owned(),
            fingerprint: snap.fingerprint().to_owned(),
            embedder_version: backend.identity(),
            input_policy_version: INPUT_POLICY_VERSION,
            dim: backend.dim(),
            max_len: backend.max_len.max(1),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct NodeUnitRange {
    cached_start: u32,
    cached_len: u32,
    missing_start: u32,
    missing_len: u32,
}

/// Compact per-snapshot index of verified cached units and missing unit hashes.
#[derive(Debug, Clone, Default)]
pub struct VerifiedSnapshotUnits {
    by_node: HashMap<NodeId, NodeUnitRange>,
    cached_units: Vec<VerifiedUnitMeta>,
    missing_units: Vec<VerifiedMissingUnit>,
}

impl VerifiedSnapshotUnits {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn cached_units_for(&self, nid: NodeId) -> &[VerifiedUnitMeta] {
        let Some(range) = self.by_node.get(&nid) else {
            return &[];
        };
        let start = range.cached_start as usize;
        let end = start + range.cached_len as usize;
        &self.cached_units[start..end]
    }

    pub fn missing_units_for(&self, nid: NodeId) -> &[VerifiedMissingUnit] {
        let Some(range) = self.by_node.get(&nid) else {
            return &[];
        };
        let start = range.missing_start as usize;
        let end = start + range.missing_len as usize;
        &self.missing_units[start..end]
    }

    pub fn total_requested_for(&self, nid: NodeId) -> usize {
        self.by_node.get(&nid).map_or(0, |range| {
            range.cached_len as usize + range.missing_len as usize
        })
    }

    pub fn node_count(&self) -> usize {
        self.by_node.len()
    }

    fn record_node(
        &mut self,
        nid: NodeId,
        inputs: &[EmbeddingInput],
        mut is_cached: impl FnMut(&EmbeddingInput) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        let cached_start = self.cached_units.len() as u32;
        let missing_start = self.missing_units.len() as u32;
        for input in inputs {
            let meta = VerifiedUnitMeta::from_input(input);
            if is_cached(input)? {
                self.cached_units.push(meta);
            } else {
                self.missing_units.push(VerifiedMissingUnit {
                    unit: meta,
                    input_hash: input.input_hash,
                });
            }
        }
        let cached_len = self.cached_units.len() as u32 - cached_start;
        let missing_len = self.missing_units.len() as u32 - missing_start;
        self.by_node.insert(
            nid,
            NodeUnitRange {
                cached_start,
                cached_len,
                missing_start,
                missing_len,
            },
        );
        Ok(())
    }
}

struct CachedVerifiedUnits {
    key: VerifiedUnitsCacheKey,
    stamp: EmbeddingsFileStamp,
    observed_at_ns: i128,
    units: Arc<VerifiedSnapshotUnits>,
}

/// Bounded LRU cache of [`VerifiedSnapshotUnits`] validated against `embeddings.redb` stat
/// metadata with a 2-second racy-window guard and out-of-lock eviction drops.
pub struct VerifiedUnitsCache {
    capacity: usize,
    entries: Mutex<Vec<CachedVerifiedUnits>>,
}

impl VerifiedUnitsCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    pub fn shared() -> &'static Self {
        static SHARED: OnceLock<VerifiedUnitsCache> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(VALID_UNITS_CACHE_CAPACITY))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<CachedVerifiedUnits>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn get(
        &self,
        key: &VerifiedUnitsCacheKey,
        stamp: EmbeddingsFileStamp,
    ) -> Option<Arc<VerifiedSnapshotUnits>> {
        self.get_at(key, stamp, now_ns())
    }

    pub fn get_at(
        &self,
        key: &VerifiedUnitsCacheKey,
        stamp: EmbeddingsFileStamp,
        now_ns: i128,
    ) -> Option<Arc<VerifiedSnapshotUnits>> {
        if !is_settled_stamp(stamp, now_ns) {
            return None;
        }
        let mut evicted: Option<CachedVerifiedUnits> = None;
        let hit = {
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
                evicted = Some(entries.remove(pos));
                None
            } else {
                let entry = entries.remove(pos);
                let found = Arc::clone(&entry.units);
                entries.insert(0, entry);
                Some(found)
            }
        };
        drop(evicted);
        hit
    }

    pub fn insert_at(
        &self,
        key: VerifiedUnitsCacheKey,
        stamp: EmbeddingsFileStamp,
        units: Arc<VerifiedSnapshotUnits>,
        now_ns: i128,
    ) -> bool {
        let mut evicted = Vec::new();
        let inserted = {
            let mut entries = self.lock();
            let mut idx = 0;
            while idx < entries.len() {
                if entries[idx].key == key {
                    evicted.push(entries.remove(idx));
                } else {
                    idx += 1;
                }
            }
            if !is_settled_stamp(stamp, now_ns) || self.capacity == 0 {
                false
            } else {
                entries.insert(
                    0,
                    CachedVerifiedUnits {
                        key,
                        stamp,
                        observed_at_ns: now_ns,
                        units,
                    },
                );
                while entries.len() > self.capacity {
                    if let Some(removed) = entries.pop() {
                        evicted.push(removed);
                    }
                }
                true
            }
        };
        drop(evicted);
        inserted
    }

    /// Deterministically evict cached entries for `(snap, embedder_version)` after a local write
    /// to `embeddings.redb` without relying solely on filesystem mtime granularity.
    pub fn invalidate_snapshot(&self, snap: &OpenedSnapshot, embedder_version: &str) {
        let workspace = snap.workspace().identity();
        let graph_id = snap.graph_id();
        let fingerprint = snap.fingerprint();
        let mut evicted = Vec::new();
        {
            let mut entries = self.lock();
            let mut idx = 0;
            while idx < entries.len() {
                let key = &entries[idx].key;
                if key.workspace == workspace
                    && key.graph_id == graph_id
                    && key.fingerprint == fingerprint
                    && key.embedder_version == embedder_version
                {
                    evicted.push(entries.remove(idx));
                } else {
                    idx += 1;
                }
            }
        }
        drop(evicted);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// Return the cached or freshly verified [`VerifiedSnapshotUnits`] for a fresh snapshot.
///
/// Call ONLY when the caller has already verified that live workspace sources match
/// `snap.fingerprint()` under a held workspace read lock. Re-checks `embeddings.redb`'s file
/// identity after verification so concurrent embedding writes never poison the cache.
pub fn verified_snapshot_units_cached(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
) -> anyhow::Result<Arc<VerifiedSnapshotUnits>> {
    let key = VerifiedUnitsCacheKey::for_snapshot(snap, backend);
    let stamp_before = EmbeddingsFileStamp::from_identity_opt(snap.embeddings_file_identity()?);
    if let Some(stamp) = stamp_before
        && let Some(hit) = VerifiedUnitsCache::shared().get(&key, stamp)
    {
        return Ok(hit);
    }

    let observed_before_ns = now_ns();
    let units = Arc::new(verify_snapshot_units(snap, backend)?);
    if let Some(before) = stamp_before
        && let Ok(after_id) = snap.embeddings_file_identity()
        && EmbeddingsFileStamp::from_identity_opt(after_id) == Some(before)
    {
        VerifiedUnitsCache::shared().insert_at(key, before, Arc::clone(&units), observed_before_ns);
    }
    Ok(units)
}

/// Verify every snapshot node with `file` and `span` against `embeddings.redb` headers without
/// decoding any `Vec<f32>`, clearing the source buffer after each file.
pub fn verify_snapshot_units(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
) -> anyhow::Result<VerifiedSnapshotUnits> {
    let rtxn = snap.read_txn()?;
    let active_version = backend.identity();
    let active_key = embedder_key(&active_version);
    let active_dim = backend.dim();

    let headers_by_node =
        collect_matching_headers(&rtxn, &active_key, &active_version, active_dim, None)?;

    let mut nodes_by_file: BTreeMap<String, Vec<(NodeId, u32, u32)>> = BTreeMap::new();
    for entry in rtxn.nodes()? {
        let (nid, node) = entry?;
        if let (Some(file), Some((start, end))) = (node.file, node.span) {
            nodes_by_file
                .entry(file)
                .or_default()
                .push((nid, start, end));
        }
    }

    let render_ctx = EmbeddingRenderContext::from_snapshot(snap, backend);
    let mut out = VerifiedSnapshotUnits::empty();

    for (file, nodes) in nodes_by_file {
        for (nid, start, end) in nodes {
            if !render_ctx.has_non_empty_slice(&file, start, end) {
                continue;
            }
            let Some(node) = rtxn.node(nid)? else {
                continue;
            };
            let inputs = render_ctx.embedding_inputs(&rtxn, &node)?;
            if inputs.is_empty() {
                continue;
            }
            validate_embedding_inputs(&node, &inputs)?;
            let stored = headers_by_node.get(&nid).map(Vec::as_slice).unwrap_or(&[]);
            out.record_node(nid, &inputs, |input| {
                Ok(stored.iter().any(|header| header.matches_input(input)))
            })?;
        }
        render_ctx.clear_file_cache();
    }

    Ok(out)
}

/// Live header-only verification for `nids` without reading or populating [`VerifiedUnitsCache`].
///
/// Groups nodes by file and calls `clear_file_cache()` after each file so peak source RAM stays
/// bounded to one file even when snapshot freshness is unverified or `embeddings.redb` is racy.
pub fn verify_nodes_live(
    snap: &OpenedSnapshot,
    nids: &[NodeId],
    backend: &EmbeddingBackend,
) -> anyhow::Result<VerifiedSnapshotUnits> {
    if nids.is_empty() {
        return Ok(VerifiedSnapshotUnits::empty());
    }

    let rtxn = snap.read_txn()?;
    let active_version = backend.identity();
    let active_key = embedder_key(&active_version);
    let active_dim = backend.dim();

    let mut seen: HashSet<NodeId> = HashSet::with_capacity(nids.len());
    let mut nodes_by_file: BTreeMap<String, Vec<(NodeId, Node)>> = BTreeMap::new();
    let mut eligible_ids: HashSet<NodeId> = HashSet::new();
    for &nid in nids {
        if !seen.insert(nid) {
            continue;
        }
        let Some(node) = snap.node_by_id(&rtxn, nid)? else {
            continue;
        };
        let (Some(file), Some(_)) = (node.file.clone(), node.span) else {
            continue;
        };
        eligible_ids.insert(nid);
        nodes_by_file.entry(file).or_default().push((nid, node));
    }

    let headers_by_node = if eligible_ids.len() > LIVE_SCAN_THRESHOLD {
        Some(collect_matching_headers(
            &rtxn,
            &active_key,
            &active_version,
            active_dim,
            Some(&eligible_ids),
        )?)
    } else {
        None
    };

    let render_ctx = EmbeddingRenderContext::from_snapshot(snap, backend);
    let mut out = VerifiedSnapshotUnits::empty();

    for (_file, nodes) in nodes_by_file {
        for (nid, node) in nodes {
            let inputs = render_ctx.embedding_inputs(&rtxn, &node)?;
            if inputs.is_empty() {
                continue;
            }
            validate_embedding_inputs(&node, &inputs)?;
            match headers_by_node.as_ref() {
                Some(by_node) => {
                    let stored = by_node.get(&nid).map(Vec::as_slice).unwrap_or(&[]);
                    out.record_node(nid, &inputs, |input| {
                        Ok(stored.iter().any(|header| header.matches_input(input)))
                    })?;
                }
                None => {
                    out.record_node(nid, &inputs, |input| {
                        header_matches_via_lookup(&rtxn, nid, &active_version, active_dim, input)
                    })?;
                }
            }
        }
        render_ctx.clear_file_cache();
    }

    Ok(out)
}

#[derive(Clone, Copy, Debug)]
struct StoredUnitHeader {
    input_hash: [u8; 16],
    unit_kind: EmbeddingUnitKind,
    unit_ordinal: u16,
    split_part: u16,
    split_total: u16,
    truncated: bool,
}

impl StoredUnitHeader {
    fn from_header(header: &EmbeddingHeader) -> Self {
        Self {
            input_hash: header.input_hash,
            unit_kind: header.unit_kind,
            unit_ordinal: header.unit_ordinal,
            split_part: header.split_part,
            split_total: header.split_total,
            truncated: header.truncated,
        }
    }

    fn matches_input(&self, input: &EmbeddingInput) -> bool {
        self.input_hash == input.input_hash
            && self.unit_kind == input.unit_kind
            && self.unit_ordinal == input.unit_ordinal
            && self.split_part == input.split_part
            && self.split_total == input.split_total
            && self.truncated == input.truncated
            && self.split_total != 0
    }
}

fn collect_matching_headers(
    rtxn: &GraphReadTxn<'_>,
    active_key: &[u8; 16],
    active_version: &str,
    active_dim: usize,
    filter: Option<&HashSet<NodeId>>,
) -> anyhow::Result<HashMap<NodeId, Vec<StoredUnitHeader>>> {
    let mut by_node: HashMap<NodeId, Vec<StoredUnitHeader>> = HashMap::new();
    for entry in rtxn.embedding_headers()? {
        let (identity, header) = entry?;
        if let Some(allowed) = filter
            && !allowed.contains(&identity.node_id)
        {
            continue;
        }
        if identity.embedder_key != *active_key
            || header.embedder_version != active_version
            || header.input_policy_version != INPUT_POLICY_VERSION
            || header.unit_ordinal != identity.unit_ordinal
            || header.split_total == 0
            || header.vector_len != active_dim
        {
            continue;
        }
        by_node
            .entry(identity.node_id)
            .or_default()
            .push(StoredUnitHeader::from_header(&header));
    }
    Ok(by_node)
}

fn header_matches_via_lookup(
    rtxn: &GraphReadTxn<'_>,
    nid: NodeId,
    active_version: &str,
    active_dim: usize,
    input: &EmbeddingInput,
) -> anyhow::Result<bool> {
    let Some(header) = rtxn.embedding_header(nid, active_version, input.unit_ordinal)? else {
        return Ok(false);
    };
    Ok(header.embedder_version == active_version
        && header.input_policy_version == INPUT_POLICY_VERSION
        && header.unit_ordinal == input.unit_ordinal
        && header.split_total != 0
        && header.vector_len == active_dim
        && StoredUnitHeader::from_header(&header).matches_input(input))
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
#[path = "../tests/verified_cache-tests.rs"]
mod tests;
