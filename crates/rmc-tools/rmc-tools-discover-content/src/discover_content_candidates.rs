//! Content result fusion, filters, role selection, and chunk-to-node mapping.

use super::candidates::{
    candidate_from_node, capped_preview_from_text, first_doc_line, lookup_signature,
};
use super::navigation::{line_range_to_byte_span, node_matches_scope};
use super::response::stale_bm25_diagnostic;
use super::{
    DISCOVER_PREVIEW_MAX_CHARS, DiscoverCandidate, DiscoverDiagnostic, DiscoverMatch,
    DiscoverTarget, MatchSource, MatchStrength, ScoreKind, round_score,
};
use crate::params::{ByContentKind, ByContentParams};
use crate::response::{parse_item_kind_filter, v2_internal_error as internal_error};
use crate::similarity::read_preview;
use rmc_engine_search::fusion::{Ranked, rrf_fuse};

/// Reciprocal-rank fusion damping constant for hybrid `by_content` (top-50 BM25 + semantic legs).
///
/// A sharper `k = 10` (instead of the web-scale `60`) preserves genuine top-10 consensus between
/// BM25 and semantic while preventing deep rank-20/30 overlap from burying a rank-1 hit from
/// either leg.
const HYBRID_RRF_K: f32 = 10.0;

/// The key of one hybrid row: a graph item, or a keyword-only BM25 chunk (by its BM25 position).
/// Both kinds fuse in one `rrf_fuse` call, so a keyword row keeps its place in the BM25 order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum HybridKey {
    Item(NodeId),
    Chunk(usize),
}
use rmc_graph_codemap::{SeedHit, resolve_hit_to_item, resolve_hit_to_node};
use rmc_graph_model::{ItemKind, Node, NodeId, NodeKind};
use rmc_graph_query::prelude::SnapshotFunctionsExt;
use rmc_graph_similarity::{CodeRole, ExcludedByRole, NodeHit, RoleFilter, RoleMap, role_of_lines};
use rmc_graph_store::OpenedSnapshot;
use rmc_tools_common::declaration::{DeclarationRenderer, declaration_header};
use rmc_tools_common::source_roots::{PathCodeRole, WorkspacePackages};
use rmc_tools_common::wire_shape::snake_name;
use rmcp::ErrorData as McpError;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// One BM25 row: the chunk id, the BM25 score, and the chunk.
pub(crate) type Bm25Row = (
    rmc_engine_search::ChunkId,
    f32,
    rmc_engine_search::CodeChunk,
);

/// The role selection of one `by_content` request (`.plans/test-role-filter.md`, step 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentRoles {
    pub(crate) filter: RoleFilter,
    /// The deprecated `filters.test = true`: only test and test-support code. Code whose role is
    /// unknown stays, as everywhere.
    pub(crate) tests_only: bool,
}

impl ContentRoles {
    /// The selection of `params`. `filters.test` is the old test filter: it applies only when
    /// `include_tests` is absent, and it gives a diagnostic that names the new parameter.
    pub(crate) fn from_params(params: &ByContentParams) -> (Self, Option<String>) {
        let legacy = params.filters.test;
        let include_tests = params.include_tests.or(legacy).unwrap_or(false);
        let tests_only = params.include_tests.is_none() && legacy == Some(true);
        let diagnostic = legacy.map(|test| {
            let reading = if params.include_tests.is_some() {
                "ignored, because include_tests is set".to_string()
            } else if test {
                "read as: only test and test-support code".to_string()
            } else {
                "read as include_tests=false".to_string()
            };
            format!(
                "filters.test is deprecated; use include_tests (filters.test={test} is {reading})"
            )
        });
        let selection = Self {
            filter: RoleFilter {
                include_tests,
                include_examples: params.include_examples.unwrap_or(false),
            },
            tests_only,
        };
        (selection, diagnostic)
    }

    /// Whether a row of `role` is a result.
    pub(crate) fn admits(self, role: CodeRole) -> bool {
        self.filter.admits(role)
            && (!self.tests_only
                || matches!(
                    role,
                    CodeRole::Test | CodeRole::TestSupport | CodeRole::Unknown
                ))
    }
}

/// Path-rule fallback classifier for files not known to a snapshot (kNN fix 6.3).
///
/// Active only when the snapshot is stale or missing (`packages: Some(...)`). On a fresh snapshot
/// `packages` is `None`, because the fresh `RoleMap` already knows every compiled file and any
/// uncompiled file is genuinely `CodeRole::Unknown`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FallbackRoles<'a> {
    pub(crate) packages: Option<&'a WorkspacePackages>,
}

impl<'a> FallbackRoles<'a> {
    #[cfg(test)]
    pub(crate) const NONE: FallbackRoles<'static> = FallbackRoles { packages: None };

    pub(crate) fn classify_path(self, file: &str) -> CodeRole {
        let Some(packages) = self.packages else {
            return CodeRole::Unknown;
        };
        match packages.path_role_for_file(file) {
            Some(PathCodeRole::Production) => CodeRole::Production,
            Some(PathCodeRole::Test) => CodeRole::Test,
            Some(PathCodeRole::ExampleBench) => CodeRole::ExampleBench,
            None => CodeRole::Unknown,
        }
    }
}

/// Normalize a chunk file path to a workspace-relative `/`-separated string.
pub(crate) fn workspace_relative_path(dir_path: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(dir_path).unwrap_or(path);
    rel.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

/// The candidates of one request, and the rows that the role filter removed. The removed rows are
/// keyword-only BM25 chunks and literal matches that map to no item: rows, not items of the scope.
#[derive(Debug, Default)]
pub(crate) struct ContentRows {
    pub(crate) candidates: Vec<DiscoverCandidate>,
    pub(crate) removed_rows: ExcludedByRole,
    /// Every retrieved row that the role filter removed, by role label: the items (each one
    /// time) and the rows with no item, `production` too under the tests-only selection. The
    /// one-line `role_filter` gives them as hits (on-point slice 1, proposal 7.1.6).
    pub(crate) hidden_hits: HiddenHits,
    /// Kept fallback rows whose role remained `CodeRole::Unknown` after snapshot + path-rule
    /// classification (kNN fix 6.3).
    pub(crate) unknown_role_rows: usize,
    /// The rows that each content filter removed, by its request field (see
    /// [`content_filter_counts`]).
    pub(crate) removed_by_filter: BTreeMap<&'static str, usize>,
    /// Query-relative strength distribution computed over the full ranked `by_content(semantic)`
    /// list before paging (`None` for non-semantic modes or empty semantic results).
    pub(crate) semantic_strength: Option<SemanticStrengthProfile>,
}

/// The retrieved rows that the role filter removed: each item one time, and each row with no
/// item, counted by role label.
#[derive(Debug, Default)]
pub(crate) struct HiddenHits {
    items: HashSet<NodeId>,
    by_role: BTreeMap<&'static str, usize>,
}

impl HiddenHits {
    /// Count a removed row of `role`: an item counts one time (`item`), a row with no item each
    /// time.
    pub(crate) fn record(&mut self, item: Option<NodeId>, role: CodeRole) {
        if item.is_none_or(|item| self.items.insert(item)) {
            *self.by_role.entry(role.label()).or_default() += 1;
        }
    }

    pub(crate) fn into_counts(self) -> BTreeMap<&'static str, usize> {
        self.by_role
    }
}

