//! Build and publish graph snapshots, then warm the selected embedding cache.

use std::path::PathBuf;
use std::sync::Arc;

use rmc_engine_embeddings::{EmbeddingGenerator, EmbeddingProviderUsage};
use rmc_graph_model::{NodeId, NodeKind};
use rmc_graph_similarity::{
    embed_prepared_embeddings, prepare_embeddings_for, write_embedding_cache,
};
use rmc_graph_store::OpenedSnapshot;
use rmc_runtime::RuntimeState;
use rmc_runtime::project_paths::resolve_embedding_backend_for_mcp;
use rmcp::{ErrorData as McpError, model::CallToolResult};
use serde::Serialize;

use crate::params::BuildHypergraphParams;
use crate::response::{
    ReadinessRefusal, internal_error, json_result, open_workspace_snapshot_for_store,
    unit_inputs_refusal,
};

#[derive(Debug, Serialize)]
pub(crate) struct BuildHypergraphResponse {
    pub(crate) graph_id: String,
    pub(crate) workspace_root: String,
    pub(crate) fingerprint: String,
    pub(crate) node_count: u64,
    pub(crate) binding_count: u64,
    pub(crate) usage_count: u64,
    /// True when the build reused the published snapshot and ran no graph pass.
    pub(crate) reused: bool,
    /// Why the build ran the graph passes (only when `reused` is false): `force_rebuild`, a
    /// reuse refusal of the published snapshot (for example `expansion_input_gap`), or
    /// `no_reusable_snapshot` (no snapshot, or its inputs changed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rebuild_reason: Option<&'static str>,
    /// True when the published graph id is not the one that was current before the build. A
    /// rebuild of unchanged inputs gives the same graph id, so it is false.
    pub(crate) graph_changed: bool,
    /// Items that have an embedding for the profile after the run.
    pub(crate) embedded_items: Option<u64>,
    pub(crate) embedding_profile: Option<String>,
    pub(crate) embedder_version: Option<String>,
    /// Present whenever `embed_items` was requested, even when nothing had to
    /// be embedded, so a caller can always tell what the run spent.
    pub(crate) provider_usage: Option<BuildHypergraphProviderUsage>,
    /// The embedding units (an item has one or more) of the run:
    /// `total = cached + carried_over + embedded`. Present whenever `embed_items` was requested.
    pub(crate) embedding_units: Option<EmbeddingUnitCounts>,
    /// On-point slice 2 (proposal 8.4): a rebuild without `embed_items` carries the vectors of
    /// every embedder of the previous snapshot over, by input hash and with no provider call, and
    /// says how many units each still misses. Absent when nothing was carried (no rebuild, no
    /// earlier vectors, or `embed_items`, whose warm-up carries its own profile).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) embedding_carry: Vec<rmc_runtime::EmbeddingCarryReport>,
    /// Present only when the unit-input file was captured by an older capture bridge (step 8d): the build used it,
    /// but it proves less; the note names the file, both bridges and the recapture command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stale_capture: Option<rmc_runtime::StaleCapture>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stale_capture_message: Option<String>,
}

/// The embedding units of one warm-up. `total = cached + carried_over + embedded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct EmbeddingUnitCounts {
    /// Every unit that the items of the snapshot need for the profile.
    pub(crate) total: u64,
    /// Units already in the embedding cache of this snapshot.
    pub(crate) cached: u64,
    /// Units copied from another snapshot of the same workspace (the same text hash and
    /// embedder), not embedded again.
    pub(crate) carried_over: u64,
    /// Units that this run sent to the embedder.
    pub(crate) embedded: u64,
}

impl EmbeddingUnitCounts {
    /// The counts of a prepared warm-up: `pending` units are still to embed after the cache read
    /// and the carry-over.
    pub(crate) fn of_prepared(total: usize, carried_over: usize, pending: usize) -> Self {
        let (total, carried_over, embedded) = (total as u64, carried_over as u64, pending as u64);
        Self {
            total,
            cached: total.saturating_sub(carried_over + embedded),
            carried_over,
            embedded,
        }
    }
}

