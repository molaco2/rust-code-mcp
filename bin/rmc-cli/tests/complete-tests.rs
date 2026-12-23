use std::path::Path;

use super::{complete_refs, generate_zsh};
use crate::state::{Extracted, RefTarget, SessionState};

#[test]
fn generate_zsh_emits_compdef_with_all_five_tools() {
    let script = generate_zsh();
    assert!(script.contains("#compdef rmc") && script.contains("build-codemap"));
    assert!(script.contains("workspace") && script.contains("discover"));
    assert!(script.contains("observe"));
}

#[test]
fn complete_refs_escapes_colons_for_zsh_describe() {
    let mut st = SessionState::new(Path::new("."), "a");
    let row = RefTarget {
        qualified_name: Some("rmc_cli::run::run".into()),
        ..RefTarget::default()
    };
    let ext = Extracted {
        rows: vec![row.clone()],
        ..Extracted::default()
    };
    st.record_call("discover", &ext, 10);
    st.last_target = Some(row);
    let refs = complete_refs(&st);
    assert!(refs.contains("@1:rmc_cli\\:\\:run\\:\\:run"));
    assert!(refs.contains("@last:rmc_cli\\:\\:run\\:\\:run"));
}