/// How one BM25 row maps for the role filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentRow {
    /// The representative copy of a graph item ([`RoleMap::representative`]).
    Item {
        representative: NodeId,
        role: CodeRole,
    },
    /// A chunk that maps to no item. `role` is `None` with no fresh role map.
    Chunk { role: Option<CodeRole> },
}

/// Map each BM25 row to an item's representative copy, or to a keyword-only row with the role of
/// its lines (step 1: snapshot `RoleMap`, step 2: package path rule when stale/missing, step 3:
/// `Unknown`).
pub(crate) fn map_content_rows(
    snap: Option<&OpenedSnapshot>,
    roles: Option<&RoleMap>,
    fallback_roles: FallbackRoles<'_>,
    dir_path: &Path,
    rows: &[Bm25Row],
) -> Vec<ContentRow> {
    rows.iter()
        .map(|(_, score, chunk)| {
            let rel_file = workspace_relative_path(dir_path, &chunk.context.file_path);
            let Some(snap) = snap else {
                let role = fallback_roles
                    .packages
                    .map(|_| fallback_roles.classify_path(&rel_file));
                return ContentRow::Chunk { role };
            };
            let lines = (
                chunk.context.line_start as u32,
                chunk.context.line_end as u32,
            );
            let seed_hit = SeedHit {
                file_path: chunk.context.file_path.clone(),
                line_start: lines.0,
                line_end: lines.1,
                score: *score,
            };
            // A hit in a file with no sealed source fact, or in a changed file, is never mapped to
            // a node: it stays a chunk candidate, and the query goes on.
            match resolve_hit_to_node(snap, &seed_hit).ok().flatten() {
                Some(node) => match roles {
                    Some(roles) => {
                        let representative = roles.representative(node);
                        ContentRow::Item {
                            representative,
                            role: roles.role_of_node(representative),
                        }
                    }
                    None => ContentRow::Item {
                        representative: node,
                        role: CodeRole::Unknown,
                    },
                },
                None => {
                    let role = match roles {
                        Some(roles) => {
                            let from_snap = role_of_lines(snap, roles, &rel_file, lines);
                            if from_snap != CodeRole::Unknown {
                                Some(from_snap)
                            } else {
                                Some(fallback_roles.classify_path(&rel_file))
                            }
                        }
                        None => fallback_roles
                            .packages
                            .map(|_| fallback_roles.classify_path(&rel_file)),
                    };
                    ContentRow::Chunk { role }
                }
            }
        })
        .collect()
}

/// The number of distinct rows that `selection` admits: the copies of one item count one time.
pub(crate) fn eligible_content_rows(mapped: &[ContentRow], selection: ContentRoles) -> usize {
    let mut items = HashSet::new();
    let mut chunks = 0;
    for row in mapped {
        match *row {
            ContentRow::Item {
                representative,
                role,
            } if selection.admits(role) => {
                items.insert(representative);
            }
            ContentRow::Chunk { role } if selection.admits(role.unwrap_or(CodeRole::Unknown)) => {
                chunks += 1
            }
            _ => {}
        }
    }
    items.len() + chunks
}

/// Put `role` on the candidate: `details.role`, next to the other details.
pub(crate) fn set_candidate_role(candidate: &mut DiscoverCandidate, role: CodeRole) {
    match candidate.details.as_mut() {
        Some(serde_json::Value::Object(details)) => {
            details.insert("role".to_string(), serde_json::json!(role.label()));
        }
        _ => candidate.details = Some(serde_json::json!({ "role": role.label() })),
    }
}

