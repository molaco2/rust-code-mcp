//! Workspace locks, per-call graph builds, recovery, status, and runtime clearing.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;

use rmc_graph_build::limits::{DEFAULT_NATIVE_LIMITS, NativeLimits};
use rmc_graph_build::{BuildOptions, build_and_persist};
use rmc_graph_store::publication_pending;
use rmc_workspace_fs::{WorkspaceFs, WorkspaceRoot};

use super::freshness::{BackgroundBuild, BuildCancel};
use super::{
    AutoBuildFailure, AutoBuildFailureKind, BackgroundSyncStatus, EditSessionsStatus,
    EnforcementReport, PendingWorkspaceFreshness, RuntimeClearReport, RuntimeClearRequest,
    RuntimeClearScope, RuntimeState, RuntimeStatus, RuntimeSyncStatus, WorkspaceFreshnessStatus,
    WorkspaceRecovery, current_process_status,
};

/// At most this many builds end within one call of the gate before it answers from what is
/// published (a source that keeps changing cannot hold a call forever).
const MAX_GATE_ROUNDS: usize = 4;

/// How long `workspace(action="reset")` waits for a cancelled background build to stop.
const CLEAR_BUILD_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
use crate::{
    EditSessionRegistry, ExternalEditState, ReadFreshness, SearchRuntimeCache, SetupReason,
    SetupRequired, SyncManager, WorkspaceLockError, WorkspaceLockGuard, WorkspaceLockRegistry,
    load_enforcement_config,
};

/// Environment variable overriding how long one interactive call waits for an on-demand graph
/// build, in seconds. Defaults to [`DEFAULT_AUTO_BUILD_TIMEOUT_SECS`] (25s), clamped to
/// `1..=MAX_AUTO_BUILD_TIMEOUT_SECS` (600s). Since on-point slice 2 it bounds the wait only: the
/// build runs in the background with the batch budget and publishes when it finishes.
pub const AUTO_BUILD_TIMEOUT_ENV: &str = "RMC_AUTO_BUILD_TIMEOUT_SECS";

/// Default wall-clock wait (seconds) of one interactive call for an on-demand graph build.
pub const DEFAULT_AUTO_BUILD_TIMEOUT_SECS: u64 = 25;

/// Maximum wall-clock budget (seconds) allowed via [`AUTO_BUILD_TIMEOUT_ENV`].
pub const MAX_AUTO_BUILD_TIMEOUT_SECS: u64 = 600;

/// Bounded cooldown for transient non-timeout `BuildFailed` outcomes so temporary I/O or lock
/// errors self-heal without requiring a source edit or explicit `workspace(prepare)` / `reset`.
const AUTO_BUILD_FAILURE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(test)]
type BeforeAutoBuildHooks =
    std::collections::HashMap<rmc_workspace_fs::RootIdentity, Box<dyn FnOnce() + Send>>;

#[cfg(test)]
static BEFORE_AUTO_BUILD_HOOKS: std::sync::OnceLock<std::sync::Mutex<BeforeAutoBuildHooks>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn before_auto_build_hooks() -> &'static std::sync::Mutex<BeforeAutoBuildHooks> {
    BEFORE_AUTO_BUILD_HOOKS.get_or_init(|| std::sync::Mutex::new(BeforeAutoBuildHooks::new()))
}

/// Interactive [`NativeLimits`] for on-demand graph preparation (`discover`, `observe`,
/// `build_codemap`). Deterministic limits remain identical to [`DEFAULT_NATIVE_LIMITS`]; only
/// `max_elapsed` is tightened via [`AUTO_BUILD_TIMEOUT_ENV`] (default 25s, max 600s).
pub fn interactive_auto_build_limits() -> NativeLimits {
    interactive_auto_build_limits_from_env(std::env::var(AUTO_BUILD_TIMEOUT_ENV).ok().as_deref())
}

/// Pure parser for [`AUTO_BUILD_TIMEOUT_ENV`] -> interactive [`NativeLimits`].
pub fn interactive_auto_build_limits_from_env(raw: Option<&str>) -> NativeLimits {
    let secs = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(|secs| secs.min(MAX_AUTO_BUILD_TIMEOUT_SECS))
        .unwrap_or(DEFAULT_AUTO_BUILD_TIMEOUT_SECS);
    NativeLimits {
        max_elapsed: std::time::Duration::from_secs(secs),
        ..DEFAULT_NATIVE_LIMITS
    }
}

/// Upper bound on native body-inference workers for explicit batch builds
/// (`workspace(action="prepare")`) and default persisted workspace options.
/// Matches Frontend's `MAX_LOADED_UNITS` (`8`) inside its `1..=12` worker
/// contract while staying safely within Tier L (`<= 2.0 GiB`) and Tier XL
/// (`<= 3.0 GiB`) peak `VmHWM` budgets.
pub const MAX_PREPARE_BUILD_WORKERS: usize = 8;

/// Interactive worker cap for on-demand graph preparation: `min(cpus, 4)` (always `1..=4`).
pub fn interactive_auto_build_workers() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, 4)
}

/// Pure batch worker-count policy for `workspace(action="prepare")` given host
/// parallelism (always `1..=MAX_PREPARE_BUILD_WORKERS`).
pub fn prepare_build_workers_for_parallelism(available: usize) -> usize {
    available.clamp(1, MAX_PREPARE_BUILD_WORKERS)
}

/// Batch worker count for explicit `workspace(action="prepare")` builds and
/// default workspace build options: `min(cpus, MAX_PREPARE_BUILD_WORKERS)`.
pub fn prepare_build_workers() -> usize {
    prepare_build_workers_for_parallelism(
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1),
    )
}

/// Outcome of [`RuntimeState::ensure_graph_ready`].
///
/// Every variant hands back a held **Shared** [`WorkspaceLockGuard`] so the caller can read the
/// snapshot or assemble its readiness/refusal response without a lock gap.
pub enum EnsureGraphReady {
    /// A snapshot is present. It is fresh (up to date, or published by a background build this call
    /// waited for: `auto_built`), or it is the last published snapshot of a stale workspace while a
    /// background build runs (on-point slice 2): the caller answers from it and marks the answer
    /// stale, naming the changed files ([`crate::snapshot_drift`], [`RuntimeState::rebuild_state`]).
    Ready {
        guard: WorkspaceLockGuard,
        auto_built: bool,
        verified: Option<crate::readiness::VerifiedSnapshotProbe>,
    },
    /// Workspace has pending unrefreshed edits or interrupted publication; never auto-builds.
    PendingOrInterrupted { guard: WorkspaceLockGuard },
    /// Competing writer holds the OS `WorkspaceEditLease`; never auto-builds.
    Busy {
        guard: WorkspaceLockGuard,
        message: &'static str,
    },
    /// Unrecovered `.rmc-journal` transaction exists (detected in BOTH default and
    /// `--features rust-edit` builds via Frontend's journal probe); never publishes over it.
    RecoveryRequired {
        guard: WorkspaceLockGuard,
        message: String,
    },
    /// `BuildInputPolicy::UnitInputs` could not supply valid unit inputs (missing file, invalid
    /// file, or structural source change) — ZERO subprocesses spawned; names `rmc-input-capture`.
    SetupRequired {
        guard: WorkspaceLockGuard,
        setup: SetupRequired,
    },
    /// No snapshot exists yet, and its first background build did not finish within this call's
    /// wait. The build keeps running and publishes when it finishes; nothing of the timeout is
    /// remembered beyond that build (on-point slice 2).
    TimedOut {
        guard: WorkspaceLockGuard,
        timeout_secs: u64,
        message: String,
    },
    /// Non-setup build failure (e.g. legacy Cargo error on a workspace without `Cargo.toml`).
    BuildFailed {
        guard: WorkspaceLockGuard,
        error: anyhow::Error,
    },
}

