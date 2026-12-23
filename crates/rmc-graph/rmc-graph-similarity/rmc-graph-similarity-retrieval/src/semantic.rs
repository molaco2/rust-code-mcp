//! Workspace-wide semantic-overlap query over a published snapshot.
//!
//! Owns workspace-wide semantic overlap mechanics: graph item enumeration,
//! embedding-cache refresh, cosine scoring, and similarity DTO rendering.
//! Option/error types live in [`crate::model`]; output DTOs in
//! `rmc_graph_query::model` (the single DTO home).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use anyhow::Result;
use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_graph_model::{EmbeddingUnitKind, ItemKind, Node, NodeId, NodeKind};
use rmc_graph_query::model::{SemanticOverlapScope, SemanticOverlapsOutput, SimilarityItem};
use rmc_graph_roles::{CodeRole, ExcludedByRole, RoleFilter, RoleMap};
use rmc_graph_store::OpenedSnapshot;

use crate::cache::{
    ResolvedEmbedding, embed_prepared_embeddings, prepare_embeddings_for, stored_embeddings_for,
    write_embedding_cache,
};
use crate::derived::{DeriveCopyKey, DeriveOutputIndex};
use crate::model::{
    GraphSimilarityError, MIN_CLUSTER_SIZE_DEFAULT, Purpose, SemanticOverlapOptions,
};

#[path = "semantic_scoring.rs"]
mod scoring;

#[cfg(test)]
use scoring::score_semantic_overlaps;
use scoring::{
    ScoredOverlaps, compare_seed_ctx, count_seed_nodes, estimate_seed_cost,
    node_to_similarity_item, score_semantic_overlaps_with_stats,
};

const DEFAULT_TOP_K_PER_NODE: usize = 20;
/// Default work cap on scored candidate pairs for one `semantic_overlaps` scan.
/// A scan enumerating more than this many pairs stops early and reports
/// `truncated_by_scored_pair_cap`; `discover.cluster` cost controls compare a
/// preflight candidate-pair estimate against this to predict truncation.
///
/// Twenty million pairs is a full scan of about 6,300 seeds. Seeds are normalized one time and
/// pairs are scored as dot products in parallel row blocks: a release build scans 2,510 seeds
/// with 1,024-dimension vectors (3.1 million pairs) in 0.1–0.22 s with a 157 MiB peak (the
/// ignored probe `full_scan_of_2510_seeds_with_dim_1024_fits_the_default_cap`). The cap stays a
/// hard bound on the work of one request.
pub const DEFAULT_MAX_SCORED_PAIRS: usize = 20_000_000;
const DEFAULT_MAX_EMITTED_EDGES: usize = 50_000;

#[derive(Debug, Clone)]
struct SeedCtx {
    id: NodeId,
    node: Node,
    unit_kind: EmbeddingUnitKind,
    unit_ordinal: u16,
    split_part: u16,
    split_total: u16,
    truncated: bool,
    input_hash: [u8; 16],
    cached_vec: Vec<f32>,
}

#[derive(Debug)]
struct NodeSeedGroup {
    id: NodeId,
    node: Node,
    units: Vec<SeedCtx>,
}

/// Similarity seeds: one node for each item (the representative copy of an item that several
/// compilations hold), with the roles that the request admits.
#[derive(Debug)]
pub(crate) struct SimilaritySeedEnumeration {
    pub(crate) seeds: Vec<(NodeId, Node)>,
    pub(crate) roles: HashMap<NodeId, CodeRole>,
    pub(crate) excluded_trivial_kind_count: usize,
    /// Members that a built-in derive adds, removed because the request did not admit them.
    pub(crate) excluded_derived: usize,
    pub(crate) excluded_by_role: ExcludedByRole,
    pub(crate) unknown_role_items: usize,
}

/// Accounting for connected components dropped by `max_cluster_size` during clustering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct OversizedClusterDropStats {
    pub max_cluster_size: usize,
    pub dropped_oversized_cluster_count: usize,
    pub dropped_oversized_member_count: usize,
    pub largest_dropped_cluster_size: usize,
}

impl OversizedClusterDropStats {
    pub fn has_drops(self) -> bool {
        self.dropped_oversized_cluster_count > 0
    }

    pub fn insert_into_scan_stats(self, map: &mut serde_json::Map<String, serde_json::Value>) {
        if !self.has_drops() {
            return;
        }
        for (key, value) in [
            ("max_cluster_size", self.max_cluster_size),
            (
                "dropped_oversized_cluster_count",
                self.dropped_oversized_cluster_count,
            ),
            (
                "dropped_oversized_member_count",
                self.dropped_oversized_member_count,
            ),
            (
                "largest_dropped_cluster_size",
                self.largest_dropped_cluster_size,
            ),
        ] {
            map.insert(key.to_owned(), serde_json::json!(value));
        }
    }
}

