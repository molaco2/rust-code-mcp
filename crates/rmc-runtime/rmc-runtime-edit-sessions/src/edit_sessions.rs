//! Stateless per-workspace pending/drift registry, per-call OS writer leases, and opt-in
//! per-call `EditSession` admission helpers.
//!
//! No idle `EditSession` or OS writer lease is retained between MCP calls: mutating operations
//! (`act`, `recover`, graph builds) acquire a per-call Frontend [`WorkspaceEditLease`] under the
//! local exclusive [`WorkspaceLockGuard`] and release it on exit. An idle MCP server therefore
//! never blocks standalone `rust-edit` CLI commands with `workspace_session_busy`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(feature = "rust-edit")]
use anyhow::Context;
use serde::Serialize;

#[cfg(feature = "rust-edit")]
use rmc_edit_driver::{EditSession, EditSessionError};
use rmc_graph_store::{WorkspaceEditLease, WorkspaceGraphStore};
use rmc_workspace_fs::{ArtifactFs, RootIdentity, WorkspaceFs, WorkspaceRoot};

use crate::workspace_locks::WorkspaceLockGuard;

#[path = "edit_sessions_external.rs"]
pub(crate) mod external;

use external::ExternalEditRecord;
pub use external::ExternalEditState;
#[cfg(any(test, feature = "test-support"))]
pub use external::hash_file;

// Keep the public MCP lease API while sharing Frontend's implementation with the standalone driver.
pub use rmc_graph_store::{
    WORKSPACE_SESSION_BUSY, WorkspaceSessionBusy, try_hold_workspace_edit_lease,
};

/// Stable refusal when the configured planning mode is not explicit unit inputs but the current
/// snapshot is. The manifest is a commitment, not a source from which runtime authority may be
/// reconstructed; a forced rebuild replaces the snapshot in the configured mode.
pub const EXPLICIT_RUNTIME_OPTIONS_REQUIRED: &str = "current snapshot uses explicit unit inputs but this runtime is configured for another planning mode; build with force_rebuild to replace the snapshot in the configured mode";

/// Stable refusal for a refresh without explicit options. A refresh callback must not be allowed
/// to rebuild an exact-input snapshot unless the caller admits the same explicit options through
/// the options-bearing API.
pub const EXPLICIT_REFRESH_OPTIONS_REQUIRED: &str = "explicit snapshot refresh requires apply_edit_with_refresh with admitted explicit build options";

fn admit_workspace(workspace: &Path) -> Option<WorkspaceFs> {
    WorkspaceRoot::open(workspace)
        .ok()
        .map(|root| root.handle())
}

/// Minimal read-side snapshot freshness classification shared by observe, discover, and status.
///
/// - [`Fresh`](ReadFreshness::Fresh): no pending unrefreshed edit or interrupted publication; the
///   published snapshot matches disk.
/// - [`PendingOrInterrupted`](ReadFreshness::PendingOrInterrupted): an applied edit has not yet
///   republished `CURRENT`, recovery failed/changed disk, or durable `publication_pending` is set.
///   Reads refuse the published graph until `build_hypergraph` refreshes it.
/// - [`Stale`](ReadFreshness::Stale): the published snapshot's source fingerprint disagrees with
///   current disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadFreshness {
    Fresh,
    PendingOrInterrupted,
    Stale,
}

impl ReadFreshness {
    /// Whether the workspace has pending unrefreshed edits or an interrupted graph publication.
    pub fn is_pending(self) -> bool {
        matches!(self, ReadFreshness::PendingOrInterrupted)
    }

    /// Human-readable caveat for a non-fresh state, or `None` when [`ReadFreshness::Fresh`].
    pub fn caveat(self) -> Option<&'static str> {
        match self {
            ReadFreshness::Fresh => None,
            ReadFreshness::PendingOrInterrupted => Some(
                "this workspace has pending unrefreshed edits or an interrupted graph \
                 publication: the last readable graph may be stale or unavailable — rebuild the \
                 graph with workspace(action=\"prepare\") before trusting graph facts.",
            ),
            ReadFreshness::Stale => Some(
                "workspace source files changed since the published hypergraph snapshot — rebuild \
                 the graph with workspace(action=\"prepare\") to refresh.",
            ),
        }
    }
}

/// In-memory per-workspace pending-refresh and advisory out-of-band edit baseline registry.
///
/// Holds no warm `EditSession` handles and no idle OS writer leases. Deferred `act` remains
/// restart-safe via content-addressed `PlanToken` `base_hashes`; this registry tracks only
/// in-process pending-refresh flags and advisory `ExternalDrift` baselines for `simulate`.
/// `Clone` is shallow (`Arc`-shared), matching [`crate::WorkspaceLockRegistry`].
#[derive(Clone, Default)]
pub struct EditSessionRegistry {
    pending: Arc<Mutex<HashSet<RootIdentity>>>,
    labels: Arc<Mutex<HashMap<RootIdentity, PathBuf>>>,
    /// PR-16 out-of-band edit detection: per-workspace read-set baselines + external-edit epoch.
    external: Arc<Mutex<HashMap<RootIdentity, ExternalEditRecord>>>,
}