impl std::fmt::Debug for EnsureGraphReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready { auto_built, .. } => f
                .debug_struct("EnsureGraphReady::Ready")
                .field("auto_built", auto_built)
                .finish_non_exhaustive(),
            Self::PendingOrInterrupted { .. } => f
                .debug_struct("EnsureGraphReady::PendingOrInterrupted")
                .finish_non_exhaustive(),
            Self::Busy { message, .. } => f
                .debug_struct("EnsureGraphReady::Busy")
                .field("message", message)
                .finish_non_exhaustive(),
            Self::RecoveryRequired { message, .. } => f
                .debug_struct("EnsureGraphReady::RecoveryRequired")
                .field("message", message)
                .finish_non_exhaustive(),
            Self::SetupRequired { setup, .. } => f
                .debug_struct("EnsureGraphReady::SetupRequired")
                .field("setup", setup)
                .finish_non_exhaustive(),
            Self::TimedOut {
                timeout_secs,
                message,
                ..
            } => f
                .debug_struct("EnsureGraphReady::TimedOut")
                .field("timeout_secs", timeout_secs)
                .field("message", message)
                .finish_non_exhaustive(),
            Self::BuildFailed { error, .. } => f
                .debug_struct("EnsureGraphReady::BuildFailed")
                .field("error", error)
                .finish_non_exhaustive(),
        }
    }
}

impl EnsureGraphReady {
    pub fn into_guard(self) -> WorkspaceLockGuard {
        match self {
            Self::Ready { guard, .. }
            | Self::PendingOrInterrupted { guard }
            | Self::Busy { guard, .. }
            | Self::RecoveryRequired { guard, .. }
            | Self::SetupRequired { guard, .. }
            | Self::TimedOut { guard, .. }
            | Self::BuildFailed { guard, .. } => guard,
        }
    }
}

enum SnapshotProbe {
    Fresh,
    Stale,
    Missing,
    /// `open_current` or fingerprint computation returned an I/O/corruption/path error.
    /// Never auto-build over unreadable state; let the endpoint surface its own error mapping.
    Unreadable,
}

/// What the exclusive part of the gate decided: an answer, or the background build to wait for.
enum BuildStart {
    Decided(EnsureGraphReady),
    Running(Arc<BackgroundBuild>),
}

/// The answer for a remembered failure of the current source state: a stale snapshot is still
/// answered (its answer says the rebuild failed); a missing one is the failure itself.
fn remembered_outcome(
    failure: AutoBuildFailureKind,
    guard: WorkspaceLockGuard,
    stale: bool,
    workspace: &WorkspaceFs,
    verified: Option<crate::readiness::VerifiedSnapshotProbe>,
) -> EnsureGraphReady {
    match failure {
        AutoBuildFailureKind::SetupRequired { setup } => {
            EnsureGraphReady::SetupRequired { guard, setup }
        }
        AutoBuildFailureKind::BuildFailed { .. } if stale => EnsureGraphReady::Ready {
            guard,
            auto_built: false,
            verified,
        },
        AutoBuildFailureKind::BuildFailed { message } => {
            tracing::debug!(
                workspace = %workspace.admitted_label().display(),
                error = %message,
                "returning remembered on-demand hypergraph build failure for unchanged workspace"
            );
            EnsureGraphReady::BuildFailed {
                guard,
                error: anyhow::anyhow!("{message}"),
            }
        }
    }
}

fn probe_snapshot_freshness(
    runtime: &RuntimeState,
    workspace: &WorkspaceFs,
    acquisition_id: Option<u64>,
) -> (
    SnapshotProbe,
    Option<crate::readiness::VerifiedSnapshotProbe>,
) {
    let Ok(store) = runtime.workspace_graph_store(workspace) else {
        return (SnapshotProbe::Missing, None);
    };
    let snapshot = match runtime.open_current_snapshot(&store) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return (SnapshotProbe::Missing, None),
        Err(_) => {
            let superseded = rmc_graph_store::current_graph_id(&store)
                .ok()
                .flatten()
                .is_some_and(|graph_id| {
                    rmc_graph_store::peek_schema_version_is_superseded(&store, &graph_id)
                        .unwrap_or(false)
                });
            return (
                if superseded {
                    SnapshotProbe::Missing
                } else {
                    SnapshotProbe::Unreadable
                },
                None,
            );
        }
    };
    let identity = workspace.identity();
    match rmc_graph_store::compute_fingerprint_for_manifest(
        snapshot.workspace(),
        snapshot.manifest(),
    ) {
        Ok(current) => {
            let (input_state, reduced_coverage) = runtime
                .build_input_policy()
                .evaluate_snapshot_input_state_with_coverage(
                    snapshot.workspace(),
                    runtime.artifact_root().admitted_label(),
                    snapshot.manifest(),
                );
            let probe = if current == snapshot.fingerprint()
                && matches!(
                    input_state,
                    rmc_runtime_context::SnapshotInputState::Current
                ) {
                SnapshotProbe::Fresh
            } else {
                SnapshotProbe::Stale
            };
            let verified = acquisition_id.map(|acquisition_id| {
                crate::readiness::VerifiedSnapshotProbe::new_for_acquisition(
                    identity,
                    acquisition_id,
                    snapshot,
                    current,
                    input_state,
                    reduced_coverage,
                )
            });
            (probe, verified)
        }
        Err(_) => (SnapshotProbe::Unreadable, None),
    }
}

/// Composite cache key for remembered auto-build failures: workspace source fingerprint plus
/// configured capture/sidecar file digests, so running `rmc-input-capture` immediately invalidates
/// any previously cached failure even when no workspace source file changed.
fn auto_build_failure_key(runtime: &RuntimeState, workspace: &WorkspaceFs) -> Option<String> {
    use sha2::{Digest, Sha256};

    let fp = rmc_graph_store::compute_fingerprint(workspace).ok()?;
    let Some(expected) = runtime
        .build_input_policy()
        .expected_path(workspace, runtime.artifact_root().admitted_label())
    else {
        return Some(fp);
    };
    let tag_file = |path: &Path| -> String {
        match rmc_workspace_fs::read_absolute_file_optional(path, rmc_workspace_fs::MAX_READ_BYTES)
        {
            Ok(Some(read)) => format!("{:x}", Sha256::digest(read.bytes())),
            Ok(None) => "absent".to_owned(),
            Err(_) => "err".to_owned(),
        }
    };
    let inputs_tag = tag_file(&expected);
    let sidecar_tag = tag_file(&rmc_graph_build::unit_walk::sidecar_path_for(&expected));
    let pending_tag = tag_file(&rmc_graph_build::unit_walk::pending_sidecar_path_for(
        &expected,
    ));
    let settings_tag = rmc_runtime_context::cold_settings_failure_tag(workspace);
    Some(format!(
        "{fp}|inputs={inputs_tag}|sidecar={sidecar_tag}|pending={pending_tag}|settings={settings_tag}"
    ))
}

