//! Content search dispatch and exact-literal or semantic retrieval.

use super::candidates::{candidate_from_node, capped_preview_from_text};
use super::content_candidates::{
    Bm25Row, ContentRoles, ContentRows, FallbackRoles, SemanticStrengthProfile, SignatureRows,
    content_candidates, content_filter_counts, deduplicate_content_candidates,
    eligible_filtered_content_rows, map_content_rows, retain_content_filters, set_candidate_role,
};
use super::declarations::push_scope_declarations;
use super::navigation::{parse_item_kind_set, validate_scope_if_snapshot};
use super::response::{
    append_semantic_readiness_diagnostics, list_meta_with_total, response_with_candidates,
    stale_bm25_diagnostic,
};
use super::{CONTENT_FETCH, CONTENT_FETCH_MAX, DISCOVER_PREVIEW_MAX_CHARS};
use super::{
    DiscoverCandidate, DiscoverDiagnostic, DiscoverMatch, DiscoverResponse, DiscoverSummary,
    DiscoverTarget, IndexState, MatchSource, ScoreKind,
};
use crate::params::{ByContentKind, ByContentParams, WorkspaceSearchMode, WorkspaceSearchParams};
use crate::response::{ListMeta, ListPage, page_list};
use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_engine_search::{QueryReading, plain_query};
use rmc_graph_codemap::{SeedHit, resolve_hit_to_item};
use rmc_graph_model::{ItemKind, NodeId};
use rmc_graph_similarity::{
    BM25_WINDOW_MAX, CodeRole, ExcludedByRole, KnnOptions, MemoizedQueryVectorCache, MissingPolicy,
    NodeHit, OverFetch, QueryVectorCache, QueryVectorSource, RoleMap, adaptive_window,
    knn_scope_role_counts, load_cached_query_vector, role_of_lines, semantic_search_cached,
};
use rmc_graph_store::OpenedSnapshot;
use rmc_indexing::indexing::open_bm25_search;
use rmc_runtime::SearchRuntimeCache;
use rmc_runtime::project_paths::ProjectPaths;
use rmcp::ErrorData as McpError;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub async fn by_content(
    directory: &str,
    root: &rmc_workspace_fs::WorkspaceFs,
    dir_path: &Path,
    paths: &ProjectPaths,
    backend: &EmbeddingBackend,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: ByContentParams,
    page: ListPage,
    search_cache: Option<&SearchRuntimeCache>,
    runtime: &rmc_runtime::RuntimeState,
) -> Result<DiscoverResponse, McpError> {
    if params.query.trim().is_empty() {
        return Err(McpError::invalid_params(
            "by_content requires a non-empty query (request.params.query)",
            Some(serde_json::json!({
                "kind": "missing_field",
                "field": "request.params.query",
            })),
        ));
    }
    let item_kind_filter = if params.filters.item_kinds.is_empty() {
        None
    } else {
        parse_item_kind_set(
            Some(&params.filters.item_kinds),
            "request.params.filters.item_kinds",
        )?
        .map(|set| set.into_iter().collect::<Vec<_>>())
    };
    // The role selection (`.plans/test-role-filter.md`, step 4; kNN fixes 6.2 & 6.3).
    // Even on a stale snapshot, `resolve_file_line` and `role_of_lines` verify each file's hash
    // via `snap.line_to_byte`, so unchanged files safely match stale-snapshot nodes and roles,
    // while changed/new files (or missing snapshots) fall back to package path-rule roles and
    // synthesized v2 rows.
    let (selection, deprecated_parameter) = ContentRoles::from_params(&params);
    let row_snapshot = readiness.snapshot;
    let packages = rmc_tools_common::source_roots::WorkspacePackages::discover(root);
    let fallback_roles = FallbackRoles {
        packages: (!readiness.is_fresh()).then_some(&packages),
    };
    // TM-11: `filters.target_kinds` is a closed set in the request type, so an
    // unknown kind is refused while the request is parsed — before any graph
    // state is opened or checked.
    validate_scope_if_snapshot(row_snapshot, params.scope.as_ref())?;
    let wants_bm25 = matches!(params.kind, ByContentKind::Text | ByContentKind::Hybrid);
    // A query with no included term is refused from its text alone, before any index work, so
    // it is never a proved-empty answer whatever the index state.
    if wants_bm25 && let Err(refusal) = plain_query(&params.query) {
        return Err(McpError::invalid_params(
            refusal.to_string(),
            Some(serde_json::json!({
                "kind": "invalid_value",
                "field": "request.params.query",
            })),
        ));
    }
    let wants_semantic = matches!(params.kind, ByContentKind::Semantic | ByContentKind::Hybrid);
    // A stale index may reference deleted files: skip the BM25 leg up front and
    // report staleness instead. Hybrid degrades to semantic-only, mirroring how
    // a missing index already degrades.
    let bm25_stale = matches!(
        readiness.bm25_state,
        rmc_runtime::readiness::Bm25State::Stale
    );
    let role_map = match row_snapshot.map(RoleMap::for_snapshot).transpose() {
        Ok(map) => map,
        Err(error) => {
            return Err(McpError::internal_error(
                format!("role map: {error:#}"),
                Some(serde_json::json!({
                    "kind": "internal_error",
                    "field": "request",
                })),
            ));
        }
    };
    let needed_rows = page.offset.saturating_add(page.limit).max(1);
    // Keep BM25 and Semantic candidate pools symmetric (>= CONTENT_FETCH) under
    // hybrid RRF fusion so pages 1..=3 under the lean hybrid default limit (15)
    // fuse the exact same top-50 set without rank distortion or page drift.
    let bm25_needed_rows = if matches!(params.kind, ByContentKind::Hybrid) {
        needed_rows.max(CONTENT_FETCH)
    } else {
        needed_rows
    };
    let mut bm25_window: Option<OverFetch> = None;
    let mut bm25_read: Option<OverFetch> = None;
    let mut bm25_diagnostics = Vec::new();
    let bm25_rows: Vec<Bm25Row> = if wants_bm25 && !bm25_stale {
        match runtime
            .open_tantivy_root(&paths.tantivy_rel)
            .and_then(|root| open_bm25_search(root).map_err(Into::into))
        {
            Ok(search) => {
                if let Ok(QueryReading::PlainTerms(applied)) = search.query_reading(&params.query) {
                    bm25_diagnostics.push(DiscoverDiagnostic::RequestNotice {
                        notice: "query_read_as_plain_terms",
                        field: "request.params.query".to_string(),
                        requested: Some(serde_json::json!(params.query)),
                        applied: Some(serde_json::json!(applied)),
                        message: "the query parser rejected the query's syntax, so BM25 read its plain terms".to_string(),
                    });
                }
                // Grow the window until the page is full of rows that the role filter (snapshot
                // RoleMap + path-rule fallback on stale/missing snapshots) and content filters
                // keep.
                let (rows, over_fetch, failure) = read_bm25_leg(
                    bm25_needed_rows,
                    |window| search.search(&params.query, window),
                    |rows: &[Bm25Row]| {
                        eligible_filtered_content_rows(
                            row_snapshot,
                            dir_path,
                            rows,
                            &map_content_rows(
                                row_snapshot,
                                role_map.as_deref(),
                                fallback_roles,
                                dir_path,
                                rows,
                            ),
                            selection,
                            &params,
                        )
                    },
                );
                bm25_diagnostics.extend(failure);
                bm25_window = Some(over_fetch);
                bm25_read = Some(over_fetch);
                rows
            }
            // A fresh index that does not open is a failed read, not an empty one; a missing or
            // stale index has its own setup diagnostic below.
            Err(error) => {
                if matches!(
                    readiness.bm25_state,
                    rmc_runtime::readiness::Bm25State::Fresh
                ) {
                    bm25_diagnostics.push(DiscoverDiagnostic::PartialCoverage {
                        mode: "by_content".to_string(),
                        reason: format!("the BM25 index could not be opened: {error:#}"),
                    });
                }
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let semantic_plan = SemanticContentRead::for_page(page);
    let semantic_outcome = if wants_semantic {
        // knn-eval step 0: the query vector of a text is kept in the artifact root, so the same
        // text with the same embedder asks the provider once.
        let query_vectors = MemoizedQueryVectorCache::new(rmc_runtime::ArtifactQueryVectors::new(
            runtime.artifact_root().clone(),
        ));
        semantic_content_hits(
            root,
            dir_path,
            backend,
            readiness,
            &params,
            selection,
            item_kind_filter,
            semantic_plan.fetch_top_k(),
            search_cache,
            Some(&query_vectors),
        )
        .await?
    } else {
        SemanticLegOutcome::default()
    };
    let SemanticLegOutcome {
        hits: semantic_hits,
        scope_counts: semantic_counts,
        auto_embedded_complete,
        gated_to_cached_only: semantic_gated_to_cached_only,
        query_vector,
    } = semantic_outcome;
    let (semantic_hits, semantic_read) = apply_semantic_floor(semantic_plan, semantic_hits);
    let mut diagnostics = bm25_diagnostics;
    if wants_bm25 {
        match readiness.bm25_state {
            rmc_runtime::readiness::Bm25State::Missing => {
                diagnostics.push(DiscoverDiagnostic::RequiresChunkIndex {
                    index: "bm25_chunks",
                    state: IndexState::Missing,
                    embedding_profile: None,
                    path: Some(paths.tantivy_rel.to_path_buf().display().to_string()),
                    setup_action: crate::response::SetupAction::workspace_prepare_bm25(
                        directory, false,
                    ),
                    message: "BM25 index is missing; run workspace(action=\"prepare\", target=\"bm25\") for this workspace"
                        .to_string(),
                });
            }
            rmc_runtime::readiness::Bm25State::Stale => {
                diagnostics.push(stale_bm25_diagnostic(
                    directory,
                    Some(paths.tantivy_rel.to_path_buf().display().to_string()),
                    "BM25 index is stale (workspace changed since last prepare); run workspace(action=\"prepare\", target=\"bm25\", force_rebuild=true) for this workspace".to_string(),
                ));
            }
            rmc_runtime::readiness::Bm25State::Fresh => {}
        }
    }
    if wants_semantic && (!auto_embedded_complete || semantic_gated_to_cached_only) {
        append_semantic_readiness_diagnostics(&mut diagnostics, directory, readiness, backend);
    }
    // One leg with rows and one with none: the fused list has one leg. Two legs that both ran and
    // found nothing are no partial coverage: the miss is proved by both (a leg that did not run
    // has its own setup diagnostic). A semantic leg whose hits are all under the score floor ran
    // and read past every match, so it is not a missing leg.
    if matches!(params.kind, ByContentKind::Hybrid)
        && (bm25_rows.is_empty() != (semantic_read.read == 0))
    {
        diagnostics.push(DiscoverDiagnostic::PartialCoverage {
            mode: "by_content".to_string(),
            reason:
                "hybrid requested but one retrieval leg produced no candidates or was unavailable"
                    .to_string(),
        });
    }

    let rows = if matches!(params.kind, ByContentKind::ExactLiteral) {
        exact_literal_candidates(
            dir_path,
            row_snapshot,
            role_map.as_deref(),
            fallback_roles,
            selection,
            &params,
            &mut diagnostics,
        )
        .await?
    } else {
        content_candidates(
            dir_path,
            row_snapshot,
            role_map.as_deref(),
            fallback_roles,
            &packages,
            selection,
            &params,
            bm25_rows,
            semantic_hits,
            SignatureRows {
                fresh: readiness.is_fresh(),
                doc: !page.summary,
            },
            &mut diagnostics,
        )?
    };
    let ContentRows {
        candidates: rows,
        removed_rows,
        hidden_hits,
        unknown_role_rows,
        removed_by_filter,
        semantic_strength,
    } = rows;
    // The scope counts are the KNN leg's when it ran; otherwise the same counts come from the
    // seed enumeration (on fresh or stale snapshots), plus any kept fallback rows whose role
    // remained `Unknown` after snapshot + path-rule classification.
    let scope_counts = match (semantic_counts, row_snapshot) {
        (Some(counts), _) => Some(counts),
        (None, Some(snap)) => {
            let opts = KnnOptions {
                top_k: 0,
                missing_policy: MissingPolicy::CachedOnly,
                exclude: Vec::new(),
                crate_filter: params
                    .scope
                    .as_ref()
                    .and_then(|scope| scope.crate_name.clone()),
                kind_filter: None,
                roles: selection.filter,
                snapshot_fresh: readiness.is_fresh(),
            };
            knn_scope_role_counts(snap, &opts).ok().map(|(excl, unk)| {
                let extra = if readiness.is_fresh() {
                    0
                } else {
                    unknown_role_rows
                };
                (excl, unk + extra)
            })
        }
        (None, None) => Some((ExcludedByRole::default(), unknown_role_rows)),
    };
    let roles_available = role_map.is_some() || fallback_roles.packages.is_some();
    push_content_role_diagnostic(
        &mut diagnostics,
        selection,
        roles_available,
        scope_counts,
        removed_rows,
        hidden_hits.into_counts(),
        bm25_window,
        deprecated_parameter,
    );
    let total = rows.len();
    let semantic_leg = wants_semantic.then_some(semantic_read);
    if let Some(reason) = bounded_read_can_miss_rows(bm25_read, semantic_leg, total, needed_rows) {
        diagnostics.push(DiscoverDiagnostic::PartialCoverage {
            mode: "by_content".to_string(),
            reason,
        });
    }
    let crate_name = params
        .scope
        .as_ref()
        .and_then(|scope| scope.crate_name.clone());
    let module = params.scope.as_ref().and_then(|scope| scope.module.clone());
    let (list_meta, candidates) = page_list(rows, page);
    // On-point slice 5 (defects `01 I-10`, `03 I-5`) and kNN fix 5.5: `list_meta` says whether a
    // next page exists and whether the total counts only the matches that a bounded read reached.
    let content_order_by = match params.kind {
        ByContentKind::Text => "relevance_desc",
        ByContentKind::Semantic => "similarity_desc",
        ByContentKind::Hybrid => "rrf_score_desc",
        ByContentKind::ExactLiteral => "file_then_line",
    };
    let list_meta = content_list_meta(list_meta, total, semantic_leg, bm25_read)
        .with_order_by(content_order_by);
    let mut response = response_with_candidates(
        "by_content",
        directory,
        params.scope,
        list_meta,
        candidates,
        diagnostics,
    );
    // The semantic leg reads the embeddings of graph items, and a declaration that the build
    // dropped has no node and no embedding: the rows of a scope with dropped declarations can
    // miss items. The text and the literal scans read the source files, where a dropped
    // declaration still is, so their rows do not depend on the declarations.
    if wants_semantic {
        if let Some(snap) = row_snapshot {
            push_scope_declarations(
                &mut response,
                snap,
                crate_name.as_deref(),
                module.as_deref(),
                selection.filter,
                "by_content",
                "the rows are true, but the semantic leg reads graph items, and an item that the build dropped has no embedding",
            );
        }
    }
    // `match.source` reports the per-candidate EFFECTIVE retrieval source (see
    // `hybrid_match_provenance`); preserve the requested mode here so a
    // degraded hybrid call is still recognizable as hybrid-requested.
    let mut mode_metadata = content_mode_metadata(
        params.kind,
        wants_semantic.then_some(semantic_read),
        bm25_read,
    );
    add_content_filter_metadata(&mut mode_metadata, &params.filters, &removed_by_filter);
    // On-point slice 6b (proposal 12, richer answers; defect `08 I-16`): a semantic or hybrid
    // search names the profile that embedded the query and ranked the items, and says when only
    // the cached item vectors were read (a metered profile never embeds an item on a read).
    if wants_semantic {
        mode_metadata["embedding_profile"] = serde_json::json!(backend.profile.name());
        if matches!(
            rmc_runtime::readiness::discover_missing_policy(backend),
            MissingPolicy::CachedOnly
        ) {
            mode_metadata["vectors"] = serde_json::json!("cached_only");
        }
        // knn-eval step 0: `cached` means the query text cost no provider request.
        if let Some(label) = query_vector.label() {
            mode_metadata["query_vector"] = serde_json::json!(label);
        }
        if let Some(bands) = semantic_strength.and_then(SemanticStrengthProfile::to_metadata_value)
        {
            mode_metadata["strength_bands"] = bands;
        }
    }
    let has_metadata = mode_metadata
        .as_object()
        .is_some_and(|object| !object.is_empty());
    response.summary = has_metadata.then(|| DiscoverSummary {
        workspace_overview: None,
        clusters: None,
        structural_aggregate: None,
        mode_metadata: Some(mode_metadata),
        coverage: None,
    });
    Ok(response)
}

/// Add the content filters of the request (`filters`, only the ones that it sets, and `scope`
/// when it is set) and the rows that each one removed (`removed_by_filter`) to the
/// `summary.mode_metadata` of `by_content`. The counts are over the rows that the retrieval read,
/// before the page. A request with no content filter gives neither field.
pub(crate) fn add_content_filter_metadata(
    metadata: &mut serde_json::Value,
    _filters: &crate::params::ByContentFilters,
    removed_by_filter: &std::collections::BTreeMap<&'static str, usize>,
) {
    // The request's filters are not echoed (on-point slice 1, proposal 7.1.5, defect `03 I-10`:
    // the echo showed an ignored `filters.test` as applied); `removed_by_filter` names each
    // filter that removed rows.
    if !removed_by_filter.is_empty() {
        metadata["removed_by_filter"] = serde_json::json!(removed_by_filter);
    }
}

/// Whether `total_match_count` of `by_content` is only a lower bound: a retrieval leg stopped at
/// its read cap before it read every match.
pub(crate) fn total_is_lower_bound(
    semantic: Option<SemanticLegRead>,
    bm25_read: Option<OverFetch>,
) -> bool {
    semantic.is_some_and(SemanticLegRead::capped) || bm25_read.is_some_and(|read| !read.exhausted)
}

/// kNN fix 5.5: set `has_more` and `total_is_lower_bound` on `by_content`'s `ListMeta`.
///
/// - `total_is_lower_bound` is `Some(true)` whenever a retrieval leg stopped at its read cap.
/// - `has_more` is `true` when rows follow this page in the current list, when the BM25 window
///   did not exhaust its matches, or when a deeper page raises the semantic read cap (up to
///   [`CONTENT_FETCH_MAX`]).
/// - At [`CONTENT_FETCH_MAX`] (with no unexhausted BM25 leg), the last page keeps
///   `total_is_lower_bound = Some(true)` and sets `has_more = Some(false)` so the caller gets no
///   cursor past the hard maximum.
pub(crate) fn content_list_meta(
    meta: ListMeta,
    total: usize,
    semantic: Option<SemanticLegRead>,
    bm25_read: Option<OverFetch>,
) -> ListMeta {
    let meta = list_meta_with_total(meta, total);
    let next = meta.offset.saturating_add(meta.returned_match_count);
    let lower_bound = total_is_lower_bound(semantic, bm25_read);
    let can_grow = semantic.is_some_and(|read| read.next_page_grows(next, meta.limit))
        || bm25_read.is_some_and(|read| !read.exhausted);
    let mut meta = meta.with_has_more(can_grow);
    if lower_bound {
        meta.total_is_lower_bound = Some(true);
    }
    meta
}

/// `summary.mode_metadata` of `by_content`: the semantic score floor and the hits under it, and,
/// when `total_match_count` is only a lower bound (`list_meta.total_is_lower_bound`), why
/// (`total_bound`).
pub(crate) fn content_mode_metadata(
    _kind: ByContentKind,
    semantic: Option<SemanticLegRead>,
    bm25_read: Option<OverFetch>,
) -> serde_json::Value {
    // On-point slice 1 (proposal 7.1.5): no echo of the request (`requested_mode`) and no fixed
    // prose (`score_semantics`, `reads`, the score floor): the `kind` description of the schema
    // gives them. The facts of this answer stay: the hits under the floor and the lower-bound
    // total (7.8).
    let mut metadata = serde_json::json!({});
    if let Some(semantic) = semantic
        && semantic.below_floor > 0
    {
        metadata["semantic_score_floor"] = serde_json::json!(SEMANTIC_SCORE_FLOOR);
        metadata["semantic_below_floor"] = serde_json::json!(semantic.below_floor);
    }
    let mut bounds = Vec::new();
    if let Some(semantic) = semantic.filter(|read| read.capped()) {
        bounds.push(format!(
            "the semantic leg read its cap of the best {} items",
            semantic.cap
        ));
    }
    if let Some(read) = bm25_read.filter(|read| !read.exhausted) {
        bounds.push(format!(
            "the BM25 window read {} chunks and did not read every match",
            read.window
        ));
    }
    // On-point slice 5: the flag itself is `list_meta.total_is_lower_bound`; this says why.
    if !bounds.is_empty() {
        metadata["total_bound"] = serde_json::json!(bounds.join("; "));
    }
    metadata
}

/// The BM25 leg of `by_content`: grow the window until the page is full ([`adaptive_window`]).
/// A failed read keeps the rows read before it and comes back as a `PartialCoverage` diagnostic,
/// so a failed read is never a proved-empty answer.
pub(crate) fn read_bm25_leg<T, E: std::fmt::Display>(
    needed_rows: usize,
    fetch: impl FnMut(usize) -> Result<Vec<T>, E>,
    eligible: impl FnMut(&[T]) -> usize,
) -> (Vec<T>, OverFetch, Option<DiscoverDiagnostic>) {
    let (rows, over_fetch, failure) =
        adaptive_window(needed_rows, BM25_WINDOW_MAX, fetch, eligible);
    let diagnostic = failure.map(|error| DiscoverDiagnostic::PartialCoverage {
        mode: "by_content".to_string(),
        reason: format!(
            "a BM25 read failed ({error}); the answer holds the {} chunks read before it",
            rows.len()
        ),
    });
    (rows, over_fetch, diagnostic)
}

/// Why a page with fewer rows than it asked for can miss matches: a retrieval leg read a bounded
/// number of rows and did not read every match, so the filters can have removed rows that a
/// larger read would replace. `None` when the page is full or every leg read every match.
pub(crate) fn bounded_read_can_miss_rows(
    bm25_read: Option<OverFetch>,
    semantic_read: Option<SemanticLegRead>,
    rows: usize,
    needed_rows: usize,
) -> Option<String> {
    if rows >= needed_rows {
        return None;
    }
    if let Some(read) = bm25_read.filter(|read| !read.exhausted) {
        let window = read.window;
        let stop = if read.stopped_at_max {
            format!("the BM25 window reached its maximum of {window} chunks")
        } else {
            format!("the BM25 window read {window} chunks")
        };
        return Some(format!(
            "{stop} and did not read every match; the filters kept {rows} rows, fewer than the {needed_rows} rows of the page, so more matches can exist"
        ));
    }
    semantic_read
        .filter(|read| read.capped() && rows < read.cap)
        .map(|read| {
            format!(
                "the semantic leg reads the best {} items; the filters kept {rows} rows, fewer than the {needed_rows} rows of the page, so more matches can exist",
                read.cap
            )
        })
}

#[derive(Debug, Deserialize)]
struct ExactLiteralSearchResponse {
    status: String,
    total_matches: usize,
    work_capped: bool,
    matches: Vec<ExactLiteralMatch>,
}

#[derive(Debug, Deserialize)]
struct ExactLiteralMatch {
    path: String,
    byte_start: usize,
    byte_end: usize,
    line: usize,
    column: usize,
    preview: String,
    #[serde(default)]
    preview_byte_start: usize,
    #[serde(default)]
    preview_truncated: bool,
}

/// The longest preview of a literal match, in characters.
const LITERAL_PREVIEW_CHARS: usize = 160;

/// The most literal matches one `exact_literal` request materializes, over all its scans.
const EXACT_LITERAL_MATCH_LIMIT: usize = 1_000;

/// The preview of a literal match: the source line that holds the match, with its indentation
/// trimmed. A line longer than [`LITERAL_PREVIEW_CHARS`] is cut around the match at word ends,
/// with `…` at each cut end, so the match is always in the preview. `window` is the search
/// preview, which starts at byte `window_start` of the file; `cut_at_end` says that the file goes
/// on after the window. `None` when the match is not inside the window.
pub(crate) fn literal_line_preview(
    window: &str,
    window_start: usize,
    cut_at_end: bool,
    byte_start: usize,
    byte_end: usize,
) -> Option<String> {
    let rel_start = byte_start.checked_sub(window_start)?;
    let rel_end = byte_end.checked_sub(window_start)?.min(window.len());
    if rel_start > rel_end
        || !window.is_char_boundary(rel_start)
        || !window.is_char_boundary(rel_end)
    {
        return None;
    }
    let line_start = window[..rel_start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = window[rel_end..]
        .find('\n')
        .map_or(window.len(), |index| rel_end + index);
    let mut left_cut = line_start == 0 && window_start > 0;
    let mut right_cut = line_end == window.len() && cut_at_end;
    let (mut from, mut to) = (line_start, line_end);
    let match_chars = window[rel_start..rel_end].chars().count();
    let side = LITERAL_PREVIEW_CHARS.saturating_sub(match_chars) / 2;
    if window[from..rel_start].trim_start().chars().count() > side {
        // Keep the last `side` characters before the match.
        if let Some((index, _)) = window[from..rel_start].char_indices().rev().nth(side) {
            from += index;
            left_cut = true;
        }
    }
    if window[rel_end..to].chars().count() > side {
        // Keep the first `side` characters after the match.
        if let Some((index, _)) = window[rel_end..to].char_indices().nth(side) {
            to = rel_end + index;
            right_cut = true;
        }
    }
    // A cut end moves to a word end, when there is one between the cut and the match.
    if left_cut && let Some(space) = window[from..rel_start].find(char::is_whitespace) {
        from += space;
    }
    if right_cut && let Some(space) = window[rel_end..to].rfind(char::is_whitespace) {
        to = rel_end + space;
    }
    let text = window[from..to].trim();
    let mut preview = String::new();
    if left_cut {
        preview.push_str("… ");
    }
    preview.push_str(text);
    if right_cut {
        preview.push_str(" …");
    }
    Some(preview)
}

pub(crate) async fn exact_literal_candidates(
    dir_path: &Path,
    snap: Option<&OpenedSnapshot>,
    roles: Option<&RoleMap>,
    fallback_roles: FallbackRoles<'_>,
    selection: ContentRoles,
    params: &ByContentParams,
    diagnostics: &mut Vec<DiscoverDiagnostic>,
) -> Result<ContentRows, McpError> {
    // On-point walk fix: one bounded scan per workspace source root, so the documentation and
    // scratch trees beside the packages are never walked; the whole workspace only when the
    // layout cannot be read with certainty.
    let starts = rmc_tools_common::source_roots::rust_source_search_starts(dir_path).map_or_else(
        || vec![None],
        |starts| starts.into_iter().map(Some).collect(),
    );
    let mut search = ExactLiteralSearchResponse {
        status: "complete".to_string(),
        total_matches: 0,
        work_capped: false,
        matches: Vec::new(),
    };
    for start in starts {
        let result = crate::workspace::workspace_search(WorkspaceSearchParams {
            workspace: dir_path.display().to_string(),
            path: start,
            query: params.query.clone(),
            mode: WorkspaceSearchMode::Literal,
            case_sensitive: true,
            extensions: vec!["rs".to_string()],
            path_contains: params.filters.path_contains.clone(),
            offset: 0,
            limit: EXACT_LITERAL_MATCH_LIMIT,
            preview_bytes: DISCOVER_PREVIEW_MAX_CHARS,
            max_files: 10_000,
            max_total_bytes: 256 * 1024 * 1024,
            max_file_bytes: 16 * 1024 * 1024,
        })
        .await?;
        let body = result
            .content
            .first()
            .and_then(|content| content.as_text())
            .map(|text| text.text.as_str())
            .ok_or_else(|| {
                McpError::internal_error(
                    "workspace_search returned no JSON text",
                    Some(serde_json::json!({
                        "kind": "internal_error",
                        "field": "request",
                    })),
                )
            })?;
        let part: ExactLiteralSearchResponse = serde_json::from_str(body).map_err(|error| {
            McpError::internal_error(
                format!("decode exact literal search: {error}"),
                Some(serde_json::json!({
                    "kind": "internal_error",
                    "field": "request",
                })),
            )
        })?;
        if part.status != "complete" && search.status == "complete" {
            search.status = part.status;
        }
        search.total_matches += part.total_matches;
        search.work_capped |= part.work_capped;
        search.matches.extend(part.matches);
    }
    search.matches.truncate(EXACT_LITERAL_MATCH_LIMIT);
    if search.work_capped || search.matches.len() < search.total_matches {
        diagnostics.push(DiscoverDiagnostic::PartialCoverage {
            mode: "by_content_exact_literal".to_string(),
            reason: format!(
                "exact literal scan status={} found {} matches but materialized {}; narrow path filters when complete occurrence coverage is required",
                search.status,
                search.total_matches,
                search.matches.len()
            ),
        });
    }

    let mut out = ContentRows::default();
    let mut candidates: Vec<DiscoverCandidate> = Vec::new();
    // One row for each item: the first match in an item is its row, and the row counts the
    // item's matches in `details.hits` when there is more than one.
    let mut item_rows = std::collections::HashMap::<NodeId, usize>::new();
    let rtxn = snap.and_then(|snapshot| snapshot.read_txn().ok());
    for hit in search.matches {
        let line = hit.line as u32;
        let node = match (snap, rtxn.as_ref()) {
            (Some(snapshot), Some(rtxn)) => {
                let seed = SeedHit {
                    file_path: PathBuf::from(&hit.path),
                    line_start: line,
                    line_end: line,
                    score: 1.0,
                };
                // No sealed source fact (or a changed file): keep the literal
                // match without a node; never map its live offsets. The copies of
                // one item map to its representative. On-point slice 5b (`03 I-8`):
                // the innermost item of any kind, so a match on a const's own line
                // names the const.
                resolve_hit_to_item(snapshot, &seed)
                    .ok()
                    .flatten()
                    .map(|node_id| roles.map_or(node_id, |roles| roles.representative(node_id)))
                    .and_then(|node_id| {
                        snapshot
                            .node(rtxn, node_id)
                            .ok()
                            .flatten()
                            .map(|node| (node_id, node))
                    })
            }
            _ => None,
        };
        // The role of the match: its item's, or the role of its line (through the sealed line
        // table, so a changed file never lends its live offsets); on stale/missing snapshots falls
        // back to package path rules before `Unknown`.
        let role = match (node.as_ref(), snap, roles) {
            (Some((node_id, _)), _, Some(roles)) => roles.role_of_node(*node_id),
            (None, Some(snapshot), Some(roles)) => {
                let from_snap = role_of_lines(snapshot, roles, &hit.path, (line, line));
                if from_snap != CodeRole::Unknown {
                    from_snap
                } else {
                    fallback_roles.classify_path(&hit.path)
                }
            }
            _ => fallback_roles.classify_path(&hit.path),
        };
        if !selection.admits(role) {
            if node.is_none() {
                out.removed_rows.record(role);
            }
            out.hidden_hits
                .record(node.as_ref().map(|(node_id, _)| *node_id), role);
            continue;
        }
        if role == CodeRole::Unknown {
            out.unknown_role_rows += 1;
        }
        // One row shape for every match: `file` and `span` are the literal's own place (so the
        // row's lines are the match's line), `details.column` its column, and `preview` the line
        // that holds it. A match inside an item also names the item (`qualified_name`, `kind`,
        // `item_kind`, `visibility`), and its target is the item.
        let byte_start = u32::try_from(hit.byte_start).map_err(|_| {
            McpError::invalid_params(
                "literal match byte offset exceeds u32 graph span range",
                Some(serde_json::json!({
                    "kind": "invalid_value",
                    "field": "request",
                })),
            )
        })?;
        let byte_end = u32::try_from(hit.byte_end).map_err(|_| {
            McpError::invalid_params(
                "literal match byte offset exceeds u32 graph span range",
                Some(serde_json::json!({
                    "kind": "invalid_value",
                    "field": "request",
                })),
            )
        })?;
        let preview = literal_line_preview(
            &hit.preview,
            hit.preview_byte_start,
            hit.preview_truncated,
            hit.byte_start,
            hit.byte_end,
        )
        .or_else(|| capped_preview_from_text(&hit.preview));
        let mut candidate = match node {
            Some((node_id, node)) => {
                if let Some(&row) = item_rows.get(&node_id) {
                    let details = candidates[row]
                        .details
                        .get_or_insert_with(|| serde_json::json!({}));
                    let hits = details["hits"].as_u64().unwrap_or(1) + 1;
                    details["hits"] = serde_json::json!(hits);
                    continue;
                }
                item_rows.insert(node_id, candidates.len());
                let mut candidate =
                    candidate_from_node(&node, MatchSource::Exact, ScoreKind::Boolean, 0);
                candidate.display_name = None;
                candidate
            }
            None => DiscoverCandidate {
                declaration_node_id: None,
                target: DiscoverTarget {
                    qualified_name: None,
                    file: Some(hit.path.clone()),
                    byte_start: Some(byte_start),
                    byte_end: Some(byte_end),
                },
                qualified_name: None,
                display_name: None,
                kind: None,
                item_kind: None,
                target_kind: None,
                file: None,
                line_start: None,
                line_end: None,
                span: None,
                visibility: None,
                signature: None,
                doc: None,
                module_file: None,
                semantic_facts: None,
                details: None,
                match_info: DiscoverMatch {
                    source: MatchSource::Exact,
                    score: Some(1.0),
                    raw_score: Some(1.0),
                    strength: None,
                    rank: 0,
                    fused_from: Vec::new(),
                    score_kind: ScoreKind::Boolean,
                    source_shown: false,
                },
                preview: None,
            },
        };
        candidate.file = Some(hit.path);
        candidate.span = Some((byte_start, byte_end));
        candidate.details = Some(serde_json::json!({ "column": hit.column }));
        candidate.preview = preview;
        set_candidate_role(&mut candidate, role);
        candidates.push(candidate);
    }
    candidates = deduplicate_content_candidates(candidates);
    out.removed_by_filter = content_filter_counts(params);
    retain_content_filters(snap, &mut candidates, params, &mut out.removed_by_filter);
    for (index, candidate) in candidates.iter_mut().enumerate() {
        candidate.match_info.rank = index + 1;
    }
    out.candidates = candidates;
    Ok(out)
}

/// The lowest cosine similarity that the semantic leg keeps. A score at or under 0 says that the
/// item is not like the query, and RRF would rank it by its position only: such hits go before
/// the fusion. The KNN order is by score, so the hits after the first one under the floor are
/// under it too.
pub(crate) const SEMANTIC_SCORE_FLOOR: f32 = 0.0;

/// kNN fix 5.5: the size of one semantic read of `by_content` and whether a deeper page reads
/// more. Mirrors `SimilarToRead` (fix 5.1): every page up to rank [`CONTENT_FETCH`] reads the
/// same 50-item list, deeper pages read `offset + limit` up to [`CONTENT_FETCH_MAX`], and the
/// scan asks for one extra row to detect whether another item passes [`SEMANTIC_SCORE_FLOOR`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SemanticContentRead {
    /// The semantic items kept from the KNN scan, before the score floor and the page.
    pub(crate) size: usize,
    /// A deeper page can raise `size`: true when `size < CONTENT_FETCH_MAX`.
    pub(crate) grows: bool,
}

impl SemanticContentRead {
    /// [`CONTENT_FETCH`] for pages within ranks `1..=CONTENT_FETCH`, or `offset + limit` for a
    /// deeper page, clamped to [`CONTENT_FETCH_MAX`].
    pub(crate) fn for_page(page: ListPage) -> Self {
        let size = page
            .offset
            .saturating_add(page.limit)
            .clamp(CONTENT_FETCH, CONTENT_FETCH_MAX);
        Self {
            size,
            grows: size < CONTENT_FETCH_MAX,
        }
    }

    /// Ask KNN for one extra row past `size` so [`apply_semantic_floor`] knows whether another
    /// item over [`SEMANTIC_SCORE_FLOOR`] exists past this read.
    pub(crate) fn fetch_top_k(self) -> usize {
        self.size.saturating_add(1)
    }
}

/// How the semantic leg of `by_content` read its scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SemanticLegRead {
    /// The cap of this semantic read (`CONTENT_FETCH..=CONTENT_FETCH_MAX`).
    pub(crate) cap: usize,
    /// The hits that the KNN scan gave within `cap` (at most `cap`).
    pub(crate) read: usize,
    /// The hits within `cap` that the score floor removed.
    pub(crate) below_floor: usize,
    /// True when the scan found another item over [`SEMANTIC_SCORE_FLOOR`] past `cap`.
    pub(crate) capped: bool,
    /// True when a deeper page can raise `cap` (`cap < CONTENT_FETCH_MAX`).
    pub(crate) grows: bool,
}

impl SemanticLegRead {
    /// The KNN scan stopped at `cap` with another item over [`SEMANTIC_SCORE_FLOOR`] past it:
    /// more matches exist after `cap`. A hit at or under the floor proves that the scan read past
    /// every match.
    pub(crate) fn capped(self) -> bool {
        self.capped
    }

    /// Whether the page starting at `next_offset` with `limit` would raise this semantic read
    /// past `cap`. False when not capped, false at [`CONTENT_FETCH_MAX`] (`!grows`), and false
    /// when post-retrieval filters leave `next_offset + limit <= cap` (so the next page would
    /// clamp to the same `cap` and return no new rows).
    pub(crate) fn next_page_grows(self, next_offset: usize, limit: usize) -> bool {
        self.capped && self.grows && next_offset.saturating_add(limit) > self.cap
    }
}

/// Keep the first `plan.size` hits over [`SEMANTIC_SCORE_FLOOR`], count the hits within
/// `plan.size` that the floor dropped, and check the `(plan.size + 1)`-th probe hit to tell
/// whether more items over [`SEMANTIC_SCORE_FLOOR`] exist past `plan.size`.
pub(crate) fn apply_semantic_floor(
    plan: SemanticContentRead,
    mut hits: Vec<NodeHit>,
) -> (Vec<NodeHit>, SemanticLegRead) {
    let has_more_above_floor = hits
        .get(plan.size)
        .is_some_and(|next| next.score > SEMANTIC_SCORE_FLOOR);
    hits.truncate(plan.size);
    let read = hits.len();
    let kept = hits
        .into_iter()
        .filter(|hit| hit.score > SEMANTIC_SCORE_FLOOR)
        .collect::<Vec<_>>();
    let below_floor = read - kept.len();
    let capped = has_more_above_floor && below_floor == 0;
    (
        kept,
        SemanticLegRead {
            cap: plan.size,
            read,
            below_floor,
            capped,
            grows: plan.grows,
        },
    )
}

#[derive(Default)]
struct SemanticLegOutcome {
    hits: Vec<NodeHit>,
    scope_counts: Option<(ExcludedByRole, usize)>,
    auto_embedded_complete: bool,
    gated_to_cached_only: bool,
    query_vector: QueryVectorSource,
}

/// The semantic leg of `by_content`, with the role counts of its scope when it ran. The role
/// filter and any requested `item_kinds` filter run before the KNN top-K scan; the deprecated
/// tests-only selection is applied after it.
///
/// Local embedding backends use `MissingPolicy::Auto { max_missing: 256 }` (leveraging
/// `carry_over_embeddings`); metered `OpenRouter` backends remain strictly `CachedOnly`.
#[allow(clippy::too_many_arguments)]
async fn semantic_content_hits(
    root: &rmc_workspace_fs::WorkspaceFs,
    dir_path: &Path,
    backend: &EmbeddingBackend,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    params: &ByContentParams,
    selection: ContentRoles,
    item_kind_filter: Option<Vec<ItemKind>>,
    top_k: usize,
    search_cache: Option<&SearchRuntimeCache>,
    query_vectors: Option<&dyn QueryVectorCache>,
) -> Result<SemanticLegOutcome, McpError> {
    let requested = rmc_runtime::readiness::discover_missing_policy(backend);
    let Some(policy) = readiness.knn_policy(requested) else {
        return Ok(SemanticLegOutcome::default());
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
        return Ok(SemanticLegOutcome::default());
    }
    let Some(snap) = readiness.snapshot else {
        return Ok(SemanticLegOutcome::default());
    };
    let cached_query =
        query_vectors.and_then(|cache| load_cached_query_vector(backend, &params.query, cache));
    let needs_generator =
        !matches!(policy, MissingPolicy::CachedOnly) || (top_k > 0 && cached_query.is_none());
    let generator = if needs_generator {
        Some(embedding_generator_for_backend(
            search_cache,
            root,
            dir_path,
            backend,
        )?)
    } else {
        None
    };
    let opts = KnnOptions {
        top_k,
        missing_policy: policy,
        exclude: Vec::new(),
        crate_filter: params
            .scope
            .as_ref()
            .and_then(|scope| scope.crate_name.clone()),
        kind_filter: item_kind_filter,
        roles: selection.filter,
        snapshot_fresh: readiness.is_fresh(),
    };
    let output = semantic_search_cached(
        snap,
        backend,
        generator.as_ref(),
        &params.query,
        &opts,
        query_vectors,
    )
    .await
    .map_err(|e| {
        McpError::internal_error(
            format!("semantic_search: {e}"),
            Some(serde_json::json!({
                "kind": "internal_error",
                "field": "request",
            })),
        )
    })?;
    let unembedded_missing = output
        .stats
        .missing_candidates
        .saturating_sub(output.stats.embedded_candidates);
    let auto_embedded_complete = output.stats.embedded_candidates > 0
        && !output.stats.gated_to_cached_only
        && unembedded_missing == 0;
    Ok(SemanticLegOutcome {
        hits: output.hits,
        scope_counts: Some((
            output.stats.excluded_by_role,
            output.stats.unknown_role_items,
        )),
        auto_embedded_complete,
        gated_to_cached_only: output.stats.gated_to_cached_only,
        query_vector: output.stats.query_vector,
    })
}

/// Report the role filter of a `by_content` request: the removed items of the scope, the
/// removed rows with no item, the unknown items, the BM25 window, and an old parameter. Without a
/// fresh snapshot, it says that no row has a role.
fn push_content_role_diagnostic(
    diagnostics: &mut Vec<DiscoverDiagnostic>,
    selection: ContentRoles,
    roles_available: bool,
    scope_counts: Option<(ExcludedByRole, usize)>,
    removed_rows_by_role: ExcludedByRole,
    hidden_hits: std::collections::BTreeMap<&'static str, usize>,
    bm25_window: Option<OverFetch>,
    deprecated_parameter: Option<String>,
) {
    let (excluded_by_role, unknown_role_items) = scope_counts.unwrap_or_default();
    let window_full = bm25_window.is_some_and(|window| window.stopped_at_max);
    if roles_available
        && excluded_by_role.is_empty()
        && removed_rows_by_role.is_empty()
        && hidden_hits.is_empty()
        && unknown_role_items == 0
        && !window_full
        && deprecated_parameter.is_none()
    {
        return;
    }
    let mut message = if roles_available {
        format!(
            "by_content: the role filter removed {} test, {} test-support, and {} example/bench items of the scope (pass include_tests=true or include_examples=true to include them); {unknown_role_items} candidates have an unknown role and stay, marked unknown.",
            excluded_by_role.test, excluded_by_role.test_support, excluded_by_role.example_bench
        )
    } else {
        "by_content: role filter not applied: no fresh workspace(action=\"prepare\") snapshot, so the rows have no role (marked unknown).".to_string()
    };
    if !removed_rows_by_role.is_empty() {
        message.push_str(&format!(
            " It also removed {} test, {} test-support, and {} example/bench rows with no item.",
            removed_rows_by_role.test,
            removed_rows_by_role.test_support,
            removed_rows_by_role.example_bench
        ));
    }
    if let Some(window) = bm25_window.filter(|window| window.stopped_at_max) {
        message.push_str(&format!(
            " The BM25 window reached its maximum of {} chunks before the page was full.",
            window.window
        ));
    }
    if let Some(note) = &deprecated_parameter {
        message.push(' ');
        message.push_str(note);
        message.push('.');
    }
    diagnostics.push(DiscoverDiagnostic::RoleFilter {
        mode: "by_content",
        include_tests: selection.filter.include_tests,
        include_examples: selection.filter.include_examples,
        unit: None,
        excluded_by_role,
        excluded_crates_by_role: ExcludedByRole::default(),
        excluded_crate_targets: Vec::new(),
        unknown_role_items,
        removed_rows_by_role,
        skipped_files_by_role: ExcludedByRole::default(),
        bm25_window,
        deprecated_parameter,
        message,
        // With a role map, the rows that it removed are the hits of the one-line form. Without
        // one, nothing was removed, and the line says that no role was applied.
        hidden_hits: roles_available.then_some(hidden_hits),
    });
}

pub fn embedding_generator_for_backend(
    search_cache: Option<&SearchRuntimeCache>,
    root: &rmc_workspace_fs::WorkspaceFs,
    workspace: &Path,
    backend: &EmbeddingBackend,
) -> Result<EmbeddingGenerator, McpError> {
    match search_cache {
        Some(cache) => cache.get_or_create_generator_root(root, workspace, backend),
        None => EmbeddingGenerator::with_backend(backend.clone()).map_err(|e| e.to_string()),
    }
    .map_err(|e| {
        McpError::invalid_params(
            format!("Failed to initialize embedding generator: {e}"),
            Some(serde_json::json!({
                "kind": "invalid_value",
                "field": "request",
            })),
        )
    })
}

#[cfg(test)]
#[path = "../tests/discover_content_search_tests.rs"]
mod tests;
