//! Operational defaults for MCP server startup and automatic work.

use rmc_engine_embeddings::EmbeddingBackend;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Enabling knob for the periodic BM25 background sync loop. Default: OFF (unset).
///
/// While disabled the server never runs periodic BM25 background sync on its own:
/// hypergraph snapshots still auto-prepare process-free on `discover`/`observe` reads,
/// while BM25 refreshes and explicit item embeddings update via `workspace(action="prepare")`.
/// Staleness stays visible regardless: readiness reports `Bm25State::Stale`,
/// `workspace(action="status")` degrades BM25 health, and `discover` attaches a structured
/// diagnostic. Set to `1`/`true`/`yes`/`on` (see [`BACKGROUND_SYNC_ENABLED_VALUES`]) to spawn
/// the `SyncManager` loop, which runs BM25-only fingerprint-gated sync for tracked directories.
pub const BACKGROUND_SYNC_ENV: &str = "RMC_BACKGROUND_SYNC";
/// Case-insensitive values accepted by [`parse_background_sync_env`] to enable background sync.
pub const BACKGROUND_SYNC_ENABLED_VALUES: &str = "1/true/yes/on";
/// Default local CPU embedding profile used for automatic/background operations.
pub const AUTOMATIC_EMBEDDING_PROFILE: &str = "local-cpu-small";

/// Domain salt for default artifact-root identity (M-050 / H-010).
const ARTIFACT_ROOT_IDENTITY_DOMAIN: &[u8] = b"rmc-server-artifact-root-v1";

/// When set non-empty, used as the full server identity directory name under
/// `{data_home}/mcp-rust-code/` instead of hashing package name + launch path.
/// Use this to isolate products that share the same Cargo package (e.g. private
/// vs trunk builds of `rust-code-mcp`).
pub const SERVER_ID_ENV: &str = "RMC_SERVER_ID";

/// Parse the `RMC_BACKGROUND_SYNC` environment value (`1`/`true`/`yes`/`on`, case-insensitive).
pub fn parse_background_sync_env(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return false;
    };

    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// One-line status detail explaining disabled periodic BM25 sync vs. automatic
/// hypergraph preparation, naming the enabling knob so status surfaces stay
/// accurate and consistent with `sync` without reading docs.
pub fn background_sync_disabled_detail() -> String {
    format!(
        "periodic BM25 background sync loop disabled (set {}=1 to enable; sync only tracks directories); hypergraph snapshots auto-prepare process-free on discover/observe reads; BM25 refreshes and explicit embeddings update via workspace(action=\"prepare\")",
        BACKGROUND_SYNC_ENV
    )
}

/// Return the built-in automatic embedding backend (`local-cpu-small`).
pub fn automatic_embedding_backend() -> EmbeddingBackend {
    EmbeddingBackend::from_profile_name(AUTOMATIC_EMBEDDING_PROFILE)
        .expect("built-in automatic embedding profile exists")
}

/// Return the built-in automatic embedding profile name (`local-cpu-small`).
pub fn automatic_embedding_profile_name() -> &'static str {
    AUTOMATIC_EMBEDDING_PROFILE
}

/// Whether this binary was compiled with CUDA-capable embedding features enabled.
pub fn cuda_capable_features_compiled() -> bool {
    rmc_engine_embeddings::CUDA_CAPABLE_FEATURES_COMPILED
}

/// Stable per-build identity for graph + BM25 artifact roots.
///
/// The build identity is independent of the runtime launch path, so moving a
/// binary or launching it through PATH cannot split its data root.
pub fn server_artifact_identity(package: &str, build_identity: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ARTIFACT_ROOT_IDENTITY_DOMAIN);
    hasher.update([0]);
    hasher.update(package.as_bytes());
    hasher.update([0]);
    hasher.update(build_identity.as_bytes());
    let digest = hasher.finalize();
    format!(
        "{package}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

/// Resolve the host data home used by default artifact roots (`XDG_DATA_HOME`,
/// else `$HOME/.local/share`, else `./.local/share`).
pub fn user_data_home() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".local/share"))
        .unwrap_or_else(|| PathBuf::from(".local/share"))
}

/// Default artifact root for one server identity under `data_home`.
///
/// Layout: `{data_home}/mcp-rust-code/{server_identity}/`. Hosts may still pass
/// `--artifact-root` to override. **Migration:** splitting a previously shared
/// root leaves the old tree unused; rebuild graph + BM25 once under the new root.
pub fn default_artifact_root_for_identity(data_home: &Path, server_identity: &str) -> PathBuf {
    data_home.join("mcp-rust-code").join(server_identity)
}

/// Default graph + BM25 root for this stable build identity (R-style isolation).
///
/// Honors [`SERVER_ID_ENV`] when set non-empty; otherwise uses
/// [`server_artifact_identity`].
pub fn default_artifact_root(package: &str, build_identity: &str) -> PathBuf {
    let identity = match std::env::var(SERVER_ID_ENV) {
        Ok(id) if !id.trim().is_empty() => id.trim().to_string(),
        _ => server_artifact_identity(package, build_identity),
    };
    default_artifact_root_for_identity(&user_data_home(), &identity)
}

#[cfg(test)]
#[path = "../tests/defaults_tests.rs"]
mod tests;
