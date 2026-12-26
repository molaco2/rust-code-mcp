//! Runtime state and setup, with shared snapshot checks for edit work.

#[cfg(feature = "rust-edit")]
use std::collections::BTreeSet;
use std::collections::HashMap;
#[cfg(feature = "rust-edit")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use rmc_config::config::{EnforcementConfig, QualityLimits};
#[cfg(feature = "rust-edit")]
use rmc_edit_driver::EditError;
#[cfg(feature = "rust-edit")]
pub use rmc_edit_driver::EditSessionError;
use rmc_graph_build::BuildOptions;
#[cfg(feature = "rust-edit")]
use rmc_graph_build::build_and_persist;
use rmc_graph_store::{GraphStoreRoot, WorkspaceGraphStore};
use rmc_indexing::indexing::EditionSource;
use rmc_workspace_fs::{ArtifactFs, ArtifactRoot, RootIdentity, RootKind, WorkspaceFs};
use serde::Serialize;

use crate::{
    BuildInputPolicy, EditSessionRegistry, ReadFreshness, SearchRuntimeCache,
    SearchRuntimeCacheStatus, SetupReason, SetupRequired, SyncManager, SyncManagerStatus,
    WorkspaceLockRegistry,
};

#[cfg(feature = "rust-edit")]
#[path = "state_apply.rs"]
mod apply;
#[path = "build_lane.rs"]
mod build_lane;
#[path = "state_coordination.rs"]
mod coordination;
#[path = "state_freshness.rs"]
mod freshness;
#[cfg(feature = "rust-edit")]
#[path = "state_planning.rs"]
mod planning;
#[cfg(feature = "rust-edit")]
#[path = "state_recovery.rs"]
mod recovery;

pub use build_lane::{
    BUILD_LANE_QUEUE_CAPACITY, BuildLane, BuildLaneError, BuildLaneJobId, DEFAULT_GLIBC_ARENA_MAX,
    reclaim_allocator_memory, tune_process_allocator,
};
pub use coordination::{
    AUTO_BUILD_TIMEOUT_ENV, DEFAULT_AUTO_BUILD_TIMEOUT_SECS, EnsureGraphReady,
    MAX_PREPARE_BUILD_WORKERS, interactive_auto_build_limits,
    interactive_auto_build_limits_from_env, interactive_auto_build_workers, prepare_build_workers,
    prepare_build_workers_for_parallelism,
};
pub use freshness::{
    BackgroundBuildEnd, BackgroundBuildStatus, BackgroundShutdownReport, DRIFT_FILE_CAP,
    RebuildState, SnapshotDrift, snapshot_drift,
};
#[cfg(feature = "rust-edit")]
pub use recovery::{RecoveryOutcome, RecoverySourceState, WorkspaceRecoveryReport};
pub use rmc_config::embedding_profiles::{
    EMBEDDING_PROFILES_ENV, load_host_embedding_profiles, parse_embedding_profiles_toml,
};
#[cfg(all(test, feature = "rust-edit"))]
use rmc_edit_driver::EditVerb;
pub use rmc_graph_store::WorkspaceRecoveryRequired;
pub use rmc_runtime_context::project_paths::ProfileRegistry;
pub use rmc_runtime_search::embedding_carry::EmbeddingCarryReport;

#[cfg(test)]
use crate::WorkspaceLockError;
#[cfg(all(test, feature = "rust-edit"))]
use crate::automatic_embedding_backend;
#[cfg(all(test, feature = "rust-edit"))]
use crate::edit_plan::{
    ActEdit, DomainFreshness, FreshnessReport, GateVerdict, PlanToken, diff_summary,
};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeClearScope {
    #[default]
    All,
    Workspace,
    SearchCacheOnly,
    SyncTrackingOnly,
}

