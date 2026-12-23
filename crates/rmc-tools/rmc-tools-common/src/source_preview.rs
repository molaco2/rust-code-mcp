//! Best-effort source previews for fresh graph spans.

/// 1-indexed (line_start, line_end) for a byte span, via the snapshot's
/// line→byte table. Falls back to (0, 0) if the table is unavailable.
pub fn line_range_for_span(
    snap: &rmc_graph_store::OpenedSnapshot,
    file: &str,
    span: (u32, u32),
) -> (u32, u32) {
    match snap.line_to_byte(file) {
        Ok(table) => {
            let line_of = |b: u32| table.partition_point(|&off| off <= b) as u32;
            (line_of(span.0), line_of(span.1))
        }
        Err(_) => (0, 0),
    }
}

/// First 3 lines of source at `span` (workspace-relative `file` under
/// `dir_path`). Best-effort: empty string if unreadable / span out of bounds.
pub fn read_preview(
    snap: &rmc_graph_store::OpenedSnapshot,
    file: &str,
    span: (u32, u32),
) -> String {
    let Ok(relative) = rmc_workspace_fs::WorkspaceRel::new(file) else {
        return String::new();
    };
    let length = span.1.saturating_sub(span.0) as usize;
    if length == 0 || length > rmc_workspace_fs::MAX_READ_BYTES {
        return String::new();
    }
    let Ok(read) = snap
        .workspace()
        .read_range_bounded(&relative, span.0 as u64, length)
    else {
        return String::new();
    };
    String::from_utf8_lossy(read.bytes())
        .lines()
        .take(3)
        .collect::<Vec<_>>()
        .join("\n")
}
