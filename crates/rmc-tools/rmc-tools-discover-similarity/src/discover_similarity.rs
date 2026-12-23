//! Similar-item and cluster discovery with scan cost bounds.

use super::candidates::candidate_from_similarity_item;
use super::content_candidates::{SignatureRows, node_hit_signature_candidates};
use super::content_search::embedding_generator_for_backend;
use super::declarations::push_scope_declarations;
use super::navigation::resolve_navigation_target_in;
use super::response::{
    append_semantic_readiness_diagnostics, empty_response, push_role_filter_diagnostic,
    requires_hypergraph_response, response_with_candidates, serialize_error,
};
use super::{
    ClusterOverview, CostCap, DiscoverDiagnostic, DiscoverResponse, DiscoverSummary, MatchSource,
    MatchStrength, ScoreKind, StructuralAggregate, round_score,
};
use crate::params::{
    ClusterOutputMode, ClusterParams, ClusterPurpose, ClusterSubstrate, DiscoverScope,
    SimilarToParams,
};
use crate::response::{ListMeta, ListPage, ReadWorkReport, ReadWorkStatus, page_list};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{ItemKind, NodeKind};
use rmc_graph_query::model::{SimilarityCluster, SimilarityItem};
use rmc_graph_similarity::semantic::estimate_semantic_overlap_cost;
use rmc_graph_similarity::{
    CodeRole, DEFAULT_MAX_SCORED_PAIRS, KnnOptions, MissingPolicy, NodeHit, Purpose, RoleFilter,
    SemanticOverlapOptions, SemanticOverlapsRun, knn_scope_counts, similar_to_node,
};
use rmc_runtime::SearchRuntimeCache;
use rmc_tools_common::wire_shape::{RoleNode, snake_name};
use rmcp::ErrorData as McpError;
use std::path::Path;

