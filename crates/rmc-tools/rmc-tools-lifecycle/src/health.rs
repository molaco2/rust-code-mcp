//! Structured BM25 and semantic-retrieval health assessment for `workspace(action="status")`.

use std::path::Path;

use rmcp::ErrorData as McpError;
use serde::Serialize;

use crate::response::read_error;
use rmc_indexing::monitoring::{ComponentHealth, HealthMonitor, HealthStatus, Status};
use rmc_runtime::defaults::{
    BACKGROUND_SYNC_ENV, automatic_embedding_backend, parse_background_sync_env,
};
use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
use rmc_runtime::readiness::{
    Bm25State, Readiness, ReadinessEvidence, SessionSource, SnapshotState,
};
use rmc_workspace_fs::WorkspaceFs;

/// Structured health payload embedded under `health` in `workspace(action="status")`.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceHealthStatus {
    pub overall: Status,
    pub bm25: ComponentHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic: Option<ComponentHealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bm25_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedded_items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_eligible_items: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_hint: Option<String>,
}

/// Assess system-wide or per-workspace BM25 + semantic retrieval health.
///
/// P10 R5: a per-workspace check reads the workspace under its shared guard on a blocking worker
/// that owns it (the BM25 open, the monitor probe, and one readiness evidence).
pub async fn workspace_health_status(
    workspace: Option<(&WorkspaceFs, &Path)>,
    embedding_profile: Option<String>,
    runtime: &rmc_runtime::RuntimeState,
) -> Result<WorkspaceHealthStatus, McpError> {
    let Some((admitted, canonical)) = workspace else {
        return compute_health_status(None, embedding_profile, runtime, None).await;
    };
    let (health, _) =
        workspace_health_and_freshness(admitted, canonical, embedding_profile, runtime).await?;
    Ok(health)
}

/// Assess per-workspace health AND read freshness under one shared workspace lock guard,
/// deriving both from the same [`ReadinessEvidence`] snapshot assessment so `health.snapshot_state`
/// and `workspace_freshness.read_freshness` can never disagree.
pub async fn workspace_health_and_freshness(
    admitted: &WorkspaceFs,
    canonical: &Path,
    embedding_profile: Option<String>,
    runtime: &rmc_runtime::RuntimeState,
) -> Result<(WorkspaceHealthStatus, rmc_runtime::WorkspaceFreshnessStatus), McpError> {
    let guard = runtime
        .workspace_locks()
        .lock_shared_root(admitted, canonical)
        .await;
    let canonical = canonical.to_path_buf();
    let runtime = runtime.clone();
    guard
        .run_read(move |guard| async move {
            let health =
                compute_health_status(Some(&canonical), embedding_profile, &runtime, Some(&guard))
                    .await?;
            let snapshot_stale = health.snapshot_state == Some("stale");
            let freshness =
                runtime.workspace_freshness_with_snapshot_state(&canonical, snapshot_stale);
            Ok((health, freshness))
        })
        .await
        .map_err(|error| read_error("health check", error))?
}

async fn compute_health_status(
    canonical_dir: Option<&Path>,
    embedding_profile: Option<String>,
    runtime: &rmc_runtime::RuntimeState,
    guard: Option<&rmc_runtime::WorkspaceLockGuard>,
) -> Result<WorkspaceHealthStatus, McpError> {
    let (mut health, readiness_report) = match (canonical_dir, guard) {
        (Some(dp), Some(guard)) => {
            let prof_backend = resolve_embedding_backend_for_mcp(embedding_profile.as_deref(), dp)
                .unwrap_or_else(|_| automatic_embedding_backend());
            let prof_paths = ProjectPaths::from_workspace(guard.workspace_root(), &prof_backend);
            let evidence = ReadinessEvidence::observe(
                runtime,
                guard,
                SessionSource::Observe,
                Some(&prof_paths),
            )
            .map_err(|error| {
                McpError::internal_error(format!("derive graph store: {error:#}"), None)
            })?;
            let health = match evidence.bm25_health_monitor() {
                Some(monitor) => monitor.check_health().await,
                None => HealthMonitor::new(None).check_health().await,
            };
            let readiness = rmc_runtime::readiness::assess(&evidence, &prof_backend);
            let report = ReadinessReport::from_readiness(
                prof_backend.profile.name().to_string(),
                &readiness,
            );
            (health, Some(report))
        }
        _ => (HealthMonitor::new(None).check_health().await, None),
    };

    if let Some(component) = readiness_report.as_ref().map(semantic_component) {
        health.semantic = Some(component);
    }
    if let Some(component) = readiness_report.as_ref().and_then(bm25_staleness_override) {
        health.bm25 = component;
    }
    health.overall = effective_overall_status(&health, readiness_report.as_ref());

    let sync_enabled =
        parse_background_sync_env(std::env::var(BACKGROUND_SYNC_ENV).ok().as_deref());
    let sync_hint = readiness_report
        .as_ref()
        .and_then(|report| stale_bm25_sync_hint(report.bm25_state, sync_enabled));

    Ok(match readiness_report {
        Some(report) => WorkspaceHealthStatus {
            overall: health.overall,
            bm25: health.bm25,
            semantic: health.semantic,
            embedding_profile: Some(report.profile),
            snapshot_state: Some(report.snapshot_state),
            bm25_state: Some(report.bm25_state),
            embedded_items: Some(report.embedded_items),
            total_eligible_items: Some(report.total_eligible_items),
            diagnostics: report.diagnostics,
            sync_hint,
        },
        None => WorkspaceHealthStatus {
            overall: health.overall,
            bm25: health.bm25,
            semantic: health.semantic,
            embedding_profile: None,
            snapshot_state: None,
            bm25_state: None,
            embedded_items: None,
            total_eligible_items: None,
            diagnostics: Vec::new(),
            sync_hint: None,
        },
    })
}

