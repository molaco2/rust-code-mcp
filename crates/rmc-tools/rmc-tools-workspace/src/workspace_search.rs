//! Confined text search, bounded file discovery, and match previews.

use super::{
    SEARCH_FILE_BYTES_MAX, SEARCH_FILES_MAX, SEARCH_LIMIT_MAX, SEARCH_PREVIEW_BYTES_MAX,
    SEARCH_QUERY_BYTES_MAX, SEARCH_TOTAL_BYTES_MAX, WorkspaceResolver, invalid, is_excluded,
    json_result, normalize_extensions,
};
use crate::params::{WorkspaceSearchMode, WorkspaceSearchParams};
use regex::{Regex, RegexBuilder};
use rmc_workspace_fs::{
    FileIdentity, FileKind as CapabilityFileKind, MAX_READ_BYTES, TraversalLimits, WalkControl,
    WorkspaceRel,
};
use rmcp::{ErrorData as McpError, model::CallToolResult};
use serde::Serialize;
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Debug, Serialize)]
struct WorkspaceSearchMatch {
    path: String,
    byte_start: usize,
    byte_end: usize,
    line: usize,
    column: usize,
    preview: String,
    preview_byte_start: usize,
    preview_byte_end: usize,
    preview_truncated: bool,
}

#[derive(Debug, Serialize)]
struct WorkspaceSearchResponse {
    workspace: String,
    start_path: String,
    status: &'static str,
    mode: WorkspaceSearchMode,
    case_sensitive: bool,
    total_matches: usize,
    total_exact: bool,
    returned: usize,
    offset: usize,
    limit: usize,
    truncated: bool,
    work_capped: bool,
    page_complete: bool,
    candidate_files: usize,
    scanned_files: usize,
    scanned_bytes: u64,
    skipped_files: usize,
    skipped_bytes: u64,
    skipped_max_files: usize,
    skipped_total_bytes_files: usize,
    skipped_oversized_files: usize,
    skipped_binary_files: usize,
    skipped_unreadable_files: usize,
    max_files: usize,
    max_total_bytes: u64,
    max_file_bytes: u64,
    matches: Vec<WorkspaceSearchMatch>,
}

/// Search confined regular UTF-8 files without consulting or mutating an index.
pub async fn workspace_search(params: WorkspaceSearchParams) -> Result<CallToolResult, McpError> {
    tokio::task::spawn_blocking(move || workspace_search_sync(params))
        .await
        .map_err(|error| {
            McpError::internal_error(format!("workspace_search worker failed: {error}"), None)
        })?
}