pub(super) fn classify_setup_error(
    runtime: &RuntimeState,
    workspace: &WorkspaceFs,
    error: &anyhow::Error,
) -> Option<SetupRequired> {
    if let Some(setup) = error.downcast_ref::<SetupRequired>() {
        return Some(setup.clone());
    }
    if error
        .downcast_ref::<rmc_graph_build::InputsChanged>()
        .is_some()
    {
        return runtime.setup_of(workspace, error);
    }
    if error
        .downcast_ref::<rmc_graph_build::BuildSetupRequired>()
        .is_some()
    {
        return Some(runtime.setup_required(workspace, SetupReason::MissingInputs));
    }
    None
}

impl RuntimeState {
    /// Build and publish with one exact mode while holding a per-call process-shared writer lease.
    ///
    /// Acquires Frontend's [`rmc_graph_store::WorkspaceEditLease`] before checking Frontend's
    /// read-only `.rmc-journal` probe so a concurrent `rust-edit` CLI transaction cannot race
    /// between the journal check and graph publication, and releases the lease immediately on exit.
    pub fn build_graph_snapshot(
        &self,
        workspace: &WorkspaceFs,
        options: BuildOptions,
    ) -> anyhow::Result<rmc_graph_build::BuildResult> {
        let lease = self
            .edit_sessions
            .lease_for_workspace(workspace, &self.artifact_root)?;
        self.build_graph_snapshot_with_lease(workspace, &lease, options)
    }

    /// Build and publish with one exact mode under a caller-held [`rmc_graph_store::WorkspaceEditLease`].
    ///
    /// Verifies that `lease` matches both admitted roots and checks Frontend's read-only
    /// `.rmc-journal` presence probe (in both default and `--features rust-edit` builds) so graph
    /// publication never seals over an unrecovered or concurrent transaction.
    pub fn build_graph_snapshot_with_lease(
        &self,
        workspace: &WorkspaceFs,
        lease: &rmc_graph_store::WorkspaceEditLease,
        options: BuildOptions,
    ) -> anyhow::Result<rmc_graph_build::BuildResult> {
        self.clear_auto_build_failure(workspace);
        lease.require_context(&self.artifact_root, workspace)?;
        rmc_graph_store::require_clean_artifact_journal(workspace, &self.artifact_root)?;
        let graph_store = self.workspace_graph_store(workspace)?;
        if options.force_rebuild {
            options.require_input_choice(workspace)?;
        } else {
            crate::edit_sessions::ensure_runtime_options_for_current(&graph_store, &options)?;
        }
        #[cfg(feature = "process-test-support")]
        let _process_guard = crate::edit_sessions::deny_explicit_processes_for_test(&options);
        let mut final_options = options;
        let result = match build_and_persist(workspace, &graph_store, final_options.clone()) {
            Ok(built) => Ok(built),
            // Entry point B: a new `mod x;` + `src/x.rs` not present in the old sources or probes
            // is discovered by the native build; refresh once under the already-held writer lease.
            Err(error) => match self.refresh_after_inputs_changed_with_lease(
                workspace,
                lease,
                &final_options,
                &error,
            ) {
                Some(Ok(refreshed)) => {
                    final_options = refreshed;
                    build_and_persist(workspace, &graph_store, final_options.clone())
                }
                Some(Err(setup)) => Err(anyhow::Error::new(setup)),
                None => Err(error),
            },
        };
        if result.is_ok() {
            self.set_build_options(workspace, final_options);
        }
        result
    }

    /// Accounted build under a caller-held [`rmc_graph_store::WorkspaceEditLease`] and explicit
    /// [`NativeLimits`], returning `(result, deadline_elapsed)` so interactive on-demand callers
    /// can classify wall-clock budget exhaustion cleanly without publishing partial state.
    pub fn build_graph_snapshot_with_lease_and_limits(
        &self,
        workspace: &WorkspaceFs,
        lease: &rmc_graph_store::WorkspaceEditLease,
        options: BuildOptions,
        limits: NativeLimits,
    ) -> (anyhow::Result<rmc_graph_build::BuildResult>, bool) {
        self.build_graph_snapshot_with_lease_and_limits_cancellable(
            workspace, lease, options, limits, None,
        )
    }

    /// [`Self::build_graph_snapshot_with_lease_and_limits`] whose budget `cancel` can stop (a
    /// background build, on shutdown or reset). A cancelled build stops at its next budget check
    /// and publishes nothing.
    pub(crate) fn build_graph_snapshot_with_lease_and_limits_cancellable(
        &self,
        workspace: &WorkspaceFs,
        lease: &rmc_graph_store::WorkspaceEditLease,
        options: BuildOptions,
        limits: NativeLimits,
        cancel: Option<&BuildCancel>,
    ) -> (anyhow::Result<rmc_graph_build::BuildResult>, bool) {
        let budget = match limits.start() {
            Ok(budget) => budget,
            Err(error) => return (Err(error), false),
        };
        if let Some(cancel) = cancel {
            let token = budget.cancellation_token();
            cancel.arm(move || token.cancel());
        }
        let observer = budget.clone();
        let outcome = (|| {
            lease.require_context(&self.artifact_root, workspace)?;
            rmc_graph_store::require_clean_artifact_journal(workspace, &self.artifact_root)?;
            let graph_store = self.workspace_graph_store(workspace)?;
            if options.force_rebuild {
                options.require_input_choice(workspace)?;
            } else {
                crate::edit_sessions::ensure_runtime_options_for_current(&graph_store, &options)?;
            }
            #[cfg(feature = "process-test-support")]
            let _process_guard = crate::edit_sessions::deny_explicit_processes_for_test(&options);
            let mut final_options = options;
            let result = match rmc_graph_build::build::build_and_persist_accounted(
                workspace,
                &graph_store,
                final_options.clone(),
                budget.clone(),
            ) {
                Ok(built) => Ok(built),
                // Entry point B: native build discovered an undeclared module file; refresh once
                // under the already-held writer lease and retry within the same budget.
                Err(error) => match self.refresh_after_inputs_changed_with_lease(
                    workspace,
                    lease,
                    &final_options,
                    &error,
                ) {
                    Some(Ok(refreshed)) => {
                        final_options = refreshed;
                        rmc_graph_build::build::build_and_persist_accounted(
                            workspace,
                            &graph_store,
                            final_options.clone(),
                            budget,
                        )
                    }
                    Some(Err(setup)) => Err(anyhow::Error::new(setup)),
                    None => Err(error),
                },
            };
            if result.is_ok() {
                self.clear_auto_build_failure(workspace);
                // Preserve any previously stored explicit batch worker count (or the
                // default multi-worker batch count) so interactive auto-build's 1..=4
                // worker cap never downgrades later `workspace(action="prepare")` calls
                // and never resets persisted workers back to `1`.
                let mut persisted = final_options;
                persisted.workers = self
                    .workspace_build_options
                    .lock()
                    .expect("workspace build options mutex poisoned")
                    .get(&workspace.identity())
                    .map(|existing| existing.workers)
                    .unwrap_or_else(prepare_build_workers);
                self.set_build_options(workspace, persisted);
            }
            result
        })();
        let timed_out = outcome.is_err()
            && matches!(
                observer.snapshot().ok().and_then(|snap| snap.stop_reason),
                Some(rmc_graph_build::limits::StopReason::Deadline)
            );
        (outcome, timed_out)
    }

