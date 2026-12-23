//! Exact KNN over graph item embeddings.
//!
//! Phase 0 intentionally keeps retrieval as a brute-force cosine scan because
//! the LanceDB path it replaces was already an exact scan. If workspace scale
//! makes this path hot, the planned successor is a snapshot-resident ANN layer
//! such as `hannoy`, preserving graph-local vector ownership and score-scale
//! calibration.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rayon::prelude::*;
use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_graph_model::{EmbeddingUnitKind, ItemKind, Node, NodeId, NodeKind};
use rmc_graph_roles::{CodeRole, ExcludedByRole, RoleFilter, RoleMap};
use rmc_graph_store::OpenedSnapshot;
use thiserror::Error;

use crate::cache::{
    PreparedEmbeddings, carry_over_missing_units, embed_prepared_embeddings,
    read_verified_embedding, render_pending_embeddings_for_missing, write_embedding_cache,
};
use crate::math::cosine;
use crate::semantic::{SimilaritySeedEnumeration, enumerate_similarity_seeds};
use crate::verified_cache::{
    VerifiedMissingUnit, VerifiedSnapshotUnits, VerifiedUnitMeta, verified_snapshot_units_cached,
    verify_nodes_live,
};

/// Candidate nodes scored per Rayon chunk during streaming kNN. Each chunk holds one short read
/// transaction and decodes at most one `Vec<f32>` at a time before dropping it.
const STREAM_SCORE_CHUNK_SIZE: usize = 256;

#[derive(Debug, Clone)]
pub struct NodeHit {
    pub node_id: NodeId,
    pub qualified_name: String,
    pub item_kind: Option<ItemKind>,
    pub file: String,
    pub span: (u32, u32),
    pub score: f32,
    /// The role of the hit (`Production`, `Test`, ...). The hit is the representative copy of
    /// its item.
    pub role: CodeRole,
}

#[derive(Debug, Clone, Copy)]
pub enum MissingPolicy {
    CachedOnly,
    Auto { max_missing: usize },
    ComputeAll,
}

#[derive(Debug)]
pub struct KnnOptions {
    pub top_k: usize,
    pub missing_policy: MissingPolicy,
    pub exclude: Vec<NodeId>,
    pub crate_filter: Option<String>,
    pub kind_filter: Option<Vec<ItemKind>>,
    /// The roles that may be candidates. `RoleFilter::PRODUCTION` admits production and
    /// unknown items only.
    pub roles: RoleFilter,
    /// True only when the caller has already verified that live workspace sources match
    /// `snap.fingerprint()` under a held workspace read lock.
    ///
    /// Fail-closed: when `false`, cached valid-unit verification is bypassed and source inputs
    /// are always re-hashed live while streaming.
    pub snapshot_fresh: bool,
}

#[derive(Debug)]
pub struct KnnStats {
    pub total_candidates: usize,
    pub cached_candidates: usize,
    pub missing_candidates: usize,
    pub embedded_candidates: usize,
    /// Distinct candidate items (`NodeId`s) that had at least one cached/computed vector and
    /// entered scoring (never double-counts multi-unit callables).
    pub scored_items: usize,
    pub gated_to_cached_only: bool,
    /// Items of the request scope that `KnnOptions::roles` removed, by role.
    pub excluded_by_role: ExcludedByRole,
    /// Candidate items whose role is `Unknown`. They stay candidates.
    pub unknown_role_items: usize,
    /// Where the query vector of a text search came from (knn-eval step 0).
    pub query_vector: QueryVectorSource,
}

/// Where the query vector of a text search came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueryVectorSource {
    /// No query vector was needed: an anchor search, a scope count, or no candidate row.
    #[default]
    NotNeeded,
    /// The embedder made it: one provider request for a metered profile.
    Embedded,
    /// A [`QueryVectorCache`] had it: no provider request.
    Cached,
}

impl QueryVectorSource {
    /// The response label of `summary.mode_metadata.query_vector`, or `None` when no vector was
    /// needed.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::NotNeeded => None,
            Self::Embedded => Some("embedded"),
            Self::Cached => Some("cached"),
        }
    }
}

/// A store of query vectors, keyed by the embedder identity and the exact query text.
///
/// The identity (`EmbeddingBackend::identity`) names the runtime, the model, the dimension and
/// the input types, so a vector of another model or profile never answers. A store is
/// best-effort: a failed load is a miss, and a failed store is dropped.
pub trait QueryVectorCache: Send + Sync {
    /// The cached vector of `query` for `embedder_identity`, if any.
    fn load(&self, embedder_identity: &str, query: &str) -> Option<Vec<f32>>;
    /// Remember the vector of `query` for `embedder_identity`.
    fn store(&self, embedder_identity: &str, query: &str, vector: &[f32]);
}

/// Validate that a query vector matches `backend.dim()` and contains strictly finite values.
pub fn validate_query_vector(backend: &EmbeddingBackend, vector: &[f32]) -> Result<(), KnnError> {
    let expected = backend.dim();
    if vector.len() != expected {
        return Err(KnnError::InvalidQueryEmbeddingDimension {
            expected,
            actual: vector.len(),
        });
    }
    if !vector.iter().all(|value| value.is_finite()) {
        return Err(KnnError::NonFiniteQueryEmbedding);
    }
    Ok(())
}

/// Validate `vector` for `backend` and store it in `query_cache` only when valid.
pub(crate) fn validate_and_cache_query_vector(
    backend: &EmbeddingBackend,
    query: &str,
    vector: Vec<f32>,
    query_cache: Option<&dyn QueryVectorCache>,
) -> Result<Vec<f32>, KnnError> {
    validate_query_vector(backend, &vector)?;
    if let Some(cache) = query_cache {
        cache.store(&backend.identity(), query, &vector);
    }
    Ok(vector)
}

/// Load a cached query vector for `(backend, query)` when it matches `backend.dim()` and
/// contains strictly finite components.
pub fn load_cached_query_vector(
    backend: &EmbeddingBackend,
    query: &str,
    query_cache: &dyn QueryVectorCache,
) -> Option<Vec<f32>> {
    let vector = query_cache.load(&backend.identity(), query)?;
    validate_query_vector(backend, &vector).ok()?;
    Some(vector)
}

/// Request-scoped in-memory read/write-through wrapper around any [`QueryVectorCache`].
///
/// Ensures a query vector loaded or embedded in one phase (such as `build_codemap`'s KNN leg)
/// stays available in memory for downstream phases (such as [`crate::reranker::EngineReranker`])
/// with zero duplicate disk reads and zero duplicate provider calls even if best-effort backing
/// persistence drops a write.
pub struct MemoizedQueryVectorCache<C> {
    inner: C,
    entries: std::sync::Mutex<HashMap<(String, String), Vec<f32>>>,
}

