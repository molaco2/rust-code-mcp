//! Shared response status, paging, readiness, and error helpers.

use super::{
    DiscoverCandidate, DiscoverDiagnostic, DiscoverReadiness, DiscoverResponse, DiscoverTimings,
    IndexState, IndexStatus,
};
use crate::params::DiscoverScope;
use crate::response::{ListMeta, ListPage, ReadWorkStatus, SetupAction};
use rmc_engine_embeddings::{EmbeddingBackend, ProfileRegistry};
use rmc_graph_model::ItemKind;
use rmc_runtime::project_paths::ProjectPaths;
use rmc_tools_common::wire_shape::{StatusFacts, WirePage, snake_name};
use rmcp::ErrorData as McpError;
use std::time::Instant;

pub fn response_with_candidates(
    request_kind: &'static str,
    directory: &str,
    scope: Option<DiscoverScope>,
    list_meta: ListMeta,
    candidates: Vec<DiscoverCandidate>,
    diagnostics: Vec<DiscoverDiagnostic>,
) -> DiscoverResponse {
    DiscoverResponse {
        request_kind,
        status: StatusFacts::of_word("ok"),
        next_cursor: None,
        directory: directory.to_string(),
        include_coverage: false,
        scope,
        list_meta,
        page: None,
        candidates,
        rows_only: false,
        outline: None,
        summary: None,
        diagnostics,
        work: None,
        readiness: None,
        timings: None,
        token_cost: 0,
    }
}

pub fn empty_response(
    request_kind: &'static str,
    directory: String,
    page: ListPage,
) -> DiscoverResponse {
    response_with_candidates(
        request_kind,
        &directory,
        None,
        empty_list_meta(page),
        Vec::new(),
        Vec::new(),
    )
}

pub fn requires_hypergraph_response(
    request_kind: &'static str,
    directory: &str,
    page: ListPage,
) -> DiscoverResponse {
    let mut response = empty_response(request_kind, directory.to_string(), page);
    response
        .diagnostics
        .push(DiscoverDiagnostic::RequiresHypergraph {
            setup_action: SetupAction::workspace_prepare(directory),
            message:
                "no hypergraph snapshot for this workspace; run workspace(action=\"prepare\") for this workspace"
                    .to_string(),
        });
    response
}

/// Default `page.order_by` label for static discover modes whose comparator does not vary with
/// request parameters (`15 I-13`). Parameter-dependent modes (`workspace_overview`, `lookup`,
/// `by_content`, `cluster`, `structural`, and `structural_summary(crate_metrics)`) attach their
/// comparator-co-located label directly on `ListMeta` before `finalize_response`.
pub fn default_discover_order_by(
    request_kind: &str,
    aggregate_role: Option<&str>,
) -> Option<&'static str> {
    match (request_kind, aggregate_role) {
        ("similar_to", _) => Some("similarity_desc"),
        ("by_signature" | "by_attribute" | "list_contents", _) => Some("qualified_name"),
        ("structural_summary", Some("crate_edges")) => Some("weight_desc_then_name"),
        ("structural_summary", Some("name_collisions")) => Some("finding_family_then_name"),
        ("structural_summary", Some("dead_pub_report")) => Some("crate_then_qualified_name"),
        ("structural_summary", Some("forbidden_dependencies")) => Some("rule_then_edge"),
        _ => None,
    }
}