/// The rows of a `by_content` answer. `item_rows` says what an item row gives besides its name
/// and place: its signature and first doc line, as a lookup row does (on-point output format and
/// kNN fix 6.2), not a multi-line preview.
#[allow(clippy::too_many_arguments)]
pub(crate) fn content_candidates(
    dir_path: &Path,
    snap: Option<&OpenedSnapshot>,
    roles: Option<&RoleMap>,
    fallback_roles: FallbackRoles<'_>,
    packages: &WorkspacePackages,
    selection: ContentRoles,
    params: &ByContentParams,
    bm25_rows: Vec<Bm25Row>,
    semantic_hits: Vec<NodeHit>,
    item_rows: SignatureRows,
    diagnostics: &mut Vec<DiscoverDiagnostic>,
) -> Result<ContentRows, McpError> {
    let workspace_root = rmc_workspace_fs::WorkspaceRoot::open(dir_path).map_err(|error| {
        McpError::invalid_params(
            format!("workspace unavailable: {error}"),
            Some(serde_json::json!({
                "kind": "invalid_value",
                "field": "workspace",
            })),
        )
    })?;
    let workspace = workspace_root.handle();
    let mut out = ContentRows::default();
    // Each keyword-only row with the place of its chunk in the BM25 list, and the item it
    // matched (a const, static or variant) when it matched one.
    let mut bm25_chunk_only: Vec<(usize, Option<NodeId>, DiscoverCandidate)> = Vec::new();
    // On-point slice 5 (root cause 6.10, defect `03 I-4`): an item's BM25 score is the score of
    // its best chunk, and `bm25_node_positions` holds that chunk's place in the BM25 list.
    let mut bm25_node_scores: HashMap<NodeId, f32> = HashMap::new();
    let mut bm25_node_positions: HashMap<NodeId, usize> = HashMap::new();
    let mut node_roles: HashMap<NodeId, CodeRole> = HashMap::new();
    // Defensive staleness net: a chunk whose file no longer reads (deleted or
    // rewritten since indexing) must degrade into a staleness diagnostic, not a
    // hard error — discover is read-only and never rebuilds the index.
    let mut stale_chunk_files: Vec<String> = Vec::new();
    let mut declarations = snap.map(|s| DeclarationRenderer::new(s).with_source(true));
    let mapped = map_content_rows(snap, roles, fallback_roles, dir_path, &bm25_rows);
    let rtxn = snap.and_then(|s| s.read_txn().ok());
    for (position, ((_, score, chunk), row)) in bm25_rows.iter().zip(&mapped).enumerate() {
        match *row {
            ContentRow::Item {
                representative,
                role,
            } => {
                if !selection.admits(role) {
                    out.hidden_hits.record(Some(representative), role);
                    continue;
                }
                let best = bm25_node_scores
                    .entry(representative)
                    .or_insert(f32::NEG_INFINITY);
                if *score > *best {
                    *best = *score;
                    bm25_node_positions.insert(representative, position);
                }
                node_roles.insert(representative, role);
            }
            ContentRow::Chunk { role } => {
                let role = role.unwrap_or(CodeRole::Unknown);
                if !selection.admits(role) {
                    out.removed_rows.record(role);
                    out.hidden_hits.record(None, role);
                    continue;
                }
                if role == CodeRole::Unknown {
                    out.unknown_role_rows += 1;
                }
                // kNN fix 6.2: when a snapshot exists and the chunk's file is unchanged, try
                // matching non-callable/non-type items (const, static, macro, variant) to their
                // exact graph node before synthesizing a v2 chunk row.
                let matched_item = match (snap, rtxn.as_ref()) {
                    (Some(s), Some(rtxn)) => {
                        let seed_hit = SeedHit {
                            file_path: chunk.context.file_path.clone(),
                            line_start: chunk.context.line_start as u32,
                            line_end: chunk.context.line_end as u32,
                            score: *score,
                        };
                        resolve_hit_to_item(s, &seed_hit)
                            .ok()
                            .flatten()
                            .map(|id| roles.map_or(id, |roles| roles.representative(id)))
                            .and_then(|id| s.node(rtxn, id).ok().flatten().map(|node| (id, node)))
                    }
                    _ => None,
                };
                if let Some((node_id, node)) = matched_item {
                    let mut candidate =
                        candidate_from_node(&node, MatchSource::Bm25, ScoreKind::Relevance, 0);
                    candidate.match_info.score = Some(*score);
                    candidate.match_info.raw_score = Some(*score);
                    if let (Some(s), Some(decls)) = (snap, declarations.as_mut()) {
                        populate_node_signature_and_doc(
                            s,
                            decls,
                            node_id,
                            &node,
                            item_rows.doc,
                            &mut candidate,
                        );
                    }
                    set_candidate_role(&mut candidate, role);
                    node_roles.insert(node_id, role);
                    bm25_chunk_only.push((position, Some(node_id), candidate));
                    continue;
                }
                match chunk_candidate(&workspace, snap, packages, chunk, *score, 0, item_rows.doc) {
                    Ok(mut candidate) => {
                        set_candidate_role(&mut candidate, role);
                        bm25_chunk_only.push((position, None, candidate));
                    }
                    Err(_) => stale_chunk_files.push(chunk.context.file_path.display().to_string()),
                }
            }
        }
    }
    if !stale_chunk_files.is_empty() {
        stale_chunk_files.sort();
        stale_chunk_files.dedup();
        let workspace_label = dir_path.display().to_string();
        diagnostics.push(stale_bm25_diagnostic(
            &workspace_label,
            None,
            format!(
                "BM25 index references files that no longer match the workspace ({}); run workspace(action=\"prepare\", target=\"bm25\", force_rebuild=true) for this workspace",
                stale_chunk_files.join(", ")
            ),
        ));
    }
    // The KNN leg already removed the roles that the filter does not admit before its scan; the
    // deprecated tests-only selection is applied here. Its hits are representative copies.
    let semantic_hits: Vec<NodeHit> = semantic_hits
        .into_iter()
        .filter(|hit| {
            let admitted = selection.admits(hit.role);
            if !admitted {
                let item = roles.map_or(hit.node_id, |roles| roles.representative(hit.node_id));
                out.hidden_hits.record(Some(item), hit.role);
            }
            admitted
        })
        .map(|mut hit| {
            if let Some(roles) = roles {
                hit.node_id = roles.representative(hit.node_id);
            }
            hit
        })
        .collect();
    for hit in &semantic_hits {
        node_roles.insert(hit.node_id, hit.role);
    }

    let mut candidates = Vec::new();
    match params.kind {
        ByContentKind::Text => {
            // One list: the item rows and the keyword-only rows, each at the place of its best
            // chunk in the BM25 list (the score order).
            let mut placed: Vec<(usize, DiscoverCandidate)> = Vec::new();
            if let Some(snap) = snap {
                placed.extend(node_score_candidates(
                    snap,
                    declarations.as_mut(),
                    bm25_node_scores.into_iter().collect(),
                    &bm25_node_positions,
                    &node_roles,
                    MatchSource::Bm25,
                    ScoreKind::Relevance,
                    1,
                    item_rows.doc,
                )?);
            }
            placed.extend(
                bm25_chunk_only
                    .into_iter()
                    .map(|(position, _, candidate)| (position, candidate)),
            );
            placed.sort_by_key(|(position, _)| *position);
            candidates.extend(placed.into_iter().map(|(_, candidate)| candidate));
        }
        ByContentKind::Semantic => {
            if let Some(snap) = snap {
                candidates.extend(semantic_candidates(snap, semantic_hits, item_rows)?);
            }
        }
        ByContentKind::Hybrid => {
            let (bm25_ranked, semantic_ranked) = hybrid_leg_rankings(
                &bm25_node_scores,
                &bm25_node_positions,
                &bm25_chunk_only,
                &semantic_hits,
            );
            let fused = rrf_fuse(
                bm25_ranked,
                semantic_ranked,
                HYBRID_RRF_K,
                1.0,
                1.0,
                |_, _| (),
            );
            // A keyword-only row renders from its chunk and an item from the snapshot, so a
            // hybrid answer with no snapshot still holds its BM25 rows, in their BM25 order.
            let mut keyword_rows: HashMap<usize, DiscoverCandidate> = bm25_chunk_only
                .into_iter()
                .filter_map(|(position, item, candidate)| {
                    item.is_none().then_some((position, candidate))
                })
                .collect();
            let item_txn = snap
                .map(|snap| snap.read_txn().map(|rtxn| (snap, rtxn)))
                .transpose()
                .map_err(internal_error("read_txn"))?;
            for (rank, fused_hit) in fused.into_iter().enumerate() {
                let mut candidate = match fused_hit.key {
                    HybridKey::Chunk(position) => match keyword_rows.remove(&position) {
                        Some(candidate) => candidate,
                        None => continue,
                    },
                    HybridKey::Item(node_id) => {
                        let Some((snap, rtxn)) = item_txn.as_ref() else {
                            continue;
                        };
                        let Some(node) =
                            snap.node(rtxn, node_id).map_err(internal_error("node"))?
                        else {
                            continue;
                        };
                        let mut candidate = candidate_from_node(
                            &node,
                            MatchSource::Hybrid,
                            ScoreKind::Relevance,
                            rank + 1,
                        );
                        if let Some(decls) = declarations.as_mut() {
                            populate_node_signature_and_doc(
                                snap,
                                decls,
                                node_id,
                                &node,
                                item_rows.doc,
                                &mut candidate,
                            );
                        }
                        let role = node_roles.get(&node_id).copied();
                        set_candidate_role(&mut candidate, role.unwrap_or(CodeRole::Unknown));
                        candidate
                    }
                };
                let (source, fused_from) =
                    hybrid_match_provenance(fused_hit.rank_a, fused_hit.rank_b);
                candidate.match_info.source = source;
                candidate.match_info.score = Some(fused_hit.score);
                candidate.match_info.raw_score = None;
                candidate.match_info.fused_from = fused_from;
                merge_leg_details(&mut candidate.details, hybrid_leg_details(&fused_hit));
                candidates.push(candidate);
            }
        }
        ByContentKind::ExactLiteral => {
            // Exact literal scanning is handled before indexed candidate fusion.
        }
    }
    candidates = deduplicate_content_candidates(candidates);
    out.removed_by_filter = content_filter_counts(params);
    retain_content_filters(snap, &mut candidates, params, &mut out.removed_by_filter);
    for (idx, candidate) in candidates.iter_mut().enumerate() {
        candidate.match_info.rank = idx + 1;
    }
    if matches!(params.kind, ByContentKind::Semantic) {
        out.semantic_strength = assign_semantic_strength(&mut candidates);
    }
    out.candidates = candidates;
    Ok(out)
}