impl<C> MemoizedQueryVectorCache<C> {
    pub fn new(inner: C) -> Self {
        Self {
            inner,
            entries: std::sync::Mutex::new(HashMap::new()),
        }
    }
}

impl<C: QueryVectorCache> QueryVectorCache for MemoizedQueryVectorCache<C> {
    fn load(&self, embedder_identity: &str, query: &str) -> Option<Vec<f32>> {
        let key = (embedder_identity.to_owned(), query.to_owned());
        if let Ok(guard) = self.entries.lock()
            && let Some(vector) = guard.get(&key)
        {
            return Some(vector.clone());
        }
        let vector = self.inner.load(embedder_identity, query)?;
        if let Ok(mut guard) = self.entries.lock() {
            guard.insert(key, vector.clone());
        }
        Some(vector)
    }

    fn store(&self, embedder_identity: &str, query: &str, vector: &[f32]) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.insert(
                (embedder_identity.to_owned(), query.to_owned()),
                vector.to_vec(),
            );
        }
        self.inner.store(embedder_identity, query, vector);
    }
}

#[derive(Debug)]
pub struct KnnOutput {
    pub hits: Vec<NodeHit>,
    pub stats: KnnStats,
}

#[derive(Debug, Error)]
pub enum KnnError {
    #[error("failed to resolve crate filter `{name}`: {source}")]
    CrateFilterLookup {
        name: String,
        #[source]
        source: anyhow::Error,
    },
    #[error("`{name}` is a {kind:?}, expected a crate node or a root module")]
    InvalidCrateFilterKind { name: String, kind: NodeKind },
    #[error("`{name}` resolves to a Module with no crate_id")]
    ModuleMissingCrateId { name: String },
    #[error("unknown crate filter `{0}`")]
    UnknownCrateFilter(String),
    #[error("failed to enumerate similarity seeds: {source}")]
    CandidateEnumeration {
        #[source]
        source: anyhow::Error,
    },
    #[error("embedding cache prep failed: {source}")]
    CachePrep {
        #[source]
        source: anyhow::Error,
    },
    #[error("embedding cache write failed: {source}")]
    CacheWrite {
        #[source]
        source: anyhow::Error,
    },
    #[error("embedding generator required for {operation}")]
    EmbeddingGeneratorRequired { operation: &'static str },
    #[error(
        "embedding generator mismatch for {operation}: cache backend `{backend_identity}`, generator `{generator_identity}`"
    )]
    EmbeddingGeneratorMismatch {
        operation: &'static str,
        backend_identity: String,
        generator_identity: String,
    },
    #[error("failed to embed missing documents: {source}")]
    DocumentEmbedding {
        #[source]
        source: anyhow::Error,
    },
    #[error("failed to embed query: {source}")]
    QueryEmbedding {
        #[source]
        source: rmc_engine_embeddings::EmbeddingError,
    },
    #[error("query embedding returned no vector")]
    EmptyQueryEmbedding,
    #[error("invalid query embedding: expected dimension {expected}, got {actual}")]
    InvalidQueryEmbeddingDimension { expected: usize, actual: usize },
    #[error("invalid query embedding: vector contains non-finite values")]
    NonFiniteQueryEmbedding,
    #[error(
        "seed embedding unavailable for {seed:?}; it may be uncached, filtered out, missing file/span metadata, or unembeddable"
    )]
    SeedEmbeddingMissing { seed: NodeId },
    #[error("seed node {seed:?} not found in snapshot for self-qname exclusion")]
    SeedNodeMissing { seed: NodeId },
    #[error("self-qname exclusion failed for seed {seed:?}: {source}")]
    SelfQnameFilter {
        seed: NodeId,
        #[source]
        source: anyhow::Error,
    },
    #[error("scoring failed: {0}")]
    ScoringJoin(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScoringUnitKey {
    unit_ordinal: u16,
    unit_kind: EmbeddingUnitKind,
    split_part: u16,
    split_total: u16,
    truncated: bool,
}

impl ScoringUnitKey {
    fn from_verified(unit: VerifiedUnitMeta) -> Self {
        Self {
            unit_ordinal: unit.unit_ordinal,
            unit_kind: unit.unit_kind,
            split_part: unit.split_part,
            split_total: unit.split_total,
            truncated: unit.truncated,
        }
    }

    #[cfg(test)]
    fn from_resolved(unit: &crate::cache::ResolvedEmbedding) -> Self {
        Self {
            unit_ordinal: unit.unit_ordinal,
            unit_kind: unit.unit_kind,
            split_part: unit.split_part,
            split_total: unit.split_total,
            truncated: unit.truncated,
        }
    }
}

/// Borrowed candidate unit view used by materialized scoring helpers without cloning `Vec<f32>`
/// vectors or metadata strings.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct CandidateForScoring<'a> {
    node_id: NodeId,
    qualified_name: &'a str,
    item_kind: Option<ItemKind>,
    file: &'a str,
    span: (u32, u32),
    unit_key: ScoringUnitKey,
    vector: &'a [f32],
    role: CodeRole,
}

#[derive(Debug, Clone, Copy)]
struct ScoredNode {
    score: f32,
    node_id: NodeId,
    seed_index: usize,
    unit_key: ScoringUnitKey,
}

#[derive(Debug, Clone, Copy)]
struct NodeQueryScores {
    node_id: NodeId,
    seed_index: usize,
    best_body: Option<(f32, ScoringUnitKey)>,
    best_other: Option<(f32, ScoringUnitKey)>,
}

/// Compact verified-unit index for streaming kNN (zero `Vec<f32>` retention).
#[derive(Debug, Clone)]
enum VerifiedUnitSource {
    Snapshot(Arc<VerifiedSnapshotUnits>),
    WithOverlay {
        base: Arc<VerifiedSnapshotUnits>,
        extra: HashMap<NodeId, Vec<VerifiedUnitMeta>>,
    },
}

impl VerifiedUnitSource {
    fn has_any_units(&self, nid: NodeId) -> bool {
        match self {
            Self::Snapshot(base) => !base.cached_units_for(nid).is_empty(),
            Self::WithOverlay { base, extra } => {
                !base.cached_units_for(nid).is_empty()
                    || extra.get(&nid).is_some_and(|units| !units.is_empty())
            }
        }
    }

    fn collect_units_into(&self, nid: NodeId, out: &mut Vec<VerifiedUnitMeta>) {
        out.clear();
        match self {
            Self::Snapshot(base) => out.extend_from_slice(base.cached_units_for(nid)),
            Self::WithOverlay { base, extra } => {
                out.extend_from_slice(base.cached_units_for(nid));
                if let Some(added) = extra.get(&nid) {
                    out.extend_from_slice(added);
                }
            }
        }
    }

