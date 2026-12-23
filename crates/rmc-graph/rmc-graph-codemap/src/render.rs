//! Mermaid + outline renderers for `Codemap`.
//!
//! Split out of `mod.rs` in PR 13. The two entry points are
//! `render_mermaid` (produces a `flowchart LR` diagram grouped by parent
//! module) and `render_outline` (produces a hierarchy-indented text outline).
//! Small private helpers — `short_node_id`, `sanitize_mermaid_id`,
//! `escape_label` — back the mermaid renderer.

use std::collections::{HashMap, HashSet};

use rmc_graph_model::labels::item_kind_display_label;
use rmc_graph_model::{NodeId, NodeKind};
use rmc_graph_query::model::ModuleTreeNode;

use crate::model::{Codemap, CodemapEdge, CodemapNode, EdgeKind};

// ---------------------------------------------------------------------------
// Phase 6 — Mermaid + outline renderers.
// ---------------------------------------------------------------------------

/// Render a `Codemap` as a Mermaid `flowchart LR` graph.
///
/// **Snippets are intentionally not rendered here.** Mermaid node labels are
/// short identifiers (the trailing `::` segment of each qualified name).
/// Embedding 5-line code snippets inside `["..."]` labels would bloat the
/// diagram beyond readability and trigger Mermaid's quoted-label escaping
/// edge cases. The JSON `Codemap` payload still carries `CodemapNode.snippet`
/// when `include_snippets=true`; the outline renderer prints it. Consumers
/// that want code alongside the diagram can read it from there.
///
/// Layout choices:
/// - Nodes are grouped into per-module `subgraph` blocks (flat, not nested),
///   keyed on each node's parent qualified-name path (the substring before
///   the last `::` segment). Nodes without a parent (top-level crate items)
///   go into an `_orphans` group keyed on the bare crate prefix.
/// - Node IDs are `n_<first 8 hex chars of NodeId bytes>` — deterministic,
///   short, Mermaid-safe.
/// - `EdgeKind::Calls` uses solid arrows (`-->`), `EdgeKind::Uses` uses
///   dotted arrows (`-.->`). `Imports` and `Contains` are not produced by
///   the current algorithm and are skipped if encountered.
/// - Edge labels include `(×N)` when weight > 1.
/// - Seeds carry the `:::seed` class; the `classDef seed` is declared once
///   at the bottom.
///
/// Identifiers are sanitized: `:`, `<`, `>`, spaces, and other Mermaid-
/// hostile characters are mapped to `_`. Display text (inside `["..."]`)
/// is left as-is except for escaping `"`.
pub fn render_mermaid(cm: &Codemap) -> String {
    let mut out = String::new();
    out.push_str("flowchart LR\n");

    // Build a NodeId -> &CodemapNode lookup so edges can resolve display
    // names without re-walking the nodes Vec each time.
    let nodes_by_id: HashMap<NodeId, &CodemapNode> = cm.nodes.iter().map(|n| (n.id, n)).collect();

    // Group nodes by parent module qualified name.
    let mut groups: HashMap<String, Vec<&CodemapNode>> = HashMap::new();
    for node in &cm.nodes {
        let parent = match node.qualified_name.rsplit_once("::") {
            Some((parent, _)) => parent.to_string(),
            None => "_orphans".to_string(),
        };
        groups.entry(parent).or_default().push(node);
    }

    // Deterministic group ordering by parent qualified name.
    let mut group_keys: Vec<String> = groups.keys().cloned().collect();
    group_keys.sort();

    for parent_qn in &group_keys {
        let group_id = sanitize_mermaid_id(parent_qn);
        let display = if parent_qn == "_orphans" {
            "orphans".to_string()
        } else {
            format!("mod {parent_qn}")
        };
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("  subgraph m_{group_id} [\"{}\"]\n", escape_label(&display)),
        );
        // Deterministic node ordering inside the subgraph by qualified name.
        let mut group_nodes: Vec<&CodemapNode> = groups[parent_qn].iter().copied().collect();
        group_nodes.sort_by(|a, b| {
            a.qualified_name
                .cmp(&b.qualified_name)
                .then_with(|| a.id.cmp(&b.id))
        });
        for node in group_nodes {
            let short = short_node_id(node.id);
            let display_name = node
                .qualified_name
                .rsplit_once("::")
                .map(|(_, tail)| tail.to_string())
                .unwrap_or_else(|| node.qualified_name.clone());
            let class_suffix = if node.is_seed { ":::seed" } else { "" };
            let _ = std::fmt::Write::write_fmt(
                &mut out,
                format_args!(
                    "    n_{short}[\"{}\"]{}\n",
                    escape_label(&display_name),
                    class_suffix
                ),
            );
        }
        out.push_str("  end\n");
    }

    // Edges — sorted by (from_qn, to_qn) for stability; the algorithm
    // already produces them sorted, but a defensive resort costs nothing.
    let mut edges_sorted: Vec<&CodemapEdge> = cm.edges.iter().collect();
    edges_sorted.sort_by(|a, b| {
        let aq = nodes_by_id
            .get(&a.from)
            .map(|n| n.qualified_name.as_str())
            .unwrap_or("");
        let bq = nodes_by_id
            .get(&b.from)
            .map(|n| n.qualified_name.as_str())
            .unwrap_or("");
        aq.cmp(bq)
            .then_with(|| {
                let aq2 = nodes_by_id
                    .get(&a.to)
                    .map(|n| n.qualified_name.as_str())
                    .unwrap_or("");
                let bq2 = nodes_by_id
                    .get(&b.to)
                    .map(|n| n.qualified_name.as_str())
                    .unwrap_or("");
                aq2.cmp(bq2)
            })
            .then_with(|| edge_kind_order(a.kind).cmp(&edge_kind_order(b.kind)))
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.to.cmp(&b.to))
    });

    for edge in edges_sorted {
        let (arrow, label_kind) = match edge.kind {
            EdgeKind::Calls => ("-->", "calls"),
            EdgeKind::Uses => ("-.->", "uses"),
            // Not produced by the current algorithm; if a future version
            // emits them, skip rather than mis-render.
            EdgeKind::Imports | EdgeKind::Contains => continue,
        };
        let from = short_node_id(edge.from);
        let to = short_node_id(edge.to);
        let label = if edge.weight > 1 {
            format!("{label_kind} (×{})", edge.weight)
        } else {
            label_kind.to_string()
        };
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("  n_{from} {arrow}|{}| n_{to}\n", escape_label(&label)),
        );
    }

    out.push_str("  classDef seed fill:#fde68a,stroke:#92400e\n");
    out
}

