//! Body page requests, cursor checks, file hashes, and the shared cursor codec.

use super::{
    RenderOptions, RenderedContextView, navigation_error, navigation_error_in, navigation_target,
    navigator, observe_read, parse_view_options, render, stale_navigation_refusal,
};
use crate::params::{NavigationTargetParams, ShowBodyParams};
use rmc_runtime::RuntimeState;
use rmcp::{ErrorData as McpError, model::CallToolResult};
use sha2::{Digest, Sha256};

pub(super) const DEFAULT_BODY_PAGE_LINES: u32 = 128;
pub(super) const MAX_BODY_PAGE_LINES: u32 = 512;
const MAX_BODY_PAGE_BYTES: usize = 64 * 1024;
const BODY_CURSOR_PREFIX: &str = "show-body-v2";
/// The hex length of a cursor binding digest, a content hash, and the cursor checksum: 128 bits of
/// SHA-256 (output-7 step 16b). A binding only tells a stale cursor from a current one, and the
/// server checks every binding again, so 128 bits keep the check safe at half the length.
pub(super) const CURSOR_HASH_HEX_LEN: usize = 32;
/// The payload version of the three paged cursors (the `-v2` prefixes).
pub(super) const CURSOR_VERSION: u8 = 2;
/// The payload of a `show_body` cursor. On-point slice 6b (report section 11, cut 15): one-letter
/// keys make the cursor about a quarter shorter; a cursor with the earlier long keys still
/// decodes (`alias`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct BodyCursorPayload {
    #[serde(rename = "v", alias = "version")]
    version: u8,
    #[serde(rename = "t", alias = "target")]
    target: NavigationTargetParams,
    #[serde(rename = "f", alias = "file")]
    file: String,
    #[serde(rename = "h", alias = "content_hash")]
    content_hash: String,
    #[serde(rename = "g", alias = "graph_binding")]
    pub(super) graph_binding: String,
    #[serde(rename = "p", alias = "graph_parts", default)]
    pub(super) graph_parts: GraphParts,
    #[serde(rename = "o", alias = "next_offset")]
    next_offset: u32,
    #[serde(rename = "n", alias = "line_limit")]
    line_limit: u32,
}

/// The part of the graph identity that names why a graph binding changed: the first 16 hex
/// characters of the graph fingerprint (the fingerprint changes with the workspace source).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct GraphParts {
    #[serde(rename = "f", alias = "fingerprint", default)]
    pub(super) fingerprint: String,
}

/// Stateless bindings of a paged observe request: strictly `(graph_id, snapshot_fingerprint)`.
pub(super) struct CursorBindings {
    pub(super) graph: String,
    pub(super) graph_parts: GraphParts,
}

impl CursorBindings {
    /// Check the graph binding of a cursor against the current snapshot. A changed binding gives
    /// `cursor_stale` with its cause and a ready request without the cursor (`next_step`).
    pub(super) fn check(
        &self,
        lens: &str,
        graph: (&str, &GraphParts),
        next_step: Option<serde_json::Value>,
    ) -> Result<(), McpError> {
        if graph.0 != self.graph {
            let (cause, detail) = graph_stale_cause(graph.1, &self.graph_parts);
            return Err(cursor_stale(
                lens,
                "graph_snapshot",
                cause,
                &detail,
                next_step,
            ));
        }
        Ok(())
    }
}

/// Why a graph binding changed: the workspace source (the fingerprint), or only the graph.
pub(super) fn graph_stale_cause(
    cursor: &GraphParts,
    current: &GraphParts,
) -> (&'static str, String) {
    if cursor.fingerprint.is_empty() {
        (
            "graph_changed",
            "the published graph changed since the cursor was made".to_string(),
        )
    } else if cursor.fingerprint == current.fingerprint {
        (
            "graph_rebuilt",
            "the graph was published again from the same source since the cursor was made"
                .to_string(),
        )
    } else {
        (
            "source_changed",
            "the workspace source changed, and the graph was built again, since the cursor was made"
                .to_string(),
        )
    }
}