/// Minimum cosine score for a `by_content(semantic)` row to be labeled `strong` (kNN fix 5.4).
/// Stops low-score jargon or off-topic queries from labeling weak noise as `strong`.
pub(crate) const SEMANTIC_STRONG_MIN_SCORE: f32 = 0.05;
/// Minimum share of `top1` for a `by_content(semantic)` row to be labeled `strong`.
pub(crate) const SEMANTIC_STRONG_TOP_RATIO: f32 = 0.85;
/// Maximum `rank10 / top1` ratio for a `by_content(semantic)` list to count as peaked enough to
/// award `strong` (flat plateaus where rank 10 is still >= 70% of rank 1 cap at `related`).
pub(crate) const SEMANTIC_PEAK_RANK10_MAX_RATIO: f32 = 0.70;
/// Minimum cosine score for a `by_content(semantic)` row to be labeled `related`.
pub(crate) const SEMANTIC_RELATED_MIN_SCORE: f32 = 0.03;
/// Minimum share of `top1` for a `by_content(semantic)` row to be labeled `related`.
pub(crate) const SEMANTIC_RELATED_TOP_RATIO: f32 = 0.50;

/// Per-query score distribution summary for `by_content(semantic)` `match.strength` (kNN fix 5.4).
/// Computed once from the full ranked list before `page_list` using only `scores[0]` (`top1`) and
/// `scores.get(9).unwrap_or(0.0)` (`rank10`), so strength is strictly monotonic in score and
/// page-invariant across every `offset` and `limit`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SemanticStrengthProfile {
    pub(crate) top1: f32,
    pub(crate) rank10: f32,
}

impl SemanticStrengthProfile {
    pub(crate) fn from_ranked_scores(scores: &[f32]) -> Self {
        let top1 = scores.first().copied().unwrap_or(0.0);
        let rank10 = scores.get(9).copied().unwrap_or(0.0);
        Self { top1, rank10 }
    }

    pub(crate) fn is_active(self) -> bool {
        self.top1.is_finite() && self.top1 > 0.0
    }

    pub(crate) fn has_clear_peak(self) -> bool {
        self.is_active() && self.rank10 <= self.top1 * SEMANTIC_PEAK_RANK10_MAX_RATIO
    }

    pub(crate) fn strong_min(self) -> Option<f32> {
        self.has_clear_peak()
            .then(|| SEMANTIC_STRONG_MIN_SCORE.max(self.top1 * SEMANTIC_STRONG_TOP_RATIO))
    }

    pub(crate) fn related_min(self) -> Option<f32> {
        self.is_active()
            .then(|| SEMANTIC_RELATED_MIN_SCORE.max(self.top1 * SEMANTIC_RELATED_TOP_RATIO))
    }

    pub(crate) fn classify(self, score: f32) -> MatchStrength {
        if !score.is_finite() || !self.is_active() {
            return MatchStrength::Weak;
        }
        let ratio = score / self.top1;
        if self.has_clear_peak()
            && score >= SEMANTIC_STRONG_MIN_SCORE
            && ratio >= SEMANTIC_STRONG_TOP_RATIO
        {
            MatchStrength::Strong
        } else if score >= SEMANTIC_RELATED_MIN_SCORE && ratio >= SEMANTIC_RELATED_TOP_RATIO {
            MatchStrength::Related
        } else {
            MatchStrength::Weak
        }
    }

    pub(crate) fn to_metadata_value(self) -> Option<serde_json::Value> {
        let related_min = self.related_min()?;
        let rank10 = if self.rank10.is_finite() {
            round_score(self.rank10)
        } else {
            0.0
        };
        Some(
            serde_json::to_value(SemanticStrengthBandsMetadata {
                scale: "query_relative_cosine",
                top1: round_score(self.top1),
                rank10,
                clear_peak: self.has_clear_peak(),
                strong_min: self.strong_min().map(round_score),
                related_min: round_score(related_min),
            })
            .expect("SemanticStrengthBandsMetadata serializes"),
        )
    }
}

/// Wire metadata shape for `by_content(semantic)` `summary.mode_metadata.strength_bands`.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
struct SemanticStrengthBandsMetadata {
    scale: &'static str,
    top1: f64,
    rank10: f64,
    clear_peak: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    strong_min: Option<f64>,
    related_min: f64,
}

/// Assign `match.strength` to every semantic `by_content` candidate over the full ranked list
/// before `page_list`, returning the active strength profile when the list has positive scores.
pub(crate) fn assign_semantic_strength(
    candidates: &mut [DiscoverCandidate],
) -> Option<SemanticStrengthProfile> {
    if candidates.is_empty() {
        return None;
    }
    let scores: Vec<f32> = candidates
        .iter()
        .map(|candidate| candidate.match_info.score.unwrap_or(0.0))
        .collect();
    let profile = SemanticStrengthProfile::from_ranked_scores(&scores);
    for candidate in candidates {
        let score = candidate.match_info.score.unwrap_or(0.0);
        candidate.match_info.strength = Some(profile.classify(score));
    }
    profile.is_active().then_some(profile)
}

/// One row for each item: the copies of one item are merged into their representative before
/// this step, so the key is the item's qualified name, file, and span. Two items with the same
/// qualified name in different places (different semantic owners) stay two rows. A row with no
/// item is keyed by its file and span.
pub(crate) fn deduplicate_content_candidates(
    candidates: Vec<DiscoverCandidate>,
) -> Vec<DiscoverCandidate> {
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| {
            let position = format!(
                "{}:{}:{}",
                candidate.file.as_deref().unwrap_or_default(),
                candidate.span.map_or(0, |span| span.0),
                candidate.span.map_or(0, |span| span.1),
            );
            let key = match candidate.qualified_name.as_deref() {
                Some(name) => format!("item:{name}:{position}"),
                None => format!("chunk:{position}"),
            };
            seen.insert(key)
        })
        .collect()
}

/// The request has a filter that runs after the retrieval: a path, an item kind, a target kind,
/// or a scope. The BM25 window then grows until the page is full of rows that these filters keep.
pub(crate) fn has_content_filters(params: &ByContentParams) -> bool {
    params.filters.path_contains.is_some()
        || !params.filters.item_kinds.is_empty()
        || !params.filters.target_kinds.is_empty()
        || params.scope.is_some()
}

