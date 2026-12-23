//! Bounded source-snippet extraction and span clamping for codemap nodes.
//!
//! Reads each workspace source file at most once per `build_codemap` call
//! (including negative caching for unreadable, oversized, invalid-path, or
//! non-UTF-8 files) and slices strictly within `[byte_start, byte_end)` on
//! valid UTF-8 boundaries before enforcing the 5-line / 400-byte cap.

use std::collections::HashMap;

/// Maximum number of lines retained in a single codemap node snippet.
const SNIPPET_MAX_LINES: usize = 5;

/// Maximum byte length inspected per codemap node snippet before UTF-8
/// boundary clamping and trailing whitespace trimming.
const SNIPPET_MAX_BYTES: usize = 400;

/// Extract a short snippet for a node from its source file.
///
/// Slices within `[byte_start, byte_end)` (snapping `byte_start` over leading
/// horizontal indentation on its line), then caps at **5 lines or 400 bytes
/// (whichever comes first)** and trims trailing whitespace. `file_cache` is
/// keyed on the workspace-relative path and caches both `Some(content)` and
/// `None` read failures so each path is probed at most once per call. Returns
/// `None` if the file cannot be read, the span is empty or inverted, or
/// `byte_start` is at or past EOF.
pub(crate) fn extract_snippet(
    workspace: &rmc_workspace_fs::WorkspaceFs,
    workspace_relative_file: &str,
    byte_start: u32,
    byte_end: u32,
    file_cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if byte_end <= byte_start {
        return None;
    }
    if !file_cache.contains_key(workspace_relative_file) {
        let loaded = rmc_workspace_fs::WorkspaceRel::new(workspace_relative_file)
            .ok()
            .and_then(|relative| {
                workspace
                    .read_bounded(&relative, rmc_workspace_fs::MAX_READ_BYTES)
                    .ok()
            })
            .and_then(|file| String::from_utf8(file.into_bytes()).ok());
        file_cache.insert(workspace_relative_file.to_string(), loaded);
    }
    let content = file_cache.get(workspace_relative_file)?.as_deref()?;
    slice_snippet(content, byte_start, byte_end)
}

/// Slice a bounded snippet from `content` covering `[byte_start, byte_end)`.
///
/// Clamps `byte_end` and mid-codepoint offsets onto valid UTF-8 boundaries
/// before applying the 5-line / 400-byte cap so short items never leak
/// adjacent declarations or doc comments. Normalizes internal CRLF (`\r\n`)
/// line endings to LF (`\n`) and strips trailing whitespace.
#[must_use]
fn slice_snippet(content: &str, byte_start: u32, byte_end: u32) -> Option<String> {
    let (line_start, span_end) = clamp_span_bounds(content, byte_start, byte_end)?;
    let span_slice = &content[line_start..span_end];
    let end = cap_snippet_end(span_slice);
    let trimmed = span_slice[..end].trim_end();
    if trimmed.is_empty() {
        None
    } else if trimmed.contains('\r') {
        Some(trimmed.replace("\r\n", "\n"))
    } else {
        Some(trimmed.to_string())
    }
}

/// Validate `[byte_start, byte_end)` against `content` and snap `start` back
/// over leading horizontal indentation without crossing into a preceding
/// declaration on the same line.
#[must_use]
fn clamp_span_bounds(content: &str, byte_start: u32, byte_end: u32) -> Option<(usize, usize)> {
    let raw_start = byte_start as usize;
    let raw_end = byte_end as usize;
    if raw_end <= raw_start || raw_start >= content.len() {
        return None;
    }
    let start = content.floor_char_boundary(raw_start);
    let span_end = content.floor_char_boundary(raw_end.min(content.len()));
    if span_end <= start {
        return None;
    }
    let line_begin = content.as_bytes()[..start]
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let line_start = if content.as_bytes()[line_begin..start]
        .iter()
        .all(|&b| b == b' ' || b == b'\t')
    {
        line_begin
    } else {
        start
    };
    Some((line_start, span_end))
}

/// Cap `span_slice` at [`SNIPPET_MAX_LINES`] newlines or [`SNIPPET_MAX_BYTES`]
/// bytes (whichever comes first), floored onto a valid UTF-8 boundary.
#[must_use]
fn cap_snippet_end(span_slice: &str) -> usize {
    let byte_cap = span_slice.len().min(SNIPPET_MAX_BYTES);
    let mut end = byte_cap;
    let mut lines_seen: usize = 0;
    for (i, &b) in span_slice.as_bytes()[..byte_cap].iter().enumerate() {
        if b == b'\n' {
            lines_seen += 1;
            if lines_seen >= SNIPPET_MAX_LINES {
                end = i + 1;
                break;
            }
        }
    }
    span_slice.floor_char_boundary(end)
}

#[cfg(test)]
#[path = "../tests/snippet-tests.rs"]
mod tests;
