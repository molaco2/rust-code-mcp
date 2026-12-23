//! Stateless per-call checks, delete discovery, and content-addressed token minting.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Context;

use rmc_edit_driver::{
    BodyPreflightPolicy, EditError, EditProof, EditSessionError, EditVerb, GuardedEdit,
};
use rmc_graph_store::WorkspaceGraphStore;
use rmc_workspace_fs::WorkspaceFs;

use super::{RuntimeState, ensure_snapshot_current, external_drift_paths, rebuild_snapshot};
use crate::edit_plan::{
    CheckedEdit, GateVerdict, PlanToken, SimulatedEdit, annotate_with_allowlist, compute_plan_hash,
    diff_summary, plan_base_hashes, plan_write_target_hashes, quality_delta_report,
    reviewable_diff,
};
use crate::edit_sessions::{
    open_session_for_check_options, open_session_for_discovery_options,
    open_session_with_rebuild_options,
};
use crate::{EditSessionRegistry, load_enforcement_config};

impl RuntimeState {
    /// `simulate`: compute the projected effects + dry-gate verdict + diff preview for `op` and
    /// mint a stateless content-addressed [`PlanToken`] — without applying, without retaining an
    /// idle `EditSession`, and without retaining an idle OS writer lease after return.
    pub async fn simulate_edit(
        &self,
        workspace: &Path,
        op: &EditVerb,
    ) -> anyhow::Result<SimulatedEdit> {
        self.simulate_edit_page(workspace, op, 0, 20).await
    }

    /// Paginated form of [`Self::simulate_edit`].
    pub async fn simulate_edit_page(
        &self,
        workspace: &Path,
        op: &EditVerb,
        hunk_cursor: usize,
        hunk_limit: usize,
    ) -> anyhow::Result<SimulatedEdit> {
        let workspace_fs = self.admit_workspace(workspace)?;
        let graph_store = self.workspace_graph_store(&workspace_fs)?;
        let workspace_lock = self
            .workspace_locks
            .lock_exclusive_root(&workspace_fs, workspace)
            .await;

        let registry = self.edit_sessions.clone();
        let workspace_fs = workspace_fs.clone();
        let artifact_root = self.artifact_root.clone();
        let op = op.clone();
        let runtime = self.clone();

        workspace_lock
            .run_blocking(move |workspace_lock| -> anyhow::Result<SimulatedEdit> {
                let operation_lease = registry.lease_under(workspace_lock, &artifact_root)?;
                let operation = GuardedEdit::new(&workspace_fs, &artifact_root, &operation_lease)
                    .map_err(recovery_guidance)?;
                let build_options =
                    runtime.build_options_for_with_lease(&workspace_fs, &operation_lease)?;
                load_enforcement_config(&workspace_fs)?;

                // Capture uncapped tracked-file drift BEFORE revalidating `CURRENT` so:
                // 1) simulating an edit that touches a drifted tracked file still refuses with
                //    `ExternalDrift` without silently adopting the external edit;
                // 2) simulating an edit to an unrelated file can rebuild and succeed while
                //    preserving the tracked drift baseline and epoch accounting.
                let drifted_before = registry.drifted_baseline_paths(&workspace_fs);
                let mut build_options = build_options;
                let mut rebuilt =
                    match ensure_snapshot_current(&workspace_fs, &graph_store, &build_options) {
                        Ok(rebuilt) => rebuilt,
                        Err(error) => match runtime.refresh_after_inputs_changed_with_lease(
                            &workspace_fs,
                            &operation_lease,
                            &build_options,
                            &error,
                        ) {
                            Some(Ok(refreshed)) => {
                                build_options = refreshed;
                                ensure_snapshot_current(
                                    &workspace_fs,
                                    &graph_store,
                                    &build_options,
                                )?
                            }
                            Some(Err(setup)) => return Err(anyhow::Error::new(setup)),
                            None => return Err(error),
                        },
                    };
                if !drifted_before.is_empty() {
                    registry.record_observed_external_drift(&workspace_fs, &drifted_before);
                }

                let mut session = open_session_with_rebuild_options(
                    &workspace_fs,
                    &graph_store,
                    &build_options,
                    |root| {
                        rebuild_snapshot(root, &graph_store, &build_options)?;
                        rebuilt = true;
                        Ok(())
                    },
                )?;
                if rebuilt {
                    // A freshly published CURRENT reflects current disk: unblock reads without
                    // erasing tracked external-drift baselines.
                    registry.clear_pending_root(&workspace_fs);
                }
                match operation.plan(&mut session, &op, BodyPreflightPolicy::default()) {
                    Ok(plan) => finish_simulate_plan(
                        plan,
                        &registry,
                        &workspace_fs,
                        &drifted_before,
                        hunk_cursor,
                        hunk_limit,
                    ),
                    Err(error) => {
                        if let Some(paths) = error
                            .downcast_ref::<EditError>()
                            .and_then(external_drift_paths)
                        {
                            registry.record_observed_external_drift(&workspace_fs, &paths);
                        }
                        Err(error)
                    }
                }
            })
            .await
            .context("edit simulate task panicked")?
            .1
    }

