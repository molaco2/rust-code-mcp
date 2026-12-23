//! Mode-aware default page limits for `discover` requests (Issue 41).
//!
//! Keeps default/lean `discover` responses under the 4,000-token guard across
//! Tier M/L/XL workspaces while preserving explicit `limit` opt-in and cursor
//! pagination unchanged.

use crate::params::{ByContentKind, DiscoverRequest, ListPaginationParams};
use crate::response::{DEFAULT_LIST_LIMIT, ListPage, list_page};
use rmc_tools_discover_structure::discover::workspace_summary;

/// Default page limit for dense candidate/row `discover` modes (`by_content`
/// text/semantic/exact_literal, `similar_to`, `by_signature`, `by_attribute`,
/// `list_contents`, `structural_summary(crate_edges)`).
pub const DISCOVER_DENSE_DEFAULT_LIMIT: usize = 20;

/// Default page limit for high-density multi-field `discover` modes
/// (`by_content(hybrid)`, `cluster`, `structural`).
pub const DISCOVER_HIGH_DENSITY_DEFAULT_LIMIT: usize = 15;

/// Return the default page limit for `request` when top-level `limit` is omitted.
#[must_use]
pub fn default_discover_limit(request: &DiscoverRequest) -> usize {
    match request {
        DiscoverRequest::WorkspaceOverview(_) | DiscoverRequest::Lookup(_) => DEFAULT_LIST_LIMIT,
        DiscoverRequest::ByContent(params) => match params.kind {
            ByContentKind::Hybrid => DISCOVER_HIGH_DENSITY_DEFAULT_LIMIT,
            ByContentKind::Text | ByContentKind::Semantic | ByContentKind::ExactLiteral => {
                DISCOVER_DENSE_DEFAULT_LIMIT
            }
        },
        DiscoverRequest::Cluster(_) | DiscoverRequest::Structural(_) => {
            DISCOVER_HIGH_DENSITY_DEFAULT_LIMIT
        }
        DiscoverRequest::SimilarTo(_)
        | DiscoverRequest::BySignature(_)
        | DiscoverRequest::ByAttribute(_)
        | DiscoverRequest::ListContents(_) => DISCOVER_DENSE_DEFAULT_LIMIT,
        DiscoverRequest::StructuralSummary(params) => {
            workspace_summary::structural_summary_default_limit(params.role)
        }
    }
}

/// The most rows that one page of a vector mode (`cluster`, `similar_to`) returns, the same
/// maximum as an `observe` list page (2026-12-14, v7 run p7-v7-11-T: `limit: 20000` gave `cluster`
/// pages of 13 to 15 MB each). A larger `limit` is clamped with a `request_notice`; the cursor
/// pages the rest.
pub const DISCOVER_VECTOR_MAX_LIMIT: usize = 512;

/// The page-size maximum of `request`, when its mode has one.
#[must_use]
pub fn discover_max_limit(request: &DiscoverRequest) -> Option<usize> {
    matches!(
        request,
        DiscoverRequest::Cluster(_) | DiscoverRequest::SimilarTo(_)
    )
    .then_some(DISCOVER_VECTOR_MAX_LIMIT)
}

/// Resolve the effective [`ListPage`] for `request`, applying
/// [`default_discover_limit`] when `pagination.limit` is `None`, preserving an explicit `limit`
/// up to the mode's maximum ([`discover_max_limit`]), and clamping a larger one.
#[must_use]
pub fn discover_page(request: &DiscoverRequest, pagination: &ListPaginationParams) -> ListPage {
    discover_page_clamped(request, pagination).0
}

/// [`discover_page`] and, when it clamped the sent `limit`, the `(requested, applied)` pair for
/// the request's `request_notice`.
#[must_use]
pub fn discover_page_clamped(
    request: &DiscoverRequest,
    pagination: &ListPaginationParams,
) -> (ListPage, Option<(usize, usize)>) {
    match request {
        DiscoverRequest::StructuralSummary(params) => (
            workspace_summary::structural_summary_page(params.role, pagination),
            None,
        ),
        _ => {
            let mut page = list_page(pagination);
            if pagination.limit.is_none() {
                page.limit = default_discover_limit(request);
            }
            let mut clamped = None;
            if let Some(max) = discover_max_limit(request)
                && page.limit > max
            {
                clamped = Some((page.limit, max));
                page.limit = max;
            }
            (page, clamped)
        }
    }
}

#[cfg(test)]
#[path = "../tests/discover_limits-tests.rs"]
mod tests;