#[derive(Debug, Clone)]
struct ReadinessReport {
    profile: String,
    snapshot_state: &'static str,
    bm25_state: &'static str,
    embedded_items: u64,
    total_eligible_items: u64,
    bm25_available: bool,
    diagnostics: Vec<String>,
}

impl ReadinessReport {
    fn from_readiness(profile: String, readiness: &Readiness) -> Self {
        Self {
            profile,
            snapshot_state: snapshot_state_label(&readiness.snapshot_state),
            bm25_state: bm25_state_label(&readiness.bm25_state),
            embedded_items: readiness.embedded_items_for_profile,
            total_eligible_items: readiness.total_eligible_items,
            bm25_available: readiness.bm25_available,
            diagnostics: readiness.diagnostics.clone(),
        }
    }
}

fn snapshot_state_label(state: &SnapshotState) -> &'static str {
    match state {
        SnapshotState::Missing => "missing",
        SnapshotState::Stale { .. } => "stale",
        SnapshotState::Fresh => "fresh",
    }
}

fn bm25_state_label(state: &Bm25State) -> &'static str {
    match state {
        Bm25State::Missing => "missing",
        Bm25State::Stale => "stale",
        Bm25State::Fresh => "fresh",
    }
}

/// When the BM25 index exists but its index-time source fingerprint no longer
/// matches the workspace, the component is degraded — never healthy — so the
/// overall verdict cannot claim a stale index is operational.
fn bm25_staleness_override(report: &ReadinessReport) -> Option<ComponentHealth> {
    (report.bm25_state == "stale").then(|| {
        ComponentHealth::degraded(
            "BM25 index is stale (workspace changed since last prepare); run workspace(action=\"prepare\", force_rebuild=true) for this workspace",
        )
    })
}

/// When the BM25 index is stale AND background sync is disabled, nothing will
/// refresh the index on its own — name the sync knob so the operator knows why.
fn stale_bm25_sync_hint(bm25_state: &str, sync_enabled: bool) -> Option<String> {
    (bm25_state == "stale" && !sync_enabled).then(|| {
        format!(
            "Background sync is disabled (set {}=1 to enable); nothing refreshes BM25 until workspace(action=\"prepare\") runs for this workspace.",
            BACKGROUND_SYNC_ENV
        )
    })
}

fn semantic_component(report: &ReadinessReport) -> ComponentHealth {
    if report.snapshot_state != "fresh" {
        return ComponentHealth::degraded(format!(
            "Graph KNN unavailable: hypergraph snapshot is {}",
            report.snapshot_state
        ));
    }
    if report.total_eligible_items == 0 {
        return ComponentHealth::degraded(
            "Graph KNN unavailable: fresh hypergraph has no eligible items",
        );
    }
    if report.embedded_items == 0 {
        return ComponentHealth::degraded(format!(
            "Graph KNN unavailable: {} / {} eligible items embedded for profile {}; run workspace(action=\"prepare\", embed_items=true, embedding_profile=\"{}\") for this workspace",
            report.embedded_items, report.total_eligible_items, report.profile, report.profile
        ));
    }
    ComponentHealth::healthy(
        format!(
            "Graph KNN ready: {} / {} eligible items embedded for profile {}",
            report.embedded_items, report.total_eligible_items, report.profile
        ),
        None,
    )
}

fn effective_overall_status(
    health: &HealthStatus,
    readiness_report: Option<&ReadinessReport>,
) -> Status {
    let Some(report) = readiness_report else {
        return health.overall;
    };
    let semantic_ready = health
        .semantic
        .as_ref()
        .map(|component| component.status == Status::Healthy)
        .unwrap_or(false);
    let bm25_ready = health.bm25.status == Status::Healthy && report.bm25_available;

    if bm25_ready && semantic_ready {
        return Status::Healthy;
    }
    if bm25_ready || semantic_ready {
        return Status::Degraded;
    }
    if health.bm25.status == Status::Unhealthy {
        return Status::Unhealthy;
    }
    Status::Unhealthy
}

#[cfg(test)]
#[path = "../tests/health_tests.rs"]
mod tests;