/// The last pass of every discover response. It removes the candidate fields that only repeat
/// other fields, sets the status facts and `page`, strips redundant `mode` echoes on diagnostics,
/// and sets the timings. The snapshot fingerprint stays only in `readiness.hypergraph.fingerprint`:
/// the response has no second or third copy of it.
pub fn finalize_response(response: &mut DiscoverResponse, started: Instant) {
    for candidate in &mut response.candidates {
        candidate.drop_repeated_names();
        candidate.drop_repeated_scores();
    }
    lean_rows(response);
    if !response.include_coverage {
        lean_response(response);
    }
    let facts = compute_response_facts(response);
    response.status = facts;
    if response.list_meta.order_by.is_none() {
        let aggregate_role = response
            .summary
            .as_ref()
            .and_then(|summary| summary.structural_aggregate.as_ref())
            .map(|aggregate| aggregate.role.as_str());
        response.list_meta.order_by =
            default_discover_order_by(response.request_kind, aggregate_role);
    }
    let list = if response.rows_only && response.candidates.is_empty() {
        "rows"
    } else {
        "candidates"
    };
    response.page = Some(WirePage::from_discover_list_meta(
        list,
        &response.list_meta,
        response.next_cursor.clone(),
    ));
    strip_echoed_diagnostic_mode(response.request_kind, &mut response.diagnostics);
    // When `status.complete` is true and the caller did not ask for `include_coverage`, omit the
    // default all-capabilities coverage one-liner so unrelated Call/Reference/Type gaps do not
    // display `summary.coverage: { state: "incomplete" }` next to `status.complete: true`.
    if !response.include_coverage && facts.complete {
        if let Some(summary) = response.summary.as_mut() {
            summary.coverage = None;
            if summary.is_empty() {
                response.summary = None;
            }
        }
    }
    let syntax_audit_ms = response
        .timings
        .as_ref()
        .and_then(|timings| timings.syntax_audit_ms);
    response.timings = Some(DiscoverTimings {
        total_ms: started.elapsed().as_millis() as u64,
        syntax_audit_ms,
    });
}

fn strip_echoed_diagnostic_mode(request_kind: &str, diagnostics: &mut [DiscoverDiagnostic]) {
    for diagnostic in diagnostics {
        match diagnostic {
            DiscoverDiagnostic::PartialCoverage { mode, .. }
            | DiscoverDiagnostic::Unsupported { mode, .. } => {
                if mode == request_kind {
                    mode.clear();
                }
            }
            DiscoverDiagnostic::CostNote { mode, .. }
            | DiscoverDiagnostic::NoFilterMatches { mode, .. }
            | DiscoverDiagnostic::RoleFilter { mode, .. }
            | DiscoverDiagnostic::NotScanned { mode, .. }
            | DiscoverDiagnostic::DeclarationsIncomplete { mode, .. }
            | DiscoverDiagnostic::AuditIncomplete { mode, .. }
            | DiscoverDiagnostic::RoleFilterImplied { mode, .. } => {
                if *mode == request_kind {
                    *mode = "";
                }
            }
            _ => {}
        }
    }
}

/// The lean rows of on-point slice 6b (proposal 12, "Lean rows"; report section 11, cut 6). A
/// row does not repeat what another field or the request says:
/// - `node_kind: item` goes when the row has its `item_kind`;
/// - `match.source` goes when every row of the list has the same one (see [`DiscoverMatch`]);
/// - `details.role` goes when it is `production` (the default filter) or the audit role of the
///   request, and so do a `details.enclosing_function` that is the row itself and a
///   `details.item_kind` or `details.visibility` that the row gives.
fn lean_rows(response: &mut DiscoverResponse) {
    use serde_json::Value;
    let audit_role = response
        .summary
        .as_ref()
        .and_then(|summary| summary.structural_aggregate.as_ref())
        .map(|aggregate| aggregate.role.clone());
    let mut sources = response
        .candidates
        .iter()
        .map(|candidate| candidate.match_info.source);
    let first = sources.next();
    let mixed_sources = first.is_some_and(|first| sources.any(|source| source != first));
    for candidate in &mut response.candidates {
        candidate.match_info.source_shown = mixed_sources;
        if candidate.item_kind.is_some() && candidate.kind == Some(rmc_graph_model::NodeKind::Item)
        {
            candidate.kind = None;
        }
        let Some(Value::Object(details)) = candidate.details.as_mut() else {
            continue;
        };
        if let Some(role) = details.get("role").and_then(Value::as_str)
            && (role == "production" || Some(role) == audit_role.as_deref())
        {
            details.remove("role");
        }
        // The partner of a cluster pair row.
        if let Some(Value::Object(other)) = details.get_mut("other")
            && other.get("role").and_then(Value::as_str) == Some("production")
        {
            other.remove("role");
        }
        let enclosing_name = details.get("enclosing_function").and_then(|value| {
            value
                .as_str()
                .or_else(|| value.get("qualified_name").and_then(Value::as_str))
        });
        if enclosing_name == candidate.qualified_name.as_deref()
            && candidate.qualified_name.is_some()
        {
            details.remove("enclosing_function");
            details.remove("enclosing_function_id");
        }
        if candidate.item_kind.is_some()
            && details
                .get("item_kind")
                .and_then(Value::as_str)
                .and_then(|raw| {
                    crate::response::parse_item_kind_filter(Some(raw))
                        .ok()
                        .flatten()
                })
                == candidate.item_kind
        {
            details.remove("item_kind");
        }
        let candidate_vis = rmc_tools_common::declaration::normalize_written_visibility(
            candidate.visibility.as_deref(),
        );
        if candidate_vis.is_some()
            && details
                .get("visibility")
                .and_then(Value::as_str)
                .and_then(|raw| {
                    rmc_tools_common::declaration::normalize_written_visibility(Some(raw))
                })
                == candidate_vis
        {
            details.remove("visibility");
        }
        if details.is_empty() {
            candidate.details = None;
        }
    }
}

