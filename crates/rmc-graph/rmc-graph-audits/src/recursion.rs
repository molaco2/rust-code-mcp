//! Phase 8 — `recursion_check`.
//!
//! Pure read-side query on the Layer 10 call graph data. Traces outgoing call
//! edges lazily via the typed caller-usage index (caller fn `NodeId` → `Usage`
//! records, one row per call site; the `Usage` record's `target` field is the
//! callee), verifying `SIGNATURES_BY_TARGET` eligibility on demand.
//!
//! When scoped to specific crates or admitted compilations, DFS starts strictly
//! from in-scope callables and expands outgoing edges on demand up to
//! `max_cycle_length` hops. Pruning skips `next < start` only when `next` is
//! also in scope (already explored as a DFS root), while always traversing
//! through out-of-scope nodes so cross-crate cycles with `v < u` are detected
//! and canonicalized identically to a full-workspace scan.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use anyhow::Result;

use rmc_graph_model::{ItemKind, NodeId, NodeKind, SourceFileId};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};

use crate::syntax::{
    SemanticIdentity, load_selected_compilation_ids, parallel_map_ordered, semantic_identity,
};

const PARALLEL_FILE_THRESHOLD: usize = 4;
const SMALL_CALLEE_LINEAR_CAP: usize = 16;

#[derive(Debug, Clone)]
pub struct RecursionOpts {
    pub crate_id_filter: Option<NodeId>,
    /// The compilations whose functions a cycle must touch, when the caller gives a set (the
    /// compilations that the role filter of a request admits).
    pub admitted: Option<BTreeSet<NodeId>>,
    pub max_cycle_length: usize,
}

#[derive(Debug, Clone)]
pub struct RecursionCycleInternal {
    pub fns: Vec<NodeId>,
    pub cycle_length: usize,
    pub direct_recursion: bool,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecursionAccessTrace {
    pub full_nodes_scans: usize,
    pub full_signatures_scans: usize,
    pub signature_lookups: BTreeSet<NodeId>,
    pub usage_lookups: BTreeSet<NodeId>,
    pub anchor_lookups: BTreeSet<NodeId>,
    pub node_lookups: BTreeSet<NodeId>,
}

#[derive(Clone, Copy)]
struct DfsBounds<'a> {
    start: NodeId,
    max_depth: usize,
    in_scope_filter: Option<&'a BTreeSet<NodeId>>,
    prune_lower_all: bool,
}

impl DfsBounds<'_> {
    fn should_prune(self, next: NodeId) -> bool {
        if next >= self.start {
            return false;
        }
        match self.in_scope_filter {
            Some(scope) => scope.contains(&next),
            None => self.prune_lower_all,
        }
    }
}

struct CycleSearchState {
    path: Vec<NodeId>,
    on_path: HashSet<NodeId>,
    canonical_set: HashSet<Vec<NodeId>>,
    canonical_cycles: Vec<Vec<NodeId>>,
}

impl CycleSearchState {
    fn with_capacity(max_depth: usize) -> Self {
        Self {
            path: Vec::with_capacity(max_depth),
            on_path: HashSet::with_capacity(max_depth),
            canonical_set: HashSet::new(),
            canonical_cycles: Vec::new(),
        }
    }
}

struct FileCallables {
    callables: Vec<NodeId>,
    #[cfg(test)]
    touched_nodes: Vec<NodeId>,
}

struct CallGraphCache<'a, 'b> {
    rtxn: &'a GraphReadTxn<'b>,
    /// Sorted keys of `SIGNATURES_BY_TARGET` in unscoped mode, avoiding per-node
    /// `rtxn.signature(id)` decodes during DFS. `None` in scoped mode.
    all_signature_targets: Option<&'a [NodeId]>,
    /// Nodes already confirmed to exist in `NODES_BY_ID` (the discovered in-scope set).
    known_nodes: Option<&'a BTreeSet<NodeId>>,
    adjacency: HashMap<NodeId, Rc<[NodeId]>>,
    empty: Rc<[NodeId]>,
    #[cfg(test)]
    trace: &'a mut RecursionAccessTrace,
}