fn workspace_search_sync(params: WorkspaceSearchParams) -> Result<CallToolResult, McpError> {
    validate_search_params(&params)?;
    let extensions = normalize_extensions(&params.extensions)?;
    let matcher = compile_search_pattern(&params)?;
    let resolver = WorkspaceResolver::new(&params.workspace)?;
    let start = resolver.resolve_start(params.path.as_deref())?;
    let start_relative = params.path.as_deref().unwrap_or_default();
    if !start_relative.is_empty() && is_excluded(start_relative) {
        return Err(invalid(
            "excluded_path",
            "starting path belongs to a default-excluded VCS, build, index, or generated cache tree",
        ));
    }

    let metadata = resolver.identity(&start)?;

    let mut files = Vec::new();
    if metadata.file_type() == CapabilityFileKind::Regular {
        let relative = resolver.relative_api_path(&start)?;
        if let Some(file) = search_file_entry(
            &start,
            relative,
            metadata,
            &extensions,
            params.path_contains.as_deref(),
        ) {
            files.push(file);
        }
    } else {
        collect_search_files(
            &resolver,
            &start,
            &extensions,
            params.path_contains.as_deref(),
            &mut files,
        )?;
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let candidate_files = files.len();
    let max_file_cap_skipped = candidate_files.saturating_sub(params.max_files);
    let max_file_cap_skipped_bytes = files
        .iter()
        .skip(params.max_files)
        .fold(0u64, |total, (_, _, size)| total.saturating_add(*size));

    let mut scanned_files = 0usize;
    let mut scanned_bytes = 0u64;
    let mut skipped_files = max_file_cap_skipped;
    let mut skipped_bytes = max_file_cap_skipped_bytes;
    let mut skipped_oversized_files = 0usize;
    let mut skipped_total_bytes_files = 0usize;
    let mut skipped_binary_files = 0usize;
    let mut skipped_unreadable_files = 0usize;
    let mut work_capped = max_file_cap_skipped > 0;
    let mut total_matches = 0usize;
    let mut matches = Vec::new();
    let mut page_complete = false;
    let started = Instant::now();
    let mut considered_files = 0usize;

    'files: for (relative, path, size) in files.into_iter().take(params.max_files) {
        if started.elapsed() > Duration::from_secs(5) {
            skipped_files = skipped_files.saturating_add(
                params
                    .max_files
                    .min(candidate_files)
                    .saturating_sub(considered_files),
            );
            work_capped = true;
            break;
        }
        considered_files = considered_files.saturating_add(1);
        if size > params.max_file_bytes {
            skipped_files += 1;
            skipped_bytes = skipped_bytes.saturating_add(size);
            skipped_oversized_files += 1;
            work_capped = true;
            continue;
        }
        if scanned_bytes.saturating_add(size) > params.max_total_bytes {
            skipped_files += 1;
            skipped_bytes = skipped_bytes.saturating_add(size);
            skipped_total_bytes_files += 1;
            work_capped = true;
            continue;
        }
        let file = match resolver.workspace().open_file(&path) {
            Ok(file) => file,
            Err(_) => {
                skipped_files += 1;
                skipped_bytes = skipped_bytes.saturating_add(size);
                skipped_unreadable_files += 1;
                continue;
            }
        };
        let opened_size = file.identity().size();
        if opened_size > params.max_file_bytes {
            skipped_files += 1;
            skipped_bytes = skipped_bytes.saturating_add(opened_size);
            skipped_oversized_files += 1;
            work_capped = true;
            continue;
        }
        if scanned_bytes.saturating_add(opened_size) > params.max_total_bytes {
            skipped_files += 1;
            skipped_bytes = skipped_bytes.saturating_add(opened_size);
            skipped_total_bytes_files += 1;
            work_capped = true;
            continue;
        }
        let mut bytes = Vec::with_capacity(opened_size as usize);
        let mut offset = 0u64;
        let mut read_failed = false;
        while offset < opened_size {
            let count = (opened_size - offset).min(MAX_READ_BYTES as u64) as usize;
            match file.read_range_bounded(offset, count) {
                Ok(read) if !read.bytes().is_empty() => {
                    offset += read.bytes().len() as u64;
                    bytes.extend_from_slice(read.bytes());
                }
                _ => {
                    read_failed = true;
                    break;
                }
            }
        }
        if read_failed {
            skipped_files += 1;
            skipped_bytes = skipped_bytes.saturating_add(opened_size);
            skipped_unreadable_files += 1;
            continue;
        }
        scanned_files += 1;
        scanned_bytes = scanned_bytes.saturating_add(bytes.len() as u64);
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(_) => {
                skipped_files += 1;
                skipped_bytes = skipped_bytes.saturating_add(bytes.len() as u64);
                skipped_binary_files += 1;
                continue;
            }
        };

        for found in matcher.find_iter(text) {
            let match_index = total_matches;
            total_matches = total_matches.saturating_add(1);
            if match_index < params.offset {
                continue;
            }
            if matches.len() >= params.limit {
                page_complete = true;
                break 'files;
            }
            matches.push(search_match(
                &relative,
                text,
                found.start(),
                found.end(),
                params.preview_bytes,
            ));
        }
    }

    let returned = matches.len();
    let total_exact = !work_capped && !page_complete;
    let response = WorkspaceSearchResponse {
        workspace: resolver.api_root().to_string(),
        start_path: params.path.unwrap_or_default(),
        status: if work_capped {
            "capped"
        } else if page_complete {
            "paged"
        } else {
            "full"
        },
        mode: params.mode,
        case_sensitive: params.case_sensitive,
        total_matches,
        total_exact,
        returned,
        offset: params.offset,
        limit: params.limit,
        truncated: !total_exact || params.offset.saturating_add(returned) < total_matches,
        work_capped,
        page_complete,
        candidate_files,
        scanned_files,
        scanned_bytes,
        skipped_files,
        skipped_bytes,
        skipped_max_files: max_file_cap_skipped,
        skipped_total_bytes_files,
        skipped_oversized_files,
        skipped_binary_files,
        skipped_unreadable_files,
        max_files: params.max_files,
        max_total_bytes: params.max_total_bytes,
        max_file_bytes: params.max_file_bytes,
        matches,
    };
    json_result(&response)
}

