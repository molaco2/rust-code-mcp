//! `build_codemap` algorithm core + the pre-build freshness check.
//!
//! Split out of `mod.rs` in PR 13. The BFS expand/score/prune pipeline and
//! its small private helpers (rank_referrer, prune_to_budget,
//! node_qualified_name, line_of_byte) all live here.
//!
//! `newest_source_mtime` is co-located because the tools-layer handler
//! invokes it as a pre-build diagnostic before calling `build_codemap`.
//!
//! Embedding rerank is *not* implemented here: this crate has no embedding
//! engine dependency. Callers that want embedding-aware scoring inject an
//! [`EmbeddingReranker`] via [`build_codemap_with_reranker`];
//! `rmc-graph-similarity` supplies the production implementation
//! (`EngineReranker`).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use rmc_graph_model::NodeId;
use rmc_graph_query::model::crate_target_kind_rank;
use rmc_graph_roles::{RoleFilter, RoleMap};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot, is_source_walk_excluded};

use crate::hierarchy::project_hierarchy;
use crate::model::{
    Codemap, CodemapEdge, CodemapNode, CodemapOptions, CodemapStats, EdgeKind, EmbeddingPolicy,
};
use crate::seeds::{canonical_node_id, node_admitted, resolve_override_seeds};
use crate::snippet::extract_snippet;

// `min_call_distance` previously walked outgoing callees from a candidate
// looking for a seed. That direction was wrong: `build_codemap`'s BFS
// expands from seeds outward (both directions), so the *correct* distance
// is the BFS depth at which the candidate was discovered. We track that
// directly during EXPAND in a `dist_from_seed: HashMap<NodeId, u32>` and
// read it in SCORE. No separate distance walk is needed.

/// Outcome of an [`EmbeddingReranker`] pass over the retained set.
#[derive(Debug, Default)]
pub struct RerankOutcome {
    /// Cosine similarity of each retained node's embedding against the
    /// prompt embedding. `None` when no prompt embedding was available
    /// (e.g. empty prompt); nodes without a cached/computed vector are
    /// simply absent from the map and score without an embedding term.
    pub similarity: Option<HashMap<NodeId, f32>>,
    /// Number of retained nodes with an embedding vector (cached or
    /// freshly computed). Reported as `CodemapStats.embedded_nodes`.
    pub embedded_nodes: usize,
    /// Embeddings newly computed (and persisted) during this call.
    /// Reported as `CodemapStats.embeddings_computed`.
    pub embeddings_computed: usize,
    /// Diagnostics to append to `Codemap.diagnostics`.
    pub diagnostics: Vec<String>,
}

/// Embedding-rerank hook for [`build_codemap_with_reranker`].
///
/// `ordered` is the retained set sorted by qualified name so the
/// implementation's cache-miss list is deterministic across runs. The
/// implementation must not hold a snapshot read transaction across its own
/// `.await` points (same hygiene rule the inline code followed).
pub trait EmbeddingReranker: Sync {
    fn rerank<'a>(
        &'a self,
        snap: &'a OpenedSnapshot,
        prompt: Option<&'a str>,
        ordered: &'a [NodeId],
        opts: &'a CodemapOptions,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<RerankOutcome>> + Send + 'a>>;
}

// ---------------------------------------------------------------------------
// Phase 5 — `build_codemap` algorithm core.
// ---------------------------------------------------------------------------

/// Algorithm-core entry point for the codemap MCP tool, without embedding
/// rerank. Equivalent to [`build_codemap_with_reranker`] with `None`.
pub async fn build_codemap(
    snap: &OpenedSnapshot,
    prompt: Option<&str>,
    override_seeds: Option<&[String]>,
    node_seeds: Option<&[(NodeId, f32)]>,
    opts: &CodemapOptions,
    pre_diagnostics: &[String],
) -> anyhow::Result<Codemap> {
    build_codemap_with_reranker(
        snap,
        prompt,
        override_seeds,
        node_seeds,
        opts,
        pre_diagnostics,
        None,
    )
    .await
}

