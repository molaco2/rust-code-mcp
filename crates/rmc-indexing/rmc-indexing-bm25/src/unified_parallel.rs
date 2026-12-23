//! Bounded capability traversal plus parallel parsing for the BM25 index.

use crate::error_collection::{ErrorCollector, ErrorDetail, categorize_error};
use crate::unified::IndexStats;
use anyhow::{Context, Result};
use rayon::prelude::*;
use rmc_indexing_sources::pipeline::{IndexerCore, ProcessedFile};
use rmc_workspace_fs::{
    FileKind, MAX_AGGREGATE_READ_BYTES, MAX_DEADLINE_MS, MAX_FILES_OPENED, MAX_READ_BYTES,
    MAX_TRAVERSAL_DEPTH, MAX_TRAVERSAL_DIRECTORIES, TraversalLimits, WalkControl, WorkspaceFs,
    WorkspaceRel,
};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(crate) struct PreparedSource {
    pub path: PathBuf,
    pub content: String,
}

pub(crate) struct PreparedWorkspace {
    pub sources: Vec<PreparedSource>,
    pub fingerprint: String,
}

pub(crate) fn prepare_workspace(
    workspace: &WorkspaceFs,
    core: &IndexerCore,
    stats: &mut IndexStats,
) -> Result<PreparedWorkspace> {
    workspace.revalidate_admitted_label()?;
    let started = Instant::now();
    let mut source_paths = Vec::new();
    // The same process-free source roots as the request-time observation
    // (`rmc_graph_store::observe_workspace_sources`), so the two walks see one file set and the
    // bounds measure the sources, not documentation or scratch trees. `None` keeps the whole walk.
    let source_roots = rmc_graph_store::workspace_source_roots(workspace);
    rmc_graph_store::fingerprint::record_workspace_source_walk();
    workspace.walk_bounded_skipping_symlinks(
        &WorkspaceRel::root(),
        TraversalLimits {
            max_visited_entries: MAX_FILES_OPENED,
            max_directories: MAX_TRAVERSAL_DIRECTORIES,
            max_depth: MAX_TRAVERSAL_DEPTH,
            deadline: Duration::from_millis(MAX_DEADLINE_MS),
        },
        |path, identity| {
            if excluded_directory(path, identity.file_type()) {
                return Ok(WalkControl::SkipDirectory);
            }
            let relative = path.to_path_buf();
            if identity.file_type() == FileKind::Directory {
                return Ok(
                    if source_roots
                        .as_ref()
                        .is_none_or(|roots| roots.descends(&relative))
                    {
                        WalkControl::Continue
                    } else {
                        WalkControl::SkipDirectory
                    },
                );
            }
            if identity.file_type() == FileKind::Regular
                && relative
                    .extension()
                    .is_some_and(|extension| extension == "rs")
                && source_roots
                    .as_ref()
                    .is_none_or(|roots| roots.admits_file(&relative))
            {
                source_paths.push((path.clone(), identity));
            }
            Ok(WalkControl::Continue)
        },
    )?;

    stats.total_files = source_paths.len();
    let mut aggregate_bytes = 0usize;
    let mut sources = Vec::with_capacity(source_paths.len());
    let mut fingerprint = Sha256::new();
    for (relative, identity) in source_paths {
        if started.elapsed() > Duration::from_millis(MAX_DEADLINE_MS) {
            anyhow::bail!("workspace indexing deadline exceeded");
        }
        let relative_path = relative.to_path_buf();
        if !core.should_process_file(&relative_path, identity.size()) {
            stats.skipped_files += 1;
            continue;
        }
        let size = usize::try_from(identity.size()).context("source file size exceeds usize")?;
        aggregate_bytes = aggregate_bytes
            .checked_add(size)
            .filter(|bytes| *bytes <= MAX_AGGREGATE_READ_BYTES)
            .context("workspace indexing byte budget exceeded")?;
        let opened = workspace.open_file(&relative)?;
        anyhow::ensure!(
            opened.identity() == identity,
            "source identity changed during indexing"
        );
        let mut bytes = Vec::with_capacity(size);
        let mut offset = 0u64;
        while bytes.len() < size {
            let remaining = size - bytes.len();
            let read = opened.read_range_bounded(offset, remaining.min(MAX_READ_BYTES))?;
            anyhow::ensure!(
                read.identity() == identity,
                "source identity changed during read"
            );
            if read.bytes().is_empty() {
                break;
            }
            offset += read.bytes().len() as u64;
            bytes.extend_from_slice(read.bytes());
        }
        anyhow::ensure!(bytes.len() == size, "source size changed during read");
        rmc_graph_store::fingerprint::record_workspace_source_read(bytes.len());
        fingerprint.update(relative_path.as_os_str().as_encoded_bytes());
        fingerprint.update([0]);
        fingerprint.update(&bytes);
        fingerprint.update([0xff]);
        let content = String::from_utf8(bytes)
            .with_context(|| format!("source is not UTF-8: {}", relative_path.display()))?;
        sources.push(PreparedSource {
            path: relative_path,
            content,
        });
    }
    workspace.revalidate_admitted_label()?;
    Ok(PreparedWorkspace {
        sources,
        fingerprint: format!("{:x}", fingerprint.finalize()),
    })
}

fn excluded_directory(path: &WorkspaceRel, kind: FileKind) -> bool {
    kind == FileKind::Directory
        && path
            .to_path_buf()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                matches!(
                    name,
                    "target" | "vendor" | ".git" | ".jj" | ".direnv" | ".skeleton"
                )
            })
}

pub(crate) fn parallel_parse_batch(
    core: &IndexerCore,
    file_batch: Vec<PreparedSource>,
) -> (Vec<ProcessedFile>, ErrorCollector) {
    let errors = ErrorCollector::new();
    let sink = errors.clone();
    let processed = file_batch
        .into_par_iter()
        .filter_map(
            |source| match core.process_source(&source.path, source.content) {
                Ok(processed) => Some(processed),
                Err(error) => {
                    sink.record(ErrorDetail {
                        file_path: source.path,
                        category: categorize_error(&error),
                        message: error.to_string(),
                    });
                    None
                }
            },
        )
        .collect();
    (processed, errors)
}

pub(crate) fn process_batch_errors(errors: &ErrorCollector, stats: &mut IndexStats) -> usize {
    let errors = errors.get_errors();
    let mut hard_failures = 0usize;
    for error in &errors {
        tracing::warn!(file = %error.file_path.display(), message = %error.message, "source was not indexed");
        stats.skipped_files += 1;
        if error.category != crate::error_collection::ErrorCategory::PolicySkip {
            hard_failures = hard_failures.saturating_add(1);
        }
    }
    hard_failures
}

#[cfg(test)]
#[path = "../tests/unified_parallel_tests.rs"]
mod tests;
