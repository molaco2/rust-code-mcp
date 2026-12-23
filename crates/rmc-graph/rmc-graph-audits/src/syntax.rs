use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result};
use rmc_graph_model::{
    AnchorKind, CoverageKey, CoverageState, ItemKind, Node, NodeId, NodeKind, ResolutionGap,
    ResolutionGapKind, ResolutionScope, RustEdition, SemanticCapability, SourceAnchorId,
    SourceFileId, Usage,
};
use rmc_graph_query::model::AuditUncertainty;
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};
use rmc_workspace_fs::WorkspaceRel;
use sha2::{Digest, Sha256};

const PARALLEL_ITEM_THRESHOLD: usize = 4;
const MAX_AUDIT_WORKERS: usize = 8;
const MAX_ANCESTOR_HOPS: usize = 256;
const MAX_EXPANSION_ORIGIN_HOPS: usize = 128;

/// Source-syntax claims only: these lists do not claim type, expansion, or drop analysis.
pub(crate) const SOURCE_AUDIT_CAPABILITIES: &[SemanticCapability] = &[
    SemanticCapability::SourceParsing,
    SemanticCapability::Declarations,
];
/// Identity-based call claims consume already sealed static-call usages.
pub(crate) const CALL_AUDIT_CAPABILITIES: &[SemanticCapability] = &[
    SemanticCapability::SourceParsing,
    SemanticCapability::Declarations,
    SemanticCapability::Calls,
];

#[derive(Debug, Clone, Copy)]
pub(crate) struct AuditLoadOptions {
    /// Keep verified file texts in [`AuditContext::sources`] for AST-scanning audits.
    pub retain_sources: bool,
    /// Parse incomplete virtual expansion outputs to identify trait-impl-only outputs for
    /// `missing_docs` and `derive` audits.
    pub classify_trait_impl_outputs: bool,
    /// Collect all in-scope callable item ids while scanning call coverage so
    /// [`crate::runners::run_recursion_check`] avoids a second pass over selected files.
    pub collect_scoped_callables: bool,
}

impl AuditLoadOptions {
    pub const SYNTAX_SCAN: Self = Self {
        retain_sources: true,
        classify_trait_impl_outputs: false,
        collect_scoped_callables: false,
    };
    pub const UNCERTAINTIES_ONLY: Self = Self {
        retain_sources: false,
        classify_trait_impl_outputs: false,
        collect_scoped_callables: false,
    };
    pub const RECURSION_UNCERTAINTIES: Self = Self {
        retain_sources: false,
        classify_trait_impl_outputs: false,
        collect_scoped_callables: true,
    };
    pub const ITEM_AUDIT_UNCERTAINTIES: Self = Self {
        retain_sources: false,
        classify_trait_impl_outputs: true,
        collect_scoped_callables: false,
    };
    #[cfg(test)]
    pub const ALL: Self = Self {
        retain_sources: true,
        classify_trait_impl_outputs: true,
        collect_scoped_callables: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum SemanticIdentity {
    Anchor(SourceAnchorId),
    Node(NodeId),
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct AuditAccessTrace {
    pub semantic_identity_nodes: std::sync::Mutex<BTreeSet<NodeId>>,
    pub usage_consumer_functions: std::sync::Mutex<BTreeSet<NodeId>>,
    pub usage_consumer_modules: std::sync::Mutex<BTreeSet<NodeId>>,
    pub full_nodes_scans: AtomicUsize,
    pub full_usages_scans: AtomicUsize,
}

pub(crate) struct AuditSource {
    pub path: String,
    pub edition: RustEdition,
    pub crate_name: String,
    /// Owning compilation target kind (lib/bin/test/…), when present on the crate node.
    pub target_kind: Option<String>,
    pub text: String,
    /// For a stored macro expansion (output-9 step 5): the workspace call site of the macro (the
    /// first workspace file up the chain of nested expansions), as path, start, and end. `None`
    /// for a workspace file, and for an expansion whose origin the graph does not give.
    pub call_site: Option<(String, u32, u32)>,
}

pub(crate) struct AuditContext<'a> {
    pub snap: &'a OpenedSnapshot,
    pub sources: Vec<AuditSource>,
    selected_compilations: BTreeSet<NodeId>,
    selected_callables: BTreeSet<NodeId>,
    selected_file_ids: Vec<SourceFileId>,
    file_ids_by_path: HashMap<String, SourceFileId>,
    file_paths_by_id: HashMap<SourceFileId, String>,
    selected_modules_by_source_file: OnceLock<HashMap<String, Vec<NodeId>>>,
    pub uncertainties: Vec<AuditUncertainty>,
    /// On-point slice 5 (4b's question): the paths of the macro outputs that are not proved
    /// complete and whose items are all trait `impl` blocks (every built-in derive header is one).
    /// Such an output declares no module item and no type, so it cannot hide a `missing_docs` or
    /// a `missing_required_derive` finding; those audits leave its uncertainty out.
    pub trait_impl_outputs: BTreeSet<String>,
    #[cfg(test)]
    trace: AuditAccessTrace,
}

struct SelectedSourceFile {
    file_id: SourceFileId,
    path: String,
    is_virtual: bool,
    selected_compilations: Vec<NodeId>,
    first_edition: Option<RustEdition>,
    virtual_text: Option<String>,
}

struct PhysicalSourceTask {
    path: String,
    byte_len: u32,
    content_hash: String,
    edition: RustEdition,
    crate_name: String,
    target_kind: Option<String>,
}

enum PhysicalSourceOutcome {
    Verified(Option<AuditSource>),
    Uncertainty(AuditUncertainty),
}

pub(crate) fn default_audit_workers() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, MAX_AUDIT_WORKERS)
}

/// Execute `process` over `items` using bounded scoped threads when `items.len() >= 4`,
/// preserving exact input index order and deterministic earliest-error reporting.
pub(crate) fn parallel_map_ordered<T, U, S, Init, F>(
    items: &[T],
    init_worker: Init,
    process: F,
) -> Result<Vec<U>>
where
    T: Sync,
    U: Send,
    Init: Fn() -> Result<S> + Sync,
    F: Fn(&mut S, &T) -> Result<U> + Sync,
{
    parallel_map_ordered_with_workers(items, default_audit_workers(), init_worker, process)
}

pub(crate) fn parallel_map_ordered_with_workers<T, U, S, Init, F>(
    items: &[T],
    max_workers: usize,
    init_worker: Init,
    process: F,
) -> Result<Vec<U>>
where
    T: Sync,
    U: Send,
    Init: Fn() -> Result<S> + Sync,
    F: Fn(&mut S, &T) -> Result<U> + Sync,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let workers = max_workers.clamp(1, MAX_AUDIT_WORKERS).min(items.len());
    if items.len() < PARALLEL_ITEM_THRESHOLD || workers <= 1 {
        let mut state = init_worker()?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(process(&mut state, item)?);
        }
        return Ok(out);
    }
    struct CancelOnPanic<'a> {
        failed: &'a AtomicBool,
        finished_normally: bool,
    }
    impl Drop for CancelOnPanic<'_> {
        fn drop(&mut self) {
            if !self.finished_normally {
                self.failed.store(true, Ordering::Relaxed);
            }
        }
    }
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let batches = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(scope.spawn(
                || -> std::result::Result<Vec<(usize, U)>, (usize, anyhow::Error)> {
                    let mut panic_guard = CancelOnPanic {
                        failed: &failed,
                        finished_normally: false,
                    };
                    let mut state = match init_worker() {
                        Ok(state) => state,
                        Err(error) => {
                            failed.store(true, Ordering::Relaxed);
                            panic_guard.finished_normally = true;
                            return Err((0, error));
                        }
                    };
                    let mut local = Vec::new();
                    while !failed.load(Ordering::Relaxed) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            break;
                        };
                        match process(&mut state, item) {
                            Ok(value) => local.push((index, value)),
                            Err(error) => {
                                failed.store(true, Ordering::Relaxed);
                                panic_guard.finished_normally = true;
                                return Err((index, error));
                            }
                        }
                    }
                    panic_guard.finished_normally = true;
                    Ok(local)
                },
            ));
        }
        let mut batches = Vec::with_capacity(handles.len());
        let mut first_error: Option<(usize, anyhow::Error)> = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(batch)) => batches.push(batch),
                Ok(Err((index, error))) => {
                    if first_error.as_ref().is_none_or(|(best, _)| index < *best) {
                        first_error = Some((index, error));
                    }
                }
                Err(panic_payload) => std::panic::resume_unwind(panic_payload),
            }
        }
        if let Some((_, error)) = first_error {
            return Err(error);
        }
        Ok(batches)
    })?;
    let mut ordered: Vec<Option<U>> = (0..items.len()).map(|_| None).collect();
    for batch in batches {
        for (index, value) in batch {
            ordered[index] = Some(value);
        }
    }
    Ok(ordered
        .into_iter()
        .map(|slot| slot.expect("every input index processed"))
        .collect())
}