pub async fn similar_to(
    directory: &str,
    root: &rmc_workspace_fs::WorkspaceFs,
    dir_path: &Path,
    backend: &EmbeddingBackend,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: SimilarToParams,
    page: ListPage,
    search_cache: Option<&SearchRuntimeCache>,
) -> Result<DiscoverResponse, McpError> {
    let requested_kind = parse_similar_to_item_kind(params.item_kind.as_deref())?;
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response("similar_to", directory, page));
    };
    let (role_filter, _) =
        RoleFilter::from_request(params.include_tests, params.include_examples, None);
    // On-point slice 1 (proposal 7.4.4, defects `04 I-2`, `08 I-14`, `0a 04-11`, `0a 08-8`): the
    // anchor is resolved, and its shape checked, before the estimate and the scan cap. An
    // estimate or a refusal for an anchor that does not exist would answer a request that fails.
    // On-point slice 6a (defect `08 I-10`): the refusals name `request.params.anchor`.
    let (seed_id, seed_node) =
        resolve_navigation_target_in(snap, &params.anchor, "request.params.anchor")?;
    if seed_node.kind != NodeKind::Item {
        return Err(rmc_tools_common::wire_errors::request_error(
            "wrong_node_kind",
            "request.params.anchor",
        )
        .value(seed_node.qualified_name.clone())
        .detail(format!(
            "similar_to requires an item anchor, and `{}` is a {}",
            seed_node.qualified_name,
            snake_name(&format!("{:?}", seed_node.kind))
        ))
        .into_error());
    }
    // kNN fix 5.2: when `item_kind` is omitted, default to the anchor's kind family (callable or
    // type) before `knn_scope_counts` and `similar_to_node` so estimate, scan cap, and scan share
    // the same candidate scope. `item_kind: "any"` disables the default filter.
    let (kind_filter, default_kind_family) =
        resolve_similar_to_kind_filter(requested_kind, seed_node.item_kind);
    // The scan reads the items that the role and kind filters admit, not every cached embedding:
    // the estimate and the `max_scan_items` check count the same items.
    let scope = knn_scope_counts(
        snap,
        &KnnOptions {
            top_k: 0,
            missing_policy: MissingPolicy::CachedOnly,
            exclude: Vec::new(),
            crate_filter: None,
            kind_filter: kind_filter.clone(),
            roles: role_filter,
            snapshot_fresh: readiness.is_fresh(),
        },
    )
    .map_err(|e| {
        McpError::internal_error(
            format!("similar_to scope: {e}"),
            Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
        )
    })?;
    let estimated_scan_items = scope.items;
    if params.estimate_only.unwrap_or(false) {
        let mut response = empty_response("similar_to", directory.to_string(), page);
        if let Some(notice) = default_kind_family_notice(default_kind_family) {
            response.diagnostics.push(notice);
        }
        push_role_filter_diagnostic(
            &mut response.diagnostics,
            "similar_to",
            role_filter,
            scope.excluded_by_role,
            scope.unknown_role_items,
        );
        response.work = Some(ReadWorkReport {
            status: ReadWorkStatus::Skipped,
            estimate_only: true,
            scan_unit: "cached_embedding_items",
            estimated_scan_items: Some(estimated_scan_items),
            estimated_candidate_pairs: None,
            max_scan_items: params.max_scan_items,
            max_scored_pairs: None,
            max_emitted_edges: None,
            scanned_items: None,
            scored_pairs: None,
            emitted_edges: None,
            reason: Some("estimate_only"),
        });
        return Ok(response);
    }
    if let Some(max_scan_items) = params
        .max_scan_items
        .filter(|max_scan_items| estimated_scan_items > *max_scan_items)
    {
        let mut response = empty_response("similar_to", directory.to_string(), page);
        // On-point slice 1 (defect `04 I-12`, proposal 7.8): the refusal says why and how to
        // scan, as the `cluster` refusal does.
        let mut actions = vec![format!(
            "raise max_scan_items to at least {estimated_scan_items}"
        )];
        if !matches!(requested_kind, RequestedItemKind::Only(_)) {
            actions.push("set item_kind to scan one item kind".to_string());
        }
        if params.include_tests == Some(true) || params.include_examples == Some(true) {
            actions.push("leave out include_tests and include_examples".to_string());
        }
        if let Some(notice) = default_kind_family_notice(default_kind_family) {
            response.diagnostics.push(notice);
        }
        response.diagnostics.push(DiscoverDiagnostic::CostWarning {
            reason: "scan_refused_max_scan_items",
            substrate: None,
            seed_count: None,
            candidate_pair_count: estimated_scan_items,
            scored_pair_count: None,
            scored_pair_cap: max_scan_items,
            cap: Some(CostCap {
                name: "max_scan_items",
                value: max_scan_items,
                request_field: Some("max_scan_items"),
                kept: 0,
                matched: estimated_scan_items,
            }),
            // On-point slice 6b (report section 11, cut 16): `cap` gives the numbers and
            // `actions` the fixes, so the message does not restate them.
            message: "similar_to scan refused: the cached embedding items of the scope exceed max_scan_items".to_owned(),
            actions,
        });
        response.work = Some(ReadWorkReport {
            status: ReadWorkStatus::Refused,
            estimate_only: false,
            scan_unit: "cached_embedding_items",
            estimated_scan_items: Some(estimated_scan_items),
            estimated_candidate_pairs: None,
            max_scan_items: params.max_scan_items,
            max_scored_pairs: None,
            max_emitted_edges: None,
            scanned_items: None,
            scored_pairs: None,
            emitted_edges: None,
            reason: Some("max_scan_items"),
        });
        return Ok(response);
    }
    let requested = rmc_runtime::readiness::discover_missing_policy(backend);
    let Some(policy) = readiness.knn_policy(requested) else {
        let mut response = empty_response("similar_to", directory.to_string(), page);
        append_semantic_readiness_diagnostics(
            &mut response.diagnostics,
            directory,
            readiness,
            backend,
        );
        return Ok(response);
    };
    let missing = readiness
        .total_eligible_items
        .saturating_sub(readiness.embedded_items_for_profile);
    let can_auto_embed = match policy {
        MissingPolicy::CachedOnly => false,
        MissingPolicy::Auto { max_missing } => {
            readiness.total_eligible_items > 0 && missing <= max_missing as u64
        }
        MissingPolicy::ComputeAll => readiness.total_eligible_items > 0,
    };
    if readiness.embedded_items_for_profile == 0 && !can_auto_embed {
        let mut response = empty_response("similar_to", directory.to_string(), page);
        append_semantic_readiness_diagnostics(
            &mut response.diagnostics,
            directory,
            readiness,
            backend,
        );
        return Ok(response);
    }
    let cached_only = matches!(policy, MissingPolicy::CachedOnly);
    let generator = if cached_only {
        None
    } else {
        Some(embedding_generator_for_backend(
            search_cache,
            root,
            dir_path,
            backend,
        )?)
    };
    // kNN fix 5.1: the neighbors are ranked as one list of `read.size` rows, and the page is cut
    // from that list. The scan asks for one more row than it keeps, so it knows whether more
    // neighbors exist past the read.
    let read = SimilarToRead::for_page(params.max_results, page);
    let output = similar_to_node(
        snap,
        backend,
        generator.as_ref(),
        seed_id,
        &KnnOptions {
            top_k: read.size.saturating_add(1),
            missing_policy: policy,
            exclude: vec![seed_id],
            crate_filter: None,
            kind_filter,
            roles: role_filter,
            snapshot_fresh: readiness.is_fresh(),
        },
    )
    .await
    .map_err(|e| {
        McpError::internal_error(
            format!("similar_to_node: {e}"),
            Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
        )
    })?;
    let unembedded_missing = output
        .stats
        .missing_candidates
        .saturating_sub(output.stats.embedded_candidates);
    let partial_coverage = output.stats.gated_to_cached_only || unembedded_missing > 0;
    let threshold = params.threshold.unwrap_or(0.0);
    let (ranked, capped) = read.keep(output.hits, threshold);
    let (hits, best_below_threshold) = split_by_threshold(ranked, threshold);
    // kNN fix 5.4: resolve profile bands and classify over the full ranked list before
    // `page_list` so every page assigns identical strength bands.
    let strength_bands = SimilarToStrengthBands::for_backend(backend);
    let (list_meta, hits) = page_list(hits, page);
    let hit_roles: std::collections::HashMap<(String, String, (u32, u32)), CodeRole> = hits
        .iter()
        .map(|hit| {
            (
                (hit.qualified_name.clone(), hit.file.clone(), hit.span),
                hit.role,
            )
        })
        .collect();
    // On-point slice 6c (proposal 7.8: a signature in every row): a similar item is a lookup row,
    // with its signature and its first doc line, not a preview of its first source lines.
    let rows = SignatureRows {
        fresh: readiness.is_fresh(),
        doc: !page.summary,
    };
    let rank_base = page.offset.saturating_add(1);
    let mut candidates =
        node_hit_signature_candidates(snap, hits, MatchSource::VectorItem, rank_base, rows)?;
    for candidate in &mut candidates {
        let score = candidate.match_info.score.unwrap_or(0.0);
        candidate.match_info.strength = Some(strength_bands.classify(score));
        let role = candidate
            .qualified_name
            .clone()
            .zip(candidate.file.clone())
            .zip(candidate.span)
            .and_then(|((name, file), span)| hit_roles.get(&(name, file, span)).copied())
            .unwrap_or(CodeRole::Unknown);
        candidate.details = Some(serde_json::json!({ "role": role.label() }));
    }
    let list_meta = read.list_meta(
        ListMeta {
            returned_match_count: candidates.len(),
            ..list_meta
        },
        capped,
    );
    let mut response = response_with_candidates(
        "similar_to",
        directory,
        None,
        list_meta,
        candidates,
        Vec::new(),
    );
    // On-point slice 1 (proposal 7.1.5): the threshold and an anchor given by its qualified name
    // only echo the request. An anchor given by a file span or a node id names the item that it
    // resolved to.
    let anchor_echoed =
        params.anchor.qualified_name.as_deref() == Some(seed_node.qualified_name.as_str());
    let mut metadata = similar_to_metadata(&seed_node.qualified_name, threshold);
    if let Some(object) = metadata.as_object_mut() {
        object.remove("threshold");
        if anchor_echoed {
            object.remove("anchor");
        }
    }
    if let Some(best) = best_below_threshold {
        metadata["best_below_threshold"] = serde_json::to_value(best).map_err(|e| {
            McpError::internal_error(
                format!("best_below_threshold: {e}"),
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            )
        })?;
    }
    // kNN fix 5.1: the flag is `list_meta.total_is_lower_bound`; this says why, as `by_content`
    // says it in the same field.
    if capped {
        metadata["total_bound"] = serde_json::json!(format!(
            "the read ranked the nearest {} neighbors",
            read.size
        ));
    }
    // On-point slice 6b (proposal 12, richer answers; defect `08 I-16`): the profile whose vectors
    // ranked the rows, whether only cached vectors were read, and the active strength bands.
    embedding_metadata(&mut metadata, backend, cached_only);
    metadata["strength_bands"] = strength_bands.to_metadata_value();
    response.summary = Some(DiscoverSummary {
        mode_metadata: Some(metadata),
        ..Default::default()
    });
    if let Some(notice) = default_kind_family_notice(default_kind_family) {
        response.diagnostics.push(notice);
    }
    push_role_filter_diagnostic(
        &mut response.diagnostics,
        "similar_to",
        role_filter,
        output.stats.excluded_by_role,
        output.stats.unknown_role_items,
    );
    if partial_coverage {
        response
            .diagnostics
            .push(DiscoverDiagnostic::PartialCoverage {
                mode: "similar_to".to_string(),
                reason: format!(
                    "{} embedding units were missing; discover used cached item embeddings only",
                    output.stats.missing_candidates
                ),
            });
    }
    // The neighbors come from the whole workspace, so every compilation that the role filter
    // admits must be complete.
    push_scope_declarations(
        &mut response,
        snap,
        None,
        None,
        role_filter,
        "similar_to",
        "the rows are true, but a similar item can be one that the build dropped",
    );
    response.work = Some(ReadWorkReport {
        status: if partial_coverage {
            ReadWorkStatus::Partial
        } else {
            ReadWorkStatus::Full
        },
        estimate_only: false,
        scan_unit: "cached_embedding_items",
        estimated_scan_items: Some(estimated_scan_items),
        estimated_candidate_pairs: None,
        max_scan_items: params.max_scan_items,
        max_scored_pairs: None,
        max_emitted_edges: None,
        scanned_items: Some(output.stats.scored_items),
        scored_pairs: None,
        emitted_edges: None,
        reason: partial_coverage.then_some("cached_embedding_coverage"),
    });
    Ok(response)
}

