//! Declaration-gap hints for unresolved qualified names (Issue 05-B).

use rmc_graph_model::{Node, NodeId, NodeKind, ResolutionGapKind};
use rmc_graph_query::declaration_completeness::{
    DeclarationCompleteness, DeclarationGapRow, DeclarationScope,
};
use rmc_graph_query::prelude::SnapshotDeclarationCompletenessExt;
use rmc_graph_query::semantic_facts::SemanticReadLimits;
use rmc_graph_store::OpenedSnapshot;
use rmcp::ErrorData as McpError;
use serde::Serialize;

const MAX_READ_ROWS: usize = 256;
const MAX_SAMPLE_FILES: usize = 5;

/// Diagnostic hint attached when an unresolved path sits inside a scope with declaration gaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnresolvedDeclarationGapHint {
    pub hint: &'static str,
    pub scope: String,
    pub gap_count: usize,
    pub macro_gap_count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_files: Vec<String>,
    pub guidance: String,
}

impl UnresolvedDeclarationGapHint {
    /// Append guidance to `error.message` and insert this hint under `data.declaration_gap_hint`.
    pub fn attach_to_error(&self, error: &mut McpError) {
        error.message.to_mut().push_str("; ");
        error.message.to_mut().push_str(&self.guidance);
        if let Some(serde_json::Value::Object(data)) = error.data.as_mut()
            && let Ok(value) = serde_json::to_value(self)
        {
            data.insert("declaration_gap_hint".to_owned(), value);
        }
    }
}

/// True when a declaration gap originates from macro expansion or `include!`.
#[must_use]
pub fn is_macro_declaration_gap(reason: &ResolutionGapKind) -> bool {
    matches!(
        reason,
        ResolutionGapKind::GeneratedMacro | ResolutionGapKind::IncludeMacro
    )
}

/// Inspect declaration completeness of the longest existing module/crate prefix of `name`.
#[must_use]
pub fn unresolved_declaration_gap_hint(
    snap: &OpenedSnapshot,
    name: &str,
) -> Option<UnresolvedDeclarationGapHint> {
    let trimmed = name.trim().trim_start_matches("::");
    let (scope, scopes) = resolve_prefix_scopes(snap, trimmed)?;
    let limits = SemanticReadLimits {
        max_rows: MAX_READ_ROWS,
        ..SemanticReadLimits::default()
    };
    let results = snap.declaration_completeness_each(&scopes, limits).ok()?;
    let leaf = trimmed
        .rsplit("::")
        .find(|seg| !seg.is_empty())
        .unwrap_or(trimmed);
    summarize_completeness(scope, leaf, &results)
}

fn resolve_prefix_scopes(
    snap: &OpenedSnapshot,
    trimmed: &str,
) -> Option<(String, Vec<DeclarationScope>)> {
    let mut cur = trimmed;
    while let Some((prefix, _)) = cur.rsplit_once("::") {
        cur = prefix;
        if prefix.is_empty() {
            continue;
        }
        let nodes = snap
            .lookup_all_by_qualified_name(prefix)
            .unwrap_or_default();
        let scopes = scopes_from_nodes(&nodes).or_else(|| {
            let (id, node) = snap.lookup_by_qualified_name(prefix).ok().flatten()?;
            scopes_from_nodes(&[(id, node)])
        });
        if let Some(scopes) = scopes {
            return Some((prefix.to_owned(), scopes));
        }
    }
    None
}

fn scopes_from_nodes(nodes: &[(NodeId, Node)]) -> Option<Vec<DeclarationScope>> {
    let (mut crates, mut modules) = (Vec::new(), Vec::new());
    for (id, node) in nodes {
        match node.kind {
            NodeKind::Crate => crates.push(DeclarationScope::Compilation(*id)),
            NodeKind::Module => modules.push(DeclarationScope::Module(*id)),
            _ => {}
        }
    }
    if !crates.is_empty() {
        Some(crates)
    } else {
        (!modules.is_empty()).then_some(modules)
    }
}

fn summarize_completeness(
    scope: String,
    leaf: &str,
    results: &[DeclarationCompleteness],
) -> Option<UnresolvedDeclarationGapHint> {
    let mut rows: Vec<&DeclarationGapRow> = Vec::new();
    let mut max_scope_gaps = 0usize;
    for result in results {
        if let DeclarationCompleteness::Incomplete {
            gaps, total_gaps, ..
        } = result
        {
            max_scope_gaps = max_scope_gaps.max(*total_gaps);
            rows.extend(gaps.iter());
        }
    }
    if max_scope_gaps == 0 && rows.is_empty() {
        return None;
    }
    rows.sort();
    rows.dedup_by(|a, b| a.path == b.path && a.span == b.span && a.reason == b.reason);
    let gap_count = rows.len().max(max_scope_gaps);
    let macro_gap_count = rows
        .iter()
        .filter(|row| is_macro_declaration_gap(&row.reason))
        .count();
    let sample_files = collect_sample_files(&rows);
    let (hint, detail) = if macro_gap_count > 0 {
        (
            "macro_expansion_gap_possible",
            format!(" ({macro_gap_count} from macros); `{leaf}` may be macro-generated"),
        )
    } else {
        (
            "declarations_incomplete",
            format!("; `{leaf}` may be in a dropped declaration"),
        )
    };
    let guidance = format!(
        "scope `{scope}` has {gap_count} declaration gap(s){detail} — verify with workspace(action=\"search\", query=\"{leaf}\")"
    );
    Some(UnresolvedDeclarationGapHint {
        hint,
        scope,
        gap_count,
        macro_gap_count,
        sample_files,
        guidance,
    })
}