/// Why a build ran the graph passes. `None` when it reused the published snapshot.
pub(crate) fn rebuild_reason(
    reused: bool,
    force_rebuild: bool,
    refusal: Option<&rmc_graph_build::SnapshotReuseRefusal>,
) -> Option<&'static str> {
    if reused {
        return None;
    }
    if force_rebuild {
        return Some("force_rebuild");
    }
    Some(match refusal {
        Some(rmc_graph_build::SnapshotReuseRefusal::ExpansionInputGap { .. }) => {
            "expansion_input_gap"
        }
        Some(rmc_graph_build::SnapshotReuseRefusal::NestedExpansionWithoutDefinition {
            ..
        }) => "nested_expansion_without_definition",
        Some(rmc_graph_build::SnapshotReuseRefusal::UnwrappedExpansionWithoutDefinition {
            ..
        }) => "unwrapped_expansion_without_definition",
        None => "no_reusable_snapshot",
    })
}

/// What the embedding warm-up spent, as reported by the provider.
///
/// `cost_source` uses the T19 vocabulary: `provider_response` when the
/// provider returned a cost, `unavailable` otherwise. A cost is never
/// derived from token counts, so `cost` stays null unless the provider
/// reported one.
#[derive(Debug, Serialize)]
pub(crate) struct BuildHypergraphProviderUsage {
    /// True when a provider-backed embedding call ran for this build.
    pub(crate) provider_reported: bool,
    pub(crate) request_count: u64,
    pub(crate) input_count: u64,
    /// Client-side token estimate, not a provider number.
    pub(crate) estimated_tokens: u64,
    /// Provider responses that carried a `usage` object.
    pub(crate) usage_sample_count: u64,
    pub(crate) prompt_tokens: Option<u64>,
    pub(crate) total_tokens: Option<u64>,
    pub(crate) cost: Option<f64>,
    pub(crate) cost_sample_count: u64,
    pub(crate) cost_source: &'static str,
    pub(crate) cost_unavailable: bool,
}

impl BuildHypergraphProviderUsage {
    /// Zero usage when no provider-backed call ran (fully cached warm-up, or
    /// a local backend); otherwise the provider's own numbers.
    pub(crate) fn from_run(usage: Option<&EmbeddingProviderUsage>) -> Self {
        let Some(usage) = usage else {
            return Self {
                provider_reported: false,
                request_count: 0,
                input_count: 0,
                estimated_tokens: 0,
                usage_sample_count: 0,
                prompt_tokens: None,
                total_tokens: None,
                cost: None,
                cost_sample_count: 0,
                cost_source: "unavailable",
                cost_unavailable: true,
            };
        };
        Self {
            provider_reported: true,
            request_count: usage.request_count,
            input_count: usage.input_count,
            estimated_tokens: usage.estimated_tokens,
            usage_sample_count: usage.usage_sample_count,
            prompt_tokens: usage.prompt_tokens,
            total_tokens: usage.total_tokens,
            cost: usage.cost,
            cost_sample_count: usage.cost_sample_count,
            cost_source: if usage.cost.is_some() {
                "provider_response"
            } else {
                "unavailable"
            },
            cost_unavailable: usage.cost.is_none(),
        }
    }
}

/// Writer contention is expected runtime state, not an MCP transport fault.
#[derive(serde::Serialize)]
struct WorkspaceBusyResponse<'a> {
    status: &'static str,
    code: &'static str,
    workspace_root: &'a str,
    source_state: &'static str,
    retryable: bool,
    message: &'static str,
}

#[derive(serde::Serialize)]
struct WorkspaceRecoveryResponse<'a> {
    outcome: &'static str,
    code: &'static str,
    workspace_root: &'a str,
    source_state: &'static str,
    graph_refreshed: bool,
    message: &'static str,
}