pub(crate) fn selected_compilation_ids(
    nodes: &BTreeMap<NodeId, Node>,
    crate_filter: Option<NodeId>,
) -> Result<BTreeSet<NodeId>> {
    let filter_name = crate_filter
        .map(|filter| {
            nodes
                .get(&filter)
                .map(|node| node.qualified_name.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!("audit crate filter node {} is missing", filter.to_hex())
                })
        })
        .transpose()?;
    Ok(nodes
        .values()
        .filter(|node| {
            node.kind == rmc_graph_model::NodeKind::Crate
                && filter_name
                    .as_ref()
                    .is_none_or(|name| node.qualified_name == *name)
        })
        .map(|node| node.id)
        .collect())
}

/// Keep only the compilations of `selected` that `admitted` holds, when the caller gives a set
/// (the compilations that the role filter of a request admits).
pub(crate) fn narrow_to_admitted(
    mut selected: BTreeSet<NodeId>,
    admitted: Option<&BTreeSet<NodeId>>,
) -> BTreeSet<NodeId> {
    if let Some(admitted) = admitted {
        selected.retain(|id| admitted.contains(id));
    }
    selected
}

pub(crate) fn coalesce_source_instances(
    txn: &GraphReadTxn<'_>,
    nodes: &BTreeMap<NodeId, Node>,
    mut candidates: Vec<(NodeId, Node)>,
) -> Result<Vec<(NodeId, Node)>> {
    candidates.sort_by_key(|(id, node)| {
        let test_context = node
            .crate_id
            .and_then(|crate_id| nodes.get(&crate_id))
            .and_then(|krate| krate.crate_target_kind.as_deref())
            == Some("test");
        (test_context, *id)
    });
    let mut identities = BTreeSet::new();
    let mut coalesced = Vec::new();
    for (id, node) in candidates {
        let identity = semantic_identity(txn, id)?;
        if identities.insert(identity) {
            coalesced.push((id, node));
        }
    }
    Ok(coalesced)
}

/// The identity of the output of one macro call (output-9 step 5): the file and start of its
/// call site, and its output hash; or the expansion file itself when the graph has no origin for
/// it. The end of the call site is not part of the key: the build can record one item-macro call
/// both with and without its `;` (two origins, one output).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ExpansionKey {
    CallSite(rmc_graph_model::SourceFileId, u32, String),
    File(rmc_graph_model::SourceFileId),
}

fn expansion_key(
    txn: &GraphReadTxn<'_>,
    file: rmc_graph_model::SourceFileId,
) -> Result<ExpansionKey> {
    Ok(txn
        .expansion_origins_for_output(file)?
        .next()
        .transpose()?
        .map(|origin| {
            ExpansionKey::CallSite(
                origin.call_site.file,
                origin.call_site.start,
                origin.output_hash,
            )
        })
        .unwrap_or(ExpansionKey::File(file)))
}

