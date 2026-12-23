//! Scores grouped embedding units, caps edges, and builds paged similarity output.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};

use rmc_graph_model::{EmbeddingUnitKind, Node, NodeId, item_kind_display_label};
use rmc_graph_query::model::{
    SemanticOverlapScanStats, SemanticOverlapsOutput, SimilarityCluster, SimilarityItem,
    SimilarityPair,
};

use super::{
    ClusteringMode, NodeSeedGroup, OversizedClusterDropStats, SeedCtx, SemanticOverlapCostEstimate,
    SemanticOverlapScoringRequest,
};
use crate::model::MIN_CLUSTER_SIZE_DEFAULT;

pub(super) struct ScoredOverlaps {
    pub(super) output: SemanticOverlapsOutput,
    pub(super) oversized_cluster_drops: OversizedClusterDropStats,
}

#[cfg(test)]
pub(super) fn score_semantic_overlaps(
    request: SemanticOverlapScoringRequest,
) -> SemanticOverlapsOutput {
    score_semantic_overlaps_with_stats(request).output
}

pub(super) fn score_semantic_overlaps_with_stats(
    request: SemanticOverlapScoringRequest,
) -> ScoredOverlaps {
    let SemanticOverlapScoringRequest {
        mut seeds,
        mut scope,
        threshold,
        limit,
        offset,
        summary,
        max_cluster_size,
        output_mode,
        cross_crate_only,
        top_k_per_node,
        max_scored_pairs,
        max_emitted_edges,
        excluded_trivial_kind_count,
        include_trivial_kinds,
        min_cluster_size,
        cohesion_floor,
        clustering_mode,
        surface_exact_first,
    } = request;
    seeds.sort_by(compare_seed_ctx);
    let groups = group_seed_units(seeds);
    scope.seed_count = groups.len();

    let candidate_pair_count = count_node_pairs(&groups, cross_crate_only);
    let mut scan_stats = SemanticOverlapScanStats {
        candidate_pair_count,
        scored_pair_count: 0,
        unscored_pair_count: 0,
        threshold_match_count: 0,
        capped_edge_count: 0,
        emitted_edge_count: 0,
        dropped_edge_count: 0,
        max_scored_pairs,
        max_emitted_edges,
        top_k_per_node: (top_k_per_node > 0).then_some(top_k_per_node),
        truncated_by_scored_pair_cap: false,
        truncated_by_emitted_edge_cap: false,
        truncated_by_top_k: false,
        truncated_by_cap: false,
        excluded_trivial_kind_count,
        include_trivial_kinds,
    };

    // The best scored pair under the threshold: a result with no pair gives it, so that the
    // caller can choose a threshold that keeps pairs.
    let mut best_below: Option<(NodeId, NodeId, f32)> = None;
    // On-point slice 5 (defect `04 I-4`): the best pair under the threshold of each seed, so a
    // result with pairs can still explain a seed that has no edge.
    let node_best = NodeBest::new(groups.len());
    let mut edges = if cross_crate_only {
        let mut edges: Vec<(NodeId, NodeId, f32)> = Vec::new();
        for_each_node_pair_until(&groups, cross_crate_only, |i, j| {
            if scan_stats.scored_pair_count >= max_scored_pairs {
                scan_stats.truncated_by_scored_pair_cap = true;
                return false;
            }

            let a = &groups[i];
            let b = &groups[j];
            scan_stats.scored_pair_count += 1;

            let score = maxp_node_pair_score(a, b);
            if score < threshold {
                keep_best_edge(&mut best_below, canonical_scored_edge(a.id, b.id, score));
                node_best.offer(i, j, score);
                node_best.offer(j, i, score);
                return true;
            }
            scan_stats.threshold_match_count += 1;
            if max_emitted_edges == 0 {
                return true;
            }

            edges.push(canonical_scored_edge(a.id, b.id, score));
            if should_prune_edges(edges.len(), max_emitted_edges) {
                prune_edges_to_cap(&mut edges, max_emitted_edges);
            }
            true
        });
        edges
    } else {
        let scan = score_all_pairs_parallel(
            &groups,
            threshold,
            max_scored_pairs,
            max_emitted_edges,
            &node_best,
        );
        scan_stats.scored_pair_count = scan.scored_pair_count;
        scan_stats.threshold_match_count = scan.threshold_match_count;
        scan_stats.truncated_by_scored_pair_cap = scan.truncated_by_scored_pair_cap;
        best_below = scan.best_below;
        scan.edges
    };

    scan_stats.unscored_pair_count =
        candidate_pair_count.saturating_sub(scan_stats.scored_pair_count);
    sort_scored_edges(&mut edges);
    prune_edges_to_cap(&mut edges, max_emitted_edges);
    scan_stats.capped_edge_count = edges.len();
    scan_stats.truncated_by_emitted_edge_cap =
        scan_stats.threshold_match_count > scan_stats.capped_edge_count;

    let pre_top_k_edge_count = edges.len();
    // The seeds with an edge at or above the threshold.
    let with_edge: std::collections::HashSet<NodeId> =
        edges.iter().flat_map(|(a, b, _)| [*a, *b]).collect();
    let mut pairs = apply_top_k_per_node(edges, top_k_per_node);
    scan_stats.emitted_edge_count = pairs.len();
    scan_stats.truncated_by_top_k = pairs.len() < pre_top_k_edge_count;
    scan_stats.dropped_edge_count = scan_stats
        .threshold_match_count
        .saturating_sub(scan_stats.emitted_edge_count);
    scan_stats.truncated_by_cap = scan_stats.truncated_by_scored_pair_cap
        || scan_stats.truncated_by_emitted_edge_cap
        || scan_stats.truncated_by_top_k;
    sort_scored_edges(&mut pairs);
    let total_pair_count = pairs.len();

    let seed_index: HashMap<NodeId, &Node> =
        groups.iter().map(|group| (group.id, &group.node)).collect();
    let lookup_ref = |id: NodeId| -> Option<SimilarityItem> {
        seed_index
            .get(&id)
            .map(|node| node_to_similarity_item(id, node, summary))
    };
    // With no pair, the best pair of the scan; with pairs, the best pair of a seed that has no
    // edge (side `a` is that seed), when one exists.
    let best_below_threshold = if total_pair_count == 0 {
        best_below
    } else {
        node_best.best_of(
            (0..groups.len()).filter(|index| !with_edge.contains(&groups[*index].id)),
            &groups,
        )
    }
    .and_then(|(a, b, similarity)| {
        Some(SimilarityPair {
            a: lookup_ref(a)?,
            b: lookup_ref(b)?,
            similarity,
        })
    });

    let mut clusters = match clustering_mode {
        ClusteringMode::SingleLinkage => {
            build_clusters(&pairs, usize::MAX, min_cluster_size, lookup_ref)
        }
        ClusteringMode::CompleteLinkage => {
            build_cohesive_clusters(&pairs, usize::MAX, min_cluster_size, lookup_ref)
        }
    };
    let oversized_cluster_drops = filter_oversized_clusters(&mut clusters, max_cluster_size);
    // Cohesion-floor pruning (`families` purpose): drop clusters whose weakest
    // internal edge is below the floor.
    if let Some(floor) = cohesion_floor {
        clusters.retain(|cluster| cluster.min_similarity >= floor);
    }
    let total_cluster_count = clusters.len();

    let (pairs, clusters) = if output_mode == "pairs" {
        // `duplicate_pairs` surfaces exact / content-hash matches (==1.0) ahead
        // of merely-high-cosine pairs before paging.
        if surface_exact_first {
            sort_pairs_exact_first(&mut pairs);
        }
        let pair_refs: Vec<SimilarityPair> = pairs
            .into_iter()
            .skip(offset)
            .take(limit)
            .filter_map(|(a, b, similarity)| {
                Some(SimilarityPair {
                    a: lookup_ref(a)?,
                    b: lookup_ref(b)?,
                    similarity,
                })
            })
            .collect();
        (Some(pair_refs), None)
    } else {
        (
            None,
            Some(page_clusters_by_member_limit(clusters, offset, limit)),
        )
    };
    ScoredOverlaps {
        output: SemanticOverlapsOutput {
            scope,
            threshold,
            pair_count: total_pair_count,
            total_pair_count,
            total_cluster_count,
            offset,
            limit,
            summary,
            output_mode,
            scan_stats,
            pairs,
            clusters,
            best_below_threshold,
        },
        oversized_cluster_drops,
    }
}