/// Algorithm-core entry point for the codemap MCP tool.
///
/// The `tools::graph::codemap` adapter does prompt parsing and seed
/// resolution on the tools side: it snaps BM25 chunk hits to graph items via
/// `resolve_search_hits_to_node_scores`, fuses those with `semantic_search`
/// (KNN) hits, and hands this function a pre-resolved `(NodeId, score)` list.
/// Keeping `build_codemap` free of `crate::search`/embedding types makes the
/// algorithm easier to unit-test against an in-memory snapshot; it no longer
/// maps chunks to items itself.
///
/// Inputs:
/// - `prompt`: Some when the caller wants embedding-aware scoring; may be
///   None when `override_seeds` is supplied.
/// - `override_seeds`: qualified names resolved via
///   `OpenedSnapshot::lookup_by_qualified_name`. An empty slice is treated as
///   absent and falls through to `node_seeds`. Names that fail to resolve are
///   surfaced in `Codemap.diagnostics` rather than erroring out.
/// - `node_seeds`: pre-resolved `(NodeId, score)` seed list supplied by the
///   tools layer (BM25 snapped via `resolve_search_hits_to_node_scores`,
///   fused with `semantic_search` hits). Prompt seeds are capped by
///   `effective_prompt_seed_cap(opts)` (`0` when `max_nodes == 0`,
///   `top_k_seeds.min(max_nodes)` when `depth == 0`, or
///   `top_k_seeds.min((max_nodes / 2).max(1))` when `depth > 0`); the score
///   doubles as the per-node seed signal used in SCORE.
/// - `pre_diagnostics`: caller-supplied diagnostics to prepend onto the
///   returned `Codemap.diagnostics`. Used by the MCP handler to surface
///   pre-flight signals (e.g. snapshot staleness) without coupling the
///   algorithm core to filesystem I/O.
/// - `reranker`: optional embedding-rerank hook. When `None` and
///   `opts.embedding_policy != NoRerank`, a diagnostic is surfaced and
///   scoring falls back to graph/seed-score only.
#[allow(clippy::too_many_arguments)]
pub async fn build_codemap_with_reranker(
    snap: &OpenedSnapshot,
    prompt: Option<&str>,
    override_seeds: Option<&[String]>,
    node_seeds: Option<&[(NodeId, f32)]>,
    opts: &CodemapOptions,
    pre_diagnostics: &[String],
    reranker: Option<&dyn EmbeddingReranker>,
) -> anyhow::Result<Codemap> {
    let started = SystemTime::now();
    let mut diagnostics: Vec<String> = pre_diagnostics.to_vec();
    let roles = RoleMap::for_snapshot(snap)?;
    let role_filter = opts.role_filter();

    // ---------- 1. SEEDS ----------
    // The seed source is a pre-resolved `NodeId -> score` map supplied by the
    // tools layer (BM25 snapped to items + fused KNN hits); with
    // override_seeds there is no per-node seed signal at all. Canonicalizing
    // via `RoleMap` deduplicates compilation copies (`lib` + `lib@test`) and
    // filters by `role_filter` before seed capping, keeping `rank_referrer`
    // O(1).
    let (seed_scores, excluded_seed_count) = canonical_seed_scores(&roles, role_filter, node_seeds);

    let seeds: HashSet<NodeId> = match override_seeds {
        Some(names) if !names.is_empty() => {
            let resolved = resolve_override_seeds(snap, &roles, names, &mut diagnostics)?;
            if resolved.len() > opts.max_nodes {
                diagnostics.push(format!(
                    "explicit seeds ({}) exceed max_nodes ({}); all explicit seeds retained",
                    resolved.len(),
                    opts.max_nodes,
                ));
            }
            resolved
        }
        Some(_) | None => {
            // Cap prompt seeds against `max_nodes` (deterministic tiebreak by
            // NodeId) so prompt seeds never overflow `max_nodes` or starve BFS
            // when `depth > 0`.
            let effective_top_k = effective_prompt_seed_cap(opts);
            let mut scored: Vec<(NodeId, f32)> =
                seed_scores.iter().map(|(k, v)| (*k, *v)).collect();
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            let resolved: HashSet<NodeId> = scored
                .into_iter()
                .take(effective_top_k)
                .map(|(n, _)| n)
                .collect();
            if node_seeds.is_some() && seed_scores.is_empty() {
                if excluded_seed_count > 0 {
                    diagnostics.push(format!(
                        "all {excluded_seed_count} resolved seed item(s) were excluded by \
                         include_tests=false; pass include_tests=true to include tests"
                    ));
                } else if !diagnostics
                    .iter()
                    .any(|d| d.contains("include_tests=false"))
                {
                    diagnostics.push("no search hits resolved to graph items".to_string());
                }
            }
            resolved
        }
    };

    // ---------- 2. EXPAND (bounded BFS) ----------
    let mut retained: HashSet<NodeId> = seeds.clone();
    let mut frontier: HashSet<NodeId> = seeds.clone();
    // Distance from the nearest seed, in BFS-discovery order. Seeds are 0.
    // Populated as nodes enter `retained` so SCORE can read it without a
    // second graph walk.
    let mut dist_from_seed: HashMap<NodeId, u32> = HashMap::new();
    for &s in &seeds {
        dist_from_seed.insert(s, 0);
    }
    // `(from_rep, to_rep, kind)` -> weight. EdgeKind is Copy.
    let mut edges: HashMap<(NodeId, NodeId, EdgeKind), u32> = HashMap::new();

    {
        let rtxn = snap.read_txn()?;
        for d in 0..opts.depth {
            if frontier.is_empty() {
                break;
            }
            let next_dist = (d as u32) + 1;
            let mut next: HashSet<NodeId> = HashSet::new();
            // Deterministic iteration order over `frontier`.
            let mut ordered: Vec<NodeId> = frontier.iter().copied().collect();
            ordered.sort_by_key(|n| (node_qualified_name(snap, &rtxn, *n), *n));
            for n in ordered {
                for (target_id, kind) in
                    collect_outgoing_edges(snap, &rtxn, &roles, role_filter, &seeds, n)?
                {
                    edges.entry((n, target_id, kind)).or_insert(1);
                    if retained.insert(target_id) {
                        dist_from_seed.entry(target_id).or_insert(next_dist);
                        next.insert(target_id);
                    }
                }
                for (referrer, kinds) in collect_incoming_referrers(
                    snap,
                    &rtxn,
                    &roles,
                    role_filter,
                    &seed_scores,
                    n,
                    opts.max_incoming_per_node,
                )? {
                    for kind in kinds {
                        edges.entry((referrer, n, kind)).or_insert(1);
                    }
                    if retained.insert(referrer) {
                        dist_from_seed.entry(referrer).or_insert(next_dist);
                        next.insert(referrer);
                    }
                }
            }
            frontier = next;
        }
        // rtxn dropped at end of scope.
    }

    // ---------- 3. SCORE ----------
    // PHASE A — sync: seed-score normalization + BFS-distance proximity.
    let max_seed_score = seed_scores.values().copied().fold(0.0_f32, f32::max);
    let mut seed_norm: HashMap<NodeId, f32> = HashMap::with_capacity(retained.len());
    let mut graph_prox: HashMap<NodeId, f32> = HashMap::with_capacity(retained.len());
    for &nid in &retained {
        let raw = seed_scores.get(&nid).copied().unwrap_or(0.0);
        let norm = if max_seed_score > 0.0 {
            (raw / max_seed_score).clamp(0.0, 1.0)
        } else {
            0.0
        };
        seed_norm.insert(nid, norm);

        // BFS distance was recorded during EXPAND. Missing entries
        // (shouldn't happen for retained nodes) clamp to u32::MAX → 0.
        let dist = dist_from_seed.get(&nid).copied().unwrap_or(u32::MAX);
        let prox = if dist == u32::MAX {
            0.0
        } else {
            1.0 / (1.0 + dist as f32)
        };
        graph_prox.insert(nid, prox);
    }

    // PHASE B — embedding rerank (async, no txn held) via the injected
    // hook. The engine-dependent cache-read / prompt-embed / compute-missing
    // pipeline lives behind `EmbeddingReranker`; this crate only consumes
    // the resulting per-node similarity signal.
    let rerank: Option<RerankOutcome> = if opts.embedding_policy != EmbeddingPolicy::NoRerank {
        match reranker {
            Some(rr) => {
                // Order the retained set deterministically so the
                // reranker's cache-miss list is stable across runs.
                let ordered: Vec<NodeId> = {
                    let rtxn = snap.read_txn()?;
                    let mut v: Vec<NodeId> = retained.iter().copied().collect();
                    v.sort_by_key(|n| (node_qualified_name(snap, &rtxn, *n), *n));
                    v
                    // rtxn dropped before the await below.
                };
                let mut outcome = rr.rerank(snap, prompt, &ordered, opts).await?;
                diagnostics.append(&mut outcome.diagnostics);
                Some(outcome)
            }
            None => {
                diagnostics.push(
                    "embedding rerank requested, but no embedding reranker was provided (rmc-graph-similarity supplies one); using graph/BM25 scoring only".to_string(),
                );
                None
            }
        }
    } else {
        None
    };
    let (similarity, embedded_nodes, embeddings_computed) = match rerank {
        Some(o) => (o.similarity, o.embedded_nodes, o.embeddings_computed),
        None => (None, 0, 0),
    };

    // PHASE C — sync, combine signals.
    let mut relevance: HashMap<NodeId, f32> = HashMap::with_capacity(retained.len());
    for &nid in &retained {
        let bm = *seed_norm.get(&nid).unwrap_or(&0.0);
        let gp = *graph_prox.get(&nid).unwrap_or(&0.0);
        let emb_sim = similarity.as_ref().and_then(|m| m.get(&nid).copied());
        let r = match emb_sim {
            Some(s) => 0.40 * s + 0.35 * bm + 0.25 * gp,
            None => 0.60 * bm + 0.40 * gp,
        };
        relevance.insert(nid, r);
    }

    // ---------- 4. PRUNE ----------
    // Build a qualified-name map for the tie-break key so `prune_to_budget`
    // can stay snapshot-free and unit-testable. Seeds always survive
    // regardless of budget — that invariant lives in `prune_to_budget`.
    let qualified_names: HashMap<NodeId, String> = {
        let rtxn = snap.read_txn()?;
        retained
            .iter()
            .copied()
            .map(|nid| (nid, node_qualified_name(snap, &rtxn, nid)))
            .collect()
    };
    let final_set = prune_to_budget(
        &seeds,
        &retained,
        &relevance,
        &qualified_names,
        opts.max_nodes,
    );

    // Drop edges whose endpoints aren't both retained.
    edges.retain(|(from, to, _), _| final_set.contains(from) && final_set.contains(to));

    // ---------- 5. PROJECT ----------
    let (hierarchy, outline_order) = project_hierarchy(snap, &roles, &final_set)?;

    // ---------- 6. ASSEMBLE ----------
    let prompt_str = prompt.unwrap_or("").to_string();
    let snapshot_id = snap.graph_id().to_string();
    let generated_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Sort seeds deterministically by qualified name.
    let mut sorted_seeds: Vec<NodeId> = seeds.iter().copied().collect();
    {
        let rtxn = snap.read_txn()?;
        sorted_seeds.sort_by_key(|n| (node_qualified_name(snap, &rtxn, *n), *n));
    }

    // Build CodemapNode entries — sorted by qualified_name (with crate target
    // kind + NodeId tie-break so distinct items sharing a qualified name align
    // with `hierarchy` crate order). Populates the line number (item 3) and,
    // when `opts.include_snippets`, the snippet text (item 4). File reads are
    // cached so each file is touched at most once per call regardless of how
    // many retained nodes live in it.
    let mut nodes_out: Vec<CodemapNode> = Vec::with_capacity(final_set.len());
    {
        let rtxn = snap.read_txn()?;
        let mut ordered: Vec<NodeId> = final_set.iter().copied().collect();
        ordered.sort_by_key(|&n| node_sort_key(snap, &rtxn, &roles, n));
        let workspace = snap.workspace();
        let mut file_cache: HashMap<String, Option<String>> = HashMap::new();
        for nid in ordered {
            let Some(node) = snap.node(&rtxn, nid)? else {
                continue;
            };
            let line = match (&node.file, node.span) {
                (Some(file), Some((byte_start, _))) => line_of_byte(snap, file, byte_start),
                _ => None,
            };
            let snippet = if opts.include_snippets {
                match (&node.file, node.span) {
                    (Some(file), Some((byte_start, byte_end))) => {
                        extract_snippet(workspace, file, byte_start, byte_end, &mut file_cache)
                    }
                    _ => None,
                }
            } else {
                None
            };
            nodes_out.push(CodemapNode {
                id: nid,
                qualified_name: node.qualified_name.clone(),
                kind: node.kind,
                item_kind: node.item_kind,
                file: node.file.clone(),
                span: node.span,
                line,
                relevance: relevance.get(&nid).copied().unwrap_or(0.0),
                is_seed: seeds.contains(&nid),
                snippet,
            });
        }
    }

    // Build CodemapEdge list — sorted by (from_qn, to_qn).
    let mut edges_out: Vec<CodemapEdge> = edges
        .into_iter()
        .map(|((from, to, kind), weight)| CodemapEdge {
            from,
            to,
            kind,
            weight,
        })
        .collect();
    {
        let rtxn = snap.read_txn()?;
        edges_out.sort_by(|a, b| {
            let fa = node_qualified_name(snap, &rtxn, a.from);
            let fb = node_qualified_name(snap, &rtxn, b.from);
            fa.cmp(&fb)
                .then_with(|| {
                    let ta = node_qualified_name(snap, &rtxn, a.to);
                    let tb = node_qualified_name(snap, &rtxn, b.to);
                    ta.cmp(&tb)
                })
                .then_with(|| edge_kind_rank(a.kind).cmp(&edge_kind_rank(b.kind)))
                .then_with(|| a.from.cmp(&b.from))
                .then_with(|| a.to.cmp(&b.to))
        });
    }

    let stats = CodemapStats {
        seed_count: seeds.len(),
        node_count: nodes_out.len(),
        edge_count: edges_out.len(),
        embedded_nodes,
        embeddings_computed,
        total_ms: started.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0),
    };

    Ok(Codemap {
        prompt: prompt_str,
        snapshot_id,
        generated_at_unix,
        seeds: sorted_seeds,
        nodes: nodes_out,
        edges: edges_out,
        hierarchy,
        stats,
        diagnostics,
        outline_order,
    })
}