/// Code-to-code cosine similarity bands for `similar_to` `match.strength` (kNN fix 5.4),
/// stored in thousandths so profile thresholds compare cleanly without float-subtraction drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SimilarToStrengthBands {
    pub(crate) strong_milli: u16,
    pub(crate) related_milli: u16,
}

impl SimilarToStrengthBands {
    /// Width of the `related` band below `strong`, in thousandths of cosine similarity (`0.05`).
    const RELATED_BAND_WIDTH_MILLI: u16 = 50;

    /// Resolve code-to-code strength bands for `backend`:
    /// - Calibrated profiles with `overlap_thresholds` (e.g. `openrouter-voyage-code-4`:
    ///   `similar_to_strong_milli = 930`): `strong >= 0.93`, `related >= 0.88` (matching Voyage's
    ///   p99 background `0.878`), `weak < 0.88`.
    /// - Non-calibrated profiles derive from `backend.semantic_overlap_threshold()`:
    ///   `local-cpu-small` (BGE): `strong >= 0.80`, `related >= 0.75`;
    ///   Qwen3 and default API profiles: `strong >= 0.85`, `related >= 0.80`.
    pub(crate) fn for_backend(backend: &EmbeddingBackend) -> Self {
        let strong_milli = match backend.profile.overlap_thresholds {
            Some(thresholds) => thresholds.similar_to_strong_milli,
            None => (backend.semantic_overlap_threshold() * 1000.0).round() as u16,
        };
        let related_milli = strong_milli.saturating_sub(Self::RELATED_BAND_WIDTH_MILLI);
        Self {
            strong_milli,
            related_milli,
        }
    }

    pub(crate) fn strong(self) -> f32 {
        f32::from(self.strong_milli) / 1000.0
    }

    pub(crate) fn related(self) -> f32 {
        f32::from(self.related_milli) / 1000.0
    }

    pub(crate) fn classify(self, score: f32) -> MatchStrength {
        if !score.is_finite() {
            return MatchStrength::Weak;
        }
        if score >= self.strong() {
            MatchStrength::Strong
        } else if score >= self.related() {
            MatchStrength::Related
        } else {
            MatchStrength::Weak
        }
    }

    pub(crate) fn to_metadata_value(self) -> serde_json::Value {
        serde_json::to_value(SimilarToStrengthBandsMetadata {
            scale: "code_to_code_cosine",
            strong_min: round_score(self.strong()),
            related_min: round_score(self.related()),
        })
        .expect("SimilarToStrengthBandsMetadata serializes")
    }
}

/// Wire metadata shape for `similar_to` `summary.mode_metadata.strength_bands`.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
struct SimilarToStrengthBandsMetadata {
    scale: &'static str,
    strong_min: f64,
    related_min: f64,
}

/// kNN fix 5.2: the `item_kind` filter that a `similar_to` request asked for, before the anchor
/// is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestedItemKind {
    /// No `item_kind` was sent: default to the anchor's kind family when it has one.
    Default,
    /// `item_kind: "any"` (trimmed, case-insensitive): disable default kind-family filtering.
    Any,
    /// One explicit `ItemKind`.
    Only(ItemKind),
}

/// kNN fix 5.2: the anchor kind family applied by default when `similar_to` omits `item_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnchorKindFamily {
    Callable,
    Type,
}

impl AnchorKindFamily {
    pub(crate) fn for_item_kind(kind: Option<ItemKind>) -> Option<Self> {
        match kind? {
            ItemKind::Function | ItemKind::Method | ItemKind::AssocFunction => Some(Self::Callable),
            ItemKind::Struct
            | ItemKind::Enum
            | ItemKind::Union
            | ItemKind::Trait
            | ItemKind::TypeAlias => Some(Self::Type),
            ItemKind::Const
            | ItemKind::Static
            | ItemKind::AssocConst
            | ItemKind::AssocType
            | ItemKind::EnumVariant
            | ItemKind::MacroDef
            | ItemKind::ForeignType => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Callable => "callable",
            Self::Type => "type",
        }
    }

    pub(crate) fn kinds(self) -> &'static [ItemKind] {
        match self {
            Self::Callable => &[
                ItemKind::Function,
                ItemKind::Method,
                ItemKind::AssocFunction,
            ],
            Self::Type => &[
                ItemKind::Struct,
                ItemKind::Enum,
                ItemKind::Union,
                ItemKind::Trait,
                ItemKind::TypeAlias,
            ],
        }
    }

    pub(crate) fn kind_labels(self) -> &'static [&'static str] {
        match self {
            Self::Callable => &["function", "method", "assoc_function"],
            Self::Type => &["struct", "enum", "union", "trait", "type_alias"],
        }
    }
}

/// Parse `similar_to`'s `item_kind` parameter fail-closed: `"any"` (trimmed, case-insensitive)
/// disables the default kind-family filter; a single item kind parses as usual; any other value
/// is refused on `request.params.item_kind` with `"any"` listed first in `accepted`.
pub(crate) fn parse_similar_to_item_kind(raw: Option<&str>) -> Result<RequestedItemKind, McpError> {
    let Some(raw) = raw else {
        return Ok(RequestedItemKind::Default);
    };
    if raw.trim().eq_ignore_ascii_case("any") {
        return Ok(RequestedItemKind::Any);
    }
    let kind =
        crate::response::parse_item_kind_field(Some(raw), "request.params.item_kind", &["any"])?
            .expect("Some(raw) parses to Some(ItemKind)");
    Ok(RequestedItemKind::Only(kind))
}

/// Resolve the effective `KnnOptions.kind_filter` and the applied default family (if any) for
/// `similar_to` from the parsed request and the resolved anchor's `item_kind`.
pub(crate) fn resolve_similar_to_kind_filter(
    requested: RequestedItemKind,
    anchor_kind: Option<ItemKind>,
) -> (Option<Vec<ItemKind>>, Option<AnchorKindFamily>) {
    match requested {
        RequestedItemKind::Any => (None, None),
        RequestedItemKind::Only(kind) => (Some(vec![kind]), None),
        RequestedItemKind::Default => match AnchorKindFamily::for_item_kind(anchor_kind) {
            Some(family) => (Some(family.kinds().to_vec()), Some(family)),
            None => (None, None),
        },
    }
}

/// kNN fix 5.2: the advisory `request_notice` naming the default anchor kind-family filter that
/// `similar_to` applied when `item_kind` was omitted.
pub(crate) fn default_kind_family_notice(
    family: Option<AnchorKindFamily>,
) -> Option<DiscoverDiagnostic> {
    let family = family?;
    let kinds = family.kind_labels();
    Some(DiscoverDiagnostic::RequestNotice {
        notice: "default_applied",
        field: "request.params.item_kind".to_string(),
        requested: None,
        applied: Some(serde_json::json!({
            "family": family.label(),
            "item_kinds": kinds,
        })),
        message: format!(
            "similar_to defaulted item_kind to the anchor's {} family ({}); pass item_kind=\"any\" to search every item kind",
            family.label(),
            kinds.join(", ")
        ),
    })
}

