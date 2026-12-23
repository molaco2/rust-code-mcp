use std::path::Path;

use super::context::BodySlice;
use super::location::{Location, Span};
use super::navigate::{SpanTranslator, ViewError};
use crate::snapshot_freshness::snapshot_freshness;
use rmc_graph_model::NodeId;
use rmc_graph_store::OpenedSnapshot;
use rmc_workspace_fs::{MAX_HASH_BYTES, MAX_READ_BYTES, WorkspaceRel};

#[cfg(test)]
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
static BEFORE_BODY_READ_HOOK: OnceLock<Mutex<Option<Box<dyn FnOnce() + Send>>>> = OnceLock::new();

#[cfg(test)]
pub(crate) struct BeforeBodyReadHookGuard;

#[cfg(test)]
impl Drop for BeforeBodyReadHookGuard {
    fn drop(&mut self) {
        clear_before_body_read_hook();
    }
}

#[cfg(test)]
pub(crate) fn set_before_body_read_hook(
    hook: impl FnOnce() + Send + 'static,
) -> BeforeBodyReadHookGuard {
    let mut slot = BEFORE_BODY_READ_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .expect("body read hook mutex");
    *slot = Some(Box::new(hook));
    BeforeBodyReadHookGuard
}

#[cfg(test)]
fn clear_before_body_read_hook() {
    let Some(lock) = BEFORE_BODY_READ_HOOK.get() else {
        return;
    };
    let _ = lock.lock().expect("body read hook mutex").take();
}

#[cfg(test)]
fn run_before_body_read_hook() {
    let Some(lock) = BEFORE_BODY_READ_HOOK.get() else {
        return;
    };
    if let Some(hook) = lock.lock().expect("body read hook mutex").take() {
        hook();
    }
}

#[cfg(not(test))]
fn run_before_body_read_hook() {}

pub(crate) fn body_location_for_item(
    snap: &OpenedSnapshot,
    item: NodeId,
) -> Result<Location, ViewError> {
    let txn = snap.read_txn()?;
    let Some(node) = txn.node(item)? else {
        return Err(ViewError::BodyMissing);
    };
    let Some(file) = node.file else {
        return Err(ViewError::BodyMissing);
    };
    let Some((start, end)) = node.span else {
        return Err(ViewError::BodyMissing);
    };
    Ok(Location::Body {
        item,
        file,
        span: Span::new(start, end),
    })
}

pub(crate) fn materialise_body(
    snap: &OpenedSnapshot,
    file: &str,
    span: Span,
    span_translator: Option<&dyn SpanTranslator>,
) -> Result<BodySlice, ViewError> {
    let current_span = match span_translator {
        Some(translator) => {
            let Some((start, end)) =
                translator.to_current(Path::new(file), span.start(), span.end())
            else {
                return Err(ViewError::BodySpanUnavailable {
                    file: file.to_string(),
                    start: span.start(),
                    end: span.end(),
                });
            };
            Span::new(start, end)
        }
        None => span,
    };
    run_before_body_read_hook();
    let required = current_span.end() as usize;
    if required > MAX_HASH_BYTES {
        return Err(ViewError::BodySpanUnavailable {
            file: file.to_string(),
            start: current_span.start(),
            end: current_span.end(),
        });
    }
    let bytes = match span_translator {
        Some(_) => read_workspace_bytes(snap, file, required)?,
        // On-point slice 2 (proposal 8.1): the body is sliced from the bytes of its own file, and
        // those bytes must be the file the snapshot was built from (its length and content hash).
        // So a stale snapshot still serves the body of an unchanged file, and refuses a changed
        // one with `BodyFileChanged`. A file the snapshot holds no fact for keeps the whole
        // workspace check.
        None => match snapshot_file_bytes(snap, file)? {
            Some(bytes) => bytes,
            None => {
                ensure_snapshot_fingerprint_current(snap)?;
                let bytes = read_workspace_bytes(snap, file, required)?;
                ensure_snapshot_fingerprint_current(snap)?;
                bytes
            }
        },
    };
    let start = current_span.start() as usize;
    let end = current_span.end() as usize;
    if start >= end || end > bytes.len() {
        return Err(ViewError::InvalidSpan(current_span));
    }
    // On-point slice 5b (defect `0a 11-1`): the text starts at the start of its first line when
    // only indentation comes before the item there, so the first line keeps its indentation like
    // the lines after it. `bytes` names the text, so it starts there too.
    let first_line = bytes[..start]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    let start = if bytes[first_line..start]
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t'))
    {
        first_line
    } else {
        start
    };
    let current_span = Span::new(start as u32, current_span.end());
    let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
    let line_offsets = line_offsets_for_bytes(&bytes);
    let line_start = line_for_offset(&line_offsets, current_span.start());
    let line_end = line_for_offset(&line_offsets, current_span.end());
    Ok(BodySlice::new(
        file.to_string(),
        current_span,
        line_start,
        line_end,
        text,
    ))
}