/// The request that starts the lens again without the cursor: the cursor's target and the fields
/// that its payload keeps, at offset 0 (output-7 step 16b). The fields are the ones that the
/// payload structs keep ([`super::lists::restart_keys`], on-point slice 1, proposal 7.5), so the
/// restart request cannot drift from the cursor. `None` when the payload names no target
/// (on-point slice 1, proposal 7.7.6, defect `14 I-4`): a request without a target fails, so none
/// is offered.
pub(super) fn next_step_request(
    lens: &str,
    workspace: &str,
    payload: &serde_json::Value,
) -> Option<serde_json::Value> {
    let mut params = serde_json::Map::new();
    if let Some(serde_json::Value::Object(target)) = payload.get("target") {
        for (key, value) in target {
            if !value.is_null() {
                params.insert(key.clone(), value.clone());
            }
        }
    }
    let has_target = ["qualified_name", "node_id", "file"]
        .iter()
        .any(|key| params.get(*key).is_some_and(serde_json::Value::is_string));
    if !has_target {
        return None;
    }
    for key in super::lists::restart_keys(lens) {
        if let Some(value) = payload.get(&key).filter(|value| !value.is_null()) {
            params.insert(key, value.clone());
        }
    }
    Some(serde_json::json!({
        "tool": "observe",
        "arguments": {
            "workspace": workspace,
            "request": { "lens": lens, "params": params },
        },
    }))
}

pub(super) enum BodyPageRequest {
    Legacy,
    Initial {
        target: NavigationTargetParams,
        offset: u32,
        limit: u32,
    },
    Continue(BodyCursorPayload),
}

pub(super) fn parse_body_page_request(
    workspace: &str,
    params: &mut ShowBodyParams,
) -> Result<BodyPageRequest, McpError> {
    let target_supplied = super::lists::target_supplied(&params.target);
    if let Some(cursor) = params.cursor.take() {
        if target_supplied
            || params.line_offset.is_some()
            || params.line_limit.is_some()
            || params.view_options.body_line_limit.is_some()
        {
            return Err(body_cursor_error(
                "cursor_conflict",
                "request.params.cursor",
                "cursor conflicts with target, line_offset, line_limit, and body_line_limit",
            ));
        }
        reject_old_cursor(&cursor, "show_body", workspace)?;
        return decode_body_cursor(&cursor).map(BodyPageRequest::Continue);
    }
    if params.line_offset.is_none() && params.line_limit.is_none() {
        return Ok(BodyPageRequest::Legacy);
    }
    if params.view_options.body_line_limit.is_some() {
        let field = if params.line_offset.is_some() {
            "request.params.line_offset"
        } else {
            "request.params.line_limit"
        };
        return Err(body_cursor_error(
            "pagination_controls_conflict",
            field,
            "line_offset/line_limit are mutually exclusive with body_line_limit",
        ));
    }
    if !target_supplied {
        return Err(body_cursor_error(
            "pagination_target_missing",
            "request.params.qualified_name",
            "an initial paged show_body request requires a navigation target",
        ));
    }
    let limit = params.line_limit.unwrap_or(DEFAULT_BODY_PAGE_LINES);
    if limit == 0 || limit > MAX_BODY_PAGE_LINES {
        return Err(body_cursor_error(
            "pagination_limit_invalid",
            "request.params.line_limit",
            &format!("line_limit must be between 1 and {MAX_BODY_PAGE_LINES}"),
        ));
    }
    Ok(BodyPageRequest::Initial {
        target: params.target.clone(),
        offset: params.line_offset.unwrap_or(0),
        limit,
    })
}

pub(super) fn graph_cursor_binding(snap: &rmc_graph_store::OpenedSnapshot) -> String {
    short_hash(&sha256_hex(
        format!("{}\0{}", snap.graph_id(), snap.fingerprint()).as_bytes(),
    ))
}

pub(super) fn graph_cursor_parts(snap: &rmc_graph_store::OpenedSnapshot) -> GraphParts {
    GraphParts {
        fingerprint: snap.fingerprint().chars().take(16).collect(),
    }
}