/// kNN fix 5.1: the nearest neighbors that a `similar_to` read ranks when the request sets no
/// `max_results`, so that `total`, `has_more` and the cursor count one list and page 2 continues
/// page 1 (the read was `offset + limit` rows, so `total` equalled `limit`). Same size as the
/// semantic read of `by_content` (`CONTENT_FETCH`).
pub const SIMILAR_TO_FETCH: usize = 50;

/// The most neighbors that a deep page of `similar_to` reads, when the request sets no
/// `max_results`: a page past it is empty, and its total is a lower bound.
pub const SIMILAR_TO_FETCH_MAX: usize = 500;

/// The size of one `similar_to` read and whether a deeper page reads more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SimilarToRead {
    /// The neighbors that the read ranks, before the threshold and the page.
    pub(crate) size: usize,
    /// A page past `size` reads more rows: true when `max_results` is not set and `size` is
    /// under [`SIMILAR_TO_FETCH_MAX`].
    pub(crate) grows: bool,
}

impl SimilarToRead {
    /// `max_results` when the request sets it; otherwise [`SIMILAR_TO_FETCH`], or `offset + limit`
    /// for a deeper page, up to [`SIMILAR_TO_FETCH_MAX`].
    pub(crate) fn for_page(max_results: Option<usize>, page: ListPage) -> Self {
        match max_results {
            Some(size) => Self { size, grows: false },
            None => {
                let size = page
                    .offset
                    .saturating_add(page.limit)
                    .clamp(SIMILAR_TO_FETCH, SIMILAR_TO_FETCH_MAX);
                Self {
                    size,
                    grows: size < SIMILAR_TO_FETCH_MAX,
                }
            }
        }
    }

    /// The first `size` of `hits` (ranked, `size + 1` asked for), and whether the read stopped
    /// at its size with more neighbors at or above `threshold` past it. A neighbor past the
    /// read under the threshold proves that every later one is under it too (the hits are ranked
    /// by score), so the list is complete.
    pub(crate) fn keep(&self, mut hits: Vec<NodeHit>, threshold: f32) -> (Vec<NodeHit>, bool) {
        let capped = hits
            .get(self.size)
            .is_some_and(|next| next.score >= threshold);
        hits.truncate(self.size);
        (hits, capped)
    }

    /// The page meta: the total of the ranked list, `total_is_lower_bound` when the read was
    /// capped, and `has_more` when rows follow this page in the list or a deeper read can add
    /// them. A read that cannot grow (`max_results`, or [`SIMILAR_TO_FETCH_MAX`]) has no page
    /// past its list, so its last page says `has_more: false` and gives no cursor.
    pub(crate) fn list_meta(&self, meta: ListMeta, capped: bool) -> ListMeta {
        let mut meta = meta.with_has_more(capped && self.grows);
        if capped {
            meta.total_is_lower_bound = Some(true);
        }
        meta
    }
}

/// Local envelope-v2 wire wrapper for `rmc_graph_query::model::SimilarityItem` (keeps
/// `../rust-frontend` untouched): emits flattened `byte_start`/`byte_end` and snake_case
/// `item_kind` (when included).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct WireSimilarityItem<'a> {
    pub(crate) qualified_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) byte_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) byte_end: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<&'a str>,
}

impl<'a> WireSimilarityItem<'a> {
    pub(crate) fn from_item(item: &'a SimilarityItem, include_item_kind: bool) -> Self {
        let (byte_start, byte_end) = match item.span {
            Some((start, end)) => (Some(start), Some(end)),
            None => (None, None),
        };
        Self {
            qualified_name: &item.qualified_name,
            item_kind: include_item_kind
                .then(|| item.item_kind.as_deref().map(snake_name))
                .flatten(),
            file: item.file.as_deref(),
            byte_start,
            byte_end,
            role: None,
        }
    }

    pub(crate) fn with_role(mut self, role: &'a str) -> Self {
        self.role = Some(role);
        self
    }
}

/// The best neighbor that the threshold removed, when it removed all of them: `score` is the
/// threshold that keeps it, and `below_threshold` counts the removed neighbors (of the nearest
/// that the read ranked). The response adds the lines of `byte_start`/`byte_end`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct BestBelowThreshold {
    pub(crate) score: f64,
    pub(crate) qualified_name: String,
    pub(crate) file: String,
    pub(crate) byte_start: u32,
    pub(crate) byte_end: u32,
    pub(crate) below_threshold: usize,
}

/// The neighbors at or above `threshold`, and, when the threshold removes every neighbor, the
/// best of the removed ones.
pub(crate) fn split_by_threshold(
    hits: Vec<NodeHit>,
    threshold: f32,
) -> (Vec<NodeHit>, Option<BestBelowThreshold>) {
    let (kept, below) = hits
        .into_iter()
        .partition::<Vec<_>, _>(|hit| hit.score >= threshold);
    let best = if kept.is_empty() {
        below
            .iter()
            .max_by(|a, b| a.score.total_cmp(&b.score))
            .map(|hit| BestBelowThreshold {
                score: round_score(hit.score),
                qualified_name: hit.qualified_name.clone(),
                file: hit.file.clone(),
                byte_start: hit.span.0,
                byte_end: hit.span.1,
                below_threshold: below.len(),
            })
    } else {
        None
    };
    (kept, best)
}

/// On-point slice 6b: `embedding_profile`, the profile whose item vectors ranked the rows, and
/// `vectors: cached_only` when the read used only the vectors in the cache (a metered profile
/// never embeds an item on a read; the items without a vector are not candidates).
pub(crate) fn embedding_metadata(
    metadata: &mut serde_json::Value,
    backend: &EmbeddingBackend,
    cached_only: bool,
) {
    metadata["embedding_profile"] = serde_json::json!(backend.profile.name());
    if cached_only {
        metadata["vectors"] = serde_json::json!("cached_only");
    }
}

/// The values that are the same for every `similar_to` row: the anchor and the score threshold.
pub(crate) fn similar_to_metadata(anchor: &str, threshold: f32) -> serde_json::Value {
    serde_json::json!({
        "anchor": RoleNode::named(anchor),
        "threshold": round_score(threshold),
    })
}

/// Singular substrate label for cost diagnostics ("item" / "function").
fn substrate_label(substrate: ClusterSubstrate) -> &'static str {
    match substrate {
        ClusterSubstrate::Items => "item",
        ClusterSubstrate::Functions => "function",
    }
}

