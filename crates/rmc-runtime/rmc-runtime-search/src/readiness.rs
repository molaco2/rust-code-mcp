//! Single source of truth for semantic-retrieval readiness.
//!
//! Every vector-aware endpoint (search, get_similar_code, similar_to_item,
//! codemap, health) decides whether it may run KNN by consulting [`assess`].
//! The critical invariant lives here: on a `Missing` or `Stale` snapshot,
//! callers must NOT embed or hash current source bytes at snapshot spans —
//! the spans no longer line up with the workspace, so doing so would silently
//! produce wrong vectors. [`Readiness::knn_policy`] is the one place that
//! enforces this rule.
//!
//! P10 (10.08–10.12): a request observes readiness once, under its workspace read guard, on a
//! blocking thread that owns the guard. [`ReadinessEvidence`] holds the one `open_current` result,
//! the one manifest fingerprint of that snapshot, the BM25 observation against that same snapshot,
//! and the session freshness and external-edit state; [`assess`] and [`assess_bm25_state`] only map
//! it, and an observation `Err` never maps to Fresh. [`SnapshotRead`] binds the evidence to the guard,
//! so every read of one response uses the evidence's snapshot (one graph revision per response).
//! Rule: every synchronous store call made under a shared guard runs on a blocking thread
//! ([`crate::WorkspaceLockGuard::run_blocking`]; reads with async steps use
//! [`crate::WorkspaceLockGuard::run_read`] so a pending step releases the blocking worker).

use std::sync::OnceLock;

use rmc_engine_embeddings::{EmbeddingBackend, ProfileRegistry};
use rmc_graph_store::{OpenedSnapshot, WorkspaceGraphStore};
use rmc_indexing::indexing::WorkspaceIndexState;
use rmc_workspace_fs::{ArtifactFs, RootIdentity, WorkspaceFs};

use crate::project_paths::ProjectPaths;
use crate::{BuildInputPolicy, ReadFreshness, WorkspaceLockGuard, WorkspaceLockRegistry};
use rmc_runtime_context::{ReducedCoverage, SnapshotInputState};

/// Read-only runtime access for a readiness observation; callers use static dispatch.
#[doc(hidden)]
pub trait ReadinessRuntime {
    fn workspace_locks(&self) -> &WorkspaceLockRegistry;
    fn observe_session(&self, guard: &WorkspaceLockGuard) -> SessionEvidence;
    fn workspace_graph_store(&self, workspace: &WorkspaceFs)
    -> anyhow::Result<WorkspaceGraphStore>;
    fn artifact_root(&self) -> &ArtifactFs;
    fn build_input_policy(&self) -> &BuildInputPolicy;
    /// Optional scoped strong snapshot cache owned by the runtime.
    fn snapshot_cache(&self) -> Option<&rmc_graph_store::SnapshotReadCache> {
        None
    }
}

/// Freshness of the persisted hypergraph snapshot relative to the workspace.
pub enum SnapshotState {
    /// No snapshot exists for this workspace.
    Missing,
    /// A snapshot exists but its fingerprint no longer matches the workspace,
    /// so its spans cannot be trusted against current source bytes.
    Stale {
        current_fingerprint: String,
        snapshot_fingerprint: String,
    },
    /// The snapshot fingerprint matches the workspace; spans are trustworthy.
    Fresh,
}

/// Freshness of the persisted BM25 chunk index relative to the workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bm25State {
    /// No BM25 index exists (or none opens) at the active backend's tantivy path.
    Missing,
    /// The index opens, but the source fingerprint and/or stamped semantic_graph_id
    /// no longer match the workspace/CURRENT (or the marker is gone), so indexed
    /// chunks may reference rewritten files or an outdated graph shape.
    Stale,
    /// Source fingerprint matches and semantic_graph_id matches CURRENT (or both absent).
    Fresh,
}

/// Freshness state of one read: observed under its guard ([`ReadinessRuntime::observe_session`]) or
/// given by an entry point that passes a fixed state (compat callers and tests).
#[derive(Clone, Debug)]
pub struct SessionEvidence {
    pub freshness: ReadFreshness,
}

impl SessionEvidence {
    pub fn given(freshness: ReadFreshness) -> Self {
        Self { freshness }
    }

    /// No pending unrefreshed edit or interrupted graph publication.
    pub fn fresh() -> Self {
        Self::given(ReadFreshness::Fresh)
    }
}

/// Where a request's [`SessionEvidence`] comes from.
#[derive(Clone, Debug)]
pub enum SessionSource {
    /// Observe it under the read guard, into the evidence.
    Observe,
    Given(SessionEvidence),
}