/// The default response of on-point slice 1 (proposal 7.1). Without `include_coverage`:
/// - every diagnostic is in its one-line form ([`DiscoverDiagnostic::lean`]);
/// - the `work` report of a full scan goes: it only repeats the request and the defaults. A
///   refused, capped, skipped, partial, or estimated scan keeps it (proposal 7.8).
fn lean_response(response: &mut DiscoverResponse) {
    for diagnostic in &mut response.diagnostics {
        diagnostic.lean();
    }
    response
        .diagnostics
        .retain(|diagnostic| !diagnostic.is_empty_role_filter_line());
    if response
        .work
        .as_ref()
        .is_some_and(|work| work.status == ReadWorkStatus::Full && !work.estimate_only)
    {
        response.work = None;
    }
}

/// The three facts of the status (on-point slice 6a, proposal 12, defect `15 I-1`), from the
/// response diagnostics and counts, one fact each:
///
/// - `answered`: the search found something (rows, a total past this page, an evaluated
///   `structural_summary` aggregate with rule verdicts or audited crates, or an uncapped
///   `cluster` scan over at least one seed); false for a miss, an estimate, a refused or
///   skipped scan, and a setup refusal;
/// - `complete`: no declaration gap and no audit uncertainty can change the answer; false for a
///   setup or stale refusal with no rows;
/// - `exhaustive`: no cap, refusal, bounded window, missing index, missing vectors or estimate
///   cut the list (a page with `has_more` is exhaustive: the rest is on the next pages).
pub fn compute_response_facts(
    response: &DiscoverResponse,
) -> rmc_tools_common::wire_shape::StatusFacts {
    let page_empty = if response.rows_only {
        response.list_meta.returned_match_count == 0
    } else {
        response.candidates.is_empty()
    };
    let zero_total_matches = page_empty && response.list_meta.total_match_count == 0;
    let any = |test: fn(&DiscoverDiagnostic) -> bool| response.diagnostics.iter().any(test);
    let refusal = any(|diagnostic| {
        matches!(
            diagnostic,
            DiscoverDiagnostic::StaleSnapshot { .. }
                | DiscoverDiagnostic::RequiresHypergraph { .. }
                | DiscoverDiagnostic::RequiresChunkIndex { .. }
                | DiscoverDiagnostic::RequiresItemEmbeddings { .. }
                | DiscoverDiagnostic::ReadFreshnessRefusal { .. }
        )
    });
    let estimate = any(|diagnostic| matches!(diagnostic, DiscoverDiagnostic::CostEstimate { .. }))
        || response
            .work
            .as_ref()
            .is_some_and(|work| work.estimate_only);
    let scan_cut =
        matches!(
            response.work.as_ref().map(|work| work.status),
            Some(
                ReadWorkStatus::Partial
                    | ReadWorkStatus::Capped
                    | ReadWorkStatus::Refused
                    | ReadWorkStatus::Skipped
            )
        ) || any(|diagnostic| matches!(diagnostic, DiscoverDiagnostic::CostWarning { .. }));
    let lower_bound = response.list_meta.total_is_lower_bound == Some(true);
    let scan_can_miss = any(|diagnostic| {
        matches!(
            diagnostic,
            DiscoverDiagnostic::PartialCoverage { .. } | DiscoverDiagnostic::Unsupported { .. }
        )
    });
    let audit_gap =
        any(|diagnostic| matches!(diagnostic, DiscoverDiagnostic::AuditIncomplete { .. }));
    let mut declarations_not_proved = false;
    let mut declarations_change_answer = false;
    for diagnostic in &response.diagnostics {
        if let DiscoverDiagnostic::DeclarationsIncomplete { advisory, .. } = diagnostic {
            declarations_not_proved = true;
            declarations_change_answer |= !advisory;
        }
    }
    let declarations_gap =
        declarations_not_proved && (zero_total_matches || declarations_change_answer);
    let aggregate_answered =
        !refusal && has_structural_summary_aggregate_answer(response, scan_cut);
    let has_outline = !refusal && response.outline.is_some();
    let outline_truncated = response
        .summary
        .as_ref()
        .and_then(|summary| summary.mode_metadata.as_ref())
        .is_some_and(|meta| {
            meta.get("format").and_then(serde_json::Value::as_str) == Some("outline")
                && meta.get("truncated").and_then(serde_json::Value::as_bool) == Some(true)
        });
    rmc_tools_common::wire_shape::StatusFacts {
        answered: (!zero_total_matches || aggregate_answered || has_outline) && !estimate,
        complete: !(refusal && page_empty) && !declarations_gap && !audit_gap,
        exhaustive: !refusal
            && !estimate
            && !scan_cut
            && !lower_bound
            && !scan_can_miss
            && !outline_truncated,
    }
}