pub async fn cluster(
    directory: &str,
    root: &rmc_workspace_fs::WorkspaceFs,
    dir_path: &Path,
    backend: &EmbeddingBackend,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: ClusterParams,
    page: ListPage,
    search_cache: Option<&SearchRuntimeCache>,
) -> Result<DiscoverResponse, McpError> {
    let parsed_purpose = params.purpose.map(|purpose| match purpose {
        ClusterPurpose::DuplicatePairs => Purpose::DuplicatePairs,
        ClusterPurpose::Families => Purpose::Families,
    });
    if params.item_kind.is_some() {
        // Validate unknown item_kind labels fail-closed before preflight or scanning.
        crate::response::parse_item_kind_filter(params.item_kind.as_deref())?;
    }
    // On-point slice 1 (proposal 3, "never ignore an option"): the cluster seeds are scoped by
    // crate only, so a module scope is refused instead of being dropped.
    if let Some(module) = params
        .scope
        .as_ref()
        .and_then(|scope| scope.module.as_deref())
    {
        return Err(McpError::invalid_params(
            format!(
                "cluster scopes its seeds by crate only: request.params.scope.module (`{module}`) is not applied; set request.params.scope.crate_name, or use similar_to on one item of the module"
            ),
            Some(serde_json::json!({
                "kind": "unsupported_option",
                "field": "request.params.scope.module",
            })),
        ));
    }
    let resolved_item_kind = params.item_kind.clone().or_else(|| match params.substrate {
        ClusterSubstrate::Items => None,
        ClusterSubstrate::Functions => Some("function".to_string()),
    });
    let Some(snap) = readiness.snapshot else {
        return Ok(requires_hypergraph_response("cluster", directory, page));
    };
    // An unknown scope crate is a request error with the names it can mean (on-point slice 1,
    // proposal 7.7.7), not a failed preflight.
    super::navigation::validate_scope_if_snapshot(Some(snap), params.scope.as_ref())?;
    if !readiness.is_fresh() {
        let mut response = empty_response("cluster", directory.to_string(), page);
        append_semantic_readiness_diagnostics(
            &mut response.diagnostics,
            directory,
            readiness,
            backend,
        );
        return Ok(response);
    }
    // Cost preflight (RA-free, read-only). The estimate mirrors
    // run_semantic_overlaps' seed filters and cross-crate pair bucketing, so
    // every response can distinguish computation work from output paging.
    let estimate_only = params.estimate_only.unwrap_or(false);
    let scored_pair_cap = params.max_scored_pairs.unwrap_or(DEFAULT_MAX_SCORED_PAIRS);
    let count_opts = SemanticOverlapOptions {
        include_tests: params.include_tests,
        include_examples: params.include_examples,
        include_derived: params.include_derived,
        include_trivial_kinds: params.include_trivial_kinds,
        cross_crate_only: params.cross_crate_only,
        item_kind: resolved_item_kind.clone(),
        crate_name: params
            .scope
            .as_ref()
            .and_then(|scope| scope.crate_name.clone()),
        ..Default::default()
    };
    let estimate = estimate_semantic_overlap_cost(snap, &count_opts).map_err(|e| {
        McpError::internal_error(
            format!("cluster cost preflight: {e:#}"),
            Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
        )
    })?;
    let seed_count = estimate.seed_count;
    let candidate_pairs = estimate.candidate_pair_count;
    let substrate = substrate_label(params.substrate);
    if estimate_only {
        let would_truncate = candidate_pairs > scored_pair_cap;
        let mut response = empty_response("cluster", directory.to_string(), page);
        response.diagnostics.push(DiscoverDiagnostic::CostEstimate {
            substrate,
            seed_count,
            candidate_pair_count: candidate_pairs,
            scored_pair_cap,
            would_truncate,
            message: format!(
                "cluster cost estimate: {seed_count} {substrate} seeds -> {candidate_pairs} candidate pairs (scored-pair cap {scored_pair_cap}){}.",
                if would_truncate { "; a full scan would be capped/partial" } else { "" }
            ),
        });
        response.work = Some(ReadWorkReport {
            status: ReadWorkStatus::Skipped,
            estimate_only: true,
            scan_unit: "similarity_seed_items",
            estimated_scan_items: Some(seed_count),
            estimated_candidate_pairs: Some(candidate_pairs),
            max_scan_items: params.max_scan_items,
            max_scored_pairs: Some(scored_pair_cap),
            max_emitted_edges: params.max_emitted_edges,
            scanned_items: None,
            scored_pairs: None,
            emitted_edges: None,
            reason: Some("estimate_only"),
        });
        return Ok(response);
    }
    if let Some(max_scan_items) = params.max_scan_items {
        if seed_count > max_scan_items {
            let mut response = empty_response("cluster", directory.to_string(), page);
            let actions = ClusterAdvice {
                crate_scoped: params
                    .scope
                    .as_ref()
                    .and_then(|scope| scope.crate_name.as_ref())
                    .is_some(),
                substrate: params.substrate,
            }
            .actions(ClusterCap::ScanItems);
            response.diagnostics.push(DiscoverDiagnostic::CostWarning {
                reason: "scan_skipped_max_scan_items",
                substrate: Some(substrate),
                seed_count: Some(seed_count),
                candidate_pair_count: candidate_pairs,
                scored_pair_count: None,
                scored_pair_cap,
                // On-point slice 6b (cut 16): `cap` and `candidate_pair_count` give the numbers,
                // `actions` the fixes.
                message: format!(
                    "cluster scan skipped: the {substrate} seeds exceed max_scan_items"
                ),
                cap: Some(CostCap {
                    name: "max_scan_items",
                    value: max_scan_items,
                    request_field: Some("max_scan_items"),
                    kept: 0,
                    matched: seed_count,
                }),
                actions,
            });
            response.work = Some(ReadWorkReport {
                status: ReadWorkStatus::Skipped,
                estimate_only: false,
                scan_unit: "similarity_seed_items",
                estimated_scan_items: Some(seed_count),
                estimated_candidate_pairs: Some(candidate_pairs),
                max_scan_items: Some(max_scan_items),
                max_scored_pairs: Some(scored_pair_cap),
                max_emitted_edges: params.max_emitted_edges,
                scanned_items: None,
                scored_pairs: None,
                emitted_edges: None,
                reason: Some("max_scan_items"),
            });
            return Ok(response);
        }
    }
    let requested = rmc_runtime::readiness::discover_missing_policy(backend);
    let Some(policy) = readiness.knn_policy(requested) else {
        let mut response = empty_response("cluster", directory.to_string(), page);
        append_semantic_readiness_diagnostics(
            &mut response.diagnostics,
            directory,
            readiness,
            backend,
        );
        return Ok(response);
    };
    let missing = readiness
        .total_eligible_items
        .saturating_sub(readiness.embedded_items_for_profile);
    // On-point slice 2 (proposal 8.4): a metered profile never embeds on a read, so when some
    // items have no vector (the items of a file edited since the last warm-up, after a rebuild
    // carried the others over) the scan runs over the cached vectors only and says how many seeds
    // it left out. Before, any missing vector refused the whole `cluster`.
    let cached_only = matches!(policy, MissingPolicy::CachedOnly);
    let cached_only_partial = cached_only && missing > 0;
    let can_run_cluster = readiness.total_eligible_items > 0
        && match policy {
            MissingPolicy::CachedOnly => readiness.embedded_items_for_profile > 0,
            MissingPolicy::Auto { max_missing } => missing <= max_missing as u64,
            MissingPolicy::ComputeAll => true,
        };
    if !can_run_cluster {
        let mut response = empty_response("cluster", directory.to_string(), page);
        append_semantic_readiness_diagnostics(
            &mut response.diagnostics,
            directory,
            readiness,
            backend,
        );
        return Ok(response);
    }
    let is_pairs_mode = match params.output_mode {
        Some(ClusterOutputMode::Pairs) => true,
        Some(ClusterOutputMode::Clusters) => false,
        None => matches!(parsed_purpose, Some(Purpose::DuplicatePairs)),
    };
    let options = SemanticOverlapOptions {
        threshold: params.threshold,
        max_pairs: if is_pairs_mode {
            Some(page.limit)
        } else {
            Some(usize::MAX)
        },
        offset: if is_pairs_mode {
            Some(page.offset)
        } else {
            Some(0)
        },
        summary: Some(page.summary),
        max_cluster_size: params.max_cluster_size,
        output_mode: params.output_mode.map(|mode| mode.as_str().to_owned()),
        skip_test_chunks: None,
        include_tests: params.include_tests,
        include_examples: params.include_examples,
        cross_crate_only: params.cross_crate_only,
        top_k_per_node: params.top_k_per_node,
        max_scored_pairs: params.max_scored_pairs,
        max_emitted_edges: params.max_emitted_edges,
        include_trivial_kinds: params.include_trivial_kinds,
        include_derived: params.include_derived,
        item_kind: resolved_item_kind,
        crate_name: params
            .scope
            .as_ref()
            .and_then(|scope| scope.crate_name.clone()),
        purpose: parsed_purpose,
    };
    let (mut output, seeds_without_vectors) = if cached_only {
        let run = rmc_graph_similarity::run_semantic_overlaps_cached_only(
            dir_path, snap, backend, options,
        )
        .map_err(|e| {
            McpError::internal_error(
                format!("semantic overlaps: {e:#}"),
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            )
        })?;
        (run.run, run.seeds_without_vectors)
    } else {
        let generator = embedding_generator_for_backend(search_cache, root, dir_path, backend)?;
        let run = rmc_graph_similarity::run_semantic_overlaps(dir_path, snap, &generator, options)
            .await
            .map_err(|e| {
                McpError::internal_error(
                    format!("semantic overlaps: {e:#}"),
                    Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
                )
            })?;
        (run, 0)
    };
    // On-point slice 5 (defects `01 I-8`, `04 I-5`): in clusters mode the run gives every
    // cluster, and the response pages one list of member rows (the limit counted members and the
    // offset whole clusters); a cluster keeps its place in the whole list as its `cluster_id`.
    if !is_pairs_mode {
        output.output.offset = page.offset;
        output.output.limit = page.limit;
    }
    let scan_stats = output.output.scan_stats.clone();
    let oversized_cluster_drops = output.oversized_cluster_drops;
    let mut response = cluster_response(
        directory,
        params.scope.clone(),
        params.substrate,
        output,
        page,
    )?;
    // On-point slice 5 (defect `04 I-4`): `item_kind` limits the edges, so the answer says so.
    if let Some(kind) = params.item_kind.as_deref() {
        let summary = response.summary.get_or_insert_with(Default::default);
        let metadata = summary
            .mode_metadata
            .get_or_insert_with(|| serde_json::json!({}));
        metadata["edge_rule"] = serde_json::json!(format!(
            "item_kind `{kind}` limits the edges: only pairs of two `{kind}` seeds are scored, so a seed that is like an item of another kind has no edge (substrate items with no item_kind scores every pair)"
        ));
    }
    // On-point slice 6b (proposal 12, richer answers): the profile and the cached-only note.
    {
        let summary = response.summary.get_or_insert_with(Default::default);
        let metadata = summary
            .mode_metadata
            .get_or_insert_with(|| serde_json::json!({}));
        embedding_metadata(
            metadata,
            backend,
            matches!(policy, MissingPolicy::CachedOnly),
        );
    }
    push_scope_declarations(
        &mut response,
        snap,
        params
            .scope
            .as_ref()
            .and_then(|scope| scope.crate_name.as_deref()),
        None,
        RoleFilter::from_request(params.include_tests, params.include_examples, None).0,
        "cluster",
        "the clusters are true, but they can miss items that the build dropped",
    );
    if cached_only_partial {
        response.diagnostics.push(DiscoverDiagnostic::PartialCoverage {
            mode: "semantic".to_string(),
            reason: format!(
                "only {}/{} eligible items have cached embeddings for this profile; the scan left out {seeds_without_vectors} seed items with no vector (a metered profile never embeds on a read); workspace(action=\"prepare\", embed_items=true, embedding_profile=\"{}\") embeds them",
                readiness.embedded_items_for_profile,
                readiness.total_eligible_items,
                backend.profile.name()
            ),
        });
    }
    // On-point slice 1 (proposal 7.1.5): the `work` report of a full scan is not sent, so the
    // seed count of the scan is a fact of the cluster summary.
    if let Some(DiscoverSummary {
        structural_aggregate: Some(aggregate),
        ..
    }) = response.summary.as_mut()
        && let Some(rows) = aggregate.rows.as_object_mut()
    {
        rows.insert("seed_count".to_string(), serde_json::json!(seed_count));
    }
    let scan_capped = scan_stats.truncated_by_scored_pair_cap
        || scan_stats.truncated_by_emitted_edge_cap
        || scan_stats.truncated_by_top_k;
    let cluster_size_capped = !is_pairs_mode && oversized_cluster_drops.has_drops();
    let capped = scan_capped || cluster_size_capped;
    response.work = Some(ReadWorkReport {
        status: if capped {
            ReadWorkStatus::Capped
        } else {
            ReadWorkStatus::Full
        },
        estimate_only: false,
        scan_unit: "similarity_seed_items",
        estimated_scan_items: Some(seed_count),
        estimated_candidate_pairs: Some(candidate_pairs),
        max_scan_items: params.max_scan_items,
        max_scored_pairs: Some(scan_stats.max_scored_pairs),
        max_emitted_edges: Some(scan_stats.max_emitted_edges),
        scanned_items: Some(seed_count),
        scored_pairs: Some(scan_stats.scored_pair_count),
        emitted_edges: Some(scan_stats.emitted_edge_count),
        reason: if scan_capped {
            Some("computation_cap_reached")
        } else if cluster_size_capped {
            Some("cluster_size_cap_reached")
        } else {
            None
        },
    });
    Ok(response)
}