    pub(super) fn has_auto_build_failure(&self, workspace: &WorkspaceFs) -> bool {
        self.auto_build_failures
            .lock()
            .expect("auto-build failures mutex poisoned")
            .contains_key(&workspace.identity())
    }

    fn remembered_auto_build_failure(
        &self,
        workspace: &WorkspaceFs,
        current_fingerprint: Option<&str>,
    ) -> Option<AutoBuildFailureKind> {
        let now = std::time::Instant::now();
        let mut failures = self
            .auto_build_failures
            .lock()
            .expect("auto-build failures mutex poisoned");
        let identity = workspace.identity();
        if let Some(entry) = failures.get(&identity) {
            let expired = entry.expires_at.is_some_and(|deadline| now >= deadline);
            if !expired && current_fingerprint == Some(entry.fingerprint.as_str()) {
                return Some(entry.kind.clone());
            }
            failures.remove(&identity);
        }
        None
    }

    pub(super) fn record_auto_build_failure(
        &self,
        workspace: &WorkspaceFs,
        pre_build_fingerprint: Option<String>,
        kind: AutoBuildFailureKind,
    ) {
        // Never cache a failure without a concrete pre-build fingerprint: missing fingerprints
        // must never suppress retries across changing or unreadable workspace states.
        let Some(fingerprint) = pre_build_fingerprint else {
            return;
        };
        // Every remembered failure expires (on-point slice 2): a timeout is never one, and a
        // failed build is retried after the TTL even when the source did not change.
        let expires_at = Some(std::time::Instant::now() + AUTO_BUILD_FAILURE_TTL);
        self.auto_build_failures
            .lock()
            .expect("auto-build failures mutex poisoned")
            .insert(
                workspace.identity(),
                AutoBuildFailure {
                    fingerprint,
                    expires_at,
                    kind,
                },
            );
    }

    #[cfg(test)]
    fn expire_auto_build_failure_for_test(&self, workspace: &WorkspaceFs) {
        if let Some(entry) = self
            .auto_build_failures
            .lock()
            .expect("auto-build failures mutex poisoned")
            .get_mut(&workspace.identity())
        {
            entry.expires_at = Some(std::time::Instant::now());
        }
    }

    fn clear_auto_build_failure(&self, workspace: &WorkspaceFs) {
        self.auto_build_failures
            .lock()
            .expect("auto-build failures mutex poisoned")
            .remove(&workspace.identity());
    }

    /// `P11-D9`-safe, journal-guarded on-demand graph preparation using the runtime's lock
    /// registry and interactive [`WorkBudget`] (`RMC_AUTO_BUILD_TIMEOUT_SECS`, default 25s).
    pub async fn ensure_graph_ready(
        &self,
        workspace: &WorkspaceFs,
        dir_path: &Path,
        allow_stale: bool,
        session_override: Option<ReadFreshness>,
    ) -> anyhow::Result<EnsureGraphReady> {
        self.ensure_graph_ready_with_locks(
            &self.workspace_locks,
            workspace,
            dir_path,
            allow_stale,
            session_override,
        )
        .await
    }

    /// On-demand graph preparation locking on an explicit `workspace_locks` registry (used by
    /// endpoints that accept a lock registry parameter).
    pub async fn ensure_graph_ready_with_locks(
        &self,
        workspace_locks: &WorkspaceLockRegistry,
        workspace: &WorkspaceFs,
        dir_path: &Path,
        allow_stale: bool,
        session_override: Option<ReadFreshness>,
    ) -> anyhow::Result<EnsureGraphReady> {
        let mut limits = interactive_auto_build_limits();
        if let Some(wait) = self.auto_build_wait_override() {
            limits.max_elapsed = wait;
        }
        self.ensure_graph_ready_with_custom_limits(
            workspace_locks,
            workspace,
            dir_path,
            allow_stale,
            session_override,
            limits,
        )
        .await
    }

    /// The gate with caller-supplied [`NativeLimits`] (also exposed for deterministic tests).
    /// `limits.max_elapsed` is how long this call waits for a build; the build itself runs with
    /// the batch deadline ([`DEFAULT_NATIVE_LIMITS`]) and the other limits of `limits`.
    ///
    /// On-point slice 2 (proposal section 8):
    /// 1. Fresh: answer at once.
    /// 2. Stale or missing, and a background build of the workspace runs: a stale snapshot is
    ///    answered at once when the call allows stale reads or a call already waited out this
    ///    build; otherwise the call waits for the build up to `limits.max_elapsed`.
    /// 3. A remembered failure of this source state (60 s): a stale snapshot is answered, marked
    ///    stale with the failure; a missing one is the failure.
    /// 4. Otherwise one background build starts (under the exclusive lock only for the checks and
    ///    the lease), and the call waits for it as in 2.
    /// 5. A wait that ends with the build still running answers stale, or, with no snapshot,
    ///    [`EnsureGraphReady::TimedOut`]. The build goes on and publishes when it finishes.
    #[doc(hidden)]
    pub async fn ensure_graph_ready_with_custom_limits(
        &self,
        workspace_locks: &WorkspaceLockRegistry,
        workspace: &WorkspaceFs,
        dir_path: &Path,
        allow_stale: bool,
        session_override: Option<ReadFreshness>,
        limits: NativeLimits,
    ) -> anyhow::Result<EnsureGraphReady> {
        let wait = limits.max_elapsed;
        let deadline = tokio::time::Instant::now() + wait;
        let build_limits = NativeLimits {
            max_elapsed: DEFAULT_NATIVE_LIMITS.max_elapsed,
            ..limits
        };
        let mut joined = false;
        let mut started = false;
        for _ in 0..MAX_GATE_ROUNDS {
            let shared = workspace_locks.lock_shared_root(workspace, dir_path).await;
            if self.pending_under(&shared, session_override) {
                return Ok(EnsureGraphReady::PendingOrInterrupted { guard: shared });
            }
            let (shared, probe, verified, remembered) = self.probe_under(shared, workspace).await?;
            let stale = match probe {
                SnapshotProbe::Fresh | SnapshotProbe::Unreadable => {
                    return Ok(EnsureGraphReady::Ready {
                        guard: shared,
                        auto_built: joined,
                        verified,
                    });
                }
                SnapshotProbe::Stale => true,
                SnapshotProbe::Missing => false,
            };
            if let Some(build) = self.running_background_build(workspace) {
                if stale && (allow_stale || build.waited_out()) {
                    return Ok(EnsureGraphReady::Ready {
                        guard: shared,
                        auto_built: false,
                        verified,
                    });
                }
                drop(verified);
                drop(shared);
                if build.wait_until(deadline).await {
                    joined = true;
                    continue;
                }
                return Ok(self
                    .after_timed_out_wait(workspace_locks, workspace, dir_path, stale, &build, wait)
                    .await);
            }
            if let Some(failure) = remembered {
                return Ok(remembered_outcome(
                    failure, shared, stale, workspace, verified,
                ));
            }
            if started {
                // One build per call: the build this call started ended, and the source changed
                // during it. The next call starts the next build.
                return Ok(self.after_own_build(shared, stale, workspace, verified));
            }
            drop(verified);
            drop(shared);
            started = true;
            match self
                .start_background_build(
                    workspace_locks,
                    workspace,
                    dir_path,
                    session_override,
                    build_limits,
                )
                .await?
            {
                BuildStart::Decided(ensured) => return Ok(ensured),
                BuildStart::Running(build) => {
                    if stale && allow_stale {
                        let shared = workspace_locks.lock_shared_root(workspace, dir_path).await;
                        return Ok(EnsureGraphReady::Ready {
                            guard: shared,
                            auto_built: false,
                            verified: None,
                        });
                    }
                    if build.wait_until(deadline).await {
                        joined = true;
                        continue;
                    }
                    return Ok(self
                        .after_timed_out_wait(
                            workspace_locks,
                            workspace,
                            dir_path,
                            stale,
                            &build,
                            wait,
                        )
                        .await);
                }
            }
        }
        // Builds ended in every round and the source changed again each time: answer from what is
        // published; the response says how stale it is.
        let shared = workspace_locks.lock_shared_root(workspace, dir_path).await;
        Ok(EnsureGraphReady::Ready {
            guard: shared,
            auto_built: false,
            verified: None,
        })
    }

