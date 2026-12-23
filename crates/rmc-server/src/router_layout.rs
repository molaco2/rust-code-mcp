//! The text layout of a tool result.
//!
//! On-point output format: every tool of the server sends its result in one text rule, defined
//! once in `rmc_tools_common::wire_text`: indented JSON, two spaces; an array of a few short
//! scalars, such as a byte `span` `[94, 288]` or `namespaces` `["type", "value"]`, on the line of
//! its key; and source text (a `show_body` body, a `workspace read` content) in a plain-text
//! block of its own, after the JSON. [`compact_short_arrays`] is the router's entry to that rule
//! for the results that do not go through `canonical_envelope`.

use rmcp::model::CallToolResult;

/// `result` written by the one text rule (`rmc_tools_common::wire_text::render_result`).
pub(crate) fn compact_short_arrays(result: CallToolResult) -> CallToolResult {
    rmc_tools_common::wire_text::render_result(result)
}

/// The text with its short scalar arrays on one line, or `None` when the text is not indented
/// JSON or has no such array (`rmc_tools_common::wire_text::compact_short_arrays_in_text`).
#[cfg(test)]
pub(crate) fn compact_short_arrays_in_text(text: &str) -> Option<String> {
    rmc_tools_common::wire_text::compact_short_arrays_in_text(text)
}

#[cfg(test)]
#[path = "../tests/router_layout_tests.rs"]
mod tests;