/// The `cluster` response of a finished run: in clusters mode the run holds every cluster and
/// this pages their member rows (on-point slice 5); in pairs mode the run holds one page of pairs.
pub(crate) fn cluster_response(
    directory: &str,
    scope: Option<DiscoverScope>,
    substrate: ClusterSubstrate,
    run: SemanticOverlapsRun,
    page: ListPage,
) -> Result<DiscoverResponse, McpError> {
    let advice = ClusterAdvice {
        crate_scoped: scope
            .as_ref()
            .and_then(|scope| scope.crate_name.as_ref())
            .is_some(),
        substrate,
    };
    let role_details = |item: &rmc_graph_query::model::SimilarityItem| {
        run.role_of(item).unwrap_or(CodeRole::Unknown).label()
    };
    // One list of results, with no copy:
    // - clusters: one candidate for each member, with its `cluster_id`; the cluster values
    //   (size, similarity, representative) are in `summary.clusters`, one entry for each cluster.
    //   A member has no score of its own (the similarity is a value of its cluster), so its
    //   `score_kind` is `none`;
    // - pairs: one candidate for each pair; the row is side `a`, and `details.other` is side `b`.
    // `summary.structural_aggregate.rows` keeps only the scan facts (`cluster_scan`).
    let output = &run.output;
    let mut candidates = Vec::new();
    let mut summaries = Vec::new();
    // On-point slice 5 (defects `01 I-8`, `01 I-9`, `04 I-5`): the member rows of every cluster
    // are one list, which `offset` and `limit` page; a cluster's id is its place in the whole
    // list, `summary.clusters` gives each cluster that has a row on the page, and a pair's rank
    // continues from the page offset.
    let mut member_total = 0usize;
    if let Some(clusters) = output.clusters.as_ref() {
        let mut shown = std::collections::BTreeSet::new();
        let rows = clusters
            .iter()
            .enumerate()
            .flat_map(|(cluster_idx, cluster)| {
                cluster
                    .members
                    .iter()
                    .map(move |member| (cluster_idx, member))
            });
        for (position, (cluster_idx, member)) in rows.enumerate() {
            member_total += 1;
            if position < page.offset || position >= page.offset.saturating_add(page.limit) {
                continue;
            }
            let cluster_id = cluster_idx + 1;
            if shown.insert(cluster_idx) {
                summaries.push(cluster_overview(cluster_id, &clusters[cluster_idx]));
            }
            candidates.push(candidate_from_similarity_item(
                member,
                MatchSource::VectorItem,
                ScoreKind::None,
                position + 1,
                Some(serde_json::json!({
                    "cluster_id": cluster_id,
                    "role": role_details(member)
                })),
            ));
        }
    }
    if let Some(pairs) = output.pairs.as_ref() {
        for pair in pairs {
            let mut candidate = candidate_from_similarity_item(
                &pair.a,
                MatchSource::VectorItem,
                ScoreKind::Similarity,
                page.offset + candidates.len() + 1,
                Some(pair_details(
                    &pair.b,
                    role_details(&pair.a),
                    role_details(&pair.b),
                )?),
            );
            candidate.match_info.score = Some(pair.similarity);
            candidates.push(candidate);
        }
    }
    // - in clusters mode, `total` is the member rows of every cluster, paged above;
    // - in pairs mode, the overlap run already applied the page: `offset` and `limit` count
    //   pairs and `total` is `output.total_pair_count`.
    let total = if output.clusters.is_some() {
        member_total
    } else if output.pairs.is_some() {
        output.total_pair_count
    } else {
        candidates.len()
    };
    let cluster_order_by = if output.clusters.is_some() {
        "cluster_rank_then_member"
    } else {
        "similarity_desc"
    };
    let list_meta = crate::response::ListMeta {
        total_match_count: total,
        offset: page.offset,
        limit: page.limit,
        summary: page.summary,
        returned_match_count: candidates.len(),
        ..Default::default()
    }
    .with_has_more(false)
    .with_order_by(cluster_order_by);
    let mut response = response_with_candidates(
        "cluster",
        directory,
        scope,
        list_meta,
        candidates,
        Vec::new(),
    );
    response.summary = Some(DiscoverSummary {
        clusters: (!summaries.is_empty()).then_some(summaries),
        structural_aggregate: Some(StructuralAggregate {
            role: "semantic_overlaps".to_string(),
            rows: cluster_scan(&run)?,
            rows_meta: None,
        }),
        mode_metadata: cluster_best_below_threshold(&run)?,
        ..Default::default()
    });
    // A capped scan is partial, not silently ok: surface the exact cap(s) so
    // callers do not mistake a truncated all-item scan for a complete result.
    // (`compute_response_status` promotes a CostWarning to `Partial`.)
    push_cluster_cap_warnings(&mut response.diagnostics, &run, advice);
    push_role_filter_diagnostic(
        &mut response.diagnostics,
        "cluster",
        run.role_filter,
        run.excluded_by_role,
        run.unknown_role_items,
    );
    Ok(response)
}