    /// The answer after the build this call started ended without a fresh snapshot (the source
    /// changed during it, or it was cancelled): a stale snapshot is answered; a missing one is the
    /// build's failure, when it failed.
    fn after_own_build(
        &self,
        guard: WorkspaceLockGuard,
        stale: bool,
        workspace: &WorkspaceFs,
        verified: Option<crate::readiness::VerifiedSnapshotProbe>,
    ) -> EnsureGraphReady {
        match self.last_background_build_error(workspace) {
            Some(error) if !stale => EnsureGraphReady::BuildFailed {
                guard,
                error: anyhow::anyhow!("{error}"),
            },
            _ => EnsureGraphReady::Ready {
                guard,
                auto_built: false,
                verified,
            },
        }
    }

    /// Pending unrefreshed edits or an interrupted publication, observed under `guard`.
    fn pending_under(
        &self,
        guard: &WorkspaceLockGuard,
        session_override: Option<ReadFreshness>,
    ) -> bool {
        session_override == Some(ReadFreshness::PendingOrInterrupted)
            || (self.workspace_locks.owns(guard)
                && self.observe_session(guard).freshness == ReadFreshness::PendingOrInterrupted)
            || (!self.workspace_locks.owns(guard)
                && self.read_freshness(guard.workspace()) == ReadFreshness::PendingOrInterrupted)
    }

    /// The freshness of the published snapshot under `guard`, and the remembered failure of the
    /// current source state when it is not fresh.
    async fn probe_under(
        &self,
        guard: WorkspaceLockGuard,
        workspace: &WorkspaceFs,
    ) -> anyhow::Result<(
        WorkspaceLockGuard,
        SnapshotProbe,
        Option<crate::readiness::VerifiedSnapshotProbe>,
        Option<AutoBuildFailureKind>,
    )> {
        let runtime = self.clone();
        let workspace = workspace.clone();
        let (guard, (probe, verified, remembered)) = guard
            .run_blocking(move |guard| {
                let (probe, verified) =
                    probe_snapshot_freshness(&runtime, &workspace, Some(guard.acquisition_id()));
                let remembered = match probe {
                    SnapshotProbe::Missing | SnapshotProbe::Stale
                        if runtime.has_auto_build_failure(&workspace) =>
                    {
                        let current_fp = auto_build_failure_key(&runtime, &workspace);
                        runtime.remembered_auto_build_failure(&workspace, current_fp.as_deref())
                    }
                    _ => None,
                };
                (probe, verified, remembered)
            })
            .await
            .map_err(|error| anyhow::anyhow!("graph readiness probe task failed: {error}"))?;
        Ok((guard, probe, verified, remembered))
    }

    /// The answer of a call whose wait ended while `build` still runs: the stale snapshot, or
    /// with no snapshot the timeout. Only the build remembers it (`waited_out`), and only while
    /// it runs.
    async fn after_timed_out_wait(
        &self,
        workspace_locks: &WorkspaceLockRegistry,
        workspace: &WorkspaceFs,
        dir_path: &Path,
        stale: bool,
        build: &BackgroundBuild,
        wait: std::time::Duration,
    ) -> EnsureGraphReady {
        build.mark_waited_out();
        let shared = workspace_locks.lock_shared_root(workspace, dir_path).await;
        if stale {
            return EnsureGraphReady::Ready {
                guard: shared,
                auto_built: false,
                verified: None,
            };
        }
        let timeout_secs = wait.as_secs();
        let message = format!(
            "no graph snapshot yet: the first graph build of this workspace runs in the background (started {} s ago) and did not finish within this call's wait of {timeout_secs} s ({AUTO_BUILD_TIMEOUT_ENV}); it keeps running with the batch budget and publishes when it finishes. Retry this call, or run workspace(action=\"prepare\"), which waits for it",
            build.started_secs_ago()
        );
        EnsureGraphReady::TimedOut {
            guard: shared,
            timeout_secs,
            message,
        }
    }