/// What the evidence saw of the BM25 index at the request's tantivy path.
enum Bm25Observation {
    /// No index opens there.
    NoIndex,
    /// The index opens; its source-state marker is missing or unreadable.
    NoMarker {
        monitor: rmc_indexing::monitoring::HealthMonitor,
    },
    /// The stored marker, and the current state against the evidence's snapshot (`Err` when it
    /// could not be computed, a failed snapshot fingerprint included).
    Marker {
        monitor: rmc_indexing::monitoring::HealthMonitor,
        stored: WorkspaceIndexState,
        current: anyhow::Result<WorkspaceIndexState>,
    },
}

/// Verified snapshot, manifest fingerprint, and capture/sidecar input state observed
/// under a held shared [`WorkspaceLockGuard`] by `ensure_graph_ready`.
///
/// Carried alongside the SAME guard so downstream endpoints (`observe`, `discover`,
/// `build_codemap`) reuse the already-verified evidence without re-opening `CURRENT`,
/// re-hashing workspace sources, or re-parsing `unit-inputs`.
pub struct VerifiedSnapshotProbe {
    identity: RootIdentity,
    acquisition_id: u64,
    snapshot: OpenedSnapshot,
    fingerprint: String,
    input_state: SnapshotInputState,
    reduced_coverage: Option<ReducedCoverage>,
}

impl VerifiedSnapshotProbe {
    /// Bind a verified snapshot probe to the exact held `guard` (`identity` + `acquisition_id`).
    pub fn new(
        guard: &WorkspaceLockGuard,
        snapshot: OpenedSnapshot,
        fingerprint: String,
        input_state: SnapshotInputState,
        reduced_coverage: Option<ReducedCoverage>,
    ) -> Self {
        Self::new_for_acquisition(
            guard.identity(),
            guard.acquisition_id(),
            snapshot,
            fingerprint,
            input_state,
            reduced_coverage,
        )
    }

    /// Bind a verified snapshot probe using an explicit `(identity, acquisition_id)` captured from
    /// a held guard whose lifetime spans the blocking probe (including atomic `downgrade`).
    pub fn new_for_acquisition(
        identity: RootIdentity,
        acquisition_id: u64,
        snapshot: OpenedSnapshot,
        fingerprint: String,
        input_state: SnapshotInputState,
        reduced_coverage: Option<ReducedCoverage>,
    ) -> Self {
        debug_assert_eq!(snapshot.workspace().identity(), identity);
        Self {
            identity,
            acquisition_id,
            snapshot,
            fingerprint,
            input_state,
            reduced_coverage,
        }
    }

    pub fn identity(&self) -> RootIdentity {
        self.identity
    }

    pub fn acquisition_id(&self) -> u64 {
        self.acquisition_id
    }

    pub fn snapshot(&self) -> &OpenedSnapshot {
        &self.snapshot
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn input_state(&self) -> &SnapshotInputState {
        &self.input_state
    }

    pub fn reduced_coverage(&self) -> Option<&ReducedCoverage> {
        self.reduced_coverage.as_ref()
    }
}

/// One request's readiness observation (P10 10.08), made under its read guard on a blocking thread.
/// Evidence cannot outlive its guard, or be reused after a new lock acquisition:
///
/// ```compile_fail
/// use rmc_runtime_edit_sessions::WorkspaceLockGuard;
/// use rmc_runtime_search::readiness::{ReadinessEvidence, ReadinessRuntime, SessionEvidence, SessionSource};
/// fn retain_after_unlock(runtime: &impl ReadinessRuntime, guard: WorkspaceLockGuard) {
///     let evidence = ReadinessEvidence::observe(runtime, &guard,
///         SessionSource::Given(SessionEvidence::fresh()), None).unwrap();
///     drop(guard);
///     let _ = evidence.fingerprint();
/// }
/// ```
pub struct ReadinessEvidence<'g> {
    guard: &'g WorkspaceLockGuard,
    identity: RootIdentity,
    /// The request's one `open_current` result: the only snapshot the request reads.
    snapshot: anyhow::Result<Option<OpenedSnapshot>>,
    /// The one manifest fingerprint of the workspace for `snapshot` (its planning mode). Computed at
    /// most once, when BM25 is observed or on first use, on the thread that owns the guard.
    fingerprint: OnceLock<anyhow::Result<String>>,
    /// Unified capture/sidecar freshness of `snapshot` relative to the host [`BuildInputPolicy`].
    input_state: SnapshotInputState,
    /// Non-empty reduced static-plan coverage metadata from the active sidecar, if any.
    reduced_coverage: Option<ReducedCoverage>,
    /// Uninitialized when the request has not observed BM25 freshness.
    bm25: OnceLock<Bm25Observation>,
    session: SessionEvidence,
}

