//! Tantivy adapter for BM25 keyword indexing
//!
//! This module encapsulates all Tantivy-specific operations, providing a clean
//! interface for indexing and searching code chunks using the BM25 algorithm.
//!
//! ## Overview
//!
//! The `TantivyAdapter` provides:
//! - **Thread-safe indexing**: Configurable writer with multi-threading support
//! - **Batch operations**: Efficient bulk indexing of code chunks
//! - **File-based deletion**: Remove all chunks for modified/deleted files
//! - **BM25 search creation**: Build search instances from the index
//!
//! ## Architecture
//!
//! ```text
//! TantivyAdapter
//!     ├─ Index (persistent on disk)
//!     ├─ IndexWriter (exclusive, one per adapter)
//!     └─ ChunkSchema (field definitions)
//! ```
//!
//! ## Refactoring Notes
//!
//! This module was extracted during Phase 2 refactoring to separate concerns:
//! - Moved from `unified.rs` (1047 LOC → 743 LOC)
//! - Encapsulates all Tantivy-specific logic
//! - Reduces coupling with vector store and embedding components
//!
//! ## Examples
//!
//! ```rust,no_run
//! use rmc_indexing_bm25::indexing::TantivyAdapter;
//! use rmc_config::config::TantivyConfig;
//! use rmc_workspace_fs::ArtifactFs;
//!
//! # fn example() -> anyhow::Result<()> {
//! // Create adapter with configuration
//! # fn root() -> ArtifactFs { unimplemented!() }
//! let config = TantivyConfig::default();
//! let mut adapter = TantivyAdapter::new(config, root())?;
//!
//! // Index chunks (chunks from ChunkSchema)
//! // adapter.index_chunks(&chunks)?;
//!
//! // Commit changes
//! adapter.commit()?;
//!
//! // Create BM25 search instance
//! let bm25 = adapter.create_bm25_search()?;
//! # Ok(())
//! # }
//! ```

use anyhow::{Context, Result, bail};
use rmc_config::config::TantivyConfig;
use rmc_engine_chunker::CodeChunk;
use rmc_engine_search::Bm25Search;
use rmc_engine_search::schema::ChunkSchema;
use rmc_workspace_fs::{ArtifactFileLock, ArtifactFs, ArtifactRel, ErrorCode};
use std::path::Path;
use std::sync::Arc;
use tantivy::{Index, IndexWriter, TantivyError, doc};

use super::tantivy_directory::{ConfinementFaults, open_or_create_index_with_faults};

/// Process-shared exclusive lock for BM25/index rebuild writers (PR-19 / M-052).
const INDEX_REBUILD_LOCK: &str = ".rmc-index-rebuild.lock";

/// UnifiedIndexer freshness marker (M-059). Low-level writes must clear this first.
pub(crate) const SOURCE_STATE_FILE: &str = ".rmc-source-state-v2.json";

/// Stable refuse when another process or adapter holds the index rebuild lock.
pub(crate) const INDEX_REBUILD_LOCK_BUSY: &str =
    "index rebuild refused: another writer holds the index rebuild lock";

/// Acquire the writer-only index rebuild lock without blocking (PR-19 / M-052).
///
/// Contending writers refuse with [`INDEX_REBUILD_LOCK_BUSY`]. The lock is held for the
/// lifetime of [`TantivyAdapter`] so UnifiedIndexer rebuild entrypoints cannot overlap.
fn try_acquire_index_rebuild_lock(root: &ArtifactFs) -> Result<ArtifactFileLock> {
    let rel = ArtifactRel::new(INDEX_REBUILD_LOCK).context("construct index rebuild lock path")?;
    root.try_lock_file(&rel).map_err(|error| {
        if error.code() == ErrorCode::LockBusy {
            anyhow::anyhow!(INDEX_REBUILD_LOCK_BUSY)
        } else {
            anyhow::Error::from(error).context("lock index rebuild")
        }
    })
}

fn source_state_rel() -> Result<ArtifactRel> {
    ArtifactRel::new(SOURCE_STATE_FILE).map_err(Into::into)
}

/// Adapter for Tantivy BM25 indexing operations.
///
/// Mutative methods invalidate the UnifiedIndexer source-state marker before any
/// writer change (M-059). The adapter is not a freshness authority and never
/// publishes a marker — only [`super::unified::UnifiedIndexer`] does.
pub struct TantivyAdapter {
    /// Tantivy index
    index: Index,
    /// Index writer (absent only after a failed writer reopen)
    writer: Option<IndexWriter>,
    /// Writer configuration, reused when merges are settled
    config: TantivyConfig,
    /// Schema for code chunks
    schema: ChunkSchema,
    /// Artifact root holding the index and source-state marker.
    artifact_root: ArtifactFs,
    /// Refusals raised by the confined index directory, background merges included.
    faults: Arc<ConfinementFaults>,
    /// True after [`Self::begin_rebuild`] invalidated the source-state marker for an active rebuild.
    rebuild_active: bool,
    /// Number of Tantivy writer commits executed by this adapter (test verification only).
    #[cfg(test)]
    commit_count: usize,
    /// Exclusive rebuild admission (released when the adapter is dropped).
    _rebuild_lock: ArtifactFileLock,
}

