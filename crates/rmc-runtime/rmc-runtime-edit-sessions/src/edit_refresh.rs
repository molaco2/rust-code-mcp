#[cfg(feature = "rust-edit")]
use std::path::Path;

#[cfg(feature = "rust-edit")]
use anyhow::Context;
use rmc_config::config::EnforcementConfig;
#[cfg(feature = "rust-edit")]
use rmc_edit_driver::{
    BodyPreflightPolicy, EditError, EditOutcome, EditSession, EditVerb, GuardedEdit, SourceState,
    WorkspaceEditLease,
};
#[cfg(feature = "rust-edit")]
use rmc_workspace_fs::ArtifactFs;
use rmc_workspace_fs::{MAX_READ_BYTES, WorkspaceFs, WorkspaceRel};

#[cfg(feature = "rust-edit")]
#[derive(Debug, Clone)]
pub struct RefreshEditOutcome {
    pub outcome: EditOutcome,
    pub refreshed: bool,
}

/// Apply `op`; a `RefreshNeeded` refusal runs `rebuild` once and retries. The caller passes the options the runtime
/// resolved from its build-input policy (no default here).
#[cfg(feature = "rust-edit")]
pub fn apply_edit_with_refresh(
    session: &mut EditSession,
    artifact: &ArtifactFs,
    op: &EditVerb,
    options: &rmc_graph_build::BuildOptions,
    rebuild: impl FnMut(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<RefreshEditOutcome> {
    let lease = WorkspaceEditLease::acquire(artifact, session.workspace_fs())?;
    apply_edit_with_held_lease(session, artifact, op, options, &lease, rebuild)
}

/// MCP supplies the operation's existing lease. Only an unchanged-source freshness refusal can
/// trigger the immediate-edit retry. Token-based edits do not use this retry adapter.
#[cfg(feature = "rust-edit")]
pub fn apply_edit_with_held_lease(
    session: &mut EditSession,
    artifact: &ArtifactFs,
    op: &EditVerb,
    options: &rmc_graph_build::BuildOptions,
    lease: &WorkspaceEditLease,
    mut rebuild: impl FnMut(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<RefreshEditOutcome> {
    // Before any write: an unconfigured plan source is the typed setup result, never a half-applied edit.
    options.require_input_choice(session.workspace_fs())?;
    #[cfg(feature = "process-test-support")]
    let _process_guard = crate::edit_sessions::deny_explicit_processes_for_test(options);
    match guarded_apply_once(session, artifact, lease, op) {
        Ok(outcome) => Ok(RefreshEditOutcome {
            outcome,
            refreshed: false,
        }),
        Err((_error, true)) => {
            crate::edit_sessions::ensure_refresh_options_compatible(
                session.snapshot().manifest(),
                options,
            )?;
            rebuild(session.workspace_root()).context("refresh rebuild failed")?;
            let toolchain = rmc_graph_build::live_toolchain_identity_with_options(
                session.workspace_fs(),
                options,
            )
            .context("live toolchain identity for refresh reopen")?;
            session
                .reopen_with_toolchain(&toolchain)
                .context("refresh reopen failed")?;
            let outcome = guarded_apply_once(session, artifact, lease, op)
                .map_err(|(error, _)| error)
                .context("retry after refresh failed")?;
            Ok(RefreshEditOutcome {
                outcome,
                refreshed: true,
            })
        }
        Err((error, false)) => Err(error).context("edit failed"),
    }
}

/// Load the project-owned policy and run the same body preflight used by every runtime edit path.
#[cfg(feature = "rust-edit")]
pub fn preflight_body_with_workspace_policy(
    session: &mut EditSession,
    op: &EditVerb,
) -> anyhow::Result<()> {
    // Preserve validation of MCP's other enforcement settings; body policy has one shared loader.
    load_enforcement_config(session.workspace_fs())?;
    let policy = rmc_edit_driver::load_workspace_policy(session.workspace_fs())?;
    rmc_edit_driver::preflight_body(session, op, policy)?;
    Ok(())
}

#[doc(hidden)]
pub fn load_enforcement_config(workspace: &WorkspaceFs) -> anyhow::Result<EnforcementConfig> {
    let path = WorkspaceRel::new("rmc.toml")?;
    let bytes = match workspace.stat_optional(&path)? {
        Some(_) => Some(workspace.read_bounded(&path, MAX_READ_BYTES)?.into_bytes()),
        None => None,
    };
    EnforcementConfig::from_optional_bytes(bytes.as_deref())
}

#[cfg(feature = "rust-edit")]
fn guarded_apply_once(
    session: &mut EditSession,
    artifact: &ArtifactFs,
    lease: &WorkspaceEditLease,
    op: &EditVerb,
) -> Result<EditOutcome, (anyhow::Error, bool)> {
    let workspace = session.workspace_fs().clone();
    load_enforcement_config(&workspace).map_err(|error| (error, false))?;
    let operation =
        GuardedEdit::new(&workspace, artifact, lease).map_err(|error| (error, false))?;
    let plan = operation
        .plan(session, op, BodyPreflightPolicy::default())
        .map_err(|error| {
            let retry = matches!(
                error.downcast_ref::<EditError>(),
                Some(EditError::RefreshNeeded { .. })
            );
            (error, retry)
        })?;
    plan.commit().map_err(|failure| {
        let unchanged = failure.source_state == SourceState::Unchanged;
        let error = failure.into_error();
        let retry = unchanged
            && matches!(
                error.downcast_ref::<EditError>(),
                Some(EditError::RefreshNeeded { .. })
            );
        (error, retry)
    })
}