    fn collect_code_similarity_units_into(&self, nid: NodeId, out: &mut Vec<VerifiedUnitMeta>) {
        self.collect_units_into(nid, out);
        let has_body = out.iter().any(|unit| {
            matches!(
                unit.unit_kind,
                EmbeddingUnitKind::Body | EmbeddingUnitKind::SplitBody
            )
        });
        if has_body {
            out.retain(|unit| {
                matches!(
                    unit.unit_kind,
                    EmbeddingUnitKind::Body | EmbeddingUnitKind::SplitBody
                )
            });
        }
    }
}

struct ResolvedStreamingPlan {
    units: VerifiedUnitSource,
    total_candidates: usize,
    cached_candidates: usize,
    missing_candidates: usize,
    embedded_candidates: usize,
    gated_to_cached_only: bool,
}

pub async fn semantic_search(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    generator: Option<&EmbeddingGenerator>,
    query: &str,
    opts: &KnnOptions,
) -> Result<KnnOutput, KnnError> {
    semantic_search_cached(snap, backend, generator, query, opts, None).await
}

/// [`semantic_search`] with a query-vector cache: a cached vector of the same embedder and the
/// same text answers with no provider request, and with no generator needed.
pub async fn semantic_search_cached(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    generator: Option<&EmbeddingGenerator>,
    query: &str,
    opts: &KnnOptions,
    query_cache: Option<&dyn QueryVectorCache>,
) -> Result<KnnOutput, KnnError> {
    let exclude: HashSet<NodeId> = opts.exclude.iter().copied().collect();
    let SimilaritySeedEnumeration {
        seeds,
        roles,
        excluded_by_role,
        unknown_role_items,
        ..
    } = collect_candidates(snap, opts, &exclude)?;
    let seed_ids: Vec<NodeId> = seeds.iter().map(|(id, _)| *id).collect();

    let plan = resolve_streaming_embedding_plan(
        snap,
        &seed_ids,
        backend,
        generator,
        &opts.missing_policy,
        opts.snapshot_fresh,
    )
    .await?;
    let scored_items = seeds
        .iter()
        .filter(|(id, _)| plan.units.has_any_units(*id))
        .count();

    let (hits, query_vector) = if opts.top_k == 0 || scored_items == 0 {
        (Vec::new(), QueryVectorSource::NotNeeded)
    } else {
        let (query_embedding, source) =
            query_vector_for(backend, generator, query, query_cache).await?;
        let hits = score_streaming_for_query(
            snap.clone(),
            backend.identity(),
            backend.dim(),
            query_embedding,
            opts.top_k,
            seeds,
            roles,
            plan.units,
        )
        .await?;
        (hits, source)
    };

    Ok(KnnOutput {
        hits,
        stats: KnnStats {
            total_candidates: plan.total_candidates,
            cached_candidates: plan.cached_candidates,
            missing_candidates: plan.missing_candidates,
            embedded_candidates: plan.embedded_candidates,
            scored_items,
            gated_to_cached_only: plan.gated_to_cached_only,
            excluded_by_role,
            unknown_role_items,
            query_vector,
        },
    })
}

/// The query vector of `query`: from `query_cache` when it holds a vector of this embedder with
/// the backend's dimension, else from the generator (then remembered in the cache).
async fn query_vector_for(
    backend: &EmbeddingBackend,
    generator: Option<&EmbeddingGenerator>,
    query: &str,
    query_cache: Option<&dyn QueryVectorCache>,
) -> Result<(Vec<f32>, QueryVectorSource), KnnError> {
    if let Some(cache) = query_cache
        && let Some(vector) = load_cached_query_vector(backend, query, cache)
    {
        return Ok((vector, QueryVectorSource::Cached));
    }
    let generator = require_matching_embedding_generator(backend, generator, "query embedding")?;
    let vector = embed_query_vector(generator, query).await?;
    let vector = validate_and_cache_query_vector(backend, query, vector, query_cache)?;
    Ok((vector, QueryVectorSource::Embedded))
}

pub async fn similar_to_node(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    generator: Option<&EmbeddingGenerator>,
    seed: NodeId,
    opts: &KnnOptions,
) -> Result<KnnOutput, KnnError> {
    let mut exclude: HashSet<NodeId> = opts.exclude.iter().copied().collect();
    exclude.insert(seed);
    // The seed item itself is no neighbour, in any of its compilation copies.
    let role_map =
        RoleMap::for_snapshot(snap).map_err(|source| KnnError::CandidateEnumeration { source })?;
    exclude.insert(role_map.representative(seed));

    let SimilaritySeedEnumeration {
        mut seeds,
        roles,
        excluded_by_role,
        unknown_role_items,
        ..
    } = collect_candidates(snap, opts, &exclude)?;
    // M-071: also drop multi-instance self (same qname, different NodeId).
    exclude_self_qname_candidates(snap, seed, &mut seeds)?;
    let mut seed_ids: Vec<NodeId> = seeds.iter().map(|(id, _)| *id).collect();
    if !seed_ids.contains(&seed) {
        seed_ids.push(seed);
    }

    let plan = resolve_streaming_embedding_plan(
        snap,
        &seed_ids,
        backend,
        generator,
        &opts.missing_policy,
        opts.snapshot_fresh,
    )
    .await?;

    if !plan.units.has_any_units(seed) {
        return Err(KnnError::SeedEmbeddingMissing { seed });
    }

    let scored_items = seeds
        .iter()
        .filter(|(id, _)| plan.units.has_any_units(*id))
        .count();
    let hits = if opts.top_k == 0 || scored_items == 0 {
        Vec::new()
    } else {
        let active_version = backend.identity();
        let active_dim = backend.dim();
        let query_vectors =
            load_seed_query_vectors(snap, &active_version, active_dim, seed, &plan.units)?;
        if query_vectors.is_empty() {
            return Err(KnnError::SeedEmbeddingMissing { seed });
        }
        score_streaming_against_query_vectors(
            snap.clone(),
            active_version,
            active_dim,
            query_vectors,
            opts.top_k,
            seeds,
            roles,
            plan.units,
        )
        .await?
    };

    Ok(KnnOutput {
        hits,
        stats: KnnStats {
            total_candidates: plan.total_candidates,
            cached_candidates: plan.cached_candidates,
            missing_candidates: plan.missing_candidates,
            embedded_candidates: plan.embedded_candidates,
            scored_items,
            gated_to_cached_only: plan.gated_to_cached_only,
            excluded_by_role,
            unknown_role_items,
            // An anchor search uses the anchor's stored vector: no query text is embedded.
            query_vector: QueryVectorSource::NotNeeded,
        },
    })
}