/// Render a `Codemap` as a hierarchy-indented text outline.
///
/// Format: one line per retained node in pre-order hierarchy traversal order,
/// indented by hierarchy depth (two spaces per level). Live `build_codemap`
/// outputs render directly from `Codemap.outline_order` by exact [`NodeId`];
/// hand-built or deserialized `Codemap`s fall back to walking `Codemap.hierarchy`
/// with kind-aware matching. Seeds are prefixed with `* ` instead of two spaces
/// at their indent level; non-seeds use plain space indent. Each line:
///
/// ```text
/// <indent><qualified_name>  [<item_kind>]  <file>:<line>
/// ```
///
/// `item_kind` falls back to the higher-level `NodeKind` string when the
/// `Option<ItemKind>` is None. The trailing `<file>:<line>` is omitted
/// entirely when neither a file nor a span is recorded. When the line
/// number is available (resolved during `build_codemap` via
/// `OpenedSnapshot::line_to_byte`) the form is `<file>:<line>`. If the
/// node has a span but no line (snapshot-less render, file unreadable,
/// etc.) the form falls back to `<file>@<byte_offset>`.
///
/// When `CodemapNode.snippet` is `Some`, each snippet line is appended
/// under the item, prefixed with `        | ` (8 spaces + `| `) to make
/// the snippet visually distinct from the structural outline.
pub fn render_outline(cm: &Codemap) -> String {
    let mut emitted: HashSet<NodeId> = HashSet::with_capacity(cm.nodes.len());
    let mut out = String::new();
    if !cm.outline_order.is_empty() {
        let nodes_by_id: HashMap<NodeId, &CodemapNode> =
            cm.nodes.iter().map(|n| (n.id, n)).collect();
        for &(id, depth) in &cm.outline_order {
            if let Some(&cn) = nodes_by_id.get(&id)
                && emitted.insert(cn.id)
            {
                emit_outline_node(cn, depth, &mut out);
            }
        }
    } else {
        let mut retained_by_qn: HashMap<&str, Vec<&CodemapNode>> = HashMap::new();
        for node in &cm.nodes {
            retained_by_qn
                .entry(node.qualified_name.as_str())
                .or_default()
                .push(node);
        }
        emit_outline_tree(&cm.hierarchy, 0, &mut out, &retained_by_qn, &mut emitted);
    }
    for cn in &cm.nodes {
        if emitted.insert(cn.id) {
            emit_outline_node(cn, 0, &mut out);
        }
    }
    out
}