fn filter_oversized_clusters(
    clusters: &mut Vec<SimilarityCluster>,
    max_cluster_size: usize,
) -> OversizedClusterDropStats {
    if max_cluster_size == 0 {
        return OversizedClusterDropStats::default();
    }
    let mut dropped_count = 0usize;
    let mut dropped_members = 0usize;
    let mut largest_dropped = 0usize;
    clusters.retain(|cluster| {
        if cluster.size <= max_cluster_size {
            true
        } else {
            dropped_count += 1;
            dropped_members += cluster.size;
            largest_dropped = largest_dropped.max(cluster.size);
            false
        }
    });
    if dropped_count == 0 {
        return OversizedClusterDropStats::default();
    }
    OversizedClusterDropStats {
        max_cluster_size,
        dropped_oversized_cluster_count: dropped_count,
        dropped_oversized_member_count: dropped_members,
        largest_dropped_cluster_size: largest_dropped,
    }
}

/// The best score under the threshold of each seed (by its index in the groups), with its
/// partner. A slot packs the score's order-preserving bits over the inverted partner index, so a
/// larger slot is a better pair (a higher score, then the smaller partner index) and one
/// `fetch_max` keeps it, in the serial and the parallel scans alike. A slot of 0 is empty.
pub(super) struct NodeBest(Vec<std::sync::atomic::AtomicU64>);