fn load_seed_query_vectors(
    snap: &OpenedSnapshot,
    active_version: &str,
    active_dim: usize,
    seed: NodeId,
    units: &VerifiedUnitSource,
) -> Result<Vec<Vec<f32>>, KnnError> {
    let mut seed_units = Vec::new();
    units.collect_code_similarity_units_into(seed, &mut seed_units);
    let rtxn = snap
        .read_txn()
        .map_err(|source| KnnError::CachePrep { source })?;
    let mut query_vectors = Vec::with_capacity(seed_units.len());
    for unit in seed_units {
        if let Some(record) = read_verified_embedding(&rtxn, seed, active_version, active_dim, unit)
            .map_err(|source| KnnError::CachePrep { source })?
        {
            query_vectors.push(record.vector);
        }
    }
    Ok(query_vectors)
}

async fn resolve_streaming_embedding_plan(
    snap: &OpenedSnapshot,
    nids: &[NodeId],
    backend: &EmbeddingBackend,
    generator: Option<&EmbeddingGenerator>,
    policy: &MissingPolicy,
    snapshot_fresh: bool,
) -> Result<ResolvedStreamingPlan, KnnError> {
    if nids.is_empty() {
        return Ok(ResolvedStreamingPlan {
            units: VerifiedUnitSource::Snapshot(Arc::new(VerifiedSnapshotUnits::empty())),
            total_candidates: 0,
            cached_candidates: 0,
            missing_candidates: 0,
            embedded_candidates: 0,
            gated_to_cached_only: false,
        });
    }

    let base = if snapshot_fresh {
        verified_snapshot_units_cached(snap, backend)
            .map_err(|source| KnnError::CachePrep { source })?
    } else {
        Arc::new(
            verify_nodes_live(snap, nids, backend)
                .map_err(|source| KnnError::CachePrep { source })?,
        )
    };

    let mut seen: HashSet<NodeId> = HashSet::with_capacity(nids.len());
    let mut total_candidates = 0usize;
    let mut cached_candidates = 0usize;
    let mut missing_units: Vec<(NodeId, VerifiedMissingUnit)> = Vec::new();
    for &nid in nids {
        if !seen.insert(nid) {
            continue;
        }
        total_candidates += base.total_requested_for(nid);
        cached_candidates += base.cached_units_for(nid).len();
        for &missing in base.missing_units_for(nid) {
            missing_units.push((nid, missing));
        }
    }

    let active_version = backend.identity();
    let active_dim = backend.dim();
    let mut extra: HashMap<NodeId, Vec<VerifiedUnitMeta>> = HashMap::new();
    let remaining_missing = if missing_units.is_empty() {
        missing_units
    } else {
        let carried = carry_over_missing_units(snap, &active_version, active_dim, &missing_units)
            .map_err(|source| KnnError::CachePrep { source })?;
        cached_candidates += carried.carried_over;
        for (nid, carried_units) in carried.carried_by_node {
            extra.entry(nid).or_default().extend(carried_units);
        }
        carried.remaining_missing
    };
    let missing_candidates = remaining_missing.len();

    let mut embedded_candidates = 0usize;
    let mut gated_to_cached_only = false;
    let compute = match policy {
        MissingPolicy::CachedOnly => false,
        MissingPolicy::ComputeAll => true,
        MissingPolicy::Auto { max_missing } => {
            if missing_candidates > *max_missing {
                gated_to_cached_only = true;
                false
            } else {
                true
            }
        }
    };

    if compute && !remaining_missing.is_empty() {
        let generator = require_embedding_generator(generator, "missing embedding computation")?;
        let pending = render_pending_embeddings_for_missing(snap, backend, &remaining_missing)
            .map_err(|source| KnnError::CachePrep { source })?;
        if !pending.is_empty() {
            let prepared = PreparedEmbeddings {
                resolved: HashMap::new(),
                pending,
                embedder_version: active_version,
                total_requested: 0,
                missing_count: 0,
                carried_over: 0,
            };
            let resolved_batch = embed_prepared_embeddings(prepared, generator)
                .await
                .map_err(|source| KnnError::DocumentEmbedding { source })?;
            embedded_candidates = resolved_batch.writes.len();
            write_embedding_cache(
                snap,
                &resolved_batch.embedder_version,
                &resolved_batch.writes,
            )
            .map_err(|source| KnnError::CacheWrite { source })?;
            for write in &resolved_batch.writes {
                extra.entry(write.nid).or_default().push(VerifiedUnitMeta {
                    unit_kind: write.unit_kind,
                    unit_ordinal: write.unit_ordinal,
                    split_part: write.split_part,
                    split_total: write.split_total,
                    truncated: write.truncated,
                    input_hash: write.input_hash,
                });
            }
        }
    }

    let units = if extra.is_empty() {
        VerifiedUnitSource::Snapshot(base)
    } else {
        VerifiedUnitSource::WithOverlay { base, extra }
    };

    Ok(ResolvedStreamingPlan {
        units,
        total_candidates,
        cached_candidates,
        missing_candidates,
        embedded_candidates,
        gated_to_cached_only,
    })
}

#[cfg(test)]
async fn resolve_embeddings(
    snap: &OpenedSnapshot,
    prepared: PreparedEmbeddings,
    generator: Option<&EmbeddingGenerator>,
    policy: &MissingPolicy,
) -> Result<
    (
        HashMap<NodeId, Vec<crate::cache::ResolvedEmbedding>>,
        usize,
        bool,
    ),
    KnnError,
> {
    let mut embedded_candidates = 0usize;
    let mut gated_to_cached_only = false;

    let compute = match policy {
        MissingPolicy::CachedOnly => false,
        MissingPolicy::ComputeAll => true,
        MissingPolicy::Auto { max_missing } => {
            if prepared.missing_count > *max_missing {
                gated_to_cached_only = true;
                false
            } else {
                true
            }
        }
    };

    if !compute || prepared.pending.is_empty() {
        return Ok((prepared.resolved, embedded_candidates, gated_to_cached_only));
    }

    let generator = require_embedding_generator(generator, "missing embedding computation")?;
    let resolved_batch = embed_prepared_embeddings(prepared, generator)
        .await
        .map_err(|source| KnnError::DocumentEmbedding { source })?;
    embedded_candidates = resolved_batch.writes.len();
    write_embedding_cache(
        snap,
        &resolved_batch.embedder_version,
        &resolved_batch.writes,
    )
    .map_err(|source| KnnError::CacheWrite { source })?;

    Ok((
        resolved_batch.embeddings,
        embedded_candidates,
        gated_to_cached_only,
    ))
}