/// `summary.mode_metadata` of a cluster scan with a scored pair under the threshold: the best
/// pair below it (`score` is the threshold that keeps it), as `similar_to` gives
/// `best_below_threshold`. With no pair over the threshold it is the scan's best pair, and
/// `below_threshold` counts the scored pairs (all under it); with pairs (on-point slice 5, defect
/// `04 I-4`) it is the best pair of a seed that has no edge (side `a`). The response adds the
/// lines of each `span`. `None` when no such pair was scored.
fn cluster_best_below_threshold(
    run: &SemanticOverlapsRun,
) -> Result<Option<serde_json::Value>, McpError> {
    let output = &run.output;
    if output.clusters.is_some()
        && output.total_cluster_count == 0
        && run.oversized_cluster_drops.has_drops()
    {
        return Ok(None);
    }
    let Some(pair) = output.best_below_threshold.as_ref() else {
        return Ok(None);
    };
    let side = |item: &SimilarityItem| -> Result<serde_json::Value, McpError> {
        serde_json::to_value(WireSimilarityItem::from_item(item, false)).map_err(serialize_error)
    };
    let mut best = serde_json::json!({
        "score": round_score(pair.similarity),
        "a": side(&pair.a)?,
        "b": side(&pair.b)?,
    });
    if output.total_pair_count == 0 {
        best["below_threshold"] = serde_json::json!(output.scan_stats.scored_pair_count);
    } else {
        best["of_seed_without_edge"] = serde_json::json!(true);
    }
    Ok(Some(serde_json::json!({ "best_below_threshold": best })))
}

/// The request fields of `discover cluster` that a cap warning can advise on.
#[derive(Debug, Clone, Copy)]
struct ClusterAdvice {
    crate_scoped: bool,
    substrate: ClusterSubstrate,
}

/// A cap of a `discover cluster` scan.
#[derive(Debug, Clone, Copy)]
enum ClusterCap {
    ScanItems,
    ScoredPairs,
    EmittedEdges,
    TopK {
        threshold: f32,
    },
    ClusterSize {
        threshold: f32,
        baseline_threshold: Option<f32>,
        largest_dropped: usize,
    },
}

impl ClusterAdvice {
    /// What the caller can change in this request when `cap` stops the scan. Only request fields
    /// of `discover cluster` are named, and a field that the request already narrows is not:
    /// `scope.crate_name` only without a crate scope, `substrate: functions` only for items.
    fn actions(self, cap: ClusterCap) -> Vec<String> {
        let mut actions = match cap {
            ClusterCap::ScanItems => vec!["raise max_scan_items".to_string()],
            ClusterCap::ScoredPairs => vec!["raise max_scored_pairs".to_string()],
            ClusterCap::EmittedEdges => vec!["raise max_emitted_edges".to_string()],
            ClusterCap::TopK { threshold } => vec![
                "raise top_k_per_node (or set 0)".to_string(),
                format!("raise threshold above {threshold:.2}"),
            ],
            ClusterCap::ClusterSize {
                threshold,
                baseline_threshold,
                largest_dropped,
            } => {
                let threshold_action = match baseline_threshold {
                    Some(baseline) if baseline > threshold + 0.005 => format!(
                        "raise threshold above {threshold:.2} (profile baseline is {baseline:.2})"
                    ),
                    _ => format!("raise threshold above {threshold:.2}"),
                };
                vec![
                    threshold_action,
                    format!(
                        "raise max_cluster_size to at least {largest_dropped} (or set 0 to disable)"
                    ),
                    "set output_mode: pairs".to_string(),
                ]
            }
        };
        if !self.crate_scoped {
            actions.push("set scope.crate_name".to_string());
        }
        if matches!(self.substrate, ClusterSubstrate::Items) {
            actions.push("set substrate: functions".to_string());
        }
        actions
    }
}

