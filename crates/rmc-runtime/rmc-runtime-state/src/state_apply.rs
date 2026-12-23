//! Immediate and stateless token-checked edits, followed by graph and search refresh.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;

use rmc_edit_driver::{BodyPreflightPolicy, EditError, EditSessionError, EditVerb, GuardedEdit};
use rmc_graph_build::BuildOptions;
use rmc_workspace_fs::WorkspaceFs;

use super::{RuntimeState, ensure_snapshot_current, external_drift_paths, rebuild_snapshot};
use crate::edit_plan::{
    ActEdit, DomainFreshness, FreshnessReport, PlanToken, RefreshSetup, act_plan_base_hashes,
    compute_plan_hash, diff_summary, quality_delta_report, token_proof_drift, verify_token_on_disk,
};
use crate::edit_sessions::{open_session_for_discovery_options, open_session_with_rebuild_options};
use crate::search_refresh::{RefreshOutcome, refresh_bm25_or_invalidate};
use crate::{
    BuildInputPolicy, WorkspaceLockGuard, automatic_embedding_backend, load_enforcement_config,
};

impl RuntimeState {
    /// `act`: apply `op`, optionally guarded by a stateless content-addressed [`PlanToken`] from
    /// an earlier [`Self::simulate_edit`].
    ///
    /// - **No token** → immediate apply: refreshes `CURRENT` if stale, opens a fresh per-call
    ///   `EditSession`, applies under a per-call Frontend OS writer lease, and refreshes graph +
    ///   BM25 before releasing the lease.
    /// - **Token present (deferred act)** → verifies `{ graph_id, base_hashes }` directly on disk
    ///   **before** opening a session or rebuilding (`M-058`). Succeeds across server restarts when
    ///   `CURRENT` and tracked files are unchanged, and refuses on drift without publishing a graph.
    pub async fn act_edit(
        &self,
        workspace: &Path,
        op: &EditVerb,
        token: Option<PlanToken>,
    ) -> anyhow::Result<ActEdit> {
        let workspace_fs = self.admit_workspace(workspace)?;
        let workspace_lock = self
            .workspace_locks
            .lock_exclusive_root(&workspace_fs, workspace)
            .await;
        let runtime = self.clone();
        let workspace = workspace.to_path_buf();
        let op = op.clone();
        workspace_lock
            .run_owned(move |workspace_lock| async move {
                runtime
                    .act_edit_locked(workspace_lock, workspace_fs, workspace, op, token)
                    .await
            })
            .await
            .context("runtime-owned edit act task panicked")?
    }