/// The number of distinct BM25 rows that `selection` and the content filters of `params` admit:
/// the copies of one item count one time. With no content filter it is
/// [`eligible_content_rows`]. An item row is tested with its node, as the candidate of the node
/// is; a keyword-only row with its workspace-relative file.
pub(crate) fn eligible_filtered_content_rows(
    snap: Option<&OpenedSnapshot>,
    dir_path: &Path,
    rows: &[Bm25Row],
    mapped: &[ContentRow],
    selection: ContentRoles,
    params: &ByContentParams,
) -> usize {
    if !has_content_filters(params) {
        return eligible_content_rows(mapped, selection);
    }
    let rtxn = snap.and_then(|snapshot| snapshot.read_txn().ok());
    let mut tested = HashSet::new();
    let mut items = 0;
    let mut chunks = 0;
    for ((_, _, chunk), row) in rows.iter().zip(mapped) {
        match *row {
            ContentRow::Item {
                representative,
                role,
            } if selection.admits(role) && tested.insert(representative) => {
                let node = match (snap, rtxn.as_ref()) {
                    (Some(snapshot), Some(rtxn)) => {
                        snapshot.node(rtxn, representative).ok().flatten()
                    }
                    _ => None,
                };
                if node.is_some_and(|node| {
                    content_filters_admit(
                        snap,
                        node.file.as_deref(),
                        node.item_kind,
                        Some(node.qualified_name.as_str()),
                        params,
                    )
                }) {
                    items += 1;
                }
            }
            ContentRow::Chunk { role } if selection.admits(role.unwrap_or(CodeRole::Unknown)) => {
                let file = workspace_relative_path(dir_path, &chunk.context.file_path);
                let (_, item_kind) = chunk_kind(&chunk.context.symbol_kind);
                if content_filters_admit(snap, Some(&file), item_kind, None, params) {
                    chunks += 1;
                }
            }
            _ => {}
        }
    }
    items + chunks
}

/// The content filter that removed a row: the first of the request's filters, in the order
/// `path_contains`, `item_kinds`, `scope`, `target_kinds`, that does not keep it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentFilter {
    PathContains,
    ItemKinds,
    Scope,
    TargetKinds,
}

impl ContentFilter {
    /// The request field of the filter, as `summary.mode_metadata.removed_by_filter` names it.
    pub(crate) fn field(self) -> &'static str {
        match self {
            Self::PathContains => "path_contains",
            Self::ItemKinds => "item_kinds",
            Self::Scope => "scope",
            Self::TargetKinds => "target_kinds",
        }
    }
}

/// The rows that each content filter removed, by its request field. Each filter that the request
/// sets has a count, also when it removed nothing.
pub(crate) fn content_filter_counts(params: &ByContentParams) -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    if params.filters.path_contains.is_some() {
        counts.insert(ContentFilter::PathContains.field(), 0);
    }
    if !params.filters.item_kinds.is_empty() {
        counts.insert(ContentFilter::ItemKinds.field(), 0);
    }
    if params.scope.is_some() {
        counts.insert(ContentFilter::Scope.field(), 0);
    }
    if !params.filters.target_kinds.is_empty() {
        counts.insert(ContentFilter::TargetKinds.field(), 0);
    }
    counts
}

/// Keep the candidates that the content filters admit, and count the removed ones in `removed`
/// by the filter that removed them.
pub(crate) fn retain_content_filters(
    snap: Option<&OpenedSnapshot>,
    candidates: &mut Vec<DiscoverCandidate>,
    params: &ByContentParams,
    removed: &mut BTreeMap<&'static str, usize>,
) {
    candidates.retain(|candidate| {
        match candidate_content_filter_rejection(snap, candidate, params) {
            Some(filter) => {
                *removed.entry(filter.field()).or_default() += 1;
                false
            }
            None => true,
        }
    });
}

fn candidate_content_filter_rejection(
    snap: Option<&OpenedSnapshot>,
    candidate: &DiscoverCandidate,
    params: &ByContentParams,
) -> Option<ContentFilter> {
    content_filter_rejection(
        snap,
        candidate.file.as_deref(),
        candidate.item_kind,
        candidate.qualified_name.as_deref(),
        params,
    )
}

/// The content filters of `params` for one row: its file, its item kind, and its qualified name
/// (a row with no name is no item, so a scope or a target-kind filter removes it).
fn content_filters_admit(
    snap: Option<&OpenedSnapshot>,
    file: Option<&str>,
    item_kind: Option<ItemKind>,
    qualified_name: Option<&str>,
    params: &ByContentParams,
) -> bool {
    content_filter_rejection(snap, file, item_kind, qualified_name, params).is_none()
}

/// The first content filter of `params` that removes one row, or `None` when every filter keeps
/// it.
fn content_filter_rejection(
    snap: Option<&OpenedSnapshot>,
    file: Option<&str>,
    item_kind: Option<ItemKind>,
    qualified_name: Option<&str>,
    params: &ByContentParams,
) -> Option<ContentFilter> {
    if let Some(path_contains) = params.filters.path_contains.as_deref()
        && !file.is_some_and(|file| file.contains(path_contains))
    {
        return Some(ContentFilter::PathContains);
    }
    if !params.filters.item_kinds.is_empty()
        && !params
            .filters
            .item_kinds
            .iter()
            .any(|label| parse_item_kind_filter(Some(label.as_str())).ok().flatten() == item_kind)
    {
        return Some(ContentFilter::ItemKinds);
    }

    let target_filter = (!params.filters.target_kinds.is_empty()).then(|| {
        params
            .filters
            .target_kinds
            .iter()
            .map(|kind| kind.as_str().to_string())
            .collect::<Vec<_>>()
    });
    let resolved_node = snap.and_then(|snapshot| {
        qualified_name.and_then(|name| {
            let resolved = match target_filter.as_deref() {
                Some(kinds) => {
                    rmc_graph_query::resolve::resolve_qualified_name_with_node_for_target_kinds(
                        snapshot, name, kinds,
                    )
                }
                None => rmc_graph_query::resolve::resolve_qualified_name_with_node(snapshot, name),
            };
            resolved.ok().flatten().map(|(_, node)| node)
        })
    });
    if params.scope.is_some()
        && !resolved_node
            .as_ref()
            .is_some_and(|node| node_matches_scope(node, params.scope.as_ref()))
    {
        return Some(ContentFilter::Scope);
    }

    let target_kind = resolved_node
        .as_ref()
        .and_then(|node| owning_target_kind(snap, node));
    if !params.filters.target_kinds.is_empty()
        && !target_kind.as_deref().is_some_and(|kind| {
            params
                .filters
                .target_kinds
                .iter()
                .any(|wanted| wanted.as_str() == kind)
        })
    {
        return Some(ContentFilter::TargetKinds);
    }
    // Test code is selected by the role filter (`include_tests`, and the deprecated
    // `filters.test` through `ContentRoles`), never by names or paths here.
    None
}

fn owning_target_kind(snap: Option<&OpenedSnapshot>, node: &Node) -> Option<String> {
    if node.kind == NodeKind::Crate {
        return node
            .crate_target_kind
            .clone()
            .or_else(|| Some("unknown".to_string()));
    }
    let snapshot = snap?;
    let crate_id = node.crate_id?;
    let rtxn = snapshot.read_txn().ok()?;
    snapshot
        .node(&rtxn, crate_id)
        .ok()
        .flatten()
        .and_then(|crate_node| crate_node.crate_target_kind)
        .or_else(|| Some("unknown".to_string()))
}