/// Create the writer; map Tantivy lock busy to the stable rebuild refuse.
fn open_writer(index: &Index, config: &TantivyConfig) -> Result<IndexWriter> {
    let total_memory_budget = config.memory_budget_mb * config.num_threads * 1024 * 1024;
    match index.writer_with_num_threads(config.num_threads, total_memory_budget) {
        Ok(writer) => Ok(writer),
        Err(TantivyError::LockFailure(_, _)) => bail!(INDEX_REBUILD_LOCK_BUSY),
        Err(error) => Err(error).context("Failed to create Tantivy writer"),
    }
}

impl TantivyAdapter {
    /// Create a new TantivyAdapter with configuration
    pub fn new(config: TantivyConfig, root: ArtifactFs) -> Result<Self> {
        // Writer-only rebuild lock first (try): concurrent adapters refuse cleanly (M-052).
        let rebuild_lock = try_acquire_index_rebuild_lock(&root)?;

        let schema = ChunkSchema::new();
        let (index, faults) =
            open_or_create_index_with_faults(root.clone(), schema.schema().clone())
                .context("Failed to open or create confined Tantivy index")?;

        let writer = open_writer(&index, &config)?;

        tracing::info!(
            "Tantivy configured: {}MB total budget, {} threads",
            config.memory_budget_mb * config.num_threads,
            config.num_threads
        );

        Ok(Self {
            index,
            writer: Some(writer),
            config,
            schema,
            artifact_root: root,
            faults,
            rebuild_active: false,
            #[cfg(test)]
            commit_count: 0,
            _rebuild_lock: rebuild_lock,
        })
    }

    fn writer(&mut self) -> Result<&mut IndexWriter> {
        self.writer
            .as_mut()
            .context("Tantivy writer is unavailable after a failed merge settle")
    }

    /// Refusal log shared with the confined index directory (merge threads
    /// included), for tests that assert the degraded-BM25 path.
    #[cfg(test)]
    pub(crate) fn confinement_faults(&self) -> &ConfinementFaults {
        &self.faults
    }

    #[cfg(test)]
    pub(crate) fn commit_count(&self) -> usize {
        self.commit_count
    }

    #[cfg(test)]
    pub(crate) fn reset_commit_count(&mut self) {
        self.commit_count = 0;
    }

    /// Drop the source-state freshness marker before any low-level write (M-059).
    fn invalidate_source_state_marker(&self) -> Result<()> {
        let marker = source_state_rel()?;
        if self.artifact_root.stat_optional(&marker)?.is_some() {
            self.artifact_root.remove_file(&marker)?;
            self.artifact_root.sync_dir(&ArtifactRel::root())?;
        }
        Ok(())
    }

    /// Index a single chunk to Tantivy
    pub fn index_chunk(&mut self, chunk: &CodeChunk) -> Result<()> {
        self.invalidate_source_state_marker()?;
        self.add_chunk_document(chunk)
    }

    /// Index multiple chunks to Tantivy
    pub fn index_chunks(&mut self, chunks: &[CodeChunk]) -> Result<()> {
        self.invalidate_source_state_marker()?;
        for chunk in chunks {
            self.add_chunk_document(chunk)?;
        }
        Ok(())
    }

    /// Begin a full rebuild: invalidate the source-state marker once and stage `delete_all`
    /// without an intermediate commit (M-059 / Issue 43).
    pub(crate) fn begin_rebuild(&mut self) -> Result<()> {
        self.invalidate_source_state_marker()?;
        self.writer()?
            .delete_all_documents()
            .context("Failed to delete all Tantivy documents")?;
        self.rebuild_active = true;
        Ok(())
    }

    /// Stage one file's chunks during an active rebuild without redundant marker stats.
    pub(crate) fn index_chunks_in_rebuild(&mut self, chunks: &[CodeChunk]) -> Result<()> {
        if !self.rebuild_active {
            self.invalidate_source_state_marker()?;
            self.rebuild_active = true;
        }
        for chunk in chunks {
            self.add_chunk_document(chunk)?;
        }
        Ok(())
    }

    /// Commit staged rebuild writes once without redundant marker re-invalidation.
    /// Rolls back uncommitted writer state if commit fails so the adapter stays clean.
    pub(crate) fn commit_rebuild(&mut self) -> Result<()> {
        if !self.rebuild_active {
            self.invalidate_source_state_marker()?;
        }
        self.rebuild_active = false;
        let committed = self.writer()?.commit();
        if let Err(error) = committed {
            let _ = self.rollback();
            return Err(error).context("Failed to commit Tantivy index");
        }
        #[cfg(test)]
        {
            self.commit_count += 1;
        }
        Ok(())
    }