/// A semantic-overlap result with the role facts of its scope. `role_filter`, `excluded_by_role`,
/// and `unknown_role_items` count items of the request scope; they are separate from embedding
/// work and from global health numbers.
#[derive(Debug)]
pub struct SemanticOverlapsRun {
    pub output: SemanticOverlapsOutput,
    pub role_filter: RoleFilter,
    pub excluded_by_role: ExcludedByRole,
    pub unknown_role_items: usize,
    /// Members that a built-in derive adds, removed from the scope (`include_derived=false`).
    pub excluded_derived: usize,
    /// Connected components dropped because their size exceeded `max_cluster_size`.
    pub oversized_cluster_drops: OversizedClusterDropStats,
    /// Profile baseline cosine cutoff used to advise raising `threshold` on oversized drops.
    pub baseline_threshold: Option<f32>,
    pub diagnostics: Vec<String>,
    item_roles: HashMap<(String, Option<String>, Option<(u32, u32)>), CodeRole>,
    item_roles_by_id: HashMap<NodeId, CodeRole>,
}

impl From<SemanticOverlapsOutput> for SemanticOverlapsRun {
    /// An output with no role facts: the default filter, no removed items, and every item
    /// rendered as `unknown`.
    fn from(output: SemanticOverlapsOutput) -> Self {
        Self {
            output,
            role_filter: RoleFilter::PRODUCTION,
            excluded_by_role: ExcludedByRole::default(),
            unknown_role_items: 0,
            excluded_derived: 0,
            oversized_cluster_drops: OversizedClusterDropStats::default(),
            baseline_threshold: None,
            diagnostics: Vec::new(),
            item_roles: HashMap::new(),
            item_roles_by_id: HashMap::new(),
        }
    }
}

impl SemanticOverlapsRun {
    /// The role of one item that `output` renders.
    pub fn role_of(&self, item: &SimilarityItem) -> Option<CodeRole> {
        if let Some(role) = item
            .node_id
            .and_then(|id| self.item_roles_by_id.get(&id).copied())
        {
            return Some(role);
        }
        self.item_roles
            .get(&(item.qualified_name.clone(), item.file.clone(), item.span))
            .copied()
    }