/// The two ranked legs of a hybrid fusion. `rrf_fuse` ranks each leg by its input order, so the
/// BM25 leg is the text mode's list: every row at its BM25 position (best first), an item at its
/// best chunk, a matched const, static or variant as an item, and a keyword-only chunk as a
/// chunk key. The semantic leg keeps the KNN order. A key that shows again later in a leg is
/// dropped, so it does not move the ranks after it.
pub(crate) fn hybrid_leg_rankings(
    bm25_node_scores: &HashMap<NodeId, f32>,
    bm25_node_positions: &HashMap<NodeId, usize>,
    bm25_chunk_only: &[(usize, Option<NodeId>, DiscoverCandidate)],
    semantic_hits: &[NodeHit],
) -> (Vec<Ranked<HybridKey, ()>>, Vec<Ranked<HybridKey, ()>>) {
    let mut bm25: Vec<(usize, HybridKey, f32)> = bm25_node_scores
        .iter()
        .filter_map(|(node_id, score)| {
            let position = *bm25_node_positions.get(node_id)?;
            Some((position, HybridKey::Item(*node_id), *score))
        })
        .collect();
    bm25.extend(bm25_chunk_only.iter().map(|(position, item, candidate)| {
        let key = item.map_or(HybridKey::Chunk(*position), HybridKey::Item);
        let score = candidate.match_info.raw_score.unwrap_or_default();
        (*position, key, score)
    }));
    bm25.sort_by_key(|(position, ..)| *position);
    let mut seen = HashSet::new();
    let bm25_ranked = bm25
        .into_iter()
        .filter(|(_, key, _)| seen.insert(*key))
        .map(|(_, key, raw_score)| Ranked {
            key,
            raw_score,
            payload: (),
        })
        .collect();
    let mut seen = HashSet::new();
    let semantic_ranked = semantic_hits
        .iter()
        .filter(|hit| seen.insert(hit.node_id))
        .map(|hit| Ranked {
            key: HybridKey::Item(hit.node_id),
            raw_score: hit.score,
            payload: (),
        })
        .collect();
    (bm25_ranked, semantic_ranked)
}

/// Add the leg fields of a hybrid row to its `details`, keeping the fields already there (a
/// synthesized row's `resolved: false`, the row's `role`).
fn merge_leg_details(details: &mut Option<serde_json::Value>, legs: serde_json::Value) {
    let serde_json::Value::Object(legs) = legs else {
        return;
    };
    match details {
        Some(serde_json::Value::Object(existing)) => existing.extend(legs),
        _ => *details = Some(serde_json::Value::Object(legs)),
    }
}

/// Per-match provenance for a hybrid fusion result, derived purely from which
/// retrieval legs actually contributed to the fused hit.
///
/// `match.source` reports the EFFECTIVE retrieval source, not the requested
/// mode: only a hit ranked by both legs is `hybrid`; a hit ranked by a single
/// leg reports that leg. This applies uniformly regardless of WHY the other
/// leg contributed nothing (missing/stale index, zero embedded items, or
/// simply no hits for this query) — the requested mode is preserved
/// separately in `summary.mode_metadata.requested_mode`.
pub(crate) fn hybrid_match_provenance(
    bm25_rank: Option<usize>,
    semantic_rank: Option<usize>,
) -> (MatchSource, Vec<MatchSource>) {
    match (bm25_rank, semantic_rank) {
        (Some(_), Some(_)) => (
            MatchSource::Hybrid,
            vec![MatchSource::Bm25, MatchSource::VectorItem],
        ),
        (Some(_), None) => (MatchSource::Bm25, vec![MatchSource::Bm25]),
        (None, Some(_)) => (MatchSource::VectorItem, vec![MatchSource::VectorItem]),
        // Unreachable from rrf_fuse (every fused hit carries at least one leg
        // rank); keep the fused label with no contributions rather than
        // inventing one.
        (None, None) => (MatchSource::Hybrid, Vec::new()),
    }
}

/// The `details` of a hybrid row: the rank and the score of each leg that found the row.
/// `match` already gives the fused values (`score`, `rank`, and the effective `source`), and
/// `summary.mode_metadata.requested_mode` gives the mode, so the details do not repeat them. A
/// leg that did not find the row gives no field, not a null.
pub(crate) fn hybrid_leg_details<K, P>(
    fused: &rmc_engine_search::fusion::Fused<K, P>,
) -> serde_json::Value {
    let mut details = serde_json::Map::new();
    for (rank_key, score_key, rank, score) in [
        ("bm25_rank", "bm25_score", fused.rank_a, fused.score_a),
        (
            "semantic_rank",
            "semantic_score",
            fused.rank_b,
            fused.score_b,
        ),
    ] {
        if let Some(rank) = rank {
            details.insert(rank_key.to_string(), serde_json::json!(rank));
        }
        if let Some(score) = score {
            details.insert(
                score_key.to_string(),
                serde_json::json!(super::round_score(score)),
            );
        }
    }
    serde_json::Value::Object(details)
}

/// Populate `signature` and optional `doc` on a graph-backed candidate using the shared
/// `DeclarationRenderer` (which checks `snap.line_to_byte(file)` per file so unchanged files on a
/// stale snapshot read exact source headers and changed files fall back to the graph signature).
fn populate_node_signature_and_doc(
    snap: &OpenedSnapshot,
    declarations: &mut DeclarationRenderer<'_>,
    node_id: NodeId,
    node: &Node,
    include_doc: bool,
    candidate: &mut DiscoverCandidate,
) {
    let function = snap.function_signature(node_id).ok().flatten();
    if let Some(signature) = declarations.signature(node, function.as_ref()) {
        candidate.signature = Some(serde_json::Value::String(signature));
    }
    if include_doc {
        candidate.doc = first_doc_line(node);
    }
}

/// The item rows of the text mode, each with the place of its best chunk in the BM25 list
/// (`positions`), in that order (the score order; ties by node id).
#[allow(clippy::too_many_arguments)]
fn node_score_candidates(
    snap: &OpenedSnapshot,
    mut declarations: Option<&mut DeclarationRenderer<'_>>,
    mut scores: Vec<(NodeId, f32)>,
    positions: &HashMap<NodeId, usize>,
    roles: &HashMap<NodeId, CodeRole>,
    source: MatchSource,
    score_kind: ScoreKind,
    rank_base: usize,
    include_doc: bool,
) -> Result<Vec<(usize, DiscoverCandidate)>, McpError> {
    let position = |node: &NodeId| positions.get(node).copied().unwrap_or(usize::MAX);
    scores.sort_by(|a, b| {
        position(&a.0)
            .cmp(&position(&b.0))
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.0.as_bytes().cmp(b.0.as_bytes()))
    });
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut out = Vec::new();
    for (idx, (node_id, score)) in scores.into_iter().enumerate() {
        let Some(node) = snap.node(&rtxn, node_id).map_err(internal_error("node"))? else {
            continue;
        };
        let mut candidate = candidate_from_node(&node, source, score_kind, rank_base + idx);
        candidate.match_info.score = Some(score);
        candidate.match_info.raw_score = Some(score);
        if let Some(decls) = declarations.as_deref_mut() {
            populate_node_signature_and_doc(
                snap,
                decls,
                node_id,
                &node,
                include_doc,
                &mut candidate,
            );
        }
        set_candidate_role(
            &mut candidate,
            roles.get(&node_id).copied().unwrap_or(CodeRole::Unknown),
        );
        out.push((position(&node_id), candidate));
    }
    Ok(out)
}

