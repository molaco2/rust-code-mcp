//! Wire-format rendering and finalization for `build_codemap` tool results.
//!
//! - `json`: 1-block compact JSON serialization ([`WireCodemap`]) omitting the
//!   redundant `hierarchy` tree (available via `format="outline"`) and top-level
//!   `seeds` array (already marked on `nodes[].is_seed`), shortening `NodeId`s
//!   to the shortest collision-free lowercase hex prefix (`>= 8` hex chars),
//!   collapsing `kind`/`item_kind` into one snake_case `kind`, and encoding
//!   edges as compact single-line tuples `[from, to, kind]` (or
//!   `[from, to, kind, weight]` when `weight > 1`).
//! - `mermaid` / `outline`: 2-block result where `content[0]` carries typed
//!   metadata (`format`, `snapshot_id`, `generated_at_unix`, optional `prompt`,
//!   `stats`, `diagnostics`, and `mermaid_block`/`outline_block: 1`) and
//!   `content[1]` carries the unescaped plain-text diagram or outline.
//! - `all`: 1-block JSON object with compact `json`, `mermaid`, and `outline`.
//!
//! Every `CallToolResult` exit path of `handle_build_codemap` passes through
//! [`finalize_codemap_result`] after `with_session_freshness` so null members
//! are dropped, short arrays are compacted, trailing plain-text/freshness
//! blocks are preserved, and top-level `token_cost` measures all wire bytes.

use std::collections::HashSet;
use std::fmt;

use rmc_graph_codemap::{Codemap, CodemapStats, EdgeKind, render_mermaid, render_outline};
use rmc_graph_model::NodeId;
use rmc_tools_common::response::json_result;
use rmc_tools_common::wire_shape::snake_name;
use rmc_tools_common::wire_text::finalize_json_result_with_token_cost;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use serde::de::{self, SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::params::CodemapFormat;

/// Content-block index of the trailing plain-text diagram or outline in a
/// 2-block `mermaid`/`outline` codemap result.
const RENDERED_TEXT_BLOCK_INDEX: usize = 1;

/// Minimum lowercase hex prefix length emitted for `WireCodemapNode.id` and
/// `WireCodemapEdge` endpoints (accepted directly as `node_id` by `observe`
/// and `discover`).
const SHORT_HEX_PREFIX_MIN: usize = 8;

/// Step size used when escalating the hex prefix length on collision.
const SHORT_HEX_PREFIX_STEP: usize = 4;

fn is_false(value: &bool) -> bool {
    !*value
}

fn round_relevance(value: f32) -> f64 {
    (f64::from(value) * 10_000.0).round() / 10_000.0
}

fn edge_kind_label(kind: EdgeKind) -> &'static str {
    match kind {
        EdgeKind::Calls => "calls",
        EdgeKind::Uses => "uses",
        EdgeKind::Imports => "imports",
        EdgeKind::Contains => "contains",
        _ => "other",
    }
}

/// Smallest prefix length in `8, 12, 16, ..., 64` that assigns a distinct
/// lowercase hex prefix to every distinct `NodeId` in `ids`.
fn min_unique_hex_prefix_len<'a>(ids: impl IntoIterator<Item = &'a NodeId>) -> usize {
    let mut unique: Vec<String> = ids
        .into_iter()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .map(|id| id.to_hex())
        .collect();
    if unique.len() <= 1 {
        return SHORT_HEX_PREFIX_MIN;
    }
    unique.sort();
    let mut prefix_len = SHORT_HEX_PREFIX_MIN;
    while prefix_len < 64 {
        let collision = unique
            .windows(2)
            .any(|pair| pair[0][..prefix_len] == pair[1][..prefix_len]);
        if !collision {
            return prefix_len;
        }
        prefix_len = (prefix_len + SHORT_HEX_PREFIX_STEP).min(64);
    }
    64
}

/// Compact wire node emitted by `build_codemap(format="json")`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireCodemapNode {
    pub id: String,
    pub qualified_name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<(u32, u32)>,
    pub relevance: f64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_seed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Compact wire edge emitted as `[from, to, kind]` (or `[from, to, kind, weight]`
/// when `weight != 1`) so `wire_text` compacts each edge onto one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireCodemapEdge {
    pub from: String,
    pub to: String,
    pub kind: String,
    pub weight: u32,
}

impl Serialize for WireCodemapEdge {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = if self.weight != 1 { 4 } else { 3 };
        let mut seq = serializer.serialize_seq(Some(len))?;
        seq.serialize_element(&self.from)?;
        seq.serialize_element(&self.to)?;
        seq.serialize_element(&self.kind)?;
        if self.weight != 1 {
            seq.serialize_element(&self.weight)?;
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for WireCodemapEdge {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EdgeVisitor;
        impl<'de> Visitor<'de> for EdgeVisitor {
            type Value = WireCodemapEdge;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a 3- or 4-element edge tuple [from, to, kind, weight?]")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let from: String = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let to: String = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                let kind: String = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(2, &self))?;
                let weight: u32 = seq.next_element()?.unwrap_or(1);
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(5, &self));
                }
                Ok(WireCodemapEdge {
                    from,
                    to,
                    kind,
                    weight,
                })
            }
        }
        deserializer.deserialize_seq(EdgeVisitor)
    }
}

/// Compact wire JSON payload for `build_codemap(format="json")` and the `json`
/// field of `build_codemap(format="all")`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireCodemap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    pub snapshot_id: String,
    pub generated_at_unix: u64,
    pub nodes: Vec<WireCodemapNode>,
    pub edges: Vec<WireCodemapEdge>,
    pub stats: CodemapStats,
    pub diagnostics: Vec<String>,
}