/// Whether a `structural_summary` or `cluster` response carries a substantive aggregate answer
/// even when its paged finding/violation list has zero rows:
/// - `forbidden_dependencies`: at least one rule was evaluated (`totals.rule_count > 0`, e.g. all
///   rules passed with `0` violations);
/// - `dead_pub_report` / `name_collisions`: at least one crate was audited
///   (`totals.crate_count > 0`, even when all crates have `0` findings);
/// - `cluster` (`semantic_overlaps`): the scan was not cut (`!scan_cut`) and scanned at least one
///   seed (`seed_count > 0`).
fn has_structural_summary_aggregate_answer(response: &DiscoverResponse, scan_cut: bool) -> bool {
    let Some(aggregate) = response
        .summary
        .as_ref()
        .and_then(|summary| summary.structural_aggregate.as_ref())
    else {
        return false;
    };
    let pointer = match (response.request_kind, aggregate.role.as_str()) {
        ("structural_summary", "forbidden_dependencies") => "/totals/rule_count",
        ("structural_summary", "dead_pub_report" | "name_collisions") => "/totals/crate_count",
        ("cluster", "semantic_overlaps") if !scan_cut => "/seed_count",
        _ => return false,
    };
    aggregate
        .rows
        .pointer(pointer)
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|count| count > 0)
}

pub fn response_needs_readiness(response: &DiscoverResponse) -> bool {
    let page_empty = if response.rows_only {
        response.list_meta.returned_match_count == 0
    } else {
        response.candidates.is_empty()
    };
    if !page_empty {
        return false;
    }
    response.diagnostics.iter().any(|diagnostic| {
        matches!(
            diagnostic,
            DiscoverDiagnostic::RequiresHypergraph { .. }
                | DiscoverDiagnostic::RequiresChunkIndex { .. }
                | DiscoverDiagnostic::RequiresItemEmbeddings { .. }
                | DiscoverDiagnostic::ReadFreshnessRefusal { .. }
                | DiscoverDiagnostic::StaleSnapshot { .. }
        )
    })
}

