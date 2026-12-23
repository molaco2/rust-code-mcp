use crate::params::StructuralRole;
use serde::Serialize;

#[path = "discover_candidates.rs"]
pub mod candidates;
#[path = "discover_declarations.rs"]
pub mod declarations;
#[path = "discover_model.rs"]
pub mod model;
#[path = "discover_response.rs"]
pub mod response;
pub use model::*;

pub const DISCOVER_PREVIEW_MAX_LINES: usize = 3;
pub const DISCOVER_PREVIEW_MAX_CHARS: usize = 480;

fn is_false(value: &bool) -> bool {
    !*value
}

/// Readiness as states, not prose: one word per index plus the response-level `setup_action`.
#[derive(Debug, Serialize)]
pub struct CompactReadiness {
    pub hypergraph: IndexState,
    pub bm25_chunks: IndexState,
    pub item_embeddings: IndexState,
}

pub fn structural_role_name(role: StructuralRole) -> &'static str {
    match role {
        StructuralRole::DeadPub => "dead_pub",
        StructuralRole::MutStatic => "mut_static",
        StructuralRole::MissingDocs => "missing_docs",
        StructuralRole::MissingRequiredDerive => "missing_required_derive",
        StructuralRole::Recursion => "recursion",
        StructuralRole::PubUsePubType => "pub_use_pub_type",
        StructuralRole::Unsafe => "unsafe",
        StructuralRole::UnboundedChannel => "unbounded_channel",
        StructuralRole::FunctionBodyPattern => "function_body_pattern",
    }
}

#[cfg(test)]
pub use rmc_tools_test_support::discover_support as test_support;

#[cfg(test)]
use self::candidates::candidate_from_finding;
#[cfg(test)]
use rmc_graph_model::ItemKind;
#[cfg(test)]
use rmc_graph_similarity::DEFAULT_MAX_SCORED_PAIRS;