    /// Discover, read-only, the bounded delete cascade of `target` on a fresh per-call read-only
    /// `EditSession` (`--locked --offline` toolchain probe). Never builds, publishes, or writes
    /// `Cargo.lock`, and releases its lease immediately on exit.
    pub async fn discover_delete_cascade(
        &self,
        workspace: &Path,
        target: &rmc_edit_driver::VerbTarget,
        limits: rmc_edit_driver::DeleteCascadeLimits,
    ) -> anyhow::Result<rmc_edit_driver::DeleteCascadeProposal> {
        let workspace_fs = self.admit_workspace(workspace)?;
        let graph_store = self.workspace_graph_store(&workspace_fs)?;
        let workspace_lock = self
            .workspace_locks
            .lock_exclusive_root(&workspace_fs, workspace)
            .await;
        let registry = self.edit_sessions.clone();
        let artifact_root = self.artifact_root.clone();
        let target = target.clone();
        let runtime = self.clone();

        workspace_lock
            .run_blocking(
                move |workspace_lock| -> anyhow::Result<rmc_edit_driver::DeleteCascadeProposal> {
                    let operation_lease = registry.lease_under(workspace_lock, &artifact_root)?;
                    let _operation =
                        GuardedEdit::new(&workspace_fs, &artifact_root, &operation_lease)
                            .map_err(recovery_guidance)?;
                    let build_options = read_only_build_options_or_plan_drift(
                        &runtime,
                        &workspace_fs,
                        &graph_store,
                    )?;
                    build_options.require_input_choice(&workspace_fs)?;
                    crate::edit_sessions::ensure_session_options_for_current(
                        &graph_store,
                        &build_options,
                    )?;
                    ensure_current_snapshot_fresh(&runtime, &workspace_fs, &graph_store)?;
                    let mut session = open_session_for_discovery_options(
                        &workspace_fs,
                        &graph_store,
                        &build_options,
                    )?;
                    Ok(rmc_edit_driver::discover_delete_cascade(
                        &mut session,
                        &target,
                        limits,
                    )?)
                },
            )
            .await
            .context("delete cascade discovery task panicked")?
            .1
    }

    /// Acquire the per-call writer lease and verify no unrecovered `.rmc-journal` transaction
    /// exists for `workspace`. Releases the lease immediately on exit without building or writing
    /// source files.
    ///
    /// Returns `WorkspaceSessionBusy` when a live writer holds the lease (even if a transient
    /// journal is on disk), or `WorkspaceRecoveryRequired` when a staged journal requires explicit
    /// `act(action="recover")` — independent of snapshot freshness.
    pub async fn check_edit_lease_and_journal(&self, workspace: &Path) -> anyhow::Result<()> {
        let workspace_fs = self.admit_workspace(workspace)?;
        let workspace_lock = self
            .workspace_locks
            .lock_exclusive_root(&workspace_fs, workspace)
            .await;
        let registry = self.edit_sessions.clone();
        let artifact_root = self.artifact_root.clone();
        workspace_lock
            .run_blocking(move |workspace_lock| -> anyhow::Result<()> {
                let operation_lease = registry.lease_under(workspace_lock, &artifact_root)?;
                let _operation = GuardedEdit::new(&workspace_fs, &artifact_root, &operation_lease)
                    .map_err(recovery_guidance)?;
                Ok(())
            })
            .await
            .context("edit lease/journal preflight task panicked")?
            .1
    }

    /// `check`: a dry gate + diff preview for `op`. Never writes, never rebuilds, never mints a
    /// token, and releases its per-call lease and `EditSession` immediately on exit.
    pub async fn check_edit(&self, workspace: &Path, op: &EditVerb) -> anyhow::Result<CheckedEdit> {
        self.check_edit_page(workspace, op, 0, 20).await
    }

