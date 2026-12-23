use serde::{Deserialize, Serialize};

/// Stable placeholder cluster id for the later analysis-backed cluster scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ClusterId(#[serde(with = "serde_bytes_16")] [u8; 16]);

impl ClusterId {
    #[must_use]
    pub fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// A cluster marker in the map pane. Empty until the analysis/cluster index is
/// wired in a later wave.
///
/// NOTE (.docs/discover-issues-2.md section 3): this map-pane cluster pin is
/// SEPARATE from the on-demand item-embedding clusters produced by the
/// `discover` cluster mode (`rmc-server` `render_cluster_output`). Discover
/// clusters are not fed into `ClusterPin`s today. When graph-view clustering
/// is implemented, discover's labeled clusters (label + representative +
/// weakest-pair chaining risk) are the intended source for these pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClusterPin {
    id: ClusterId,
    label: String,
}

impl ClusterPin {
    #[must_use]
    pub fn new(id: ClusterId, label: impl Into<String>) -> Self {
        Self {
            id,
            label: label.into(),
        }
    }

    #[must_use]
    pub fn id(&self) -> ClusterId {
        self.id
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }
}

mod serde_bytes_16 {
    use serde::{Deserializer, Serializer, de::Error};

    pub(crate) fn serialize<S: Serializer>(bytes: &[u8; 16], s: S) -> Result<S::Ok, S::Error> {
        serde_bytes::serialize(&bytes[..], s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 16], D::Error> {
        let v: Vec<u8> = serde_bytes::deserialize(d)?;
        if v.len() != 16 {
            return Err(D::Error::custom("ClusterId must be 16 bytes"));
        }
        let mut out = [0u8; 16];
        out.copy_from_slice(&v);
        Ok(out)
    }
}
