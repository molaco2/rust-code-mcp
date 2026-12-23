//! Confined BM25 indexing from one admitted workspace into one artifact root.

use crate::metrics::IndexingMetrics;
use crate::tantivy_adapter::{SOURCE_STATE_FILE, TantivyAdapter};
use crate::unified_parallel::{parallel_parse_batch, prepare_workspace, process_batch_errors};
use anyhow::{Context, Result};
use rmc_config::config::IndexerConfig;
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_engine_search::Bm25Search;
use rmc_indexing_sources::{EditionSource, pipeline::IndexerCore};
use rmc_workspace_fs::{ArtifactFs, ArtifactRel, MAX_READ_BYTES, WorkspaceFs, WorkspaceRoot};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Instant;

#[cfg(test)]
#[derive(Clone, Copy)]
enum IndexTestHookPoint {
    BeforeSyntaxEditionLoad,
    AfterSyntaxEditionLoad,
    BeforePrepare,
    AfterPrepare,
    AfterDeleteAllCommit,
}

#[cfg(test)]
thread_local! {
    static INDEX_TEST_HOOK: std::cell::RefCell<
        Option<Box<dyn FnMut(IndexTestHookPoint) -> Result<()>>>
    > = std::cell::RefCell::new(None);
}

#[cfg(test)]
fn has_index_test_hook() -> bool {
    INDEX_TEST_HOOK.with(|hook| hook.borrow().is_some())
}

#[cfg(test)]
fn run_index_test_hook(point: IndexTestHookPoint) -> Result<()> {
    INDEX_TEST_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(point)?;
        }
        Ok(())
    })
}

#[cfg(test)]
struct IndexTestHookGuard;

#[cfg(test)]
impl Drop for IndexTestHookGuard {
    fn drop(&mut self) {
        INDEX_TEST_HOOK.with(|hook| {
            hook.borrow_mut().take();
        });
    }
}

#[cfg(test)]
fn install_index_test_hook(
    hook: impl FnMut(IndexTestHookPoint) -> Result<()> + 'static,
) -> IndexTestHookGuard {
    INDEX_TEST_HOOK.with(|slot| {
        let previous = slot.borrow_mut().replace(Box::new(hook));
        assert!(previous.is_none(), "one indexing test hook per thread");
    });
    IndexTestHookGuard
}

#[derive(Debug, Clone, Default)]
pub struct IndexStats {
    pub total_files: usize,
    pub indexed_files: usize,
    pub unchanged_files: usize,
    pub skipped_files: usize,
    /// The chunks that this run wrote (0 when the index was already up to date).
    pub total_chunks: usize,
    /// The chunks in the index after the run, or `None` when the count could not be read.
    pub chunks_in_index: Option<usize>,
}

impl IndexStats {
    pub fn unchanged() -> Self {
        Self::default()
    }
}

#[derive(Debug)]
pub enum IndexFileResult {
    Indexed { chunks_count: usize },
    Unchanged,
    Skipped,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkspaceIndexState {
    pub version: u8,
    pub workspace_identity: String,
    pub fingerprint: String,
    pub indexed_files: usize,
    /// Graph whose checked semantic facts shaped chunks, or `None` for syntax-only indexing.
    ///
    /// Not part of [`matches_workspace_sources`] (pure source identity). Readiness Fresh still
    /// requires this id to match CURRENT (or both absent) so graph-shaped chunks do not stay
    /// Fresh after a CURRENT move (I-04). Full equality drives confined reindex reuse.
    #[serde(default)]
    pub semantic_graph_id: Option<String>,
}

impl WorkspaceIndexState {
    /// Workspace-source freshness: identity + content fingerprint + file count.
    ///
    /// Ignores [`Self::semantic_graph_id`]; readiness Fresh also requires equal graph ids
    /// (or both absent) so multi-server source checks stay separate from graph-shaped BM25.
    pub fn matches_workspace_sources(&self, other: &Self) -> bool {
        self.version == other.version
            && self.workspace_identity == other.workspace_identity
            && self.fingerprint == other.fingerprint
            && self.indexed_files == other.indexed_files
    }
}

/// Graph and BM25 identities derived from the same request's source bytes.
#[derive(Debug)]
pub struct WorkspaceIndexObservation {
    fingerprint: Option<Result<String>>,
    state: Result<WorkspaceIndexState>,
}

impl WorkspaceIndexObservation {
    pub fn graph_fingerprint(&self) -> Option<Result<&str, &anyhow::Error>> {
        self.fingerprint.as_ref().map(|value| value.as_deref())
    }
    pub fn index_state(&self) -> Result<&WorkspaceIndexState, &anyhow::Error> {
        self.state.as_ref()
    }
    pub fn into_parts(self) -> (Option<Result<String>>, Result<WorkspaceIndexState>) {
        (self.fingerprint, self.state)
    }
}

pub struct UnifiedIndexer {
    core: IndexerCore,
    tantivy: TantivyAdapter,
    artifact_root: ArtifactFs,
    metrics: IndexingMetrics,
    backend: EmbeddingBackend,
    edition_source: EditionSource,
}

impl UnifiedIndexer {
    pub async fn for_bm25(
        cache_path: &Path,
        tantivy_root: ArtifactFs,
        codebase_loc: Option<usize>,
    ) -> Result<Self> {
        Self::for_bm25_with_backend(
            cache_path,
            tantivy_root,
            codebase_loc,
            EmbeddingBackend::default(),
        )
        .await
    }