impl<'g> ReadinessEvidence<'g> {
    /// Observe readiness once for the workspace `guard` holds. Call on the blocking thread that owns
    /// the guard. `bm25`: the request's project paths when it reads BM25 freshness. Fails when the
    /// guard is foreign or the graph store cannot be derived (each endpoint keeps its own error).
    pub fn observe(
        runtime: &impl ReadinessRuntime,
        guard: &'g WorkspaceLockGuard,
        session: SessionSource,
        bm25: Option<&ProjectPaths>,
    ) -> anyhow::Result<Self> {
        Self::observe_with_probe(runtime, guard, session, bm25, None)
    }

    /// Observe readiness reusing a [`VerifiedSnapshotProbe`] captured under the SAME held `guard`.
    ///
    /// When `verified` matches `guard.identity()`, skips re-running `open_current`,
    /// `compute_fingerprint_for_manifest`, and `evaluate_snapshot_input_state_with_coverage`.
    pub fn observe_with_probe(
        runtime: &impl ReadinessRuntime,
        guard: &'g WorkspaceLockGuard,
        session: SessionSource,
        bm25: Option<&ProjectPaths>,
        verified: Option<VerifiedSnapshotProbe>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            runtime.workspace_locks().owns(guard),
            crate::WorkspaceLockError::WrongRegistry
        );
        let session = match session {
            SessionSource::Observe => runtime.observe_session(guard),
            SessionSource::Given(session) => session,
        };
        let graph_store = runtime.workspace_graph_store(guard.workspace_root())?;
        let policy = Some((runtime.artifact_root(), runtime.build_input_policy()));
        if let Some(probe) = verified
            && probe.acquisition_id == guard.acquisition_id()
            && probe.identity == guard.identity()
            && probe.snapshot.workspace().identity() == guard.identity()
        {
            let fingerprint = OnceLock::new();
            let _ = fingerprint.set(Ok(probe.fingerprint));
            let evidence = Self {
                guard,
                identity: guard.identity(),
                snapshot: Ok(Some(probe.snapshot)),
                fingerprint,
                input_state: probe.input_state,
                reduced_coverage: probe.reduced_coverage,
                bm25: OnceLock::new(),
                session,
            };
            if let (Some(paths), Some((artifacts, input_policy))) = (bm25, policy) {
                let _ = evidence.bm25.set(evidence.observe_bm25(
                    &graph_store,
                    paths,
                    artifacts,
                    input_policy,
                ));
            }
            return Ok(evidence);
        }
        Ok(Self::observe_store_with_policy(
            guard,
            &graph_store,
            bm25,
            policy,
            runtime.snapshot_cache(),
            session,
        ))
    }

    /// Lazily observe BM25 freshness under the evidence's held guard if not already observed.
    pub fn ensure_bm25_observed(
        &self,
        runtime: &impl ReadinessRuntime,
        paths: &ProjectPaths,
    ) -> anyhow::Result<()> {
        if self.bm25.get().is_some() {
            return Ok(());
        }
        anyhow::ensure!(
            runtime.workspace_locks().owns(self.guard),
            crate::WorkspaceLockError::WrongRegistry
        );
        let graph_store = runtime.workspace_graph_store(self.guard.workspace_root())?;
        let observation = self.observe_bm25(
            &graph_store,
            paths,
            runtime.artifact_root(),
            runtime.build_input_policy(),
        );
        let _ = self.bm25.set(observation);
        Ok(())
    }

    /// Whether BM25 freshness has already been observed on this evidence.
    pub fn has_bm25_observation(&self) -> bool {
        self.bm25.get().is_some()
    }

    /// Borrow the already-opened BM25 health monitor captured during [`Self::observe`], if an
    /// index opened at the request's Tantivy path.
    pub fn bm25_health_monitor(&self) -> Option<&rmc_indexing::monitoring::HealthMonitor> {
        match self.bm25.get()? {
            Bm25Observation::NoIndex => None,
            Bm25Observation::NoMarker { monitor } | Bm25Observation::Marker { monitor, .. } => {
                Some(monitor)
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn observe_store(
        guard: &'g WorkspaceLockGuard,
        graph_store: &WorkspaceGraphStore,
        bm25: Option<(&ProjectPaths, &ArtifactFs, &BuildInputPolicy)>,
        session: SessionEvidence,
    ) -> Self {
        let (paths, policy) = match bm25 {
            Some((paths, artifacts, policy)) => (Some(paths), Some((artifacts, policy))),
            None => (None, None),
        };
        Self::observe_store_with_policy(guard, graph_store, paths, policy, None, session)
    }

    pub(crate) fn observe_store_with_policy(
        guard: &'g WorkspaceLockGuard,
        graph_store: &WorkspaceGraphStore,
        bm25: Option<&ProjectPaths>,
        policy: Option<(&ArtifactFs, &BuildInputPolicy)>,
        snapshot_cache: Option<&rmc_graph_store::SnapshotReadCache>,
        session: SessionEvidence,
    ) -> Self {
        debug_assert_eq!(graph_store.workspace().identity(), guard.identity());
        let snapshot = match snapshot_cache {
            Some(cache) => rmc_graph_store::open_current_cached(graph_store, cache),
            None => rmc_graph_store::open_current(graph_store),
        };
        let (input_state, reduced_coverage) = match (&snapshot, policy) {
            (Ok(Some(snap)), Some((artifacts, input_policy))) => input_policy
                .evaluate_snapshot_input_state_with_coverage(
                    snap.workspace(),
                    artifacts.admitted_label(),
                    snap.manifest(),
                ),
            _ => (SnapshotInputState::Current, None),
        };
        let evidence = Self {
            guard,
            identity: guard.identity(),
            snapshot,
            fingerprint: OnceLock::new(),
            input_state,
            reduced_coverage,
            bm25: OnceLock::new(),
            session,
        };
        if let (Some(paths), Some((artifacts, input_policy))) = (bm25, policy) {
            let _ = evidence.bm25.set(evidence.observe_bm25(
                graph_store,
                paths,
                artifacts,
                input_policy,
            ));
        }
        evidence
    }

    fn observe_bm25(
        &self,
        graph_store: &WorkspaceGraphStore,
        paths: &ProjectPaths,
        artifacts: &ArtifactFs,
        policy: &BuildInputPolicy,
    ) -> Bm25Observation {
        let Ok(tantivy_root) = artifacts.open_subroot(&paths.tantivy_rel) else {
            return Bm25Observation::NoIndex;
        };
        let Ok(bm25) = rmc_indexing::indexing::open_bm25_search(tantivy_root.clone()) else {
            return Bm25Observation::NoIndex;
        };
        let monitor = rmc_indexing::monitoring::HealthMonitor::new(Some(std::sync::Arc::new(bm25)));
        let stored = match rmc_indexing::indexing::read_workspace_index_state(&tantivy_root) {
            Ok(Some(state)) => state,
            Ok(None) | Err(_) => return Bm25Observation::NoMarker { monitor },
        };
        let workspace = graph_store.workspace();
        // Both identities use one bounded source capture and the evidence's own snapshot. Retain
        // only the resulting graph fingerprint, not source text. A failed open is None (as before).
        // P11-D14: explicit and unconfigured modes take editions from the input set or none, never from Cargo.
        let editions = policy.edition_source(&workspace, artifacts, self.snapshot());
        let (fingerprint, current) = rmc_indexing::indexing::observe_workspace_index_inputs(
            &workspace,
            self.snapshot(),
            &editions,
        )
        .into_parts();
        if let Some(fingerprint) = fingerprint {
            // Observation runs before the evidence is exposed, so its lazy cell is still empty.
            let _ = self.fingerprint.set(fingerprint);
        }
        Bm25Observation::Marker {
            monitor,
            stored,
            current,
        }
    }

    /// Root identity of the workspace the evidence was observed for (= its guard's).
    pub fn identity(&self) -> RootIdentity {
        self.identity
    }

    /// The opened snapshot, when one exists and opened.
    pub fn snapshot(&self) -> Option<&OpenedSnapshot> {
        self.snapshot.as_ref().ok().and_then(Option::as_ref)
    }

    /// The `open_current` result itself, for endpoints that map an open failure.
    pub fn snapshot_result(&self) -> Result<Option<&OpenedSnapshot>, &anyhow::Error> {
        self.snapshot.as_ref().map(Option::as_ref)
    }

    /// Graph id of the evidence's snapshot: the one revision a response built from it renders.
    pub fn graph_id(&self) -> Option<&str> {
        self.snapshot().map(OpenedSnapshot::graph_id)
    }

    /// The manifest fingerprint of the workspace for the snapshot (`None` without one), computed at
    /// most once per evidence.
    pub fn fingerprint(&self) -> Option<Result<&str, &anyhow::Error>> {
        let snapshot = self.snapshot()?;
        let fingerprint = self.fingerprint.get_or_init(|| {
            rmc_graph_store::compute_fingerprint_for_manifest(
                snapshot.workspace(),
                snapshot.manifest(),
            )
        });
        Some(fingerprint.as_deref())
    }

    pub fn session(&self) -> &SessionEvidence {
        &self.session
    }

    /// Unified capture/sidecar freshness verdict of this evidence's snapshot relative to the host
    /// [`BuildInputPolicy`].
    pub fn input_state(&self) -> &SnapshotInputState {
        &self.input_state
    }

    /// Non-empty reduced static-plan coverage metadata from the active capture's sidecar, if any.
    pub fn reduced_coverage(&self) -> Option<&ReducedCoverage> {
        self.reduced_coverage.as_ref()
    }
}

/// A snapshot-bound read (P10 R6): the read guard and the one evidence observed under it. Every read
/// of the response goes through the evidence's snapshot while the guard is held.
pub struct SnapshotRead<'g> {
    guard: &'g WorkspaceLockGuard,
    evidence: ReadinessEvidence<'g>,
}

impl<'g> SnapshotRead<'g> {
    /// Bind `evidence` to the exact guard that observed it, not a later guard of the same root.
    pub fn new(
        guard: &'g WorkspaceLockGuard,
        evidence: ReadinessEvidence<'g>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            std::ptr::eq(evidence.guard, guard),
            "readiness evidence was observed under another lock acquisition"
        );
        anyhow::ensure!(
            evidence.identity == guard.identity(),
            "readiness evidence names another workspace than its read guard"
        );
        if let Some(snapshot) = evidence.snapshot() {
            anyhow::ensure!(
                snapshot.workspace().identity() == guard.identity(),
                "the evidence snapshot belongs to another workspace than the read guard"
            );
        }
        Ok(Self { guard, evidence })
    }

    pub fn guard(&self) -> &'g WorkspaceLockGuard {
        self.guard
    }

    pub fn evidence(&self) -> &ReadinessEvidence<'g> {
        &self.evidence
    }

    pub fn snapshot(&self) -> Option<&OpenedSnapshot> {
        self.evidence.snapshot()
    }

    pub fn session(&self) -> &SessionEvidence {
        self.evidence.session()
    }

    pub fn assess(&self, backend: &EmbeddingBackend) -> Readiness<'_> {
        assess(&self.evidence, backend)
    }

    /// Assess graph and BM25 freshness without resolving an embedding backend
    /// or probing cached embedding rows.
    pub fn assess_without_embeddings(&self) -> Readiness<'_> {
        assess_without_embeddings(&self.evidence)
    }

    /// Lazily observe BM25 freshness under the bound guard if not already observed.
    pub fn ensure_bm25_observed(
        &self,
        runtime: &impl ReadinessRuntime,
        paths: &ProjectPaths,
    ) -> anyhow::Result<()> {
        self.evidence.ensure_bm25_observed(runtime, paths)
    }
}

