//! Bounded file content reads and applicable root-to-leaf instruction chains.

use super::{
    INSTRUCTIONS_FILE_BYTES_MAX, INSTRUCTIONS_TOTAL_BYTES_MAX, READ_BYTES_MAX, READ_SCAN_BYTES_MAX,
    WorkspaceResolver, exact_api_path, invalid, is_excluded, json_result, validate_relative_path,
};
use crate::params::{
    WorkspaceInstructionsParams, WorkspaceReadParams, WorkspaceReadRange, WorkspaceStatusView,
    WorkspaceUtf8Policy,
};
use rmc_workspace_fs::{FileKind as CapabilityFileKind, MAX_READ_BYTES, WorkspaceFs, WorkspaceRel};
use rmcp::{ErrorData as McpError, model::CallToolResult};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum PlanningTargetKind {
    File,
    Directory,
    Nonexistent,
}

#[derive(Debug, Serialize)]
struct WorkspaceInstruction {
    path: String,
    directory_scope: String,
    depth: usize,
    precedence: usize,
    content: String,
    bytes: u64,
    sha256: String,
}

#[derive(Debug, Serialize)]
struct WorkspaceInstructionsResponse {
    workspace: String,
    target_path: String,
    target_exists: bool,
    target_type: PlanningTargetKind,
    instruction_count: usize,
    total_bytes: u64,
    per_file_max_bytes: u64,
    aggregate_max_bytes: u64,
    effective_order: Vec<String>,
    instructions: Vec<WorkspaceInstruction>,
}

#[cfg(test)]
static LAST_INSTRUCTIONS_THREAD_ID: std::sync::Mutex<Option<std::thread::ThreadId>> =
    std::sync::Mutex::new(None);

/// Resolve applicable root-to-leaf `AGENTS.md` instructions without writes or index access.
///
/// Runs the filesystem walk on Tokio's blocking pool so async worker threads are never blocked.
pub async fn workspace_instructions(
    params: WorkspaceInstructionsParams,
    workspace: WorkspaceFs,
) -> Result<CallToolResult, McpError> {
    tokio::task::spawn_blocking(move || workspace_instructions_sync(params, workspace))
        .await
        .map_err(|error| {
            McpError::internal_error(
                format!("workspace_instructions worker failed: {error}"),
                None,
            )
        })?
}