    pub async fn for_bm25_with_backend(
        cache_path: &Path,
        tantivy_root: ArtifactFs,
        codebase_loc: Option<usize>,
        backend: EmbeddingBackend,
    ) -> Result<Self> {
        let config = codebase_loc
            .map(|loc| IndexerConfig::for_codebase_size(loc, cache_path))
            .unwrap_or_else(|| IndexerConfig::default(cache_path));
        let core = IndexerCore::with_backend(cache_path, Some(config.core), backend.clone())?;
        let tantivy = TantivyAdapter::new(config.tantivy, tantivy_root.clone())?;
        Ok(Self {
            core,
            tantivy,
            artifact_root: tantivy_root,
            metrics: IndexingMetrics::new(),
            backend,
            edition_source: EditionSource::None,
        })
    }

    /// Where this indexer gets syntax editions; the default is [`EditionSource::None`] (no process).
    pub fn with_edition_source(mut self, source: EditionSource) -> Self {
        self.edition_source = source;
        self
    }

    pub fn backend(&self) -> &EmbeddingBackend {
        &self.backend
    }

    /// Compatibility entry point that admits the directory once, then uses only its handle.
    pub async fn index_directory(&mut self, directory: &Path) -> Result<IndexStats> {
        let workspace = WorkspaceRoot::open(directory)?.handle();
        self.index_workspace(&workspace, false).await
    }

    pub async fn index_directory_parallel(&mut self, directory: &Path) -> Result<IndexStats> {
        self.index_directory(directory).await
    }

    pub async fn index_workspace(
        &mut self,
        workspace: &WorkspaceFs,
        force_reindex: bool,
    ) -> Result<IndexStats> {
        self.index_workspace_with_snapshot(workspace, None, force_reindex)
            .await
    }