/// Canonicalize pre-resolved `(NodeId, score)` seed pairs to `RoleMap`
/// representatives, dropping nodes excluded by `role_filter` and retaining
/// the highest score when multiple compilation copies map to the same symbol.
///
/// Returns `(admitted_scores, excluded_canonical_count)`.
fn canonical_seed_scores(
    roles: &RoleMap,
    role_filter: RoleFilter,
    node_seeds: Option<&[(NodeId, f32)]>,
) -> (HashMap<NodeId, f32>, usize) {
    let mut scores: HashMap<NodeId, f32> = HashMap::new();
    let mut excluded: HashSet<NodeId> = HashSet::new();
    let Some(ns) = node_seeds else {
        return (scores, 0);
    };
    for &(nid, score) in ns {
        let rep = canonical_node_id(roles, nid);
        if !node_admitted(roles, role_filter, rep) {
            excluded.insert(rep);
            continue;
        }
        scores
            .entry(rep)
            .and_modify(|existing| *existing = existing.max(score))
            .or_insert(score);
    }
    (scores, excluded.len())
}

/// Collect deduplicated outgoing `(target_rep, kind)` edges across every
/// compilation copy of `node`, skipping self-loops and role-excluded targets
/// (except direct edges to explicitly admitted `seeds`), and sorting
/// deterministically.
fn collect_outgoing_edges(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    role_filter: RoleFilter,
    seeds: &HashSet<NodeId>,
    node: NodeId,
) -> anyhow::Result<Vec<(NodeId, EdgeKind)>> {
    let mut outgoing: HashSet<(NodeId, EdgeKind)> = HashSet::new();
    for copy in roles.copies_of(node) {
        for usage in snap.usages_for_consumer_function(rtxn, copy)? {
            let usage = usage?;
            let target_rep = canonical_node_id(roles, usage.target);
            if target_rep == node
                || (!node_admitted(roles, role_filter, target_rep) && !seeds.contains(&target_rep))
            {
                continue;
            }
            outgoing.insert((target_rep, reference_edge_kind(usage.reference_kind)));
        }
    }
    let mut ordered: Vec<(NodeId, EdgeKind)> = outgoing.into_iter().collect();
    ordered.sort_by_key(|(target, kind)| {
        (
            node_qualified_name(snap, rtxn, *target),
            edge_kind_rank(*kind),
            *target,
        )
    });
    Ok(ordered)
}