impl<'a, 'b> CallGraphCache<'a, 'b> {
    fn new(
        rtxn: &'a GraphReadTxn<'b>,
        all_signature_targets: Option<&'a [NodeId]>,
        known_nodes: Option<&'a BTreeSet<NodeId>>,
        #[cfg(test)] trace: &'a mut RecursionAccessTrace,
    ) -> Self {
        Self {
            rtxn,
            all_signature_targets,
            known_nodes,
            adjacency: HashMap::new(),
            empty: Rc::from([]),
            #[cfg(test)]
            trace,
        }
    }

    fn is_eligible_caller(&mut self, caller: NodeId) -> Result<bool> {
        #[cfg(test)]
        self.trace.signature_lookups.insert(caller);
        if self.rtxn.signature(caller)?.is_none() {
            return Ok(false);
        }
        if self
            .known_nodes
            .is_some_and(|nodes| nodes.contains(&caller))
        {
            return Ok(true);
        }
        #[cfg(test)]
        self.trace.node_lookups.insert(caller);
        Ok(self.rtxn.node(caller)?.is_some())
    }

    fn outgoing(&mut self, caller: NodeId) -> Result<Rc<[NodeId]>> {
        if let Some(cached) = self.adjacency.get(&caller) {
            return Ok(Rc::clone(cached));
        }
        if let Some(targets) = self.all_signature_targets
            && targets.binary_search(&caller).is_err()
        {
            return Ok(Rc::clone(&self.empty));
        }
        #[cfg(test)]
        self.trace.usage_lookups.insert(caller);
        let mut callees: Vec<NodeId> = Vec::new();
        let mut seen_large: Option<HashSet<NodeId>> = None;
        let mut signature_checked = self.all_signature_targets.is_some();
        for entry in self.rtxn.usages_for_consumer_function(caller)? {
            let usage = entry?;
            if !usage.reference_kind.is_callable() {
                continue;
            }
            if !signature_checked {
                signature_checked = true;
                if !self.is_eligible_caller(caller)? {
                    let empty = Rc::clone(&self.empty);
                    self.adjacency.insert(caller, Rc::clone(&empty));
                    return Ok(empty);
                }
            }
            push_unique_callee(&mut callees, &mut seen_large, usage.target);
        }
        let edges = if callees.is_empty() {
            Rc::clone(&self.empty)
        } else {
            Rc::from(callees)
        };
        self.adjacency.insert(caller, Rc::clone(&edges));
        Ok(edges)
    }

    fn evict(&mut self, caller: NodeId) {
        self.adjacency.remove(&caller);
    }
}

fn push_unique_callee(
    callees: &mut Vec<NodeId>,
    seen_large: &mut Option<HashSet<NodeId>>,
    target: NodeId,
) {
    if callees.len() < SMALL_CALLEE_LINEAR_CAP {
        if !callees.contains(&target) {
            callees.push(target);
        }
        return;
    }
    let seen = seen_large.get_or_insert_with(|| callees.iter().copied().collect());
    if seen.insert(target) {
        callees.push(target);
    }
}

pub(crate) const HARD_CAP_CYCLE_LENGTH: usize = 12;
pub(crate) const DEFAULT_CYCLE_LENGTH: usize = 5;

pub fn clamp_cycle_length(requested: Option<usize>) -> usize {
    let n = requested.unwrap_or(DEFAULT_CYCLE_LENGTH);
    n.clamp(1, HARD_CAP_CYCLE_LENGTH)
}

/// Co-located sort order label for [`recursion_check`] (`15 I-13`).
pub const ORDER_BY: &str = "cycle_length_then_name";

pub fn recursion_check(
    snap: &OpenedSnapshot,
    opts: RecursionOpts,
) -> Result<Vec<RecursionCycleInternal>> {
    #[cfg(test)]
    let mut trace = RecursionAccessTrace::default();
    recursion_check_inner(
        snap,
        opts,
        #[cfg(test)]
        &mut trace,
    )
}

