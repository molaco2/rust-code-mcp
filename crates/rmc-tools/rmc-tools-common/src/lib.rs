//! Shared graph read contracts and pure response services.

pub use rmc_tools_params_core::response_shape;
pub use rmc_tools_params_request as params;
pub mod audit_filters;
/// On-point slice 6a: the one declaration renderer (signature, visibility) of both tools.
pub mod declaration;
/// On-point slice 6a: the `discover` cursor, bound to its snapshot and request.
pub mod list_cursor;
pub mod native_fact_reads;
pub mod response;
pub mod source_lines;
pub mod source_preview;
/// On-point walk fix: the workspace source roots as the starts of index-free Rust scans.
pub mod source_roots;
/// On-point slice 2: the one stale marker of `discover` and `observe`.
pub mod stale_answer;
pub mod unresolved_gap_hint;
/// On-point slice 6a: the one error shape of `discover` and `observe`.
pub mod wire_errors;
/// On-point slice 6a: envelope v2, the one response shape of `discover` and `observe`.
pub mod wire_shape;
/// On-point output format: the one text rule of every tool result (indented JSON, source text
/// in blocks of its own).
pub mod wire_text;
pub mod graph {
    pub use crate::response::with_session_freshness;
}