/// The workspace call site of a stored expansion (output-9 step 5): its origin's call site, or,
/// for an expansion inside another expansion, the call site of the outer one, up to the first
/// workspace file. `None` when an origin is missing or the chain is longer than the bound.
fn root_call_site(
    txn: &GraphReadTxn<'_>,
    file: rmc_graph_model::SourceFileId,
    file_paths: &HashMap<rmc_graph_model::SourceFileId, (String, bool)>,
) -> Result<Option<(String, u32, u32)>> {
    let mut current = file;
    for _ in 0..64 {
        let Some(origin) = txn
            .expansion_origins_for_output(current)?
            .next()
            .transpose()?
        else {
            return Ok(None);
        };
        match file_paths.get(&origin.call_site.file) {
            Some((path, false)) => {
                return Ok(Some((
                    path.clone(),
                    origin.call_site.start,
                    origin.call_site.end,
                )));
            }
            Some((_, true)) => current = origin.call_site.file,
            None => return Ok(None),
        }
    }
    Ok(None)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn semantic_identity(txn: &GraphReadTxn<'_>, node: NodeId) -> Result<SemanticIdentity> {
    Ok(match txn.source_anchor_id_for_node(node)? {
        Some(anchor) => SemanticIdentity::Anchor(anchor),
        None => SemanticIdentity::Node(node),
    })
}

pub(crate) fn load_selected_compilation_ids(
    txn: &GraphReadTxn<'_>,
    crate_filter: Option<NodeId>,
    admitted: Option<&BTreeSet<NodeId>>,
) -> Result<BTreeSet<NodeId>> {
    let crates = load_selected_crates(
        txn,
        crate_filter,
        admitted,
        #[cfg(test)]
        None,
    )?;
    Ok(crates.into_keys().collect())
}

fn load_selected_crates(
    txn: &GraphReadTxn<'_>,
    crate_filter: Option<NodeId>,
    admitted: Option<&BTreeSet<NodeId>>,
    #[cfg(test)] trace: Option<&AuditAccessTrace>,
) -> Result<BTreeMap<NodeId, Node>> {
    let mut selected = BTreeMap::new();
    if let Some(filter) = crate_filter {
        let filter_node = txn.node(filter)?.ok_or_else(|| {
            anyhow::anyhow!("audit crate filter node {} is missing", filter.to_hex())
        })?;
        for id in txn.nodes_for_qualified_name(&filter_node.qualified_name)? {
            let id = id?;
            if admitted.is_some_and(|set| !set.contains(&id)) {
                continue;
            }
            if let Some(node) = txn.node(id)?
                && node.kind == NodeKind::Crate
            {
                selected.insert(id, node);
            }
        }
        return Ok(selected);
    }
    if let Some(admitted) = admitted {
        for &id in admitted {
            if let Some(node) = txn.node(id)?
                && node.kind == NodeKind::Crate
            {
                selected.insert(id, node);
            }
        }
        return Ok(selected);
    }
    let sample_compilation = txn
        .source_files()?
        .find_map(|row| match row {
            Ok((_, fact)) => fact.contexts.keys().next().copied().map(Ok),
            Err(error) => Some(Err(error)),
        })
        .transpose()?;
    if let Some(sample_id) = sample_compilation
        && let Some(workspace_id) = txn.node(sample_id)?.and_then(|node| node.parent_id)
    {
        for child in txn.children(workspace_id)? {
            let child = child?;
            if let Some(node) = txn.node(child)?
                && node.kind == NodeKind::Crate
            {
                selected.insert(child, node);
            }
        }
        return Ok(selected);
    }
    // Degenerate snapshot with zero captured source-file contexts: fall back to crate scan.
    #[cfg(test)]
    if let Some(trace) = trace {
        trace.full_nodes_scans.fetch_add(1, Ordering::Relaxed);
    }
    for row in txn.nodes()? {
        let (id, node) = row?;
        if node.kind == NodeKind::Crate {
            selected.insert(id, node);
        }
    }
    Ok(selected)
}

fn verify_physical_source(
    snap: &OpenedSnapshot,
    task: &PhysicalSourceTask,
    retain_sources: bool,
) -> Result<PhysicalSourceOutcome> {
    let rel = WorkspaceRel::new(&task.path)
        .with_context(|| format!("invalid persisted source path {}", task.path))?;
    let Some(identity) = snap
        .workspace()
        .stat_optional(&rel)
        .with_context(|| format!("stat audit source {}", task.path))?
    else {
        return Ok(PhysicalSourceOutcome::Uncertainty(AuditUncertainty {
            file: Some(task.path.clone()),
            span: None,
            capability: "source_parsing".to_string(),
            reason: "source_missing_since_snapshot".to_string(),
            gap_ids: Vec::new(),
        }));
    };
    if identity.size() != task.byte_len as u64 {
        return Ok(PhysicalSourceOutcome::Uncertainty(AuditUncertainty {
            file: Some(task.path.clone()),
            span: None,
            capability: "source_parsing".to_string(),
            reason: "source_changed_since_snapshot".to_string(),
            gap_ids: Vec::new(),
        }));
    }
    let read = match snap.workspace().read_bounded(&rel, task.byte_len as usize) {
        Ok(read) => read,
        Err(_) => {
            return Ok(PhysicalSourceOutcome::Uncertainty(AuditUncertainty {
                file: Some(task.path.clone()),
                span: None,
                capability: "source_parsing".to_string(),
                reason: "source_unreadable_since_snapshot".to_string(),
                gap_ids: Vec::new(),
            }));
        }
    };
    let bytes = read.into_bytes();
    if bytes.len() != task.byte_len as usize || sha256_hex(&bytes) != task.content_hash {
        return Ok(PhysicalSourceOutcome::Uncertainty(AuditUncertainty {
            file: Some(task.path.clone()),
            span: None,
            capability: "source_parsing".to_string(),
            reason: "source_changed_since_snapshot".to_string(),
            gap_ids: Vec::new(),
        }));
    }
    if !retain_sources {
        std::str::from_utf8(&bytes)
            .with_context(|| format!("audit source {} is not UTF-8", task.path))?;
        return Ok(PhysicalSourceOutcome::Verified(None));
    }
    let text = String::from_utf8(bytes)
        .with_context(|| format!("audit source {} is not UTF-8", task.path))?;
    Ok(PhysicalSourceOutcome::Verified(Some(AuditSource {
        path: task.path.clone(),
        edition: task.edition,
        crate_name: task.crate_name.clone(),
        target_kind: task.target_kind.clone(),
        text,
        call_site: None,
    })))
}

impl<'a> AuditContext<'a> {
    /// [`load_admitted`](Self::load_admitted) over every compilation of `crate_filter`. Since
    /// output-9 step 5 every audit passes its admitted compilations, so only the tests use this.
    #[cfg(test)]
    pub fn load(
        snap: &'a OpenedSnapshot,
        crate_filter: Option<NodeId>,
        capabilities: &[SemanticCapability],
    ) -> Result<Self> {
        Self::load_admitted_with(
            snap,
            crate_filter,
            None,
            capabilities,
            AuditLoadOptions::ALL,
        )
    }

    /// [`load`](Self::load) over the compilations of `crate_filter` that `admitted` holds: the
    /// sources, the call usages, and the uncertainties of the other compilations are not read.
    pub fn load_admitted_with(
        snap: &'a OpenedSnapshot,
        crate_filter: Option<NodeId>,
        admitted: Option<&BTreeSet<NodeId>>,
        capabilities: &[SemanticCapability],
        options: AuditLoadOptions,
    ) -> Result<Self> {
        #[cfg(test)]
        let trace = AuditAccessTrace::default();
        let txn = snap.read_txn()?;
        let selected_crates = load_selected_crates(
            &txn,
            crate_filter,
            admitted,
            #[cfg(test)]
            Some(&trace),
        )?;
        let selected_compilations: BTreeSet<NodeId> = selected_crates.keys().copied().collect();
        let mut sources = Vec::new();
        let mut dynamic_uncertainties = Vec::new();
        // One stored expansion for each macro call: the lib compilation and its `cfg(test)` copy
        // each store the output of the same call, as their own expansion file. The key is the
        // call site and the output hash; the copy of the non-test compilation is kept, as for a
        // shared workspace file.
        let mut expansions =
            BTreeMap::<ExpansionKey, ((bool, String, NodeId), SourceFileId, AuditSource)>::new();
        // Every source file by id (path, is an expansion): the root call site of an expansion
        // goes up the chain of nested expansions to the first workspace file.
        let mut file_paths = HashMap::<SourceFileId, (String, bool)>::new();
        let mut file_ids_by_path = HashMap::<String, SourceFileId>::new();
        let mut selected_files = Vec::<SelectedSourceFile>::new();
        let mut physical_tasks = Vec::<PhysicalSourceTask>::new();
        for row in txn.source_files()? {
            let (file_id, fact) = row?;
            let is_virtual = fact.is_virtual();
            file_paths.insert(file_id, (fact.path.clone(), is_virtual));
            file_ids_by_path.insert(fact.path.clone(), file_id);
            let mut contexts = fact
                .contexts
                .iter()
                .filter(|(id, _)| selected_compilations.contains(id))
                .filter_map(|(id, edition)| {
                    selected_crates.get(id).map(|node| (*id, *edition, node))
                })
                .collect::<Vec<_>>();
            if contexts.is_empty() {
                continue;
            }
            let selected_ids = contexts.iter().map(|(id, _, _)| *id).collect::<Vec<_>>();
            let first_edition = fact.contexts.values().next().copied();
            let retained_virtual = (is_virtual && options.classify_trait_impl_outputs)
                .then(|| fact.virtual_text().map(str::to_owned))
                .flatten();
            selected_files.push(SelectedSourceFile {
                file_id,
                path: fact.path.clone(),
                is_virtual,
                selected_compilations: selected_ids,
                first_edition,
                virtual_text: retained_virtual,
            });
            contexts.sort_by_key(|(id, _, node)| {
                (
                    node.crate_target_kind.as_deref() == Some("test"),
                    node.qualified_name.clone(),
                    *id,
                )
            });
            let editions = contexts
                .iter()
                .map(|(_, edition, _)| *edition)
                .collect::<BTreeSet<_>>();
            if editions.len() != 1 {
                dynamic_uncertainties.push(AuditUncertainty {
                    file: Some(fact.path.clone()),
                    span: None,
                    capability: "source_parsing".to_string(),
                    reason: "conflicting_edition".to_string(),
                    gap_ids: Vec::new(),
                });
                continue;
            }
            // Output-9 step 5: an expansion file (`__rmc_expansion/<id>.rs`) is not on disk; the
            // graph stores its rendered text. The audit reads that text when it still has the
            // length and the hash of the fact, so the file is not a "missing source".
            if let Some(text) = fact.virtual_text() {
                if text.len() != fact.byte_len as usize
                    || sha256_hex(text.as_bytes()) != fact.content_hash
                {
                    dynamic_uncertainties.push(AuditUncertainty {
                        file: Some(fact.path.clone()),
                        span: None,
                        capability: "source_parsing".to_string(),
                        reason: "expansion_text_mismatch".to_string(),
                        gap_ids: Vec::new(),
                    });
                    continue;
                }
                if !options.retain_sources {
                    continue;
                }
                let (compilation_id, edition, compilation) = contexts[0];
                let key = expansion_key(&txn, file_id)?;
                let preference = (
                    compilation.crate_target_kind.as_deref() == Some("test"),
                    compilation.qualified_name.clone(),
                    compilation_id,
                );
                let source = AuditSource {
                    path: fact.path.clone(),
                    edition,
                    crate_name: compilation.qualified_name.clone(),
                    target_kind: compilation.crate_target_kind.clone(),
                    text: text.to_owned(),
                    call_site: None,
                };
                match expansions.get(&key) {
                    Some((kept, _, _)) if kept <= &preference => {}
                    _ => {
                        expansions.insert(key, (preference, file_id, source));
                    }
                }
                continue;
            }
            let (_, edition, compilation) = contexts[0];
            physical_tasks.push(PhysicalSourceTask {
                path: fact.path,
                byte_len: fact.byte_len,
                content_hash: fact.content_hash,
                edition,
                crate_name: compilation.qualified_name.clone(),
                target_kind: compilation.crate_target_kind.clone(),
            });
        }
        let physical_outcomes = parallel_map_ordered(
            &physical_tasks,
            || Ok(()),
            |(), task| verify_physical_source(snap, task, options.retain_sources),
        )?;
        for outcome in physical_outcomes {
            match outcome {
                PhysicalSourceOutcome::Verified(Some(source)) => sources.push(source),
                PhysicalSourceOutcome::Verified(None) => {}
                PhysicalSourceOutcome::Uncertainty(uncertainty) => {
                    dynamic_uncertainties.push(uncertainty);
                }
            }
        }
        for (_, file_id, mut source) in expansions.into_values() {
            source.call_site = root_call_site(&txn, file_id, &file_paths)?;
            sources.push(source);
        }
        sources.sort_by(|left, right| left.path.cmp(&right.path));

        let calls_requested = capabilities.contains(&SemanticCapability::Calls);
        let mut uncertainties = uncertainties_for(
            snap,
            &txn,
            &file_paths,
            &selected_compilations,
            crate_filter,
            capabilities,
        )?;
        let (source_uncertainties, trait_impl_outputs) = missing_positive_source_coverage(
            &txn,
            &selected_files,
            capabilities,
            options.classify_trait_impl_outputs,
        )?;
        uncertainties.extend(source_uncertainties);
        let mut selected_callables = BTreeSet::new();
        if calls_requested {
            let (call_uncertainties, callables) = missing_positive_call_coverage(
                snap,
                &selected_files,
                &selected_compilations,
                options.collect_scoped_callables,
            )?;
            uncertainties.extend(call_uncertainties);
            selected_callables = callables;
        }
        uncertainties.extend(missing_positive_typed_coverage(
            &txn,
            &selected_files,
            capabilities,
        )?);
        let selected_file_ids = selected_files.iter().map(|file| file.file_id).collect();
        let file_paths_by_id = file_paths
            .into_iter()
            .map(|(id, (path, _))| (id, path))
            .collect();
        let mut ctx = Self {
            snap,
            sources,
            selected_compilations,
            selected_callables,
            selected_file_ids,
            file_ids_by_path,
            file_paths_by_id,
            selected_modules_by_source_file: OnceLock::new(),
            uncertainties,
            trait_impl_outputs,
            #[cfg(test)]
            trace,
        };
        ctx.extend_uncertainties(dynamic_uncertainties);
        Ok(ctx)
    }

    pub fn extend_uncertainties(&mut self, extra: Vec<AuditUncertainty>) {
        self.uncertainties.extend(extra);
        self.uncertainties.sort_by(|left, right| {
            left.file
                .cmp(&right.file)
                .then_with(|| left.span.cmp(&right.span))
                .then_with(|| left.reason.cmp(&right.reason))
        });
        self.uncertainties.dedup();
    }

    /// The uncertainties without the ones of macro outputs made only of trait `impl` blocks
    /// ([`Self::trait_impl_outputs`]).
    pub fn uncertainties_without_trait_impl_outputs(self) -> Vec<AuditUncertainty> {
        let outputs = self.trait_impl_outputs;
        self.uncertainties
            .into_iter()
            .filter(|uncertainty| {
                !(uncertainty.reason == "expansion_output_incomplete"
                    && uncertainty
                        .file
                        .as_deref()
                        .is_some_and(|file| outputs.contains(file)))
            })
            .collect()
    }

    /// The compilations that the context read: the compilations of its crate filter that the
    /// admitted set holds.
    pub fn selected_compilations(&self) -> &BTreeSet<NodeId> {
        &self.selected_compilations
    }

    /// Take the in-scope callable item ids collected when [`AuditLoadOptions::collect_scoped_callables`]
    /// was enabled.
    pub fn take_selected_callables(&mut self) -> BTreeSet<NodeId> {
        std::mem::take(&mut self.selected_callables)
    }

    /// Per-thread uncontended view over this audit context for parallel per-file AST walks.
    pub fn worker_view(&self) -> Result<WorkerAuditView<'_>> {
        WorkerAuditView::new(self)
    }

    /// Paths in [`Self::sources`] containing at least one callable usage whose resolved target
    /// has a `qualified_name` in `qualified_names` (for sound pre-filter coverage of cross-file
    /// re-export aliases).
    pub fn files_calling_known_targets(&self, qualified_names: &[&str]) -> Result<HashSet<String>> {
        let txn = self.snap.read_txn()?;
        let selected_paths: HashSet<&str> = self
            .sources
            .iter()
            .map(|source| source.path.as_str())
            .collect();
        let mut files = HashSet::new();
        for name in qualified_names {
            for target_id in txn.nodes_for_qualified_name(name)? {
                let target_id = target_id?;
                for usage in txn.usages_for_target(target_id)? {
                    let usage = usage?;
                    if usage.reference_kind.is_callable()
                        && selected_paths.contains(usage.file.as_str())
                    {
                        files.insert(usage.file);
                    }
                }
            }
        }
        Ok(files)
    }

    /// Lazily build and share the map from backing `module_source_file` path to in-scope
    /// `NodeKind::Module` ids across all worker threads, failing closed without caching on error.
    fn selected_modules_by_source_file(
        &self,
        txn: &GraphReadTxn<'_>,
    ) -> Result<&HashMap<String, Vec<NodeId>>> {
        if let Some(cached) = self.selected_modules_by_source_file.get() {
            return Ok(cached);
        }
        let built = build_selected_modules_by_source_file(
            txn,
            &self.selected_compilations,
            &self.selected_file_ids,
        )?;
        Ok(self.selected_modules_by_source_file.get_or_init(|| built))
    }

    #[cfg(test)]
    pub(crate) fn trace(&self) -> &AuditAccessTrace {
        &self.trace
    }
}

