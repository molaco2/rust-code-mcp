//! Shared audit scope parameter types.

/// Path scope applied to audit findings and uncertainties before paging.
///
/// Filters by workspace-relative path only; they do not change audit soundness
/// rules. Default (omitted) is [`AuditSourceScope::Workspace`].
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AuditSourceScope {
    /// Every admitted workspace-relative path (default when omitted).
    #[default]
    Workspace,
    /// Drop paths under `vendor/` so agents see product sources only.
    Local,
}

impl AuditSourceScope {
    /// Whether a workspace-relative source path is inside this scope.
    pub fn admits_path(self, path: &str) -> bool {
        match self {
            Self::Workspace => true,
            Self::Local => {
                let p = path.trim_start_matches("./");
                !(p == "vendor" || p.starts_with("vendor/") || p.contains("/vendor/"))
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/audit_params_tests.rs"]
mod tests;