/// A declaration that the build dropped (a declaration gap) and that overlaps a file range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DroppedDeclaration {
    pub file: String,
    pub line_start: u32,
    pub line_end: u32,
    pub reason: String,
}

impl DroppedDeclaration {
    /// One sentence for an error detail: the lines, the reason, and what to send instead.
    #[must_use]
    pub fn guidance(&self) -> String {
        format!(
            "the build dropped the declaration at {}:{}-{} ({}), so the code inside it has no graph node; target an item outside it, or search its text with by_content (kind hybrid or text)",
            self.file, self.line_start, self.line_end, self.reason
        )
    }
}

/// The dropped declaration of `file`'s module(s) that overlaps `[byte_start, byte_end]`, if any.
///
/// A range inside one has no graph node: no item, and in an out-of-line module file no module
/// span either (2026-12-14, v7 run p6b-v7-07-T #97/#98: an `impl SuperWidget for HeaderPart`
/// block dropped as `unresolved_path`, so a `similar_to` file-range anchor on its method found
/// nothing and said only "no graph item or module encloses"). The modules are found through the
/// file's own items; a file whose every item was dropped gives `None`.
#[must_use]
pub fn dropped_declaration_at(
    snap: &OpenedSnapshot,
    file: &str,
    byte_start: u32,
    byte_end: u32,
) -> Option<DroppedDeclaration> {
    const MAX_MODULES: usize = 4;
    let rtxn = snap.read_txn().ok()?;
    let mut modules: Vec<NodeId> = Vec::new();
    for &(_, _, id) in snap.span_index().get(file)? {
        let mut current = Some(id);
        for _ in 0..16 {
            let Some(id) = current else { break };
            let Some(node) = snap.node(&rtxn, id).ok().flatten() else {
                break;
            };
            if node.kind == NodeKind::Module {
                if !modules.contains(&id) {
                    modules.push(id);
                }
                break;
            }
            current = node.parent_id;
        }
        if modules.len() >= MAX_MODULES {
            break;
        }
    }
    drop(rtxn);
    if modules.is_empty() {
        return None;
    }
    let scopes: Vec<DeclarationScope> = modules.into_iter().map(DeclarationScope::Module).collect();
    let limits = SemanticReadLimits {
        max_rows: MAX_READ_ROWS,
        ..SemanticReadLimits::default()
    };
    let results = snap.declaration_completeness_each(&scopes, limits).ok()?;
    let rows: Vec<(u32, u32, &DeclarationGapRow)> = results
        .iter()
        .filter_map(|result| match result {
            DeclarationCompleteness::Incomplete { gaps, .. } => Some(gaps),
            _ => None,
        })
        .flatten()
        .filter(|row| row.path.as_deref() == Some(file))
        .filter_map(|row| row.span.map(|(start, end)| (start, end, row)))
        .collect();
    // A gap that overlaps the range; else the last gap before it with no kept item between
    // (a gap can name only the head of a declaration, such as its attribute).
    let item_starts: Vec<u32> = snap
        .span_index()
        .get(file)
        .map(|spans| spans.iter().map(|&(start, _, _)| start).collect())
        .unwrap_or_default();
    let (start, end, row) = rows
        .iter()
        .find(|(start, end, _)| *start <= byte_end && *end >= byte_start)
        .or_else(|| {
            rows.iter()
                .filter(|(start, _, _)| *start <= byte_start)
                .max_by_key(|(start, _, _)| *start)
                .filter(|(start, _, _)| {
                    !item_starts
                        .iter()
                        .any(|item| item > start && *item <= byte_start)
                })
        })
        .copied()?;
    let (line_start, line_end) = snap
        .line_to_byte(file)
        .ok()
        .and_then(|starts| crate::source_lines::line_range(&starts, start, end))
        .unwrap_or((0, 0));
    Some(DroppedDeclaration {
        file: file.to_owned(),
        line_start,
        line_end,
        reason: serde_json::to_value(&row.reason)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", row.reason)),
    })
}

fn collect_sample_files(rows: &[&DeclarationGapRow]) -> Vec<String> {
    let mut files = Vec::new();
    for want_macro in [true, false] {
        for row in rows {
            if files.len() >= MAX_SAMPLE_FILES {
                break;
            }
            if is_macro_declaration_gap(&row.reason) == want_macro
                && let Some(path) = row.path.as_deref()
                && !files.iter().any(|seen| seen == path)
            {
                files.push(path.to_owned());
            }
        }
    }
    files
}

#[cfg(test)]
#[path = "../tests/unresolved_gap_hint-tests.rs"]
mod tests;