/// Outcome of a readiness assessment for a single workspace and embedder.
pub struct Readiness<'e> {
    /// The evidence's snapshot, if one opened (held regardless of freshness so that count helpers
    /// and stale diagnostics can still read graph metadata).
    pub snapshot: Option<&'e OpenedSnapshot>,
    pub snapshot_state: SnapshotState,
    /// Items with a cached embedding for the active embedder profile that pass
    /// the current input-policy and dimension checks.
    pub embedded_items_for_profile: u64,
    /// Items eligible for embedding (have an item kind, file, and span).
    pub total_eligible_items: u64,
    /// Whether a BM25 index exists at the active backend's tantivy path.
    /// Health uses this with graph-KNN readiness to produce the user-facing
    /// retrieval verdict.
    pub bm25_available: bool,
    /// Fingerprint-checked freshness of that BM25 index: the source-state record
    /// saved at index time is compared against the current workspace tree so
    /// a stale index is reported instead of masquerading as ready.
    pub bm25_state: Bm25State,
    pub diagnostics: Vec<String>,
}

/// Assess whether semantic retrieval is ready, from the request's `evidence` under the active
/// `backend`. Never errors: failures degrade into diagnostics and a conservative (non-fresh) state so
/// that callers stay on the safe side.
pub fn assess<'e>(
    evidence: &'e ReadinessEvidence<'_>,
    backend: &EmbeddingBackend,
) -> Readiness<'e> {
    assess_with_backend(evidence, Some(backend))
}