    pub async fn index_workspace_with_snapshot(
        &mut self,
        workspace: &WorkspaceFs,
        snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
        force_reindex: bool,
    ) -> Result<IndexStats> {
        let started = Instant::now();
        let mut stats = IndexStats::default();
        // 05.34: compare under the snapshot's own planning mode, so an
        // explicit-input snapshot is not judged by the legacy workspace identity.
        let snapshot = match snapshot {
            Some(snapshot) => {
                (rmc_graph_store::compute_fingerprint_for_manifest(workspace, snapshot.manifest())?
                    == snapshot.fingerprint())
                .then_some(snapshot)
            }
            None => None,
        };
        self.core.set_graph_snapshot(snapshot)?;
        #[cfg(test)]
        run_index_test_hook(IndexTestHookPoint::BeforeSyntaxEditionLoad)?;
        self.core
            .set_current_syntax_editions(Some(workspace), &self.edition_source)?;
        #[cfg(test)]
        run_index_test_hook(IndexTestHookPoint::AfterSyntaxEditionLoad)?;
        #[cfg(test)]
        run_index_test_hook(IndexTestHookPoint::BeforePrepare)?;
        let prepared = prepare_workspace(workspace, &self.core, &mut stats)?;
        #[cfg(test)]
        run_index_test_hook(IndexTestHookPoint::AfterPrepare)?;
        let state = WorkspaceIndexState {
            version: 4,
            workspace_identity: workspace_identity(workspace),
            fingerprint: prepared_index_fingerprint(
                &prepared.fingerprint,
                self.core.syntax_edition_identity().as_deref(),
            ),
            indexed_files: prepared.sources.len(),
            semantic_graph_id: snapshot.map(|snapshot| snapshot.graph_id().to_string()),
        };
        if !force_reindex
            && read_workspace_index_state(&self.artifact_root)?.as_ref() == Some(&state)
        {
            if current_workspace_index_state_with_snapshot(
                workspace,
                snapshot,
                &self.edition_source,
            )? != state
            {
                self.invalidate_unpublished_index()?;
                anyhow::bail!("workspace indexing inputs changed before unchanged-state reuse");
            }
            stats.unchanged_files = state.indexed_files;
            stats.chunks_in_index = self.chunks_in_index();
            self.finalize_metrics(&stats, started.elapsed());
            return Ok(stats);
        }

        let batch_size = self.core.calculate_safe_batch_size()?;
        // Clear the source-state marker once and stage delete_all; production commits once
        // after all batches are indexed (M-059 / Issue 43).
        self.tantivy.begin_rebuild()?;
        #[cfg(test)]
        if has_index_test_hook() {
            self.tantivy.commit()?;
            run_index_test_hook(IndexTestHookPoint::AfterDeleteAllCommit)?;
        }
        let mut sources = prepared.sources.into_iter();
        let mut hard_failures = 0usize;
        loop {
            let batch = sources.by_ref().take(batch_size).collect::<Vec<_>>();
            if batch.is_empty() {
                break;
            }
            let parse_started = Instant::now();
            let (processed, errors) = parallel_parse_batch(&self.core, batch);
            self.metrics.parse_duration += parse_started.elapsed();
            hard_failures = hard_failures.saturating_add(process_batch_errors(&errors, &mut stats));
            if processed.is_empty() {
                continue;
            }
            let index_started = Instant::now();
            let mut batch_chunks = 0usize;
            let stage_result: Result<()> = (|| {
                for file in &processed {
                    self.tantivy.index_chunks_in_rebuild(&file.chunks)?;
                    batch_chunks += file.chunks.len();
                }
                Ok(())
            })();
            if let Err(error) = stage_result {
                let _ = self.tantivy.rollback();
                return Err(error);
            }
            self.metrics.index_duration += index_started.elapsed();
            stats.indexed_files += processed.len();
            stats.total_chunks += batch_chunks;
        }
        let commit_started = Instant::now();
        self.tantivy.commit_rebuild()?;
        self.metrics.index_duration += commit_started.elapsed();
        // TM-06: a cancelled background merge is only logged by Tantivy. Settle
        // merges first and fail the call (leaving the marker unpublished) rather
        // than reporting success over a degraded BM25 index.
        self.tantivy
            .settle_background_merges()
            .context("settle Tantivy background merges before source-state publication")?;
        match current_workspace_index_state_with_snapshot(workspace, snapshot, &self.edition_source)
        {
            Ok(observed) if observed == state => {
                // A policy-excluded source is a deliberate index boundary and remains part of
                // the source fingerprint. A hard/transient processing failure is different: do
                // not publish Fresh or suppress its retry merely because another file succeeded.
                let meaningful_result = stats.indexed_files > 0 || state.indexed_files == 0;
                if hard_failures == 0 && meaningful_result {
                    publish_workspace_index_state(&self.artifact_root, &observed)?;
                } else {
                    tracing::warn!(
                        hard_failures,
                        indexed_files = stats.indexed_files,
                        prepared_files = state.indexed_files,
                        "source-state marker remains absent because indexing was incomplete",
                    );
                }
            }
            Ok(_) => {
                self.invalidate_unpublished_index()?;
                anyhow::bail!("workspace indexing inputs changed before source-state publication");
            }
            Err(error) => {
                self.invalidate_unpublished_index()?;
                return Err(error).context(
                    "revalidate workspace indexing inputs before source-state publication",
                );
            }
        }
        stats.chunks_in_index = self.chunks_in_index();
        self.finalize_metrics(&stats, started.elapsed());
        Ok(stats)
    }