impl EditSessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquire a per-call Frontend OS writer lease for `workspace`. Released immediately on drop.
    #[doc(hidden)]
    pub fn lease_for_workspace(
        &self,
        workspace: &WorkspaceFs,
        artifacts: &ArtifactFs,
    ) -> anyhow::Result<Arc<WorkspaceEditLease>> {
        Ok(Arc::new(WorkspaceEditLease::acquire(artifacts, workspace)?))
    }

    /// Acquire a per-call Frontend OS writer lease under an already-held exclusive local guard.
    /// Shared guards are refused before touching the OS lock file. Released immediately on drop.
    #[doc(hidden)]
    pub fn lease_under(
        &self,
        guard: &WorkspaceLockGuard,
        artifacts: &ArtifactFs,
    ) -> anyhow::Result<Arc<WorkspaceEditLease>> {
        let workspace = guard.workspace_root();
        guard.ensure_exclusive(workspace)?;
        self.lease_for_workspace(workspace, artifacts)
    }

    /// Mark `workspace` as having edits or recovery state not yet reflected in `CURRENT`.
    pub fn mark_pending(&self, workspace: &Path) {
        let Some(root) = admit_workspace(workspace) else {
            return;
        };
        self.mark_pending_root(&root, workspace);
    }

    #[doc(hidden)]
    pub fn mark_pending_root(&self, workspace: &WorkspaceFs, label: &Path) {
        let key = workspace.identity();
        self.pending
            .lock()
            .expect("edit-session pending-set mutex poisoned")
            .insert(key);
        self.labels
            .lock()
            .expect("edit-session label mutex poisoned")
            .entry(key)
            .or_insert_with(|| label.to_path_buf());
    }

    /// Whether `workspace` has pending unrefreshed edits.
    pub fn has_pending_edits(&self, workspace: &Path) -> bool {
        admit_workspace(workspace).is_some_and(|root| self.has_pending_edits_root(&root))
    }

    pub(crate) fn has_pending_edits_root(&self, workspace: &WorkspaceFs) -> bool {
        self.pending
            .lock()
            .expect("edit-session pending-set mutex poisoned")
            .contains(&workspace.identity())
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn has_pending_edits_root_for_test(&self, workspace: &WorkspaceFs) -> bool {
        self.has_pending_edits_root(workspace)
    }

    /// Non-authoritative display labels for pending workspace identities, sorted for determinism.
    pub fn pending_workspaces(&self) -> Vec<PathBuf> {
        let pending = self
            .pending
            .lock()
            .expect("edit-session pending-set mutex poisoned");
        let labels = self
            .labels
            .lock()
            .expect("edit-session label mutex poisoned");
        let mut out = pending
            .iter()
            .filter_map(|key| labels.get(key).cloned())
            .collect::<Vec<_>>();
        out.sort();
        out
    }

    /// Pending/interrupted freshness for `workspace`. Unadmitted paths fail closed as
    /// [`ReadFreshness::PendingOrInterrupted`].
    pub fn read_freshness(&self, workspace: &Path) -> ReadFreshness {
        let Some(root) = admit_workspace(workspace) else {
            return ReadFreshness::PendingOrInterrupted;
        };
        self.read_freshness_root(&root)
    }

    pub(crate) fn read_freshness_root(&self, workspace: &WorkspaceFs) -> ReadFreshness {
        if self.has_pending_edits_root(workspace) {
            ReadFreshness::PendingOrInterrupted
        } else {
            ReadFreshness::Fresh
        }
    }

    /// [`read_freshness`](Self::read_freshness) under `guard`.
    #[doc(hidden)]
    pub fn read_freshness_under(&self, guard: &WorkspaceLockGuard) -> ReadFreshness {
        self.read_freshness_root(guard.workspace_root())
    }

    /// Clear only the pending-refresh flag for `workspace`, preserving tracked external-edit
    /// baselines and epochs. Returns whether `workspace` was marked pending.
    #[doc(hidden)]
    pub fn clear_pending_root(&self, workspace: &WorkspaceFs) -> bool {
        let key = workspace.identity();
        let was_pending = self
            .pending
            .lock()
            .expect("edit-session pending-set mutex poisoned")
            .remove(&key);
        if was_pending {
            self.labels
                .lock()
                .expect("edit-session label mutex poisoned")
                .remove(&key);
        }
        was_pending
    }

    /// Clear pending flag and external-edit baselines for `workspace`. Returns whether anything was held.
    pub fn clear_workspace(&self, workspace: &Path) -> bool {
        let Some(root) = admit_workspace(workspace) else {
            return false;
        };
        self.clear_workspace_root(&root)
    }

    #[doc(hidden)]
    pub fn clear_workspace_root(&self, workspace: &WorkspaceFs) -> bool {
        let key = workspace.identity();
        let was_pending = self
            .pending
            .lock()
            .expect("edit-session pending-set mutex poisoned")
            .remove(&key);
        let had_external = self
            .external
            .lock()
            .expect("edit-session external-set mutex poisoned")
            .remove(&key)
            .is_some();
        self.labels
            .lock()
            .expect("edit-session label mutex poisoned")
            .remove(&key);
        was_pending || had_external
    }

    /// Clear every pending flag and external-edit baseline. Returns the number of distinct workspaces cleared.
    pub fn clear_all(&self) -> usize {
        let mut keys: HashSet<RootIdentity> = HashSet::new();
        {
            let mut pending = self
                .pending
                .lock()
                .expect("edit-session pending-set mutex poisoned");
            keys.extend(pending.iter().cloned());
            pending.clear();
        }
        {
            let mut external = self
                .external
                .lock()
                .expect("edit-session external-set mutex poisoned");
            keys.extend(external.keys().cloned());
            external.clear();
        }
        self.labels
            .lock()
            .expect("edit-session label mutex poisoned")
            .clear();
        keys.len()
    }
}