/// Assess graph and BM25 readiness from `evidence` without resolving an
/// embedding backend, opening embedding rows, or reading source bytes for
/// embedding coverage counts.
///
/// Embedding counts (`embedded_items_for_profile`, `total_eligible_items`)
/// stay `0`.
pub fn assess_without_embeddings<'e>(evidence: &'e ReadinessEvidence<'_>) -> Readiness<'e> {
    assess_with_backend(evidence, None)
}

fn assess_with_backend<'e>(
    evidence: &'e ReadinessEvidence<'_>,
    backend: Option<&EmbeddingBackend>,
) -> Readiness<'e> {
    let bm25_state = assess_bm25_state(evidence);
    let bm25_available = !matches!(bm25_state, Bm25State::Missing);

    let snap = match evidence.snapshot_result() {
        Ok(Some(snap)) => snap,
        Ok(None) => {
            let mut diagnostics = vec![
                "no hypergraph snapshot for this workspace; run workspace(action=\"prepare\") or call discover/observe to auto-prepare"
                    .to_string(),
            ];
            if matches!(bm25_state, Bm25State::Stale) {
                diagnostics.push(bm25_stale_diagnostic());
            }
            return Readiness {
                snapshot: None,
                snapshot_state: SnapshotState::Missing,
                embedded_items_for_profile: 0,
                total_eligible_items: 0,
                bm25_available,
                bm25_state,
                diagnostics,
            };
        }
        // Schema mismatch (and other open failures) must not look like a blank "missing graph"
        // (M-051 / H-011): surface the store error so versions + recovery appear in health/tools.
        Err(error) => {
            let mut diagnostics = vec![format!("{error:#}")];
            if matches!(bm25_state, Bm25State::Stale) {
                diagnostics.push(bm25_stale_diagnostic());
            }
            return Readiness {
                snapshot: None,
                snapshot_state: SnapshotState::Missing,
                embedded_items_for_profile: 0,
                total_eligible_items: 0,
                bm25_available,
                bm25_state,
                diagnostics,
            };
        }
    };

    let mut diagnostics: Vec<String> = Vec::new();
    let snapshot_fingerprint = snap.fingerprint().to_string();

    let mut input_stale_diagnostic: Option<String> = None;
    let snapshot_state = match evidence.fingerprint() {
        Some(Ok(cur)) => {
            if cur != snapshot_fingerprint {
                SnapshotState::Stale {
                    current_fingerprint: cur.to_string(),
                    snapshot_fingerprint: snapshot_fingerprint.clone(),
                }
            } else {
                match evidence.input_state() {
                    SnapshotInputState::Current => SnapshotState::Fresh,
                    SnapshotInputState::Recaptured { expected_path } => {
                        input_stale_diagnostic = Some(format!(
                            "hypergraph snapshot is stale (unit inputs recaptured at {}); semantic retrieval disabled — rebuild in progress or re-run workspace(action=\"prepare\") for this workspace",
                            expected_path.display()
                        ));
                        SnapshotState::Stale {
                            current_fingerprint: cur.to_string(),
                            snapshot_fingerprint: snapshot_fingerprint.clone(),
                        }
                    }
                    SnapshotInputState::PlanDrift { reason } => {
                        input_stale_diagnostic = Some(format!(
                            "hypergraph snapshot is stale ({reason}); rebuilds automatically on next read or workspace(action=\"prepare\")"
                        ));
                        SnapshotState::Stale {
                            current_fingerprint: cur.to_string(),
                            snapshot_fingerprint: snapshot_fingerprint.clone(),
                        }
                    }
                    SnapshotInputState::NeedsSetup(setup) => {
                        input_stale_diagnostic = Some(format!(
                            "hypergraph snapshot is stale ({}); semantic retrieval disabled",
                            setup
                        ));
                        SnapshotState::Stale {
                            current_fingerprint: cur.to_string(),
                            snapshot_fingerprint: snapshot_fingerprint.clone(),
                        }
                    }
                }
            }
        }
        Some(Err(_)) | None => {
            // Without a current fingerprint we cannot prove freshness, so treat
            // the snapshot as stale: this disables semantic retrieval rather
            // than risk embedding bytes against spans that may not line up.
            diagnostics.push(
                "could not compute the workspace fingerprint; semantic retrieval disabled to be safe"
                    .to_string(),
            );
            SnapshotState::Stale {
                current_fingerprint: String::new(),
                snapshot_fingerprint: snapshot_fingerprint.clone(),
            }
        }
    };

    let (embedded_items_for_profile, total_eligible_items) = match (backend, &snapshot_state) {
        (None, _) => (0, 0),
        (Some(backend), SnapshotState::Fresh) => match count_profile_rows(snap, backend) {
            Ok(counts) => counts,
            Err(_) => {
                diagnostics.push(
                    "could not read exact embedding coverage from the fresh snapshot; embedded/eligible item counts are unavailable"
                        .to_string(),
                );
                (0, 0)
            }
        },
        (Some(_), SnapshotState::Missing) => (0, 0),
        (Some(_), SnapshotState::Stale { .. }) => match count_metadata_eligible_items(snap) {
            Ok(total) => {
                diagnostics.push(
                    "exact embedding unit coverage is unavailable while the hypergraph snapshot is stale; rebuild the hypergraph to refresh semantic-readiness counts"
                        .to_string(),
                );
                (0, total)
            }
            Err(_) => {
                diagnostics.push(
                    "could not read snapshot item counts; embedded/eligible item counts are unavailable"
                        .to_string(),
                );
                (0, 0)
            }
        },
    };

    if let Some(diagnostic) = input_stale_diagnostic {
        diagnostics.push(diagnostic);
    } else if let SnapshotState::Stale {
        current_fingerprint,
        snapshot_fingerprint,
    } = &snapshot_state
    {
        let short = |fp: &str| -> String {
            if fp.is_empty() {
                "unknown".to_string()
            } else {
                fp.chars().take(12).collect()
            }
        };
        diagnostics.push(format!(
            "hypergraph snapshot is stale (snapshot fingerprint {}…, workspace {}); semantic retrieval disabled — re-run workspace(action=\"prepare\") for this workspace",
            short(snapshot_fingerprint),
            short(current_fingerprint),
        ));
    }

    // Step 8d: a snapshot built from an older capture is usable but proves less; name the recapture.
    if let Some(stale) = rmc_runtime_context::StaleCapture::of_snapshot(snap.manifest()) {
        diagnostics.push(stale.message());
    }
    if let Some(message) = evidence
        .reduced_coverage()
        .and_then(ReducedCoverage::diagnostic_message)
    {
        diagnostics.push(message);
    }

    if matches!(bm25_state, Bm25State::Stale) {
        diagnostics.push(bm25_stale_diagnostic());
    }

    Readiness {
        snapshot: Some(snap),
        snapshot_state,
        embedded_items_for_profile,
        total_eligible_items,
        bm25_available,
        bm25_state,
        diagnostics,
    }
}