    /// The chunks of the committed index. A failed count is `None`: it does not fail the run.
    fn chunks_in_index(&self) -> Option<usize> {
        match self.tantivy.chunk_count() {
            Ok(count) => usize::try_from(count).ok(),
            Err(error) => {
                tracing::warn!(error = %error, "could not count the chunks of the BM25 index");
                None
            }
        }
    }

    pub async fn delete_file_chunks(&mut self, file_path: &Path) -> Result<()> {
        // Adapter invalidates the freshness marker before the writer op (M-059).
        self.tantivy.delete_file_chunks(file_path)
    }

    pub fn commit(&mut self) -> Result<()> {
        self.tantivy.commit()
    }

    pub fn metrics(&self) -> &IndexingMetrics {
        &self.metrics
    }
    pub fn create_bm25_search(&self) -> Result<Bm25Search> {
        self.tantivy.create_bm25_search()
    }

    fn invalidate_unpublished_index(&mut self) -> Result<()> {
        self.tantivy.delete_all()?;
        self.tantivy.commit()?;
        Ok(())
    }

    fn finalize_metrics(&mut self, stats: &IndexStats, duration: std::time::Duration) {
        self.metrics.total_duration = duration;
        self.metrics.total_files = stats.total_files;
        self.metrics.indexed_files = stats.indexed_files;
        self.metrics.skipped_files = stats.skipped_files;
        self.metrics.unchanged_files = stats.unchanged_files;
        self.metrics.total_chunks = stats.total_chunks;
        self.metrics.cache_hit_rate = if stats.total_files == 0 {
            0.0
        } else {
            stats.unchanged_files as f64 / stats.total_files as f64
        };
        self.metrics.log_summary();
    }
}

pub fn current_workspace_index_state(
    workspace: &WorkspaceFs,
    editions: &EditionSource,
) -> Result<WorkspaceIndexState> {
    current_workspace_index_state_with_snapshot(workspace, None, editions)
}

pub fn current_workspace_index_state_with_snapshot(
    workspace: &WorkspaceFs,
    snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    editions: &EditionSource,
) -> Result<WorkspaceIndexState> {
    observe_workspace_index_inputs(workspace, snapshot, editions)
        .into_parts()
        .1
}

/// Capture the old v4 BM25 marker and the manifest fingerprint from one bounded source observation.
/// Only final identities are retained. A source-consumer error does not discard an observed graph
/// fingerprint; a failed graph/config observation still cannot prove BM25 fresh.
pub fn observe_workspace_index_inputs(
    workspace: &WorkspaceFs,
    snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    editions: &EditionSource,
) -> WorkspaceIndexObservation {
    let core = IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default());
    let mut core = match core {
        Ok(core) => core,
        Err(error) => return index_observation_error(workspace, snapshot, error.into()),
    };
    if let Err(error) = core.set_current_syntax_editions(Some(workspace), editions) {
        return index_observation_error(workspace, snapshot, error.into());
    }
    let mut source_digest = Sha256::new();
    let mut indexed_files = 0usize;
    let observed = rmc_graph_store::observe_workspace_sources(
        workspace,
        snapshot.map(|snapshot| snapshot.manifest()),
        |path, size| core.should_process_file(path, size),
        |path, bytes| {
            std::str::from_utf8(bytes)
                .with_context(|| format!("source is not UTF-8: {}", path.display()))?;
            source_digest.update(path.as_os_str().as_encoded_bytes());
            source_digest.update([0]);
            source_digest.update(bytes);
            source_digest.update([0xff]);
            indexed_files += 1;
            Ok(())
        },
    );
    let (fingerprint, sources) = observed.into_parts();
    let state = (|| {
        if let Some(Err(error)) = &fingerprint {
            anyhow::bail!("{error:#}");
        }
        sources?;
        let snapshot = snapshot.filter(|snapshot| {
            fingerprint
                .as_ref()
                .and_then(|value| value.as_ref().ok())
                .is_some_and(|fingerprint| fingerprint == snapshot.fingerprint())
        });
        core.set_graph_snapshot(snapshot)?;
        Ok(WorkspaceIndexState {
            version: 4,
            workspace_identity: workspace_identity(workspace),
            fingerprint: prepared_index_fingerprint(
                &format!("{:x}", source_digest.finalize()),
                core.syntax_edition_identity().as_deref(),
            ),
            indexed_files,
            semantic_graph_id: snapshot.map(|snapshot| snapshot.graph_id().to_string()),
        })
    })();
    WorkspaceIndexObservation { fingerprint, state }
}

