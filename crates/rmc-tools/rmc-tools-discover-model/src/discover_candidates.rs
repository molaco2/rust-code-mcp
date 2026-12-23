//! Candidate construction and short document, signature, and source previews.

use super::{DISCOVER_PREVIEW_MAX_CHARS, DISCOVER_PREVIEW_MAX_LINES};
use super::{DiscoverCandidate, DiscoverMatch, DiscoverTarget, MatchSource, ScoreKind};
use crate::response::v2_internal_error as internal_error;
use rmc_graph_model::{FunctionSignature, Node, NodeId, NodeKind};
use rmc_graph_query::model::SimilarityItem;
use rmc_graph_query::prelude::SnapshotFunctionsExt;
use rmc_graph_store::OpenedSnapshot;
use rmcp::ErrorData as McpError;
use std::path::Path;

pub fn lookup_preview(
    snap: &OpenedSnapshot,
    _dir_path: &Path,
    allow_source_fallback: bool,
    node_id: NodeId,
    node: &Node,
) -> Result<Option<String>, McpError> {
    let signature_line = lookup_signature(snap, allow_source_fallback, node_id, node)?;
    Ok(preview_with_signature_line(node, signature_line))
}

/// The signature line of a lookup row without its doc lines: what `summary: true` keeps of the
/// preview (on-point slice 1, proposal 7.6.4). On-point slice 6a: the one declaration renderer of
/// both tools (`rmc_tools_common::declaration`): the declaration header as the source writes it,
/// read when `allow_source_fallback` and the file is the one the snapshot indexes, else the graph
/// form of a function signature.
pub fn lookup_signature(
    snap: &OpenedSnapshot,
    allow_source_fallback: bool,
    node_id: NodeId,
    node: &Node,
) -> Result<Option<String>, McpError> {
    let signature = snap
        .function_signature(node_id)
        .map_err(internal_error("function_signature"))?;
    Ok(
        rmc_tools_common::declaration::DeclarationRenderer::new(snap)
            .with_source(allow_source_fallback)
            .signature(node, signature.as_ref()),
    )
}

/// A preview from parts, for a caller with no snapshot: the source header read from `workspace`
/// (with `allow_source_fallback`), else the graph form of `signature`.
#[cfg(test)]
pub(crate) fn lookup_preview_from_parts(
    workspace: Option<&rmc_workspace_fs::WorkspaceFs>,
    node: &Node,
    signature: Option<&FunctionSignature>,
    allow_source_fallback: bool,
) -> Option<String> {
    let signature_line = allow_source_fallback
        .then(|| source_declaration_preview(workspace?, node))
        .flatten()
        .or_else(|| signature.map(|signature| render_function_signature_preview(node, signature)));
    preview_with_signature_line(node, signature_line)
}

/// The doc lines of `node` and its signature line, capped.
fn preview_with_signature_line(node: &Node, signature_line: Option<String>) -> Option<String> {
    let doc_limit = if signature_line.is_some() {
        DISCOVER_PREVIEW_MAX_LINES.saturating_sub(1)
    } else {
        DISCOVER_PREVIEW_MAX_LINES
    };
    let mut lines = doc_preview_lines(&node.attributes, doc_limit);
    if let Some(signature_line) = signature_line {
        lines.push(signature_line);
    }
    capped_preview_from_lines(lines)
}

fn doc_preview_lines(attributes: &[String], limit: usize) -> Vec<String> {
    attributes
        .iter()
        .filter_map(|attr| doc_comment_text(attr))
        .take(limit)
        .collect()
}