/// The whole bytes of `file` when they are the bytes the snapshot was built from: its source fact
/// gives the length and the content hash. `Ok(None)`: the snapshot holds no on-disk fact for the
/// path, or the file is larger than `MAX_HASH_BYTES`. `BodyFileChanged`: the file differs now.
fn snapshot_file_bytes(snap: &OpenedSnapshot, file: &str) -> Result<Option<Vec<u8>>, ViewError> {
    use sha2::{Digest, Sha256};
    let fact = {
        let txn = snap.read_txn()?;
        let mut found = None;
        for entry in txn.source_files()? {
            let (_, fact) = entry?;
            if fact.path == file && !fact.is_virtual() {
                found = Some(fact);
                break;
            }
        }
        found
    };
    let Some(fact) = fact else {
        return Ok(None);
    };
    let len = fact.byte_len as usize;
    if len > MAX_HASH_BYTES {
        return Ok(None);
    }
    let changed = || ViewError::BodyFileChanged {
        workspace_root: snap.workspace_root().display().to_string(),
        file: file.to_string(),
    };
    // One byte more than the fact: a longer file is a changed file. A file that is gone or cannot
    // be read is not the file of the snapshot either.
    let Ok(bytes) = read_workspace_bytes(snap, file, len + 1) else {
        return Err(changed());
    };
    if bytes.len() != len || format!("{:x}", Sha256::digest(&bytes)) != fact.content_hash {
        return Err(changed());
    }
    Ok(Some(bytes))
}

/// The text of the bytes `start..end` of `file`, when the file is the one the snapshot was built
/// from (on-point slice 6b: the fields of a struct neighbour list). `None` for a changed, missing,
/// large or non-UTF-8 file, and for a span outside it.
pub(crate) fn snapshot_text(
    snap: &OpenedSnapshot,
    file: &str,
    start: u32,
    end: u32,
) -> Option<String> {
    let bytes = snapshot_file_bytes(snap, file).ok()??;
    let slice = bytes.get(start as usize..end as usize)?;
    String::from_utf8(slice.to_vec()).ok()
}

/// The whole text of a workspace file. `None`: the file is larger than `MAX_HASH_BYTES`, or it is
/// not UTF-8. The caller checks the snapshot freshness, as [`materialise_body`] does.
pub(crate) fn read_workspace_text(
    snap: &OpenedSnapshot,
    file: &str,
) -> Result<Option<String>, ViewError> {
    let bytes = read_workspace_bytes(snap, file, MAX_HASH_BYTES + 1)?;
    if bytes.len() > MAX_HASH_BYTES {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// The first `limit` bytes of a workspace file (fewer at the end of the file), read in bounded
/// chunks.
fn read_workspace_bytes(
    snap: &OpenedSnapshot,
    file: &str,
    limit: usize,
) -> Result<Vec<u8>, ViewError> {
    let relative = WorkspaceRel::new(file).map_err(|error| {
        ViewError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            error.to_string(),
        ))
    })?;
    let opened = snap
        .workspace()
        .open_file(&relative)
        .map_err(|error| ViewError::Io(std::io::Error::other(error.to_string())))?;
    let mut bytes = Vec::with_capacity(limit.min(MAX_READ_BYTES));
    let mut offset = 0u64;
    while bytes.len() < limit {
        let count = (limit - bytes.len()).min(MAX_READ_BYTES);
        let read = opened
            .read_range_bounded(offset, count)
            .map_err(|error| ViewError::Io(std::io::Error::other(error.to_string())))?;
        if read.bytes().is_empty() {
            break;
        }
        offset += read.bytes().len() as u64;
        bytes.extend_from_slice(read.bytes());
    }
    Ok(bytes)
}

fn line_offsets_for_bytes(bytes: &[u8]) -> Vec<u32> {
    let mut offsets = Vec::with_capacity(64);
    offsets.push(0);
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' {
            let next = i.saturating_add(1);
            if next <= u32::MAX as usize {
                offsets.push(next as u32);
            }
        }
    }
    offsets
}

fn ensure_snapshot_fingerprint_current(snap: &OpenedSnapshot) -> Result<(), ViewError> {
    let freshness = snapshot_freshness(snap)?;
    if freshness.stale {
        return Err(ViewError::StaleSnapshot {
            workspace_root: freshness.workspace_root,
            snapshot_fingerprint: freshness.snapshot_fingerprint,
            current_fingerprint: freshness.current_fingerprint,
        });
    }
    Ok(())
}

fn line_for_offset(offsets: &[u32], byte_offset: u32) -> u32 {
    let idx = offsets.partition_point(|offset| *offset <= byte_offset);
    idx.max(1).min(u32::MAX as usize) as u32
}