    /// The exclusive part of the gate: re-check, take the writer lease, check the journal,
    /// resolve the build options, and start the one background build. The exclusive lock is
    /// released when the build has started; the build keeps only the lease.
    async fn start_background_build(
        &self,
        workspace_locks: &WorkspaceLockRegistry,
        workspace: &WorkspaceFs,
        dir_path: &Path,
        session_override: Option<ReadFreshness>,
        limits: NativeLimits,
    ) -> anyhow::Result<BuildStart> {
        let exclusive = workspace_locks
            .lock_exclusive_root(workspace, dir_path)
            .await;
        let runtime = self.clone();
        let workspace = workspace.clone();
        exclusive
            .run_owned(move |exclusive| async move {
                if runtime.pending_under(&exclusive, session_override) {
                    return Ok(BuildStart::Decided(
                        EnsureGraphReady::PendingOrInterrupted {
                            guard: exclusive.downgrade(),
                        },
                    ));
                }

                // Re-check under Exclusive: a racing caller may have published, started a build,
                // or recorded a failure for this source state. The pre-build fingerprint is taken
                // here, so an edit that arrives during the build is never blamed for its failure.
                let runtime_recheck = runtime.clone();
                let ws_recheck = workspace.clone();
                let exclusive_acquisition_id = exclusive.acquisition_id();
                let (recheck, recheck_verified, recheck_failure, pre_build_fp) =
                    tokio::task::spawn_blocking(move || {
                        let (probe, verified) = probe_snapshot_freshness(
                            &runtime_recheck,
                            &ws_recheck,
                            Some(exclusive_acquisition_id),
                        );
                        let needs_build =
                            matches!(probe, SnapshotProbe::Missing | SnapshotProbe::Stale);
                        let pre_build_fp = if needs_build {
                            auto_build_failure_key(&runtime_recheck, &ws_recheck)
                        } else {
                            None
                        };
                        let remembered = if needs_build
                            && runtime_recheck.has_auto_build_failure(&ws_recheck)
                        {
                            runtime_recheck
                                .remembered_auto_build_failure(&ws_recheck, pre_build_fp.as_deref())
                        } else {
                            None
                        };
                        (probe, verified, remembered, pre_build_fp)
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("graph readiness re-check failed: {error}"))?;
                let stale = match recheck {
                    SnapshotProbe::Fresh | SnapshotProbe::Unreadable => {
                        return Ok(BuildStart::Decided(EnsureGraphReady::Ready {
                            guard: exclusive.downgrade(),
                            auto_built: false,
                            verified: recheck_verified,
                        }));
                    }
                    SnapshotProbe::Stale => true,
                    SnapshotProbe::Missing => false,
                };
                if let Some(build) = runtime.running_background_build(&workspace) {
                    drop(recheck_verified);
                    return Ok(BuildStart::Running(build));
                }
                if let Some(failure) = recheck_failure {
                    return Ok(BuildStart::Decided(remembered_outcome(
                        failure,
                        exclusive.downgrade(),
                        stale,
                        &workspace,
                        recheck_verified,
                    )));
                }
                drop(recheck_verified);

                // Acquire Frontend WorkspaceEditLease BEFORE probing `.rmc-journal` so a live
                // writer's transient metadata is classified as Busy rather than crashed recovery.
                let operation_lease = match runtime
                    .edit_sessions
                    .lease_under(&exclusive, &runtime.artifact_root)
                {
                    Ok(lease) => lease,
                    Err(error)
                        if error
                            .downcast_ref::<rmc_graph_store::WorkspaceSessionBusy>()
                            .is_some() =>
                    {
                        return Ok(BuildStart::Decided(EnsureGraphReady::Busy {
                            guard: exclusive.downgrade(),
                            message: rmc_graph_store::WORKSPACE_SESSION_BUSY,
                        }));
                    }
                    Err(error) => return Err(error),
                };

                // Frontend journal safety check in BOTH default and `--features rust-edit` builds.
                if let Err(error) = rmc_graph_store::require_clean_artifact_journal(
                    &workspace,
                    &runtime.artifact_root,
                ) {
                    drop(operation_lease);
                    if error
                        .downcast_ref::<rmc_graph_store::WorkspaceRecoveryRequired>()
                        .is_some()
                    {
                        return Ok(BuildStart::Decided(EnsureGraphReady::RecoveryRequired {
                            guard: exclusive.downgrade(),
                            message: "workspace transaction metadata requires explicit recovery before publishing a graph; run `rust-edit recover` (or `act(action=\"recover\")` when built with `--features rust-edit`) before retrying".to_string(),
                        }));
                    }
                    return Err(error);
                }

                // Strict P11-D9 routing: UnitInputs recaptures/refreshes process-free under the
                // already-held writer lease, or returns SetupRequired naming external
                // `rmc-input-capture` (zero subprocesses); LegacyCargo uses legacy planner.
                let mut opts = match runtime
                    .resolve_build_options_with_lease(&workspace, &operation_lease)
                    .await
                {
                    Ok(opts) => opts,
                    Err(setup) => {
                        drop(operation_lease);
                        return Ok(BuildStart::Decided(EnsureGraphReady::SetupRequired {
                            guard: exclusive.downgrade(),
                            setup,
                        }));
                    }
                };
                opts.force_rebuild = false;
                opts.workers = interactive_auto_build_workers();

                #[cfg(test)]
                if let Some(hook) = before_auto_build_hooks()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&workspace.identity())
                {
                    hook();
                }

                let build = runtime.spawn_background_build(
                    &workspace,
                    operation_lease,
                    opts,
                    limits,
                    pre_build_fp,
                )?;
                // The exclusive guard drops here: readers go on while the build runs.
                Ok(BuildStart::Running(build))
            })
            .await
            .map_err(|error| anyhow::anyhow!("ensure_graph_ready task join error: {error}"))?
    }

    fn graph_publication_pending(&self, workspace: &Path) -> bool {
        self.admit_workspace(workspace)
            .and_then(|workspace| self.workspace_graph_store(&workspace))
            .and_then(|store| publication_pending(&store))
            .unwrap_or(true)
    }

    /// True when a persisted `CURRENT` snapshot exists for `workspace` and its manifest fingerprint
    /// disagrees with current disk (matching `ReadinessEvidence` / `observe`).
    ///
    /// Checks the caller's admitted path first (matching snapshots persisted under that exact
    /// lexical root) and falls back to the canonical path when they differ (matching snapshots
    /// persisted under canonical paths when queried via lexical aliases like `/ws/./src/..`).
    fn snapshot_is_stale(&self, workspace: &Path, canonical: &Path) -> bool {
        let matches_current = |path: &Path| -> Option<bool> {
            let admitted = self.admit_workspace(path).ok()?;
            let store = self.workspace_graph_store(&admitted).ok()?;
            let snapshot = self.open_current_snapshot(&store).ok()??;
            let fingerprint_fresh = rmc_graph_store::compute_fingerprint_for_manifest(
                snapshot.workspace(),
                snapshot.manifest(),
            )
            .is_ok_and(|current| current == snapshot.fingerprint());
            let inputs_fresh = matches!(
                self.build_input_policy().evaluate_snapshot_input_state(
                    snapshot.workspace(),
                    self.artifact_root().admitted_label(),
                    snapshot.manifest(),
                ),
                rmc_runtime_context::SnapshotInputState::Current
            );
            Some(fingerprint_fresh && inputs_fresh)
        };
        let Some(fresh_as_given) = matches_current(workspace) else {
            return false;
        };
        if fresh_as_given {
            return false;
        }
        if canonical != workspace && matches_current(canonical) == Some(true) {
            return false;
        }
        true
    }

    pub fn admit_workspace(&self, path: &Path) -> anyhow::Result<WorkspaceFs> {
        Ok(WorkspaceRoot::open(path)?.handle())
    }

    fn recovery_state(&self, workspace: &Path) -> WorkspaceRecovery {
        let Ok(workspace) = self.admit_workspace(workspace) else {
            return WorkspaceRecovery::NotAttempted;
        };
        self.workspace_recovery
            .lock()
            .expect("workspace recovery mutex poisoned")
            .get(&workspace.identity())
            .cloned()
            .unwrap_or(WorkspaceRecovery::NotAttempted)
    }