fn build_selected_modules_by_source_file(
    txn: &GraphReadTxn<'_>,
    selected_compilations: &BTreeSet<NodeId>,
    selected_file_ids: &[SourceFileId],
) -> Result<HashMap<String, Vec<NodeId>>> {
    let mut candidate_ids = BTreeSet::new();
    for &compilation in selected_compilations {
        for child in txn.children(compilation)? {
            candidate_ids.insert(child?);
        }
    }
    for &file_id in selected_file_ids {
        for anchor in txn.anchors_for_source_file(file_id)? {
            let anchor = anchor?;
            if anchor.kind != AnchorKind::Module {
                continue;
            }
            for id in txn.nodes_for_source_anchor(anchor.id)? {
                candidate_ids.insert(id?);
            }
        }
    }
    let mut by_file: HashMap<String, Vec<NodeId>> = HashMap::new();
    for id in candidate_ids {
        if let Some(node) = txn.node(id)?
            && node.kind == NodeKind::Module
            && node
                .crate_id
                .is_some_and(|crate_id| selected_compilations.contains(&crate_id))
            && let Some(source_file) = node.module_source_file
        {
            by_file.entry(source_file).or_default().push(id);
        }
    }
    Ok(by_file)
}

/// Thread-local lazy query cache over [`AuditContext`], holding its own read-only
/// [`GraphReadTxn`] so parallel file workers experience zero lock contention while computing
/// `semantic_identity`, callable spans, and call usages strictly on demand for in-scope files.
/// Any storage or decode failure is captured fail-closed in `first_error` and surfaced via
/// [`Self::take_error`].
pub(crate) struct WorkerAuditView<'a> {
    context: &'a AuditContext<'a>,
    txn: GraphReadTxn<'a>,
    nodes: HashMap<NodeId, Option<Node>>,
    semantic_identities: HashMap<NodeId, SemanticIdentity>,
    cfg_test_ancestors: HashMap<NodeId, bool>,
    file_callables: HashMap<String, Vec<(u32, u32, NodeId, String)>>,
    fn_call_usages: HashMap<SemanticIdentity, Vec<Usage>>,
    file_call_usages: HashMap<String, Vec<Usage>>,
    first_error: Option<anyhow::Error>,
}

impl<'a> WorkerAuditView<'a> {
    fn new(context: &'a AuditContext<'a>) -> Result<Self> {
        Ok(Self {
            context,
            txn: context.snap.read_txn()?,
            nodes: HashMap::new(),
            semantic_identities: HashMap::new(),
            cfg_test_ancestors: HashMap::new(),
            file_callables: HashMap::new(),
            fn_call_usages: HashMap::new(),
            file_call_usages: HashMap::new(),
            first_error: None,
        })
    }

    fn record_error(&mut self, error: anyhow::Error) {
        if self.first_error.is_none() {
            self.first_error = Some(error);
        }
    }

