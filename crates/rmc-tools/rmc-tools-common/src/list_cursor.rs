//! The `discover` cursor (on-point slice 6a, proposal section 12, "One paging shape"): the next
//! position of a list, bound to the snapshot that answered and to the request, as the `observe`
//! cursors are.
//!
//! A cursor is `discover-v2.<payload>.<checksum>`: the payload is JSON in URL-safe base64 with no
//! padding (`g` graph, `r` request, `o` offset, `l` limit), the checksum the first 16 hex characters of
//! the SHA-256 of the prefix and the payload. The checksum only tells a damaged cursor from a
//! whole one: every binding is checked again on use.
//!
//! On-point slice 6b: the checksum and the request key are SHA-256, as the `observe` cursors'
//! are, so a cursor stays valid across Rust releases (`std::hash::DefaultHasher`, which `v1`
//! used, may change its algorithm). The SHA-256 is the one that this crate already links, through
//! the graph model's id constructor ([`rmc_graph_model::NodeId::from_components`]): no new
//! dependency edge. A `discover-v1` cursor is refused as `cursor_stale`, with the advice to
//! start again.
//!
//! - **Use:** send the same request with `cursor` in place of `offset` and `limit` (an `offset` or
//!   `limit` equal to the one the cursor keeps is accepted, 2026-12-14).
//! - **Refused:** a damaged cursor (`cursor_invalid`), a cursor of an `observe` lens
//!   (`cursor_wrong_lens`), one made for another request or sent with another `offset` or `limit`
//!   (`cursor_conflict`), and one made on another snapshot (`cursor_stale`, with the request that
//!   starts again as its `fix`).

use rmcp::ErrorData as McpError;
use serde::{Deserialize, Serialize};

use crate::wire_errors::request_error;

/// The prefix of a discover cursor.
pub const DISCOVER_CURSOR_PREFIX: &str = "discover-v2";

/// The prefix of a cursor of an earlier server (its checksum was a `DefaultHasher` value).
const OLDER_CURSOR_PREFIX: &str = "discover-v1";

/// The payload of a discover cursor (one-letter keys keep the cursor short).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverCursor {
    /// The snapshot that made it ([`graph_key`]).
    #[serde(rename = "g", alias = "graph")]
    pub graph: String,
    /// The request it continues ([`request_key`]).
    #[serde(rename = "r", alias = "request")]
    pub request: String,
    /// The offset of the next page.
    #[serde(rename = "o", alias = "offset")]
    pub offset: usize,
    /// The page size.
    #[serde(rename = "l", alias = "limit")]
    pub limit: usize,
}

/// The binding of a snapshot: 16 hex characters of the SHA-256 of its graph id and its source
/// fingerprint; `none` for a read with no snapshot.
pub fn graph_key(snap: Option<&rmc_graph_store::OpenedSnapshot>) -> String {
    match snap {
        Some(snap) => sha256_hex16(&[
            "discover-graph",
            &snap.graph_id().to_string(),
            &snap.fingerprint().to_string(),
        ]),
        None => "none".to_owned(),
    }
}

/// The binding of a request: a hash of its text without its paging (`offset`, `limit`,
/// `cursor`).
pub fn request_key(request_text: &str) -> String {
    sha256_hex16(&["discover-request", request_text])
}

/// The first 16 hex characters of the SHA-256 of `parts`, joined by a zero byte.
pub fn sha256_hex16(parts: &[&str]) -> String {
    let mut digest = rmc_graph_model::NodeId::from_components(parts).to_hex();
    digest.truncate(16);
    digest
}

fn checksum_of(encoded: &str) -> String {
    sha256_hex16(&[DISCOVER_CURSOR_PREFIX, encoded])
}

/// The text of `cursor`.
pub fn encode(cursor: &DiscoverCursor) -> String {
    let payload = serde_json::to_vec(cursor).unwrap_or_default();
    let encoded = base64url_encode(&payload);
    let checksum = checksum_of(&encoded);
    format!("{DISCOVER_CURSOR_PREFIX}.{encoded}.{checksum}")
}

/// The payload of the cursor text `text`, or the refusal of a damaged or foreign one.
pub fn decode(text: &str) -> Result<DiscoverCursor, McpError> {
    decode_with_fix(text, None)
}

/// [`decode`] attaching an optional runnable replay `fix` on `cursor_stale`.
pub fn decode_with_fix(
    text: &str,
    fix: Option<serde_json::Value>,
) -> Result<DiscoverCursor, McpError> {
    decode_with_lazy_fix(text, || fix)
}