/// The first [`CURSOR_HASH_HEX_LEN`] hex characters of a SHA-256 hex digest.
pub(super) fn short_hash(hex: &str) -> String {
    hex.chars().take(CURSOR_HASH_HEX_LEN).collect()
}

/// A cursor of an earlier format (`<lens>-v1` before output-7 step 16b, or `follow-trail-v2`
/// before Track 6 multi-hop callers climbing) is stale: give the same `cursor_stale` error, with
/// the request to start again at offset 0 (read from its payload when it decodes).
pub(super) fn reject_old_cursor(cursor: &str, lens: &str, directory: &str) -> Result<(), McpError> {
    let old_format: Option<(&str, bool, &str)> = match lens {
        "show_body" => Some(("show-body-v1", false, "v1")),
        "show_callers" => Some(("show-callers-v1", false, "v1")),
        "follow_trail" => match cursor.split('.').next() {
            Some("follow-trail-v1") => Some(("follow-trail-v1", false, "v1")),
            Some("follow-trail-v2") => Some(("follow-trail-v2", true, "v2")),
            _ => None,
        },
        _ => None,
    };
    let Some((old_prefix, uses_base64, version_label)) = old_format else {
        return Ok(());
    };
    let mut parts = cursor.split('.');
    if parts.next() != Some(old_prefix) {
        return Ok(());
    }
    let payload = parts
        .next()
        .and_then(|encoded| {
            if uses_base64 {
                base64url_decode(encoded)
            } else {
                hex_decode(encoded)
            }
        })
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .unwrap_or(serde_json::Value::Null);
    Err(cursor_stale(
        lens,
        "cursor_format",
        "cursor_format_old",
        &format!(
            "the cursor was made by an earlier server version (cursor format {version_label})"
        ),
        next_step_request(lens, directory, &payload),
    ))
}

pub(super) fn encode_body_cursor(payload: &BodyCursorPayload) -> Result<String, McpError> {
    encode_cursor(BODY_CURSOR_PREFIX, payload, "body")
}

pub(super) fn decode_body_cursor(cursor: &str) -> Result<BodyCursorPayload, McpError> {
    let payload: BodyCursorPayload = decode_cursor(BODY_CURSOR_PREFIX, cursor, "show_body")?;
    if payload.version != CURSOR_VERSION
        || payload.line_limit == 0
        || payload.line_limit > MAX_BODY_PAGE_LINES
    {
        return Err(body_cursor_error(
            "cursor_invalid",
            "request.params.cursor",
            "unsupported show_body cursor payload",
        ));
    }
    Ok(payload)
}

pub(super) fn encode_cursor<T: serde::Serialize>(
    prefix: &str,
    payload: &T,
    label: &str,
) -> Result<String, McpError> {
    // The payload is JSON with no null members, in URL-safe base64 with no padding (output-7
    // step 16b: hex made the cursor two times the payload size).
    let mut value = serde_json::to_value(payload).map_err(|error| {
        McpError::internal_error(
            format!("serialize {label} cursor: {error}"),
            Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
        )
    })?;
    strip_nulls(&mut value);
    let bytes = serde_json::to_vec(&value).map_err(|error| {
        McpError::internal_error(
            format!("serialize {label} cursor: {error}"),
            Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
        )
    })?;
    let encoded = base64url_encode(&bytes);
    let checksum = short_hash(&sha256_hex(format!("{prefix}\0{encoded}").as_bytes()));
    Ok(format!("{prefix}.{encoded}.{checksum}"))
}

fn strip_nulls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.retain(|_, member| !member.is_null());
            map.values_mut().for_each(strip_nulls);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_nulls),
        _ => {}
    }
}

