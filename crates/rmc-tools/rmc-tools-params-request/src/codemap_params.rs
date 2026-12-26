//! Standalone `build_codemap` endpoint parameter structs.

/// Closed set of codemap renderings `build_codemap` can return (TM-08).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CodemapFormat {
    #[default]
    Json,
    Mermaid,
    Outline,
    All,
}

impl CodemapFormat {
    /// Every accepted value, in the order the allow-list error names them.
    pub const ALL: [Self; 4] = [Self::Json, Self::Mermaid, Self::Outline, Self::All];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Mermaid => "mermaid",
            Self::Outline => "outline",
            Self::All => "all",
        }
    }

    /// Parse a REQUEST value: case/whitespace-insensitive, and an unknown
    /// spelling is an error naming the whole allow-list.
    pub fn parse(value: &str) -> Result<Self, String> {
        let normalized = value.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|format| format.as_str() == normalized)
            .ok_or_else(|| {
                format!("unknown format `{value}`; expected `json` | `mermaid` | `outline` | `all`")
            })
    }
}

impl<'de> serde::Deserialize<'de> for CodemapFormat {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct BuildCodemapParams {
    #[schemars(description = "Workspace root directory.")]
    #[serde(alias = "directory")]
    pub workspace: String,
    #[schemars(
        description = "Task description for BM25+KNN seeds (required unless seed_qualified_names is set)."
    )]
    #[serde(default)]
    pub task_prompt: Option<String>,
    #[schemars(
        description = "Embedding profile (default local-cpu-small; built-in local profiles: local-cpu-small, local-gpu-small, local-qwen3-4b, local-qwen3-8b, or a host-configured custom profile)."
    )]
    #[serde(default)]
    pub embedding_profile: Option<String>,
    #[schemars(description = "Embed all missing items on this call (default false).")]
    #[serde(default)]
    pub allow_full_embed: Option<bool>,
    #[schemars(description = "Explicit qualified seed names (`pub`/`pub(crate)` items).")]
    #[serde(default)]
    pub seed_qualified_names: Option<Vec<String>>,
    #[schemars(description = "Max retained nodes (default 30, cap 500).")]
    #[serde(default)]
    pub max_nodes: Option<usize>,
    #[schemars(description = "BFS depth from seeds (default 3, cap 5).")]
    #[serde(default)]
    pub depth: Option<u8>,
    #[schemars(description = "Max incoming edges per node (default 8).")]
    #[serde(default)]
    pub max_incoming_per_node: Option<usize>,
    #[schemars(
        description = "Embedding rerank policy: no_rerank (default), cached_only, or compute_missing."
    )]
    #[serde(default)]
    pub embedding_policy: Option<String>,
    #[schemars(
        description = "Output format: json (default, compact nodes+edges), mermaid, outline, or all."
    )]
    #[serde(default)]
    pub format: Option<CodemapFormat>,
    #[schemars(description = "Include ~5-line snippets per node (default false).")]
    #[serde(default)]
    pub include_snippets: Option<bool>,
    #[schemars(description = "Include #[cfg(test)] and test-support items (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
}

#[cfg(test)]
#[path = "../tests/codemap_params_tests.rs"]
mod tests;