/// BM25 freshness from the evidence's observation of the capability-loaded source state published
/// with the index. `Missing` when the evidence did not observe BM25.
pub fn assess_bm25_state(evidence: &ReadinessEvidence<'_>) -> Bm25State {
    match evidence.bm25.get() {
        None | Some(Bm25Observation::NoIndex) => Bm25State::Missing,
        Some(Bm25Observation::NoMarker { .. }) => Bm25State::Stale,
        // Sources via matches_workspace_sources; graph id separately so graph-shaped
        // chunks go Stale when CURRENT moves even if source fingerprint is unchanged (I-04).
        Some(Bm25Observation::Marker {
            stored,
            current: Ok(current),
            ..
        }) if stored.matches_workspace_sources(current)
            && stored.semantic_graph_id == current.semantic_graph_id =>
        {
            Bm25State::Fresh
        }
        Some(Bm25Observation::Marker { .. }) => Bm25State::Stale,
    }
}

fn bm25_stale_diagnostic() -> String {
    "BM25 chunk index is stale (workspace changed since last prepare); text search may reference deleted or rewritten files — re-run workspace(action=\"prepare\", target=\"bm25\", force_rebuild=true) for this workspace"
        .to_string()
}

/// Count, for a fresh snapshot, how many eligible nodes have every required
/// embedding unit cached for the active profile.
///
/// Backed by the bounded stat-validated `EmbedderSummaryCache` and zero-`Vec<f32>`
/// header decoding (`summarize_snapshot_embeddings`). Call only after the fingerprint
/// has been verified fresh.
fn count_profile_rows(
    snap: &OpenedSnapshot,
    backend: &EmbeddingBackend,
) -> anyhow::Result<(u64, u64)> {
    let summary = crate::embedder_summary_cache::cached_embedder_summary(snap)?;
    let active_version = backend.identity();
    match summary.embedders.get(&active_version) {
        Some(entry) => match entry.embedded_items {
            Some(embedded) => Ok((embedded, summary.total_eligible_items)),
            None => rmc_graph_similarity::count_profile_rows_for_backend(snap, backend),
        },
        None => Ok((0, summary.total_eligible_items)),
    }
}