const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let triple = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for index in 0..=n {
            out.push(BASE64URL[((triple >> (18 - 6 * index)) & 0x3f) as usize] as char);
        }
    }
    out
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let value = |byte: u8| BASE64URL.iter().position(|&c| c == byte).map(|p| p as u32);
    let bytes = text.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut triple = 0u32;
        for (index, &byte) in chunk.iter().enumerate() {
            triple |= value(byte)? << (18 - 6 * index);
        }
        for index in 0..chunk.len() - 1 {
            out.push((triple >> (16 - 8 * index)) as u8);
        }
    }
    Some(out)
}

pub(super) fn decode_cursor<T: serde::de::DeserializeOwned>(
    expected_prefix: &str,
    cursor: &str,
    label: &str,
) -> Result<T, McpError> {
    let mut parts = cursor.split('.');
    let (Some(prefix), Some(encoded), Some(checksum), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(body_cursor_error(
            "cursor_invalid",
            "request.params.cursor",
            &format!("malformed {label} cursor"),
        ));
    };
    let expected = short_hash(&sha256_hex(
        format!("{expected_prefix}\0{encoded}").as_bytes(),
    ));
    // On-point slice 1 (proposal 7.7.2, defect `14 I-2`): a genuine cursor of another lens says
    // which lens made it, not "checksum mismatch".
    if prefix != expected_prefix
        && let Some(maker) = cursor_lens(prefix)
        && checksum == short_hash(&sha256_hex(format!("{prefix}\0{encoded}").as_bytes()))
    {
        return Err(McpError::invalid_params(
            format!(
                "this cursor was made by {maker}, not by {label}: send it to observe with lens {maker}, or call {label} without it"
            ),
            Some(serde_json::json!({
                "kind": "cursor_wrong_lens",
                "field": "request.params.cursor",
                "lens": label,
                "cursor_lens": maker,
            })),
        ));
    }
    if prefix != expected_prefix || checksum != expected {
        return Err(body_cursor_error(
            "cursor_invalid",
            "request.params.cursor",
            &format!("{label} cursor checksum mismatch"),
        ));
    }
    let bytes = base64url_decode(encoded).ok_or_else(|| {
        body_cursor_error(
            "cursor_invalid",
            "request.params.cursor",
            &format!("{label} cursor is not valid base64url"),
        )
    })?;
    serde_json::from_slice(&bytes).map_err(|_| {
        body_cursor_error(
            "cursor_invalid",
            "request.params.cursor",
            &format!("{label} cursor payload is invalid"),
        )
    })
}

/// The lens whose cursors start with `prefix` (any format version).
fn cursor_lens(prefix: &str) -> Option<&'static str> {
    let lens = prefix.rsplit_once("-v").map_or(prefix, |(lens, _)| lens);
    match lens {
        "show-body" => Some("show_body"),
        "show-callers" => Some("show_callers"),
        "follow-trail" => Some("follow_trail"),
        _ => None,
    }
}

pub(super) fn body_cursor_error(kind: &str, field: &str, message: &str) -> McpError {
    McpError::invalid_params(
        message.to_string(),
        Some(serde_json::json!({ "kind": kind, "field": field })),
    )
}

/// The one `cursor_stale` error of the three paged lenses (output-7 step 16b): the binding that
/// changed (`channel`), why (`cause` and the message), and `fix`, a validated ready request that
/// starts the lens again without the cursor. A cursor that names no target gets no `fix`
/// (on-point slice 1, proposal 7.7.6): the message says to call the lens with a target.
pub(super) fn cursor_stale(
    lens: &str,
    channel: &str,
    cause: &str,
    detail: &str,
    next_step: Option<serde_json::Value>,
) -> McpError {
    let (message, remediation) = match &next_step {
        Some(_) => (
            format!(
                "{lens} cursor is stale because its {channel} binding changed: {detail}. Call {lens} again without the cursor (data.next_step)"
            ),
            format!("restart {lens} pagination without a cursor"),
        ),
        None => (
            format!(
                "{lens} cursor is stale because its {channel} binding changed: {detail}. The cursor names no target to start from: call {lens} again with a target (qualified_name, node_id, or file) and without the cursor"
            ),
            format!("call {lens} again with a target and without a cursor"),
        ),
    };
    let mut data = serde_json::json!({
        "kind": "cursor_stale",
        "field": "request.params.cursor",
        "channel": channel,
        "lens": lens,
        "cause": cause,
        "remediation": remediation,
    });
    if let (Some(fix), Some(object)) = (next_step, data.as_object_mut())
        && rmc_tools_params_request::fix_parses("observe", &fix)
    {
        object.insert("fix".to_string(), fix);
    }
    McpError::invalid_params(message, Some(data))
}