fn doc_comment_text(attribute: &str) -> Option<String> {
    let trimmed = attribute.trim();
    let text = trimmed
        .strip_prefix("///")
        .or_else(|| trimmed.strip_prefix("//!"))?
        .trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
fn source_declaration_preview(
    workspace: &rmc_workspace_fs::WorkspaceFs,
    node: &Node,
) -> Option<String> {
    let file = node.file.as_ref()?;
    let (start, end) = node.span?;
    let relative = rmc_workspace_fs::WorkspaceRel::new(file).ok()?;
    let length = end.saturating_sub(start) as usize;
    if length == 0 || length > rmc_workspace_fs::MAX_READ_BYTES {
        return None;
    }
    let content = workspace
        .read_range_bounded(&relative, start as u64, length)
        .ok()?;
    let source = std::str::from_utf8(content.bytes()).ok()?;
    rmc_tools_common::declaration::declaration_header(source, node.item_kind)
}

/// The graph form of a function signature (on-point slice 6a: the one renderer is
/// `rmc_tools_common::declaration`).
pub fn render_function_signature_preview(node: &Node, signature: &FunctionSignature) -> String {
    rmc_tools_common::declaration::render_function_signature(node, signature)
}

pub fn capped_preview_from_text(text: &str) -> Option<String> {
    capped_preview_from_lines(text.lines())
}

pub fn capped_preview_from_lines<I, S>(lines: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = String::new();
    let mut line_count = 0;
    for line in lines {
        if line_count >= DISCOVER_PREVIEW_MAX_LINES {
            break;
        }
        let line = line.as_ref().trim();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        line_count += 1;
        if out.chars().count() >= DISCOVER_PREVIEW_MAX_CHARS {
            break;
        }
    }
    let capped = out
        .chars()
        .take(DISCOVER_PREVIEW_MAX_CHARS)
        .collect::<String>();
    (!capped.is_empty()).then_some(capped)
}

pub fn candidate_from_node(
    node: &Node,
    source: MatchSource,
    score_kind: ScoreKind,
    rank: usize,
) -> DiscoverCandidate {
    DiscoverCandidate {
        declaration_node_id: Some(node.id),
        target: target_from_node(node),
        qualified_name: Some(node.qualified_name.clone()),
        display_name: Some(node.display_name.clone()),
        kind: Some(node.kind),
        item_kind: node.item_kind,
        target_kind: None,
        file: node.file.clone(),
        line_start: None,
        line_end: None,
        span: node.span,
        visibility: rmc_tools_common::declaration::normalize_written_visibility(
            node.visibility.as_deref(),
        ),
        signature: None,
        doc: None,
        module_file: module_own_file(node),
        semantic_facts: None,
        details: None,
        match_info: DiscoverMatch {
            source,
            score: match score_kind {
                ScoreKind::Boolean => Some(1.0),
                _ => None,
            },
            raw_score: None,
            strength: None,
            rank,
            fused_from: Vec::new(),
            score_kind,
            source_shown: false,
        },
        preview: None,
    }
}

/// The own file of an out-of-line module (`x.rs` of `mod x;`) when the row's `file` is its `mod`
/// item in another file; `None` for an inline module, a crate root, and any other node.
fn module_own_file(node: &Node) -> Option<String> {
    if node.kind != NodeKind::Module {
        return None;
    }
    let own = node.module_source_file.as_deref()?;
    (node.file.as_deref() != Some(own)).then(|| own.to_owned())
}

/// The first doc line of `node` (`///` or `//!`), for the `doc` of a lookup row (on-point slice
/// 6b, proposal 12, lean rows).
pub fn first_doc_line(node: &Node) -> Option<String> {
    doc_preview_lines(&node.attributes, 1).into_iter().next()
}

pub fn candidate_from_similarity_item(
    item: &SimilarityItem,
    source: MatchSource,
    score_kind: ScoreKind,
    rank: usize,
    details: Option<serde_json::Value>,
) -> DiscoverCandidate {
    DiscoverCandidate {
        declaration_node_id: item.node_id,
        target: if let (Some(file), Some((start, end))) = (&item.file, item.span) {
            DiscoverTarget {
                qualified_name: None,
                file: Some(file.clone()),
                byte_start: Some(start),
                byte_end: Some(end),
            }
        } else {
            DiscoverTarget {
                qualified_name: Some(item.qualified_name.clone()),
                file: None,
                byte_start: None,
                byte_end: None,
            }
        },
        qualified_name: Some(item.qualified_name.clone()),
        display_name: item
            .qualified_name
            .rsplit("::")
            .next()
            .map(ToString::to_string),
        kind: Some(NodeKind::Item),
        item_kind: crate::response::parse_item_kind_filter(item.item_kind.as_deref())
            .ok()
            .flatten(),
        target_kind: None,
        file: item.file.clone(),
        line_start: None,
        line_end: None,
        span: item.span,
        visibility: None,
        signature: None,
        doc: None,
        module_file: None,
        semantic_facts: None,
        details,
        match_info: DiscoverMatch {
            source,
            score: None,
            raw_score: None,
            strength: None,
            rank,
            fused_from: Vec::new(),
            score_kind,
            source_shown: false,
        },
        preview: None,
    }
}

pub fn candidate_from_finding(
    qualified_name: String,
    file: Option<String>,
    span: Option<(u32, u32)>,
    source: MatchSource,
    rank: usize,
    details: Option<serde_json::Value>,
) -> DiscoverCandidate {
    let target = if let (Some(file), Some((start, end))) = (&file, span) {
        DiscoverTarget {
            qualified_name: None,
            file: Some(file.clone()),
            byte_start: Some(start),
            byte_end: Some(end),
        }
    } else {
        DiscoverTarget {
            qualified_name: Some(qualified_name.clone()),
            file: None,
            byte_start: None,
            byte_end: None,
        }
    };
    DiscoverCandidate {
        declaration_node_id: None,
        target,
        qualified_name: Some(qualified_name.clone()),
        display_name: qualified_name.rsplit("::").next().map(ToString::to_string),
        kind: None,
        item_kind: None,
        target_kind: None,
        file,
        line_start: None,
        line_end: None,
        span,
        visibility: None,
        signature: None,
        doc: None,
        module_file: None,
        semantic_facts: None,
        details,
        match_info: DiscoverMatch {
            source,
            score: Some(1.0),
            raw_score: None,
            strength: None,
            rank,
            fused_from: Vec::new(),
            score_kind: ScoreKind::Boolean,
            source_shown: false,
        },
        preview: None,
    }
}

/// The observe target of a row: its file and byte span, or its qualified name when it has no
/// source address. A node of a macro expansion file (`__rmc_expansion/<id>.rs`, a derived member
/// for one) is named: that file is no path a reader can open, and the row shows the macro call
/// that made it instead (on-point slice 4b, `source_lines::ExpansionSites`).
pub fn target_from_node(node: &Node) -> DiscoverTarget {
    let addressable = node
        .file
        .as_deref()
        .is_some_and(|file| !rmc_tools_common::source_lines::is_expansion_path(file));
    if let (true, Some(file), Some((start, end))) = (addressable, node.file.as_ref(), node.span) {
        DiscoverTarget {
            qualified_name: None,
            file: Some(file.clone()),
            byte_start: Some(start),
            byte_end: Some(end),
        }
    } else {
        DiscoverTarget {
            qualified_name: Some(node.qualified_name.clone()),
            file: None,
            byte_start: None,
            byte_end: None,
        }
    }
}

/// Fallback node resolver for candidates built without a retained `declaration_node_id`.
///
/// Matches by exact `(file, span)` first. When `(file, span)` is absent (or unmatched), collects
/// every matching `NodeKind::Item | NodeKind::Module` node and deduplicates only genuine
/// per-compilation copies sharing the exact same concrete `(file, span)` (preferring the
/// production / source-equivalent representative). Fails closed (`None`) whenever `> 1` distinct
/// declarations share the name or multiple nodes lack concrete `(file, span)`.
pub fn resolve_candidate_node(
    snap: &OpenedSnapshot,
    candidate: &DiscoverCandidate,
) -> Option<(NodeId, Node)> {
    let name = candidate.qualified_name.as_deref()?;
    let nodes = snap.lookup_all_by_qualified_name(name).ok()?;
    if let (Some(file), Some(span)) = (candidate.file.as_deref(), candidate.span)
        && let Some(found) = nodes.iter().find(|(_, node)| {
            matches!(node.kind, NodeKind::Item | NodeKind::Module)
                && node.file.as_deref() == Some(file)
                && node.span == Some(span)
        })
    {
        return Some(found.clone());
    }
    let matching: Vec<(NodeId, Node)> = nodes
        .into_iter()
        .filter(|(_, node)| {
            matches!(node.kind, NodeKind::Item | NodeKind::Module)
                && candidate.kind.is_none_or(|kind| node.kind == kind)
                && candidate
                    .item_kind
                    .is_none_or(|item_kind| node.item_kind == Some(item_kind))
        })
        .collect();
    if matching.is_empty() {
        return None;
    }
    if matching.len() == 1 {
        return matching.into_iter().next();
    }
    let mut distinct_site: Option<(&str, (u32, u32))> = None;
    for (_, node) in &matching {
        let (Some(file), Some(span)) = (node.file.as_deref(), node.span) else {
            return None;
        };
        match distinct_site {
            None => distinct_site = Some((file, span)),
            Some(prev) if prev == (file, span) => {}
            Some(_) => return None,
        }
    }
    if let Ok(rtxn) = snap.read_txn()
        && let Ok(Some(rep)) = snap.source_equivalent_representative(&rtxn, &matching)
    {
        return Some(rep);
    }
    matching.into_iter().next()
}

/// Single-pass post-dispatch declaration enrichment (`6B-1`, `09 I-17`,
/// Issue 23): populates missing `kind`, `item_kind`, `visibility`, and
/// `signature` across every `discover` candidate backed by a graph `Item` or
/// `Module`, reusing one cached `DeclarationRenderer`. Reads `rtxn.node(id)`
/// directly whenever `candidate.declaration_node_id` is `Some(id)` (eliminating
/// `exact_literal` hit-span mismatch and name-collision ambiguity), falls back
/// to [`resolve_candidate_node`] only when `declaration_node_id` is absent, and
/// skips `NodeKind::Crate` and unowned rows.
pub fn fill_row_declarations(
    snap: &OpenedSnapshot,
    allow_source: bool,
    candidates: &mut [DiscoverCandidate],
) {
    if candidates.is_empty() {
        return;
    }
    let Ok(rtxn) = snap.read_txn() else {
        return;
    };
    let mut declarations =
        rmc_tools_common::declaration::DeclarationRenderer::new(snap).with_source(allow_source);
    for candidate in candidates.iter_mut() {
        if candidate.kind == Some(NodeKind::Crate) {
            continue;
        }
        if candidate.visibility.is_some() {
            candidate.visibility = rmc_tools_common::declaration::normalize_written_visibility(
                candidate.visibility.as_deref(),
            );
        }
        let needs_kind = candidate.kind.is_none();
        let needs_item_kind =
            candidate.item_kind.is_none() && candidate.kind != Some(NodeKind::Module);
        let needs_visibility = candidate.visibility.is_none();
        let needs_signature = candidate.signature.is_none();
        if !needs_kind && !needs_item_kind && !needs_visibility && !needs_signature {
            continue;
        }
        let resolved = match candidate.declaration_node_id {
            Some(id) => snap.node(&rtxn, id).ok().flatten().map(|node| (id, node)),
            None => resolve_candidate_node(snap, candidate),
        };
        let Some((node_id, node)) = resolved else {
            continue;
        };
        if !matches!(node.kind, NodeKind::Item | NodeKind::Module) {
            continue;
        }
        if needs_kind || needs_item_kind {
            candidate.kind = Some(node.kind);
        }
        if needs_item_kind {
            candidate.item_kind = node.item_kind;
        }
        if needs_visibility {
            candidate.visibility = declarations.visibility(&node);
        }
        if needs_signature {
            let fn_sig = if node.kind == NodeKind::Item {
                snap.function_signature(node_id).ok().flatten()
            } else {
                None
            };
            if let Some(sig) = declarations.signature(&node, fn_sig.as_ref()) {
                candidate.signature = Some(serde_json::Value::String(sig));
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/discover_candidates_tests.rs"]
mod tests;