/// The item-embedding coverage of one embedder that has rows in a snapshot's embedding cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEmbedderCoverage {
    /// The stored embedder identity (`EmbeddingBackend::identity`).
    pub embedder_version: String,
    /// The built-in or configured profile whose identity this is, when one
    /// matches.
    pub profile: Option<String>,
    /// The cached units of this embedder.
    pub units: u64,
    /// The eligible items that have every unit cached, and the eligible items, when the backend
    /// of the identity can render the inputs.
    pub item_counts: Option<(u64, u64)>,
}

/// Every embedder other than `active` that has rows in the embedding cache of
/// `snap`, in identity order, resolving configured profile names through
/// `registry` without mutating the shared snapshot embedder summary cache.
pub fn other_stored_embedders(
    snap: &OpenedSnapshot,
    active: &EmbeddingBackend,
    registry: &ProfileRegistry,
) -> anyhow::Result<Vec<StoredEmbedderCoverage>> {
    let summary = crate::embedder_summary_cache::cached_embedder_summary(snap)?;
    let active_version = active.identity();
    let mut out = Vec::with_capacity(summary.embedders.len());
    for entry in summary.embedders.values() {
        if entry.embedder_version == active_version {
            continue;
        }
        out.push(StoredEmbedderCoverage {
            profile: entry.profile.clone().or_else(|| {
                registry
                    .name_for_identity(&entry.embedder_version)
                    .map(str::to_owned)
            }),
            embedder_version: entry.embedder_version.clone(),
            units: entry.units,
            item_counts: entry
                .embedded_items
                .map(|embedded| (embedded, summary.total_eligible_items)),
        });
    }
    Ok(out)
}