#[cfg(test)]
fn collect_seed_nodes(
    snap: &OpenedSnapshot,
    opts: &KnnOptions,
    exclude: &HashSet<NodeId>,
) -> Result<Vec<(NodeId, Node)>, KnnError> {
    Ok(collect_candidates(snap, opts, exclude)?.seeds)
}

/// The KNN candidates: one node for each item that `opts.roles` admits (see
/// `enumerate_similarity_seeds`), narrowed by the crate, kind, and exclude filters.
/// The role counts of the scope of a KNN request, with no embedding work: the same counts that
/// [`semantic_search`] reports in [`KnnStats`] for the same options. A request whose KNN leg does
/// not run (BM25 only, or an exact-literal scan) reports these counts, so every search-type tool
/// gives the same numbers for the same scope and flags.
pub fn knn_scope_role_counts(
    snap: &OpenedSnapshot,
    opts: &KnnOptions,
) -> Result<(ExcludedByRole, usize), KnnError> {
    let counts = knn_scope_counts(snap, opts)?;
    Ok((counts.excluded_by_role, counts.unknown_role_items))
}

/// The candidates of a KNN scope after the role filter, with no embedding work: what a scan of
/// that scope reads (`items`), and the role counts of [`knn_scope_role_counts`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KnnScopeCounts {
    pub items: usize,
    pub excluded_by_role: ExcludedByRole,
    pub unknown_role_items: usize,
}

pub fn knn_scope_counts(
    snap: &OpenedSnapshot,
    opts: &KnnOptions,
) -> Result<KnnScopeCounts, KnnError> {
    let exclude: HashSet<NodeId> = opts.exclude.iter().copied().collect();
    let candidates = collect_candidates(snap, opts, &exclude)?;
    Ok(KnnScopeCounts {
        items: candidates.seeds.len(),
        excluded_by_role: candidates.excluded_by_role,
        unknown_role_items: candidates.unknown_role_items,
    })
}

fn collect_candidates(
    snap: &OpenedSnapshot,
    opts: &KnnOptions,
    exclude: &HashSet<NodeId>,
) -> Result<SimilaritySeedEnumeration, KnnError> {
    let crate_id_filter = resolve_crate_filter(snap, opts.crate_filter.as_deref())?;
    let mut candidates = enumerate_similarity_seeds(snap, crate_id_filter, None, opts.roles)
        .map_err(|source| KnnError::CandidateEnumeration { source })?;

    if let Some(kind_filter) = kind_filter_set(opts.kind_filter.as_deref()) {
        candidates.seeds.retain(|(_, node)| {
            node.item_kind
                .map_or(false, |kind| kind_filter.contains(&kind))
        });
    }
    candidates.seeds.retain(|(id, _)| !exclude.contains(id));
    Ok(candidates)
}

/// Drop neighbor candidates that share the seed's qualified_name (M-071).
///
/// Fail-closed: snapshot read / seed-node lookup errors propagate so self/dup
/// exclusion is never silently skipped.
fn exclude_self_qname_candidates(
    snap: &OpenedSnapshot,
    seed: NodeId,
    seeds: &mut Vec<(NodeId, Node)>,
) -> Result<(), KnnError> {
    let rtxn = snap
        .read_txn()
        .map_err(|source| KnnError::SelfQnameFilter { seed, source })?;
    let seed_qn = snap
        .node_by_id(&rtxn, seed)
        .map_err(|source| KnnError::SelfQnameFilter { seed, source })?
        .ok_or(KnnError::SeedNodeMissing { seed })?
        .qualified_name;
    seeds.retain(|(_, node)| node.qualified_name != seed_qn);
    Ok(())
}

/// Select the embedding units to compare for code-to-code similarity (`similar_to`, `cluster`).
///
/// Callables carry both body unit(s) (`Body` / `SplitBody`) and a body-free summary unit
/// (`Signature`). Code-to-code comparison keeps only the body unit(s) when present so two
/// unrelated functions with similar boilerplate signatures do not match at high cosine similarity.
/// Non-callables (structs, enums, consts, modules) have no body units and keep all their units.
#[cfg(test)]
pub(crate) fn code_similarity_units(
    units: &[crate::cache::ResolvedEmbedding],
) -> Vec<&crate::cache::ResolvedEmbedding> {
    let has_body = units.iter().any(|unit| {
        matches!(
            unit.unit_kind,
            EmbeddingUnitKind::Body | EmbeddingUnitKind::SplitBody
        )
    });
    if has_body {
        units
            .iter()
            .filter(|unit| {
                matches!(
                    unit.unit_kind,
                    EmbeddingUnitKind::Body | EmbeddingUnitKind::SplitBody
                )
            })
            .collect()
    } else {
        units.iter().collect()
    }
}

/// Owned selection of code-to-code similarity units so callers moving resolved embeddings avoid
/// cloning every `Vec<f32>` vector a second time.
pub(crate) fn into_code_similarity_units(
    units: Vec<crate::cache::ResolvedEmbedding>,
) -> Vec<crate::cache::ResolvedEmbedding> {
    let has_body = units.iter().any(|unit| {
        matches!(
            unit.unit_kind,
            EmbeddingUnitKind::Body | EmbeddingUnitKind::SplitBody
        )
    });
    if has_body {
        units
            .into_iter()
            .filter(|unit| {
                matches!(
                    unit.unit_kind,
                    EmbeddingUnitKind::Body | EmbeddingUnitKind::SplitBody
                )
            })
            .collect()
    } else {
        units
    }
}

#[cfg(test)]
fn make_scoring_rows<'a>(
    seeds: &'a [(NodeId, Node)],
    embeddings: &'a HashMap<NodeId, Vec<crate::cache::ResolvedEmbedding>>,
    roles: &HashMap<NodeId, CodeRole>,
    code_similarity_only: bool,
) -> (Vec<CandidateForScoring<'a>>, usize) {
    let mut rows = Vec::new();
    let mut scored_items = 0usize;
    for (id, node) in seeds {
        let Some(units) = embeddings.get(id) else {
            continue;
        };
        if units.is_empty() {
            continue;
        }
        scored_items += 1;
        let role = roles.get(id).copied().unwrap_or(CodeRole::Unknown);
        let qualified_name = node.qualified_name.as_str();
        let item_kind = node.item_kind;
        let file = node.file.as_deref().unwrap_or("");
        let span = node.span.unwrap_or((0, 0));

        let selected: Vec<&crate::cache::ResolvedEmbedding> = if code_similarity_only {
            code_similarity_units(units)
        } else {
            units.iter().collect()
        };
        for embedding in selected {
            rows.push(CandidateForScoring {
                node_id: *id,
                qualified_name,
                item_kind,
                file,
                span,
                unit_key: ScoringUnitKey::from_resolved(embedding),
                vector: embedding.vector.as_slice(),
                role,
            });
        }
    }

    (rows, scored_items)
}