/// The candidates of the semantic leg, each with the role of its hit, and its signature and
/// first doc line (`rows`).
fn semantic_candidates(
    snap: &OpenedSnapshot,
    hits: Vec<NodeHit>,
    rows: SignatureRows,
) -> Result<Vec<DiscoverCandidate>, McpError> {
    let roles: HashMap<(String, String, (u32, u32)), CodeRole> = hits
        .iter()
        .map(|hit| {
            (
                (hit.qualified_name.clone(), hit.file.clone(), hit.span),
                hit.role,
            )
        })
        .collect();
    let mut candidates =
        node_hit_signature_candidates(snap, hits, MatchSource::VectorItem, 1, rows)?;
    for candidate in &mut candidates {
        let role = candidate
            .qualified_name
            .clone()
            .zip(candidate.file.clone())
            .zip(candidate.span)
            .and_then(|((name, file), span)| roles.get(&(name, file, span)).copied())
            .unwrap_or(CodeRole::Unknown);
        set_candidate_role(candidate, role);
    }
    Ok(candidates)
}

pub fn node_hit_candidates(
    snap: &OpenedSnapshot,
    _dir_path: &Path,
    hits: Vec<NodeHit>,
    source: MatchSource,
    rank_base: usize,
) -> Result<Vec<DiscoverCandidate>, McpError> {
    node_hit_rows(snap, hits, source, rank_base, None)
}

/// What a similarity row says of its item besides its name and place: the `preview` (the first
/// lines of its code, `by_content`), or, for `similar_to`, the lookup row's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureRows {
    /// The signature may be read from the source (the snapshot is fresh).
    pub fresh: bool,
    /// The row gives its first doc line (`doc`); `summary: true` leaves it out.
    pub doc: bool,
}

/// The rows of `similar_to` (on-point slice 6c; proposal 7.8, a signature in every row): each row
/// gives its `signature` (the one declaration renderer) and its first doc line, `doc`, as a lookup
/// row does, in place of a `preview` of its first source lines. That preview gave three doc lines
/// and no declaration for a documented item, and the declaration with two body lines for an
/// undocumented one; the body is one `observe` `show_body` away.
pub fn node_hit_signature_candidates(
    snap: &OpenedSnapshot,
    hits: Vec<NodeHit>,
    source: MatchSource,
    rank_base: usize,
    rows: SignatureRows,
) -> Result<Vec<DiscoverCandidate>, McpError> {
    node_hit_rows(snap, hits, source, rank_base, Some(rows))
}

fn node_hit_rows(
    snap: &OpenedSnapshot,
    hits: Vec<NodeHit>,
    source: MatchSource,
    rank_base: usize,
    signatures: Option<SignatureRows>,
) -> Result<Vec<DiscoverCandidate>, McpError> {
    let rtxn = snap.read_txn().map_err(internal_error("read_txn"))?;
    let mut out = Vec::new();
    for (idx, hit) in hits.into_iter().enumerate() {
        let Some(node) = snap
            .node(&rtxn, hit.node_id)
            .map_err(internal_error("node"))?
        else {
            continue;
        };
        let mut candidate =
            candidate_from_node(&node, source, ScoreKind::Similarity, rank_base + idx);
        candidate.match_info.score = Some(hit.score);
        candidate.match_info.raw_score = Some(hit.score);
        match signatures {
            None => {
                candidate.preview =
                    capped_preview_from_text(&read_preview(snap, &hit.file, hit.span));
            }
            Some(rows) => {
                candidate.signature = lookup_signature(snap, rows.fresh, hit.node_id, &node)?
                    .map(serde_json::Value::String);
                if rows.doc {
                    candidate.doc = first_doc_line(&node);
                }
            }
        }
        out.push(candidate);
    }
    Ok(out)
}

/// Map a BM25 chunk's `symbol_kind` string into the envelope-v2 `(NodeKind, Option<ItemKind>)`
/// vocabulary (kNN fix 6.2).
pub(crate) fn chunk_kind(symbol_kind: &str) -> (NodeKind, Option<ItemKind>) {
    let normalized = snake_name(symbol_kind.trim());
    match normalized.as_str() {
        "function" | "fn" => (NodeKind::Item, Some(ItemKind::Function)),
        "method" => (NodeKind::Item, Some(ItemKind::Method)),
        "assoc_function" => (NodeKind::Item, Some(ItemKind::AssocFunction)),
        "struct" => (NodeKind::Item, Some(ItemKind::Struct)),
        "enum" => (NodeKind::Item, Some(ItemKind::Enum)),
        "enum_variant" => (NodeKind::Item, Some(ItemKind::EnumVariant)),
        "union" => (NodeKind::Item, Some(ItemKind::Union)),
        "trait" => (NodeKind::Item, Some(ItemKind::Trait)),
        "type" | "type_alias" => (NodeKind::Item, Some(ItemKind::TypeAlias)),
        "assoc_type" => (NodeKind::Item, Some(ItemKind::AssocType)),
        "foreign_type" => (NodeKind::Item, Some(ItemKind::ForeignType)),
        "const" => (NodeKind::Item, Some(ItemKind::Const)),
        "assoc_const" => (NodeKind::Item, Some(ItemKind::AssocConst)),
        "static" => (NodeKind::Item, Some(ItemKind::Static)),
        "macro" | "macro_def" => (NodeKind::Item, Some(ItemKind::MacroDef)),
        "module" | "mod" => (NodeKind::Module, None),
        _ => (NodeKind::Item, None),
    }
}

/// Resolve the best crate name for a fallback chunk when no graph node matched:
/// 1. the Cargo package owning `file` via [`WorkspacePackages`];
/// 2. a single crate in `snap` (for workspaces without a `Cargo.toml`, e.g. explicit unit inputs).
fn fallback_crate_name(
    file: &str,
    packages: &WorkspacePackages,
    snap: Option<&OpenedSnapshot>,
) -> Option<String> {
    if let Some(name) = packages.crate_name_for_file(file) {
        return Some(name.to_owned());
    }
    let snap = snap?;
    let rtxn = snap.read_txn().ok()?;
    let mut crate_names: Vec<String> = rtxn
        .nodes()
        .ok()?
        .filter_map(Result::ok)
        .filter(|(_, node)| node.kind == NodeKind::Crate)
        .map(|(_, node)| node.qualified_name)
        .collect();
    crate_names.sort();
    crate_names.dedup();
    (crate_names.len() == 1).then(|| crate_names.remove(0))
}