fn body_file_stale(next_step: Option<serde_json::Value>) -> McpError {
    cursor_stale(
        "show_body",
        "file_content",
        "file_changed",
        "the body file changed since the cursor was made",
        next_step,
    )
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

fn workspace_file_sha256(
    workspace: &rmc_workspace_fs::WorkspaceFs,
    file: &str,
) -> Result<String, McpError> {
    let relative = rmc_workspace_fs::WorkspaceRel::new(file).map_err(|error| {
        body_cursor_error("body_file_unreadable", "request", &error.to_string())
    })?;
    let opened = workspace.open_file(&relative).map_err(|error| {
        body_cursor_error("body_file_unreadable", "request", &error.to_string())
    })?;
    let total = opened.identity().size();
    if total > rmc_workspace_fs::MAX_HASH_BYTES as u64 {
        return Err(body_cursor_error(
            "body_file_unreadable",
            "request",
            "body file exceeds the full-hash budget",
        ));
    }
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    while offset < total {
        let count = (total - offset).min(rmc_workspace_fs::MAX_READ_BYTES as u64) as usize;
        let read = opened.read_range_bounded(offset, count).map_err(|error| {
            body_cursor_error("body_file_unreadable", "request", &error.to_string())
        })?;
        if read.bytes().is_empty() {
            break;
        }
        offset += read.bytes().len() as u64;
        hasher.update(read.bytes());
    }
    if offset != total {
        return Err(body_cursor_error(
            "body_file_unreadable",
            "request",
            "the body file changed while it was read",
        ));
    }
    Ok(short_hash(&hex_encode(&hasher.finalize())))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if value.len() % 2 != 0 {
        return None;
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some(((high << 4) | low) as u8)
        })
        .collect()
}