fn validate_search_params(params: &WorkspaceSearchParams) -> Result<(), McpError> {
    if params.query.is_empty() {
        return Err(invalid("empty_query", "query must not be empty"));
    }
    if params.query.len() > SEARCH_QUERY_BYTES_MAX {
        return Err(invalid(
            "query_too_large",
            format!("query must be at most {SEARCH_QUERY_BYTES_MAX} bytes"),
        ));
    }
    if params.limit == 0 || params.limit > SEARCH_LIMIT_MAX {
        return Err(invalid(
            "invalid_limit",
            format!("limit must be in 1..={SEARCH_LIMIT_MAX}"),
        ));
    }
    if params.preview_bytes == 0 || params.preview_bytes > SEARCH_PREVIEW_BYTES_MAX {
        return Err(invalid(
            "invalid_preview_bytes",
            format!("preview_bytes must be in 1..={SEARCH_PREVIEW_BYTES_MAX}"),
        ));
    }
    if params.max_files == 0 || params.max_files > SEARCH_FILES_MAX {
        return Err(invalid(
            "invalid_max_files",
            format!("max_files must be in 1..={SEARCH_FILES_MAX}"),
        ));
    }
    if params.max_total_bytes == 0 || params.max_total_bytes > SEARCH_TOTAL_BYTES_MAX {
        return Err(invalid(
            "invalid_max_total_bytes",
            format!("max_total_bytes must be in 1..={SEARCH_TOTAL_BYTES_MAX}"),
        ));
    }
    if params.max_file_bytes == 0 || params.max_file_bytes > SEARCH_FILE_BYTES_MAX {
        return Err(invalid(
            "invalid_max_file_bytes",
            format!("max_file_bytes must be in 1..={SEARCH_FILE_BYTES_MAX}"),
        ));
    }
    Ok(())
}

fn compile_search_pattern(params: &WorkspaceSearchParams) -> Result<Regex, McpError> {
    let pattern = match params.mode {
        WorkspaceSearchMode::Literal => regex::escape(&params.query),
        WorkspaceSearchMode::Regex => params.query.clone(),
    };
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(!params.case_sensitive)
        .build()
        .map_err(|error| invalid("invalid_regex", format!("invalid Rust regex: {error}")))?;
    if matches!(params.mode, WorkspaceSearchMode::Regex) && regex.is_match("") {
        return Err(invalid(
            "empty_regex_match",
            "regex patterns that match an empty string are refused",
        ));
    }
    Ok(regex)
}

fn collect_search_files(
    resolver: &WorkspaceResolver,
    directory: &WorkspaceRel,
    extensions: &[String],
    path_contains: Option<&str>,
    output: &mut Vec<(String, WorkspaceRel, u64)>,
) -> Result<(), McpError> {
    let mut path_error = None;
    resolver
        .workspace()
        .walk_bounded_skipping_symlinks(
            directory,
            TraversalLimits {
                max_visited_entries: SEARCH_FILES_MAX,
                max_directories: SEARCH_FILES_MAX,
                max_depth: 64,
                deadline: Duration::from_secs(5),
            },
            |path, identity| {
                let relative = match resolver.relative_api_path(path) {
                    Ok(relative) => relative,
                    Err(error) => {
                        path_error = Some(error);
                        return Ok(WalkControl::Stop);
                    }
                };
                if identity.file_type() == CapabilityFileKind::Directory && is_excluded(&relative) {
                    return Ok(WalkControl::SkipDirectory);
                }
                if let Some(file) =
                    search_file_entry(path, relative, identity, extensions, path_contains)
                {
                    output.push(file);
                }
                Ok(WalkControl::Continue)
            },
        )
        .map_err(|error| invalid("traversal_capped", error.to_string()))?;
    if let Some(error) = path_error {
        return Err(error);
    }
    Ok(())
}