impl WireCodemap {
    /// Project an internal [`Codemap`] into its compact wire representation.
    #[must_use]
    pub fn from_codemap(codemap: &Codemap) -> Self {
        let prefix_len = min_unique_hex_prefix_len(
            codemap
                .nodes
                .iter()
                .map(|node| &node.id)
                .chain(codemap.edges.iter().flat_map(|edge| [&edge.from, &edge.to])),
        );
        let short_id = |id: NodeId| id.to_hex()[..prefix_len].to_owned();
        let prompt = Some(codemap.prompt.trim())
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let nodes = codemap
            .nodes
            .iter()
            .map(|node| {
                let kind = node
                    .item_kind
                    .map(|ik| snake_name(&format!("{ik:?}")))
                    .unwrap_or_else(|| snake_name(&format!("{:?}", node.kind)));
                WireCodemapNode {
                    id: short_id(node.id),
                    qualified_name: node.qualified_name.clone(),
                    kind,
                    file: node.file.clone(),
                    line: node.line,
                    span: node.span,
                    relevance: round_relevance(node.relevance),
                    is_seed: node.is_seed,
                    snippet: node.snippet.clone(),
                }
            })
            .collect();
        let edges = codemap
            .edges
            .iter()
            .map(|edge| WireCodemapEdge {
                from: short_id(edge.from),
                to: short_id(edge.to),
                kind: edge_kind_label(edge.kind).to_owned(),
                weight: edge.weight,
            })
            .collect();
        Self {
            prompt,
            snapshot_id: codemap.snapshot_id.clone(),
            generated_at_unix: codemap.generated_at_unix,
            nodes,
            edges,
            stats: codemap.stats.clone(),
            diagnostics: codemap.diagnostics.clone(),
        }
    }
}

/// Discriminated format + trailing-block index pair for text codemap formats.
///
/// Coupling `format` and `<format>_block` in one internally tagged enum makes
/// mismatched format/block keys unrepresentable at compile time.
#[derive(Debug, Serialize)]
#[serde(tag = "format", rename_all = "snake_case")]
enum TextCodemapBlockRef {
    Mermaid { mermaid_block: usize },
    Outline { outline_block: usize },
}

/// Primary JSON metadata block (`content[0]`) for `mermaid` and `outline`
/// codemap responses.
#[derive(Debug, Serialize)]
struct TextCodemapMetadata<'a> {
    #[serde(flatten)]
    block: TextCodemapBlockRef,
    snapshot_id: &'a str,
    generated_at_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<&'a str>,
    stats: &'a CodemapStats,
    diagnostics: &'a [String],
}

impl<'a> TextCodemapMetadata<'a> {
    fn new(block: TextCodemapBlockRef, codemap: &'a Codemap) -> Self {
        let prompt = Some(codemap.prompt.trim()).filter(|p| !p.is_empty());
        Self {
            block,
            snapshot_id: &codemap.snapshot_id,
            generated_at_unix: codemap.generated_at_unix,
            prompt,
            stats: &codemap.stats,
            diagnostics: &codemap.diagnostics,
        }
    }
}

/// Combined payload for `format = "all"`, preserving the compact structured
/// `json` codemap alongside rendered `mermaid` and `outline` strings.
#[derive(Debug, Serialize)]
struct AllCodemapPayload {
    json: WireCodemap,
    mermaid: String,
    outline: String,
}

/// Format a built [`Codemap`] into its pre-finalization [`CallToolResult`].
pub(crate) fn format_codemap_result(
    format: CodemapFormat,
    codemap: &Codemap,
) -> Result<CallToolResult, McpError> {
    match format {
        CodemapFormat::Json => json_result(&WireCodemap::from_codemap(codemap)),
        CodemapFormat::Mermaid => two_block_text_result(
            TextCodemapBlockRef::Mermaid {
                mermaid_block: RENDERED_TEXT_BLOCK_INDEX,
            },
            codemap,
            render_mermaid(codemap),
        ),
        CodemapFormat::Outline => two_block_text_result(
            TextCodemapBlockRef::Outline {
                outline_block: RENDERED_TEXT_BLOCK_INDEX,
            },
            codemap,
            render_outline(codemap),
        ),
        CodemapFormat::All => json_result(&AllCodemapPayload {
            json: WireCodemap::from_codemap(codemap),
            mermaid: render_mermaid(codemap),
            outline: render_outline(codemap),
        }),
    }
}

fn two_block_text_result(
    block: TextCodemapBlockRef,
    codemap: &Codemap,
    rendered_text: String,
) -> Result<CallToolResult, McpError> {
    let metadata = TextCodemapMetadata::new(block, codemap);
    let metadata_json = serde_json::to_string(&metadata)
        .map_err(|error| McpError::internal_error(format!("serialize: {error}"), None))?;
    Ok(CallToolResult::success(vec![
        ContentBlock::text(metadata_json),
        ContentBlock::text(rendered_text),
    ]))
}

/// Finalize a `build_codemap` tool result into its wire-ready representation
/// (null drop, indented JSON with compact short arrays, preserved trailing
/// plain-text/freshness blocks, and converged top-level `token_cost`).
///
/// Call after `with_session_freshness` so `token_cost` accounts for every
/// content block sent on the wire.
#[must_use]
pub(crate) fn finalize_codemap_result(result: CallToolResult) -> CallToolResult {
    finalize_json_result_with_token_cost(result, &[])
}

#[cfg(test)]
#[path = "../tests/wire-tests.rs"]
mod tests;