    #[cfg(feature = "rust-edit")]
    pub(super) fn reconcile_workspace(
        &self,
        workspace: &WorkspaceFs,
        label: &Path,
        lease: &rmc_graph_store::WorkspaceEditLease,
    ) -> Result<bool, String> {
        let identity = workspace.identity();
        match rmc_edit_driver::recover_with_lease(workspace, &self.artifact_root, lease) {
            Ok(recovered) => {
                if recovered {
                    self.edit_sessions.clear_workspace_root(workspace);
                    self.edit_sessions.mark_pending_root(workspace, label);
                    self.search_cache.invalidate_workspace_root(workspace);
                }
                let mut states = self
                    .workspace_recovery
                    .lock()
                    .expect("workspace recovery mutex poisoned");
                states.insert(
                    identity,
                    if recovered {
                        WorkspaceRecovery::Recovered
                    } else {
                        WorkspaceRecovery::Clean
                    },
                );
                Ok(recovered)
            }
            Err(error) => {
                self.edit_sessions.clear_workspace_root(workspace);
                self.edit_sessions.mark_pending_root(workspace, label);
                self.search_cache.invalidate_workspace_root(workspace);
                let detail = error.to_string();
                let mut states = self
                    .workspace_recovery
                    .lock()
                    .expect("workspace recovery mutex poisoned");
                states.insert(
                    identity,
                    WorkspaceRecovery::Failed {
                        detail: detail.clone(),
                    },
                );
                Err(detail)
            }
        }
    }

    pub fn sync_manager(&self) -> Option<&Arc<SyncManager>> {
        self.sync_manager.as_ref()
    }

    pub fn background_sync_manager(&self) -> Option<&Arc<SyncManager>> {
        if self.background_sync_enabled() {
            self.sync_manager.as_ref()
        } else {
            None
        }
    }

    pub fn workspace_locks(&self) -> &WorkspaceLockRegistry {
        &self.workspace_locks
    }

    pub fn edit_sessions(&self) -> &EditSessionRegistry {
        &self.edit_sessions
    }

    /// Pending/interrupted freshness for `workspace`.
    pub fn read_freshness(&self, workspace: &Path) -> ReadFreshness {
        if self.graph_publication_pending(workspace) {
            ReadFreshness::PendingOrInterrupted
        } else {
            self.edit_sessions.read_freshness(workspace)
        }
    }

    /// Observe pending/interrupted freshness under `guard` (zero Edit RAM or external-edit hooks).
    pub fn observe_session(&self, guard: &WorkspaceLockGuard) -> crate::readiness::SessionEvidence {
        if !self.workspace_locks.owns(guard) {
            return crate::readiness::SessionEvidence::given(ReadFreshness::PendingOrInterrupted);
        }
        let workspace = guard.workspace_root();
        let publication_pending = self
            .workspace_graph_store(workspace)
            .and_then(|store| publication_pending(&store))
            .unwrap_or(true);
        let freshness = if publication_pending {
            ReadFreshness::PendingOrInterrupted
        } else {
            self.edit_sessions.read_freshness_under(guard)
        };
        crate::readiness::SessionEvidence::given(freshness)
    }

    /// Out-of-band ("external") edit state for `workspace` (used by `runtime_status`).
    pub fn external_edit_state(&self, workspace: &Path) -> ExternalEditState {
        self.edit_sessions.external_edit_state(workspace)
    }

    /// Notify the coordinator that a fresh `CURRENT` snapshot was just published for `workspace`
    /// under an exclusive guard, clearing pending flags and external baselines.
    pub fn notify_snapshot_republished(
        &self,
        guard: &WorkspaceLockGuard,
    ) -> Result<(), WorkspaceLockError> {
        self.notify_snapshot_republished_root(guard.workspace_root(), guard)
    }

    /// Typed form: `guard` must hold the admitted `workspace` exclusively.
    pub fn notify_snapshot_republished_root(
        &self,
        workspace: &WorkspaceFs,
        guard: &WorkspaceLockGuard,
    ) -> Result<(), WorkspaceLockError> {
        if !self.workspace_locks.owns(guard) {
            return Err(WorkspaceLockError::WrongRegistry);
        }
        guard.ensure_exclusive(workspace)?;
        self.edit_sessions.clear_workspace_root(workspace);
        Ok(())
    }

    pub fn search_cache(&self) -> &SearchRuntimeCache {
        &self.search_cache
    }

    pub fn background_sync_enabled(&self) -> bool {
        self.background_sync_enabled.load(Ordering::SeqCst)
    }

    pub fn background_sync_running(&self) -> bool {
        self.background_sync_running.load(Ordering::SeqCst)
    }

    /// Per-workspace freshness status surfaced by `workspace(action="status")` when `workspace` is named.
    ///
    /// Admits `workspace` before canonicalizing lexical spellings (`/ws/./src/..`, trailing slashes)
    /// so symlink roots are never silently followed while valid aliases resolve to one canonical path.
    /// Reconciles `read_freshness` with the persisted snapshot fingerprint so a stale snapshot never
    /// reports `Fresh` (pending edits remain tracked separately in `has_pending_edits`).
    pub fn workspace_freshness(&self, workspace: &Path) -> WorkspaceFreshnessStatus {
        let canonical = if self.admit_workspace(workspace).is_ok() {
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
        } else {
            workspace.to_path_buf()
        };
        let snapshot_stale = self.snapshot_is_stale(workspace, &canonical);
        self.workspace_freshness_with_snapshot_state(&canonical, snapshot_stale)
    }

    /// Build [`WorkspaceFreshnessStatus`] using a caller-observed snapshot staleness verdict (e.g.
    /// from the same [`crate::readiness::ReadinessEvidence`] observed under a shared lock guard).
    pub fn workspace_freshness_with_snapshot_state(
        &self,
        workspace: &Path,
        snapshot_stale: bool,
    ) -> WorkspaceFreshnessStatus {
        let canonical = if self.admit_workspace(workspace).is_ok() {
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
        } else {
            workspace.to_path_buf()
        };
        let workspace = canonical.as_path();
        let publication_pending = self.graph_publication_pending(workspace);
        let has_pending_edits = self.edit_sessions.has_pending_edits(workspace);
        let read_freshness = if publication_pending || has_pending_edits {
            ReadFreshness::PendingOrInterrupted
        } else if snapshot_stale {
            ReadFreshness::Stale
        } else {
            self.edit_sessions.read_freshness(workspace)
        };
        let external = self.edit_sessions.external_edit_state(workspace);
        WorkspaceFreshnessStatus {
            workspace: canonical.display().to_string(),
            has_pending_edits,
            publication_pending,
            read_freshness,
            read_caveat: read_freshness.caveat().map(str::to_string),
            externally_dirty: external.externally_dirty,
            external_edit_epoch: external.external_edit_epoch,
            externally_dirty_files: external.status_files(),
            externally_dirty_file_count: external.total_changed_files(),
            externally_dirty_files_cap: external.status_files_cap(),
            externally_dirty_files_truncated: external.status_files_truncated(),
            external_edit_remediation: external.remediation(),
            recovery: self.recovery_state(workspace),
            background_build: self
                .admit_workspace(workspace)
                .ok()
                .and_then(|admitted| self.background_build_status(&admitted)),
        }
    }

