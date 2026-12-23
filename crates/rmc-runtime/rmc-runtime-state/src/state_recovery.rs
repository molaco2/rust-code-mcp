//! Explicit recovery resumes an old transaction without planning or applying a new edit.

use std::path::Path;

use anyhow::Context;
use serde::Serialize;

use super::RuntimeState;
use crate::ReadFreshness;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryOutcome {
    Clean,
    Recovered,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoverySourceState {
    Unchanged,
    MayHaveChanged,
}

/// Recovery never applies a supplied edit, rebuilds the graph, or refreshes search indexes.
/// A successful recovery may be metadata-only; `MayHaveChanged` is deliberately conservative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceRecoveryReport {
    pub outcome: RecoveryOutcome,
    pub source_state: RecoverySourceState,
    pub edit_applied: bool,
    pub graph_refreshed: bool,
    /// Recovery or earlier runtime work invalidated the graph. False does not certify a snapshot.
    pub graph_refresh_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl RuntimeState {
    /// Recover only an existing transaction. There is no edit or token parameter to replay.
    ///
    /// Compile-time `--features rust-edit` enables this surface; the blocking task owns both the
    /// local exclusive guard and the process-shared lease through journal replay and cache
    /// invalidation, even when the requesting future is cancelled.
    pub async fn recover_workspace(
        &self,
        workspace: &Path,
    ) -> anyhow::Result<WorkspaceRecoveryReport> {
        let workspace_fs = self.admit_workspace(workspace)?;
        let workspace_lock = self
            .workspace_locks
            .lock_exclusive_root(&workspace_fs, workspace)
            .await;
        let runtime = self.clone();
        let label = workspace.to_path_buf();
        workspace_lock
            .run_blocking(move |guard| -> anyhow::Result<WorkspaceRecoveryReport> {
                let mut report = WorkspaceRecoveryReport {
                    outcome: RecoveryOutcome::Clean,
                    source_state: RecoverySourceState::Unchanged,
                    edit_applied: false,
                    graph_refreshed: false,
                    graph_refresh_required: false,
                    detail: None,
                };
                // Reuse a warm session's lease; reconcile may evict it, so retain our own Arc.
                let lease = runtime
                    .edit_sessions
                    .lease_under(guard, &runtime.artifact_root)?;
                match runtime.reconcile_workspace(&workspace_fs, &label, &lease) {
                    Ok(false) => {
                        report.detail = Some(
                            "No pending transaction. No edit was applied. Recovery does not verify graph freshness."
                                .into(),
                        );
                    }
                    Ok(true) => {
                        report.outcome = RecoveryOutcome::Recovered;
                        report.source_state = RecoverySourceState::MayHaveChanged;
                        report.detail = Some(
                            "Recovered the pending transaction; no new edit was applied. Run workspace(action=\"prepare\") for this workspace, then repeat simulate. Discard old edit tokens."
                                .into(),
                        );
                    }
                    Err(detail) => {
                        report.outcome = RecoveryOutcome::Failed;
                        report.source_state = RecoverySourceState::MayHaveChanged;
                        report.detail = Some(format!(
                            "Workspace recovery failed: {detail}. Source may have changed; do not repeat the original edit. Resolve the recovery failure before retrying act(action=\"recover\")."
                        ));
                    }
                }
                report.graph_refresh_required =
                    runtime.read_freshness(&label) != ReadFreshness::Fresh;
                Ok(report)
            })
            .await
            .context("runtime-owned workspace recovery task panicked")?
            .1
    }
}