    /// Paginated form of [`Self::check_edit`].
    pub async fn check_edit_page(
        &self,
        workspace: &Path,
        op: &EditVerb,
        hunk_cursor: usize,
        hunk_limit: usize,
    ) -> anyhow::Result<CheckedEdit> {
        let workspace_fs = self.admit_workspace(workspace)?;
        let graph_store = self.workspace_graph_store(&workspace_fs)?;
        let workspace_lock = self
            .workspace_locks
            .lock_exclusive_root(&workspace_fs, workspace)
            .await;

        let registry = self.edit_sessions.clone();
        let workspace_fs = workspace_fs.clone();
        let artifact_root = self.artifact_root.clone();
        let op = op.clone();
        let runtime = self.clone();

        workspace_lock
            .run_blocking(move |workspace_lock| -> anyhow::Result<CheckedEdit> {
                let operation_lease = registry.lease_under(workspace_lock, &artifact_root)?;
                #[cfg(test)]
                before_check_plan_hook::run(&workspace_fs);
                let operation = GuardedEdit::new(&workspace_fs, &artifact_root, &operation_lease)
                    .map_err(recovery_guidance)?;
                let build_options =
                    read_only_build_options_or_plan_drift(&runtime, &workspace_fs, &graph_store)?;
                crate::edit_sessions::ensure_session_options_for_current(
                    &graph_store,
                    &build_options,
                )?;
                ensure_current_snapshot_fresh(&runtime, &workspace_fs, &graph_store)?;
                let mut session =
                    open_session_for_check_options(&workspace_fs, &graph_store, &build_options)?;
                load_enforcement_config(&workspace_fs)?;

                let plan = operation.plan(&mut session, &op, BodyPreflightPolicy::default())?;
                let effects = plan.effects();
                let mut gate = match plan.gate() {
                    Ok(()) => GateVerdict::Pass,
                    Err(EditError::GateRefused { reasons }) => GateVerdict::refused(&reasons),
                    Err(e) => return Err(e.into()),
                };
                annotate_gate_with_workspace_allowlist(&workspace_fs, &mut gate)?;

                Ok(CheckedEdit {
                    gate,
                    diff_summary: diff_summary(effects),
                    diff: reviewable_diff(&workspace_fs, effects, hunk_cursor, hunk_limit)?,
                    quality: quality_delta_report(effects),
                })
            })
            .await
            .context("edit check task panicked")?
            .1
    }
}

fn annotate_gate_with_workspace_allowlist(
    workspace: &WorkspaceFs,
    gate: &mut GateVerdict,
) -> anyhow::Result<()> {
    if !matches!(gate, GateVerdict::Refused { .. }) {
        return Ok(());
    }
    let config = load_enforcement_config(workspace)?;
    annotate_with_allowlist(gate, &config.allowlist);
    Ok(())
}

fn recovery_guidance(error: anyhow::Error) -> anyhow::Error {
    if error
        .downcast_ref::<super::WorkspaceRecoveryRequired>()
        .is_some()
    {
        error.context("Run act(action=\"recover\") for this workspace, then workspace(action=\"prepare\") and repeat simulate; no edit was applied")
    } else {
        error
    }
}

fn read_only_build_options_or_plan_drift(
    runtime: &RuntimeState,
    workspace_fs: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
) -> anyhow::Result<rmc_graph_build::BuildOptions> {
    match runtime.build_options_for_read_only(workspace_fs) {
        Ok(options) => Ok(options),
        Err(setup) => {
            if let Err(err) = ensure_current_snapshot_fresh(runtime, workspace_fs, graph_store)
                && matches!(
                    err.downcast_ref::<EditSessionError>(),
                    Some(EditSessionError::StaleSnapshot(_))
                )
            {
                return Err(err);
            }
            Err(setup.into())
        }
    }
}