#[derive(Debug, Clone)]
pub struct RuntimeClearRequest {
    pub scope: RuntimeClearScope,
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuntimeClearReport {
    pub scope: RuntimeClearScope,
    pub workspace: Option<String>,
    pub search_cache_entries_cleared: usize,
    pub sync_directories_untracked: usize,
    pub edit_sessions_cleared: usize,
    pub build_options_cleared: usize,
    pub recovery_states_cleared: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuntimeSyncStatus {
    pub enabled: bool,
    pub tracked_count: usize,
    pub tracked_directories: Vec<String>,
}

impl RuntimeSyncStatus {
    fn disabled() -> Self {
        Self {
            enabled: false,
            tracked_count: 0,
            tracked_directories: Vec::new(),
        }
    }

    fn from_sync_manager(status: SyncManagerStatus) -> Self {
        Self {
            enabled: true,
            tracked_count: status.tracked_count,
            tracked_directories: status.tracked_directories,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundSyncStatus {
    pub enabled: bool,
    pub running: bool,
    /// Names the enabling knob while disabled; `None` when enabled.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcessStatus {
    pub pid: u32,
}

/// In-session edit state surfaced in [`RuntimeStatus`] (§2): the workspaces currently holding
/// pending in-session edits not yet reflected in their published snapshot — the §1.6 read-side
/// freshness signal. Warm session handles are not exposed; only the pending set is.
/// Per-workspace read-side freshness surfaced in [`EditSessionsStatus`] (§1.6): each pending
/// workspace tagged with whether it has only local (span-shift) edits or a structural dirty set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingWorkspaceFreshness {
    pub workspace: String,
    pub freshness: ReadFreshness,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditSessionsStatus {
    pub pending_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_workspaces: Vec<String>,
    /// `pending_workspaces` enriched with each workspace's read-side [`ReadFreshness`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<PendingWorkspaceFreshness>,
}

/// A "what WOULD be enforced" projection of a workspace's [`EnforcementConfig`] (PR-20) — the
/// serializable surface [`RuntimeState::enforcement_report`] produces so an agent can PREVIEW a
/// project's enforcement policy WITHOUT any of it being enforced.
///
/// This is a pure DESCRIPTION, never a verdict and never a side effect: it reports the flags/thresholds
/// the workspace declared (or the all-off default when no `rmc.toml` `[enforcement]` table exists).
/// The report itself gates nothing; `simulate`/`check` consult only the allowlist to annotate refused
/// gate reasons. A workspace with no config file therefore reports `compile_required = false`,
/// `test_required = false`, empty [`QualityLimits`], and `allowlist_entry_count = 0` — i.e. nothing
/// enforced, so behavior is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnforcementReport {
    /// Whether the policy would require a post-apply COMPILE check ([`EnforcementConfig::compile_required`]).
    pub compile_required: bool,
    /// Whether the policy would require a post-apply TEST check ([`EnforcementConfig::test_required`]).
    pub test_required: bool,
    /// The advisory (warn-only) quality-delta caps the policy declares — the SHAPE a later PR would
    /// compare a projected `QualityDeltaReport` against. All `None` at the default (no limits).
    pub quality_advisory: QualityLimits,
    /// The hard (would-refuse) quality-delta caps the policy declares. All `None` at the default.
    pub quality_hard: QualityLimits,
    /// The number of allowlist entries the policy declares ([`EnforcementConfig::allowlist`]) — a count
    /// only for this report; live simulate/check output carries per-reason matches. `0` at the default.
    pub allowlist_entry_count: usize,
}

impl EnforcementReport {
    /// Project an [`EnforcementConfig`] into its "would-enforce" report. A pure, allocation-light
    /// mapping — it copies the flags/thresholds and counts the allowlist, enforcing nothing.
    fn from_config(config: &EnforcementConfig) -> Self {
        Self {
            compile_required: config.compile_required,
            test_required: config.test_required,
            quality_advisory: config.quality.advisory.clone(),
            quality_hard: config.quality.hard.clone(),
            allowlist_entry_count: config.allowlist.len(),
        }
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Per-workspace read-side freshness + enforceability, surfaced by `runtime_status` ONLY when the
/// caller names a `workspace` (PR-13) — the on-demand, single-workspace counterpart to the global
/// [`RuntimeStatus`]. Answers "is this workspace FRESH ENOUGH, and what would the coordinator enforce
/// against it right now", from already-resident registry state.
///
/// Cheap + RA-free (the status contract): a pending-set membership test, the registry
/// [`ReadFreshness`] classification, and a warm-session map lookup — no RA load, no graph build. It
/// DOES hash the recorded read-set (a bounded set of files a prior `simulate`/`act` touched) to
/// compute `externally_dirty` (PR-16), so it is not zero-I/O; it never scans the whole workspace.
/// Distinct from the per-`act` [`crate::edit_plan::FreshnessReport`] (which reports one applied edit's
/// refresh OUTCOMES): this is the CURRENT per-workspace state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceFreshnessStatus {
    /// The canonicalized workspace path this freshness applies to (matching the registry keys and the
    /// canonical paths in [`EditSessionsStatus`]), so a dotted / relative / symlinked alias resolves
    /// to the identity the coordinator keys sessions and pending flags by.
    pub workspace: String,
    /// Whether the workspace has in-session edits not yet reflected in its published snapshot
    /// ([`EditSessionRegistry::has_pending_edits`], §1.6) — the read-side pending flag.
    pub has_pending_edits: bool,
    /// Whether the durable full-rebuild marker says graph publication was interrupted.
    pub publication_pending: bool,
    /// The read-side snapshot freshness classification ([`ReadFreshness`]): `Fresh` ⇒ the
    /// published graph matches disk; `PendingOrInterrupted` ⇒ unrefreshed edit or interrupted
    /// graph publication; `Stale` ⇒ source files changed since `CURRENT`.
    pub read_freshness: ReadFreshness,
    /// The human-readable read caveat for the current [`ReadFreshness`], or `None` when `Fresh`
    /// ([`ReadFreshness::caveat`]).
    pub read_caveat: Option<String>,
    /// PR-16 out-of-band edit detection: whether any file the verbs read/touched has been edited
    /// DIRECTLY on disk (outside the edit path) since the system last observed it
    /// ([`EditSessionRegistry::external_edit_state`]). Distinct from `has_pending_edits` (in-session
    /// edits the coordinator made): this is EXTERNAL dirt. `false` when nothing is tracked yet.
    pub externally_dirty: bool,
    /// PR-16: the out-of-band edit epoch — the count of clean->dirty episodes observed for this
    /// workspace's recorded read-set (advances once per new external-edit episode). `0` when nothing
    /// is tracked. The `externally_dirty` bool + this epoch are the load-bearing signals; the file
    /// summary + remediation below are the PR-17 actionability layer.
    pub external_edit_epoch: u64,
    /// PR-17: a compact, capped (≤ 20) sample of the workspace-rel read-set files that drifted on disk
    /// out-of-band ([`crate::ExternalEditState::status_files`]). Skipped on the wire when empty (nothing
    /// tracked, or clean), so a fresh workspace's status stays compact and additive-compatible. Never
    /// an unbounded dump — the bool + epoch remain the load-bearing signals; this is a bounded sample.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub externally_dirty_files: Vec<String>,
    /// PR-17: uncapped count of externally dirty tracked read-set files. Present only when dirty so a
    /// capped `externally_dirty_files` sample cannot be mistaken for the full set.
    #[serde(skip_serializing_if = "is_zero")]
    pub externally_dirty_file_count: usize,
    /// PR-17: cap applied to [`externally_dirty_files`](Self::externally_dirty_files). Present only
    /// when dirty; paired with `externally_dirty_file_count` to make truncation explicit.
    #[serde(skip_serializing_if = "is_zero")]
    pub externally_dirty_files_cap: usize,
    /// PR-17: whether [`externally_dirty_files`](Self::externally_dirty_files) is truncated.
    #[serde(skip_serializing_if = "is_false")]
    pub externally_dirty_files_truncated: bool,
    /// PR-17: one compact remediation sentence ([`crate::ExternalEditState::remediation`]) — present ONLY when
    /// the workspace is `externally_dirty`, and `None` (skipped on the wire) otherwise, so a clean
    /// workspace's status stays additive-compatible. Names how many files drifted and the remedies
    /// (re-simulate a deferred plan / rebuild the graph if structure changed / run external
    /// evaluation), the SAME guidance the observe/discover diagnostics carry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_edit_remediation: Option<String>,
    /// Recovery outcome once recovery has run; omitted on the wire while `NotAttempted`.
    #[serde(skip_serializing_if = "WorkspaceRecovery::is_not_attempted")]
    pub recovery: WorkspaceRecovery,
    /// On-point slice 2: the background graph build of this workspace (running, or how the last
    /// one ended, with the vectors it carried over). Absent when this process never built the
    /// workspace in the background.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_build: Option<BackgroundBuildStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum WorkspaceRecovery {
    NotAttempted,
    Clean,
    Recovered,
    Failed { detail: String },
}

impl WorkspaceRecovery {
    fn is_not_attempted(&self) -> bool {
        matches!(self, Self::NotAttempted)
    }
}

/// The MCP server's current runtime state (§2) — the cheap in-memory snapshot `runtime_status`
/// serializes. Assembled by [`RuntimeState::status`] from already-resident state only: no RA load, no
/// graph build, no disk scan beyond the existing sync/cache/process probes.
///
/// # Freshness here is two independent things — do not conflate them
/// A workspace can be stale in one domain while fresh in another; this status keeps them separate:
/// - **graph freshness** — whether the published hypergraph reflects disk or has pending unrefreshed
///   edits / interrupted publications. Per-workspace, in [`EditSessionsStatus`]`::pending` (and,
///   when a workspace is named, [`WorkspaceFreshnessStatus::read_freshness`]): `Fresh` /
///   `PendingOrInterrupted` / `Stale`.
/// - **BM25 / search freshness** — whether the Tantivy keyword index reflects disk. Tracked
///   SEPARATELY from the graph (a source edit stales the search index via the post-apply reindex,
///   independently of the hypergraph); its cache identity lives in [`SearchRuntimeCacheStatus`].
/// The per-`act` [`crate::edit_plan::FreshnessReport`] is a DIFFERENT thing: it reports the OUTCOMES
/// of one applied edit's refreshes, whereas this reports the CURRENT per-workspace/server state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuntimeStatus {
    pub sync: RuntimeSyncStatus,
    pub search_cache: SearchRuntimeCacheStatus,
    pub edit_sessions: EditSessionsStatus,
    pub background_sync: BackgroundSyncStatus,
    pub process: ProcessStatus,
}

/// A remembered failure of an on-demand build, keyed by the source state it started from. A
/// timeout is never one: it lives only as the running background build (on-point slice 2).
#[derive(Debug, Clone)]
pub(crate) enum AutoBuildFailureKind {
    BuildFailed {
        message: String,
    },
    /// The build found that the configured inputs no longer fit the sources.
    SetupRequired {
        setup: SetupRequired,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct AutoBuildFailure {
    pub(crate) fingerprint: String,
    pub(crate) expires_at: Option<std::time::Instant>,
    pub(crate) kind: AutoBuildFailureKind,
}

#[derive(Clone)]
pub struct RuntimeState {
    pub(crate) sync_manager: Option<Arc<SyncManager>>,
    artifact_root: ArtifactFs,
    graph_store: GraphStoreRoot,
    snapshot_cache: rmc_graph_store::SnapshotReadCache,
    workspace_locks: WorkspaceLockRegistry,
    edit_sessions: EditSessionRegistry,
    search_cache: SearchRuntimeCache,
    pub(crate) background_sync_enabled: Arc<AtomicBool>,
    pub(crate) background_sync_running: Arc<AtomicBool>,
    build_input_policy: Arc<BuildInputPolicy>,
    profile_registry: Arc<ProfileRegistry>,
    workspace_build_options: Arc<Mutex<HashMap<RootIdentity, BuildOptions>>>,
    workspace_recovery: Arc<Mutex<HashMap<RootIdentity, WorkspaceRecovery>>>,
    auto_build_failures: Arc<Mutex<HashMap<RootIdentity, AutoBuildFailure>>>,
    /// On-point slice 2: at most one background graph build per workspace, and the end of the last.
    background_builds: Arc<freshness::BackgroundBuilds>,
    /// Dedicated reusable OS worker lane for graph snapshot builds and post-build heap trimming.
    build_lane: BuildLane,
    /// Test seam for the gate's wait ([`RuntimeState::set_auto_build_wait_for_test`]).
    auto_build_wait: Arc<Mutex<Option<std::time::Duration>>>,
}

impl RuntimeState {
    /// The default policy: explicit inputs from the default directory under the artifact root. A build, check,
    /// simulate or act uses the captured file found there, or else returns the named setup result that shows the
    /// capture command. Nothing falls back to Cargo; choose `standalone_legacy_cargo` for that.
    pub fn standalone(artifact_root: ArtifactRoot) -> anyhow::Result<Self> {
        Self::standalone_with_input_policy(artifact_root, BuildInputPolicy::default())
    }

    /// The labeled legacy Cargo planner, chosen by name (tests, benches, the `--legacy-cargo` host mode).
    pub fn standalone_legacy_cargo(artifact_root: ArtifactRoot) -> anyhow::Result<Self> {
        Self::standalone_with_input_policy(artifact_root, BuildInputPolicy::LegacyCargo)
    }

    /// Select the build-input policy once at runtime construction; request callers cannot switch modes.
    pub fn standalone_with_input_policy(
        artifact_root: ArtifactRoot,
        policy: BuildInputPolicy,
    ) -> anyhow::Result<Self> {
        Self::build(None, WorkspaceLockRegistry::new(), artifact_root, policy)
    }

    /// Harness seam: exactly these options for every workspace (an explicit set is used as given, never re-read).
    pub fn standalone_with_build_options(
        artifact_root: ArtifactRoot,
        options: BuildOptions,
    ) -> anyhow::Result<Self> {
        Self::standalone_with_input_policy(artifact_root, BuildInputPolicy::fixed(options))
    }

    pub fn build_input_policy(&self) -> &BuildInputPolicy {
        &self.build_input_policy
    }

    /// Build options for `workspace`, resolved from the host policy without any prior build. The error is the typed
    /// [`SetupRequired`] (downcastable from `anyhow::Error`) when the policy has no usable inputs. Blocking file
    /// work; async callers use [`Self::resolve_build_options`].
    ///
    /// Acquires a temporary [`rmc_graph_store::WorkspaceEditLease`] if a process-free source refresh
    /// needs to persist updated unit inputs. Callers that already hold a `WorkspaceEditLease` MUST
    /// call [`Self::build_options_for_with_lease`] instead to avoid non-reentrant lease contention.
    ///
    /// The fact scope and the worker count come from the last build of this process; after a restart the scope is the
    /// one the current snapshot's catalog states, so a dependency-scope snapshot is not silently rebuilt as workspace-only.
    pub fn build_options_for(
        &self,
        workspace: &WorkspaceFs,
    ) -> Result<BuildOptions, SetupRequired> {
        self.build_options_with_refresh_lease(
            workspace,
            crate::RefreshLease::Acquire(&self.artifact_root),
        )
    }

    /// [`Self::build_options_for`] under a caller-held [`rmc_graph_store::WorkspaceEditLease`].
    pub fn build_options_for_with_lease(
        &self,
        workspace: &WorkspaceFs,
        lease: &rmc_graph_store::WorkspaceEditLease,
    ) -> Result<BuildOptions, SetupRequired> {
        self.build_options_with_refresh_lease(
            workspace,
            crate::RefreshLease::Held {
                artifact_root: &self.artifact_root,
                lease,
            },
        )
    }

    /// Strictly read-only [`Self::build_options_for`] that never runs source refresh or writes
    /// unit-input files (for read-only dry checks and setup-reason inspection).
    pub fn build_options_for_read_only(
        &self,
        workspace: &WorkspaceFs,
    ) -> Result<BuildOptions, SetupRequired> {
        self.build_options_with_refresh_lease(workspace, crate::RefreshLease::ReadOnly)
    }

    fn build_options_with_refresh_lease(
        &self,
        workspace: &WorkspaceFs,
        lease: crate::RefreshLease<'_>,
    ) -> Result<BuildOptions, SetupRequired> {
        let stored = self
            .workspace_build_options
            .lock()
            .expect("workspace build options mutex poisoned")
            .get(&workspace.identity())
            .cloned();
        if let BuildInputPolicy::Fixed(base) = &*self.build_input_policy {
            return Ok(stored.unwrap_or_else(|| (**base).clone()));
        }
        let mut options = self.build_input_policy.resolve_with_lease(
            workspace,
            self.artifact_root.admitted_label(),
            lease,
        )?;
        match stored {
            // Only the request-chosen fact scope and worker count outlive a build; the plan source never does.
            Some(stored) => {
                options.fact_scope = stored.fact_scope;
                options.workers = stored.workers;
            }
            None => {
                options.workers = prepare_build_workers();
                if let Some(scope) = self.current_fact_scope(workspace) {
                    options.fact_scope = scope;
                }
            }
        }
        Ok(options)
    }

    /// [`Self::build_options_for`] on the blocking pool: it reads and hashes every listed source.
    pub async fn resolve_build_options(
        &self,
        workspace: &WorkspaceFs,
    ) -> Result<BuildOptions, SetupRequired> {
        let (runtime, handle) = (self.clone(), workspace.clone());
        match tokio::task::spawn_blocking(move || runtime.build_options_for(&handle)).await {
            Ok(result) => result,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => Err(self.setup_required(
                workspace,
                SetupReason::InvalidInputs(format!("the input resolution task ended: {error}")),
            )),
        }
    }

    /// [`Self::build_options_for_with_lease`] on the blocking pool under a caller-held
    /// [`rmc_graph_store::WorkspaceEditLease`].
    pub async fn resolve_build_options_with_lease(
        &self,
        workspace: &WorkspaceFs,
        lease: &Arc<rmc_graph_store::WorkspaceEditLease>,
    ) -> Result<BuildOptions, SetupRequired> {
        let (runtime, handle, lease) = (self.clone(), workspace.clone(), Arc::clone(lease));
        match tokio::task::spawn_blocking(move || {
            runtime.build_options_for_with_lease(&handle, &lease)
        })
        .await
        {
            Ok(result) => result,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => Err(self.setup_required(
                workspace,
                SetupReason::InvalidInputs(format!("the input resolution task ended: {error}")),
            )),
        }
    }

    /// [`Self::build_options_for_read_only`] on the blocking pool (never writes unit-input files).
    pub async fn resolve_build_options_read_only(
        &self,
        workspace: &WorkspaceFs,
    ) -> Result<BuildOptions, SetupRequired> {
        let (runtime, handle) = (self.clone(), workspace.clone());
        match tokio::task::spawn_blocking(move || runtime.build_options_for_read_only(&handle))
            .await
        {
            Ok(result) => result,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => Err(self.setup_required(
                workspace,
                SetupReason::InvalidInputs(format!("the input resolution task ended: {error}")),
            )),
        }
    }

    /// Entry point B helper: when a native graph build fails with `InputsChanged::SourceNotSupplied`
    /// or `InputsChanged::ProbeNotDeclared`, attempt one process-free source refresh under the
    /// already-held `lease`.
    pub(crate) fn refresh_after_inputs_changed_with_lease(
        &self,
        workspace: &WorkspaceFs,
        lease: &rmc_graph_store::WorkspaceEditLease,
        base_options: &BuildOptions,
        error: &anyhow::Error,
    ) -> Option<Result<BuildOptions, SetupRequired>> {
        let change = error.downcast_ref::<rmc_graph_build::InputsChanged>()?;
        match self.build_input_policy.refresh_after_inputs_changed(
            workspace,
            self.artifact_root.admitted_label(),
            crate::RefreshLease::Held {
                artifact_root: &self.artifact_root,
                lease,
            },
            base_options,
            change,
        ) {
            crate::RefreshRetry::Refreshed(options) => Some(Ok(options)),
            crate::RefreshRetry::SetupRequired(setup) => Some(Err(setup)),
            crate::RefreshRetry::NotApplicable => None,
        }
    }

    /// The fact scope of the current snapshot's explicit catalog, if there is one this build can read.
    fn current_fact_scope(
        &self,
        workspace: &WorkspaceFs,
    ) -> Option<rmc_graph_build::NativeFactScope> {
        let store = self.graph_store.for_workspace(workspace).ok()?;
        let manifest = rmc_graph_store::current_manifest(&store).ok()??;
        rmc_graph_build::NativeFactScope::from_identity_label(&manifest.explicit_inputs?.fact_scope)
    }

    /// The edition source of `workspace` under the host policy ([`BuildInputPolicy::edition_source`]); blocking file
    /// read (at most 1 MiB) in explicit mode. `snapshot` is the caller's own current snapshot, when it has one.
    pub fn edition_source(
        &self,
        workspace: &WorkspaceFs,
        snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    ) -> EditionSource {
        self.build_input_policy
            .edition_source(workspace, &self.artifact_root, snapshot)
    }

    /// [`Self::edition_source`] with the file read on the blocking pool, for async callers.
    pub async fn edition_source_async(
        &self,
        workspace: &WorkspaceFs,
        snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    ) -> EditionSource {
        self.build_input_policy
            .edition_source_async(workspace, &self.artifact_root, snapshot)
            .await
    }

    /// The setup result for a typed [`rmc_graph_build::InputsChanged`] of `workspace`.
    pub fn inputs_changed_setup(
        &self,
        workspace: &WorkspaceFs,
        change: &rmc_graph_build::InputsChanged,
    ) -> SetupRequired {
        self.setup_required(workspace, SetupReason::of_change(change))
    }

    /// The setup result behind a failed build, session admission or refresh: the policy's [`SetupRequired`], or a
    /// typed `InputsChanged` turned into one. `None` for every other error. Downcast before any `format!`.
    pub fn setup_of(
        &self,
        workspace: &WorkspaceFs,
        error: &anyhow::Error,
    ) -> Option<SetupRequired> {
        error
            .downcast_ref::<SetupRequired>()
            .cloned()
            .or_else(|| {
                error
                    .downcast_ref::<rmc_graph_build::InputsChanged>()
                    .map(|change| self.inputs_changed_setup(workspace, change))
            })
            .or_else(|| {
                error
                    .downcast_ref::<rmc_graph_build::InputTopologyChanged>()
                    .map(|change| {
                        self.setup_required(
                            workspace,
                            SetupReason::SourcesChanged(change.0.clone()),
                        )
                    })
            })
            .or_else(|| {
                error
                    .downcast_ref::<rmc_graph_build::unit_inputs::SourceGone>()
                    .map(|gone| {
                        self.setup_required(
                            workspace,
                            SetupReason::SourcesChanged(gone.to_string()),
                        )
                    })
            })
    }

    /// The setup result for a workspace whose build reached the typed backstop [`rmc_graph_build::BuildSetupRequired`].
    pub fn setup_required(&self, workspace: &WorkspaceFs, reason: SetupReason) -> SetupRequired {
        self.build_input_policy.setup_required(
            workspace,
            self.artifact_root.admitted_label(),
            reason,
        )
    }

    /// Keep the exact build mode for this workspace's later checks and edits.
    pub fn set_build_options(&self, workspace: &WorkspaceFs, mut options: BuildOptions) {
        options.force_rebuild = false;
        self.workspace_build_options
            .lock()
            .expect("workspace build options mutex poisoned")
            .insert(workspace.identity(), options);
    }

    fn build(
        sync_manager: Option<Arc<SyncManager>>,
        workspace_locks: WorkspaceLockRegistry,
        artifact_root: ArtifactRoot,
        build_input_policy: BuildInputPolicy,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            artifact_root.identity().kind() == RootKind::Artifact,
            "artifact root kind mismatch"
        );
        let artifact_root = artifact_root.handle();
        let build_input_policy = Arc::new(build_input_policy);
        if let Some(manager) = &sync_manager {
            manager.bind_artifact_root(artifact_root.clone())?;
            manager.bind_input_policy(build_input_policy.clone())?;
        }
        let graph_store = GraphStoreRoot::new(artifact_root.clone())?;
        let snapshot_cache =
            rmc_graph_store::SnapshotReadCache::new(rmc_graph_store::SNAPSHOT_CACHE_CAPACITY);
        Ok(Self {
            sync_manager,
            artifact_root,
            graph_store,
            snapshot_cache,
            workspace_locks,
            edit_sessions: EditSessionRegistry::new(),
            search_cache: SearchRuntimeCache::new(),
            background_sync_enabled: Arc::new(AtomicBool::new(false)),
            background_sync_running: Arc::new(AtomicBool::new(false)),
            build_input_policy,
            profile_registry: Arc::new(ProfileRegistry::default()),
            workspace_build_options: Arc::new(Mutex::new(HashMap::new())),
            workspace_recovery: Arc::new(Mutex::new(HashMap::new())),
            auto_build_failures: Arc::new(Mutex::new(HashMap::new())),
            background_builds: Arc::new(freshness::BackgroundBuilds::default()),
            build_lane: BuildLane::new(),
            auto_build_wait: Arc::new(Mutex::new(None)),
        })
    }

    pub fn with_sync_manager(
        sync_manager: Arc<SyncManager>,
        artifact_root: ArtifactRoot,
    ) -> anyhow::Result<Self> {
        Self::with_sync_manager_and_policies(
            sync_manager,
            BuildInputPolicy::default(),
            artifact_root,
        )
    }

    /// Construct coordinated runtime state with the host-selected build-input policy.
    pub fn with_sync_manager_and_policies(
        sync_manager: Arc<SyncManager>,
        build_input_policy: BuildInputPolicy,
        artifact_root: ArtifactRoot,
    ) -> anyhow::Result<Self> {
        let workspace_locks = sync_manager.workspace_locks();
        Self::build(
            Some(sync_manager),
            workspace_locks,
            artifact_root,
            build_input_policy,
        )
    }

    /// Attach a host-loaded [`ProfileRegistry`] to this runtime state.
    #[must_use]
    pub fn with_profile_registry(mut self, profile_registry: Arc<ProfileRegistry>) -> Self {
        self.profile_registry = profile_registry;
        self
    }

    /// Active host embedding profile registry (built-in locals plus host custom
    /// profiles).
    #[must_use]
    pub fn profile_registry(&self) -> &ProfileRegistry {
        &self.profile_registry
    }

    pub fn artifact_root(&self) -> &ArtifactFs {
        &self.artifact_root
    }

    pub fn open_tantivy_root(
        &self,
        path: &rmc_workspace_fs::ArtifactRel,
    ) -> anyhow::Result<ArtifactFs> {
        Ok(self.artifact_root.open_subroot(path)?)
    }

    pub fn create_tantivy_root(
        &self,
        path: &rmc_workspace_fs::ArtifactRel,
    ) -> anyhow::Result<ArtifactFs> {
        Ok(self.artifact_root.create_subroot(path)?.handle())
    }

    pub fn remove_tantivy_root(&self, path: &rmc_workspace_fs::ArtifactRel) -> anyhow::Result<()> {
        Ok(self
            .artifact_root
            .remove_tree_bounded(path, rmc_workspace_fs::MAX_FILES_OPENED)?)
    }

    pub fn workspace_graph_store(
        &self,
        workspace: &WorkspaceFs,
    ) -> anyhow::Result<WorkspaceGraphStore> {
        self.graph_store.for_workspace(workspace)
    }

    /// Runtime-scoped strong snapshot cache (evicted on reset/publication and released on drop).
    pub fn snapshot_cache(&self) -> &rmc_graph_store::SnapshotReadCache {
        &self.snapshot_cache
    }

    /// Open `CURRENT` for `store` through this runtime's scoped strong snapshot cache.
    pub fn open_current_snapshot(
        &self,
        store: &WorkspaceGraphStore,
    ) -> anyhow::Result<Option<rmc_graph_store::OpenedSnapshot>> {
        rmc_graph_store::open_current_cached(store, &self.snapshot_cache)
    }

    /// Shared lifecycle flags: the server uses the same cells as runtime status.
    #[doc(hidden)]
    pub fn background_sync_flags(&self) -> (&Arc<AtomicBool>, &Arc<AtomicBool>) {
        (&self.background_sync_enabled, &self.background_sync_running)
    }

    /// Run a blocking graph build closure on this runtime's dedicated reusable build lane,
    /// reclaiming glibc heap arenas immediately after temporary build state drops.
    pub async fn run_on_build_lane<F, R>(&self, work: F) -> Result<R, BuildLaneError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.build_lane.run(work).await
    }

    /// Close this runtime's reusable graph build lane, evicting pending queued jobs and
    /// joining its worker thread asynchronously off the Tokio executor.
    pub async fn shutdown_build_lane(&self) {
        self.build_lane.shutdown().await;
    }
}

impl crate::readiness::ReadinessRuntime for RuntimeState {
    fn workspace_locks(&self) -> &WorkspaceLockRegistry {
        RuntimeState::workspace_locks(self)
    }
    fn observe_session(
        &self,
        guard: &crate::WorkspaceLockGuard,
    ) -> crate::readiness::SessionEvidence {
        RuntimeState::observe_session(self, guard)
    }
    fn workspace_graph_store(
        &self,
        workspace: &WorkspaceFs,
    ) -> anyhow::Result<WorkspaceGraphStore> {
        RuntimeState::workspace_graph_store(self, workspace)
    }
    fn artifact_root(&self) -> &ArtifactFs {
        RuntimeState::artifact_root(self)
    }
    fn build_input_policy(&self) -> &BuildInputPolicy {
        RuntimeState::build_input_policy(self)
    }
    fn snapshot_cache(&self) -> Option<&rmc_graph_store::SnapshotReadCache> {
        Some(RuntimeState::snapshot_cache(self))
    }
}

#[cfg(feature = "rust-edit")]
fn external_drift_paths(error: &EditError) -> Option<BTreeSet<String>> {
    match error {
        EditError::SessionApply {
            source: EditSessionError::ExternalDrift(path),
        } => Some(BTreeSet::from([path.display().to_string()])),
        // P08: a stale edit proof's client-safe paths that are workspace paths (explicit `root:path`
        // and `@` keys are not); host inputs never reach this error.
        EditError::StaleProof { paths, .. } => Some(
            paths
                .iter()
                .filter(|path| {
                    !path.starts_with('@')
                        && !path.contains(':')
                        && rmc_workspace_fs::WorkspaceRel::from_path(Path::new(path)).is_ok()
                })
                .cloned()
                .collect(),
        ),
        _ => None,
    }
}

/// The ephemeral C rebuild used by the coordinator's open gate and refresh retry: publish a fresh
/// `CURRENT` snapshot via the native Cargo/syn frontend (`rmc-graph-build`). Called ONLY from inside the workspace
/// exclusive lock (see [`RuntimeState::act_edit`]), so it never races another build.
#[cfg(feature = "rust-edit")]
fn rebuild_snapshot(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &BuildOptions,
) -> anyhow::Result<()> {
    crate::edit_sessions::ensure_runtime_options_for_current(graph_store, options)?;
    #[cfg(feature = "process-test-support")]
    let _process_guard = crate::edit_sessions::deny_explicit_processes_for_test(options);
    #[cfg(test)]
    graph_publish_probe::tick();
    build_and_persist(
        workspace,
        graph_store,
        BuildOptions {
            force_rebuild: true,
            ..options.clone()
        },
    )?;
    Ok(())
}

/// Validate source, Cargo plan, environment, and tool identities before an edit trusts `CURRENT`.
///
/// A non-reused result means the build published a replacement snapshot, so callers must evict
/// any warm session before continuing.
#[cfg(feature = "rust-edit")]
fn ensure_snapshot_current(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &BuildOptions,
) -> anyhow::Result<bool> {
    crate::edit_sessions::ensure_runtime_options_for_current(graph_store, options)?;
    #[cfg(feature = "process-test-support")]
    let _process_guard = crate::edit_sessions::deny_explicit_processes_for_test(options);
    #[cfg(test)]
    graph_publish_probe::tick();
    Ok(!build_and_persist(workspace, graph_store, options.clone())?.reused)
}

/// Test-only counter of `build_and_persist` entry points on the act/simulate path (M-058).
#[cfg(all(test, feature = "rust-edit"))]
mod graph_publish_probe {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    pub fn tick() {
        CALLS.fetch_add(1, Ordering::SeqCst);
    }
    pub fn take() -> usize {
        CALLS.swap(0, Ordering::SeqCst)
    }
}

fn current_process_status() -> ProcessStatus {
    ProcessStatus {
        pid: std::process::id(),
    }
}

#[cfg(test)]
#[path = "../tests/state_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../tests/state_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/state_readiness_tests.rs"]
mod readiness_tests;