const QUERY_BODY_WEIGHT: f32 = 0.50;
const QUERY_SUMMARY_WEIGHT: f32 = 0.50;
/// Minimum number of dual-unit callables required to estimate per-query `(mean, std)` for
/// aligning callable summary cosines onto the callable body cosine scale.
const MIN_ALIGNMENT_SAMPLES: usize = 8;
const MIN_ALIGNMENT_STD: f64 = 1e-6;

#[derive(Debug, Clone, Copy)]
struct SummaryScaleAlignment {
    mean_body: f64,
    std_body: f64,
    mean_summary: f64,
    std_summary: f64,
}

impl SummaryScaleAlignment {
    /// Estimate the linear z-score map that aligns callable summary cosines onto the callable
    /// body cosine distribution for a single query.
    ///
    /// Code embedding models routinely score shorter summary texts with a different mean and
    /// narrower variance than full function bodies. Aligning the summary distribution onto the
    /// body distribution (zero magic constants, per-query) lets the 50/50 blend preserve the
    /// natural body cosine scale while giving summary and body equal ranking influence.
    fn fit(pairs: &[(f32, f32)]) -> Option<Self> {
        if pairs.len() < MIN_ALIGNMENT_SAMPLES {
            return None;
        }
        let n = pairs.len() as f64;
        let mut sum_body = 0.0f64;
        let mut sum_summary = 0.0f64;
        for &(body, summary) in pairs {
            sum_body += f64::from(body);
            sum_summary += f64::from(summary);
        }
        let mean_body = sum_body / n;
        let mean_summary = sum_summary / n;

        let mut var_body = 0.0f64;
        let mut var_summary = 0.0f64;
        for &(body, summary) in pairs {
            let db = f64::from(body) - mean_body;
            let ds = f64::from(summary) - mean_summary;
            var_body += db * db;
            var_summary += ds * ds;
        }
        let std_body = (var_body / n).sqrt();
        let std_summary = (var_summary / n).sqrt();
        if std_body < MIN_ALIGNMENT_STD || std_summary < MIN_ALIGNMENT_STD {
            return None;
        }
        Some(Self {
            mean_body,
            std_body,
            mean_summary,
            std_summary,
        })
    }

    fn align_summary(self, summary: f32) -> f32 {
        (self.mean_body
            + self.std_body * ((f64::from(summary) - self.mean_summary) / self.std_summary))
            as f32
    }
}

#[allow(clippy::too_many_arguments)]
async fn score_streaming_for_query(
    snap: OpenedSnapshot,
    active_version: String,
    active_dim: usize,
    query_vector: Vec<f32>,
    top_k: usize,
    seeds: Vec<(NodeId, Node)>,
    roles: HashMap<NodeId, CodeRole>,
    units: VerifiedUnitSource,
) -> Result<Vec<NodeHit>, KnnError> {
    tokio::task::spawn_blocking(move || {
        if query_vector.is_empty() {
            return Ok(Vec::new());
        }
        let active_indices: Vec<usize> = (0..seeds.len())
            .filter(|&idx| units.has_any_units(seeds[idx].0))
            .collect();
        let chunks: Result<Vec<Vec<NodeQueryScores>>, KnnError> = active_indices
            .par_chunks(STREAM_SCORE_CHUNK_SIZE)
            .map(|chunk| {
                let rtxn = snap
                    .read_txn()
                    .map_err(|source| KnnError::CachePrep { source })?;
                let mut unit_buf = Vec::with_capacity(4);
                let mut chunk_scores = Vec::with_capacity(chunk.len());
                for &seed_index in chunk {
                    let node_id = seeds[seed_index].0;
                    units.collect_units_into(node_id, &mut unit_buf);
                    let mut best_body: Option<(f32, ScoringUnitKey)> = None;
                    let mut best_other: Option<(f32, ScoringUnitKey)> = None;
                    for &unit in &unit_buf {
                        let Some(record) = read_verified_embedding(
                            &rtxn,
                            node_id,
                            &active_version,
                            active_dim,
                            unit,
                        )
                        .map_err(|source| KnnError::CachePrep { source })?
                        else {
                            continue;
                        };
                        let score = cosine(&query_vector, &record.vector);
                        drop(record);
                        if !score.is_finite() {
                            continue;
                        }
                        let slot = if is_body_unit(unit.unit_kind) {
                            &mut best_body
                        } else {
                            &mut best_other
                        };
                        update_best_unit(slot, score, ScoringUnitKey::from_verified(unit));
                    }
                    if best_body.is_some() || best_other.is_some() {
                        chunk_scores.push(NodeQueryScores {
                            node_id,
                            seed_index,
                            best_body,
                            best_other,
                        });
                    }
                }
                Ok(chunk_scores)
            })
            .collect();
        let node_scores: Vec<NodeQueryScores> = chunks?.into_iter().flatten().collect();
        Ok(finalize_query_scores_for_seeds(
            node_scores,
            &seeds,
            &roles,
            top_k,
        ))
    })
    .await
    .map_err(|source| KnnError::ScoringJoin(source.to_string()))?
}