/// Collect incoming referrers across every compilation copy of `node`,
/// filtering by `role_filter` and aggregating deduplicated edge kinds per
/// canonical referrer `NodeId` BEFORE ranking and applying `max_incoming` so
/// filtered-out callers and duplicate copies never steal incoming slots.
fn collect_incoming_referrers(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    role_filter: RoleFilter,
    seed_scores: &HashMap<NodeId, f32>,
    node: NodeId,
    max_incoming: usize,
) -> anyhow::Result<Vec<(NodeId, Vec<EdgeKind>)>> {
    let mut by_referrer: HashMap<NodeId, HashSet<EdgeKind>> = HashMap::new();
    for copy in roles.copies_of(node) {
        for usage in snap.usages_for_target(rtxn, copy)? {
            let usage = usage?;
            let Some(referrer) = usage.consumer_function else {
                continue;
            };
            let referrer_rep = canonical_node_id(roles, referrer);
            if referrer_rep == node || !node_admitted(roles, role_filter, referrer_rep) {
                continue;
            }
            by_referrer
                .entry(referrer_rep)
                .or_default()
                .insert(reference_edge_kind(usage.reference_kind));
        }
    }
    let mut incoming: Vec<(NodeId, Vec<EdgeKind>)> = by_referrer
        .into_iter()
        .map(|(referrer, kinds)| {
            let mut sorted_kinds: Vec<EdgeKind> = kinds.into_iter().collect();
            sorted_kinds.sort_by_key(|kind| edge_kind_rank(*kind));
            (referrer, sorted_kinds)
        })
        .collect();
    incoming.sort_by_key(|(referrer, _)| {
        (rank_referrer(*referrer, seed_scores, snap, rtxn), *referrer)
    });
    incoming.truncate(max_incoming);
    Ok(incoming)
}

