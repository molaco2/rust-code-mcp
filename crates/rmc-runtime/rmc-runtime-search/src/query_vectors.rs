//! A query-vector cache in the artifact root (knn-eval step 0).
//!
//! A semantic or hybrid `by_content` call, and `build_codemap`, embed the query text once per
//! call: one provider request for a metered profile. The item vectors are already cached in the
//! snapshot, but the query vector was not. This store keeps it, so the same text with the same
//! embedder never asks the provider twice, across calls and across server restarts.
//!
//! Layout, below the artifact root:
//!
//! ```text
//! query-vectors/<embedder key>/<query key>.f32
//! ```
//!
//! - `<embedder key>`: the first 16 hex digits of SHA-256 over the embedder identity
//!   (`EmbeddingBackend::identity`: runtime, model, dimension, input types).
//! - `<query key>`: SHA-256 over the identity and the exact query text.
//!
//! A file is a short text header, a blank line, then the vector as little-endian `f32`:
//!
//! ```text
//! rmc-query-vector v1
//! identity: <embedder identity>
//! query: <query key>
//! dim: <n>
//!
//! <n * 4 bytes>
//! ```
//!
//! A load checks the header against the request, so another model, profile or text never
//! answers. The store is best-effort: a failed read is a miss, and a failed write is logged and
//! dropped. Two writers of the same key publish the same bytes; the atomic rename keeps either.

use rmc_graph_model::NodeId;
use rmc_graph_similarity::QueryVectorCache;
use rmc_workspace_fs::{ArtifactFs, ArtifactRel};

/// The artifact directory of the query vectors.
pub const QUERY_VECTOR_DIR: &str = "query-vectors";
const MAGIC: &str = "rmc-query-vector v1";
/// A file is a few KiB for every real dimension; refuse anything larger on read.
const MAX_FILE_BYTES: usize = 256 * 1024;

/// The query-vector cache of one artifact root.
#[derive(Clone)]
pub struct ArtifactQueryVectors {
    root: ArtifactFs,
}

impl ArtifactQueryVectors {
    pub fn new(root: ArtifactFs) -> Self {
        Self { root }
    }

    /// The artifact-relative directory and file of one key.
    pub fn key_paths(embedder_identity: &str, query: &str) -> (String, String) {
        let embedder_key = NodeId::from_components(&[embedder_identity]).to_hex();
        let dir = format!("{QUERY_VECTOR_DIR}/{}", &embedder_key[..16]);
        let query_key = query_key(embedder_identity, query);
        let file = format!("{dir}/{query_key}.f32");
        (dir, file)
    }

    fn try_load(&self, embedder_identity: &str, query: &str) -> Option<Vec<f32>> {
        let (_, file) = Self::key_paths(embedder_identity, query);
        let rel = ArtifactRel::new(&file).ok()?;
        self.root.stat_optional(&rel).ok()??;
        let bytes = self
            .root
            .read_bounded(&rel, MAX_FILE_BYTES)
            .ok()?
            .into_bytes();
        decode(&bytes, embedder_identity, &query_key(embedder_identity, query))
    }

    fn try_store(&self, embedder_identity: &str, query: &str, vector: &[f32]) -> anyhow::Result<()> {
        let (dir, file) = Self::key_paths(embedder_identity, query);
        self.root.mkdir_all(&ArtifactRel::new(&dir)?)?;
        let bytes = encode(embedder_identity, &query_key(embedder_identity, query), vector);
        self.root
            .publish_small_file_atomic(&ArtifactRel::new(&file)?, &bytes)?;
        Ok(())
    }
}

impl QueryVectorCache for ArtifactQueryVectors {
    fn load(&self, embedder_identity: &str, query: &str) -> Option<Vec<f32>> {
        self.try_load(embedder_identity, query)
    }

    fn store(&self, embedder_identity: &str, query: &str, vector: &[f32]) {
        if let Err(error) = self.try_store(embedder_identity, query, vector) {
            tracing::debug!(%error, "query-vector cache: store dropped");
        }
    }
}

/// SHA-256 over the embedder identity and the exact query text, as hex.
fn query_key(embedder_identity: &str, query: &str) -> String {
    NodeId::from_components(&[embedder_identity, query]).to_hex()
}

/// The bytes of one cache file.
pub fn encode(embedder_identity: &str, query_key: &str, vector: &[f32]) -> Vec<u8> {
    let mut bytes = format!(
        "{MAGIC}\nidentity: {embedder_identity}\nquery: {query_key}\ndim: {}\n\n",
        vector.len()
    )
    .into_bytes();
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// The vector of one cache file, when its header names this identity and this query key and its
/// body holds exactly `dim` finite values.
pub fn decode(bytes: &[u8], embedder_identity: &str, query_key: &str) -> Option<Vec<f32>> {
    let split = bytes.windows(2).position(|pair| pair == b"\n\n")?;
    let header = std::str::from_utf8(&bytes[..split]).ok()?;
    let body = &bytes[split + 2..];
    let mut lines = header.lines();
    if lines.next()? != MAGIC {
        return None;
    }
    if lines.next()?.strip_prefix("identity: ")? != embedder_identity {
        return None;
    }
    if lines.next()?.strip_prefix("query: ")? != query_key {
        return None;
    }
    let dim: usize = lines.next()?.strip_prefix("dim: ")?.parse().ok()?;
    if lines.next().is_some() || dim == 0 || body.len() != dim * 4 {
        return None;
    }
    let vector: Vec<f32> = body
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();
    vector.iter().all(|value| value.is_finite()).then_some(vector)
}

#[cfg(test)]
#[path = "../tests/query_vectors_tests.rs"]
mod tests;