#[cfg(test)]
pub(crate) fn recursion_check_traced(
    snap: &OpenedSnapshot,
    opts: RecursionOpts,
) -> Result<(Vec<RecursionCycleInternal>, RecursionAccessTrace)> {
    let mut trace = RecursionAccessTrace::default();
    let cycles = recursion_check_inner(snap, opts, &mut trace)?;
    Ok((cycles, trace))
}

pub(crate) fn recursion_check_with_scoped_callables(
    snap: &OpenedSnapshot,
    scoped_callables: BTreeSet<NodeId>,
    max_cycle_length: usize,
) -> Result<Vec<RecursionCycleInternal>> {
    if max_cycle_length == 0 || scoped_callables.is_empty() {
        return Ok(Vec::new());
    }
    let rtxn = snap.read_txn()?;
    #[cfg(test)]
    let mut trace = RecursionAccessTrace::default();
    run_scoped_recursion(
        &rtxn,
        scoped_callables,
        max_cycle_length,
        #[cfg(test)]
        &mut trace,
    )
}

fn recursion_check_inner(
    snap: &OpenedSnapshot,
    opts: RecursionOpts,
    #[cfg(test)] trace: &mut RecursionAccessTrace,
) -> Result<Vec<RecursionCycleInternal>> {
    let rtxn = snap.read_txn()?;
    let narrowed = opts.crate_id_filter.is_some() || opts.admitted.is_some();
    if narrowed {
        let filtered_compilations =
            load_selected_compilation_ids(&rtxn, opts.crate_id_filter, opts.admitted.as_ref())?;
        if opts.max_cycle_length == 0 || filtered_compilations.is_empty() {
            return Ok(Vec::new());
        }
        let scoped_callables = discover_scoped_callables(
            snap,
            &rtxn,
            &filtered_compilations,
            #[cfg(test)]
            trace,
        )?;
        return run_scoped_recursion(
            &rtxn,
            scoped_callables,
            opts.max_cycle_length,
            #[cfg(test)]
            trace,
        );
    }
    if opts.max_cycle_length == 0 {
        return Ok(Vec::new());
    }
    run_unscoped_recursion(
        &rtxn,
        opts.max_cycle_length,
        #[cfg(test)]
        trace,
    )
}

fn discover_scoped_callables(
    snap: &OpenedSnapshot,
    rtxn: &GraphReadTxn<'_>,
    selected_compilations: &BTreeSet<NodeId>,
    #[cfg(test)] trace: &mut RecursionAccessTrace,
) -> Result<BTreeSet<NodeId>> {
    let mut selected_file_ids: Vec<SourceFileId> = Vec::new();
    for entry in rtxn.source_files()? {
        let (file_id, fact) = entry?;
        if fact
            .contexts
            .keys()
            .any(|crate_id| selected_compilations.contains(crate_id))
        {
            selected_file_ids.push(file_id);
        }
    }
    if selected_file_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let batches = if selected_file_ids.len() < PARALLEL_FILE_THRESHOLD {
        let mut out = Vec::with_capacity(selected_file_ids.len());
        for file_id in selected_file_ids {
            out.push(collect_file_callables(
                rtxn,
                file_id,
                selected_compilations,
            )?);
        }
        out
    } else {
        parallel_map_ordered(
            &selected_file_ids,
            || snap.read_txn(),
            |txn, &file_id| collect_file_callables(txn, file_id, selected_compilations),
        )?
    };
    let mut callables = BTreeSet::new();
    for batch in batches {
        callables.extend(batch.callables);
        #[cfg(test)]
        trace.node_lookups.extend(batch.touched_nodes);
    }
    Ok(callables)
}

