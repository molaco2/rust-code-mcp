//! Indexing primitive parameter structs.

use serde::de::Error as _;

/// Unknown fields are refused (see the `Deserialize` impl): an old client that still sends a unit-input file
/// parameter gets an error naming the server's configuration, not a silent ignore.
#[derive(Debug, schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct BuildHypergraphParams {
    #[schemars(
        description = "Workspace root. The server's host configuration (--unit-inputs / RMC_UNIT_INPUTS, or --legacy-cargo) chooses the build inputs; when they are missing the result is a requires_setup result naming the rmc-input-capture command."
    )]
    pub directory: String,
    #[schemars(
        description = "Force a rebuild even if a snapshot for the current fingerprint already exists"
    )]
    pub force_rebuild: Option<bool>,
    #[schemars(
        description = "Native fact scope: workspace_only or workspace_and_dependencies. Dependency sources remain read-only."
    )]
    pub native_fact_scope: Option<NativeFactScopeParam>,
    #[schemars(description = "Warm up the embedding cache while building the snapshot")]
    pub embed_items: Option<bool>,
    #[schemars(
        description = "Embedding profile for warm-up. Default: local-cpu-small. Use a built-in local profile (local-cpu-small, local-gpu-small, local-qwen3-4b, local-qwen3-8b) or a host-configured custom profile (--embedding-profiles, RMC_EMBEDDING_PROFILES, or ~/.config/rust-code-mcp/embedding_profiles.toml)."
    )]
    pub embedding_profile: Option<String>,
}

impl<'de> serde::Deserialize<'de> for BuildHypergraphParams {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            directory: String,
            force_rebuild: Option<bool>,
            native_fact_scope: Option<NativeFactScopeParam>,
            embed_items: Option<bool>,
            embedding_profile: Option<String>,
        }
        let value = serde_json::Value::deserialize(deserializer)?;
        let fields = Fields::deserialize(&value).map_err(|error| {
            let text = error.to_string();
            D::Error::custom(if text.starts_with("unknown field") {
                format!("{text}. Unit inputs are not a request parameter: the server reads them from its own configuration (--unit-inputs PATH or RMC_UNIT_INPUTS, written by rmc-input-capture)")
            } else { text })
        })?;
        Ok(Self {
            directory: fields.directory,
            force_rebuild: fields.force_rebuild,
            native_fact_scope: fields.native_fact_scope,
            embed_items: fields.embed_items,
            embedding_profile: fields.embedding_profile,
        })
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NativeFactScopeParam {
    WorkspaceOnly,
    WorkspaceAndDependencies,
}

#[cfg(test)]
#[path = "../tests/indexing_params_tests.rs"]
mod tests;