    fn check_result<T>(&mut self, result: Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.record_error(error);
                None
            }
        }
    }

    /// Surface the first storage or decode error observed during AST visitation, failing closed.
    pub fn take_error(&mut self) -> Result<()> {
        match self.first_error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn node_result(&mut self, id: NodeId) -> Result<Option<&Node>> {
        if !self.nodes.contains_key(&id) {
            let loaded = self.txn.node(id)?;
            self.nodes.insert(id, loaded);
        }
        Ok(self.nodes.get(&id).and_then(Option::as_ref))
    }

    fn node(&mut self, id: NodeId) -> Option<&Node> {
        if !self.nodes.contains_key(&id) {
            let loaded = self.check_result(self.txn.node(id))?;
            self.nodes.insert(id, loaded);
        }
        self.nodes.get(&id).and_then(Option::as_ref)
    }

    fn node_in_selected_compilations_result(&mut self, id: NodeId) -> Result<bool> {
        let selected = &self.context.selected_compilations;
        Ok(self
            .node_result(id)?
            .and_then(|node| node.crate_id)
            .is_some_and(|compilation| selected.contains(&compilation)))
    }

    fn node_qualified_name(&mut self, id: NodeId) -> Option<String> {
        self.node(id).map(|node| node.qualified_name.clone())
    }

    fn semantic_identity(&mut self, id: NodeId) -> Option<SemanticIdentity> {
        if let Some(&cached) = self.semantic_identities.get(&id) {
            return Some(cached);
        }
        #[cfg(test)]
        {
            self.context
                .trace
                .semantic_identity_nodes
                .lock()
                .expect("trace lock")
                .insert(id);
        }
        let identity = self.check_result(semantic_identity(&self.txn, id))?;
        self.semantic_identities.insert(id, identity);
        Some(identity)
    }

    fn try_load_file_callables(&mut self, file: &str) -> Result<Vec<(u32, u32, NodeId, String)>> {
        let mut node_ids = Vec::new();
        if let Some(&file_id) = self.context.file_ids_by_path.get(file) {
            for anchor in self.txn.anchors_for_source_file(file_id)? {
                let anchor = anchor?;
                for node_id in self.txn.nodes_for_source_anchor(anchor.id)? {
                    node_ids.push(node_id?);
                }
            }
        }
        let mut callables = Vec::new();
        for node_id in node_ids {
            let selected = &self.context.selected_compilations;
            if let Some(node) = self.node_result(node_id)?
                && node.kind == NodeKind::Item
                && node.item_kind.is_some_and(ItemKind::is_callable)
                && node.crate_id.is_some_and(|id| selected.contains(&id))
                && let Some((start, end)) = node.span
            {
                callables.push((start, end, node_id, node.qualified_name.clone()));
            }
        }
        callables.sort_by_key(|(start, end, id, _)| (*start, *end, *id));
        Ok(callables)
    }

    fn load_file_callables(&mut self, file: &str) {
        if self.file_callables.contains_key(file) || self.first_error.is_some() {
            return;
        }
        let result = self.try_load_file_callables(file);
        if let Some(callables) = self.check_result(result) {
            self.file_callables.insert(file.to_owned(), callables);
        }
    }

    pub fn enclosing_function(
        &mut self,
        file: &str,
        start: u32,
        end: u32,
    ) -> (Option<NodeId>, Option<String>) {
        self.load_file_callables(file);
        let Some(entries) = self.file_callables.get(file) else {
            return (None, None);
        };
        let limit = entries.partition_point(|(item_start, _, _, _)| *item_start <= start);
        let mut best: Option<(u32, NodeId, &str)> = None;
        for (item_start, item_end, id, qname) in &entries[..limit] {
            if *item_end < end {
                continue;
            }
            let width = item_end - item_start;
            let better =
                best.is_none_or(|(best_width, best_id, _)| (width, *id) < (best_width, best_id));
            if better {
                best = Some((width, *id, qname.as_str()));
            }
        }
        best.map_or((None, None), |(_, id, qname)| {
            (Some(id), Some(qname.to_owned()))
        })
    }

    fn try_load_fn_call_usages(&mut self, identity: SemanticIdentity) -> Result<Vec<Usage>> {
        let copy_ids: Vec<NodeId> = match identity {
            SemanticIdentity::Anchor(anchor) => self
                .txn
                .nodes_for_source_anchor(anchor)?
                .collect::<Result<Vec<_>>>()?,
            SemanticIdentity::Node(id) => vec![id],
        };
        let mut usages = Vec::new();
        for copy_id in copy_ids {
            if !self.node_in_selected_compilations_result(copy_id)? {
                continue;
            }
            #[cfg(test)]
            {
                self.context
                    .trace
                    .usage_consumer_functions
                    .lock()
                    .expect("trace lock")
                    .insert(copy_id);
            }
            for usage in self.txn.usages_for_consumer_function(copy_id)? {
                let usage = usage?;
                if usage.reference_kind.is_callable() {
                    usages.push(usage);
                }
            }
        }
        usages.sort_by_key(|usage| (usage.start, usage.end, usage.target));
        Ok(usages)
    }

    fn load_fn_call_usages(&mut self, identity: SemanticIdentity) {
        if self.fn_call_usages.contains_key(&identity) || self.first_error.is_some() {
            return;
        }
        let result = self.try_load_fn_call_usages(identity);
        if let Some(usages) = self.check_result(result) {
            self.fn_call_usages.insert(identity, usages);
        }
    }

    /// Collect `file` plus every intermediate and root `origin.call_site.file` reachable through
    /// `expansion_origins_for_output` (up to [`MAX_EXPANSION_ORIGIN_HOPS`]), so nested
    /// macro/`include!` expansions with intermediate modules resolve identically to a full scan.
    fn expansion_owner_files(&self, file: &str) -> Result<BTreeSet<String>> {
        let mut owner_files = BTreeSet::from([file.to_owned()]);
        if let Some(&start_id) = self.context.file_ids_by_path.get(file) {
            let mut visited = HashSet::from([start_id]);
            let mut queue = VecDeque::from([start_id]);
            let mut steps = 0usize;
            while let Some(current_id) = queue.pop_front() {
                if steps >= MAX_EXPANSION_ORIGIN_HOPS {
                    break;
                }
                steps += 1;
                for origin in self.txn.expansion_origins_for_output(current_id)? {
                    let parent_file = origin?.call_site.file;
                    if let Some(path) = self.context.file_paths_by_id.get(&parent_file) {
                        owner_files.insert(path.clone());
                    }
                    if visited.insert(parent_file) {
                        queue.push_back(parent_file);
                    }
                }
            }
        }
        Ok(owner_files)
    }

    fn try_load_file_call_usages(&mut self, file: &str) -> Result<Vec<Usage>> {
        let owner_files = self.expansion_owner_files(file)?;
        let by_file = self.context.selected_modules_by_source_file(&self.txn)?;
        let mut module_ids = BTreeSet::new();
        for owner in &owner_files {
            if let Some(ids) = by_file.get(owner) {
                module_ids.extend(ids.iter().copied());
            }
        }
        let mut usages = Vec::new();
        for module_id in module_ids {
            #[cfg(test)]
            {
                self.context
                    .trace
                    .usage_consumer_modules
                    .lock()
                    .expect("trace lock")
                    .insert(module_id);
            }
            for usage in self.txn.usages_for_consumer(module_id)? {
                let usage = usage?;
                if usage.file == file && usage.reference_kind.is_callable() {
                    usages.push(usage);
                }
            }
        }
        usages.sort_by_key(|usage| (usage.start, usage.end, usage.target));
        Ok(usages)
    }

    fn load_file_call_usages(&mut self, file: &str) {
        if self.file_call_usages.contains_key(file) || self.first_error.is_some() {
            return;
        }
        let result = self.try_load_file_call_usages(file);
        if let Some(usages) = self.check_result(result) {
            self.file_call_usages.insert(file.to_owned(), usages);
        }
    }

    pub fn resolved_call_target(
        &mut self,
        file: &str,
        callee_start: u32,
        callee_end: u32,
        consumer: Option<NodeId>,
    ) -> Option<String> {
        if self.first_error.is_some() {
            return None;
        }
        let (first_target, other_targets) = match consumer {
            Some(consumer_id) => {
                let identity = self.semantic_identity(consumer_id)?;
                self.load_fn_call_usages(identity);
                let usages = self.fn_call_usages.get(&identity)?;
                collect_matching_targets(usages, file, callee_start, callee_end)
            }
            None => {
                self.load_file_call_usages(file);
                let usages = self.file_call_usages.get(file)?;
                collect_matching_targets(usages, file, callee_start, callee_end)
            }
        };
        let first = first_target?;
        if !other_targets.is_empty() {
            let target_identity = self.semantic_identity(first)?;
            for other in other_targets {
                if self.semantic_identity(other) != Some(target_identity) {
                    return None;
                }
            }
        }
        self.node_qualified_name(first)
    }

    pub fn enclosed_by_cfg_test(&mut self, mut node: Option<NodeId>) -> bool {
        if self.first_error.is_some() {
            return false;
        }
        let mut chain = Vec::new();
        let mut result = false;
        for _ in 0..MAX_ANCESTOR_HOPS {
            let Some(id) = node else {
                break;
            };
            if let Some(&cached) = self.cfg_test_ancestors.get(&id) {
                result = cached;
                break;
            }
            if chain.contains(&id) {
                break;
            }
            chain.push(id);
            let loaded = match self.node_result(id) {
                Ok(node) => node,
                Err(error) => {
                    self.record_error(error);
                    return false;
                }
            };
            let (is_test, parent) = match loaded {
                Some(current) => (node_has_test_attr(&current.attributes), current.parent_id),
                None => break,
            };
            if is_test {
                result = true;
                break;
            }
            node = parent;
        }
        for id in chain {
            self.cfg_test_ancestors.insert(id, result);
        }
        result
    }
}

