//! Output mode selection, `--dry-run` preview rendering, and TTY/pipe dispatch.

use std::time::Duration;

use serde_json::{Value, json};

use crate::format::{format_diagnostics, present};
use crate::request::ToolRequest;
use crate::state::Extracted;

/// Requested output presentation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Content,
    Plain,
    Raw,
    DryRun,
}

/// Typed rendering options (replaces multi-`bool` argument lists).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderOpts {
    pub(crate) mode: OutputMode,
    pub(crate) is_tty: bool,
    pub(crate) quiet: bool,
    pub(crate) verbose: bool,
    pub(crate) color: bool,
}

/// Rendered stdout and optional stderr text for one command execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rendered {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Renders an offline `--dry-run` request preview with zero server calls.
#[must_use]
pub(crate) fn render_preview(request: &ToolRequest, opts: &RenderOpts) -> Rendered {
    let mut payload = json!({ "tool": request.tool, "arguments": request.arguments });
    if !request.derived.is_empty() {
        payload["derived"] = json!(request.derived);
    }
    let stdout = format!(
        "{}\n",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into())
    );
    let stderr = if opts.quiet {
        String::new()
    } else {
        let filled = if request.derived.is_empty() {
            "none".into()
        } else {
            request.derived.join(", ")
        };
        format!(
            "-- {} · dry run · not sent · filled {filled}\n",
            request.tool
        )
    };
    Rendered { stdout, stderr }
}

/// Dispatches TTY, `--plain`, verbatim pipe, and `--raw` output modes.
#[must_use]
pub(crate) fn render_outcome(
    tool: &str,
    result: &Value,
    ext: &Extracted,
    elapsed: Duration,
    opts: &RenderOpts,
) -> Rendered {
    let stdout = match opts.mode {
        OutputMode::Raw => {
            let mut body = serde_json::to_string_pretty(result).unwrap_or_else(|_| "{}".to_owned());
            body.push('\n');
            body
        }
        OutputMode::Plain => present(
            tool,
            result,
            ext,
            &RenderOpts {
                color: false,
                ..*opts
            },
        ),
        OutputMode::Content if opts.is_tty => present(tool, result, ext, opts),
        OutputMode::Content | OutputMode::DryRun => render_content(result),
    };
    let mut stderr = format_diagnostics(ext, opts.verbose);
    if !opts.quiet {
        stderr.push_str(&format!("-- {tool} · {}ms\n", elapsed.as_millis()));
    }
    Rendered { stdout, stderr }
}

/// Extracts and concatenates MCP `content[].text` blocks verbatim for pipes.
#[must_use]
pub(crate) fn render_content(result: &Value) -> String {
    let Some(items) = result.get("content").and_then(Value::as_array) else {
        let mut s = serde_json::to_string_pretty(result).unwrap_or_else(|_| "{}".to_owned());
        s.push('\n');
        return s;
    };
    let mut out = String::new();
    for item in items {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "../tests/render-tests.rs"]
mod tests;