    /// `output` as JSON, with `role` on every rendered item and the role facts of the scope.
    pub fn to_json(&self) -> serde_json::Result<serde_json::Value> {
        let mut value = serde_json::to_value(&self.output)?;
        let role_value = |role: Option<CodeRole>| {
            serde_json::Value::String(role.unwrap_or(CodeRole::Unknown).label().to_owned())
        };
        if let (Some(pairs), Some(rendered)) = (
            self.output.pairs.as_ref(),
            value
                .get_mut("pairs")
                .and_then(serde_json::Value::as_array_mut),
        ) {
            for (pair, json) in pairs.iter().zip(rendered.iter_mut()) {
                for (item, side) in [(&pair.a, "a"), (&pair.b, "b")] {
                    if let Some(serde_json::Value::Object(map)) = json.get_mut(side) {
                        map.insert("role".to_owned(), role_value(self.role_of(item)));
                    }
                }
            }
        }
        if let (Some(clusters), Some(rendered)) = (
            self.output.clusters.as_ref(),
            value
                .get_mut("clusters")
                .and_then(serde_json::Value::as_array_mut),
        ) {
            for (cluster, json) in clusters.iter().zip(rendered.iter_mut()) {
                let Some(members) = json
                    .get_mut("members")
                    .and_then(serde_json::Value::as_array_mut)
                else {
                    continue;
                };
                for (item, member) in cluster.members.iter().zip(members.iter_mut()) {
                    if let serde_json::Value::Object(map) = member {
                        map.insert("role".to_owned(), role_value(self.role_of(item)));
                    }
                }
            }
        }
        if let serde_json::Value::Object(map) = &mut value {
            if self.output.clusters.is_some()
                && self.oversized_cluster_drops.has_drops()
                && let Some(serde_json::Value::Object(scan_stats)) = map.get_mut("scan_stats")
            {
                self.oversized_cluster_drops
                    .insert_into_scan_stats(scan_stats);
            }
            map.insert(
                "role_filter".to_owned(),
                serde_json::to_value(self.role_filter)?,
            );
            map.insert(
                "excluded_by_role".to_owned(),
                serde_json::to_value(self.excluded_by_role)?,
            );
            map.insert(
                "unknown_role_items".to_owned(),
                serde_json::Value::from(self.unknown_role_items),
            );
            map.insert(
                "excluded_derived".to_owned(),
                serde_json::Value::from(self.excluded_derived),
            );
            if !self.diagnostics.is_empty() {
                map.insert(
                    "diagnostics".to_owned(),
                    serde_json::to_value(&self.diagnostics)?,
                );
            }
        }
        Ok(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticOverlapCostEstimate {
    pub seed_count: usize,
    pub candidate_pair_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClusteringMode {
    SingleLinkage,
    CompleteLinkage,
}

#[derive(Debug)]
struct SemanticOverlapScoringRequest {
    seeds: Vec<SeedCtx>,
    scope: SemanticOverlapScope,
    threshold: f32,
    limit: usize,
    offset: usize,
    summary: bool,
    max_cluster_size: usize,
    output_mode: String,
    cross_crate_only: bool,
    top_k_per_node: usize,
    max_scored_pairs: usize,
    max_emitted_edges: usize,
    excluded_trivial_kind_count: usize,
    include_trivial_kinds: bool,
    /// Minimum union-find cluster size to keep. `purpose`-derived (≥ 3 for
    /// `families`); `MIN_CLUSTER_SIZE_DEFAULT` (2) for the legacy /
    /// `duplicate_pairs` path.
    min_cluster_size: usize,
    /// Cohesion floor: drop clusters whose `min_similarity` is below this.
    /// `Some(_)` only for the `families` purpose.
    cohesion_floor: Option<f32>,
    /// Cluster-formation rule: complete-linkage for `families`, single-linkage
    /// for legacy / `duplicate_pairs`.
    clustering_mode: ClusteringMode,
    /// Surface exact / content-hash matches (similarity == 1.0) ahead of
    /// merely-high-cosine results. Set by the `duplicate_pairs` purpose.
    surface_exact_first: bool,
}

/// Preflight seed/pair estimate for [`run_semantic_overlaps`], without the
/// O(n^2) scoring pass or any embedding work.
///
/// Opens the snapshot and applies exactly the same crate / item-kind / role /
/// trivial-kind seed filters and the same item merge as the real scan, then
/// estimates the candidate pairs with the same cross-crate crate-bucket logic as
/// scoring. `discover.cluster` cost controls use this to estimate or gate a scan
/// before paying for it.
/// Read-only. Only `crate_name`, `item_kind`, the role flags (`include_tests`,
/// `include_examples`, and the old `skip_test_chunks`), `include_trivial_kinds`, and
/// `include_derived` affect the seed count; `cross_crate_only` affects the candidate-pair
/// estimate; other scoring knobs are ignored.
pub fn estimate_semantic_overlap_cost(
    snap: &OpenedSnapshot,
    options: &SemanticOverlapOptions,
) -> Result<SemanticOverlapCostEstimate> {
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    let item_kind_filter = parse_item_kind_filter(options.item_kind.as_deref())?;
    let (role_filter, _) = overlap_role_filter(options);
    let enumeration = enumerate_similarity_seeds_with_options(
        snap,
        crate_id_filter.as_ref(),
        item_kind_filter,
        role_filter,
        SeedKindFilter {
            include_trivial_kinds: options.include_trivial_kinds.unwrap_or(false),
            include_derived: options.include_derived.unwrap_or(false),
        },
    )?;
    Ok(estimate_seed_cost(
        &enumeration.seeds,
        options.cross_crate_only.unwrap_or(false),
    ))
}

/// Preflight seed count for [`run_semantic_overlaps`], without the O(n^2)
/// scoring pass or any embedding work.
///
/// Preserved for existing callers that only need the seed count. New cost
/// controls should use [`estimate_semantic_overlap_cost`] so cross-crate-only
/// candidate-pair estimates stay aligned with scoring.
pub fn count_semantic_overlap_seeds(
    snap: &OpenedSnapshot,
    options: &SemanticOverlapOptions,
) -> Result<usize> {
    Ok(estimate_semantic_overlap_cost(snap, options)?.seed_count)
}

pub async fn run_semantic_overlaps(
    directory: &Path,
    snap: &OpenedSnapshot,
    generator: &EmbeddingGenerator,
    options: SemanticOverlapOptions,
) -> Result<SemanticOverlapsRun> {
    let backend = generator.backend();
    let plan = OverlapPlan::new(options, backend)?;
    let enumeration = plan.enumerate(snap)?;
    let seed_nids: Vec<NodeId> = enumeration.seeds.iter().map(|(id, _)| *id).collect();
    let prepared_embeddings = prepare_embeddings_for(snap, &seed_nids, backend)?;
    let resolved_embeddings = embed_prepared_embeddings(prepared_embeddings, generator).await?;
    if !resolved_embeddings.writes.is_empty() {
        write_embedding_cache(
            snap,
            &resolved_embeddings.embedder_version,
            &resolved_embeddings.writes,
        )?;
    }
    let (request, parts) =
        plan.scoring_request(directory, enumeration, resolved_embeddings.embeddings);
    let scored = tokio::task::spawn_blocking(move || score_semantic_overlaps_with_stats(request))
        .await
        .map_err(|error| anyhow::anyhow!("semantic overlap scoring task failed: {error}"))?;
    Ok(parts.into_run(scored))
}

/// An overlap scan with no provider call (on-point slice 2, proposal 8.4): the same seeds, caps
/// and output as [`run_semantic_overlaps`], over the vectors that still match the current source
/// text. [`prepare_embeddings_for`] checks each cached vector against the rendered input and
/// carries vectors over from earlier snapshots; a seed with a missing unit is left out and counted
/// in [`StoredOverlapRun::seeds_without_vectors`]. A metered profile's `cluster` uses it when some
/// items have no vector, for example the items of a file edited since the last warm-up.
pub fn run_semantic_overlaps_cached_only(
    directory: &Path,
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    options: SemanticOverlapOptions,
) -> Result<StoredOverlapRun> {
    let plan = OverlapPlan::new(options, backend)?;
    let enumeration = plan.enumerate(snap)?;
    let seed_nids: Vec<NodeId> = enumeration.seeds.iter().map(|(id, _)| *id).collect();
    let prepared = prepare_embeddings_for(snap, &seed_nids, backend)?;
    let pending: std::collections::HashSet<NodeId> =
        prepared.pending.iter().map(|unit| unit.nid).collect();
    let mut embeddings = prepared.resolved;
    embeddings.retain(|nid, _| !pending.contains(nid));
    let seeds_without_vectors = seed_nids
        .iter()
        .filter(|id| !embeddings.contains_key(id))
        .count();
    let (request, parts) = plan.scoring_request(directory, enumeration, embeddings);
    Ok(StoredOverlapRun {
        run: parts.into_run(score_semantic_overlaps_with_stats(request)),
        seeds_without_vectors,
    })
}

/// An overlap scan over the vectors that the snapshot already stores for `backend`, with the same
/// seeds, thresholds, caps, and output as [`run_semantic_overlaps`].
///
/// It renders no text and computes no embedding, so it never calls a provider and never writes.
/// Seeds with no stored vector are left out and counted in [`StoredOverlapRun::seeds_without_vectors`].
/// Use it for offline probes and threshold calibration; answers use [`run_semantic_overlaps`],
/// which checks that each stored vector still matches the current source text.
pub fn run_semantic_overlaps_stored(
    directory: &Path,
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    options: SemanticOverlapOptions,
) -> Result<StoredOverlapRun> {
    let plan = OverlapPlan::new(options, backend)?;
    let enumeration = plan.enumerate(snap)?;
    let seed_nids: Vec<NodeId> = enumeration.seeds.iter().map(|(id, _)| *id).collect();
    let embeddings = stored_embeddings_for(snap, &seed_nids, backend)?;
    let seeds_without_vectors = seed_nids
        .iter()
        .filter(|id| !embeddings.contains_key(id))
        .count();
    let (request, parts) = plan.scoring_request(directory, enumeration, embeddings);
    Ok(StoredOverlapRun {
        run: parts.into_run(score_semantic_overlaps_with_stats(request)),
        seeds_without_vectors,
    })
}

/// The result of [`run_semantic_overlaps_stored`].
#[derive(Debug)]
pub struct StoredOverlapRun {
    pub run: SemanticOverlapsRun,
    /// Seeds of the request scope that have no stored vector for the profile.
    pub seeds_without_vectors: usize,
}

/// The seeds of an overlap request: one node for each item, with the same crate, item-kind, role,
/// trivial-kind, and derive filters as the scan. Read-only; no embedding work.
pub fn semantic_overlap_seeds(
    snap: &OpenedSnapshot,
    options: &SemanticOverlapOptions,
) -> Result<Vec<(NodeId, Node)>> {
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    let item_kind_filter = parse_item_kind_filter(options.item_kind.as_deref())?;
    let (role_filter, _) = overlap_role_filter(options);
    Ok(enumerate_similarity_seeds_with_options(
        snap,
        crate_id_filter.as_ref(),
        item_kind_filter,
        role_filter,
        SeedKindFilter {
            include_trivial_kinds: options.include_trivial_kinds.unwrap_or(false),
            include_derived: options.include_derived.unwrap_or(false),
        },
    )?
    .seeds)
}

/// The resolved knobs of one overlap request.
struct OverlapPlan {
    role_filter: RoleFilter,
    role_diagnostic: Option<String>,
    baseline_threshold: f32,
    threshold: f32,
    limit: usize,
    offset: usize,
    summary: bool,
    max_cluster_size: usize,
    output_mode: String,
    min_cluster_size: usize,
    cohesion_floor: Option<f32>,
    clustering_mode: ClusteringMode,
    surface_exact_first: bool,
    cross_crate_only: bool,
    top_k_per_node: usize,
    max_scored_pairs: usize,
    max_emitted_edges: usize,
    kinds: SeedKindFilter,
    item_kind_label: Option<String>,
    crate_name: Option<String>,
}

/// The role facts of a scan, kept until the output exists.
struct OverlapRunParts {
    role_filter: RoleFilter,
    excluded_by_role: ExcludedByRole,
    unknown_role_items: usize,
    excluded_derived: usize,
    baseline_threshold: f32,
    diagnostics: Vec<String>,
    item_roles: HashMap<(String, Option<String>, Option<(u32, u32)>), CodeRole>,
    item_roles_by_id: HashMap<NodeId, CodeRole>,
}

impl OverlapRunParts {
    fn into_run(self, scored: ScoredOverlaps) -> SemanticOverlapsRun {
        SemanticOverlapsRun {
            output: scored.output,
            role_filter: self.role_filter,
            excluded_by_role: self.excluded_by_role,
            unknown_role_items: self.unknown_role_items,
            excluded_derived: self.excluded_derived,
            oversized_cluster_drops: scored.oversized_cluster_drops,
            baseline_threshold: Some(self.baseline_threshold),
            diagnostics: self.diagnostics,
            item_roles: self.item_roles,
            item_roles_by_id: self.item_roles_by_id,
        }
    }
}

impl OverlapPlan {
    fn new(options: SemanticOverlapOptions, backend: &EmbeddingBackend) -> Result<Self> {
        let (role_filter, role_diagnostic) = overlap_role_filter(&options);
        let purpose = options.purpose;
        // `purpose` (intent) only fills in knobs the caller left unset; explicit
        // `threshold` / `output_mode` always win. With no `purpose`, behavior is
        // byte-for-byte the historical default (model baseline threshold, clusters,
        // min-size 2, no cohesion floor). A profile with measured cutoffs supplies its own
        // `duplicate_pairs` and `families` edge thresholds.
        let baseline_threshold = backend.semantic_overlap_threshold();
        let threshold = options.threshold.unwrap_or_else(|| match purpose {
            Some(Purpose::DuplicatePairs) => backend
                .duplicate_pairs_threshold()
                .unwrap_or_else(|| Purpose::DuplicatePairs.default_threshold(baseline_threshold)),
            Some(Purpose::Families) => backend
                .family_threshold()
                .unwrap_or_else(|| Purpose::Families.default_threshold(baseline_threshold)),
            None => baseline_threshold,
        });
        let output_mode = options.output_mode.unwrap_or_else(|| match purpose {
            Some(p) => p.default_output_mode().to_string(),
            None => "clusters".to_string(),
        });
        if output_mode != "pairs" && output_mode != "clusters" {
            return Err(GraphSimilarityError::InvalidOutputMode(output_mode).into());
        }
        Ok(Self {
            role_filter,
            role_diagnostic,
            baseline_threshold,
            threshold,
            limit: options.max_pairs.unwrap_or(50),
            offset: options.offset.unwrap_or(0),
            summary: options.summary.unwrap_or(false),
            max_cluster_size: options.max_cluster_size.unwrap_or(15),
            output_mode,
            // `families` enforces complete-linkage clustering with min size ≥ 3 and a
            // cohesion floor derived from the caller's explicit threshold when overridden
            // (otherwise the model baseline); the legacy / `duplicate_pairs` path keeps
            // single-linkage with min size ≥ 2 and no floor.
            min_cluster_size: purpose.map_or(MIN_CLUSTER_SIZE_DEFAULT, Purpose::min_cluster_size),
            cohesion_floor: purpose
                .and_then(|p| p.cohesion_floor(options.threshold.unwrap_or(baseline_threshold))),
            clustering_mode: if matches!(purpose, Some(Purpose::Families)) {
                ClusteringMode::CompleteLinkage
            } else {
                ClusteringMode::SingleLinkage
            },
            surface_exact_first: matches!(purpose, Some(Purpose::DuplicatePairs)),
            cross_crate_only: options.cross_crate_only.unwrap_or(false),
            top_k_per_node: options.top_k_per_node.unwrap_or(DEFAULT_TOP_K_PER_NODE),
            max_scored_pairs: options.max_scored_pairs.unwrap_or(DEFAULT_MAX_SCORED_PAIRS),
            max_emitted_edges: options
                .max_emitted_edges
                .unwrap_or(DEFAULT_MAX_EMITTED_EDGES),
            kinds: SeedKindFilter {
                include_trivial_kinds: options.include_trivial_kinds.unwrap_or(false),
                include_derived: options.include_derived.unwrap_or(false),
            },
            item_kind_label: options.item_kind,
            crate_name: options.crate_name,
        })
    }

    /// One seed for each item: the copies of one item in several compilations are merged here,
    /// before scoring, so that they can neither pair with each other nor use the scored-pair and
    /// edge budgets.
    fn enumerate(&self, snap: &OpenedSnapshot) -> Result<SimilaritySeedEnumeration> {
        let crate_id_filter = resolve_crate_filter(snap, self.crate_name.as_deref())?;
        let item_kind_enum = parse_item_kind_filter(self.item_kind_label.as_deref())?;
        enumerate_similarity_seeds_with_options(
            snap,
            crate_id_filter.as_ref(),
            item_kind_enum,
            self.role_filter,
            self.kinds,
        )
    }

    fn scoring_request(
        self,
        directory: &Path,
        enumeration: SimilaritySeedEnumeration,
        mut embeddings: HashMap<NodeId, Vec<ResolvedEmbedding>>,
    ) -> (SemanticOverlapScoringRequest, OverlapRunParts) {
        let SimilaritySeedEnumeration {
            seeds,
            roles: seed_roles,
            excluded_trivial_kind_count,
            excluded_derived,
            excluded_by_role,
            unknown_role_items,
        } = enumeration;
        let mut item_roles_by_id = HashMap::with_capacity(seeds.len());
        let item_roles = seeds
            .iter()
            .map(|(id, node)| {
                let item = node_to_similarity_item(*id, node, self.summary);
                let role = seed_roles.get(id).copied().unwrap_or(CodeRole::Unknown);
                item_roles_by_id.insert(*id, role);
                ((item.qualified_name, item.file, item.span), role)
            })
            .collect();

        let mut seeds_ctx = Vec::with_capacity(seeds.len());
        for (seed_id, seed_node) in seeds {
            if let Some(units) = embeddings.remove(&seed_id) {
                let selected = crate::knn::into_code_similarity_units(units);
                let mut iter = selected.into_iter().peekable();
                let mut seed_node = Some(seed_node);
                while let Some(embedding) = iter.next() {
                    let node = if iter.peek().is_some() {
                        seed_node
                            .as_ref()
                            .expect("seed_node retained while more units remain")
                            .clone()
                    } else {
                        seed_node.take().expect("seed_node moved on final unit")
                    };
                    seeds_ctx.push(SeedCtx {
                        id: seed_id,
                        node,
                        unit_kind: embedding.unit_kind,
                        unit_ordinal: embedding.unit_ordinal,
                        split_part: embedding.split_part,
                        split_total: embedding.split_total,
                        truncated: embedding.truncated,
                        input_hash: embedding.input_hash,
                        cached_vec: embedding.vector,
                    });
                }
            }
        }
        seeds_ctx.sort_by(compare_seed_ctx);

        let seed_count = count_seed_nodes(&seeds_ctx);
        let request = SemanticOverlapScoringRequest {
            seeds: seeds_ctx,
            scope: SemanticOverlapScope {
                directory: directory.to_string_lossy().to_string(),
                crate_name: self.crate_name,
                item_kind: self.item_kind_label,
                seed_count,
            },
            threshold: self.threshold,
            limit: self.limit,
            offset: self.offset,
            summary: self.summary,
            max_cluster_size: self.max_cluster_size,
            output_mode: self.output_mode,
            cross_crate_only: self.cross_crate_only,
            top_k_per_node: self.top_k_per_node,
            max_scored_pairs: self.max_scored_pairs,
            max_emitted_edges: self.max_emitted_edges,
            excluded_trivial_kind_count,
            include_trivial_kinds: self.kinds.include_trivial_kinds,
            min_cluster_size: self.min_cluster_size,
            cohesion_floor: self.cohesion_floor,
            clustering_mode: self.clustering_mode,
            surface_exact_first: self.surface_exact_first,
        };
        let parts = OverlapRunParts {
            role_filter: self.role_filter,
            excluded_by_role,
            unknown_role_items,
            excluded_derived,
            baseline_threshold: self.baseline_threshold,
            diagnostics: self.role_diagnostic.into_iter().collect(),
            item_roles,
            item_roles_by_id,
        };
        (request, parts)
    }
}

/// The role filter of an overlap request: `include_tests` and `include_examples`, with the old
/// `skip_test_chunks` as an alias. With no flag, the seeds are production and unknown items.
fn overlap_role_filter(options: &SemanticOverlapOptions) -> (RoleFilter, Option<String>) {
    RoleFilter::from_request(
        options.include_tests,
        options.include_examples,
        options.skip_test_chunks,
    )
}

/// The compilations of the crate named `crate_name`: every crate node with that name (a library,
/// its `cfg(test)` copy, and any other target of that name), so that `include_tests` can admit
/// the test-only items of the copy (on-point slice 1, proposal 7.4.3, defect `04 I-3`). The copies
/// of one item in these compilations still merge into one seed. A module name selects the
/// compilations of its crate.
fn resolve_crate_filter(
    snap: &OpenedSnapshot,
    crate_name: Option<&str>,
) -> Result<Option<BTreeSet<NodeId>>> {
    let Some(qn) = crate_name else {
        return Ok(None);
    };
    let (id, node) = snap
        .lookup_by_qualified_name(qn)?
        .ok_or_else(|| GraphSimilarityError::UnknownCrateFilter(qn.to_owned()))?;
    let crate_id = match node.kind {
        NodeKind::Crate => id,
        NodeKind::Module => node.crate_id.or(node.parent_id).ok_or_else(|| {
            GraphSimilarityError::ModuleMissingCrateId {
                name: qn.to_owned(),
            }
        })?,
        other => {
            return Err(GraphSimilarityError::InvalidCrateFilterKind {
                name: qn.to_owned(),
                kind: other,
            }
            .into());
        }
    };
    let mut compilations = BTreeSet::from([crate_id]);
    let rtxn = snap.read_txn()?;
    let crate_qualified_name = rtxn
        .node(crate_id)?
        .map_or_else(|| qn.to_owned(), |krate| krate.qualified_name);
    for entry in rtxn.nodes_for_qualified_name(&crate_qualified_name)? {
        let other = entry?;
        if rtxn
            .node(other)?
            .is_some_and(|other_node| other_node.kind == NodeKind::Crate)
        {
            compilations.insert(other);
        }
    }
    Ok(Some(compilations))
}

fn parse_item_kind_filter(raw: Option<&str>) -> Result<Option<ItemKind>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let kind = match raw.to_ascii_lowercase().as_str() {
        "function" | "fn" => ItemKind::Function,
        "struct" => ItemKind::Struct,
        "enum" => ItemKind::Enum,
        "union" => ItemKind::Union,
        "trait" => ItemKind::Trait,
        "typealias" | "type_alias" | "type" => ItemKind::TypeAlias,
        "foreigntype" | "foreign_type" => ItemKind::ForeignType,
        "const" => ItemKind::Const,
        "static" => ItemKind::Static,
        "assocfunction" | "assocfn" | "assoc_function" => ItemKind::AssocFunction,
        "assocconst" | "assoc_const" => ItemKind::AssocConst,
        "assoctype" | "assoc_type" => ItemKind::AssocType,
        "method" => ItemKind::Method,
        "enumvariant" | "enum_variant" | "variant" => ItemKind::EnumVariant,
        "macrodef" | "macro_def" | "macro" => ItemKind::MacroDef,
        other => return Err(GraphSimilarityError::InvalidItemKindFilter(other.to_string()).into()),
    };
    Ok(Some(kind))
}

/// The similarity seeds of a KNN request: every item kind, one node for each item, filtered by
/// `roles`.
pub(crate) fn enumerate_similarity_seeds(
    snap: &OpenedSnapshot,
    crate_id_filter: Option<NodeId>,
    item_kind_filter: Option<ItemKind>,
    roles: RoleFilter,
) -> Result<SimilaritySeedEnumeration> {
    let crate_ids = crate_id_filter.map(|crate_id| BTreeSet::from([crate_id]));
    enumerate_similarity_seeds_with_options(
        snap,
        crate_ids.as_ref(),
        item_kind_filter,
        roles,
        SeedKindFilter {
            include_trivial_kinds: true,
            include_derived: true,
        },
    )
}

/// Seed kinds that an overlap scan leaves out unless the request admits them. KNN requests admit
/// both: a single query has no pair budget to protect.
#[derive(Debug, Clone, Copy)]
struct SeedKindFilter {
    include_trivial_kinds: bool,
    include_derived: bool,
}

/// The one place where similarity candidates are listed. It merges the copies of one item in
/// several compilations into the item's representative copy (the copy that is not in a test
/// compilation, when one exists), removes the kinds that `kinds` does not admit, then removes
/// the roles that `roles` does not admit, before any embedding or scoring work.
fn enumerate_similarity_seeds_with_options(
    snap: &OpenedSnapshot,
    crate_id_filter: Option<&BTreeSet<NodeId>>,
    item_kind_filter: Option<ItemKind>,
    roles: RoleFilter,
    kinds: SeedKindFilter,
) -> Result<SimilaritySeedEnumeration> {
    let role_map = RoleMap::for_snapshot(snap)?;
    let rtxn = snap.read_txn()?;
    let mut by_item: BTreeMap<NodeId, (NodeId, Node)> = BTreeMap::new();
    for entry in rtxn.nodes()? {
        let (id, node) = entry?;
        if node.kind != NodeKind::Item {
            continue;
        }
        if let Some(crate_ids) = crate_id_filter
            && !node
                .crate_id
                .is_some_and(|crate_id| crate_ids.contains(&crate_id))
        {
            continue;
        }
        if let Some(want_kind) = item_kind_filter {
            if node.item_kind != Some(want_kind) {
                continue;
            }
        }
        if node.file.is_none() || node.span.is_none() {
            continue;
        }
        let representative = role_map.representative(id);
        match by_item.entry(representative) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((id, node));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if id == representative {
                    entry.insert((id, node));
                }
            }
        }
    }
    let mut seeds: Vec<(NodeId, Node)> = by_item.into_values().collect();
    seeds.sort_by_key(|(id, _)| *id);
    let excluded_trivial_kind_count =
        filter_trivial_similarity_seeds(&mut seeds, kinds.include_trivial_kinds);
    // Derived members: one seed for each derive input first, so that the count below counts
    // items, as the role counts do, and not compilation copies.
    let mut derive_output = DeriveOutputIndex::new(snap);
    merge_derive_copies(&mut seeds, &mut derive_output, &role_map);
    let excluded_derived = if kinds.include_derived {
        0
    } else {
        let before = seeds.len();
        seeds.retain(|(_, node)| !derive_output.is_builtin_derive_member(node));
        before - seeds.len()
    };

    let mut excluded_by_role = ExcludedByRole::default();
    let mut unknown_role_items = 0;
    let mut seed_roles = HashMap::with_capacity(seeds.len());
    seeds.retain(|(id, _)| {
        let role = role_map.role_of_node(*id);
        if !roles.admits(role) {
            excluded_by_role.record(role);
            return false;
        }
        if role == CodeRole::Unknown {
            unknown_role_items += 1;
        }
        seed_roles.insert(*id, role);
        true
    });
    Ok(SimilaritySeedEnumeration {
        seeds,
        roles: seed_roles,
        excluded_trivial_kind_count,
        excluded_derived,
        excluded_by_role,
        unknown_role_items,
    })
}

/// Keep one seed for each built-in derive member: the copies that the compilations of one file
/// write for the same derive input (see [`crate::derived`]). The kept copy is the one whose role
/// ranks highest, so the lib copy stands for its lib-test copy; on a tie, the lowest node id.
fn merge_derive_copies(
    seeds: &mut Vec<(NodeId, Node)>,
    derive_output: &mut DeriveOutputIndex<'_>,
    roles: &RoleMap,
) {
    let mut kept: HashMap<DeriveCopyKey, usize> = HashMap::new();
    let mut dropped = vec![false; seeds.len()];
    for position in 0..seeds.len() {
        let Some(key) = derive_output.derive_copy_key(&seeds[position].1) else {
            continue;
        };
        match kept.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(position);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let current = *entry.get();
                let rank = |index: usize| roles.role_of_node(seeds[index].0).precedence();
                if rank(position) > rank(current) {
                    dropped[current] = true;
                    entry.insert(position);
                } else {
                    dropped[position] = true;
                }
            }
        }
    }
    let mut position = 0;
    seeds.retain(|_| {
        let keep = !dropped[position];
        position += 1;
        keep
    });
}

fn is_trivial_semantic_overlap_kind(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::EnumVariant | ItemKind::AssocConst | ItemKind::AssocType
    )
}

fn filter_trivial_similarity_seeds(
    seeds: &mut Vec<(NodeId, Node)>,
    include_trivial_kinds: bool,
) -> usize {
    if include_trivial_kinds {
        return 0;
    }

    let before = seeds.len();
    seeds.retain(|(_, node)| {
        !node
            .item_kind
            .map_or(false, is_trivial_semantic_overlap_kind)
    });
    before - seeds.len()
}

#[cfg(test)]
#[path = "../tests/semantic_tests.rs"]
mod tests;