#[allow(clippy::too_many_arguments)]
async fn score_streaming_against_query_vectors(
    snap: OpenedSnapshot,
    active_version: String,
    active_dim: usize,
    query_vectors: Vec<Vec<f32>>,
    top_k: usize,
    seeds: Vec<(NodeId, Node)>,
    roles: HashMap<NodeId, CodeRole>,
    units: VerifiedUnitSource,
) -> Result<Vec<NodeHit>, KnnError> {
    tokio::task::spawn_blocking(move || {
        if query_vectors.is_empty() {
            return Ok(Vec::new());
        }
        let active_indices: Vec<usize> = (0..seeds.len())
            .filter(|&idx| units.has_any_units(seeds[idx].0))
            .collect();
        let chunks: Result<Vec<Vec<ScoredNode>>, KnnError> = active_indices
            .par_chunks(STREAM_SCORE_CHUNK_SIZE)
            .map(|chunk| {
                let rtxn = snap
                    .read_txn()
                    .map_err(|source| KnnError::CachePrep { source })?;
                let mut unit_buf = Vec::with_capacity(4);
                let mut chunk_scores = Vec::with_capacity(chunk.len());
                for &seed_index in chunk {
                    let node_id = seeds[seed_index].0;
                    units.collect_code_similarity_units_into(node_id, &mut unit_buf);
                    let mut best: Option<(f32, ScoringUnitKey)> = None;
                    for &unit in &unit_buf {
                        let Some(record) = read_verified_embedding(
                            &rtxn,
                            node_id,
                            &active_version,
                            active_dim,
                            unit,
                        )
                        .map_err(|source| KnnError::CachePrep { source })?
                        else {
                            continue;
                        };
                        let score = maxp_score_for_slice(&query_vectors, &record.vector);
                        drop(record);
                        if score.is_finite() {
                            update_best_unit(&mut best, score, ScoringUnitKey::from_verified(unit));
                        }
                    }
                    if let Some((score, unit_key)) = best {
                        chunk_scores.push(ScoredNode {
                            score,
                            node_id,
                            seed_index,
                            unit_key,
                        });
                    }
                }
                Ok(chunk_scores)
            })
            .collect();
        let scored: Vec<ScoredNode> = chunks?.into_iter().flatten().collect();
        Ok(finalize_ranked_nodes_for_seeds(
            scored, &seeds, &roles, top_k,
        ))
    })
    .await
    .map_err(|source| KnnError::ScoringJoin(source.to_string()))?
}

/// Score borrowed candidate rows against a single query vector without cloning `Vec<f32>`s.
#[cfg(test)]
fn score_rows_for_query_borrowed(
    query_vector: &[f32],
    top_k: usize,
    rows: &[CandidateForScoring<'_>],
) -> Vec<NodeHit> {
    if query_vector.is_empty() || top_k == 0 {
        return Vec::new();
    }
    let scored_units: Vec<(f32, usize)> = rows
        .par_iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let score = cosine(query_vector, row.vector);
            score.is_finite().then_some((score, idx))
        })
        .collect();

    let mut by_node: std::collections::BTreeMap<NodeId, NodeQueryScores> =
        std::collections::BTreeMap::new();
    for (score, idx) in scored_units {
        let row = &rows[idx];
        let entry = by_node.entry(row.node_id).or_insert(NodeQueryScores {
            node_id: row.node_id,
            seed_index: idx,
            best_body: None,
            best_other: None,
        });
        let slot = if is_body_unit(row.unit_key.unit_kind) {
            &mut entry.best_body
        } else {
            &mut entry.best_other
        };
        update_best_unit(slot, score, row.unit_key);
    }

    let node_scores: Vec<NodeQueryScores> = by_node.into_values().collect();
    finalize_query_scores_for_rows(node_scores, rows, top_k)
}

/// Score borrowed candidate rows against multiple query vectors without cloning `Vec<f32>`s.
#[cfg(test)]
fn score_rows_against_query_vectors_borrowed(
    query_vectors: &[Vec<f32>],
    top_k: usize,
    rows: &[CandidateForScoring<'_>],
) -> Vec<NodeHit> {
    if query_vectors.is_empty() || top_k == 0 {
        return Vec::new();
    }
    let scored_units: Vec<(f32, usize)> = rows
        .par_iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let score = maxp_score_for_slice(query_vectors, row.vector);
            score.is_finite().then_some((score, idx))
        })
        .collect();

    let mut best_by_node: HashMap<NodeId, (f32, usize, ScoringUnitKey)> = HashMap::new();
    for (score, idx) in scored_units {
        let row = &rows[idx];
        match best_by_node.entry(row.node_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((score, idx, row.unit_key));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let best = entry.get_mut();
                if score.total_cmp(&best.0).is_gt()
                    || (score.total_cmp(&best.0).is_eq()
                        && compare_unit_key(&row.unit_key, &best.2).is_lt())
                {
                    *best = (score, idx, row.unit_key);
                }
            }
        }
    }

    let scored: Vec<ScoredNode> = best_by_node
        .into_iter()
        .map(|(node_id, (score, seed_index, unit_key))| ScoredNode {
            score,
            node_id,
            seed_index,
            unit_key,
        })
        .collect();
    finalize_ranked_nodes_for_rows(scored, rows, top_k)
}

fn finalize_query_scores_for_seeds(
    node_scores: Vec<NodeQueryScores>,
    seeds: &[(NodeId, Node)],
    roles: &HashMap<NodeId, CodeRole>,
    top_k: usize,
) -> Vec<NodeHit> {
    let scored = combine_query_node_scores(node_scores);
    finalize_ranked_nodes_for_seeds(scored, seeds, roles, top_k)
}

