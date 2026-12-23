//! Zero-vector-decode snapshot embedding coverage summaries.
//!
//! Counts stored units and fully embedded eligible items per embedder profile without
//! deserializing `Vec<f32>` payloads and with bounded single-file source buffering.

use std::collections::{BTreeMap, HashMap, HashSet};

use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{EmbeddingUnitKind, INPUT_POLICY_VERSION, Node, NodeId, embedder_key};
use rmc_graph_store::{EmbeddingHeader, OpenedSnapshot};

use crate::input::{EmbeddingInput, EmbeddingRenderContext};

/// Per-embedder coverage summary for one published snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEmbedderSummary {
    /// Stored embedder identity (`EmbeddingBackend::identity`).
    pub embedder_version: String,
    /// Built-in profile name whose identity matches `embedder_version` exactly, if any.
    pub profile: Option<String>,
    /// Total cached embedding unit rows stored under `embedder_version`.
    pub units: u64,
    /// Eligible items that have every required unit cached for `embedder_version`, or `None`
    /// when this server cannot resolve/render inputs for `embedder_version`.
    pub embedded_items: Option<u64>,
}

/// Complete embedding coverage summary for one fresh snapshot across all stored embedders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotEmbedderSummary {
    /// Eligible items (nodes with `item_kind`, `file`, `span`, and non-empty trimmed source).
    pub total_eligible_items: u64,
    /// Stored embedders keyed by `embedder_version` in deterministic identity order.
    pub embedders: BTreeMap<String, StoredEmbedderSummary>,
}

#[derive(Clone, Copy, Debug)]
struct StoredUnitHeader {
    input_hash: [u8; 16],
    unit_kind: EmbeddingUnitKind,
    unit_ordinal: u16,
    split_part: u16,
    split_total: u16,
    truncated: bool,
}

struct ResolvedEmbedderBucket {
    embedder_version: String,
    profile: Option<String>,
    max_len: usize,
    dim: usize,
    expected_key: [u8; 16],
    by_node: HashMap<NodeId, Vec<StoredUnitHeader>>,
    embedded_items: u64,
}

/// Compute exact eligible-item and per-embedder coverage counts for a fresh snapshot in one
/// header-only pass over `embeddings.redb` plus one file-grouped streaming pass over nodes.
///
/// Never deserializes `Vec<f32>` payloads and clears the source buffer after each file.
pub fn summarize_snapshot_embeddings(
    snap: &OpenedSnapshot,
) -> anyhow::Result<SnapshotEmbedderSummary> {
    let rtxn = snap.read_txn()?;

    let mut units_by_version: BTreeMap<String, u64> = BTreeMap::new();
    let mut bucket_index: HashMap<String, Option<usize>> = HashMap::new();
    let mut buckets: Vec<ResolvedEmbedderBucket> = Vec::new();

    for entry in rtxn.embedding_headers()? {
        let (identity, header) = entry?;
        *units_by_version
            .entry(header.embedder_version.clone())
            .or_insert(0) += 1;

        let resolved = *bucket_index
            .entry(header.embedder_version.clone())
            .or_insert_with(|| {
                let backend = EmbeddingBackend::from_identity(&header.embedder_version).ok()?;
                let profile = built_in_profile_name(&backend, &header.embedder_version);
                let idx = buckets.len();
                buckets.push(ResolvedEmbedderBucket {
                    expected_key: embedder_key(&header.embedder_version),
                    embedder_version: header.embedder_version.clone(),
                    profile,
                    max_len: backend.max_len.max(1),
                    dim: backend.dim(),
                    by_node: HashMap::new(),
                    embedded_items: 0,
                });
                Some(idx)
            });

        if let Some(idx) = resolved {
            let bucket = &mut buckets[idx];
            if header.input_policy_version == INPUT_POLICY_VERSION
                && header.split_total != 0
                && header.vector_len == bucket.dim
                && identity.embedder_key == bucket.expected_key
                && identity.unit_ordinal == header.unit_ordinal
            {
                bucket
                    .by_node
                    .entry(identity.node_id)
                    .or_default()
                    .push(StoredUnitHeader::from_header(&header));
            }
        }
    }

    let nodes_by_file = collect_metadata_eligible_nodes_by_file(&rtxn)?;
    let mut render_ctx = EmbeddingRenderContext::from_snapshot_for_max_len(snap, 1);
    let mut total_eligible_items: u64 = 0;
    let mut rendered_by_max_len: Vec<(usize, Vec<EmbeddingInput>)> = Vec::new();

    for (file, nodes) in nodes_by_file {
        for (node_id, start, end) in nodes {
            if !render_ctx.has_non_empty_slice(&file, start, end) {
                continue;
            }
            total_eligible_items += 1;

            if buckets.is_empty() || !buckets.iter().any(|b| b.by_node.contains_key(&node_id)) {
                continue;
            }
            let Some(node) = rtxn.node(node_id)? else {
                continue;
            };
            rendered_by_max_len.clear();
            for bucket in &mut buckets {
                let Some(stored) = bucket.by_node.get(&node_id) else {
                    continue;
                };
                let inputs = match rendered_by_max_len
                    .iter()
                    .position(|(len, _)| *len == bucket.max_len)
                {
                    Some(pos) => &rendered_by_max_len[pos].1,
                    None => {
                        render_ctx.set_max_len(bucket.max_len);
                        let rendered = render_ctx.embedding_inputs(&rtxn, &node)?;
                        rendered_by_max_len.push((bucket.max_len, rendered));
                        &rendered_by_max_len
                            .last()
                            .expect("just pushed rendered inputs")
                            .1
                    }
                };
                if required_headers_present(stored, inputs) {
                    bucket.embedded_items += 1;
                }
            }
        }
        render_ctx.clear_file_cache();
    }

    let mut embedders: BTreeMap<String, StoredEmbedderSummary> = BTreeMap::new();
    for bucket in buckets {
        let units = units_by_version
            .remove(&bucket.embedder_version)
            .unwrap_or(0);
        embedders.insert(
            bucket.embedder_version.clone(),
            StoredEmbedderSummary {
                embedder_version: bucket.embedder_version,
                profile: bucket.profile,
                units,
                embedded_items: Some(bucket.embedded_items),
            },
        );
    }
    for (embedder_version, units) in units_by_version {
        embedders.insert(
            embedder_version.clone(),
            StoredEmbedderSummary {
                embedder_version,
                profile: None,
                units,
                embedded_items: None,
            },
        );
    }

    Ok(SnapshotEmbedderSummary {
        total_eligible_items,
        embedders,
    })
}