pub(super) async fn show_body(
    workspace: String,
    mut params: ShowBodyParams,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    let page_request = parse_body_page_request(&workspace, &mut params)?;
    if let BodyPageRequest::Continue(cursor) = &page_request {
        params.target = cursor.target.clone();
    }
    let render_options = if matches!(&page_request, BodyPageRequest::Legacy) {
        RenderOptions::from_params(&params.view_options)
    } else {
        RenderOptions::from_params(&params.view_options).for_body_paging()
    }
    .with_opt_in_neighbors(&params.view_options);
    let notices = RenderOptions::request_notices("show_body", &params.view_options);
    let view_options = parse_view_options(&params.view_options)?;
    let cursor_target = params.target.clone();
    let target = navigation_target(params.target)?;
    let (allow_stale, budget) = (params.allow_stale_snapshot.unwrap_or(false), params.budget);
    let directory = workspace.clone();
    observe_read(runtime, workspace, allow_stale, move |read| {
        let snap = read.snap;
        let next_step = |cursor: &BodyCursorPayload| {
            next_step_request(
                "show_body",
                &directory,
                &serde_json::json!({ "target": cursor.target, "line_limit": cursor.line_limit }),
            )
        };
        if let BodyPageRequest::Continue(cursor) = &page_request {
            if workspace_file_sha256(snap.workspace(), &cursor.file)? != cursor.content_hash {
                return Err(body_file_stale(next_step(cursor)));
            }
        }
        if let Some(refusal) = read.readiness_refusal()? {
            return refusal.into_v2_tool_result();
        }
        let bindings = read.cursor_bindings();
        if let BodyPageRequest::Continue(cursor) = &page_request {
            bindings.check(
                "show_body",
                (&cursor.graph_binding, &cursor.graph_parts),
                next_step(cursor),
            )?;
        }
        let nav = navigator(snap, budget, view_options.clone());
        let view = navigate!(nav.goto_target(target), snap);
        let view = navigate!(nav.show_body(&view));
        let mut rendered =
            RenderedContextView::from_snapshot(&view, &view_options, &render_options, snap)?;
        rendered.set_lens_coverage(
            "show_body",
            render_options.claims_of_sent_facts(render::view_coverage(snap, &view, None, None)),
        );
        notices
            .into_iter()
            .for_each(|notice| rendered.push_diagnostic(notice));
        match &page_request {
            BodyPageRequest::Legacy => {
                // On-point slice 1 (proposal 7.6.1, defect `11 I-4`): a body that a line limit
                // cut (the `overview` preset, or `body_line_limit`) gets a cursor to the rest.
                // The file is hashed only when the body was cut.
                if let Some(file) = rendered.body_file().map(str::to_string) {
                    let workspace = snap.workspace();
                    rendered.continue_cut_body(|next| {
                        let content_hash = workspace_file_sha256(workspace, &file).ok()?;
                        encode_body_cursor(&BodyCursorPayload {
                            version: CURSOR_VERSION,
                            target: cursor_target,
                            file,
                            content_hash,
                            graph_binding: bindings.graph,
                            graph_parts: bindings.graph_parts,
                            next_offset: next as u32,
                            line_limit: DEFAULT_BODY_PAGE_LINES,
                        })
                        .ok()
                    });
                }
            }
            BodyPageRequest::Initial { .. } | BodyPageRequest::Continue(_) => {
                rendered.full_body_text().ok_or_else(|| {
                    body_cursor_error("body_missing", "request", "show_body produced no body text")
                })?;
                let file = rendered.body_file().map(str::to_string).ok_or_else(|| {
                    body_cursor_error("body_missing", "request", "show_body produced no body file")
                })?;
                let content_hash = workspace_file_sha256(snap.workspace(), &file)?;
                let (target, offset, limit) = match &page_request {
                    BodyPageRequest::Initial {
                        target,
                        offset,
                        limit,
                    } => (target.clone(), *offset, *limit),
                    BodyPageRequest::Continue(cursor) => {
                        if cursor.file != file || cursor.content_hash != content_hash {
                            return Err(body_file_stale(next_step(cursor)));
                        }
                        (cursor.target.clone(), cursor.next_offset, cursor.line_limit)
                    }
                    BodyPageRequest::Legacy => return read.json_result(rendered, budget),
                };
                // On-point slice 1 (proposal 7.7.8, defect `0a 11-4`): an offset at or past the
                // last body line is refused with the valid range, instead of an empty page with
                // an inverted line range that says `truncated`.
                if let Some(total) = rendered.body_line_count()
                    && total > 0
                    && offset as usize >= total
                {
                    return Err(body_cursor_error(
                        "line_offset_out_of_range",
                        "request.params.line_offset",
                        &format!(
                            "line_offset {offset} is past the end of the body: it has {total} lines, so line_offset is 0 to {}",
                            total - 1
                        ),
                    ));
                }
                rendered
                    .apply_body_page(
                        offset as usize,
                        limit as usize,
                        MAX_BODY_PAGE_BYTES,
                        |next| {
                            encode_body_cursor(&BodyCursorPayload {
                                version: CURSOR_VERSION,
                                target,
                                file,
                                content_hash,
                                graph_binding: bindings.graph,
                                graph_parts: bindings.graph_parts,
                                next_offset: next as u32,
                                line_limit: limit,
                            })
                            .ok()
                        },
                    )
                    .map_err(|kind| {
                        let field = if kind == "line_offset_out_of_range" {
                            "request.params.line_offset"
                        } else {
                            "request"
                        };
                        body_cursor_error(kind, field, "show_body page could not be rendered")
                    })?;
            }
        }
        read.json_result(rendered, budget)
    })
    .await
}

#[cfg(test)]
#[path = "../tests/observe_body_tests.rs"]
mod tests;