/// Count the confined Rust source-file population used as the admission unit
/// for RA-backed repository reads. This deliberately shares workspace-read
/// traversal semantics: excluded/generated directories and every symlink are
/// skipped, so the estimate cannot escape the authorized workspace.
#[doc(hidden)]
pub fn count_workspace_rust_source_files(workspace: &Path) -> Result<usize, McpError> {
    let workspace = workspace.to_str().ok_or_else(|| {
        invalid(
            "workspace_path_encoding",
            "workspace root must be valid UTF-8 for confined enumeration",
        )
    })?;
    let resolver = WorkspaceResolver::new(workspace)?;
    let mut files = Vec::new();
    collect_search_files(
        &resolver,
        &WorkspaceRel::root(),
        &["rs".to_string()],
        None,
        &mut files,
    )?;
    Ok(files.len())
}

/// Count the Rust source files under each workspace-relative `start` (a directory or one file),
/// with the traversal semantics of [`count_workspace_rust_source_files`] and its bounds applied
/// to each start. A caller passes the workspace source roots, so trees beside the packages
/// (documentation, scratch output) are never walked (on-point walk fix).
#[doc(hidden)]
pub fn count_rust_source_files_under(
    workspace: &Path,
    starts: &[String],
) -> Result<usize, McpError> {
    let workspace = workspace.to_str().ok_or_else(|| {
        invalid(
            "workspace_path_encoding",
            "workspace root must be valid UTF-8 for confined enumeration",
        )
    })?;
    let resolver = WorkspaceResolver::new(workspace)?;
    let extensions = ["rs".to_string()];
    let mut count = 0usize;
    for start in starts {
        let path = resolver.resolve_start(Some(start))?;
        let identity = resolver.identity(&path)?;
        if identity.file_type() == CapabilityFileKind::Regular {
            let relative = resolver.relative_api_path(&path)?;
            count += usize::from(
                search_file_entry(&path, relative, identity, &extensions, None).is_some(),
            );
        } else {
            let mut files = Vec::new();
            collect_search_files(&resolver, &path, &extensions, None, &mut files)?;
            count += files.len();
        }
    }
    Ok(count)
}

fn search_file_entry(
    path: &WorkspaceRel,
    relative: String,
    identity: FileIdentity,
    extensions: &[String],
    path_contains: Option<&str>,
) -> Option<(String, WorkspaceRel, u64)> {
    if identity.file_type() != CapabilityFileKind::Regular {
        return None;
    }
    if is_excluded(&relative)
        || path_contains.is_some_and(|needle| !relative.contains(needle))
        || (!extensions.is_empty()
            && !path
                .to_path_buf()
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_ascii_lowercase())
                .is_some_and(|extension| extensions.contains(&extension)))
    {
        return None;
    }
    Some((relative, path.clone(), identity.size()))
}

fn search_match(
    path: &str,
    text: &str,
    byte_start: usize,
    byte_end: usize,
    preview_bytes: usize,
) -> WorkspaceSearchMatch {
    let before = &text[..byte_start];
    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let column = text[line_start..byte_start].chars().count() + 1;

    let desired_start = byte_start.saturating_sub(preview_bytes / 2);
    let mut preview_start = desired_start;
    while preview_start < text.len() && !text.is_char_boundary(preview_start) {
        preview_start += 1;
    }
    let mut preview_end = preview_start.saturating_add(preview_bytes).min(text.len());
    while preview_end > preview_start && !text.is_char_boundary(preview_end) {
        preview_end -= 1;
    }
    WorkspaceSearchMatch {
        path: path.to_string(),
        byte_start,
        byte_end,
        line,
        column,
        preview: text[preview_start..preview_end].to_string(),
        preview_byte_start: preview_start,
        preview_byte_end: preview_end,
        preview_truncated: preview_start > 0 || preview_end < text.len(),
    }
}

#[cfg(test)]
#[path = "../tests/workspace_search_tests.rs"]
mod tests;