fn collect_file_callables(
    txn: &GraphReadTxn<'_>,
    file_id: SourceFileId,
    selected_compilations: &BTreeSet<NodeId>,
) -> Result<FileCallables> {
    let mut callables = Vec::new();
    #[cfg(test)]
    let mut touched_nodes = Vec::new();
    for anchor in txn.anchors_for_source_file(file_id)? {
        let anchor = anchor?;
        for node_id in txn.nodes_for_source_anchor(anchor.id)? {
            let node_id = node_id?;
            #[cfg(test)]
            touched_nodes.push(node_id);
            let Some(node) = txn.node(node_id)? else {
                continue;
            };
            if node.kind == NodeKind::Item
                && node.item_kind.is_some_and(ItemKind::is_callable)
                && node
                    .crate_id
                    .is_some_and(|crate_id| selected_compilations.contains(&crate_id))
            {
                callables.push(node_id);
            }
        }
    }
    Ok(FileCallables {
        callables,
        #[cfg(test)]
        touched_nodes,
    })
}

fn run_scoped_recursion(
    rtxn: &GraphReadTxn<'_>,
    scoped_callables: BTreeSet<NodeId>,
    max_cycle_length: usize,
    #[cfg(test)] trace: &mut RecursionAccessTrace,
) -> Result<Vec<RecursionCycleInternal>> {
    if scoped_callables.is_empty() {
        return Ok(Vec::new());
    }
    let mut state = CycleSearchState::with_capacity(max_cycle_length);
    let mut cache = CallGraphCache::new(
        rtxn,
        None,
        Some(&scoped_callables),
        #[cfg(test)]
        trace,
    );

    for &start in &scoped_callables {
        let bounds = DfsBounds {
            start,
            max_depth: max_cycle_length,
            in_scope_filter: Some(&scoped_callables),
            prune_lower_all: false,
        };
        search_cycles_from_root(bounds, &mut cache, &mut state)?;
    }

    sort_cycles_by_original_dfs_order(&mut state.canonical_cycles, &cache.adjacency);
    drop(cache);
    coalesce_and_sort_cycles(
        rtxn,
        state.canonical_cycles,
        #[cfg(test)]
        trace,
    )
}

fn run_unscoped_recursion(
    rtxn: &GraphReadTxn<'_>,
    max_cycle_length: usize,
    #[cfg(test)] trace: &mut RecursionAccessTrace,
) -> Result<Vec<RecursionCycleInternal>> {
    #[cfg(test)]
    {
        trace.full_signatures_scans += 1;
    }
    let mut signature_targets: Vec<NodeId> = Vec::new();
    for entry in rtxn.signatures()? {
        let (target, _sig) = entry?;
        signature_targets.push(target);
    }
    if signature_targets.is_empty() {
        return Ok(Vec::new());
    }
    if !signature_targets.is_sorted() {
        signature_targets.sort_unstable();
    }

    let mut state = CycleSearchState::with_capacity(max_cycle_length);
    let mut cache = CallGraphCache::new(
        rtxn,
        Some(&signature_targets),
        None,
        #[cfg(test)]
        trace,
    );

    for &start in &signature_targets {
        let bounds = DfsBounds {
            start,
            max_depth: max_cycle_length,
            in_scope_filter: None,
            prune_lower_all: true,
        };
        search_cycles_from_root(bounds, &mut cache, &mut state)?;
        // Unscoped mode prunes all edges to `next < start`, so later roots never revisit `start`.
        cache.evict(start);
    }

    drop(cache);
    coalesce_and_sort_cycles(
        rtxn,
        state.canonical_cycles,
        #[cfg(test)]
        trace,
    )
}

fn search_cycles_from_root(
    bounds: DfsBounds<'_>,
    cache: &mut CallGraphCache<'_, '_>,
    state: &mut CycleSearchState,
) -> Result<()> {
    if cache.outgoing(bounds.start)?.is_empty() {
        return Ok(());
    }
    state.path.clear();
    state.on_path.clear();
    state.path.push(bounds.start);
    state.on_path.insert(bounds.start);
    let mut outgoing = |node: NodeId| cache.outgoing(node);
    let mut on_cycle = |cycle: &[NodeId]| {
        let canonical = canonicalize_cycle(cycle.to_vec());
        if state.canonical_set.insert(canonical.clone()) {
            state.canonical_cycles.push(canonical);
        }
    };
    dfs_bounded(
        bounds,
        &mut outgoing,
        &mut state.path,
        &mut state.on_path,
        &mut on_cycle,
    )?;
    state.path.clear();
    state.on_path.clear();
    Ok(())
}