fn emit_outline_tree(
    node: &ModuleTreeNode,
    depth: usize,
    out: &mut String,
    retained_by_qn: &HashMap<&str, Vec<&CodemapNode>>,
    emitted: &mut HashSet<NodeId>,
) {
    if let Some(candidates) = retained_by_qn.get(node.qualified_name.as_str())
        && let Some(&cn) = candidates
            .iter()
            .find(|cn| !emitted.contains(&cn.id) && tree_node_matches_codemap_node(node, cn))
    {
        emitted.insert(cn.id);
        emit_outline_node(cn, depth, out);
    }
    for child in &node.children {
        emit_outline_tree(child, depth + 1, out, retained_by_qn, emitted);
    }
}

fn emit_outline_node(cn: &CodemapNode, depth: usize, out: &mut String) {
    let kind_label = cn
        .item_kind
        .map(|k| format!("{k:?}"))
        .unwrap_or_else(|| format!("{:?}", cn.kind));

    // Indent: 2 spaces per depth level. Seed marker replaces the final two
    // spaces with "* " (or prepends "* " at depth 0).
    let indent = "  ".repeat(depth);
    let prefix = if cn.is_seed {
        if depth == 0 {
            "* ".to_string()
        } else {
            format!("{}* ", &indent[..indent.len() - 2])
        }
    } else {
        indent
    };

    let location = match (&cn.file, cn.span, cn.line) {
        (Some(file), _, Some(line)) => format!("  {file}:{line}"),
        (Some(file), Some((start_byte, _)), None) => format!("  {file}@{start_byte}"),
        (Some(file), None, None) => format!("  {file}"),
        _ => String::new(),
    };

    let _ = std::fmt::Write::write_fmt(
        out,
        format_args!("{prefix}{}  [{kind_label}]{location}\n", cn.qualified_name),
    );

    if let Some(snippet) = &cn.snippet {
        for line in snippet.lines() {
            let _ = std::fmt::Write::write_fmt(out, format_args!("        | {line}\n"));
        }
    }
}

fn tree_node_matches_codemap_node(tree: &ModuleTreeNode, cn: &CodemapNode) -> bool {
    match cn.kind {
        NodeKind::Workspace => tree.kind == "Workspace",
        NodeKind::Crate => tree.kind == "Crate",
        NodeKind::Module => tree.kind == "Module",
        NodeKind::ExternalSymbol => tree.kind == "ExternalSymbol",
        NodeKind::Item => {
            if tree.kind != "Item" && !tree.kind.starts_with("Item.") {
                return false;
            }
            match (tree.item_kind.as_deref(), cn.item_kind) {
                (Some(tree_ik), Some(node_ik)) => {
                    tree_ik.strip_prefix("Item.").unwrap_or(tree_ik)
                        == item_kind_display_label(node_ik)
                }
                (None, None) => true,
                _ => false,
            }
        }
    }
}

fn edge_kind_order(kind: EdgeKind) -> u8 {
    match kind {
        EdgeKind::Calls => 0,
        EdgeKind::Uses => 1,
        EdgeKind::Imports => 2,
        EdgeKind::Contains => 3,
    }
}

/// First 8 hex chars of a NodeId — short enough for Mermaid identifiers,
/// long enough to avoid collisions in a max_nodes=500 codemap.
fn short_node_id(nid: NodeId) -> String {
    let bytes = nid.as_bytes();
    let mut s = String::with_capacity(8);
    for b in &bytes[..4] {
        let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{b:02x}"));
    }
    s
}

/// Sanitize a qualified-name fragment for use as a Mermaid identifier.
/// Replaces every char that's not `[A-Za-z0-9_]` with `_`.
fn sanitize_mermaid_id(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out
}

/// Escape characters in a Mermaid label string that would break the
/// `["..."]` form. Only `"` matters in v1.
fn escape_label(s: &str) -> String {
    s.replace('"', "\\\"")
}

#[cfg(test)]
#[path = "../tests/render_tests.rs"]
mod tests;