#[cfg(test)]
fn finalize_query_scores_for_rows(
    node_scores: Vec<NodeQueryScores>,
    rows: &[CandidateForScoring<'_>],
    top_k: usize,
) -> Vec<NodeHit> {
    let scored = combine_query_node_scores(node_scores);
    finalize_ranked_nodes_for_rows(scored, rows, top_k)
}

fn combine_query_node_scores(mut node_scores: Vec<NodeQueryScores>) -> Vec<ScoredNode> {
    // Ascending `NodeId` order matches `BTreeMap<NodeId, _>` so floating-point sums for
    // `SummaryScaleAlignment::fit` stay bit-for-bit identical across runs.
    node_scores.sort_unstable_by_key(|entry| entry.node_id);
    let dual_pairs: Vec<(f32, f32)> = node_scores
        .iter()
        .filter_map(|parts| Some((parts.best_body?.0, parts.best_other?.0)))
        .collect();
    let alignment = SummaryScaleAlignment::fit(&dual_pairs);

    node_scores
        .into_iter()
        .filter_map(|parts| match (parts.best_body, parts.best_other) {
            (Some((body_score, body_key)), Some((summary_score, _))) => {
                let aligned_summary =
                    alignment.map_or(summary_score, |map| map.align_summary(summary_score));
                let combined =
                    QUERY_BODY_WEIGHT * body_score + QUERY_SUMMARY_WEIGHT * aligned_summary;
                combined.is_finite().then_some(ScoredNode {
                    score: combined,
                    node_id: parts.node_id,
                    seed_index: parts.seed_index,
                    unit_key: body_key,
                })
            }
            (Some((score, unit_key)), None) | (None, Some((score, unit_key))) => Some(ScoredNode {
                score,
                node_id: parts.node_id,
                seed_index: parts.seed_index,
                unit_key,
            }),
            (None, None) => None,
        })
        .collect()
}

fn finalize_ranked_nodes_for_seeds(
    mut scored: Vec<ScoredNode>,
    seeds: &[(NodeId, Node)],
    roles: &HashMap<NodeId, CodeRole>,
    top_k: usize,
) -> Vec<NodeHit> {
    scored.sort_by(compare_scored_nodes);
    let mut seen_qnames: HashSet<&str> = HashSet::with_capacity(top_k.min(scored.len()));
    let mut hits = Vec::with_capacity(top_k.min(scored.len()));
    for entry in scored {
        if hits.len() >= top_k {
            break;
        }
        let (node_id, node) = &seeds[entry.seed_index];
        // M-071: one neighbor slot per qualified_name (dups must not consume top-k).
        if !seen_qnames.insert(node.qualified_name.as_str()) {
            continue;
        }
        hits.push(NodeHit {
            node_id: *node_id,
            qualified_name: node.qualified_name.clone(),
            item_kind: node.item_kind,
            file: node.file.clone().unwrap_or_default(),
            span: node.span.unwrap_or((0, 0)),
            score: entry.score,
            role: roles.get(node_id).copied().unwrap_or(CodeRole::Unknown),
        });
    }
    hits
}

#[cfg(test)]
fn finalize_ranked_nodes_for_rows(
    mut scored: Vec<ScoredNode>,
    rows: &[CandidateForScoring<'_>],
    top_k: usize,
) -> Vec<NodeHit> {
    scored.sort_by(compare_scored_nodes);
    let mut seen_qnames: HashSet<&str> = HashSet::with_capacity(top_k.min(scored.len()));
    let mut hits = Vec::with_capacity(top_k.min(scored.len()));
    for entry in scored {
        if hits.len() >= top_k {
            break;
        }
        let row = &rows[entry.seed_index];
        if !seen_qnames.insert(row.qualified_name) {
            continue;
        }
        hits.push(NodeHit {
            node_id: row.node_id,
            qualified_name: row.qualified_name.to_owned(),
            item_kind: row.item_kind,
            file: row.file.to_owned(),
            span: row.span,
            score: entry.score,
            role: row.role,
        });
    }
    hits
}

fn is_body_unit(kind: EmbeddingUnitKind) -> bool {
    matches!(kind, EmbeddingUnitKind::Body | EmbeddingUnitKind::SplitBody)
}

fn update_best_unit(slot: &mut Option<(f32, ScoringUnitKey)>, score: f32, key: ScoringUnitKey) {
    match slot {
        None => *slot = Some((score, key)),
        Some(best) => {
            if score.total_cmp(&best.0).is_gt()
                || (score.total_cmp(&best.0).is_eq() && compare_unit_key(&key, &best.1).is_lt())
            {
                *best = (score, key);
            }
        }
    }
}

fn maxp_score_for_slice(query_vectors: &[Vec<f32>], vector: &[f32]) -> f32 {
    query_vectors
        .iter()
        .map(|query_vector| cosine(query_vector, vector))
        .filter(|score| score.is_finite())
        .max_by(|a, b| a.total_cmp(b))
        .unwrap_or(f32::NEG_INFINITY)
}

fn compare_scored_nodes(a: &ScoredNode, b: &ScoredNode) -> std::cmp::Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| b.node_id.as_bytes().cmp(a.node_id.as_bytes()))
        .then_with(|| compare_unit_key(&a.unit_key, &b.unit_key))
}

fn compare_unit_key(a: &ScoringUnitKey, b: &ScoringUnitKey) -> std::cmp::Ordering {
    a.unit_ordinal
        .cmp(&b.unit_ordinal)
        .then_with(|| unit_kind_rank(a.unit_kind).cmp(&unit_kind_rank(b.unit_kind)))
        .then_with(|| a.split_part.cmp(&b.split_part))
        .then_with(|| a.split_total.cmp(&b.split_total))
        .then_with(|| a.truncated.cmp(&b.truncated))
}

fn unit_kind_rank(kind: EmbeddingUnitKind) -> u8 {
    match kind {
        EmbeddingUnitKind::Body => 0,
        EmbeddingUnitKind::Signature => 1,
        EmbeddingUnitKind::ContainerSummary => 2,
        EmbeddingUnitKind::SplitBody => 3,
    }
}

fn kind_filter_set(raw: Option<&[ItemKind]>) -> Option<HashSet<ItemKind>> {
    let raw = raw.unwrap_or(&[]);
    if raw.is_empty() {
        return None;
    }

    let mut filter = HashSet::with_capacity(raw.len());
    filter.extend(raw.iter().copied());
    Some(filter)
}

fn resolve_crate_filter(
    snap: &OpenedSnapshot,
    crate_filter: Option<&str>,
) -> Result<Option<NodeId>, KnnError> {
    let Some(qn) = crate_filter else {
        return Ok(None);
    };

    let (crate_id, node) = snap
        .lookup_by_qualified_name(qn)
        .map_err(|source| KnnError::CrateFilterLookup {
            name: qn.to_owned(),
            source,
        })?
        .ok_or_else(|| KnnError::UnknownCrateFilter(qn.to_owned()))?;

    let crate_id = match node.kind {
        NodeKind::Crate => crate_id,
        NodeKind::Module => {
            node.crate_id
                .or(node.parent_id)
                .ok_or_else(|| KnnError::ModuleMissingCrateId {
                    name: qn.to_owned(),
                })?
        }
        other => {
            return Err(KnnError::InvalidCrateFilterKind {
                name: qn.to_owned(),
                kind: other,
            });
        }
    };

    Ok(Some(crate_id))
}

fn require_embedding_generator<'a>(
    generator: Option<&'a EmbeddingGenerator>,
    operation: &'static str,
) -> Result<&'a EmbeddingGenerator, KnnError> {
    generator.ok_or(KnnError::EmbeddingGeneratorRequired { operation })
}

fn require_matching_embedding_generator<'a>(
    backend: &EmbeddingBackend,
    generator: Option<&'a EmbeddingGenerator>,
    operation: &'static str,
) -> Result<&'a EmbeddingGenerator, KnnError> {
    let generator = require_embedding_generator(generator, operation)?;
    let backend_identity = backend.identity();
    let generator_identity = generator.backend().identity();
    if backend_identity != generator_identity {
        return Err(KnnError::EmbeddingGeneratorMismatch {
            operation,
            backend_identity,
            generator_identity,
        });
    }
    Ok(generator)
}

async fn embed_query_vector(
    generator: &EmbeddingGenerator,
    query: &str,
) -> Result<Vec<f32>, KnnError> {
    let mut vectors = generator
        .embed_queries(vec![query.to_owned()])
        .await
        .map_err(|source| KnnError::QueryEmbedding { source })?;

    vectors.pop().ok_or(KnnError::EmptyQueryEmbedding)
}

#[cfg(test)]
#[path = "../tests/knn_tests.rs"]
pub(crate) mod tests;