impl NodeBest {
    pub(super) fn new(len: usize) -> Self {
        Self(
            (0..len)
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect(),
        )
    }

    /// Offer `score` as the pair of `node` with `partner`.
    pub(super) fn offer(&self, node: usize, partner: usize, score: f32) {
        use std::sync::atomic::Ordering::Relaxed;
        if score.is_nan() {
            return;
        }
        let Ok(partner) = u32::try_from(partner) else {
            return;
        };
        let packed = (u64::from(sortable_bits(score)) << 32) | u64::from(u32::MAX - partner);
        let slot = &self.0[node];
        if slot.load(Relaxed) < packed {
            slot.fetch_max(packed, Relaxed);
        }
    }

    /// The best pair of the seeds `indices`: (the seed, its partner, the score), or `None` when
    /// none of them was scored.
    pub(super) fn best_of(
        &self,
        indices: impl Iterator<Item = usize>,
        groups: &[NodeSeedGroup],
    ) -> Option<(NodeId, NodeId, f32)> {
        use std::sync::atomic::Ordering::Relaxed;
        let (packed, node) = indices
            .map(|index| (self.0[index].load(Relaxed), index))
            .filter(|(packed, _)| *packed != 0)
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)))?;
        let partner = (u32::MAX - (packed & 0xFFFF_FFFF) as u32) as usize;
        let score = from_sortable_bits((packed >> 32) as u32);
        Some((groups[node].id, groups.get(partner)?.id, score))
    }
}

/// The bits of `value` as an unsigned key in the order of the floats.
fn sortable_bits(value: f32) -> u32 {
    let bits = value.to_bits();
    if bits & 0x8000_0000 != 0 {
        !bits
    } else {
        bits | 0x8000_0000
    }
}

fn from_sortable_bits(key: u32) -> f32 {
    f32::from_bits(if key & 0x8000_0000 != 0 {
        key & 0x7FFF_FFFF
    } else {
        !key
    })
}

/// Keep the stronger of `best` and `edge`: the higher score, then the smaller ids, so that the
/// serial and the parallel scans keep the same pair.
fn keep_best_edge(best: &mut Option<(NodeId, NodeId, f32)>, edge: (NodeId, NodeId, f32)) {
    let stronger = match best {
        None => true,
        Some(current) => edge
            .2
            .total_cmp(&current.2)
            .then_with(|| (current.0, current.1).cmp(&(edge.0, edge.1)))
            .is_gt(),
    };
    if stronger {
        *best = Some(edge);
    }
}