fn node_sort_key(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    roles: &RoleMap,
    nid: NodeId,
) -> (String, u8, Option<NodeId>, NodeId) {
    let node = snap.node(rtxn, nid).ok().flatten();
    let qn = node
        .as_ref()
        .map(|n| n.qualified_name.clone())
        .unwrap_or_default();
    let crate_rep = node
        .and_then(|n| n.crate_id)
        .map(|cid| roles.crate_representative(cid));
    let target_rank = crate_rep
        .and_then(|cid| snap.node(rtxn, cid).ok().flatten())
        .map(|krate| crate_target_kind_rank(krate.crate_target_kind.as_deref()))
        .unwrap_or(u8::MAX);
    (qn, target_rank, crate_rep, nid)
}

fn reference_edge_kind(kind: rmc_graph_model::ReferenceKind) -> EdgeKind {
    if kind.is_callable() {
        EdgeKind::Calls
    } else {
        EdgeKind::Uses
    }
}

fn edge_kind_rank(kind: EdgeKind) -> u8 {
    match kind {
        EdgeKind::Calls => 0,
        EdgeKind::Uses => 1,
        EdgeKind::Imports => 2,
        EdgeKind::Contains => 3,
    }
}

/// Deterministic ranking key for `referrers_of` results. Primary: negative
/// seed score (so higher score sorts first when using ascending `sort_by_key`).
/// Tiebreak: qualified name ascending.
fn rank_referrer(
    nid: NodeId,
    seed_scores: &HashMap<NodeId, f32>,
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
) -> (i32, String) {
    let s = seed_scores.get(&nid).copied().unwrap_or(0.0);
    let qn = snap
        .node(rtxn, nid)
        .ok()
        .flatten()
        .map(|n| n.qualified_name)
        .unwrap_or_default();
    (-((s * 1000.0) as i32), qn)
}

