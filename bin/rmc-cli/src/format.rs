//! Four-primitive terminal formatter honoring `NO_COLOR` and verbatim pipe
//! parity.

use serde_json::Value;

use crate::render::{RenderOpts, render_content};
use crate::state::{Extracted, RefTarget};

/// Formats an MCP tool response using 4 universal primitives (text block, rows,
/// hints, fallback).
#[must_use]
pub(crate) fn present(tool: &str, result: &Value, ext: &Extracted, opts: &RenderOpts) -> String {
    let mut out = String::new();
    if let Some(block) = ext.text_block.as_deref() {
        out.push_str(block);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    } else if !ext.rows.is_empty() {
        format_rows(&ext.rows, opts.color, &mut out);
    } else {
        out.push_str(&render_content(result));
    }
    if ext.stale {
        out.push_str("warning: answered from a stale snapshot\n");
    }
    if opts.is_tty && has_graph_refusal(&ext.diagnostics) {
        out.push_str("hint: graph unavailable; try index-free `rmc workspace files|read|search`\n");
    }
    if opts.is_tty {
        if ext.next_page.is_some() {
            out.push_str(&format!("next: rmc {tool} --next\n"));
        } else if !ext.rows.is_empty() {
            let cmd = if tool == "workspace" {
                "rmc workspace read @1"
            } else {
                "rmc observe show-body @1"
            };
            out.push_str(&format!("next: {cmd}\n"));
        }
    }
    out
}

/// Formats server diagnostics for stderr under `--verbose` or stale warnings.
#[must_use]
pub(crate) fn format_diagnostics(ext: &Extracted, verbose: bool) -> String {
    if ext.diagnostics.is_empty() || (!verbose && !ext.stale) {
        return String::new();
    }
    let mut out = String::new();
    for msg in &ext.diagnostics {
        out.push_str("note: ");
        out.push_str(msg);
        out.push('\n');
    }
    out
}

fn format_rows(rows: &[RefTarget], color: bool, out: &mut String) {
    let mut last_section: Option<&str> = None;
    for (idx, row) in rows.iter().enumerate() {
        if row.section.as_deref() != last_section {
            last_section = row.section.as_deref();
            if let Some(sec) = last_section {
                out.push_str(&format!("[{sec}]\n"));
            }
        }
        let handle = format!("@{}", idx + 1);
        let primary = row
            .qualified_name
            .as_deref()
            .or(row.file.as_deref())
            .or(row.node_id.as_deref())
            .unwrap_or("<item>");
        let loc = match (row.file.as_deref(), row.line_start, row.line_end) {
            (Some(f), Some(s), Some(e)) if e > s => format!("  {f}:{s}-{e}"),
            (Some(f), Some(s), _) => format!("  {f}:{s}"),
            (Some(f), None, _) if row.qualified_name.is_some() => format!("  {f}"),
            _ => String::new(),
        };
        let label = row
            .label
            .as_deref()
            .map(|l| format!("  {}", l.trim()))
            .unwrap_or_default();
        if color {
            out.push_str(&format!(
                "\x1b[1;36m{handle:<4}\x1b[0m {primary}{loc}{label}\n"
            ));
        } else {
            out.push_str(&format!("{handle:<4} {primary}{loc}{label}\n"));
        }
    }
}

fn has_graph_refusal(diags: &[String]) -> bool {
    diags.iter().any(|d| {
        d.contains("requires_hypergraph")
            || d.contains("read_freshness_refusal")
            || d.contains("setup_required")
    })
}

#[cfg(test)]
#[path = "../tests/format-tests.rs"]
mod tests;