/// Remove `setup_action` entries from `readiness` that are already supplied by `diagnostics`
/// (kNN fix 6.1: never repeat a setup action that a diagnostic already gives).
pub fn deduplicate_readiness_setup_actions(
    readiness: &mut DiscoverReadiness,
    diagnostics: &[DiscoverDiagnostic],
) {
    let mut diagnostic_actions: Vec<&SetupAction> = Vec::new();
    let mut has_stale_diagnostic = false;
    for diagnostic in diagnostics {
        match diagnostic {
            DiscoverDiagnostic::RequiresHypergraph { setup_action, .. }
            | DiscoverDiagnostic::RequiresChunkIndex { setup_action, .. }
            | DiscoverDiagnostic::RequiresItemEmbeddings { setup_action, .. }
            | DiscoverDiagnostic::ReadFreshnessRefusal { setup_action, .. } => {
                diagnostic_actions.push(setup_action);
            }
            DiscoverDiagnostic::StaleSnapshot { setup_action, .. } => {
                has_stale_diagnostic = true;
                diagnostic_actions.push(setup_action);
            }
            DiscoverDiagnostic::StaleAnswer(stale) => {
                has_stale_diagnostic = true;
                diagnostic_actions.push(&stale.setup_action);
            }
            _ => {}
        }
    }
    if diagnostic_actions.is_empty() {
        return;
    }
    for status in [
        &mut readiness.hypergraph,
        &mut readiness.bm25_chunks,
        &mut readiness.item_embeddings,
    ] {
        if let Some(action) = status.setup_action.as_ref()
            && (diagnostic_actions.contains(&action)
                || (has_stale_diagnostic && status.state == IndexState::Stale))
        {
            status.setup_action = None;
        }
    }
}

/// Omit the default-profile `item_embeddings.setup_action` nudge when the caller did not
/// explicitly request that profile, the default profile is empty (`count == 0`), and another
/// stored profile in `other_item_embeddings` is already `ready`.
pub fn suppress_default_embedding_nudge(readiness: &mut DiscoverReadiness, explicit_profile: bool) {
    if explicit_profile {
        return;
    }
    let default_profile = rmc_runtime::defaults::automatic_embedding_profile_name();
    let is_empty_default = readiness.active_embedding_profile == default_profile
        && readiness.item_embeddings.state == IndexState::Empty
        && readiness.item_embeddings.count == Some(0);
    let has_ready_other = readiness
        .other_item_embeddings
        .iter()
        .any(|other| other.state == IndexState::Ready);
    if is_empty_default && has_ready_other {
        readiness.item_embeddings.setup_action = None;
    }
}

fn empty_list_meta(page: ListPage) -> ListMeta {
    ListMeta {
        total_match_count: 0,
        offset: page.offset,
        limit: page.limit,
        summary: page.summary,
        returned_match_count: 0,
        ..ListMeta::default()
    }
}

pub fn list_meta_with_total(mut meta: ListMeta, total: usize) -> ListMeta {
    meta.total_match_count = total;
    meta
}

