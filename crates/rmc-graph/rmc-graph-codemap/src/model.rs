//! Serializable internal/library data model for codemap construction.
//!
//! These types are re-exported from the crate root via `pub use model::*` in
//! `lib.rs` so external paths like `rmc_graph_codemap::Codemap` resolve.
//! For MCP `build_codemap(format="json")` responses, `rmc-tools-codemap`
//! projects `Codemap` into its compact `WireCodemap` wire representation.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use rmc_graph_model::{ItemKind, NodeId, NodeKind};
use rmc_graph_query::model::ModuleTreeNode;
use rmc_graph_roles::RoleFilter;

/// Task-conditioned codemap internal/library model built by `build_codemap`.
///
/// [`NodeId`] fields (`seeds`, `CodemapNode.id`, `CodemapEdge.from`, and
/// `CodemapEdge.to`) serialize as canonical 64-character lowercase hex strings
/// in human-readable formats (JSON) and preserve `NodeId`'s native 32-byte
/// binary encoding in non-human-readable formats (e.g. `bincode`).
/// The MCP `build_codemap(format="json")` tool surface projects this model
/// through `rmc_tools_codemap::WireCodemap` (short unique hex IDs, compact
/// edge tuples, and no duplicated `hierarchy`/`seeds`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Codemap {
    pub prompt: String,
    pub snapshot_id: String,
    pub generated_at_unix: u64,
    #[serde(with = "serde_node_id_vec_hex")]
    pub seeds: Vec<NodeId>,
    pub nodes: Vec<CodemapNode>,
    pub edges: Vec<CodemapEdge>,
    pub hierarchy: ModuleTreeNode,
    pub stats: CodemapStats,
    pub diagnostics: Vec<String>,
    /// Exact `(NodeId, hierarchy_depth)` pre-order recorded by `project_hierarchy`
    /// so `render_outline` binds retained nodes by identity without name/kind
    /// ambiguity. Skipped in serde so wire payloads remain unchanged.
    #[serde(skip)]
    pub(crate) outline_order: Vec<(NodeId, usize)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodemapNode {
    #[serde(with = "serde_node_id_hex")]
    pub id: NodeId,
    pub qualified_name: String,
    pub kind: NodeKind,
    pub item_kind: Option<ItemKind>,
    pub file: Option<String>,
    pub span: Option<(u32, u32)>,
    /// 1-indexed source line of the node's `span.0` byte offset. Matches the
    /// `ChunkContext.line_start` convention. `None` when the file isn't on
    /// disk, when the span is absent, or when the line→byte table lookup
    /// fails for any reason.
    pub line: Option<u32>,
    pub relevance: f32,
    pub is_seed: bool,
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodemapEdge {
    #[serde(with = "serde_node_id_hex")]
    pub from: NodeId,
    #[serde(with = "serde_node_id_hex")]
    pub to: NodeId,
    pub kind: EdgeKind,
    /// Edge multiplicity. v1 deduplicates persisted sites by semantic role.
    pub weight: u32,
}

/// Edge kind. Marked `#[non_exhaustive]` so future variants
/// (`Implements`, `Inherits`, …) are not semver-breaking — `EdgeKind`
/// is part of the MCP tool's serialized JSON output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EdgeKind {
    Calls,
    Uses,
    Imports,
    Contains,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodemapStats {
    pub seed_count: usize,
    pub node_count: usize,
    pub edge_count: usize,
    pub embedded_nodes: usize,
    pub embeddings_computed: usize,
    pub total_ms: u64,
}

/// Caller-tunable knobs. The MCP tool layer translates JSON params into this.
#[derive(Debug, Clone)]
pub struct CodemapOptions {
    pub max_nodes: usize,
    pub depth: u8,
    pub top_k_seeds: usize,
    pub max_incoming_per_node: usize,
    pub embedding_policy: EmbeddingPolicy,
    pub include_snippets: bool,
    pub include_tests: bool,
}

/// Default retained node budget for `build_codemap` when `max_nodes` is omitted
/// (keeps default compact JSON codemaps comfortably under the 4,000-token guard).
pub const DEFAULT_CODEMAP_MAX_NODES: usize = 30;

impl Default for CodemapOptions {
    fn default() -> Self {
        Self {
            max_nodes: DEFAULT_CODEMAP_MAX_NODES,
            depth: 3,
            top_k_seeds: 20,
            max_incoming_per_node: 8,
            embedding_policy: EmbeddingPolicy::NoRerank,
            include_snippets: false,
            include_tests: false,
        }
    }
}

impl CodemapOptions {
    /// Derive the [`RoleFilter`] for retrieval and BFS expansion.
    ///
    /// Excludes only `Test` and `TestSupport` when `include_tests` is `false`
    /// (preserving `Production`, `Unknown`, and `ExampleBench`, since
    /// `build_codemap` exposes no `include_examples` toggle); equals
    /// [`RoleFilter::ALL`] when `include_tests` is `true`.
    #[must_use]
    pub fn role_filter(&self) -> RoleFilter {
        RoleFilter {
            include_tests: self.include_tests,
            include_examples: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingPolicy {
    NoRerank,
    UseCachedOnly,
    ComputeMissing,
}

/// Decode a canonical 64-digit lowercase hex string into a [`NodeId`].
fn decode_node_id_hex<E: serde::de::Error>(text: &str) -> Result<NodeId, E> {
    rmc_graph_model::hex_decode_32(text)
        .map(NodeId::from_raw_bytes)
        .ok_or_else(|| {
            if text.len() != 64 {
                E::custom(format!(
                    "invalid node id: expected 64 lowercase hex digits, got length {}",
                    text.len()
                ))
            } else {
                E::custom("invalid node id: expected 64 lowercase hex digits (0-9, a-f)")
            }
        })
}

/// Serde adapter for [`NodeId`]: 64-char lowercase hex in human-readable
/// formats (JSON), and native 32-byte encoding in binary formats.
mod serde_node_id_hex {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use rmc_graph_model::NodeId;

    use super::decode_node_id_hex;

    pub(super) fn serialize<S: Serializer>(id: &NodeId, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&id.to_hex())
        } else {
            id.serialize(serializer)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<NodeId, D::Error> {
        if deserializer.is_human_readable() {
            let text = String::deserialize(deserializer)?;
            decode_node_id_hex(&text)
        } else {
            NodeId::deserialize(deserializer)
        }
    }
}

#[repr(transparent)]
struct HexNodeId(NodeId);

impl Serialize for HexNodeId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_node_id_hex::serialize(&self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for HexNodeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde_node_id_hex::deserialize(deserializer).map(Self)
    }
}

/// Serde adapter for `Vec<NodeId>`: array of 64-char lowercase hex strings in
/// human-readable formats (JSON), and native `Vec<NodeId>` in binary formats.
mod serde_node_id_vec_hex {
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use rmc_graph_model::NodeId;

    use super::HexNodeId;

    pub(super) fn serialize<S: Serializer>(
        ids: &[NodeId],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable() {
            return ids.serialize(serializer);
        }
        let mut seq = serializer.serialize_seq(Some(ids.len()))?;
        for id in ids {
            seq.serialize_element(&HexNodeId(*id))?;
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<NodeId>, D::Error> {
        if !deserializer.is_human_readable() {
            return Vec::<NodeId>::deserialize(deserializer);
        }
        let items = Vec::<HexNodeId>::deserialize(deserializer)?;
        Ok(items.into_iter().map(|HexNodeId(id)| id).collect())
    }
}

#[cfg(test)]
#[path = "../tests/model-tests.rs"]
mod tests;
