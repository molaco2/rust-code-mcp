//! Snapshot-local embedding cache with typed prepare, embed, and write phases.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;

use rmc_engine_embeddings::{
    DocumentCallLimit, EmbeddingBackend, EmbeddingGenerator, EmbeddingProviderUsage, EmbeddingRun,
};
use rmc_graph_model::{
    EmbeddingRecord, EmbeddingUnitKind, INPUT_POLICY_VERSION, Node, NodeId, embedder_key,
};
use rmc_graph_store::{EmbeddingCarryLimits, GraphReadTxn, OpenedSnapshot};

use crate::input::{EmbeddingInput, EmbeddingRenderContext};
use crate::verified_cache::{VerifiedMissingUnit, VerifiedUnitMeta, VerifiedUnitsCache};

/// Per-NodeId embedding payload returned by [`ensure_embeddings_for`].
///
/// Carries per-kind unit metadata through the in-memory shape. Callers rank at
/// `NodeId` granularity by aggregating these units with MaxP.
#[derive(Debug, Clone)]
pub struct ResolvedEmbedding {
    pub vector: Vec<f32>,
    pub input_hash: [u8; 16],
    pub unit_kind: EmbeddingUnitKind,
    pub unit_ordinal: u16,
    pub split_part: u16,
    pub split_total: u16,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct PreparedEmbeddings {
    pub resolved: HashMap<NodeId, Vec<ResolvedEmbedding>>,
    pub pending: Vec<PendingEmbedding>,
    pub embedder_version: String,
    pub total_requested: usize,
    pub missing_count: usize,
    /// Units whose vector was copied from another snapshot of the same workspace (the same text
    /// hash, embedder version, input policy, and dimension) and written into this snapshot's
    /// cache, so they are in `resolved` and not embedded again.
    pub carried_over: usize,
}

#[derive(Debug)]
pub struct PendingEmbedding {
    pub nid: NodeId,
    pub unit_kind: EmbeddingUnitKind,
    pub unit_ordinal: u16,
    pub split_part: u16,
    pub split_total: u16,
    pub truncated: bool,
    pub input_hash: [u8; 16],
    pub source: String,
}

#[derive(Debug)]
pub struct ResolvedEmbeddingBatch {
    pub embeddings: HashMap<NodeId, Vec<ResolvedEmbedding>>,
    pub writes: Vec<EmbeddingCacheWrite>,
    pub embedder_version: String,
    /// Provider usage summed over every embedding call this batch made.
    /// `None` when no provider-backed call ran (fully cached batch, or a
    /// local backend that spends no provider money).
    pub provider_usage: Option<EmbeddingProviderUsage>,
}

#[derive(Debug)]
pub struct EmbeddingCacheWrite {
    pub nid: NodeId,
    pub unit_kind: EmbeddingUnitKind,
    pub unit_ordinal: u16,
    pub split_part: u16,
    pub split_total: u16,
    pub truncated: bool,
    pub input_hash: [u8; 16],
    pub vector: Vec<f32>,
}

/// Resolve embeddings for the given NodeIds, hitting the cache where possible
/// and computing-and-persisting where not.
///
/// Behaviour:
/// - Cache hit with matching `input_hash`, `embedder_version`, `input_policy_version`,
///   `unit_ordinal`, `embedder_key`, and expected vector dimension is reused.
/// - Otherwise the row is recomputed.
/// - Nodes missing a `file` or `span`, nodes whose file cannot be read, and
///   nodes whose `span` slices a non-UTF8 boundary / empty/whitespace region are
///   silently skipped.
///
/// Async hygiene: opens its own short read/write transactions internally.
/// Callers must not hold a graph read transaction across this call.
pub async fn ensure_embeddings_for(
    snap: &OpenedSnapshot,
    nids: &[NodeId],
    generator: &EmbeddingGenerator,
) -> anyhow::Result<HashMap<NodeId, Vec<ResolvedEmbedding>>> {
    let backend = generator.backend();
    let prepared = prepare_embeddings_for(snap, nids, backend)?;
    let resolved = embed_prepared_embeddings(prepared, generator).await?;
    write_embedding_cache(snap, &resolved.embedder_version, &resolved.writes)?;
    Ok(resolved.embeddings)
}

pub fn prepare_embeddings_for(
    snap: &OpenedSnapshot,
    nids: &[NodeId],
    backend: &EmbeddingBackend,
) -> anyhow::Result<PreparedEmbeddings> {
    let out: HashMap<NodeId, Vec<ResolvedEmbedding>> = HashMap::new();
    if nids.is_empty() {
        return Ok(PreparedEmbeddings {
            resolved: out,
            pending: Vec::new(),
            embedder_version: backend.identity(),
            total_requested: 0,
            missing_count: 0,
            carried_over: 0,
        });
    }

    let mut resolved = out;
    let mut pending: Vec<PendingEmbedding> = Vec::new();
    let mut total_requested = 0usize;
    let mut missing_count = 0usize;
    let render_context = EmbeddingRenderContext::from_snapshot(snap, backend);

    // The cache classifier and the embedder are always in lockstep because
    // they both derive from the same backend.
    let active_version = backend.identity();
    let active_key = embedder_key(&active_version);
    let active_dim = backend.dim();

    {
        let rtxn = snap.read_txn()?;
        let mut seen: HashSet<NodeId> = HashSet::with_capacity(nids.len());
        let mut nodes_by_file: BTreeMap<String, Vec<(NodeId, Node)>> = BTreeMap::new();
        for &nid in nids {
            if !seen.insert(nid) {
                continue;
            }
            let Some(node) = snap.node_by_id(&rtxn, nid)? else {
                continue;
            };
            let (Some(file), Some(_)) = (node.file.clone(), node.span) else {
                continue;
            };
            nodes_by_file.entry(file).or_default().push((nid, node));
        }

        for (_file, nodes) in nodes_by_file {
            for (nid, node) in nodes {
                let inputs = render_context.embedding_inputs(&rtxn, &node)?;
                if inputs.is_empty() {
                    continue;
                }
                validate_embedding_inputs(&node, &inputs)?;

                let mut cached = cached_embeddings_for_node(
                    &rtxn,
                    &nid,
                    &active_key,
                    &active_version,
                    active_dim,
                )?;

                for input in inputs {
                    total_requested += 1;
                    if cached
                        .get(&input.unit_ordinal)
                        .is_some_and(|entry| resolved_embedding_matches_input(entry, &input))
                        && let Some(entry) = cached.remove(&input.unit_ordinal)
                    {
                        resolved.entry(nid).or_default().push(entry);
                        continue;
                    }
                    pending.push(PendingEmbedding {
                        nid,
                        unit_kind: input.unit_kind,
                        unit_ordinal: input.unit_ordinal,
                        split_part: input.split_part,
                        split_total: input.split_total,
                        truncated: input.truncated,
                        input_hash: input.input_hash,
                        source: input.text,
                    });
                    missing_count += 1;
                }
            }
            render_context.clear_file_cache();
        }
    }

    let carried_over = carry_over_pending(
        snap,
        &active_version,
        active_dim,
        &mut resolved,
        &mut pending,
    )?;
    missing_count -= carried_over;

    Ok(PreparedEmbeddings {
        resolved,
        pending,
        embedder_version: active_version,
        total_requested,
        missing_count,
        carried_over,
    })
}

/// Copy the vectors of pending units from other snapshots of the same workspace
/// ([`OpenedSnapshot::carry_over_embeddings`]: the same text hash, full embedder version, input
/// policy, and dimension), and write them into this snapshot's cache through the normal
/// insert-if-absent path. Copied units leave `pending` and join `resolved`. A failed scan only
/// loses the saving: the units stay pending and are embedded as before.
fn carry_over_pending(
    snap: &OpenedSnapshot,
    embedder_version: &str,
    dim: usize,
    resolved: &mut HashMap<NodeId, Vec<ResolvedEmbedding>>,
    pending: &mut Vec<PendingEmbedding>,
) -> anyhow::Result<usize> {
    if pending.is_empty() {
        return Ok(0);
    }
    let wanted: HashSet<[u8; 16]> = pending.iter().map(|unit| unit.input_hash).collect();
    let limits = EmbeddingCarryLimits::default();
    let Ok(carry) = snap.carry_over_embeddings(embedder_version, dim, &wanted, &limits) else {
        return Ok(0);
    };
    if carry.vectors.is_empty() {
        return Ok(0);
    }

    let mut writes = Vec::new();
    let mut still_pending = Vec::with_capacity(pending.len());
    for unit in pending.drain(..) {
        let Some(carried) = carry.vectors.get(&unit.input_hash) else {
            still_pending.push(unit);
            continue;
        };
        resolved
            .entry(unit.nid)
            .or_default()
            .push(ResolvedEmbedding {
                vector: carried.vector.clone(),
                input_hash: unit.input_hash,
                unit_kind: unit.unit_kind,
                unit_ordinal: unit.unit_ordinal,
                split_part: unit.split_part,
                split_total: unit.split_total,
                truncated: unit.truncated,
            });
        writes.push(EmbeddingCacheWrite {
            nid: unit.nid,
            unit_kind: unit.unit_kind,
            unit_ordinal: unit.unit_ordinal,
            split_part: unit.split_part,
            split_total: unit.split_total,
            truncated: unit.truncated,
            input_hash: unit.input_hash,
            vector: carried.vector.clone(),
        });
    }
    *pending = still_pending;
    write_embedding_cache(snap, embedder_version, &writes)?;
    Ok(writes.len())
}

/// Outcome of header-only cross-snapshot carry-over (zero `Vec<f32>` retained after write).
#[derive(Debug, Default)]
pub struct CarryOverHeaderOutcome {
    pub carried_by_node: HashMap<NodeId, Vec<VerifiedUnitMeta>>,
    pub remaining_missing: Vec<(NodeId, VerifiedMissingUnit)>,
    pub carried_over: usize,
}

/// Copy missing unit vectors from other snapshots of the same workspace directly into this
/// snapshot's `embeddings.redb`, dropping the vectors immediately and returning only compact
/// [`VerifiedUnitMeta`] records for the carried units.
pub fn carry_over_missing_units(
    snap: &OpenedSnapshot,
    embedder_version: &str,
    dim: usize,
    missing: &[(NodeId, VerifiedMissingUnit)],
) -> anyhow::Result<CarryOverHeaderOutcome> {
    if missing.is_empty() {
        return Ok(CarryOverHeaderOutcome::default());
    }
    let wanted: HashSet<[u8; 16]> = missing.iter().map(|(_, item)| item.input_hash).collect();
    let limits = EmbeddingCarryLimits::default();
    let Ok(carry) = snap.carry_over_embeddings(embedder_version, dim, &wanted, &limits) else {
        return Ok(CarryOverHeaderOutcome {
            carried_by_node: HashMap::new(),
            remaining_missing: missing.to_vec(),
            carried_over: 0,
        });
    };
    if carry.vectors.is_empty() {
        return Ok(CarryOverHeaderOutcome {
            carried_by_node: HashMap::new(),
            remaining_missing: missing.to_vec(),
            carried_over: 0,
        });
    }

    let mut writes = Vec::new();
    let mut carried_by_node: HashMap<NodeId, Vec<VerifiedUnitMeta>> = HashMap::new();
    let mut remaining_missing = Vec::with_capacity(missing.len());
    for &(nid, item) in missing {
        let Some(carried) = carry.vectors.get(&item.input_hash) else {
            remaining_missing.push((nid, item));
            continue;
        };
        carried_by_node.entry(nid).or_default().push(item.unit);
        writes.push(EmbeddingCacheWrite {
            nid,
            unit_kind: item.unit.unit_kind,
            unit_ordinal: item.unit.unit_ordinal,
            split_part: item.unit.split_part,
            split_total: item.unit.split_total,
            truncated: item.unit.truncated,
            input_hash: item.input_hash,
            vector: carried.vector.clone(),
        });
    }
    let carried_over = writes.len();
    write_embedding_cache(snap, embedder_version, &writes)?;
    Ok(CarryOverHeaderOutcome {
        carried_by_node,
        remaining_missing,
        carried_over,
    })
}

/// Render [`PendingEmbedding`] source texts only for the specific `(NodeId, unit_ordinal)` units
/// that are missing and scheduled for embedding, grouped by file with bounded single-file cache.
pub fn render_pending_embeddings_for_missing(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
    missing: &[(NodeId, VerifiedMissingUnit)],
) -> anyhow::Result<Vec<PendingEmbedding>> {
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let mut ordinals_by_node: HashMap<NodeId, HashSet<u16>> = HashMap::new();
    for &(nid, item) in missing {
        ordinals_by_node
            .entry(nid)
            .or_default()
            .insert(item.unit.unit_ordinal);
    }

    let rtxn = snap.read_txn()?;
    let mut nodes_by_file: BTreeMap<String, Vec<(NodeId, Node)>> = BTreeMap::new();
    for &nid in ordinals_by_node.keys() {
        let Some(node) = snap.node_by_id(&rtxn, nid)? else {
            continue;
        };
        let (Some(file), Some(_)) = (node.file.clone(), node.span) else {
            continue;
        };
        nodes_by_file.entry(file).or_default().push((nid, node));
    }

    let render_context = EmbeddingRenderContext::from_snapshot(snap, backend);
    let mut pending = Vec::with_capacity(missing.len());
    for (_file, nodes) in nodes_by_file {
        for (nid, node) in nodes {
            let Some(wanted_ordinals) = ordinals_by_node.get(&nid) else {
                continue;
            };
            let inputs = render_context.embedding_inputs(&rtxn, &node)?;
            if inputs.is_empty() {
                continue;
            }
            validate_embedding_inputs(&node, &inputs)?;
            for input in inputs {
                if wanted_ordinals.contains(&input.unit_ordinal) {
                    pending.push(PendingEmbedding {
                        nid,
                        unit_kind: input.unit_kind,
                        unit_ordinal: input.unit_ordinal,
                        split_part: input.split_part,
                        split_total: input.split_total,
                        truncated: input.truncated,
                        input_hash: input.input_hash,
                        source: input.text,
                    });
                }
            }
        }
        render_context.clear_file_cache();
    }
    Ok(pending)
}

/// Read one verified unit's [`EmbeddingRecord`] on demand and re-check its record invariants
/// without retaining any other vectors in memory.
pub fn read_verified_embedding(
    rtxn: &GraphReadTxn<'_>,
    nid: NodeId,
    embedder_version: &str,
    backend_dim: usize,
    unit: VerifiedUnitMeta,
) -> anyhow::Result<Option<EmbeddingRecord>> {
    let Some(record) = rtxn.embedding(nid, embedder_version, unit.unit_ordinal)? else {
        return Ok(None);
    };
    let valid = record.embedder_version == embedder_version
        && record.input_policy_version == INPUT_POLICY_VERSION
        && record.unit_ordinal == unit.unit_ordinal
        && record.split_total != 0
        && record.vector.len() == backend_dim
        && record.input_hash == unit.input_hash
        && record.unit_kind == unit.unit_kind
        && record.split_part == unit.split_part
        && record.split_total == unit.split_total
        && record.truncated == unit.truncated;
    Ok(valid.then_some(record))
}

pub(crate) fn validate_embedding_inputs(
    node: &Node,
    inputs: &[EmbeddingInput],
) -> anyhow::Result<()> {
    let mut ordinals = HashSet::with_capacity(inputs.len());
    for input in inputs {
        if input.split_total == 0 {
            anyhow::bail!(
                "embedding input policy returned split_total=0 for `{}` unit_ordinal={}",
                node.qualified_name,
                input.unit_ordinal
            );
        }
        if !ordinals.insert(input.unit_ordinal) {
            anyhow::bail!(
                "embedding input policy returned duplicate unit_ordinal={} for `{}`",
                input.unit_ordinal,
                node.qualified_name
            );
        }
    }
    Ok(())
}

fn resolved_embedding_matches_input(cached: &ResolvedEmbedding, input: &EmbeddingInput) -> bool {
    cached.input_hash == input.input_hash
        && cached.unit_kind == input.unit_kind
        && cached.unit_ordinal == input.unit_ordinal
        && cached.split_part == input.split_part
        && cached.split_total == input.split_total
        && cached.truncated == input.truncated
}

/// The vectors that the snapshot stores for `nids` under `backend`'s embedder version, read
/// with one read transaction. Nothing is rendered, embedded, carried over, or written, so the call
/// is read-only and never reaches a provider.
///
/// It does not check that a stored vector still matches the node's current source text, so
/// [`prepare_embeddings_for`] stays the path for answers. Offline probes and calibration use this
/// to read the vectors exactly as a scan stored them.
pub fn stored_embeddings_for(
    snap: &OpenedSnapshot,
    nids: &[NodeId],
    backend: &EmbeddingBackend,
) -> anyhow::Result<HashMap<NodeId, Vec<ResolvedEmbedding>>> {
    let version = backend.identity();
    let key = embedder_key(&version);
    let dim = backend.dim();
    let rtxn = snap.read_txn()?;
    let mut out = HashMap::with_capacity(nids.len());
    for nid in nids {
        let mut units: Vec<ResolvedEmbedding> =
            cached_embeddings_for_node(&rtxn, nid, &key, &version, dim)?
                .into_values()
                .collect();
        if units.is_empty() {
            continue;
        }
        units.sort_by_key(|unit| unit.unit_ordinal);
        out.insert(*nid, units);
    }
    Ok(out)
}

pub(crate) fn cached_embeddings_for_node(
    rtxn: &GraphReadTxn<'_>,
    nid: &NodeId,
    embedder_key: &[u8; 16],
    embedder_version: &str,
    backend_dim: usize,
) -> anyhow::Result<HashMap<u16, ResolvedEmbedding>> {
    let mut out = HashMap::new();
    for entry in rtxn.embeddings_for_node(*nid)? {
        let (identity, rec) = entry?;
        if identity.embedder_key != *embedder_key {
            continue;
        }
        if rec.embedder_version != embedder_version {
            continue;
        }
        if rec.input_policy_version != INPUT_POLICY_VERSION {
            continue;
        }
        if rec.unit_ordinal != identity.unit_ordinal {
            continue;
        }
        if rec.split_total == 0 {
            continue;
        }
        if rec.vector.len() != backend_dim {
            continue;
        }

        out.insert(
            identity.unit_ordinal,
            ResolvedEmbedding {
                vector: rec.vector,
                input_hash: rec.input_hash,
                unit_kind: rec.unit_kind,
                unit_ordinal: identity.unit_ordinal,
                split_part: rec.split_part,
                split_total: rec.split_total,
                truncated: rec.truncated,
            },
        );
    }

    Ok(out)
}

pub async fn embed_prepared_embeddings(
    prepared: PreparedEmbeddings,
    generator: &EmbeddingGenerator,
) -> anyhow::Result<ResolvedEmbeddingBatch> {
    embed_prepared_embeddings_with(
        prepared,
        generator.backend(),
        generator.document_call_limit(),
        |texts| async move {
            generator
                .embed_documents_with_usage(texts)
                .await
                .map_err(|e| anyhow::anyhow!("embed_documents: {e}"))
        },
    )
    .await
}

async fn embed_prepared_embeddings_with<F, Fut>(
    prepared: PreparedEmbeddings,
    generator_backend: &EmbeddingBackend,
    call_limit: DocumentCallLimit,
    mut embed_documents: F,
) -> anyhow::Result<ResolvedEmbeddingBatch>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: Future<Output = anyhow::Result<EmbeddingRun>>,
{
    let PreparedEmbeddings {
        mut resolved,
        pending,
        embedder_version,
        ..
    } = prepared;

    validate_prepared_embedding_units(&resolved, &pending)?;

    if pending.is_empty() {
        // Fully cached: no embedding call ran, so no provider usage exists.
        return Ok(ResolvedEmbeddingBatch {
            embeddings: resolved,
            writes: Vec::new(),
            embedder_version,
            provider_usage: None,
        });
    }

    let generator_version = generator_backend.identity();
    if embedder_version != generator_version {
        anyhow::bail!(
            "prepared embeddings use embedder `{embedder_version}`, but generator uses `{generator_version}`"
        );
    }

    let mut distinct_index_by_hash: HashMap<[u8; 16], usize> =
        HashMap::with_capacity(pending.len());
    let mut distinct_sources: Vec<String> = Vec::new();
    let mut pending_distinct_indices = Vec::with_capacity(pending.len());
    for pending_embedding in &pending {
        let distinct_index = match distinct_index_by_hash.get(&pending_embedding.input_hash) {
            Some(index) => *index,
            None => {
                let index = distinct_sources.len();
                distinct_index_by_hash.insert(pending_embedding.input_hash, index);
                distinct_sources.push(pending_embedding.source.clone());
                index
            }
        };
        pending_distinct_indices.push(distinct_index);
    }

    let mut distinct_vectors: Vec<Vec<f32>> = Vec::with_capacity(distinct_sources.len());
    let mut provider_usage: Option<EmbeddingProviderUsage> = None;
    let call_size = call_limit.documents_per_call(distinct_sources.len()).get();
    for chunk_start in (0..distinct_sources.len()).step_by(call_size) {
        let chunk_end = (chunk_start + call_size).min(distinct_sources.len());
        let texts: Vec<String> = distinct_sources[chunk_start..chunk_end]
            .iter()
            .cloned()
            .collect();
        let run = embed_documents(texts).await?;
        let expected = chunk_end - chunk_start;
        if run.embeddings.len() != expected {
            anyhow::bail!(
                "embed_documents returned {} vectors for {} distinct inputs",
                run.embeddings.len(),
                expected
            );
        }
        if let Some(usage) = run.provider_usage.as_ref() {
            provider_usage
                .get_or_insert_with(EmbeddingProviderUsage::default)
                .merge(usage);
        }
        distinct_vectors.extend(run.embeddings);
    }

    let mut writes = Vec::with_capacity(pending.len());
    for (p, distinct_index) in pending
        .into_iter()
        .zip(pending_distinct_indices.into_iter())
    {
        let vector = distinct_vectors[distinct_index].clone();
        writes.push(EmbeddingCacheWrite {
            nid: p.nid,
            unit_kind: p.unit_kind,
            unit_ordinal: p.unit_ordinal,
            split_part: p.split_part,
            split_total: p.split_total,
            truncated: p.truncated,
            input_hash: p.input_hash,
            vector: vector.clone(),
        });
        resolved.entry(p.nid).or_default().push(ResolvedEmbedding {
            vector,
            input_hash: p.input_hash,
            unit_kind: p.unit_kind,
            unit_ordinal: p.unit_ordinal,
            split_part: p.split_part,
            split_total: p.split_total,
            truncated: p.truncated,
        });
    }

    Ok(ResolvedEmbeddingBatch {
        embeddings: resolved,
        writes,
        embedder_version,
        provider_usage,
    })
}

fn validate_prepared_embedding_units(
    resolved: &HashMap<NodeId, Vec<ResolvedEmbedding>>,
    pending: &[PendingEmbedding],
) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    for (node_id, units) in resolved {
        for unit in units {
            if !seen.insert((*node_id, unit.unit_ordinal)) {
                anyhow::bail!(
                    "duplicate resolved embedding unit_ordinal={} for node {}",
                    unit.unit_ordinal,
                    node_id.to_hex()
                );
            }
        }
    }
    for unit in pending {
        if !seen.insert((unit.nid, unit.unit_ordinal)) {
            anyhow::bail!(
                "duplicate pending embedding unit_ordinal={} for node {}",
                unit.unit_ordinal,
                unit.nid.to_hex()
            );
        }
    }
    Ok(())
}