pub(super) fn count_seed_nodes(seeds: &[SeedCtx]) -> usize {
    seeds
        .iter()
        .map(|seed| seed.id)
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn group_seed_units(seeds: Vec<SeedCtx>) -> Vec<NodeSeedGroup> {
    let mut groups: BTreeMap<NodeId, NodeSeedGroup> = BTreeMap::new();
    for seed in seeds {
        groups
            .entry(seed.id)
            .or_insert_with(|| NodeSeedGroup {
                id: seed.id,
                node: seed.node.clone(),
                units: Vec::new(),
            })
            .units
            .push(seed);
    }
    let mut groups: Vec<NodeSeedGroup> = groups.into_values().collect();
    for group in &mut groups {
        group.units.sort_by(compare_seed_ctx);
        for unit in &mut group.units {
            normalize_unit_vector(&mut unit.cached_vec);
        }
    }
    groups
}

pub(super) fn estimate_seed_cost(
    seeds: &[(NodeId, Node)],
    cross_crate_only: bool,
) -> SemanticOverlapCostEstimate {
    SemanticOverlapCostEstimate {
        seed_count: seeds.len(),
        candidate_pair_count: count_pairs_by_crate_ids(
            seeds.len(),
            seeds.iter().map(|(_, node)| node.crate_id),
            cross_crate_only,
        ),
    }
}

fn count_node_pairs(groups: &[NodeSeedGroup], cross_crate_only: bool) -> usize {
    count_pairs_by_crate_ids(
        groups.len(),
        groups.iter().map(|group| group.node.crate_id),
        cross_crate_only,
    )
}

fn count_pairs_by_crate_ids<I>(seed_count: usize, crate_ids: I, cross_crate_only: bool) -> usize
where
    I: IntoIterator<Item = Option<NodeId>>,
{
    if !cross_crate_only {
        return pair_count(seed_count);
    }
    let mut by_crate: HashMap<Option<NodeId>, usize> = HashMap::new();
    for crate_id in crate_ids {
        *by_crate.entry(crate_id).or_default() += 1;
    }

    let mut seen = 0usize;
    let mut total = 0usize;
    for count in by_crate.into_values() {
        total = total.saturating_add(count.saturating_mul(seen));
        seen = seen.saturating_add(count);
    }
    total
}

fn for_each_node_pair_until<F>(
    groups: &[NodeSeedGroup],
    cross_crate_only: bool,
    mut visit: F,
) -> bool
where
    F: FnMut(usize, usize) -> bool,
{
    if !cross_crate_only {
        for i in 0..groups.len() {
            for j in (i + 1)..groups.len() {
                if !visit(i, j) {
                    return false;
                }
            }
        }
        return true;
    }

    let mut by_crate: BTreeMap<Option<NodeId>, Vec<usize>> = BTreeMap::new();
    for (index, group) in groups.iter().enumerate() {
        by_crate.entry(group.node.crate_id).or_default().push(index);
    }
    let buckets: Vec<Vec<usize>> = by_crate.into_values().collect();
    for left_index in 0..buckets.len() {
        for right_index in (left_index + 1)..buckets.len() {
            for &left in &buckets[left_index] {
                for &right in &buckets[right_index] {
                    if !visit(left, right) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Pairs of an all-item scan, scored in parallel row blocks.
struct ParallelPairScan {
    edges: Vec<(NodeId, NodeId, f32)>,
    scored_pair_count: usize,
    threshold_match_count: usize,
    truncated_by_scored_pair_cap: bool,
    /// The best scored pair under the threshold (see [`keep_best_edge`]).
    best_below: Option<(NodeId, NodeId, f32)>,
}

/// Rows in one parallel work block. A block keeps its own capped edge list, so the memory of a
/// scan stays bounded by `blocks × 2 × max_emitted_edges`, whatever the seed count.
const PAIR_SCAN_ROWS_PER_BLOCK: usize = 32;

/// Score the pairs `(i, j)` with `i < j` in row-major order, as the serial scan does, but stop at
/// `max_scored_pairs` exactly: the scan scores the same first pairs, so the scored count, the
/// threshold matches, and the kept edges are the same as a serial scan of that prefix. Each row
/// block keeps its strongest edges with the same cap and order rule; the final cap of the caller
/// then keeps the global strongest edges.
fn score_all_pairs_parallel(
    groups: &[NodeSeedGroup],
    threshold: f32,
    max_scored_pairs: usize,
    max_emitted_edges: usize,
    node_best: &NodeBest,
) -> ParallelPairScan {
    use rayon::prelude::*;

    let len = groups.len();
    let total_pairs = pair_count(len);
    let budget = total_pairs.min(max_scored_pairs);
    // The last scored pair of each row: `row_end[i]` is the exclusive end of `j` in row `i`.
    let mut row_ends = Vec::with_capacity(len);
    let mut remaining = budget;
    for i in 0..len {
        let row_pairs = len - 1 - i;
        let take = row_pairs.min(remaining);
        row_ends.push(i + 1 + take);
        remaining -= take;
    }
    let rows: Vec<usize> = (0..len).filter(|&i| row_ends[i] > i + 1).collect();
    let blocks = rows
        .par_chunks(PAIR_SCAN_ROWS_PER_BLOCK)
        .map(|block| {
            let mut edges: Vec<(NodeId, NodeId, f32)> = Vec::new();
            let mut matches = 0usize;
            let mut best_below = None;
            for &i in block {
                let a = &groups[i];
                for (j, b) in groups.iter().enumerate().take(row_ends[i]).skip(i + 1) {
                    let score = maxp_node_pair_score(a, b);
                    if score < threshold {
                        keep_best_edge(&mut best_below, canonical_scored_edge(a.id, b.id, score));
                        node_best.offer(i, j, score);
                        node_best.offer(j, i, score);
                        continue;
                    }
                    matches += 1;
                    if max_emitted_edges == 0 {
                        continue;
                    }
                    edges.push(canonical_scored_edge(a.id, b.id, score));
                    if should_prune_edges(edges.len(), max_emitted_edges) {
                        prune_edges_to_cap(&mut edges, max_emitted_edges);
                    }
                }
            }
            (matches, edges, best_below)
        })
        .collect::<Vec<_>>();
    let mut edges = Vec::new();
    let mut threshold_match_count = 0usize;
    let mut best_below = None;
    for (matches, block_edges, block_best) in blocks {
        threshold_match_count += matches;
        edges.extend(block_edges);
        if should_prune_edges(edges.len(), max_emitted_edges) {
            prune_edges_to_cap(&mut edges, max_emitted_edges);
        }
        if let Some(edge) = block_best {
            keep_best_edge(&mut best_below, edge);
        }
    }
    ParallelPairScan {
        edges,
        scored_pair_count: budget,
        threshold_match_count,
        truncated_by_scored_pair_cap: total_pairs > max_scored_pairs,
        best_below,
    }
}

/// Unit vectors of every seed, scaled to length 1 one time, so that a pair score is a dot
/// product. A zero vector stays zero and scores 0, as `cosine` does.
fn normalize_unit_vector(vector: &mut [f32]) {
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > 0.0 && norm.is_finite() {
        for value in vector.iter_mut() {
            *value /= norm;
        }
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn maxp_node_pair_score(a: &NodeSeedGroup, b: &NodeSeedGroup) -> f32 {
    let mut best = f32::NEG_INFINITY;
    for a_unit in &a.units {
        for b_unit in &b.units {
            let score = if a_unit.input_hash == b_unit.input_hash {
                1.0
            } else {
                dot(&a_unit.cached_vec, &b_unit.cached_vec)
            };
            if score.total_cmp(&best).is_gt() {
                best = score;
            }
        }
    }
    best
}

pub(super) fn compare_seed_ctx(a: &SeedCtx, b: &SeedCtx) -> Ordering {
    a.id.cmp(&b.id)
        .then_with(|| a.unit_ordinal.cmp(&b.unit_ordinal))
        .then_with(|| unit_kind_rank(a.unit_kind).cmp(&unit_kind_rank(b.unit_kind)))
        .then_with(|| a.split_part.cmp(&b.split_part))
        .then_with(|| a.split_total.cmp(&b.split_total))
        .then_with(|| a.truncated.cmp(&b.truncated))
}

fn unit_kind_rank(kind: EmbeddingUnitKind) -> u8 {
    match kind {
        EmbeddingUnitKind::Body => 0,
        EmbeddingUnitKind::Signature => 1,
        EmbeddingUnitKind::ContainerSummary => 2,
        EmbeddingUnitKind::SplitBody => 3,
    }
}

fn pair_count(len: usize) -> usize {
    let count = (len as u128 * len.saturating_sub(1) as u128) / 2;
    count.min(usize::MAX as u128) as usize
}

fn canonical_scored_edge(a: NodeId, b: NodeId, score: f32) -> (NodeId, NodeId, f32) {
    if a <= b { (a, b, score) } else { (b, a, score) }
}

fn should_prune_edges(len: usize, cap: usize) -> bool {
    cap > 0 && len > cap.saturating_mul(2)
}

fn prune_edges_to_cap(edges: &mut Vec<(NodeId, NodeId, f32)>, cap: usize) {
    if edges.len() <= cap {
        return;
    }
    sort_scored_edges(edges);
    edges.truncate(cap);
}

fn apply_top_k_per_node(
    edges: Vec<(NodeId, NodeId, f32)>,
    top_k_per_node: usize,
) -> Vec<(NodeId, NodeId, f32)> {
    if top_k_per_node == 0 {
        return edges;
    }

    let mut counts: HashMap<NodeId, usize> = HashMap::new();
    let mut kept = Vec::with_capacity(edges.len());
    for edge in edges {
        let a_count = counts.get(&edge.0).copied().unwrap_or(0);
        let b_count = counts.get(&edge.1).copied().unwrap_or(0);
        if a_count >= top_k_per_node || b_count >= top_k_per_node {
            continue;
        }
        counts.insert(edge.0, a_count + 1);
        counts.insert(edge.1, b_count + 1);
        kept.push(edge);
    }
    kept
}

fn sort_scored_edges(edges: &mut [(NodeId, NodeId, f32)]) {
    edges.sort_by(compare_scored_edges);
}

/// Stable-sort pairs so exact / content-hash matches (similarity == 1.0) come
/// first, then by the usual descending-score, ascending-id order. Used by the
/// `duplicate_pairs` purpose so the strongest "definitely duplicate" signal is
/// at the top of the page regardless of how many high-cosine pairs follow.
fn sort_pairs_exact_first(pairs: &mut [(NodeId, NodeId, f32)]) {
    pairs.sort_by(|a, b| {
        is_exact_match(b.2)
            .cmp(&is_exact_match(a.2))
            .then_with(|| compare_scored_edges(a, b))
    });
}

fn is_exact_match(similarity: f32) -> bool {
    similarity >= 1.0
}

fn compare_scored_edges(a: &(NodeId, NodeId, f32), b: &(NodeId, NodeId, f32)) -> Ordering {
    b.2.total_cmp(&a.2)
        .then_with(|| a.0.cmp(&b.0))
        .then_with(|| a.1.cmp(&b.1))
}

pub(super) fn node_to_similarity_item(id: NodeId, node: &Node, summary: bool) -> SimilarityItem {
    SimilarityItem {
        qualified_name: node.qualified_name.clone(),
        item_kind: node
            .item_kind
            .map(|kind| item_kind_display_label(kind).to_string()),
        file: if summary {
            None
        } else {
            Some(node.file.clone().unwrap_or_default())
        },
        span: if summary {
            None
        } else {
            Some(node.span.unwrap_or((0, 0)))
        },
        node_id: Some(id),
    }
}

pub(super) fn build_clusters<F>(
    edges: &[(NodeId, NodeId, f32)],
    max_members: usize,
    min_cluster_size: usize,
    lookup: F,
) -> Vec<SimilarityCluster>
where
    F: Fn(NodeId) -> Option<SimilarityItem>,
{
    build_clusters_with(
        edges,
        max_members,
        min_cluster_size,
        ClusteringMode::SingleLinkage,
        lookup,
    )
}

/// Deterministic complete-linkage agglomerative clustering over the admitted edge map
/// (`score >= threshold`). Two clusters `A` and `B` merge iff every cross-pair `(u ∈ A, v ∈ B)`
/// exists in the admitted edge map, always merging the compatible pair with the highest minimum
/// cross-pair similarity first. Merges are unbounded by `max_cluster_size` during clique formation
/// so true oversized cliques are still recorded by `filter_oversized_clusters`.
pub(super) fn build_cohesive_clusters<F>(
    edges: &[(NodeId, NodeId, f32)],
    max_members: usize,
    min_cluster_size: usize,
    lookup: F,
) -> Vec<SimilarityCluster>
where
    F: Fn(NodeId) -> Option<SimilarityItem>,
{
    build_clusters_with(
        edges,
        max_members,
        min_cluster_size,
        ClusteringMode::CompleteLinkage,
        lookup,
    )
}

fn build_clusters_with<F>(
    edges: &[(NodeId, NodeId, f32)],
    max_members: usize,
    min_cluster_size: usize,
    mode: ClusteringMode,
    lookup: F,
) -> Vec<SimilarityCluster>
where
    F: Fn(NodeId) -> Option<SimilarityItem>,
{
    let (nodes, edge_scores) = collect_sorted_nodes_and_edges(edges);
    if nodes.is_empty() {
        return Vec::new();
    }
    let groups = match mode {
        ClusteringMode::SingleLinkage => merge_single_linkage(nodes.len(), &edge_scores),
        ClusteringMode::CompleteLinkage => merge_complete_linkage(nodes.len(), &edge_scores),
    };
    let min_cluster_size = min_cluster_size.max(MIN_CLUSTER_SIZE_DEFAULT);
    let kept: Vec<Vec<usize>> = groups
        .into_iter()
        .filter(|group| group.len() >= min_cluster_size)
        .collect();
    let mut node_group = vec![None; nodes.len()];
    for (idx, group) in kept.iter().enumerate() {
        for &node in group {
            node_group[node] = Some(idx);
        }
    }
    let mut scores_by_group: Vec<Vec<f32>> = vec![Vec::new(); kept.len()];
    for (&(u, v), &score) in &edge_scores {
        if let (Some(gu), Some(gv)) = (node_group[u], node_group[v])
            && gu == gv
        {
            scores_by_group[gu].push(score);
        }
    }
    let mut clusters = Vec::with_capacity(kept.len());
    for (mut group, scores) in kept.into_iter().zip(scores_by_group) {
        if scores.is_empty() {
            continue;
        }
        let avg_similarity = scores.iter().sum::<f32>() / scores.len() as f32;
        let min_similarity = scores.iter().copied().fold(f32::INFINITY, f32::min);
        group.sort_unstable();
        let size = group.len();
        let truncated = size > max_members;
        let members = group
            .into_iter()
            .take(max_members.min(size))
            .filter_map(|i| lookup(nodes[i]))
            .collect();
        clusters.push(SimilarityCluster {
            members,
            avg_similarity,
            min_similarity,
            size,
            truncated,
        });
    }
    clusters.sort_by(|a, b| {
        b.avg_similarity
            .partial_cmp(&a.avg_similarity)
            .unwrap_or(Ordering::Equal)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| {
                b.min_similarity
                    .partial_cmp(&a.min_similarity)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| {
                fn first(c: &SimilarityCluster) -> &str {
                    c.members.first().map_or("", |m| m.qualified_name.as_str())
                }
                first(a).cmp(first(b))
            })
    });
    clusters
}

fn collect_sorted_nodes_and_edges(
    edges: &[(NodeId, NodeId, f32)],
) -> (Vec<NodeId>, BTreeMap<(usize, usize), f32>) {
    let mut nodes: Vec<NodeId> = edges
        .iter()
        .filter(|&&(a, b, score)| a != b && score.is_finite())
        .flat_map(|&(a, b, _)| [a, b])
        .collect();
    nodes.sort_unstable();
    nodes.dedup();
    let index_of: HashMap<NodeId, usize> =
        nodes.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let mut edge_scores = BTreeMap::new();
    for &(a, b, score) in edges {
        if a == b || !score.is_finite() {
            continue;
        }
        let (ai, bi) = (index_of[&a], index_of[&b]);
        let key = (ai.min(bi), ai.max(bi));
        edge_scores
            .entry(key)
            .and_modify(|existing: &mut f32| *existing = existing.max(score))
            .or_insert(score);
    }
    (nodes, edge_scores)
}

fn merge_single_linkage(
    node_count: usize,
    edge_scores: &BTreeMap<(usize, usize), f32>,
) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..node_count).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for &(u, v) in edge_scores.keys() {
        let (ru, rv) = (find(&mut parent, u), find(&mut parent, v));
        if ru != rv {
            parent[ru] = rv;
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..node_count {
        groups.entry(find(&mut parent, i)).or_default().push(i);
    }
    groups.into_values().collect()
}

fn merge_complete_linkage(
    node_count: usize,
    edge_scores: &BTreeMap<(usize, usize), f32>,
) -> Vec<Vec<usize>> {
    let mut members: Vec<Vec<usize>> = (0..node_count).map(|i| vec![i]).collect();
    let mut min_node: Vec<usize> = (0..node_count).collect();
    let mut active = vec![true; node_count];
    let mut adj: Vec<HashMap<usize, f32>> = vec![HashMap::new(); node_count];
    let mut heap = BinaryHeap::with_capacity(edge_scores.len());

    for (&(u, v), &score) in edge_scores {
        adj[u].insert(v, score);
        adj[v].insert(u, score);
        heap.push((sortable_bits(score), Reverse(u), Reverse(v), u, v));
    }

    while let Some((_, _, _, a, b)) = heap.pop() {
        if !active[a] || !active[b] {
            continue;
        }
        active[a] = false;
        active[b] = false;
        let ab = members.len();
        let mut merged = std::mem::take(&mut members[a]);
        merged.extend(std::mem::take(&mut members[b]));
        let ab_min = min_node[a].min(min_node[b]);
        members.push(merged);
        min_node.push(ab_min);
        active.push(true);

        let (small, large) = match (std::mem::take(&mut adj[a]), std::mem::take(&mut adj[b])) {
            (x, y) if x.len() <= y.len() => (x, y),
            (x, y) => (y, x),
        };
        let mut adj_ab = HashMap::new();
        for (c, s1) in small {
            if !active[c] {
                continue;
            }
            if let Some(&s2) = large.get(&c) {
                let score = s1.min(s2);
                adj_ab.insert(c, score);
                adj[c].insert(ab, score);
                let (lo, hi) = (ab_min.min(min_node[c]), ab_min.max(min_node[c]));
                heap.push((sortable_bits(score), Reverse(lo), Reverse(hi), ab, c));
            }
        }
        adj.push(adj_ab);
    }

    active
        .into_iter()
        .enumerate()
        .filter_map(|(cid, on)| on.then(|| std::mem::take(&mut members[cid])))
        .collect()
}

/// One page of whole clusters: skip `offset` clusters, then take clusters while their members fit
/// in `member_limit`. A cluster is never cut, because the next page starts at the next cluster and
/// a cut cluster's other members would be on no page. The first cluster of a page comes whole also
/// when it alone has more members than the limit (`max_cluster_size` bounds it).
pub(super) fn page_clusters_by_member_limit(
    clusters: Vec<SimilarityCluster>,
    offset: usize,
    member_limit: usize,
) -> Vec<SimilarityCluster> {
    let mut remaining = member_limit;
    let mut paged = Vec::new();
    for cluster in clusters.into_iter().skip(offset) {
        if remaining == 0 || (!paged.is_empty() && cluster.members.len() > remaining) {
            break;
        }
        remaining = remaining.saturating_sub(cluster.members.len());
        paged.push(cluster);
    }
    paged
}

#[cfg(test)]
#[path = "../tests/semantic_scoring_tests.rs"]
mod tests;