#[cfg(feature = "rust-edit")]
#[doc(hidden)]
pub fn open_session_with_rebuild_options(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
    mut rebuild: impl FnMut(&WorkspaceFs) -> anyhow::Result<()>,
) -> anyhow::Result<EditSession> {
    options.require_input_choice(workspace)?;
    match open_session_admitted(workspace, graph_store, options) {
        Ok(session) => Ok(session),
        Err(error)
            if matches!(
                error.downcast_ref::<EditSessionError>(),
                Some(EditSessionError::SnapshotMissing(_) | EditSessionError::StaleSnapshot(_))
            ) =>
        {
            rebuild(workspace).context("session-open rebuild failed")?;
            open_session_admitted(workspace, graph_store, options)
                .context("reopen edit session after rebuild")
        }
        Err(other) => Err(other).context("open edit session"),
    }
}

/// Open a fresh per-call read-only `EditSession` for `check` without repairing a missing or stale
/// snapshot and without running resolving `cargo metadata` (uses `--locked --offline` so a missing
/// `Cargo.lock` is never created).
#[cfg(feature = "rust-edit")]
#[doc(hidden)]
pub fn open_session_for_check_options(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<EditSession> {
    options.require_input_choice(workspace)?;
    open_session_admitted_with(
        workspace,
        graph_store,
        options,
        rmc_graph_build::probe_toolchain_identity_with_options,
    )
    .context("open read-only check edit session")
}

/// Open a fresh per-call read-only `EditSession` using the non-mutating `--locked --offline`
/// toolchain probe (for `discover_delete_cascade` and deferred tokened `act`).
#[cfg(feature = "rust-edit")]
#[doc(hidden)]
pub fn open_session_for_discovery_options(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<EditSession> {
    options.require_input_choice(workspace)?;
    open_session_admitted_with(
        workspace,
        graph_store,
        options,
        rmc_graph_build::probe_toolchain_identity_with_options,
    )
    .context("open read-only edit session")
}

/// Refuse a legacy Cargo or unconfigured runtime before it can probe the toolchain or invoke a
/// rebuild against a snapshot admitted with exact unit inputs.
pub(crate) fn ensure_runtime_options_compatible(
    manifest: &rmc_graph_store::GraphManifest,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<()> {
    if manifest.planning_mode == rmc_graph_store::PlanningMode::ExplicitInputs
        && !matches!(
            options.plan_source,
            rmc_graph_build::UnitPlanSource::Explicit(_)
        )
    {
        anyhow::bail!(EXPLICIT_RUNTIME_OPTIONS_REQUIRED);
    }
    Ok(())
}

#[cfg(feature = "rust-edit")]
pub(crate) fn ensure_refresh_options_compatible(
    manifest: &rmc_graph_store::GraphManifest,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<()> {
    if manifest.planning_mode == rmc_graph_store::PlanningMode::ExplicitInputs
        && !matches!(
            options.plan_source,
            rmc_graph_build::UnitPlanSource::Explicit(_)
        )
    {
        anyhow::bail!(EXPLICIT_REFRESH_OPTIONS_REQUIRED);
    }
    Ok(())
}

/// Verify that an absolute selected input file matches the current snapshot's recorded digest.
pub(crate) fn ensure_selected_input_current(
    manifest: &rmc_graph_store::GraphManifest,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<()> {
    let recorded = manifest
        .explicit_inputs
        .as_ref()
        .and_then(|catalog| catalog.selected_input_file.as_ref())
        .filter(|file| file.absolute);
    if let (Some(recorded), Some(current)) = (recorded, &options.input_file_witness)
        && recorded.content_hash != current.content_hash
    {
        return Err(rmc_graph_build::InputsChanged::InputFileRecaptured {
            path: current.path.clone(),
        }
        .into());
    }
    Ok(())
}

/// [`ensure_runtime_options_for_current`] for session admission entries (check, simulate, act,
/// discovery): the snapshot must also come from the configured input file's current content.
#[doc(hidden)]
pub fn ensure_session_options_for_current(
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<()> {
    options.require_input_choice(&graph_store.workspace())?;
    let Some(manifest) = rmc_graph_store::current_manifest(graph_store)? else {
        return Ok(());
    };
    ensure_runtime_options_compatible(&manifest, options)?;
    ensure_selected_input_current(&manifest, options)
}

/// Check the current manifest before any live toolchain identity probe or rebuild callback.
#[doc(hidden)]
pub fn ensure_runtime_options_for_current(
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<()> {
    options.require_input_choice(&graph_store.workspace())?;
    let manifest = match rmc_graph_store::current_manifest(graph_store) {
        Ok(Some(manifest)) => manifest,
        Ok(None) => return Ok(()),
        Err(error) => return refused_current_allows_build(graph_store, options, error),
    };
    ensure_runtime_options_compatible(&manifest, options)
}

fn refused_current_allows_build(
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
    error: anyhow::Error,
) -> anyhow::Result<()> {
    if matches!(
        options.plan_source,
        rmc_graph_build::UnitPlanSource::Explicit(_)
    ) {
        tracing::info!(%error, "current graph snapshot does not open; the build replaces it");
        return Ok(());
    }
    let mode = rmc_graph_store::current_graph_id(graph_store)
        .ok()
        .flatten()
        .and_then(|graph_id| rmc_graph_store::peek_planning_mode(graph_store, &graph_id).ok())
        .flatten();
    match mode {
        Some(rmc_graph_store::PlanningMode::LegacyCargo) => {
            tracing::info!(%error, "current graph snapshot does not open; the build replaces it");
            Ok(())
        }
        Some(rmc_graph_store::PlanningMode::ExplicitInputs) | None => {
            Err(error.context(EXPLICIT_RUNTIME_OPTIONS_REQUIRED))
        }
    }
}

#[cfg(feature = "process-test-support")]
#[doc(hidden)]
pub fn deny_explicit_processes_for_test(
    options: &rmc_graph_build::BuildOptions,
) -> Option<(
    rmc_graph_build::native::PlanningProcessObserver,
    rmc_graph_store::fingerprint::ProcessDenyGuard,
)> {
    matches!(
        options.plan_source,
        rmc_graph_build::UnitPlanSource::Explicit(_)
    )
    .then(|| {
        (
            rmc_graph_build::native::PlanningProcessObserver::install(true),
            rmc_graph_store::fingerprint::deny_processes_for_test(),
        )
    })
}

#[cfg(feature = "rust-edit")]
fn open_session_admitted(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
) -> anyhow::Result<EditSession> {
    open_session_admitted_with(
        workspace,
        graph_store,
        options,
        rmc_graph_build::live_toolchain_identity_with_options,
    )
}

#[cfg(feature = "rust-edit")]
fn open_session_admitted_with(
    workspace: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
    options: &rmc_graph_build::BuildOptions,
    identity: fn(&WorkspaceFs, &rmc_graph_build::BuildOptions) -> anyhow::Result<String>,
) -> anyhow::Result<EditSession> {
    let label = workspace.admitted_label().to_path_buf();
    ensure_session_options_for_current(graph_store, options)?;
    #[cfg(feature = "process-test-support")]
    let _process_guard = deny_explicit_processes_for_test(options);
    let toolchain = match identity(workspace, options) {
        Ok(toolchain) => toolchain,
        Err(error)
            if error
                .downcast_ref::<rmc_graph_build::BuildSetupRequired>()
                .is_some() =>
        {
            return Err(error);
        }
        Err(error) => {
            return Err(match rmc_graph_store::open_current(graph_store) {
                Ok(None) => EditSessionError::SnapshotMissing(label.clone()),
                _ => EditSessionError::SnapshotOpen {
                    path: label.clone(),
                    reason: format!("live toolchain identity for session admission: {error}"),
                },
            }
            .into());
        }
    };
    Ok(EditSession::open_with_toolchain(
        workspace.clone(),
        graph_store.clone(),
        &toolchain,
    )?)
}

// rmc-boundary: test-tooling
#[cfg(test)]
#[path = "../tests/edit_sessions_tests.rs"]
mod tests;