/// Effective prompt-derived seed cap bounded by `opts.max_nodes`.
///
/// Returns `0` when `opts.max_nodes == 0`. When `opts.depth == 0`, allows up to
/// `opts.top_k_seeds.min(opts.max_nodes)` seeds because BFS does not expand
/// neighbors. When `opts.depth > 0`, reserves BFS headroom via
/// `opts.top_k_seeds.min((opts.max_nodes / 2).max(1))` (keeping the default
/// `20` at `max_nodes = 80`).
#[must_use]
fn effective_prompt_seed_cap(opts: &CodemapOptions) -> usize {
    if opts.max_nodes == 0 {
        0
    } else if opts.depth == 0 {
        opts.top_k_seeds.min(opts.max_nodes)
    } else {
        opts.top_k_seeds.min((opts.max_nodes / 2).max(1))
    }
}

/// Cap `retained` to `max_nodes`, preserving seeds unconditionally.
///
/// **Invariant**: every NodeId in `seeds` survives, even when
/// `seeds.len() >= max_nodes` (which can occur for explicit `override_seeds`;
/// prompt-derived seeds are pre-bounded by [`effective_prompt_seed_cap`]). The
/// `max_nodes` budget governs only the number of *non-seed* nodes that may be
/// kept; if the seed count alone already meets or exceeds the budget, the
/// non-seed budget saturates to zero and the returned set equals `seeds`.
///
/// Non-seed nodes are ranked by (descending `relevance`, ascending
/// `qualified_names[nid]`) and the top `max_nodes - seeds.len()` are
/// kept. `qualified_names` is the snapshot-free lookup the caller built
/// from `node_qualified_name`; nodes missing from the map sort with an
/// empty string (which is fine — the snapshot would have returned the
/// same default).
fn prune_to_budget(
    seeds: &HashSet<NodeId>,
    retained: &HashSet<NodeId>,
    relevance: &HashMap<NodeId, f32>,
    qualified_names: &HashMap<NodeId, String>,
    max_nodes: usize,
) -> HashSet<NodeId> {
    let mut non_seed: Vec<NodeId> = retained
        .iter()
        .copied()
        .filter(|nid| !seeds.contains(nid))
        .collect();
    non_seed.sort_by(|a, b| {
        let ra = relevance.get(a).copied().unwrap_or(0.0);
        let rb = relevance.get(b).copied().unwrap_or(0.0);
        rb.partial_cmp(&ra)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let aq = qualified_names.get(a).map(String::as_str).unwrap_or("");
                let bq = qualified_names.get(b).map(String::as_str).unwrap_or("");
                aq.cmp(bq)
            })
            .then_with(|| a.cmp(b))
    });
    let budget = max_nodes.saturating_sub(seeds.len());
    let keep_non_seed: HashSet<NodeId> = non_seed.into_iter().take(budget).collect();
    // Seeds are always in `retained` by construction (EXPAND seeds them
    // before BFS), so we don't filter; the union below preserves all seeds.
    seeds.iter().copied().chain(keep_non_seed).collect()
}

