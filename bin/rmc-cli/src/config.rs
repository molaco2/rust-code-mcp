//! User-owned `config.json` loader, profile aliases, and 4-tier precedence.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use serde::{Deserialize, Deserializer};

use crate::cli::GlobalOpts;

/// Default configuration filename inside `$XDG_CONFIG_HOME/rmc-cli/`.
pub(crate) const CONFIG_FILE: &str = "config.json";

const DEFAULT_TIMEOUT_SECS: u64 = 300;
const DEFAULT_PROFILE: &str = "openrouter-voyage-code-4";

/// Provenance of a resolved runtime setting for `--verbose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueSource {
    FlagOrEnv,
    WorkspaceConfig,
    UserConfig,
    Default,
}

impl ValueSource {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::FlagOrEnv => "flag/env",
            Self::WorkspaceConfig => "workspace config",
            Self::UserConfig => "user config",
            Self::Default => "default",
        }
    }
}

/// Shared user/workspace config keys (`deny_unknown_fields`, rejects trust
/// keys).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScopeConfig {
    pub(crate) artifact_root: Option<PathBuf>,
    pub(crate) timeout: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_opt")]
    pub(crate) profile: Option<Option<String>>,
    pub(crate) search_kind: Option<String>,
    pub(crate) no_state: Option<bool>,
    pub(crate) persist_queries: Option<bool>,
}

/// Top-level user configuration schema (`deny_unknown_fields`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserConfig {
    #[serde(flatten)]
    pub(crate) defaults: ScopeConfig,
    #[serde(default)]
    pub(crate) workspaces: BTreeMap<PathBuf, ScopeConfig>,
}

/// Validated runtime settings merged across CLI, env, workspace, and user
/// config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedConfig {
    pub(crate) workspace: PathBuf,
    pub(crate) server: Option<PathBuf>,
    pub(crate) artifact_root: Option<PathBuf>,
    pub(crate) artifact_source: ValueSource,
    pub(crate) timeout: Duration,
    pub(crate) profile: Option<String>,
    pub(crate) profile_source: ValueSource,
    pub(crate) search_kind: String,
    pub(crate) no_state: bool,
    pub(crate) persist_queries: bool,
    pub(crate) save: Option<PathBuf>,
}

/// Typed configuration loading and validation errors.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error("failed to read config '{path}': {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("invalid config '{path}': {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("invalid timeout '{0}': must be >= 1 second")]
    InvalidTimeout(u64),
    #[error("invalid search_kind '{0}': expected text, semantic, hybrid, or exact_literal")]
    InvalidSearchKind(String),
}

/// Maps short human-friendly profile aliases to built-in server profile names.
#[must_use]
pub(crate) fn resolve_profile_alias(raw: &str) -> String {
    match raw {
        "voyage" => "openrouter-voyage-code-4",
        "local-cpu" | "cpu" => "local-cpu-small",
        "local-gpu" | "gpu" => "local-gpu-small",
        "qwen4" => "local-qwen3-4b",
        "qwen8" => "local-qwen3-8b",
        "openrouter-qwen8" => "openrouter-qwen3-8b",
        "oai" | "openai" => "openrouter-text-embedding-3-large",
        other => other,
    }
    .to_owned()
}

/// Loads optional `config.json` and resolves 4-tier settings without mutating
/// env.
pub(crate) fn load_and_resolve(
    global: &GlobalOpts,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, ConfigError> {
    let workspace = anchor(cwd, global.workspace.as_deref().unwrap_or(Path::new(".")));
    let (cfg, cfg_dir) = read_user_config(env)?;
    let ws = find_ancestor_scope(&workspace, &cfg.workspaces, &cfg_dir, env);
    let d = &cfg.defaults;
    let (artifact_root, artifact_source) = resolve_artifact(global, d, ws, cwd, &cfg_dir, env);
    let secs = global
        .timeout
        .or_else(|| ws.and_then(|s| s.timeout))
        .or(d.timeout)
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    if secs == 0 {
        return Err(ConfigError::InvalidTimeout(0));
    }
    let (profile, profile_source) = resolve_profile(global, d, ws);
    let search_kind = ws
        .and_then(|s| s.search_kind.clone())
        .or_else(|| d.search_kind.clone())
        .unwrap_or_else(|| "text".to_owned());
    if !matches!(
        search_kind.as_str(),
        "text" | "semantic" | "hybrid" | "exact_literal"
    ) {
        return Err(ConfigError::InvalidSearchKind(search_kind));
    }
    let no_state = global.no_state || ws.and_then(|s| s.no_state).or(d.no_state).unwrap_or(false);
    let persist_queries = !no_state
        && (global.persist_queries
            || ws
                .and_then(|s| s.persist_queries)
                .or(d.persist_queries)
                .unwrap_or(false));
    Ok(ResolvedConfig {
        workspace,
        server: global.server.as_deref().map(|p| anchor(cwd, p)),
        artifact_root,
        artifact_source,
        timeout: Duration::from_secs(secs),
        profile,
        profile_source,
        search_kind,
        no_state,
        persist_queries,
        save: global.save.as_deref().map(|p| anchor(cwd, p)),
    })
}

fn de_opt_opt<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(de).map(Some)
}