pub fn discover_readiness(
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    paths: &ProjectPaths,
    backend: &EmbeddingBackend,
    workspace: &str,
    registry: &ProfileRegistry,
) -> DiscoverReadiness {
    let hypergraph = match &readiness.snapshot_state {
        rmc_runtime::readiness::SnapshotState::Fresh => IndexStatus {
            state: IndexState::Ready,
            profile: None,
            fingerprint: readiness
                .snapshot
                .as_ref()
                .map(|snap| snap.fingerprint().to_string()),
            path: None,
            count: readiness
                .snapshot
                .as_ref()
                .map(|snap| snap.manifest().node_count as usize),
            eligible_count: None,
            stale_against: None,
            setup_action: None,
        },
        rmc_runtime::readiness::SnapshotState::Missing => IndexStatus {
            state: IndexState::Missing,
            profile: None,
            fingerprint: None,
            path: None,
            count: None,
            eligible_count: None,
            stale_against: None,
            setup_action: Some(SetupAction::workspace_prepare(workspace)),
        },
        rmc_runtime::readiness::SnapshotState::Stale {
            current_fingerprint,
            snapshot_fingerprint,
        } => IndexStatus {
            state: IndexState::Stale,
            profile: None,
            fingerprint: Some(snapshot_fingerprint.clone()),
            path: None,
            count: readiness
                .snapshot
                .as_ref()
                .map(|snap| snap.manifest().node_count as usize),
            eligible_count: None,
            stale_against: Some(current_fingerprint.clone()),
            setup_action: Some(SetupAction::workspace_prepare(workspace)),
        },
    };
    let bm25_chunks = match readiness.bm25_state {
        rmc_runtime::readiness::Bm25State::Fresh => IndexStatus {
            state: IndexState::Ready,
            profile: None,
            fingerprint: None,
            path: Some(paths.tantivy_rel.to_path_buf().display().to_string()),
            count: None,
            eligible_count: None,
            stale_against: None,
            setup_action: None,
        },
        rmc_runtime::readiness::Bm25State::Stale => IndexStatus {
            state: IndexState::Stale,
            profile: None,
            fingerprint: None,
            path: Some(paths.tantivy_rel.to_path_buf().display().to_string()),
            count: None,
            eligible_count: None,
            stale_against: None,
            setup_action: Some(SetupAction::workspace_prepare_bm25(workspace, true)),
        },
        rmc_runtime::readiness::Bm25State::Missing => IndexStatus {
            state: IndexState::Missing,
            profile: None,
            fingerprint: None,
            path: Some(paths.tantivy_rel.to_path_buf().display().to_string()),
            count: None,
            eligible_count: None,
            stale_against: None,
            setup_action: Some(SetupAction::workspace_prepare_bm25(workspace, false)),
        },
    };
    let item_embeddings = item_embedding_status(readiness, backend, workspace);
    let default_profile = rmc_runtime::defaults::automatic_embedding_profile_name();
    let mut diagnostics = readiness.diagnostics.clone();
    let other_item_embeddings = match (&readiness.snapshot_state, readiness.snapshot) {
        (rmc_runtime::readiness::SnapshotState::Fresh, Some(snap)) => {
            match rmc_runtime::readiness::other_stored_embedders(snap, backend, registry) {
                Ok(stored) => {
                    let mut statuses = Vec::with_capacity(stored.len());
                    for embedder in &stored {
                        match stored_embedder_status(embedder, workspace) {
                            Some(status) => statuses.push(status),
                            None => diagnostics.push(format!(
                                "the embedding cache also holds {} units of the embedder `{}`, whose inputs this server cannot render, so its items are not counted",
                                embedder.units,
                                EmbeddingBackend::display_identity_of(&embedder.embedder_version)
                            )),
                        }
                    }
                    statuses
                }
                Err(error) => {
                    diagnostics.push(format!(
                        "could not read the other embedding profiles of the snapshot ({error:#})"
                    ));
                    Vec::new()
                }
            }
        }
        _ => Vec::new(),
    };
    DiscoverReadiness {
        active_embedding_profile: backend.profile.name().to_string(),
        default_embedding_profile: (backend.profile.name() != default_profile)
            .then(|| default_profile.to_string()),
        hypergraph,
        bm25_chunks,
        item_embeddings,
        other_item_embeddings,
        diagnostics,
    }
}

/// The readiness of the item embeddings of a stored embedder that is not the request's. `None`
/// when this server cannot render the inputs of the embedder, so its items cannot be counted.
pub fn stored_embedder_status(
    stored: &rmc_runtime::readiness::StoredEmbedderCoverage,
    workspace: &str,
) -> Option<IndexStatus> {
    let (embedded, eligible) = stored.item_counts?;
    let state = if eligible == 0 || embedded == 0 {
        IndexState::Empty
    } else if embedded < eligible {
        IndexState::Partial
    } else {
        IndexState::Ready
    };
    let setup_action = (state != IndexState::Ready)
        .then(|| SetupAction::workspace_prepare_embeddings(workspace, stored.profile.as_deref()));
    Some(IndexStatus {
        state,
        profile: stored.profile.clone(),
        fingerprint: Some(EmbeddingBackend::display_identity_of(
            &stored.embedder_version,
        )),
        path: None,
        count: Some(embedded as usize),
        eligible_count: Some(eligible as usize),
        stale_against: None,
        setup_action,
    })
}