fn dfs_bounded<E, F, OnCycle>(
    bounds: DfsBounds<'_>,
    outgoing: &mut F,
    path: &mut Vec<NodeId>,
    on_path: &mut HashSet<NodeId>,
    on_cycle: &mut OnCycle,
) -> Result<()>
where
    E: AsRef<[NodeId]>,
    F: FnMut(NodeId) -> Result<E>,
    OnCycle: FnMut(&[NodeId]),
{
    if path.len() > bounds.max_depth {
        return Ok(());
    }
    let current = *path.last().expect("path is non-empty");
    let callees = outgoing(current)?;
    for &next in callees.as_ref() {
        if next == bounds.start {
            on_cycle(path);
            continue;
        }
        if bounds.should_prune(next) || on_path.contains(&next) || path.len() >= bounds.max_depth {
            continue;
        }
        path.push(next);
        on_path.insert(next);
        dfs_bounded(bounds, outgoing, path, on_path, on_cycle)?;
        on_path.remove(&next);
        path.pop();
    }
    Ok(())
}

fn sort_cycles_by_original_dfs_order(
    cycles: &mut [Vec<NodeId>],
    adjacency: &HashMap<NodeId, Rc<[NodeId]>>,
) {
    if cycles.len() <= 1 {
        return;
    }
    cycles.sort_by(|left, right| compare_original_dfs_order(left, right, adjacency));
}

fn compare_original_dfs_order(
    left: &[NodeId],
    right: &[NodeId],
    adjacency: &HashMap<NodeId, Rc<[NodeId]>>,
) -> Ordering {
    left.first()
        .copied()
        .cmp(&right.first().copied())
        .then_with(|| {
            let min_len = left.len().min(right.len());
            for idx in 0..min_len {
                let left_next = left[(idx + 1) % left.len()];
                let right_next = right[(idx + 1) % right.len()];
                if left_next != right_next {
                    let edges = adjacency
                        .get(&left[idx])
                        .map(|slice| slice.as_ref())
                        .unwrap_or(&[]);
                    let left_pos = edges
                        .iter()
                        .position(|&id| id == left_next)
                        .unwrap_or(usize::MAX);
                    let right_pos = edges
                        .iter()
                        .position(|&id| id == right_next)
                        .unwrap_or(usize::MAX);
                    return left_pos.cmp(&right_pos);
                }
            }
            left.len().cmp(&right.len())
        })
}

fn coalesce_and_sort_cycles(
    rtxn: &GraphReadTxn<'_>,
    canonical_cycles: Vec<Vec<NodeId>>,
    #[cfg(test)] trace: &mut RecursionAccessTrace,
) -> Result<Vec<RecursionCycleInternal>> {
    if canonical_cycles.is_empty() {
        return Ok(Vec::new());
    }
    let mut semantic_identities: HashMap<NodeId, SemanticIdentity> = HashMap::new();
    let mut semantic_cycles: HashSet<Vec<SemanticIdentity>> = HashSet::new();
    let mut out: Vec<RecursionCycleInternal> = Vec::new();
    for cycle in canonical_cycles {
        let mut identity_cycle = Vec::with_capacity(cycle.len());
        for &id in &cycle {
            let identity = match semantic_identities.get(&id) {
                Some(&cached) => cached,
                None => {
                    #[cfg(test)]
                    trace.anchor_lookups.insert(id);
                    let computed = semantic_identity(rtxn, id)?;
                    semantic_identities.insert(id, computed);
                    computed
                }
            };
            identity_cycle.push(identity);
        }
        canonicalize_semantic_identity_cycle(&mut identity_cycle);
        if semantic_cycles.insert(identity_cycle) {
            let cycle_length = cycle.len();
            out.push(RecursionCycleInternal {
                direct_recursion: cycle_length == 1,
                cycle_length,
                fns: cycle,
            });
        }
    }

    let mut first_qnames: HashMap<NodeId, String> = HashMap::new();
    for cycle in &out {
        if let Some(&first_id) = cycle.fns.first()
            && !first_qnames.contains_key(&first_id)
        {
            #[cfg(test)]
            trace.node_lookups.insert(first_id);
            let qname = rtxn
                .node(first_id)?
                .map(|node| node.qualified_name)
                .unwrap_or_default();
            first_qnames.insert(first_id, qname);
        }
    }

    out.sort_by(|a, b| {
        a.cycle_length.cmp(&b.cycle_length).then_with(|| {
            let a_name = a
                .fns
                .first()
                .and_then(|id| first_qnames.get(id))
                .map(String::as_str)
                .unwrap_or_default();
            let b_name = b
                .fns
                .first()
                .and_then(|id| first_qnames.get(id))
                .map(String::as_str)
                .unwrap_or_default();
            a_name.cmp(b_name)
        })
    });

    Ok(out)
}