fn workspace_instructions_sync(
    params: WorkspaceInstructionsParams,
    workspace: WorkspaceFs,
) -> Result<CallToolResult, McpError> {
    #[cfg(test)]
    {
        *LAST_INSTRUCTIONS_THREAD_ID
            .lock()
            .expect("instructions thread id lock") = Some(std::thread::current().id());
    }

    let (target_path_wire, target_kind, directories) = match params.target_path.as_deref() {
        None => (
            String::new(),
            PlanningTargetKind::Directory,
            vec![PathBuf::new()],
        ),
        Some(raw_target) => {
            validate_relative_path(raw_target)?;
            if is_excluded(raw_target) {
                return Err(invalid(
                    "excluded_path",
                    "instruction target is in an excluded tree",
                ));
            }
            let target_path = Path::new(raw_target);
            let target_rel = WorkspaceRel::from_path(target_path)
                .map_err(|error| invalid("path_not_normalized", error.to_string()))?;
            let target_kind = match workspace
                .stat_optional(&target_rel)
                .map_err(|error| invalid("path_unavailable", error.to_string()))?
                .map(|identity| identity.file_type())
            {
                Some(CapabilityFileKind::Directory) => PlanningTargetKind::Directory,
                Some(CapabilityFileKind::Regular) => PlanningTargetKind::File,
                None => PlanningTargetKind::Nonexistent,
            };
            let scope = if matches!(target_kind, PlanningTargetKind::Directory) {
                target_path
            } else {
                target_path.parent().unwrap_or_else(|| Path::new(""))
            };
            if matches!(target_kind, PlanningTargetKind::Nonexistent)
                && !scope.as_os_str().is_empty()
            {
                let scope_rel = WorkspaceRel::from_path(scope)
                    .map_err(|error| invalid("path_not_normalized", error.to_string()))?;
                match workspace
                    .stat_optional(&scope_rel)
                    .map_err(|error| invalid("path_unavailable", error.to_string()))?
                {
                    Some(identity) if identity.file_type() == CapabilityFileKind::Directory => {}
                    Some(_) => {
                        return Err(invalid(
                            "path_type_mismatch",
                            "a nonexistent planning target requires an existing parent directory",
                        ));
                    }
                    None => {
                        return Err(invalid(
                            "path_unavailable",
                            "a nonexistent planning target is supported only for the final path component",
                        ));
                    }
                }
            }
            let mut directories = vec![PathBuf::new()];
            let mut directory = PathBuf::new();
            for component in scope.components() {
                directory.push(component.as_os_str());
                directories.push(directory.clone());
            }
            (raw_target.to_string(), target_kind, directories)
        }
    };

    let mut instructions = Vec::new();
    let mut total_bytes = 0u64;
    for (depth, directory) in directories.into_iter().enumerate() {
        let instruction_path = directory.join("AGENTS.md");
        let instruction_rel = WorkspaceRel::from_path(&instruction_path)
            .map_err(|error| invalid("instruction_unavailable", error.to_string()))?;
        let identity = match workspace
            .stat_optional(&instruction_rel)
            .map_err(|error| invalid("instruction_unavailable", error.to_string()))?
        {
            Some(identity) => identity,
            None => continue,
        };
        if identity.file_type() != CapabilityFileKind::Regular {
            return Err(invalid(
                "non_regular_refused",
                "applicable AGENTS.md paths must be regular files",
            ));
        }
        if identity.size() > INSTRUCTIONS_FILE_BYTES_MAX {
            return Err(invalid(
                "instruction_file_too_large",
                format!(
                    "applicable AGENTS.md is {} bytes; hard maximum is {INSTRUCTIONS_FILE_BYTES_MAX}",
                    identity.size()
                ),
            ));
        }
        let next_total = total_bytes.saturating_add(identity.size());
        if next_total > INSTRUCTIONS_TOTAL_BYTES_MAX {
            return Err(invalid(
                "instruction_chain_too_large",
                format!(
                    "applicable instruction chain exceeds the {INSTRUCTIONS_TOTAL_BYTES_MAX}-byte hard maximum"
                ),
            ));
        }
        let bytes = workspace
            .read_bounded(&instruction_rel, INSTRUCTIONS_FILE_BYTES_MAX as usize)
            .map_err(|error| {
                invalid(
                    "instruction_unavailable",
                    format!("applicable instruction file cannot be read: {error}"),
                )
            })?
            .into_bytes();
        let content = String::from_utf8(bytes.clone()).map_err(|_| {
            invalid(
                "invalid_utf8",
                "applicable AGENTS.md content must be valid UTF-8",
            )
        })?;
        total_bytes = next_total;
        let path = exact_api_path(&instruction_path)?;
        let directory_scope = exact_api_path(&directory)?;
        instructions.push(WorkspaceInstruction {
            path,
            directory_scope: if directory_scope.is_empty() {
                ".".to_string()
            } else {
                directory_scope
            },
            depth,
            precedence: instructions.len(),
            content,
            bytes: bytes.len() as u64,
            sha256: Sha256::digest(&bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        });
    }

    let effective_order = instructions
        .iter()
        .map(|instruction| instruction.path.clone())
        .collect();
    json_result(&WorkspaceInstructionsResponse {
        workspace: params.workspace,
        target_path: target_path_wire,
        target_exists: !matches!(target_kind, PlanningTargetKind::Nonexistent),
        target_type: target_kind,
        instruction_count: instructions.len(),
        total_bytes,
        per_file_max_bytes: INSTRUCTIONS_FILE_BYTES_MAX,
        aggregate_max_bytes: INSTRUCTIONS_TOTAL_BYTES_MAX,
        effective_order,
        instructions,
    })
}

/// Default line count returned when `workspace(action="read")` omits `range`.
pub const DEFAULT_WORKSPACE_READ_LINES: usize = 200;

#[derive(Debug, Serialize)]
struct WorkspaceReadResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    coordinate_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_lines: Option<usize>,
    returned_start: u64,
    returned_end: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    returned_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_bytes: Option<usize>,
    /// True only when a response limit omitted file content that exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    /// True when the requested range ran past end of file and was clamped to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    range_clamped_to_eof: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash_scope: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_device: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_inode: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    utf8_policy: Option<WorkspaceUtf8Policy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    utf8_valid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line_numbers: Option<bool>,
    content: String,
}