fn index_observation_error(
    workspace: &WorkspaceFs,
    snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    error: anyhow::Error,
) -> WorkspaceIndexObservation {
    let fingerprint = snapshot.map(|snapshot| {
        rmc_graph_store::compute_fingerprint_for_manifest(workspace, snapshot.manifest())
    });
    WorkspaceIndexObservation {
        fingerprint,
        state: Err(error),
    }
}

/// Compatibility entry point for a precomputed graph fingerprint. The snapshot shapes chunks only
/// when it matches; this entry point still reads BM25 sources. Request readiness uses
/// [`observe_workspace_index_inputs`] to share the physical source observation as well.
pub fn current_workspace_index_state_with_fingerprint(
    workspace: &WorkspaceFs,
    snapshot: Option<(&rmc_graph_store::OpenedSnapshot, &str)>,
    editions: &EditionSource,
) -> Result<WorkspaceIndexState> {
    let mut core =
        IndexerCore::with_backend(Path::new("unused"), None, EmbeddingBackend::default())?;
    let mut stats = IndexStats::default();
    let snapshot = snapshot.and_then(|(snapshot, fingerprint)| {
        (fingerprint == snapshot.fingerprint()).then_some(snapshot)
    });
    core.set_graph_snapshot(snapshot)?;
    core.set_current_syntax_editions(Some(workspace), editions)?;
    let prepared = prepare_workspace(workspace, &core, &mut stats)?;
    Ok(WorkspaceIndexState {
        version: 4,
        workspace_identity: workspace_identity(workspace),
        fingerprint: prepared_index_fingerprint(
            &prepared.fingerprint,
            core.syntax_edition_identity().as_deref(),
        ),
        indexed_files: prepared.sources.len(),
        semantic_graph_id: snapshot.map(|snapshot| snapshot.graph_id().to_string()),
    })
}

fn prepared_index_fingerprint(
    source_fingerprint: &str,
    syntax_edition_identity: Option<&str>,
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"rmc-index-state-v4");
    digest.update((source_fingerprint.len() as u64).to_le_bytes());
    digest.update(source_fingerprint.as_bytes());
    match syntax_edition_identity {
        Some(identity) => {
            digest.update([1]);
            digest.update((identity.len() as u64).to_le_bytes());
            digest.update(identity.as_bytes());
        }
        None => digest.update([0]),
    }
    format!("{:x}", digest.finalize())
}

pub fn read_workspace_index_state(root: &ArtifactFs) -> Result<Option<WorkspaceIndexState>> {
    let rel = source_state_rel()?;
    let Some(identity) = root.stat_optional(&rel)? else {
        return Ok(None);
    };
    let max = usize::try_from(identity.size()).context("source-state size exceeds usize")?;
    anyhow::ensure!(
        max <= MAX_READ_BYTES,
        "source-state file exceeds byte budget"
    );
    let bytes = root.read_bounded(&rel, max)?.into_bytes();
    Ok(Some(
        serde_json::from_slice(&bytes).context("decode source-state marker")?,
    ))
}

fn publish_workspace_index_state(root: &ArtifactFs, state: &WorkspaceIndexState) -> Result<()> {
    root.publish_small_file_atomic(&source_state_rel()?, &serde_json::to_vec(state)?)?;
    Ok(())
}

fn source_state_rel() -> Result<ArtifactRel> {
    ArtifactRel::new(SOURCE_STATE_FILE).map_err(Into::into)
}

fn workspace_identity(workspace: &WorkspaceFs) -> String {
    let identity = workspace.identity();
    format!("{}:{}", identity.device(), identity.inode())
}

#[cfg(test)]
#[path = "../tests/unified_tests.rs"]
mod tests;