/// Per-root test gates at the actual operation seams. Cleanup opens a gate before removing it so
/// an early error or panic cannot strand a request or affect a later test using the same root.
#[cfg(any(test, feature = "test-support"))]
pub mod operation_test_hook {
    use rmc_workspace_fs::RootIdentity;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};
    use tokio::sync::Notify;

    /// Deterministic pause point for build/search concurrency tests.
    #[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
    pub enum Point {
        AfterBuild,
        MissingSearch,
    }

    #[derive(Default)]
    struct Gate {
        arrivals: AtomicUsize,
        arrived: Notify,
        open: AtomicBool,
        released: Notify,
    }

    impl Gate {
        async fn pause(&self) {
            self.arrivals.fetch_add(1, Ordering::SeqCst);
            self.arrived.notify_waiters();
            loop {
                let released = self.released.notified();
                if self.open.load(Ordering::SeqCst) {
                    return;
                }
                released.await;
            }
        }

        fn release(&self) {
            self.open.store(true, Ordering::SeqCst);
            self.released.notify_waiters();
        }
    }

    type Gates = HashMap<(RootIdentity, Point), Arc<Gate>>;
    fn gates() -> &'static Mutex<Gates> {
        static GATES: OnceLock<Mutex<Gates>> = OnceLock::new();
        GATES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub struct Hook {
        root: RootIdentity,
        point: Point,
        gate: Arc<Gate>,
    }

    pub fn install(root: RootIdentity, point: Point) -> Hook {
        let gate = Arc::new(Gate::default());
        let mut gates = gates().lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            !gates.contains_key(&(root, point)),
            "test hook already installed for this root"
        );
        gates.insert((root, point), Arc::clone(&gate));
        Hook { root, point, gate }
    }

    pub async fn pause(root: RootIdentity, point: Point) {
        let gate = gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(root, point))
            .cloned();
        if let Some(gate) = gate {
            gate.pause().await;
        }
    }

    impl Hook {
        pub async fn await_arrivals(&self, count: usize) {
            loop {
                let arrived = self.gate.arrived.notified();
                if self.gate.arrivals.load(Ordering::SeqCst) >= count {
                    return;
                }
                arrived.await;
            }
        }

        pub fn release(&self) {
            self.gate.release();
        }
    }

    impl Drop for Hook {
        fn drop(&mut self) {
            self.gate.release();
            gates()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&(self.root, self.point));
        }
    }
}

/// How long `prepare` waits for a running background build of its workspace, per round: the
/// batch budget of a build.
const PREPARE_BUILD_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const PREPARE_BUILD_JOIN_ROUNDS: usize = 3;

pub async fn build_hypergraph(
    params: BuildHypergraphParams,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    let dir = PathBuf::from(&params.directory);
    let workspace = runtime.admit_workspace(&dir).map_err(|error| {
        McpError::invalid_params(
            format!("cannot admit workspace {}: {error}", params.directory),
            None,
        )
    })?;

    // 4d (§1.6/§7-F) + §3.5 single coordinator: the runtime owns the workspace lock AND the warm
    // `EditSession`s, so take the workspace exclusive lock after admission and before build work. A
    // (re)build then serializes against everything else keyed on this workspace — live `EditSession`s
    // (`act_edit`/`simulate_edit`) and background sync. Without it `build_and_persist`
    // could publish a fresh snapshot out from under an in-flight edit (the router-path race this lock
    // closes). Held across the blocking build, the embedding-cache write, AND the post-build session
    // eviction below; the key is the admitted root identity, so path aliases to the same workspace
    // serialize without name-based canonicalization.
    //
    // On-point slice 2: a background build of the gate holds the writer lease, not this lock, so
    // `prepare` first waits for it (as it queued behind the interactive build's lock before). A
    // background build starts only under this lock, so none can start while `prepare` holds it.
    let mut workspace_lock = None;
    for _ in 0..PREPARE_BUILD_JOIN_ROUNDS {
        runtime
            .wait_for_background_build(&workspace, PREPARE_BUILD_JOIN_TIMEOUT)
            .await;
        let lock = runtime
            .workspace_locks()
            .lock_exclusive_root(&workspace, &dir)
            .await;
        if !runtime.background_build_running(&workspace) {
            workspace_lock = Some(lock);
            break;
        }
    }
    let workspace_lock = match workspace_lock {
        Some(lock) => lock,
        // Builds kept starting between the wait and the lock: the lease check below reports busy.
        None => {
            runtime
                .workspace_locks()
                .lock_exclusive_root(&workspace, &dir)
                .await
        }
    };
    // P10 R4: the whole locked sequence (build, publish, options, eviction, warm-up) runs in one
    // runtime-owned task that owns the guard, so a dropped request can neither release the lock
    // between the publish and the eviction nor skip the eviction.
    let runtime = runtime.clone();
    workspace_lock
        .run_owned(move |workspace_lock| async move {
            build_hypergraph_locked(params, &runtime, workspace, workspace_lock).await
        })
        .await
        .map_err(|e| McpError::internal_error(format!("build_hypergraph task failed: {e}"), None))?
}