fn item_embedding_status(
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    backend: &EmbeddingBackend,
    workspace: &str,
) -> IndexStatus {
    let profile = Some(backend.profile.name().to_string());
    match &readiness.snapshot_state {
        rmc_runtime::readiness::SnapshotState::Missing => IndexStatus {
            state: IndexState::Missing,
            profile,
            fingerprint: Some(backend.display_identity()),
            path: None,
            count: Some(0),
            eligible_count: Some(0),
            stale_against: None,
            setup_action: Some(SetupAction::workspace_prepare(workspace)),
        },
        rmc_runtime::readiness::SnapshotState::Stale { .. } => IndexStatus {
            state: IndexState::Stale,
            profile,
            fingerprint: Some(backend.display_identity()),
            path: None,
            count: Some(readiness.embedded_items_for_profile as usize),
            eligible_count: Some(readiness.total_eligible_items as usize),
            stale_against: None,
            setup_action: Some(SetupAction::workspace_prepare(workspace)),
        },
        rmc_runtime::readiness::SnapshotState::Fresh => {
            let state = if readiness.total_eligible_items == 0 {
                IndexState::Empty
            } else if readiness.embedded_items_for_profile == 0 {
                IndexState::Empty
            } else if readiness.embedded_items_for_profile < readiness.total_eligible_items {
                IndexState::Partial
            } else {
                IndexState::Ready
            };
            let setup_action = if state == IndexState::Ready {
                None
            } else {
                Some(SetupAction::workspace_prepare_embeddings(
                    workspace,
                    Some(backend.profile.name()),
                ))
            };
            IndexStatus {
                state,
                profile,
                fingerprint: Some(backend.display_identity()),
                path: None,
                count: Some(readiness.embedded_items_for_profile as usize),
                eligible_count: Some(readiness.total_eligible_items as usize),
                stale_against: None,
                setup_action,
            }
        }
    }
}

/// Structured stale-BM25 diagnostic: same `requires_chunk_index` shape as the
/// missing-index case, but `state: stale` with the callable BM25 force-rebuild action.
/// Discover never rebuilds the index itself — it is read-only by contract.
pub fn stale_bm25_diagnostic(
    workspace: &str,
    path: Option<String>,
    message: String,
) -> DiscoverDiagnostic {
    DiscoverDiagnostic::RequiresChunkIndex {
        index: "bm25_chunks",
        state: IndexState::Stale,
        embedding_profile: None,
        path,
        setup_action: SetupAction::workspace_prepare_bm25(workspace, true),
        message,
    }
}