/// Header-only coverage count for a specific `EmbeddingBackend` (fallback when `backend.identity()`
/// cannot round-trip via `EmbeddingBackend::from_identity`).
pub fn count_profile_rows_for_backend(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
) -> anyhow::Result<(u64, u64)> {
    let rtxn = snap.read_txn()?;
    let active_version = backend.identity();
    let active_dim = backend.dim();
    let render_ctx = EmbeddingRenderContext::from_snapshot(snap, backend);
    let nodes_by_file = collect_metadata_eligible_nodes_by_file(&rtxn)?;

    let mut embedded_items: u64 = 0;
    let mut total_eligible_items: u64 = 0;

    for (file, nodes) in nodes_by_file {
        for (node_id, start, end) in nodes {
            if !render_ctx.has_non_empty_slice(&file, start, end) {
                continue;
            }
            total_eligible_items += 1;
            let Some(node) = rtxn.node(node_id)? else {
                continue;
            };
            let inputs = render_ctx.embedding_inputs(&rtxn, &node)?;
            if inputs.is_empty() {
                continue;
            }
            if required_units_present_via_headers(
                &rtxn,
                node_id,
                &active_version,
                active_dim,
                &inputs,
            )? {
                embedded_items += 1;
            }
        }
        render_ctx.clear_file_cache();
    }

    Ok((embedded_items, total_eligible_items))
}

fn collect_metadata_eligible_nodes_by_file(
    rtxn: &rmc_graph_store::GraphReadTxn<'_>,
) -> anyhow::Result<BTreeMap<String, Vec<(NodeId, u32, u32)>>> {
    let mut by_file: BTreeMap<String, Vec<(NodeId, u32, u32)>> = BTreeMap::new();
    for entry in rtxn.nodes()? {
        let (id, node) = entry?;
        if !is_metadata_eligible_item(&node) {
            continue;
        }
        if let (Some(file), Some((start, end))) = (node.file, node.span) {
            by_file.entry(file).or_default().push((id, start, end));
        }
    }
    Ok(by_file)
}

fn is_metadata_eligible_item(node: &Node) -> bool {
    node.item_kind.is_some() && node.file.is_some() && node.span.is_some()
}

fn built_in_profile_name(backend: &EmbeddingBackend, version: &str) -> Option<String> {
    let name = backend.profile.name();
    EmbeddingBackend::from_profile_name(name)
        .ok()
        .filter(|built_in| built_in.identity() == version)
        .map(|_| name.to_string())
}

impl StoredUnitHeader {
    fn from_header(header: &EmbeddingHeader) -> Self {
        Self {
            input_hash: header.input_hash,
            unit_kind: header.unit_kind,
            unit_ordinal: header.unit_ordinal,
            split_part: header.split_part,
            split_total: header.split_total,
            truncated: header.truncated,
        }
    }

    fn matches_input(&self, input: &EmbeddingInput) -> bool {
        self.input_hash == input.input_hash
            && self.unit_kind == input.unit_kind
            && self.unit_ordinal == input.unit_ordinal
            && self.split_part == input.split_part
            && self.split_total == input.split_total
            && self.truncated == input.truncated
            && self.split_total != 0
    }
}

fn required_headers_present(stored: &[StoredUnitHeader], inputs: &[EmbeddingInput]) -> bool {
    if inputs.is_empty() || stored.len() < inputs.len() {
        return false;
    }
    let mut seen = HashSet::with_capacity(inputs.len());
    for input in inputs {
        if input.split_total == 0 || !seen.insert(input.unit_ordinal) {
            return false;
        }
        if !stored.iter().any(|header| header.matches_input(input)) {
            return false;
        }
    }
    true
}

fn required_units_present_via_headers(
    rtxn: &rmc_graph_store::GraphReadTxn<'_>,
    node_id: NodeId,
    active_version: &str,
    active_dim: usize,
    inputs: &[EmbeddingInput],
) -> anyhow::Result<bool> {
    let mut seen = HashSet::with_capacity(inputs.len());
    for input in inputs {
        if input.split_total == 0 || !seen.insert(input.unit_ordinal) {
            return Ok(false);
        }
        let Some(header) = rtxn.embedding_header(node_id, active_version, input.unit_ordinal)?
        else {
            return Ok(false);
        };
        let matches = header.embedder_version == active_version
            && header.input_policy_version == INPUT_POLICY_VERSION
            && header.vector_len == active_dim
            && StoredUnitHeader::from_header(&header).matches_input(input);
        if !matches {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
#[path = "../tests/summary-tests.rs"]
mod tests;