/// Read exactly one confined line or byte range from a regular file.
pub async fn workspace_read(params: WorkspaceReadParams) -> Result<CallToolResult, McpError> {
    tokio::task::spawn_blocking(move || workspace_read_sync(params))
        .await
        .map_err(|error| {
            McpError::internal_error(format!("workspace_read worker failed: {error}"), None)
        })?
}

fn workspace_read_sync(params: WorkspaceReadParams) -> Result<CallToolResult, McpError> {
    if params.max_bytes == 0 || params.max_bytes > READ_BYTES_MAX {
        return Err(invalid(
            "invalid_max_bytes",
            format!("max_bytes must be in 1..={READ_BYTES_MAX}"),
        ));
    }
    let resolver = WorkspaceResolver::new(&params.workspace)?;
    let path = resolver.resolve(&params.path)?;
    if is_excluded(&params.path) {
        return Err(invalid(
            "excluded_path",
            "path belongs to a default-excluded VCS, build, index, or generated cache tree",
        ));
    }
    let file = resolver
        .workspace()
        .open_file(&path)
        .map_err(|error| invalid("path_unavailable", format!("file is unavailable: {error}")))?;
    let identity = file.identity();
    if identity.file_type() != CapabilityFileKind::Regular {
        return Err(invalid(
            "non_regular_refused",
            "workspace_read accepts regular files only (not directories, devices, sockets, or FIFOs)",
        ));
    }
    let total_bytes = identity.size();
    let range_omitted = params.range.is_none();
    let range = params.range.unwrap_or(WorkspaceReadRange::Lines {
        start_line: 1,
        end_line: DEFAULT_WORKSPACE_READ_LINES,
    });
    let (bytes, coordinate_mode, total_lines, returned_start, returned_end, truncated, clamped) =
        match range {
            WorkspaceReadRange::Bytes { offset, length } => {
                if length == 0 || offset >= total_bytes {
                    return Err(invalid(
                        "empty_or_invalid_range",
                        "byte length must be positive and offset must be before end of file",
                    ));
                }
                let requested_end = offset.saturating_add(length as u64);
                let available_end = requested_end.min(total_bytes);
                let returned_end = offset
                    .saturating_add(params.max_bytes as u64)
                    .min(available_end);
                let bytes = file
                    .read_range_bounded(offset, (returned_end - offset) as usize)
                    .map_err(|error| {
                        invalid(
                            "path_unavailable",
                            format!("confined range read failed: {error}"),
                        )
                    })?
                    .into_bytes();
                (
                    bytes,
                    "bytes",
                    None,
                    offset,
                    returned_end,
                    // Truncated only when existing bytes were left out; asking
                    // past end of file is a clamp, not a truncation.
                    returned_end < available_end,
                    available_end < requested_end,
                )
            }
            WorkspaceReadRange::Lines {
                start_line,
                end_line,
            } => {
                if start_line == 0 || end_line < start_line {
                    return Err(invalid(
                        "empty_or_invalid_range",
                        "line coordinates are one-based, inclusive, and end_line must be >= start_line",
                    ));
                }
                let mut line = 1usize;
                let mut bytes = Vec::new();
                let mut last_returned_line = None;
                let mut capped = false;
                let mut scan_offset = 0u64;
                let mut reached_requested_end = false;
                let mut last_byte = None;
                while scan_offset < total_bytes
                    && scan_offset < READ_SCAN_BYTES_MAX
                    && !capped
                    && !reached_requested_end
                {
                    let count = (total_bytes - scan_offset)
                        .min(READ_SCAN_BYTES_MAX - scan_offset)
                        .min(MAX_READ_BYTES as u64) as usize;
                    let chunk = file
                        .read_range_bounded(scan_offset, count)
                        .map_err(|error| {
                            invalid(
                                "path_unavailable",
                                format!("confined line read failed: {error}"),
                            )
                        })?;
                    if chunk.bytes().is_empty() {
                        break;
                    }
                    scan_offset = scan_offset.saturating_add(chunk.bytes().len() as u64);
                    for byte in chunk.bytes() {
                        last_byte = Some(*byte);
                        if line >= start_line && line <= end_line {
                            if bytes.len() == params.max_bytes {
                                capped = true;
                                break;
                            }
                            bytes.push(*byte);
                            last_returned_line = Some(line);
                        }
                        if *byte == b'\n' {
                            if line == end_line {
                                reached_requested_end = true;
                                break;
                            }
                            line = line.saturating_add(1);
                        }
                    }
                }
                let reached_eof = scan_offset >= total_bytes && !capped && !reached_requested_end;
                let scan_capped = scan_offset >= READ_SCAN_BYTES_MAX && !reached_eof;
                let known_total_lines = reached_eof.then(|| {
                    if total_bytes == 0 {
                        0
                    } else if last_byte == Some(b'\n') {
                        line.saturating_sub(1)
                    } else {
                        line
                    }
                });
                if last_returned_line.is_none() || bytes.is_empty() {
                    if range_omitted && total_bytes == 0 {
                        (Vec::new(), "lines", Some(0), 0, 0, false, false)
                    } else {
                        return Err(invalid(
                            "empty_or_invalid_range",
                            "line range does not select any file content",
                        ));
                    }
                } else {
                    (
                        bytes,
                        "lines",
                        known_total_lines,
                        start_line as u64,
                        last_returned_line.unwrap_or(start_line) as u64,
                        // Only the byte cap and the scan cap omit content that
                        // exists; an end line past the last line is a clamp.
                        capped || scan_capped,
                        !range_omitted && known_total_lines.is_some_and(|total| end_line > total),
                    )
                }
            }
        };
    let is_full = params.view == WorkspaceStatusView::Full;
    let is_bytes = coordinate_mode == "bytes";
    let returned_bytes = bytes.len();
    let sha256 = is_full.then(|| {
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    });
    let (content, utf8_valid) = decode_utf8(bytes, params.utf8)?;
    let line_numbers =
        (coordinate_mode == "lines" && params.line_numbers == Some(false)).then_some(false);
    let response = WorkspaceReadResponse {
        workspace: is_full.then(|| resolver.api_root().to_string()),
        path: params.path,
        coordinate_mode: (is_full || is_bytes).then_some(coordinate_mode),
        total_bytes: is_full.then_some(total_bytes),
        total_lines,
        returned_start,
        returned_end,
        returned_bytes: (is_full || is_bytes).then_some(returned_bytes),
        max_bytes: is_full.then_some(params.max_bytes),
        truncated: if is_full {
            Some(truncated)
        } else {
            truncated.then_some(true)
        },
        range_clamped_to_eof: if is_full {
            Some(clamped)
        } else {
            clamped.then_some(true)
        },
        hash_scope: is_full.then_some("returned_range"),
        sha256,
        file_device: is_full.then(|| identity.device()),
        file_inode: is_full.then(|| identity.inode()),
        utf8_policy: is_full.then_some(params.utf8),
        utf8_valid: is_full.then_some(utf8_valid),
        line_numbers,
        content,
    };
    json_result(&response)
}

fn decode_utf8(bytes: Vec<u8>, policy: WorkspaceUtf8Policy) -> Result<(String, bool), McpError> {
    match String::from_utf8(bytes) {
        Ok(content) => Ok((content, true)),
        Err(error) => match policy {
            WorkspaceUtf8Policy::Strict => Err(invalid(
                "invalid_utf8",
                "returned range is not valid UTF-8; retry with utf8='lossy' or byte-align the range",
            )),
            WorkspaceUtf8Policy::Lossy => Ok((
                String::from_utf8_lossy(error.as_bytes()).into_owned(),
                false,
            )),
        },
    }
}

#[cfg(test)]
#[path = "../tests/workspace_reads_tests.rs"]
mod tests;