pub(crate) fn node_qualified_name(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    nid: NodeId,
) -> String {
    snap.node(rtxn, nid)
        .ok()
        .flatten()
        .map(|n| n.qualified_name)
        .unwrap_or_default()
}

/// Resolve a byte offset within `workspace_relative_file` to a 1-indexed
/// source-line number. Uses `OpenedSnapshot::line_to_byte`, then binary-
/// searches for the largest offset `<= byte_start`. Returns `None` if the
/// offset table can't be built (file unreadable, content hash mismatch, etc.).
fn line_of_byte(
    snap: &OpenedSnapshot,
    workspace_relative_file: &str,
    byte_start: u32,
) -> Option<u32> {
    let table = snap.line_to_byte(workspace_relative_file).ok()?;
    // Largest index `i` such that `table[i] <= byte_start`.
    // `partition_point` returns the first index where the predicate is false,
    // so subtract one to get the last matching index.
    let pp = table.partition_point(|&off| off <= byte_start);
    if pp == 0 {
        // No entry satisfied the predicate, which only happens if `table` is
        // empty (line_to_byte always inserts a 0 first, so this is a
        // pathological fallthrough).
        None
    } else {
        Some(pp as u32) // (idx + 1) where idx = pp - 1.
    }
}

/// Walk `workspace_root` for `.rs` files within the workspace's package
/// source roots (via [`rmc_graph_store::workspace_source_roots`], falling
/// back to a whole-workspace walk excluding generated/tooling directories
/// when manifests cannot be read with certainty) and return the maximum
/// file `mtime` in seconds since the UNIX epoch.
///
/// Used by the `build_codemap` MCP handler to surface a "snapshot is
/// older than newest `.rs` file" diagnostic without forcing the user to
/// re-read the manifest by hand. Returns `None` if no `.rs` file is
/// reachable or every walk entry fails — in that case the caller should
/// skip the diagnostic rather than treat it as an error.
pub fn newest_source_mtime(workspace: &rmc_workspace_fs::WorkspaceFs) -> Option<u64> {
    let source_roots = rmc_graph_store::workspace_source_roots(workspace);
    let mut newest: Option<u64> = None;
    workspace
        .walk_bounded_skipping_symlinks(
            &rmc_workspace_fs::WorkspaceRel::root(),
            rmc_workspace_fs::TraversalLimits {
                max_visited_entries: 1_000_000,
                max_directories: 100_000,
                max_depth: 128,
                deadline: std::time::Duration::from_secs(5),
            },
            |path, identity| {
                let relative = path.to_path_buf();
                if identity.file_type() == rmc_workspace_fs::FileKind::Directory {
                    let excluded = is_source_walk_excluded(&relative)
                        || source_roots
                            .as_ref()
                            .is_some_and(|roots| !roots.descends(&relative));
                    return Ok(if excluded {
                        rmc_workspace_fs::WalkControl::SkipDirectory
                    } else {
                        rmc_workspace_fs::WalkControl::Continue
                    });
                }
                let is_rs = relative
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|ext| ext == "rs")
                    .unwrap_or(false);
                if !is_rs
                    || source_roots
                        .as_ref()
                        .is_some_and(|roots| !roots.admits_file(&relative))
                {
                    return Ok(rmc_workspace_fs::WalkControl::Continue);
                }
                let secs = identity.mtime_ns().max(0) as u64 / 1_000_000_000;
                newest = Some(match newest {
                    Some(prev) => prev.max(secs),
                    None => secs,
                });
                Ok(rmc_workspace_fs::WalkControl::Continue)
            },
        )
        .ok()?;
    newest
}

#[cfg(test)]
#[path = "../tests/build_tests.rs"]
mod tests;