fn canonicalize_semantic_identity_cycle(identity: &mut [SemanticIdentity]) {
    if identity.len() <= 1 {
        return;
    }
    let min_idx = identity
        .iter()
        .enumerate()
        .min_by(|(_, left), (_, right)| left.cmp(right))
        .map(|(index, _)| index)
        .unwrap_or(0);
    identity.rotate_left(min_idx);
}

/// Find all simple cycles starting from `start` that return to `start` within
/// `max_depth` hops, following outgoing edges produced by `outgoing_edges`.
/// Returns each cycle as `Vec<NodeId>` ordered by visit (`cycle[0] == start`);
/// the closing edge back to `start` is implicit and not appended.
///
/// Pure test harness over the production [`dfs_bounded`] engine.
#[cfg(test)]
pub(crate) fn find_cycles_from<F>(
    start: NodeId,
    max_depth: usize,
    outgoing_edges: F,
) -> Vec<Vec<NodeId>>
where
    F: Fn(NodeId) -> Vec<NodeId>,
{
    if max_depth == 0 {
        return Vec::new();
    }
    let bounds = DfsBounds {
        start,
        max_depth,
        in_scope_filter: None,
        prune_lower_all: false,
    };
    let mut out: Vec<Vec<NodeId>> = Vec::new();
    let mut path: Vec<NodeId> = vec![start];
    let mut on_path: HashSet<NodeId> = HashSet::from([start]);
    let mut outgoing = |node: NodeId| Ok(outgoing_edges(node));
    let mut on_cycle = |cycle: &[NodeId]| out.push(cycle.to_vec());
    let _ = dfs_bounded(
        bounds,
        &mut outgoing,
        &mut path,
        &mut on_path,
        &mut on_cycle,
    );
    out
}

/// Rotate a cycle so its lowest-id `NodeId` (by lexicographic byte order)
/// comes first. Used for dedup: two cycles with the same canonical form are
/// the same cycle viewed from different starting nodes.
pub(crate) fn canonicalize_cycle(mut cycle: Vec<NodeId>) -> Vec<NodeId> {
    if cycle.len() <= 1 {
        return cycle;
    }
    let mut min_idx = 0usize;
    for (i, id) in cycle.iter().enumerate().skip(1) {
        if id.as_bytes() < cycle[min_idx].as_bytes() {
            min_idx = i;
        }
    }
    cycle.rotate_left(min_idx);
    cycle
}

pub fn enclosing_fn_qualified_names(
    snap: &OpenedSnapshot,
    cycle: &[NodeId],
) -> Result<Vec<String>> {
    let rtxn = snap.read_txn()?;
    enclosing_fn_qualified_names_in_txn(&rtxn, cycle)
}

pub(crate) fn enclosing_fn_qualified_names_in_txn(
    rtxn: &GraphReadTxn<'_>,
    cycle: &[NodeId],
) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(cycle.len());
    for id in cycle {
        let qn = rtxn
            .node(*id)?
            .map(|n| n.qualified_name)
            .unwrap_or_default();
        out.push(qn);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "../tests/recursion_tests.rs"]
mod tests;