fn collect_matching_targets(
    usages: &[Usage],
    file: &str,
    callee_start: u32,
    callee_end: u32,
) -> (Option<NodeId>, Vec<NodeId>) {
    let start_idx = usages.partition_point(|usage| usage.start < callee_start);
    let mut first_target: Option<NodeId> = None;
    let mut other_targets = Vec::new();
    for usage in &usages[start_idx..] {
        if usage.start > callee_end {
            break;
        }
        if usage.end <= callee_end && usage.file == file {
            match first_target {
                None => first_target = Some(usage.target),
                Some(first) if usage.target == first => {}
                Some(_) => other_targets.push(usage.target),
            }
        }
    }
    (first_target, other_targets)
}

fn node_has_test_attr(attributes: &[String]) -> bool {
    attributes.iter().any(|attribute| {
        if !source_may_contain_test_attr(attribute) {
            return false;
        }
        use syn::parse::Parser;
        let parsed = syn::Attribute::parse_outer
            .parse_str(attribute)
            .or_else(|_| syn::Attribute::parse_inner.parse_str(attribute))
            .unwrap_or_default();
        is_test_fn_attr(&parsed)
    })
}

/// M-007: definitive empty audits require positive SourceParsing/Declarations
/// coverage for each selected source unit. Incomplete states already surface via
/// gaps; absent/NotApplicable must not look like a clean empty result.
fn missing_positive_source_coverage(
    txn: &GraphReadTxn<'_>,
    selected_files: &[SelectedSourceFile],
    capabilities: &[SemanticCapability],
    classify_trait_impl_outputs: bool,
) -> Result<(Vec<AuditUncertainty>, BTreeSet<String>)> {
    let want_parse = capabilities.contains(&SemanticCapability::SourceParsing);
    let want_decl = capabilities.contains(&SemanticCapability::Declarations);
    if !want_parse && !want_decl {
        return Ok((Vec::new(), BTreeSet::new()));
    }
    let mut uncertainties = Vec::new();
    let mut incomplete_expansions = BTreeMap::<ExpansionKey, String>::new();
    let mut trait_impl_outputs = BTreeSet::new();
    for file in selected_files {
        // Output-9 step 5: the build writes the SourceParsing and Declarations coverage of an
        // expansion file exactly when the expansion output is complete. So a missing key of an
        // expansion file is one fact, "the output is not proved complete": one uncertainty for
        // the file, not one for each capability.
        if file.is_virtual {
            let mut incomplete = false;
            for &compilation in &file.selected_compilations {
                let scope = ResolutionScope::SourceFile {
                    file: file.file_id,
                    compilation,
                };
                for capability in [
                    SemanticCapability::SourceParsing,
                    SemanticCapability::Declarations,
                ] {
                    let wanted = match capability {
                        SemanticCapability::SourceParsing => want_parse,
                        _ => want_decl,
                    };
                    // An `Incomplete` state has gaps of its own; absent or not-applicable is the
                    // unproved output.
                    let proved_or_gapped = matches!(
                        txn.coverage_state(&CoverageKey::new(scope.clone(), capability))?,
                        Some(CoverageState::Complete) | Some(CoverageState::Incomplete { .. })
                    );
                    if wanted && !proved_or_gapped {
                        incomplete = true;
                    }
                }
            }
            if incomplete {
                // One uncertainty for each macro call output, as the scan reads one copy.
                let path = incomplete_expansions
                    .entry(expansion_key(txn, file.file_id)?)
                    .or_insert_with(|| file.path.clone())
                    .clone();
                if classify_trait_impl_outputs
                    && let (Some(text), Some(edition)) =
                        (file.virtual_text.as_deref(), file.first_edition)
                    && let Ok(parsed) = rmc_engine_parser::parse_rust_file(text, edition)
                    && declares_only_trait_impls(&parsed.file().items)
                {
                    trait_impl_outputs.insert(path);
                }
            }
            continue;
        }
        for &compilation in &file.selected_compilations {
            let scope = ResolutionScope::SourceFile {
                file: file.file_id,
                compilation,
            };
            for (capability, missing_reason, na_reason) in [
                (
                    SemanticCapability::SourceParsing,
                    "missing_positive_source_parsing_coverage",
                    "source_parsing_coverage_not_applicable",
                ),
                (
                    SemanticCapability::Declarations,
                    "missing_positive_declarations_coverage",
                    "declarations_coverage_not_applicable",
                ),
            ] {
                if capability == SemanticCapability::SourceParsing && !want_parse {
                    continue;
                }
                if capability == SemanticCapability::Declarations && !want_decl {
                    continue;
                }
                let key = CoverageKey::new(scope.clone(), capability);
                let reason = match txn.coverage_state(&key)? {
                    Some(CoverageState::Complete) => continue,
                    Some(CoverageState::Incomplete { .. }) => continue,
                    Some(CoverageState::NotApplicable) => na_reason,
                    None => missing_reason,
                };
                uncertainties.push(AuditUncertainty {
                    file: Some(file.path.clone()),
                    span: None,
                    capability: capability_label(capability).to_string(),
                    reason: reason.to_string(),
                    gap_ids: Vec::new(),
                });
            }
        }
    }
    uncertainties.extend(
        incomplete_expansions
            .into_values()
            .map(|path| AuditUncertainty {
                file: Some(path),
                span: None,
                capability: "expansion".to_string(),
                reason: "expansion_output_incomplete".to_string(),
                gap_ids: Vec::new(),
            }),
    );
    Ok((uncertainties, trait_impl_outputs))
}

/// Whether every item of a macro output is a trait `impl` block, an import, or an unnamed
/// `const _: () = { .. };` that holds only such items (the shape that serde writes). Such an output
/// declares no module item, no type, and no inherent member. Every built-in derive header is one
/// `impl` of its trait.
pub(crate) fn declares_only_trait_impls(items: &[syn::Item]) -> bool {
    !items.is_empty()
        && items.iter().all(|item| match item {
            syn::Item::Impl(item) => item.trait_.is_some(),
            syn::Item::Use(_) | syn::Item::ExternCrate(_) => true,
            syn::Item::Const(item) if item.ident == "_" => match item.expr.as_ref() {
                syn::Expr::Block(block) => {
                    let inner = block
                        .block
                        .stmts
                        .iter()
                        .map(|statement| match statement {
                            syn::Stmt::Item(item) => Some(item.clone()),
                            _ => None,
                        })
                        .collect::<Option<Vec<_>>>();
                    inner.is_some_and(|inner| declares_only_trait_impls(&inner))
                }
                _ => false,
            },
            _ => false,
        })
}

fn missing_positive_call_coverage(
    snap: &OpenedSnapshot,
    selected_files: &[SelectedSourceFile],
    selected_compilations: &BTreeSet<NodeId>,
    collect_callables: bool,
) -> Result<(Vec<AuditUncertainty>, BTreeSet<NodeId>)> {
    let batches = parallel_map_ordered(
        selected_files,
        || snap.read_txn(),
        |txn, selected_file| {
            let mut per_file = Vec::new();
            let mut per_file_callables = Vec::new();
            for anchor in txn.anchors_for_source_file(selected_file.file_id)? {
                let anchor = anchor?;
                for node_id in txn.nodes_for_source_anchor(anchor.id)? {
                    let node_id = node_id?;
                    let Some(node) = txn.node(node_id)? else {
                        continue;
                    };
                    if node.kind != NodeKind::Item
                        || !node.item_kind.is_some_and(ItemKind::is_callable)
                        || !node
                            .crate_id
                            .is_some_and(|id| selected_compilations.contains(&id))
                    {
                        continue;
                    }
                    if collect_callables {
                        per_file_callables.push(node.id);
                    }
                    let key = CoverageKey::new(
                        ResolutionScope::SemanticNode(node.id),
                        SemanticCapability::Calls,
                    );
                    let reason = match txn.coverage_state(&key)? {
                        Some(CoverageState::Complete) => continue,
                        Some(CoverageState::Incomplete { .. }) => continue,
                        Some(CoverageState::NotApplicable) => "call_coverage_not_applicable",
                        None => "missing_positive_call_coverage",
                    };
                    per_file.push(AuditUncertainty {
                        file: node.file,
                        span: node.span,
                        capability: "calls".to_string(),
                        reason: reason.to_string(),
                        gap_ids: Vec::new(),
                    });
                }
            }
            Ok((per_file, per_file_callables))
        },
    )?;
    let mut uncertainties = Vec::new();
    let mut callables = BTreeSet::new();
    for (per_file, per_file_callables) in batches {
        uncertainties.extend(per_file);
        callables.extend(per_file_callables);
    }
    Ok((uncertainties, callables))
}

