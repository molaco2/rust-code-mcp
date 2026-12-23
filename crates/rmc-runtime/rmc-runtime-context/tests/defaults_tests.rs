use super::*;

#[test]
fn background_sync_env_is_disabled_by_default() {
    assert!(!parse_background_sync_env(None));
    assert!(!parse_background_sync_env(Some("")));
    assert!(!parse_background_sync_env(Some("0")));
    assert!(!parse_background_sync_env(Some("false")));
}

#[test]
fn background_sync_env_accepts_explicit_true_values() {
    assert!(parse_background_sync_env(Some("1")));
    assert!(parse_background_sync_env(Some("true")));
    assert!(parse_background_sync_env(Some("YES")));
    assert!(parse_background_sync_env(Some(" on ")));
}

#[test]
fn automatic_embedding_backend_is_cpu_profile() {
    let backend = automatic_embedding_backend();

    assert_eq!(backend.profile.name(), "local-cpu-small");
}

#[test]
fn default_artifact_roots_differ_by_server_identity() {
    let base = Path::new("/tmp/rmc-artifact-root-test");
    let private = default_artifact_root_for_identity(base, "rust-code-mcp-private");
    let trunk = default_artifact_root_for_identity(base, "rust-code-mcp-67-5");
    assert_ne!(private, trunk);
    assert!(private.starts_with(base.join("mcp-rust-code")));
    assert!(trunk.starts_with(base.join("mcp-rust-code")));
    assert!(private.ends_with("rust-code-mcp-private"));
    assert!(trunk.ends_with("rust-code-mcp-67-5"));
}

#[test]
fn server_identity_is_stable_for_build_identity() {
    let package = "rust-code-mcp";
    let first = server_artifact_identity(package, "private");
    let second = server_artifact_identity(package, "private");
    assert_eq!(first, second, "identity must be stable for the same build");
    assert!(first.starts_with("rust-code-mcp-"));
}

#[test]
fn same_package_servers_differ_by_build_identity() {
    assert_ne!(
        server_artifact_identity("rust-code-mcp", "private"),
        server_artifact_identity("rust-code-mcp", "67-5"),
    );
    assert_ne!(
        server_artifact_identity("rust-code-mcp-private", "same-build"),
        server_artifact_identity("rust-code-mcp", "same-build"),
    );
}

#[test]
fn background_sync_disabled_detail_explains_auto_prepare_and_prepare_scope() {
    let detail = background_sync_disabled_detail();
    for expected in [
        BACKGROUND_SYNC_ENV,
        "sync only tracks directories",
        "hypergraph snapshots auto-prepare process-free on discover/observe reads",
        "BM25 refreshes and explicit embeddings update via workspace(action=\"prepare\")",
    ] {
        assert!(
            detail.contains(expected),
            "missing `{expected}` in {detail}"
        );
    }
    assert!(!detail.contains("indexes update only via"), "{detail}");
}