/// The cap warnings of a finished cluster scan: one for each cap that stopped it, with the cap
/// value, its counts, and the request fields that can give a fuller result.
fn push_cluster_cap_warnings(
    diagnostics: &mut Vec<DiscoverDiagnostic>,
    run: &SemanticOverlapsRun,
    advice: ClusterAdvice,
) {
    let output = &run.output;
    let stats = &output.scan_stats;
    let mut push = |reason: &'static str, cap: CostCap, kind: ClusterCap, what: String| {
        let actions = advice.actions(kind);
        diagnostics.push(DiscoverDiagnostic::CostWarning {
            reason,
            substrate: None,
            seed_count: None,
            candidate_pair_count: stats.candidate_pair_count,
            scored_pair_count: Some(stats.scored_pair_count),
            scored_pair_cap: stats.max_scored_pairs,
            // On-point slice 6b (cut 16): `cap` gives the numbers and `actions` the fixes.
            message: format!("{what}; results are partial"),
            cap: Some(cap),
            actions,
        });
    };
    if stats.truncated_by_scored_pair_cap {
        push(
            "scored_pair_cap_reached",
            CostCap {
                name: "max_scored_pairs",
                value: stats.max_scored_pairs,
                request_field: Some("max_scored_pairs"),
                kept: stats.scored_pair_count,
                matched: stats.candidate_pair_count,
            },
            ClusterCap::ScoredPairs,
            "cluster scored-pair cap was reached".to_owned(),
        );
    }
    if stats.truncated_by_emitted_edge_cap {
        push(
            "emitted_edge_cap_reached",
            CostCap {
                name: "max_emitted_edges",
                value: stats.max_emitted_edges,
                request_field: Some("max_emitted_edges"),
                kept: stats.capped_edge_count,
                matched: stats.threshold_match_count,
            },
            ClusterCap::EmittedEdges,
            "cluster emitted-edge cap was reached".to_owned(),
        );
    }
    if stats.truncated_by_top_k {
        let top_k_per_node = stats.top_k_per_node.unwrap_or(0);
        push(
            "top_k_cap_reached",
            CostCap {
                name: "top_k_per_node",
                value: top_k_per_node,
                request_field: Some("top_k_per_node"),
                kept: stats.emitted_edge_count,
                matched: stats.capped_edge_count,
            },
            ClusterCap::TopK {
                threshold: output.threshold,
            },
            "cluster top-k cap was reached".to_owned(),
        );
    }
    if output.clusters.is_some() && run.oversized_cluster_drops.has_drops() {
        let drops = run.oversized_cluster_drops;
        let what = if output.total_cluster_count == 0 {
            "all matched clusters exceeded max_cluster_size and were dropped, leaving no clusters"
        } else {
            "cluster max_cluster_size cap dropped oversized clusters"
        };
        push(
            "cluster_size_cap_reached",
            CostCap {
                name: "max_cluster_size",
                value: drops.max_cluster_size,
                request_field: Some("max_cluster_size"),
                kept: output.total_cluster_count,
                matched: output.total_cluster_count + drops.dropped_oversized_cluster_count,
            },
            ClusterCap::ClusterSize {
                threshold: output.threshold,
                baseline_threshold: run.baseline_threshold,
                largest_dropped: drops.largest_dropped_cluster_size,
            },
            what.to_owned(),
        );
    }
}

/// The `details` of a pair row. The row is side `a` (its `role` is here); `other` is side `b`,
/// with its name, site, and role. The similarity is the row's `match.score`.
fn pair_details(
    other: &SimilarityItem,
    role: &str,
    other_role: &str,
) -> Result<serde_json::Value, McpError> {
    let other_value =
        serde_json::to_value(WireSimilarityItem::from_item(other, false).with_role(other_role))
            .map_err(serialize_error)?;
    Ok(serde_json::json!({
        "role": role,
        "other": other_value,
    }))
}

/// One entry of `summary.clusters`. The representative of a cluster is its first member; the
/// entry gives no `label`, because the label would only repeat the representative.
fn cluster_overview(cluster_id: usize, cluster: &SimilarityCluster) -> ClusterOverview {
    ClusterOverview {
        cluster_id,
        label: None,
        member_count: cluster.size,
        max_similarity: None,
        avg_similarity: Some(cluster.avg_similarity),
        min_similarity: Some(cluster.min_similarity),
        representative: cluster
            .members
            .first()
            .map(|member| RoleNode::named(&member.qualified_name)),
        truncated: cluster.truncated,
    }
}

/// `summary.structural_aggregate.rows` of `discover cluster`: the scan facts that no other part
/// of the response gives. The output mode, the threshold, the pair and cluster totals before
/// paging, the seed count, the removed derived members, and the scan counters. The members and
/// the pairs are the candidates, the cluster values are `summary.clusters`, the role counts are
/// the `role_filter` diagnostic, the page is `list_meta`, and the scope is `scope`.
fn cluster_scan(run: &SemanticOverlapsRun) -> Result<serde_json::Value, McpError> {
    let output = &run.output;
    let mut scan = serde_json::json!({
        "output_mode": output.output_mode,
        "threshold": round_score(output.threshold),
        "total_cluster_count": output.total_cluster_count,
        "excluded_derived": run.excluded_derived,
    });
    // `work` gives the seeds (`scanned_items`), the pairs (`estimated_candidate_pairs`,
    // `scored_pairs`), the emitted edges, and the caps; the pair total is the emitted edge count.
    if output.total_pair_count != output.scan_stats.emitted_edge_count {
        scan["total_pair_count"] = serde_json::json!(output.total_pair_count);
    }
    let mut stats = cluster_scan_stats(&output.scan_stats)?;
    if output.clusters.is_some() {
        run.oversized_cluster_drops
            .insert_into_scan_stats(&mut stats);
    }
    if !stats.is_empty() {
        scan["scan_stats"] = serde_json::Value::Object(stats);
    }
    if !run.diagnostics.is_empty() {
        scan["notes"] = serde_json::json!(run.diagnostics);
    }
    Ok(scan)
}

/// The scan counters that `work` does not give, each one time: a count that only repeats another
/// count, a zero count, a false flag, and a cap that did not stop the scan are left out. So a scan
/// that nothing cut gives no `scan_stats`.
fn cluster_scan_stats(
    stats: &rmc_graph_query::model::SemanticOverlapScanStats,
) -> Result<serde_json::Map<String, serde_json::Value>, McpError> {
    let serde_json::Value::Object(mut map) =
        serde_json::to_value(stats).map_err(serialize_error)?
    else {
        return Ok(serde_json::Map::new());
    };
    for key in [
        "candidate_pair_count",
        "scored_pair_count",
        "emitted_edge_count",
        "max_scored_pairs",
        "max_emitted_edges",
    ] {
        map.remove(key);
    }
    if stats.threshold_match_count == stats.emitted_edge_count {
        map.remove("threshold_match_count");
    }
    if stats.capped_edge_count == stats.emitted_edge_count {
        map.remove("capped_edge_count");
    }
    if !stats.truncated_by_top_k {
        map.remove("top_k_per_node");
    }
    map.retain(|_, value| {
        !matches!(value, serde_json::Value::Bool(false)) && value != &serde_json::json!(0)
    });
    Ok(map)
}

#[cfg(test)]
#[path = "../tests/discover_similarity_tests.rs"]
mod tests;