/// Persist computed embeddings as insert-if-absent, content-keyed rows of the embedding table
/// ([`OpenedSnapshot::write_embeddings_if_absent`]): the one write a shared-lock reader may make
/// (P10 governance (8)). A row another reader already stored for the same content is kept.
pub fn write_embedding_cache(
    snap: &OpenedSnapshot,
    embedder_version: &str,
    writes: &[EmbeddingCacheWrite],
) -> anyhow::Result<()> {
    if writes.is_empty() {
        return Ok(());
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let records = writes
        .iter()
        .map(|write| {
            (
                write.nid,
                EmbeddingRecord {
                    input_hash: write.input_hash,
                    embedder_version: embedder_version.to_string(),
                    input_policy_version: INPUT_POLICY_VERSION,
                    unit_kind: write.unit_kind,
                    unit_ordinal: write.unit_ordinal,
                    split_part: write.split_part,
                    split_total: write.split_total,
                    truncated: write.truncated,
                    vector: write.vector.clone(),
                    generated_at_unix: now,
                },
            )
        })
        .collect::<Vec<_>>();
    snap.write_embeddings_if_absent(&records)?;
    VerifiedUnitsCache::shared().invalidate_snapshot(snap, embedder_version);
    Ok(())
}

#[cfg(test)]
#[path = "../tests/cache_tests.rs"]
mod tests;