/// Synthesize a v2 `qualified_name` for an unmatched BM25 chunk from its crate name, non-`"crate"`
/// `module_path` (or file-derived module segments when empty), and `symbol_name`.
pub(crate) fn synthesized_qualified_name(
    file: &str,
    chunk: &rmc_engine_search::CodeChunk,
    packages: &WorkspacePackages,
    snap: Option<&OpenedSnapshot>,
) -> String {
    let file_norm = file.replace('\\', "/");
    let crate_name = fallback_crate_name(&file_norm, packages, snap);
    let symbol = chunk.context.symbol_name.trim();
    if symbol.contains("::")
        && crate_name
            .as_deref()
            .is_some_and(|c| symbol.starts_with(&format!("{c}::")))
    {
        return symbol.to_owned();
    }
    let mut segments: Vec<String> = Vec::new();
    if !chunk.context.module_path.is_empty() {
        let mut iter = chunk
            .context
            .module_path
            .iter()
            .map(|s| s.as_str())
            .peekable();
        if iter.peek() == Some(&"crate") {
            iter.next();
        }
        let is_lib_root = file_norm == "src/lib.rs" || file_norm.ends_with("/src/lib.rs");
        let is_main_root = file_norm == "src/main.rs" || file_norm.ends_with("/src/main.rs");
        if (is_lib_root && iter.peek() == Some(&"lib"))
            || (is_main_root && iter.peek() == Some(&"main"))
        {
            iter.next();
        }
        for seg in iter {
            let trimmed = seg.trim();
            if !trimmed.is_empty() && trimmed != "crate" {
                segments.push(trimmed.to_owned());
            }
        }
    } else {
        // Derive module segments from the file path inside its package.
        let rel_in_pkg = packages
            .package_for_file(&file_norm)
            .map_or(file_norm.as_str(), |(_, rel)| rel);
        let stripped = rel_in_pkg
            .strip_prefix("src/")
            .or_else(|| rel_in_pkg.strip_prefix("tests/"))
            .or_else(|| rel_in_pkg.strip_prefix("examples/"))
            .or_else(|| rel_in_pkg.strip_prefix("benches/"))
            .unwrap_or(rel_in_pkg);
        for part in stripped.split('/') {
            let clean = part.strip_suffix(".rs").unwrap_or(part);
            if !clean.is_empty() && !matches!(clean, "lib" | "main" | "mod") {
                segments.push(clean.to_owned());
            }
        }
    }
    if let Some(crate_name) = crate_name
        && segments.first().map(String::as_str) != Some(crate_name.as_str())
    {
        segments.insert(0, crate_name);
    }
    if !symbol.is_empty() {
        let is_module = matches!(
            chunk
                .context
                .symbol_kind
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "module" | "mod"
        );
        if !(is_module && segments.last().map(String::as_str) == Some(symbol)) {
            segments.push(symbol.to_owned());
        }
    }
    if segments.is_empty() {
        file_norm
    } else {
        segments.join("::")
    }
}

/// One-line declaration signature derived from a chunk's source text (kNN fix 6.2).
fn chunk_signature(content: &str, item_kind: Option<ItemKind>) -> Option<String> {
    let header = declaration_header(content, item_kind).or_else(|| {
        content
            .lines()
            .map(str::trim)
            .find(|line| {
                !line.is_empty()
                    && !line.starts_with("//")
                    && !line.starts_with("/*")
                    && !line.starts_with('*')
                    && !line.starts_with("#[")
                    && !line.starts_with("#![")
            })
            .or_else(|| content.lines().map(str::trim).find(|line| !line.is_empty()))
            .map(str::to_owned)
    })?;
    let one_line: String = header
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(DISCOVER_PREVIEW_MAX_CHARS)
        .collect();
    (!one_line.is_empty()).then_some(one_line)
}

/// Extract leading Rust visibility keyword from a one-line declaration header,
/// normalized via `normalize_written_visibility`.
fn chunk_visibility(signature: Option<&str>) -> Option<String> {
    let after_pub = signature?.trim_start().strip_prefix("pub")?;
    let trimmed = after_pub.trim_start();
    if let Some(rest) = trimmed.strip_prefix('(') {
        let end = rest.find(')')?;
        let raw = format!("pub({})", &rest[..end]);
        return rmc_tools_common::declaration::normalize_written_visibility(Some(&raw));
    }
    after_pub
        .starts_with(char::is_whitespace)
        .then(|| "pub".to_owned())
}

/// First non-empty doc line of a chunk, from its stored docstring or leading `///` / `//!` lines.
fn chunk_first_doc_line(chunk: &rmc_engine_search::CodeChunk) -> Option<String> {
    let clean_doc = |raw: &str| -> Option<String> {
        for line in raw.lines() {
            let trimmed = line.trim();
            let stripped = trimmed
                .strip_prefix("///")
                .or_else(|| trimmed.strip_prefix("//!"))
                .or_else(|| trimmed.strip_prefix("/**"))
                .or_else(|| trimmed.strip_prefix('*'))
                .unwrap_or(trimmed)
                .trim_end_matches("*/")
                .trim();
            if !stripped.is_empty() {
                return Some(stripped.chars().take(DISCOVER_PREVIEW_MAX_CHARS).collect());
            }
        }
        None
    };
    if let Some(doc) = chunk.context.docstring.as_deref().and_then(clean_doc) {
        return Some(doc);
    }
    for line in chunk.content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("#[") || trimmed.starts_with("#![") {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("///")
            .or_else(|| trimmed.strip_prefix("//!"))
        {
            let text = rest.trim();
            if !text.is_empty() {
                return Some(text.chars().take(DISCOVER_PREVIEW_MAX_CHARS).collect());
            }
            continue;
        }
        break;
    }
    None
}

/// Build an envelope-v2 candidate from a BM25 chunk when no graph node matched (changed/new file
/// on a stale snapshot, or no snapshot at all; kNN fix 6.2).
fn chunk_candidate(
    workspace: &rmc_workspace_fs::WorkspaceFs,
    snap: Option<&OpenedSnapshot>,
    packages: &WorkspacePackages,
    chunk: &rmc_engine_search::CodeChunk,
    score: f32,
    rank: usize,
    include_doc: bool,
) -> Result<DiscoverCandidate, McpError> {
    let (file, byte_start, byte_end) = line_range_to_byte_span(
        workspace,
        &chunk.context.file_path,
        chunk.context.line_start as u32,
        chunk.context.line_end as u32,
    )?;
    let (node_kind, item_kind) = chunk_kind(&chunk.context.symbol_kind);
    let qualified_name = synthesized_qualified_name(&file, chunk, packages, snap);
    let signature = chunk_signature(&chunk.content, item_kind);
    let visibility = chunk_visibility(signature.as_deref());
    let doc = include_doc.then(|| chunk_first_doc_line(chunk)).flatten();
    let display_name =
        (!chunk.context.symbol_name.is_empty()).then(|| chunk.context.symbol_name.clone());
    Ok(DiscoverCandidate {
        declaration_node_id: None,
        target: DiscoverTarget {
            qualified_name: None,
            file: Some(file.clone()),
            byte_start: Some(byte_start),
            byte_end: Some(byte_end),
        },
        qualified_name: Some(qualified_name),
        display_name,
        kind: Some(node_kind),
        item_kind,
        target_kind: None,
        file: Some(file),
        line_start: Some(chunk.context.line_start as u32),
        line_end: Some(chunk.context.line_end as u32),
        span: Some((byte_start, byte_end)),
        visibility,
        signature: signature.map(serde_json::Value::String),
        doc,
        module_file: None,
        semantic_facts: None,
        details: Some(serde_json::json!({ "resolved": false })),
        match_info: DiscoverMatch {
            source: MatchSource::Bm25,
            score: Some(score),
            raw_score: Some(score),
            strength: None,
            rank,
            fused_from: Vec::new(),
            score_kind: ScoreKind::Relevance,
            source_shown: false,
        },
        preview: None,
    })
}

#[cfg(test)]
#[path = "../tests/discover_content_candidates_tests.rs"]
mod tests;