fn ensure_current_snapshot_fresh(
    runtime: &RuntimeState,
    workspace_fs: &WorkspaceFs,
    graph_store: &WorkspaceGraphStore,
) -> anyhow::Result<()> {
    let label = workspace_fs.admitted_label().to_path_buf();
    let current = rmc_graph_store::open_current(graph_store)
        .map_err(|error| EditSessionError::SnapshotOpen {
            path: label.clone(),
            reason: error.to_string(),
        })?
        .ok_or_else(|| EditSessionError::SnapshotMissing(label.clone()))?;
    let fresh = rmc_graph_store::compute_fingerprint_for_manifest(workspace_fs, current.manifest())
        .is_ok_and(|fingerprint| fingerprint == current.fingerprint());
    if !fresh {
        return Err(EditSessionError::StaleSnapshot(label).into());
    }
    match runtime.build_input_policy().evaluate_snapshot_input_state(
        workspace_fs,
        runtime.artifact_root().admitted_label(),
        current.manifest(),
    ) {
        rmc_runtime_context::SnapshotInputState::Current => Ok(()),
        rmc_runtime_context::SnapshotInputState::Recaptured { expected_path } => {
            Err(rmc_graph_build::InputsChanged::InputFileRecaptured {
                path: expected_path,
            }
            .into())
        }
        rmc_runtime_context::SnapshotInputState::PlanDrift { .. } => {
            Err(EditSessionError::StaleSnapshot(label).into())
        }
        rmc_runtime_context::SnapshotInputState::NeedsSetup(setup) => Err(setup.into()),
    }
}

fn finish_simulate_plan(
    plan: rmc_edit_driver::PlannedEdit<'_>,
    registry: &EditSessionRegistry,
    workspace_fs: &WorkspaceFs,
    drifted_before: &BTreeSet<String>,
    hunk_cursor: usize,
    hunk_limit: usize,
) -> anyhow::Result<SimulatedEdit> {
    let effects = plan.effects();
    let mut gate = match plan.gate() {
        Ok(()) => GateVerdict::Pass,
        Err(EditError::GateRefused { reasons }) => GateVerdict::refused(&reasons),
        Err(e) => return Err(e.into()),
    };
    annotate_gate_with_workspace_allowlist(workspace_fs, &mut gate)?;

    let base_hashes = match plan_base_hashes(plan.workspace(), effects) {
        Ok(base_hashes) => base_hashes,
        Err(error) => {
            if let Some(paths) = error
                .downcast_ref::<EditError>()
                .and_then(external_drift_paths)
            {
                registry.record_observed_external_drift(workspace_fs, &paths);
            }
            return Err(error);
        }
    };
    if let Some(drifted) = base_hashes
        .keys()
        .find(|path| drifted_before.contains(*path))
    {
        return Err(EditError::SessionApply {
            source: EditSessionError::ExternalDrift(PathBuf::from(drifted)),
        }
        .into());
    }
    let proof_digest = effects.proof().map(EditProof::content_digest);
    let graph_id = plan.session().snapshot().graph_id().to_string();
    let plan_hash = compute_plan_hash(effects, &base_hashes)?;

    registry.record_read_set_root(
        workspace_fs,
        &plan_write_target_hashes(&base_hashes, effects),
    );

    let quality = quality_delta_report(effects);
    let summary = diff_summary(effects);
    let diff = reviewable_diff(workspace_fs, effects, hunk_cursor, hunk_limit)?;
    let original_content_hashes = base_hashes.clone();
    Ok(SimulatedEdit {
        effects: plan.into_effects(),
        original_content_hashes,
        gate,
        diff_summary: summary,
        diff,
        token: PlanToken {
            graph_id,
            base_hashes,
            plan_hash,
            proof_digest,
        },
        quality,
    })
}

#[cfg(test)]
mod before_check_plan_hook {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use rmc_workspace_fs::{RootIdentity, WorkspaceFs};

    type Callback = Box<dyn FnOnce(&WorkspaceFs) + Send>;

    fn hooks() -> &'static Mutex<HashMap<RootIdentity, Callback>> {
        static HOOKS: OnceLock<Mutex<HashMap<RootIdentity, Callback>>> = OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) struct Guard {
        identity: RootIdentity,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            hooks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.identity);
        }
    }

    pub(super) fn install(
        identity: RootIdentity,
        callback: impl FnOnce(&WorkspaceFs) + Send + 'static,
    ) -> Guard {
        hooks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(identity, Box::new(callback));
        Guard { identity }
    }

    pub(super) fn run(workspace: &WorkspaceFs) {
        let callback = hooks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&workspace.identity());
        if let Some(callback) = callback {
            callback(workspace);
        }
    }
}

#[cfg(test)]
#[path = "../tests/state_planning_tests.rs"]
mod tests;