    fn add_chunk_document(&mut self, chunk: &CodeChunk) -> Result<()> {
        let chunk_json =
            serde_json::to_string(chunk).context("Failed to serialize chunk to JSON")?;

        let document = doc!(
            self.schema.chunk_id => chunk.id.to_string(),
            self.schema.content => chunk.content.as_str(),
            self.schema.symbol_name => chunk.context.symbol_name.as_str(),
            self.schema.symbol_kind => chunk.context.symbol_kind.as_str(),
            self.schema.file_path => chunk.context.file_path.display().to_string(),
            self.schema.module_path => chunk.context.module_path.join("::"),
            self.schema.docstring => chunk.context.docstring.as_deref().unwrap_or(""),
            self.schema.chunk_json => chunk_json,
        );
        self.writer()?
            .add_document(document)
            .context("Failed to add document to Tantivy")?;

        Ok(())
    }

    /// Delete all chunks for a specific file
    pub fn delete_file_chunks(&mut self, file_path: &Path) -> Result<()> {
        self.invalidate_source_state_marker()?;
        let file_path_str = file_path
            .to_str()
            .context("cannot delete Tantivy chunks for a non-UTF-8 file path")?;

        let term = tantivy::Term::from_field_text(self.schema.file_path, file_path_str);
        let query = tantivy::query::TermQuery::new(term, tantivy::schema::IndexRecordOption::Basic);

        self.writer()?.delete_query(Box::new(query))?;

        tracing::debug!("Deleted Tantivy chunks for file: {}", file_path_str);
        Ok(())
    }

    /// Delete all documents from the index
    pub fn delete_all(&mut self) -> Result<()> {
        self.rebuild_active = false;
        self.invalidate_source_state_marker()?;
        self.writer()?
            .delete_all_documents()
            .context("Failed to delete all Tantivy documents")?;
        Ok(())
    }

    /// Commit all pending changes
    pub fn commit(&mut self) -> Result<()> {
        // Durable write path: clear marker even if only commit is called (M-059).
        self.rebuild_active = false;
        self.invalidate_source_state_marker()?;
        self.writer()?
            .commit()
            .context("Failed to commit Tantivy index")?;
        #[cfg(test)]
        {
            self.commit_count += 1;
        }
        Ok(())
    }

    /// Rollback uncommitted changes
    pub fn rollback(&mut self) -> Result<()> {
        self.rebuild_active = false;
        self.writer()?
            .rollback()
            .context("Failed to rollback Tantivy writer")?;
        Ok(())
    }

    /// Wait for Tantivy background merge threads, then fail on any refusal the
    /// confined index directory recorded (TM-06 / RW-12).
    ///
    /// Tantivy runs merges off-thread and only logs a cancelled merge, so
    /// without this a refused merge read/write would leave a successful index
    /// call over a silently degraded BM25 index. Callers must settle merges
    /// before publishing an index as fresh.
    pub fn settle_background_merges(&mut self) -> Result<()> {
        self.rebuild_active = false;
        let writer = self
            .writer
            .take()
            .context("Tantivy writer is unavailable after a failed merge settle")?;
        // `wait_merging_threads` consumes the writer, so reopen one for reuse.
        let waited = writer.wait_merging_threads();
        self.writer = Some(open_writer(&self.index, &self.config)?);
        waited.context("Failed to join Tantivy background merge threads")?;
        if let Some(fault) = self.faults.drain() {
            bail!("BM25 index degraded: {fault}");
        }
        Ok(())
    }

    /// Get reference to the Tantivy index
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// The chunks (documents) of the last commit of the index.
    pub fn chunk_count(&self) -> Result<u64> {
        let reader = self
            .index
            .reader()
            .context("open a Tantivy reader to count the chunks")?;
        Ok(reader.searcher().num_docs())
    }

    /// Get reference to the schema
    pub fn schema(&self) -> &ChunkSchema {
        &self.schema
    }

    /// Create a Bm25Search instance from this adapter
    pub fn create_bm25_search(&self) -> Result<Bm25Search> {
        Bm25Search::from_index(self.index.clone())
            .map_err(|e| anyhow::anyhow!("Failed to create Bm25Search: {}", e))
    }
}

impl Drop for TantivyAdapter {
    fn drop(&mut self) {
        // Attempt to rollback any uncommitted changes to release the lock
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        if let Err(e) = writer.rollback() {
            tracing::warn!("Failed to rollback Tantivy writer during drop: {}", e);
        }
    }
}

// rmc-boundary: test-tooling
#[cfg(test)]
#[path = "../tests/tantivy_adapter_tests.rs"]
mod tests;