/// A newly requested analysis cannot disappear through an old request-list default.
/// Its applicability is scoped to declarations/bodies; an empty scope still needs
/// a positive, checked NoSites record, not a successful candidate count of zero.
fn missing_positive_typed_coverage(
    txn: &GraphReadTxn<'_>,
    selected_files: &[SelectedSourceFile],
    capabilities: &[SemanticCapability],
) -> Result<Vec<AuditUncertainty>> {
    let requested = capabilities
        .iter()
        .copied()
        .filter(|capability| {
            matches!(
                capability,
                SemanticCapability::Types
                    | SemanticCapability::Expansion
                    | SemanticCapability::InherentImpls
                    | SemanticCapability::PatternCoverage
                    | SemanticCapability::DropSites
                    | SemanticCapability::ImplicitSites
            )
        })
        .collect::<BTreeSet<_>>();
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let needs_file_items = requested.contains(&SemanticCapability::Types)
        || requested.contains(&SemanticCapability::InherentImpls);
    let mut uncertainties = Vec::new();
    for file in selected_files {
        let mut file_items: Vec<Node> = Vec::new();
        if needs_file_items {
            for anchor in txn.anchors_for_source_file(file.file_id)? {
                let anchor = anchor?;
                for node_id in txn.nodes_for_source_anchor(anchor.id)? {
                    let node_id = node_id?;
                    if let Some(node) = txn.node(node_id)?
                        && node.kind == NodeKind::Item
                        && node.file.as_deref() == Some(file.path.as_str())
                    {
                        file_items.push(node);
                    }
                }
            }
            file_items.sort_by_key(|node| node.id);
        }
        for &compilation in &file.selected_compilations {
            for capability in &requested {
                let scoped_nodes = file_items
                    .iter()
                    .filter(|node| {
                        node.crate_id == Some(compilation)
                            && match capability {
                                SemanticCapability::Types => true,
                                SemanticCapability::InherentImpls => matches!(
                                    node.item_kind,
                                    Some(ItemKind::Struct | ItemKind::Enum | ItemKind::Union)
                                ),
                                // Implicit, drop and pattern sites are published per source file (07.23, review R5 m5, 09.34).
                                SemanticCapability::Expansion
                                | SemanticCapability::DropSites
                                | SemanticCapability::ImplicitSites
                                | SemanticCapability::PatternCoverage => false,
                                _ => unreachable!("only typed capabilities selected"),
                            }
                    })
                    .collect::<Vec<_>>();
                let scopes = if scoped_nodes.is_empty() {
                    vec![(
                        ResolutionScope::SourceFile {
                            file: file.file_id,
                            compilation,
                        },
                        None,
                    )]
                } else {
                    scoped_nodes
                        .into_iter()
                        .map(|node| (ResolutionScope::SemanticNode(node.id), node.span))
                        .collect()
                };
                for (scope, span) in scopes {
                    let key = CoverageKey::new(scope, *capability);
                    let reason = match txn.coverage_state(&key)? {
                        Some(CoverageState::Complete | CoverageState::Incomplete { .. }) => {
                            continue;
                        }
                        Some(CoverageState::NotApplicable)
                            if txn.scope_accounting(&key)?.is_some_and(|fact| {
                                fact.applicability == rmc_graph_model::Applicability::NoSites
                                    && fact.syntax_complete
                                    && fact.expected_sites.is_empty()
                                    && fact.sites.is_empty()
                            }) =>
                        {
                            continue;
                        }
                        Some(CoverageState::NotApplicable) => format!(
                            "{}_coverage_not_applicable_without_evidence",
                            capability_label(*capability)
                        ),
                        None => format!(
                            "missing_positive_{}_coverage",
                            capability_label(*capability)
                        ),
                    };
                    uncertainties.push(AuditUncertainty {
                        file: Some(file.path.clone()),
                        span,
                        capability: capability_label(*capability).into(),
                        reason,
                        gap_ids: Vec::new(),
                    });
                }
            }
        }
    }
    Ok(uncertainties)
}

fn uncertainties_for(
    snap: &OpenedSnapshot,
    txn: &GraphReadTxn<'_>,
    file_paths: &HashMap<SourceFileId, (String, bool)>,
    selected_compilations: &BTreeSet<NodeId>,
    crate_filter: Option<NodeId>,
    capabilities: &[SemanticCapability],
) -> Result<Vec<AuditUncertainty>> {
    let mut node_crates: HashMap<NodeId, Option<NodeId>> = HashMap::new();
    let mut grouped: BTreeMap<(Option<String>, Option<(u32, u32)>, String, String), Vec<String>> =
        BTreeMap::new();
    for capability in capabilities {
        for gap in snap.resolution_gaps_for_capability(*capability)? {
            let compilation = match &gap.scope {
                ResolutionScope::Compilation(id) => Some(*id),
                ResolutionScope::SourceFile { compilation, .. } => Some(*compilation),
                ResolutionScope::SemanticNode(id) => {
                    if let Some(&cached) = node_crates.get(id) {
                        cached
                    } else {
                        let crate_id = txn.node(*id)?.and_then(|node| node.crate_id);
                        node_crates.insert(*id, crate_id);
                        crate_id
                    }
                }
                ResolutionScope::Workspace(_) => None,
            };
            let selected = match compilation {
                Some(id) => selected_compilations.contains(&id),
                None => crate_filter.is_none(),
            };
            if !selected {
                continue;
            }
            let file = gap
                .file
                .and_then(|id| file_paths.get(&id).map(|(path, _)| path.clone()));
            let key = (
                file,
                gap.span,
                capability_label(*capability).to_string(),
                gap_reason(&gap),
            );
            grouped.entry(key).or_default().push(gap.id.to_hex());
        }
    }
    Ok(grouped
        .into_iter()
        .map(|((file, span, capability, reason), mut gap_ids)| {
            gap_ids.sort();
            gap_ids.dedup();
            AuditUncertainty {
                file,
                span,
                capability,
                reason,
                gap_ids,
            }
        })
        .collect())
}

fn capability_label(capability: SemanticCapability) -> &'static str {
    match capability {
        SemanticCapability::SourceParsing => "source_parsing",
        SemanticCapability::Declarations => "declarations",
        SemanticCapability::Bindings => "bindings",
        SemanticCapability::References => "references",
        SemanticCapability::Calls => "calls",
        SemanticCapability::TraitImplementations => "trait_implementations",
        SemanticCapability::Types => "types",
        SemanticCapability::Expansion => "expansion",
        SemanticCapability::InherentImpls => "inherent_impls",
        SemanticCapability::PatternCoverage => "pattern_coverage",
        SemanticCapability::DropSites => "drop_sites",
        SemanticCapability::ImplicitSites => "implicit_sites",
    }
}

fn gap_reason(gap: &ResolutionGap) -> String {
    match gap.reason {
        ResolutionGapKind::LegacyUsagePanic => "legacy_usage_panic",
        ResolutionGapKind::ParseError => "parse_error",
        ResolutionGapKind::MissingSource => "missing_source",
        ResolutionGapKind::UnknownCfg => "unknown_cfg",
        ResolutionGapKind::IncludeMacro => "include_macro",
        ResolutionGapKind::GeneratedMacro => "generated_macro",
        ResolutionGapKind::AmbiguousPath => "ambiguous_path",
        ResolutionGapKind::UnresolvedPath => "unresolved_path",
        ResolutionGapKind::UnsupportedInference => "unsupported_inference",
        ResolutionGapKind::DynamicDispatch => "dynamic_dispatch",
        ResolutionGapKind::ConflictingEdition => "conflicting_edition",
        ResolutionGapKind::MissingTypedInput => "missing_typed_input",
        ResolutionGapKind::UnsupportedBound => "unsupported_bound",
        ResolutionGapKind::TypeCycle => "type_cycle",
        ResolutionGapKind::TypeBudget => "type_budget",
        ResolutionGapKind::IncompleteLookup => "incomplete_lookup",
        ResolutionGapKind::MissingSiteAccounting => "missing_site_accounting",
        ResolutionGapKind::StdRoleUnavailable { .. } => "std_role_unavailable",
    }
    .into()
}

pub(crate) fn cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| cfg_without_test(&meta) == Some(false))
    })
}

