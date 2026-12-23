//! Native Zsh completion via `clap_complete` and offline `@ref` candidate
//! listing.

use clap::CommandFactory;
use clap_complete::{Shell, generate};

use crate::cli::Cli;
use crate::state::SessionState;

/// Generates the native Zsh `_rmc` completion script offline (0 RPCs).
#[must_use]
pub(crate) fn generate_zsh() -> String {
    let mut buf = Vec::new();
    let mut cmd = Cli::command();
    generate(Shell::Zsh, &mut cmd, "rmc", &mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Lists active `@1..@N` and `@last` handles from read-only session state (0
/// RPCs).
#[must_use]
pub(crate) fn complete_refs(state: &SessionState) -> String {
    let mut out = String::new();
    for (idx, row) in state.latest_rows().iter().enumerate() {
        let desc = row
            .qualified_name
            .as_deref()
            .or(row.file.as_deref())
            .or(row.node_id.as_deref())
            .unwrap_or("item");
        out.push_str(&format!("@{}:{}\n", idx + 1, escape_zsh(desc)));
    }
    if let Some(last) = state.last_target.as_ref() {
        let desc = last
            .qualified_name
            .as_deref()
            .or(last.file.as_deref())
            .unwrap_or("last target");
        out.push_str(&format!("@last:{}\n", escape_zsh(desc)));
    }
    out
}

fn escape_zsh(text: &str) -> String {
    text.replace(':', "\\:")
}

#[cfg(test)]
#[path = "../tests/complete-tests.rs"]
mod tests;