async fn build_hypergraph_locked(
    params: BuildHypergraphParams,
    runtime: &RuntimeState,
    workspace: rmc_workspace_fs::WorkspaceFs,
    workspace_lock: rmc_runtime::WorkspaceLockGuard,
) -> Result<CallToolResult, McpError> {
    // Legacy Cargo planning can update Cargo.lock. Share edit exclusion before input resolution,
    // and retain it while publication evicts the warm session and optional warm-up completes.
    let operation_lease = match runtime
        .edit_sessions()
        .lease_under(&workspace_lock, runtime.artifact_root())
    {
        Ok(lease) => lease,
        Err(error)
            if error
                .downcast_ref::<rmc_runtime::WorkspaceSessionBusy>()
                .is_some() =>
        {
            return json_result(&WorkspaceBusyResponse {
                status: "busy",
                code: "workspace_session_busy",
                workspace_root: &params.directory,
                source_state: "unchanged",
                retryable: true,
                message: rmc_runtime::WORKSPACE_SESSION_BUSY,
            });
        }
        Err(error) => return Err(internal_error("workspace edit lease")(error)),
    };
    if let Err(error) =
        rmc_graph_store::require_clean_artifact_journal(&workspace, runtime.artifact_root())
    {
        if error
            .downcast_ref::<rmc_runtime::WorkspaceRecoveryRequired>()
            .is_some()
        {
            return json_result(&WorkspaceRecoveryResponse {
                outcome: "refused",
                code: "recovery_required",
                workspace_root: &params.directory,
                source_state: "unchanged",
                graph_refreshed: false,
                message: "workspace transaction metadata requires explicit recovery before publishing a graph; run `rust-edit recover` (or `act(action=\"recover\")` when built with `--features rust-edit`) before calling workspace(action=\"prepare\")",
            });
        }
        return Err(internal_error("workspace journal preflight")(error));
    }
    let embed_items = params.embed_items.unwrap_or(false);
    let embedding_profile = params.embedding_profile.clone();

    // The host policy (never a request parameter) supplies the plan source; no prior build is needed.
    // Pass the already-held writer lease so process-free source refresh never re-acquires it.
    let mut opts = match runtime
        .resolve_build_options_with_lease(&workspace, &operation_lease)
        .await
    {
        Ok(opts) => opts,
        Err(setup) => {
            return ReadinessRefusal::requires_unit_inputs(&params.directory, &setup)
                .into_tool_result();
        }
    };
    opts.force_rebuild = params.force_rebuild.unwrap_or(false);
    if let Some(scope) = &params.native_fact_scope {
        opts.fact_scope = match scope {
            crate::params::NativeFactScopeParam::WorkspaceOnly => {
                rmc_graph_build::NativeFactScope::WorkspaceOnly
            }
            crate::params::NativeFactScopeParam::WorkspaceAndDependencies => {
                rmc_graph_build::NativeFactScope::WorkspaceAndDependencies
            }
        };
    }
    // Step 8d: an older capture still builds, but it proves less; the response names the recapture.
    let stale_capture = match (&opts.plan_source, &opts.input_file_witness) {
        (rmc_graph_build::UnitPlanSource::Explicit(inputs), Some(file)) => {
            let path = if file.absolute {
                file.path.clone()
            } else {
                workspace.admitted_label().join(&file.path)
            };
            rmc_runtime::StaleCapture::check(
                &inputs.producer.bridge,
                workspace.admitted_label(),
                &path,
            )
        }
        _ => None,
    };
    let graph_store = runtime
        .workspace_graph_store(&workspace)
        .map_err(internal_error("workspace_graph_store"))?;
    // The graph that is current before the build, so the response can say whether it changed.
    let previous_graph_id = rmc_graph_store::current_graph_id(&graph_store)
        .ok()
        .flatten();
    // On-point slice 2 (proposal 8.4): the embedders with vectors in that snapshot, whose vectors
    // a rebuild carries over (only without `embed_items`, whose warm-up carries its own profile).
    let previous_embedders = if embed_items {
        Default::default()
    } else {
        let (embedder_runtime, embedder_workspace) = (runtime.clone(), workspace.clone());
        tokio::task::spawn_blocking(move || embedder_runtime.current_embedders(&embedder_workspace))
            .await
            .unwrap_or_default()
    };
    let force_rebuild = opts.force_rebuild;
    // build_and_persist runs Cargo planning + the native graph passes + snapshot
    // writes synchronously. Hand off to the runtime's dedicated reusable build
    // lane so the tokio runtime stays responsive, sequential builds reuse the
    // same OS thread/glibc arena, and glibc heap pages are trimmed immediately
    // after temporary build state drops.
    let build_workspace = workspace.clone();
    let build_runtime = runtime.clone();
    let build_lease = Arc::clone(&operation_lease);
    let result = runtime
        .run_on_build_lane(move || {
            build_runtime.build_graph_snapshot_with_lease(&build_workspace, &build_lease, opts)
        })
        .await
        .map_err(|e| McpError::internal_error(format!("graph build lane error: {e}"), None))?;
    let result = match result {
        Ok(result) => result,
        // Downcast before any `format!` (which would lose the type): the setup result is a normal tool result.
        Err(error) => match unit_inputs_refusal(runtime, &params.directory, &error) {
            Some(refusal) => return refusal.into_tool_result(),
            None => {
                return Err(McpError::internal_error(
                    format!("build_hypergraph failed: {error:#}"),
                    None,
                ));
            }
        },
    };

    #[cfg(any(test, feature = "test-support"))]
    operation_test_hook::pause(workspace.identity(), operation_test_hook::Point::AfterBuild).await;

    // §3.5 single coordinator: `build_and_persist` has now PUBLISHED a fresh `CURRENT` snapshot for
    // `dir`, so any warm `EditSession` is frozen against the PREVIOUS snapshot and the read-side
    // pending-edits caveat is no longer owed (disk matches the published graph). Evict the warm
    // session + clear the pending flag UNDER THE STILL-HELD workspace lock, so no edit can open a
    // session between the publish and this eviction and a later edit re-opens against the fresh graph
    // instead of silently reusing the stale one. This runs right after the PUBLISH and BEFORE the
    // optional embedding warm-up below: the warm-up only writes the snapshot's embedding-cache sub-DB
    // and does NOT change the published graph identity, so if it fails and returns early (`?`) the
    // snapshot is STILL freshly published and the stale session MUST still be evicted (closes the 4d
    // embed-failure gap). Unconditional on success (reused or rebuilt — a reused snapshot still means
    // disk matches the published graph). A FAILED build returned early via `?` above, so it never
    // reaches here.
    runtime
        .notify_snapshot_republished_root(&workspace, &workspace_lock)
        .map_err(|error| {
            McpError::internal_error(format!("evict warm edit session: {error}"), None)
        })?;

    let embedding_carry = if result.reused || previous_embedders.is_empty() {
        Vec::new()
    } else {
        let (carry_runtime, carry_workspace) = (runtime.clone(), workspace.clone());
        tokio::task::spawn_blocking(move || {
            carry_runtime.carry_embeddings_after_publish(
                &carry_workspace,
                &previous_embedders,
                &|| false,
            )
        })
        .await
        .unwrap_or_default()
    };

    let warmup = if embed_items {
        // Slice 5a: run the exclusive embedding warm-up (model load, snapshot open, embedding
        // reads, and cache write) on blocking workers WITHOUT acquiring read-admission semaphores,
        // while the outer `run_owned` task retains `workspace_lock` even if the inner step panics.
        let (directory, graph_store) = (params.directory.clone(), graph_store.clone());
        let warmup_lease = Arc::clone(&operation_lease);
        let warmup = workspace_lock
            .run_exclusive_blocking(async move {
                let _warmup_lease = warmup_lease;
                workspace.revalidate_admitted_label().map_err(|error| {
                    McpError::internal_error(
                        format!("revalidate workspace label for embedding backend: {error}"),
                        None,
                    )
                })?;
                let backend = resolve_embedding_backend_for_mcp(
                    embedding_profile.as_deref(),
                    workspace.admitted_label(),
                )
                .map_err(|msg| McpError::invalid_params(msg, None))?;
                let generator = EmbeddingGenerator::with_backend(backend.clone()).map_err(|e| {
                    McpError::invalid_params(
                        format!("Failed to initialize embedding generator: {e}"),
                        None,
                    )
                })?;
                let snap = open_workspace_snapshot_for_store(&graph_store, &directory)?;
                let item_ids = collect_item_node_ids(&snap)?;
                let prepared = prepare_embeddings_for(&snap, &item_ids, generator.backend())
                    .map_err(|e| {
                        McpError::internal_error(format!("prepare embeddings failed: {e:#}"), None)
                    })?;
                let units = EmbeddingUnitCounts::of_prepared(
                    prepared.total_requested,
                    prepared.carried_over,
                    prepared.pending.len(),
                );
                let resolved = embed_prepared_embeddings(prepared, &generator)
                    .await
                    .map_err(|e| {
                        McpError::internal_error(
                            format!("embed prepared items failed: {e:#}"),
                            None,
                        )
                    })?;
                let embedded_items = resolved.embeddings.len() as u64;
                if !resolved.writes.is_empty() {
                    write_embedding_cache(&snap, &resolved.embedder_version, &resolved.writes)
                        .map_err(|e| {
                            McpError::internal_error(
                                format!("write embedding cache failed: {e:#}"),
                                None,
                            )
                        })?;
                }
                Ok::<_, McpError>((
                    Some(embedded_items),
                    Some(backend.profile.name().to_string()),
                    Some(backend.display_identity()),
                    Some(BuildHypergraphProviderUsage::from_run(
                        resolved.provider_usage.as_ref(),
                    )),
                    Some(units),
                ))
            })
            .await
            .map_err(|e| {
                McpError::internal_error(format!("embedding warm-up task failed: {e}"), None)
            })?;
        warmup?
    } else {
        (None, None, None, None, None)
    };
    let _workspace_lock = workspace_lock;
    let (embedded_items, embedding_profile, embedder_version, provider_usage, embedding_units) =
        warmup;

    json_result(&BuildHypergraphResponse {
        rebuild_reason: rebuild_reason(
            result.reused,
            force_rebuild,
            result.warm_reuse_refusal.as_ref(),
        ),
        graph_changed: previous_graph_id.as_deref() != Some(result.graph_id.as_str()),
        graph_id: result.graph_id,
        workspace_root: result.workspace_root.display().to_string(),
        fingerprint: result.fingerprint,
        node_count: result.node_count,
        binding_count: result.binding_count,
        usage_count: result.usage_count,
        reused: result.reused,
        embedded_items,
        embedding_profile,
        embedder_version,
        provider_usage,
        embedding_units,
        embedding_carry,
        stale_capture_message: stale_capture
            .as_ref()
            .map(rmc_runtime::StaleCapture::message),
        stale_capture,
    })
}

fn collect_item_node_ids(snap: &OpenedSnapshot) -> Result<Vec<NodeId>, McpError> {
    let rtxn = snap
        .read_txn()
        .map_err(|e| McpError::internal_error(format!("read snapshot txn: {e:#}"), None))?;
    let mut node_ids = Vec::new();
    for entry in rtxn
        .nodes()
        .map_err(|e| McpError::internal_error(format!("scan nodes_by_id: {e:#}"), None))?
    {
        let (id, node) =
            entry.map_err(|e| McpError::internal_error(format!("read node entry: {e:#}"), None))?;
        if node.kind != NodeKind::Item {
            continue;
        }
        if node.file.is_none() || node.span.is_none() {
            continue;
        }
        node_ids.push(id);
    }
    Ok(node_ids)
}

#[cfg(test)]
#[path = "../tests/graph_core_build_tests.rs"]
mod tests;
