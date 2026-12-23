use thiserror::Error;

use rmc_graph_store::{GraphManifest, OpenedSnapshot, compute_fingerprint_for_manifest};
use rmc_workspace_fs::WorkspaceFs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFreshness {
    pub workspace_root: String,
    pub snapshot_fingerprint: String,
    pub current_fingerprint: String,
    pub stale: bool,
}

#[derive(Debug, Error)]
pub enum FreshnessError {
    #[error("{0}")]
    Compute(String),
}

pub fn snapshot_freshness(snap: &OpenedSnapshot) -> Result<SnapshotFreshness, FreshnessError> {
    let workspace_root = snap.workspace_root().to_path_buf();
    snapshot_freshness_for(
        snap.workspace(),
        &workspace_root.display().to_string(),
        snap.fingerprint(),
        snap.manifest(),
    )
}

/// 05.34: freshness must be recomputed under the snapshot's own planning mode.
/// Using the legacy workspace fingerprint against an explicit-input snapshot
/// compares two different identities and reports it permanently stale.
fn snapshot_freshness_for(
    workspace: &WorkspaceFs,
    workspace_label: &str,
    snapshot_fingerprint: &str,
    manifest: &GraphManifest,
) -> Result<SnapshotFreshness, FreshnessError> {
    let current_fingerprint =
        compute_fingerprint_for_manifest(workspace, manifest).map_err(|error| {
            FreshnessError::Compute(format!(
                "compute fingerprint for {workspace_label}: {error:#}"
            ))
        })?;
    Ok(SnapshotFreshness {
        workspace_root: workspace_label.to_string(),
        snapshot_fingerprint: snapshot_fingerprint.to_string(),
        stale: current_fingerprint != snapshot_fingerprint,
        current_fingerprint,
    })
}

#[cfg(test)]
#[path = "../tests/snapshot_freshness_tests.rs"]
mod tests;