pub fn append_semantic_readiness_diagnostics(
    diagnostics: &mut Vec<DiscoverDiagnostic>,
    workspace: &str,
    readiness: &rmc_runtime::readiness::Readiness<'_>,
    backend: &EmbeddingBackend,
) {
    match &readiness.snapshot_state {
        rmc_runtime::readiness::SnapshotState::Missing => {
            // On-point slice 2 (proposal 8.5): the step that works for a semantic request builds
            // the graph and embeds its items, with the request's profile.
            let profile = backend.profile.name().to_string();
            let base = format!(
                "semantic discover requires a hypergraph snapshot with item embeddings; run workspace(action=\"prepare\", embed_items=true, embedding_profile=\"{profile}\")"
            );
            let message = match readiness.unavailable_reason() {
                Some(reason) if !reason.starts_with("no hypergraph snapshot") => {
                    format!("{base} ({reason})")
                }
                _ => base,
            };
            diagnostics.push(DiscoverDiagnostic::RequiresHypergraph {
                setup_action: SetupAction::workspace_prepare_for(workspace, Some(&profile)),
                message,
            });
        }
        rmc_runtime::readiness::SnapshotState::Stale {
            current_fingerprint,
            snapshot_fingerprint,
        } => {
            let workspace_root = readiness
                .snapshot
                .as_ref()
                .map(|snap| snap.workspace_root().display().to_string())
                .filter(|root| !root.is_empty())
                .unwrap_or_else(|| workspace.to_string());
            let profile = backend.profile.name().to_string();
            diagnostics.push(DiscoverDiagnostic::StaleSnapshot {
                setup_action: SetupAction::workspace_prepare_for(&workspace_root, Some(&profile)),
                workspace_root,
                snapshot_fingerprint: snapshot_fingerprint.clone(),
                current_fingerprint: current_fingerprint.clone(),
                message: "semantic discover is disabled while the hypergraph snapshot is stale; see stale_answer and fix".to_string(),
            });
        }
        rmc_runtime::readiness::SnapshotState::Fresh => {
            if readiness.total_eligible_items == 0 || readiness.embedded_items_for_profile == 0 {
                let profile = backend.profile.name().to_string();
                diagnostics.push(DiscoverDiagnostic::RequiresItemEmbeddings {
                    index: "item_embeddings",
                    state: IndexState::Empty,
                    embedding_profile: Some(profile.clone()),
                    cached_count: readiness.embedded_items_for_profile as usize,
                    eligible_count: readiness.total_eligible_items as usize,
                    setup_action: SetupAction::workspace_prepare_embeddings(
                        workspace,
                        Some(&profile),
                    ),
                    message: format!(
                        "{} / {} eligible items embedded for profile {profile}; run workspace(action=\"prepare\", embed_items=true, embedding_profile=\"{profile}\") for this workspace",
                        readiness.embedded_items_for_profile, readiness.total_eligible_items
                    ),
                });
            } else if readiness.embedded_items_for_profile < readiness.total_eligible_items {
                diagnostics.push(DiscoverDiagnostic::PartialCoverage {
                    mode: "semantic".to_string(),
                    reason: format!(
                        "only {}/{} eligible items have cached embeddings for this profile",
                        readiness.embedded_items_for_profile, readiness.total_eligible_items
                    ),
                });
            }
        }
    }
}

/// Report the role filter of a request whose rows are items (`lookup`, `similar_to`, `cluster`)
/// when it removed items or kept items of unknown role.
pub fn push_role_filter_diagnostic(
    diagnostics: &mut Vec<DiscoverDiagnostic>,
    mode: &'static str,
    filter: rmc_graph_similarity::RoleFilter,
    excluded_by_role: rmc_graph_similarity::ExcludedByRole,
    unknown_role_items: usize,
) {
    if excluded_by_role.total() == 0 && unknown_role_items == 0 {
        return;
    }
    diagnostics.push(DiscoverDiagnostic::RoleFilter {
        mode,
        include_tests: filter.include_tests,
        include_examples: filter.include_examples,
        unit: None,
        excluded_by_role,
        excluded_crates_by_role: rmc_graph_similarity::ExcludedByRole::default(),
        excluded_crate_targets: Vec::new(),
        unknown_role_items,
        removed_rows_by_role: rmc_graph_similarity::ExcludedByRole::default(),
        skipped_files_by_role: rmc_graph_similarity::ExcludedByRole::default(),
        bm25_window: None,
        deprecated_parameter: None,
        message: format!(
            "{mode}: the role filter removed {} test, {} test-support, and {} example/bench items of the scope (pass include_tests=true or include_examples=true to include them); {unknown_role_items} candidates have an unknown role and stay.",
            excluded_by_role.test, excluded_by_role.test_support, excluded_by_role.example_bench
        ),
        hidden_hits: None,
    });
}

pub fn serialize_error(error: serde_json::Error) -> McpError {
    McpError::internal_error(
        format!("serialize: {error}"),
        Some(serde_json::json!({
            "kind": "internal_error",
            "field": "request",
        })),
    )
}

/// The graph's item-kind name, as discover candidates serialize it (snake_case).
pub fn item_kind_label(kind: ItemKind) -> Result<String, McpError> {
    match serde_json::to_value(kind).map_err(serialize_error)? {
        serde_json::Value::String(label) => Ok(snake_name(&label)),
        other => Err(McpError::internal_error(
            format!("item kind serialized as {other}"),
            Some(serde_json::json!({
                "kind": "internal_error",
                "field": "request",
            })),
        )),
    }
}

#[cfg(test)]
#[path = "../tests/discover_response_tests.rs"]
mod tests;