fn cfg_without_test(meta: &syn::Meta) -> Option<bool> {
    use syn::punctuated::Punctuated;
    match meta {
        syn::Meta::Path(path) => path.is_ident("test").then_some(false),
        syn::Meta::NameValue(_) => None,
        syn::Meta::List(list) => {
            let entries = list
                .parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
                .ok()?;
            let vals: Vec<Option<bool>> = entries.iter().map(cfg_without_test).collect();
            match list.path.get_ident()?.to_string().as_str() {
                "all" if vals.contains(&Some(false)) => Some(false),
                "all" if vals.iter().all(|v| *v == Some(true)) => Some(true),
                "any" if vals.contains(&Some(true)) => Some(true),
                "any" if !vals.is_empty() && vals.iter().all(|v| *v == Some(false)) => Some(false),
                "not" if vals.len() == 1 => vals[0].map(|v| !v),
                _ => None,
            }
        }
    }
}

pub(crate) fn is_test_fn_attr(attrs: &[syn::Attribute]) -> bool {
    cfg_test(attrs)
        || attrs.iter().any(|attr| {
            !matches!(attr.meta, syn::Meta::NameValue(_))
                && attr.path().segments.last().is_some_and(|seg| {
                    matches!(
                        seg.ident.to_string().as_str(),
                        "test"
                            | "rstest"
                            | "test_case"
                            | "wasm_bindgen_test"
                            | "traced_test"
                            | "bench"
                    )
                })
        })
}

fn item_is_test_only(item: &syn::Item) -> bool {
    match item {
        syn::Item::Fn(item) => is_test_fn_attr(&item.attrs),
        syn::Item::Mod(item) => cfg_test(&item.attrs),
        syn::Item::Impl(item) => cfg_test(&item.attrs),
        syn::Item::Trait(item) => cfg_test(&item.attrs),
        syn::Item::Const(item) => cfg_test(&item.attrs),
        syn::Item::Static(item) => cfg_test(&item.attrs),
        syn::Item::Macro(item) => cfg_test(&item.attrs),
        syn::Item::Use(item) => cfg_test(&item.attrs),
        _ => false,
    }
}

fn stmt_is_test_only(stmt: &syn::Stmt) -> bool {
    match stmt {
        syn::Stmt::Local(local) => cfg_test(&local.attrs),
        syn::Stmt::Item(item) => item_is_test_only(item),
        syn::Stmt::Macro(mac) => cfg_test(&mac.attrs),
        syn::Stmt::Expr(expr, _) => expr_is_test_only(expr),
    }
}

fn expr_is_test_only(expr: &syn::Expr) -> bool {
    let attrs = match expr {
        syn::Expr::Async(e) => &e.attrs,
        syn::Expr::Block(e) => &e.attrs,
        syn::Expr::Call(e) => &e.attrs,
        syn::Expr::Closure(e) => &e.attrs,
        syn::Expr::ForLoop(e) => &e.attrs,
        syn::Expr::If(e) => &e.attrs,
        syn::Expr::Loop(e) => &e.attrs,
        syn::Expr::Macro(e) => &e.attrs,
        syn::Expr::Match(e) => &e.attrs,
        syn::Expr::MethodCall(e) => &e.attrs,
        syn::Expr::Unsafe(e) => &e.attrs,
        syn::Expr::While(e) => &e.attrs,
        _ => return false,
    };
    cfg_test(attrs)
}

struct TestPruner;

impl syn::visit_mut::VisitMut for TestPruner {
    fn visit_file_mut(&mut self, file: &mut syn::File) {
        if cfg_test(&file.attrs) {
            file.items.clear();
            return;
        }
        file.items.retain(|item| !item_is_test_only(item));
        syn::visit_mut::visit_file_mut(self, file);
    }

    fn visit_item_mod_mut(&mut self, module: &mut syn::ItemMod) {
        if let Some((_, items)) = &mut module.content {
            items.retain(|item| !item_is_test_only(item));
        }
        syn::visit_mut::visit_item_mod_mut(self, module);
    }

    fn visit_item_impl_mut(&mut self, item: &mut syn::ItemImpl) {
        item.items.retain(|entry| match entry {
            syn::ImplItem::Fn(item) => !is_test_fn_attr(&item.attrs),
            syn::ImplItem::Const(item) => !cfg_test(&item.attrs),
            syn::ImplItem::Macro(item) => !cfg_test(&item.attrs),
            _ => true,
        });
        syn::visit_mut::visit_item_impl_mut(self, item);
    }

    fn visit_item_trait_mut(&mut self, item: &mut syn::ItemTrait) {
        item.items.retain(|entry| match entry {
            syn::TraitItem::Fn(item) => !is_test_fn_attr(&item.attrs),
            syn::TraitItem::Const(item) => !cfg_test(&item.attrs),
            syn::TraitItem::Macro(item) => !cfg_test(&item.attrs),
            _ => true,
        });
        syn::visit_mut::visit_item_trait_mut(self, item);
    }

    fn visit_block_mut(&mut self, block: &mut syn::Block) {
        block.stmts.retain(|stmt| !stmt_is_test_only(stmt));
        syn::visit_mut::visit_block_mut(self, block);
    }

    fn visit_expr_match_mut(&mut self, expr: &mut syn::ExprMatch) {
        expr.arms.retain(|arm| !cfg_test(&arm.attrs));
        syn::visit_mut::visit_expr_match_mut(self, expr);
    }
}

pub(crate) fn prune_test_syntax(file: &mut syn::File) {
    syn::visit_mut::VisitMut::visit_file_mut(&mut TestPruner, file);
}

pub(crate) fn source_may_contain_test_attr(text: &str) -> bool {
    text.contains("test") || text.contains("bench")
}

/// Strictly parse `source` so every syntactically malformed file always emits its
/// `audit_parse_error` [`AuditUncertainty`], then drop the AST immediately when `may_match` is
/// `false` so files proven unable to match skip `TestPruner` and heavy AST visitors.
pub(crate) fn parse_audit_file_if_relevant(
    source: &AuditSource,
    skip_test_fns: bool,
    may_match: bool,
    uncertainties: &mut Vec<AuditUncertainty>,
) -> Option<syn::File> {
    let parsed = match rmc_engine_parser::parse_rust_file(&source.text, source.edition) {
        Ok(parsed) => parsed,
        Err(error) => {
            uncertainties.push(AuditUncertainty {
                file: Some(source.path.clone()),
                span: error.byte_range().and_then(range_u32),
                capability: "source_parsing".to_string(),
                reason: "audit_parse_error".to_string(),
                gap_ids: Vec::new(),
            });
            return None;
        }
    };
    if !may_match {
        return None;
    }
    let mut file = parsed.into_file();
    if skip_test_fns && source_may_contain_test_attr(&source.text) {
        prune_test_syntax(&mut file);
    }
    Some(file)
}

/// The arguments of a macro call, read as expressions (on-point slice 5, root cause 6.6): a
/// comma-separated list (`assert_eq!(a, b, "{}", c)`, `vec![a, b]`, `format!("{x}", x = 1)`) or a
/// repeat (`vec![a; n]`). A macro whose tokens are no such list (`macro_rules!`, `select!`) gives
/// none. The expressions keep the spans of the source tokens.
pub(crate) fn macro_argument_expressions(mac: &syn::Macro) -> Vec<syn::Expr> {
    use syn::parse::Parser;
    use syn::punctuated::Punctuated;
    if mac.tokens.is_empty() {
        return Vec::new();
    }
    if let Ok(list) =
        Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated.parse2(mac.tokens.clone())
    {
        return list.into_iter().collect();
    }
    let repeat = |input: syn::parse::ParseStream<'_>| -> syn::Result<Vec<syn::Expr>> {
        let value: syn::Expr = input.parse()?;
        input.parse::<syn::Token![;]>()?;
        let count: syn::Expr = input.parse()?;
        Ok(vec![value, count])
    };
    repeat.parse2(mac.tokens.clone()).unwrap_or_default()
}

fn range_u32(range: std::ops::Range<usize>) -> Option<(u32, u32)> {
    Some((
        u32::try_from(range.start).ok()?,
        u32::try_from(range.end).ok()?,
    ))
}

pub(crate) fn span_u32<T: syn::spanned::Spanned + ?Sized>(value: &T) -> Option<(u32, u32)> {
    range_u32(value.span().byte_range())
}

#[cfg(test)]
#[path = "../tests/syntax_tests.rs"]
mod tests;
