//! Fail-closed mutation policy for write-capable MCP tools.

use rmcp::model::Tool;

/// Tool names treated as write-capable even before server metadata is loaded.
pub(crate) const WRITE_CAPABLE_TOOLS: &[&str] = &["act", "act_edit", "recover_workspace"];

/// Controls whether write-capable MCP tools may be invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MutationPolicy {
    ReadOnly,
    AllowMutations,
}

/// Error returned when a write-capable tool is blocked by policy.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("write-capable tool '{tool}' requires --allow-mutations")]
pub(crate) struct WriteToolRefused {
    tool: String,
}

impl MutationPolicy {
    /// Checks whether `name` (and optional server metadata) is allowed.
    pub(crate) fn check(self, name: &str, tool: Option<&Tool>) -> Result<(), WriteToolRefused> {
        if self == Self::AllowMutations || !is_write_capable_tool(name, tool) {
            return Ok(());
        }
        Err(WriteToolRefused {
            tool: name.to_owned(),
        })
    }
}

/// Returns `true` if `name` or its MCP annotations indicate write authority.
pub(crate) fn is_write_capable_tool(name: &str, tool: Option<&Tool>) -> bool {
    if WRITE_CAPABLE_TOOLS.contains(&name) {
        return true;
    }
    let Some(meta) = tool.and_then(|item| item.annotations.as_ref()) else {
        return false;
    };
    meta.read_only_hint == Some(false) || meta.destructive_hint == Some(true)
}

#[cfg(test)]
#[path = "../tests/policy-tests.rs"]
mod tests;
