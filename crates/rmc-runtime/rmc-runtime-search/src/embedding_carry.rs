//! Carry the embedding cache of earlier snapshots into a newly published one (on-point slice 2,
//! proposal section 8, item 4).
//!
//! A new graph id starts with an empty embedding cache, so before this module every rebuild
//! dropped all vectors and `similar_to` and `cluster` stopped answering. Here every embedder that
//! had vectors in the snapshot that was current before the build is carried over: the vectors whose
//! input text hash is unchanged are copied into the new cache ([`prepare_embeddings_for`] does the
//! copy and writes it through the insert-if-absent path). Nothing is sent to a provider and no
//! local model is loaded: the inputs are rendered from the snapshot with the embedder's length
//! limit only. The report says how many units are still missing.

use std::collections::BTreeSet;

use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{NodeId, NodeKind};
use rmc_graph_similarity::prepare_embeddings_for;
use rmc_graph_store::OpenedSnapshot;
use serde::Serialize;

/// What one carry pass did for one embedder of a new snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmbeddingCarryReport {
    /// The built-in profile of the embedder, when one has its identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_profile: Option<String>,
    /// The embedder identity, as a response shows it.
    pub embedder_version: String,
    /// The embedding units that the eligible items of the snapshot need.
    pub total_units: u64,
    /// Units that the cache of the snapshot already held.
    pub cached_units: u64,
    /// Units copied from earlier snapshots of the workspace (the same text hash), not embedded.
    pub carried_over_units: u64,
    /// Units that no snapshot holds: `workspace(action="prepare", embed_items=true)` with this
    /// profile embeds them (a provider call for a remote profile).
    pub missing_units: u64,
    /// The items with at least one missing unit.
    pub missing_items: u64,
}

/// The embedders that have vectors in the cache of `snap`, by identity. Each record header is read
/// once without decoding `Vec<f32>` payloads or allocating per-row `String`s; unreadable rows are
/// skipped, since the carry only saves work.
pub fn stored_embedder_versions(snap: &OpenedSnapshot) -> anyhow::Result<BTreeSet<String>> {
    snap.read_txn()?.embedding_versions()
}

/// Carry the vectors of each embedder in `embedder_versions` into the cache of `snap`. An embedder
/// whose identity no built-in profile can render, or whose carry fails, is left out of the report.
/// `cancelled` is checked between embedders, so a shutdown does not wait for the rest.
pub fn carry_embeddings_forward(
    snap: &OpenedSnapshot,
    embedder_versions: &BTreeSet<String>,
    cancelled: &dyn Fn() -> bool,
) -> Vec<EmbeddingCarryReport> {
    if embedder_versions.is_empty() {
        return Vec::new();
    }
    let Ok(items) = embeddable_item_ids(snap) else {
        return Vec::new();
    };
    let mut reports = Vec::with_capacity(embedder_versions.len());
    for version in embedder_versions {
        if cancelled() {
            break;
        }
        let Ok(backend) = EmbeddingBackend::from_identity(version) else {
            tracing::debug!(
                embedder = %version,
                "skipping the embedding carry-over of an embedder with an unknown identity"
            );
            continue;
        };
        match prepare_embeddings_for(snap, &items, &backend) {
            Ok(prepared) => {
                let total = prepared.total_requested as u64;
                let carried = prepared.carried_over as u64;
                let missing = prepared.pending.len() as u64;
                let missing_items = prepared
                    .pending
                    .iter()
                    .map(|unit| unit.nid)
                    .collect::<BTreeSet<_>>()
                    .len() as u64;
                reports.push(EmbeddingCarryReport {
                    embedding_profile: built_in_profile_of(&backend, version),
                    embedder_version: backend.display_identity(),
                    total_units: total,
                    cached_units: total.saturating_sub(carried + missing),
                    carried_over_units: carried,
                    missing_units: missing,
                    missing_items,
                });
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    embedder = %version,
                    "the embedding carry-over of a new snapshot failed; its vectors stay missing"
                );
            }
        }
    }
    reports
}

/// The item nodes that an embedding warm-up renders: items with a file and a span (the set of
/// `workspace(action="prepare", embed_items=true)`).
fn embeddable_item_ids(snap: &OpenedSnapshot) -> anyhow::Result<Vec<NodeId>> {
    let rtxn = snap.read_txn()?;
    let mut ids = Vec::new();
    for entry in rtxn.nodes()? {
        let (id, node) = entry?;
        if node.kind == NodeKind::Item && node.file.is_some() && node.span.is_some() {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// The built-in profile name of `backend` when its identity is exactly `version`.
fn built_in_profile_of(backend: &EmbeddingBackend, version: &str) -> Option<String> {
    let name = backend.profile.name();
    EmbeddingBackend::from_profile_name(name)
        .ok()
        .filter(|built_in| built_in.identity() == version)
        .map(|_| name.to_string())
}

// rmc-boundary: test-tooling
#[cfg(test)]
#[path = "../tests/embedding_carry_tests.rs"]
mod tests;