    /// Load `workspace`'s enforcement policy and project the "what WOULD be enforced" report.
    pub fn enforcement_report(&self, workspace: &Path) -> anyhow::Result<EnforcementReport> {
        let workspace = self.admit_workspace(workspace)?;
        let config = load_enforcement_config(&workspace)?;
        Ok(EnforcementReport::from_config(&config))
    }

    pub async fn status(&self) -> RuntimeStatus {
        let sync = match &self.sync_manager {
            Some(sync_manager) => RuntimeSyncStatus::from_sync_manager(sync_manager.status().await),
            None => RuntimeSyncStatus::disabled(),
        };
        let pending_paths = self.edit_sessions.pending_workspaces();
        let pending: Vec<PendingWorkspaceFreshness> = pending_paths
            .iter()
            .map(|path| PendingWorkspaceFreshness {
                workspace: path.display().to_string(),
                freshness: self.edit_sessions.read_freshness(path),
            })
            .collect();
        let pending_workspaces: Vec<String> = pending_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        RuntimeStatus {
            sync,
            search_cache: self.search_cache.status(),
            edit_sessions: EditSessionsStatus {
                pending_count: pending_workspaces.len(),
                pending_workspaces,
                pending,
            },
            background_sync: BackgroundSyncStatus {
                enabled: self.background_sync_enabled(),
                running: self.background_sync_running(),
                detail: (!self.background_sync_enabled())
                    .then(crate::defaults::background_sync_disabled_detail),
            },
            process: current_process_status(),
        }
    }

    /// Clear runtime state. A named workspace that does not admit as an existing non-symlink
    /// directory is an error (nothing is cleared).
    pub async fn clear(&self, request: RuntimeClearRequest) -> anyhow::Result<RuntimeClearReport> {
        let runtime = self.clone();
        if let Some(workspace) = request.workspace {
            let workspace_lock = self
                .workspace_locks
                .lock_exclusive(&workspace)
                .await
                .with_context(|| format!("cannot admit workspace {}", workspace.display()))?;
            workspace_lock
                .run_owned(move |guard| async move {
                    runtime
                        .clear_locked(
                            request.scope,
                            Some((guard.workspace_root(), guard.workspace())),
                        )
                        .await
                })
                .await
                .context("runtime-owned clear task panicked")
        } else {
            if request.scope == RuntimeClearScope::All {
                // Break global cancellation inversion: signal running background
                // builds and immediately evict queued ones BEFORE waiting on
                // `lock_all()`, so a build occupying the lane cannot hold up an
                // exclusive lock holder (e.g. `prepare`) that `lock_all()` waits on.
                self.cancel_all_background_builds_now();
            }
            let workspace_lock = self.workspace_locks.lock_all().await;
            tokio::spawn(async move {
                let _workspace_lock = workspace_lock;
                runtime.clear_locked(request.scope, None).await
            })
            .await
            .context("runtime-owned clear task panicked")
        }
    }

    async fn clear_locked(
        &self,
        scope: RuntimeClearScope,
        workspace: Option<(&WorkspaceFs, &Path)>,
    ) -> RuntimeClearReport {
        let mut report = RuntimeClearReport {
            scope,
            workspace: workspace.map(|(_, label)| label.display().to_string()),
            search_cache_entries_cleared: 0,
            sync_directories_untracked: 0,
            edit_sessions_cleared: 0,
            build_options_cleared: 0,
            recovery_states_cleared: 0,
        };

        match (scope, workspace) {
            (RuntimeClearScope::All, Some((workspace, _)))
            | (RuntimeClearScope::Workspace, Some((workspace, _))) => {
                // On-point slice 2: a reset stops the background build of the workspace too.
                self.cancel_background_build(workspace, CLEAR_BUILD_JOIN_TIMEOUT)
                    .await;
                let identity = workspace.identity();
                self.snapshot_cache
                    .evict_workspace(self.artifact_root.identity(), identity);
                report.search_cache_entries_cleared =
                    self.search_cache.invalidate_workspace_root(workspace);
                report.sync_directories_untracked = self.untrack_workspace(workspace).await;
                report.edit_sessions_cleared =
                    usize::from(self.edit_sessions.clear_workspace_root(workspace));
                report.build_options_cleared = usize::from(
                    self.workspace_build_options
                        .lock()
                        .expect("workspace build options mutex poisoned")
                        .remove(&identity)
                        .is_some(),
                );
                report.recovery_states_cleared = usize::from(
                    self.workspace_recovery
                        .lock()
                        .expect("workspace recovery mutex poisoned")
                        .remove(&identity)
                        .is_some(),
                );
                self.auto_build_failures
                    .lock()
                    .expect("auto-build failures mutex poisoned")
                    .remove(&identity);
            }
            (RuntimeClearScope::All, None) => {
                self.shutdown_background_builds(CLEAR_BUILD_JOIN_TIMEOUT)
                    .await;
                self.snapshot_cache.evict_all();
                report.search_cache_entries_cleared = self.search_cache.invalidate_all();
                report.sync_directories_untracked = self.untrack_all().await;
                report.edit_sessions_cleared = self.edit_sessions.clear_all();
                let mut build_options = self
                    .workspace_build_options
                    .lock()
                    .expect("workspace build options mutex poisoned");
                report.build_options_cleared = build_options.len();
                build_options.clear();
                let mut recovery = self
                    .workspace_recovery
                    .lock()
                    .expect("workspace recovery mutex poisoned");
                report.recovery_states_cleared = recovery.len();
                recovery.clear();
                self.auto_build_failures
                    .lock()
                    .expect("auto-build failures mutex poisoned")
                    .clear();
            }
            (RuntimeClearScope::Workspace, None) => {}
            (RuntimeClearScope::SearchCacheOnly, Some((workspace, _))) => {
                report.search_cache_entries_cleared =
                    self.search_cache.invalidate_workspace_root(workspace);
            }
            (RuntimeClearScope::SearchCacheOnly, None) => {
                report.search_cache_entries_cleared = self.search_cache.invalidate_all();
            }
            (RuntimeClearScope::SyncTrackingOnly, Some((workspace, _))) => {
                report.sync_directories_untracked = self.untrack_workspace(workspace).await;
            }
            (RuntimeClearScope::SyncTrackingOnly, None) => {
                report.sync_directories_untracked = self.untrack_all().await;
            }
        }

        if matches!(
            (scope, workspace),
            (RuntimeClearScope::All, _) | (RuntimeClearScope::Workspace, Some(_))
        ) {
            let _ = tokio::task::spawn_blocking(super::reclaim_allocator_memory).await;
        }

        report
    }

    async fn untrack_workspace(&self, workspace: &WorkspaceFs) -> usize {
        match &self.sync_manager {
            Some(sync_manager) if sync_manager.untrack_workspace_root(workspace).await => 1,
            _ => 0,
        }
    }

    async fn untrack_all(&self) -> usize {
        match &self.sync_manager {
            Some(sync_manager) => sync_manager.untrack_all_directories().await,
            None => 0,
        }
    }
}

#[cfg(test)]
#[path = "../tests/state_coordination_tests.rs"]
mod tests;