/// Resolves an XDG base directory (`$XDG_*_HOME` or `$HOME/<fallback>`).
#[must_use]
pub(crate) fn xdg_dir(
    env: &dyn Fn(&str) -> Option<String>,
    xdg_key: &str,
    fallback: &str,
    sub: &str,
) -> PathBuf {
    env(xdg_key)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(fallback)))
        .unwrap_or_else(|| PathBuf::from(fallback))
        .join(sub)
}

fn read_user_config(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(UserConfig, PathBuf), ConfigError> {
    let dir = xdg_dir(env, "XDG_CONFIG_HOME", ".config", "rmc-cli");
    let path = dir.join(CONFIG_FILE);
    match fs::read_to_string(&path) {
        Ok(body) => serde_json::from_str(&body)
            .map(|cfg| (cfg, dir))
            .map_err(|source| ConfigError::Parse { path, source }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok((UserConfig::default(), dir)),
        Err(source) => Err(ConfigError::Read { path, source }),
    }
}

fn find_ancestor_scope<'a>(
    workspace: &Path,
    map: &'a BTreeMap<PathBuf, ScopeConfig>,
    cfg_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<&'a ScopeConfig> {
    let ws_canon = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    map.iter()
        .filter_map(|(k, scope)| {
            let exp = expand_config_path(k, cfg_dir, env);
            let canon = fs::canonicalize(&exp).unwrap_or(exp);
            ws_canon
                .starts_with(&canon)
                .then_some((canon.components().count(), scope))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, scope)| scope)
}

fn resolve_artifact(
    g: &GlobalOpts,
    d: &ScopeConfig,
    ws: Option<&ScopeConfig>,
    cwd: &Path,
    cfg_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> (Option<PathBuf>, ValueSource) {
    if let Some(p) = g.artifact_root.as_deref() {
        return (Some(anchor(cwd, p)), ValueSource::FlagOrEnv);
    }
    if let Some(p) = ws.and_then(|s| s.artifact_root.as_deref()) {
        return (
            Some(expand_config_path(p, cfg_dir, env)),
            ValueSource::WorkspaceConfig,
        );
    }
    if let Some(p) = d.artifact_root.as_deref() {
        return (
            Some(expand_config_path(p, cfg_dir, env)),
            ValueSource::UserConfig,
        );
    }
    (None, ValueSource::Default)
}

fn resolve_profile(
    g: &GlobalOpts,
    d: &ScopeConfig,
    ws: Option<&ScopeConfig>,
) -> (Option<String>, ValueSource) {
    if g.no_embedding_profile {
        return (None, ValueSource::FlagOrEnv);
    }
    if let Some(raw) = g.embedding_profile.as_deref() {
        return (Some(resolve_profile_alias(raw)), ValueSource::FlagOrEnv);
    }
    if let Some(opt) = ws.and_then(|s| s.profile.as_ref()) {
        return (
            opt.as_deref().map(resolve_profile_alias),
            ValueSource::WorkspaceConfig,
        );
    }
    if let Some(opt) = d.profile.as_ref() {
        return (
            opt.as_deref().map(resolve_profile_alias),
            ValueSource::UserConfig,
        );
    }
    (Some(DEFAULT_PROFILE.to_owned()), ValueSource::Default)
}

/// Anchors a relative path against `base`, leaving absolute paths unchanged.
#[must_use]
pub(crate) fn anchor(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn expand_config_path(
    path: &Path,
    cfg_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> PathBuf {
    if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix("~/"))
        && let Some(home) = env("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    anchor(cfg_dir, path)
}

#[cfg(test)]
#[path = "../tests/config-tests.rs"]
mod tests;