fn count_metadata_eligible_items(snap: &OpenedSnapshot) -> anyhow::Result<u64> {
    let rtxn = snap.read_txn()?;
    let mut total_eligible_items: u64 = 0;
    for entry in rtxn.nodes()? {
        let (_id, node) = entry?;
        if is_metadata_eligible_item(&node) {
            total_eligible_items += 1;
        }
    }
    Ok(total_eligible_items)
}

fn is_metadata_eligible_item(node: &rmc_graph_model::Node) -> bool {
    node.item_kind.is_some() && node.file.is_some() && node.span.is_some()
}

/// Largest missing set that the `Auto` cost gate will auto-embed before
/// falling back to cached-only results.
pub const MAX_AUTO_EMBED: usize = 256;

/// Default `discover` (`by_content`, `similar_to`, `cluster`) embedding missing
/// policy:
/// - Local and unmetered profiles (`!backend.is_metered()`) auto-embed up to
///   [`MAX_AUTO_EMBED`] (256) missing units per call (leveraging
///   `carry_over_embeddings`).
/// - Metered remote profiles (`backend.is_metered()`) stay strictly cost-gated
///   (`CachedOnly`) so remote API spend never happens implicitly on a
///   `discover` read.
pub fn discover_missing_policy(backend: &EmbeddingBackend) -> rmc_graph_similarity::MissingPolicy {
    if backend.is_metered() {
        rmc_graph_similarity::MissingPolicy::CachedOnly
    } else {
        rmc_graph_similarity::MissingPolicy::Auto {
            max_missing: MAX_AUTO_EMBED,
        }
    }
}

/// Map a user's `allow_full_embed` opt-in to the KNN missing policy *before*
/// staleness is considered. `Some(true)` embeds everything; otherwise we
/// auto-fill only small missing sets. Compose with `Readiness::knn_policy`,
/// which can still downgrade this to "no KNN" on a missing/stale snapshot.
pub fn requested_missing_policy(
    allow_full_embed: Option<bool>,
) -> rmc_graph_similarity::MissingPolicy {
    match allow_full_embed {
        Some(true) => rmc_graph_similarity::MissingPolicy::ComputeAll,
        _ => rmc_graph_similarity::MissingPolicy::Auto {
            max_missing: MAX_AUTO_EMBED,
        },
    }
}

/// When `Auto` gated to cached-only because the missing set was too large,
/// produce the actionable diagnostic the plan specifies. Returns `None`
/// otherwise.
pub fn cost_gate_diagnostic(stats: &rmc_graph_similarity::KnnStats) -> Option<String> {
    if stats.gated_to_cached_only {
        Some(format!(
            "{} embedding units missing; pass allow_full_embed=true or run workspace(action=\"prepare\", embed_items=true) for this embedding_profile.",
            stats.missing_candidates
        ))
    } else {
        None
    }
}

impl Readiness<'_> {
    pub fn is_fresh(&self) -> bool {
        matches!(self.snapshot_state, SnapshotState::Fresh)
    }

    /// The step-8d note when the snapshot was built from an older capture (its message is also in `diagnostics`).
    pub fn stale_capture(&self) -> Option<rmc_runtime_context::StaleCapture> {
        self.snapshot
            .and_then(|snap| rmc_runtime_context::StaleCapture::of_snapshot(snap.manifest()))
    }

    /// THE single staleness-enforcement point. Given an endpoint's requested
    /// cost-gate policy, return the effective KNN missing policy, or `None`
    /// when semantic retrieval must not run at all (missing/stale snapshot).
    /// On a stale snapshot we must never embed or hash bytes at stale spans.
    pub fn knn_policy(
        &self,
        requested: rmc_graph_similarity::MissingPolicy,
    ) -> Option<rmc_graph_similarity::MissingPolicy> {
        match self.snapshot_state {
            SnapshotState::Fresh => Some(requested),
            SnapshotState::Missing | SnapshotState::Stale { .. } => None,
        }
    }

    /// Canonical user-facing reason a vector-only tool is unavailable, always
    /// naming `workspace(action="prepare")` (or the store's schema-mismatch recovery). `None` when Fresh.
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self.snapshot_state {
            SnapshotState::Fresh => None,
            SnapshotState::Missing => Some(self.diagnostics.first().map(String::as_str).unwrap_or(
                "no hypergraph snapshot for this workspace; run workspace(action=\"prepare\") for this workspace",
            )),
            SnapshotState::Stale { .. } => Some(
                "hypergraph snapshot is stale; re-run workspace(action=\"prepare\") for this workspace",
            ),
        }
    }
}

// rmc-boundary: test-tooling
#[cfg(test)]
#[path = "../tests/readiness_tests.rs"]
mod tests;