/// [`decode`] computing a runnable replay `fix` lazily ONLY when `cursor_stale` is actually hit.
pub fn decode_with_lazy_fix(
    text: &str,
    build_fix: impl FnOnce() -> Option<serde_json::Value>,
) -> Result<DiscoverCursor, McpError> {
    let mut parts = text.split('.');
    let (Some(prefix), Some(encoded), Some(checksum), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("it is not a discover cursor"));
    };
    if prefix == OLDER_CURSOR_PREFIX {
        let mut err = request_error("cursor_stale", "cursor")
            .value(text.to_owned())
            .detail("this cursor was made by an earlier server; start again without it");
        if let Some(fix) = build_fix() {
            err = err.fix(fix);
        }
        return Err(err.into_error());
    }
    if prefix != DISCOVER_CURSOR_PREFIX {
        let lens = prefix.rsplit_once("-v").map_or(prefix, |(lens, _)| lens);
        if matches!(lens, "show-body" | "show-callers" | "follow-trail") {
            let lens = lens.replace('-', "_");
            return Err(request_error("cursor_wrong_lens", "cursor")
                .value(text.to_owned())
                .detail(format!(
                    "this cursor was made by observe {lens}: send it to observe with lens {lens}"
                ))
                .into_error());
        }
        return Err(invalid("it is not a discover cursor"));
    }
    if checksum != checksum_of(encoded) {
        return Err(invalid("its checksum does not match"));
    }
    let bytes = base64url_decode(encoded).ok_or_else(|| invalid("its payload is not base64url"))?;
    serde_json::from_slice(&bytes).map_err(|_| invalid("its payload is not a discover cursor"))
}

/// Build a validated `discover` replay `fix` (`{tool: "discover", arguments: ...}`) from a raw
/// request object by stripping `cursor`, `offset`, and `limit` (matching `cursor_stale` restart).
pub fn discover_error_fix_from_request(args: &serde_json::Value) -> Option<serde_json::Value> {
    let mut object = args.as_object()?.clone();
    object.remove("cursor");
    object.remove("offset");
    object.remove("limit");
    let fix = serde_json::json!({
        "tool": "discover",
        "arguments": serde_json::Value::Object(object),
    });
    rmc_tools_params_request::fix_parses("discover", &fix).then_some(fix)
}

fn invalid(why: &str) -> McpError {
    request_error("cursor_invalid", "cursor")
        .detail(format!("{why}; send the request again without `cursor`"))
        .into_error()
}

/// Check the `offset` and `limit` sent next to `cursor` (2026-12-14, v7 runs: agents resend the
/// page size they asked for with every next page). A value equal to the one the cursor keeps is
/// accepted; a different value is a [`conflict_error`] that names both.
pub fn check_paging(
    cursor: &DiscoverCursor,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<(), McpError> {
    if let Some(sent) = offset
        && sent != cursor.offset
    {
        return Err(conflict_error("offset", sent, cursor.offset));
    }
    if let Some(sent) = limit
        && sent != cursor.limit
    {
        return Err(conflict_error("limit", sent, cursor.limit));
    }
    Ok(())
}

/// A cursor sent with a `field` (`offset` or `limit`) other than the one it keeps.
pub fn conflict_error(field: &str, sent: usize, kept: usize) -> McpError {
    request_error("cursor_conflict", field)
        .value(sent)
        .detail(format!(
            "this cursor keeps {field} {kept}, and the request sent {field} {sent}; send the cursor alone (or with the same {field}), or start again without the cursor to change it"
        ))
        .into_error()
}

/// A cursor made for another request.
pub fn other_request_error() -> McpError {
    request_error("cursor_conflict", "cursor")
        .detail("this cursor continues another request; send it with the request that made it, or start again without it")
        .into_error()
}

/// A cursor made on another snapshot: the graph changed since its first page.
pub fn stale_error() -> McpError {
    stale_error_with_fix(None)
}

/// [`stale_error`] attaching an optional runnable replay `fix` (`{tool, arguments}`).
pub fn stale_error_with_fix(fix: Option<serde_json::Value>) -> McpError {
    let mut err = request_error("cursor_stale", "cursor")
        .detail("the snapshot changed since the cursor was made; start again without it");
    if let Some(fix) = fix {
        err = err.fix(fix);
    }
    err.into_error()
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

#[cfg(test)]
#[path = "../tests/list_cursor_tests.rs"]
mod tests;