    async fn act_edit_locked(
        &self,
        workspace_lock: WorkspaceLockGuard,
        workspace_fs: WorkspaceFs,
        workspace_label: PathBuf,
        op_value: EditVerb,
        token: Option<PlanToken>,
    ) -> anyhow::Result<ActEdit> {
        let workspace = workspace_label.as_path();
        let op = &op_value;

        // Per-call Frontend OS writer lease: held across recovery, commit, and refresh, then
        // dropped immediately on exit so idle MCP never blocks standalone `rust-edit` CLI.
        let operation_lease = self
            .edit_sessions
            .lease_under(&workspace_lock, &self.artifact_root)?;
        let recovered = match self.reconcile_workspace(&workspace_fs, workspace, &operation_lease) {
            Ok(recovered) => recovered,
            Err(detail) => {
                return Ok(ActEdit::Refused {
                    reason: format!("workspace recovery failed: {detail}"),
                });
            }
        };
        if recovered && token.is_some() {
            return Ok(ActEdit::Refused {
                reason: "workspace recovery changed transaction state; re-simulate".to_string(),
            });
        }
        let graph_store = self.workspace_graph_store(&workspace_fs)?;
        let immediate_build_options = if token.is_none() {
            let options = self
                .resolve_build_options_with_lease(&workspace_fs, &operation_lease)
                .await?;
            crate::edit_sessions::ensure_session_options_for_current(&graph_store, &options)?;
            Some(options)
        } else {
            None
        };

        let registry = self.edit_sessions.clone();
        let post_graph_store = graph_store.clone();
        let artifact_root = self.artifact_root.clone();
        let input_policy = Arc::clone(&self.build_input_policy);
        let apply_lease = Arc::clone(&operation_lease);
        let runtime = self.clone();
        let workspace = workspace.to_path_buf();
        let post_workspace_fs = workspace_fs.clone();
        let workspace_fs = workspace_fs.clone();
        let reindex_ws = workspace.clone();
        let op = op.clone();
        let (workspace_lock, act_result) = workspace_lock
            .run_blocking(
                move |_workspace_lock| -> anyhow::Result<(ActEdit, BTreeSet<String>)> {
                    #[cfg(test)]
                    before_act_body_hook::run(&workspace_fs);
                    match token {
                        None => {
                            let build_options = immediate_build_options
                                .expect("immediate act resolves build options upfront");
                            if ensure_snapshot_current(&workspace_fs, &graph_store, &build_options)?
                            {
                                registry.clear_workspace_root(&workspace_fs);
                            }
                            let mut session = open_session_with_rebuild_options(
                                &workspace_fs,
                                &graph_store,
                                &build_options,
                                |root| rebuild_snapshot(root, &graph_store, &build_options),
                            )?;
                            let outcome = match crate::edit_refresh::apply_edit_with_held_lease(
                                &mut session,
                                &artifact_root,
                                &op,
                                &build_options,
                                &apply_lease,
                                |_root| rebuild_snapshot(&workspace_fs, &graph_store, &build_options),
                            ) {
                                Ok(outcome) => outcome,
                                Err(error) => {
                                    if let Some(edit_error) = error.downcast_ref::<EditError>()
                                        && let Some(paths) = external_drift_paths(edit_error)
                                    {
                                        registry.record_observed_external_drift(&workspace_fs, &paths);
                                    }
                                    return Err(error);
                                }
                            };
                            if outcome.outcome.applied() {
                                registry.mark_pending_root(&workspace_fs, &workspace);
                            }
                            let touched: BTreeSet<String> = diff_summary(outcome.outcome.effects())
                                .files_touched
                                .into_iter()
                                .collect();
                            Ok((
                                ActEdit::Applied {
                                    applied: outcome.outcome.applied(),
                                    warnings: outcome.outcome.warnings().to_vec(),
                                    edit_seq: outcome.outcome.edit_seq(),
                                    recovered_prior_transaction: recovered
                                        || outcome.outcome.recovered_prior_transaction(),
                                    freshness: FreshnessReport::all_not_needed(),
                                    quality: quality_delta_report(outcome.outcome.effects()),
                                    refresh_setup: None,
                                },
                                touched,
                            ))
                        }
                        Some(token) => {
                            // M-058: verify token bounds, path confinement, `CURRENT` graph_id,
                            // and tracked disk hashes BEFORE opening any session or rebuilding.
                            match verify_token_on_disk(&workspace_fs, &graph_store, &token)? {
                                Ok(_) => {}
                                Err(drift) => {
                                    registry.record_observed_external_drift(
                                        &workspace_fs,
                                        &drift.drifted_paths,
                                    );
                                    return Ok((
                                        ActEdit::Refused {
                                            reason: drift.reason,
                                        },
                                        BTreeSet::new(),
                                    ));
                                }
                            }

                            let Some(manifest) = rmc_graph_store::current_manifest(&graph_store)?
                            else {
                                return Ok((
                                    ActEdit::Refused {
                                        reason: "no published hypergraph snapshot for this token; re-simulate".to_string(),
                                    },
                                    BTreeSet::new(),
                                ));
                            };
                            match input_policy.evaluate_snapshot_input_state(
                                &workspace_fs,
                                artifact_root.admitted_label(),
                                &manifest,
                            ) {
                                rmc_runtime_context::SnapshotInputState::Current => {}
                                rmc_runtime_context::SnapshotInputState::Recaptured {
                                    expected_path,
                                } => {
                                    return Err(
                                        rmc_graph_build::InputsChanged::InputFileRecaptured {
                                            path: expected_path,
                                        }
                                        .into(),
                                    );
                                }
                                rmc_runtime_context::SnapshotInputState::PlanDrift { reason } => {
                                    return Ok((
                                        ActEdit::Refused {
                                            reason: format!(
                                                "workspace plan drifted since simulate ({reason}); re-simulate"
                                            ),
                                        },
                                        BTreeSet::new(),
                                    ));
                                }
                                rmc_runtime_context::SnapshotInputState::NeedsSetup(setup) => {
                                    return Err(setup.into());
                                }
                            }
                            let build_options =
                                runtime.build_options_for_read_only(&workspace_fs)?;
                            crate::edit_sessions::ensure_session_options_for_current(
                                &graph_store,
                                &build_options,
                            )?;

                            // Legacy Cargo proof-dependent tokens probe `--locked --offline`
                            // before session open so a lock-changing manifest never rewrites
                            // `Cargo.lock` or fetches.
                            if token.proof_digest.is_some()
                                && manifest.planning_mode
                                    == rmc_graph_store::PlanningMode::LegacyCargo
                            {
                                let refusal = match rmc_graph_build::probe_toolchain_identity_with_options(
                                    &workspace_fs,
                                    &build_options,
                                ) {
                                    Ok(live) if live == manifest.toolchain_identity => None,
                                    Ok(_) => Some(
                                        "toolchain identity changed since the snapshot; re-simulate"
                                            .to_string(),
                                    ),
                                    Err(error) => {
                                        tracing::warn!(
                                            error = %format!("{error:#}"),
                                            "deferred act: live toolchain identity unavailable"
                                        );
                                        Some(
                                            "live toolchain identity unavailable; re-simulate"
                                                .to_string(),
                                        )
                                    }
                                };
                                if let Some(reason) = refusal {
                                    return Ok((ActEdit::Refused { reason }, BTreeSet::new()));
                                }
                            }

                            // Open a fresh per-call read-only EditSession (`--locked --offline` in
                            // LegacyCargo, zero rebuilds). A stale/missing snapshot or failed
                            // admission refuses cleanly without publishing a graph.
                            let mut session = match open_session_for_discovery_options(
                                &workspace_fs,
                                &graph_store,
                                &build_options,
                            ) {
                                Ok(session) if session.snapshot().graph_id() == token.graph_id => {
                                    session
                                }
                                Ok(_) => {
                                    return Ok((
                                        ActEdit::Refused {
                                            reason: "graph rebuilt since simulate; re-simulate"
                                                .to_string(),
                                        },
                                        BTreeSet::new(),
                                    ));
                                }
                                Err(error) => {
                                    if matches!(
                                        build_options.plan_source,
                                        rmc_graph_build::UnitPlanSource::Explicit(_)
                                    ) {
                                        return Ok((
                                            ActEdit::Refused {
                                                reason: format!(
                                                    "explicit input admission failed: {error:#}; re-simulate"
                                                ),
                                            },
                                            BTreeSet::new(),
                                        ));
                                    }
                                    match error.downcast_ref::<EditSessionError>() {
                                        Some(EditSessionError::SnapshotMissing(_)) => {
                                            return Ok((
                                                ActEdit::Refused {
                                                    reason: "no published hypergraph snapshot for this token; re-simulate".to_string(),
                                                },
                                                BTreeSet::new(),
                                            ));
                                        }
                                        Some(EditSessionError::StaleSnapshot(_)) => {
                                            return Ok((
                                                ActEdit::Refused {
                                                    reason: "refresh-needed (workspace snapshot is stale since simulate); re-simulate".to_string(),
                                                },
                                                BTreeSet::new(),
                                            ));
                                        }
                                        Some(EditSessionError::SnapshotOpen { .. }) => {
                                            tracing::warn!(
                                                error = %format!("{error:#}"),
                                                "deferred act: read-only session admission failed"
                                            );
                                            return Ok((
                                                ActEdit::Refused {
                                                    reason: "live toolchain identity unavailable; re-simulate".to_string(),
                                                },
                                                BTreeSet::new(),
                                            ));
                                        }
                                        _ => return Err(error),
                                    }
                                }
                            };

                            load_enforcement_config(session.workspace_fs())?;
                            let operation =
                                GuardedEdit::new(&workspace_fs, &artifact_root, &apply_lease)?;

                            let plan = match operation.plan(
                                &mut session,
                                &op,
                                BodyPreflightPolicy::default(),
                            ) {
                                Ok(plan) => plan,
                                Err(error) => {
                                    if let Some(EditError::RefreshNeeded { message, .. }) =
                                        error.downcast_ref::<EditError>()
                                    {
                                        return Ok((
                                            ActEdit::Refused {
                                                reason: format!(
                                                    "refresh-needed ({message}); re-simulate"
                                                ),
                                            },
                                            BTreeSet::new(),
                                        ));
                                    }
                                    if let Some(paths) = error
                                        .downcast_ref::<EditError>()
                                        .and_then(external_drift_paths)
                                    {
                                        registry.record_observed_external_drift(&workspace_fs, &paths);
                                    }
                                    return Err(error);
                                }
                            };
                            let effects = plan.effects();
                            if let Some(reason) = token_proof_drift(&token, effects) {
                                return Ok((
                                    ActEdit::Refused {
                                        reason: reason.to_string(),
                                    },
                                    BTreeSet::new(),
                                ));
                            }
                            let base_hashes = match act_plan_base_hashes(plan.workspace(), effects)? {
                                Ok(base_hashes) => base_hashes,
                                Err(stale) => {
                                    if let Some(paths) = external_drift_paths(&stale) {
                                        registry.record_observed_external_drift(&workspace_fs, &paths);
                                    }
                                    return Ok((
                                        ActEdit::Refused {
                                            reason: stale.to_string(),
                                        },
                                        BTreeSet::new(),
                                    ));
                                }
                            };
                            let cur_plan_hash = compute_plan_hash(effects, &base_hashes)?;
                            if token.plan_hash != cur_plan_hash {
                                return Ok((
                                    ActEdit::Refused {
                                        reason: "plan mismatch since simulate; re-simulate"
                                            .to_string(),
                                    },
                                    BTreeSet::new(),
                                ));
                            }

                            let touched: BTreeSet<String> =
                                diff_summary(effects).files_touched.into_iter().collect();
                            let outcome = match plan.commit() {
                                Ok(outcome) => outcome,
                                Err(failure) => {
                                    let error = failure.into_error();
                                    if let Some(paths) = error
                                        .downcast_ref::<EditError>()
                                        .and_then(external_drift_paths)
                                    {
                                        registry.record_observed_external_drift(&workspace_fs, &paths);
                                    }
                                    return Err(error);
                                }
                            };
                            if outcome.applied() {
                                registry.mark_pending_root(&workspace_fs, &workspace);
                            }
                            Ok((
                                ActEdit::Applied {
                                    applied: outcome.applied(),
                                    warnings: outcome.warnings().to_vec(),
                                    edit_seq: outcome.edit_seq(),
                                    recovered_prior_transaction: recovered
                                        || outcome.recovered_prior_transaction(),
                                    freshness: FreshnessReport::all_not_needed(),
                                    quality: quality_delta_report(outcome.effects()),
                                    refresh_setup: None,
                                },
                                touched,
                            ))
                        }
                    }
                },
            )
            .await
            .context("edit act task panicked")?;
        let (mut act, touched) = act_result?;

        let mut search_freshness = DomainFreshness::not_needed();
        let mut graph_freshness = DomainFreshness::not_needed();

        if let ActEdit::Applied {
            applied,
            warnings,
            refresh_setup,
            ..
        } = &mut act
            && *applied
        {
            graph_freshness = DomainFreshness::failed();
            let backend = automatic_embedding_backend();
            let paths =
                crate::project_paths::ProjectPaths::from_workspace(&post_workspace_fs, &backend);
            let rebuild_workspace_fs = post_workspace_fs.clone();
            let state = self.clone();
            let refresh_lease = Arc::clone(&operation_lease);
            match self
                .run_on_build_lane(move || -> anyhow::Result<BuildOptions> {
                    let admitted = state
                        .build_options_for_with_lease(&rebuild_workspace_fs, &refresh_lease)?;
                    crate::edit_sessions::ensure_runtime_options_for_current(
                        &post_graph_store,
                        &admitted,
                    )?;
                    #[cfg(feature = "process-test-support")]
                    let _process_guard =
                        crate::edit_sessions::deny_explicit_processes_for_test(&admitted);
                    #[cfg(test)]
                    super::graph_publish_probe::tick();
                    let input_policy =
                        if matches!(*state.build_input_policy, BuildInputPolicy::Fixed(_))
                            && admitted.input_file_witness.is_none()
                        {
                            rmc_edit_driver::RefreshInputPolicy::CallerSupplied
                        } else {
                            rmc_edit_driver::RefreshInputPolicy::PreserveTopology
                        };
                    let refreshed = rmc_edit_driver::refresh_with_lease_policy(
                        &rebuild_workspace_fs,
                        &state.artifact_root,
                        &post_graph_store,
                        &admitted,
                        &refresh_lease,
                        input_policy,
                        rmc_edit_driver::LegacyRefreshPolicy::HostSelected,
                    )?;
                    let rebuild_options = refreshed.options;
                    state
                        .workspace_build_options
                        .lock()
                        .expect("workspace build options mutex poisoned")
                        .insert(rebuild_workspace_fs.identity(), rebuild_options.clone());
                    Ok(rebuild_options)
                })
                .await
            {
                Ok(Ok(rebuild_options)) => {
                    self.set_build_options(&post_workspace_fs, rebuild_options);
                    graph_freshness = DomainFreshness::refreshed();
                    self.notify_snapshot_republished_root(&post_workspace_fs, &workspace_lock)?;
                }
                Ok(Err(error)) => match self.setup_of(&post_workspace_fs, &error) {
                    Some(setup) => *refresh_setup = Some(RefreshSetup::from(&setup)),
                    None => warnings.push(format!("graph full-refresh failed: {error}")),
                },
                Err(error) => warnings.push(format!("graph full-refresh task failed: {error}")),
            }
            let bm25_workspace = post_workspace_fs.clone();
            let bm25_artifact_root = self.artifact_root.clone();
            let bm25_tantivy_rel = paths.tantivy_rel.clone();
            let bm25_policy = Arc::clone(&self.build_input_policy);
            match workspace_lock
                .run_exclusive_blocking(async move {
                    refresh_bm25_or_invalidate(
                        bm25_workspace,
                        &bm25_artifact_root,
                        &bm25_tantivy_rel,
                        backend,
                        &bm25_policy,
                    )
                    .await
                })
                .await
            {
                Ok(refresh) => match refresh {
                    RefreshOutcome::Refreshed => {
                        search_freshness = DomainFreshness::refreshed();
                    }
                    RefreshOutcome::Invalidated(e) => {
                        search_freshness = DomainFreshness::failed();
                        tracing::warn!(
                            "post-edit BM25 reindex failed for {}; stale index removed: {e:#}",
                            reindex_ws.display()
                        );
                        warnings.push(format!(
                            "search index reindex failed; the stale index was invalidated and \
                             removed, so no stale results will be served — run \
                             workspace(action=\"prepare\", target=\"bm25\") to rebuild; reindex error: {e}"
                        ));
                    }
                    RefreshOutcome::InvalidationFailed(e) => {
                        search_freshness = DomainFreshness::failed();
                        tracing::warn!(
                            "post-edit BM25 reindex failed for {} and index invalidation failed; it \
                             may persist and serve pre-edit results: {e:#}",
                            reindex_ws.display()
                        );
                        warnings.push(format!(
                            "search index reindex failed AND could not be invalidated; the stale \
                             index may persist and could serve pre-edit results until you run \
                             workspace(action=\"prepare\", target=\"bm25\", force_rebuild=true) or resolve the cause — reindex error: {e}"
                        ));
                    }
                },
                Err(error) => {
                    search_freshness = DomainFreshness::failed();
                    tracing::warn!(
                        "post-edit BM25 reindex task failed for {}: {error:#}",
                        reindex_ws.display()
                    );
                    warnings.push(format!("search index reindex task failed: {error}"));
                }
            }
        }

        if let ActEdit::Applied {
            applied: true,
            warnings,
            ..
        } = &mut act
        {
            #[cfg(test)]
            before_refresh_read_set_hook::run(&post_workspace_fs);
            if let Err(error) = self
                .edit_sessions
                .refresh_read_set(&post_workspace_fs, &touched)
            {
                tracing::warn!(
                    "post-edit read-set baseline refresh failed for {}: {error:#}",
                    reindex_ws.display()
                );
                warnings.push(format!(
                    "post-edit read-set baseline refresh failed (the edit is already committed on disk): {error}"
                ));
            }
        }

        act.set_freshness(FreshnessReport {
            graph: graph_freshness,
            search: search_freshness,
        });
        drop(workspace_lock);
        drop(operation_lease);
        Ok(act)
    }
}

#[cfg(test)]
mod before_act_body_hook {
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
mod before_refresh_read_set_hook {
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
#[path = "../tests/state_apply_tests.rs"]
mod tests;
