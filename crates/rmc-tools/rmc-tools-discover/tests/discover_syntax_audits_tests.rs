use super::*;
use rmc_tools_test_support::discover_support::*;
use rmc_tools_test_support::discover_syntax_support::*;
use std::path::Path;

#[tokio::test]
#[ignore = "heavy: real native snapshot syntax scan for canonical discover.structural"]
async fn structural_syntax_roles_dispatch_through_canonical_discover() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_native_syntax_structural_snapshot(&workspace);
    let locks = graph_runtime().workspace_locks().clone();

    async fn run_role(
        workspace: &Path,
        locks: &WorkspaceLockRegistry,
        role: StructuralRole,
        patterns: Option<Vec<crate::params::FunctionBodyPattern>>,
        summary: bool,
    ) -> serde_json::Value {
        let result = discover(
            DiscoverParams {
                workspace: workspace.display().to_string(),
                request: DiscoverRequest::Structural(StructuralParams {
                    role,
                    scope: None,
                    item_kinds: None,
                    required_derives: None,
                    include_tests: None,
                    skip_tests: None,
                    patterns,
                    estimate_only: None,
                    max_scan_items: None,
                    consumer_target_kinds: None,
                    target_kinds: None,
                    source_scope: None,
                    include_examples: None,
                    include_bounded: None,
                    pub_only: None,
                    max_cycle_length: None,
                }),
                allow_stale_snapshot: None,
                include_coverage: None,
                pagination: crate::params::ListPaginationParams {
                    limit: Some(10),
                    offset: None,
                    summary: Some(summary),
                    cursor: None,
                },
            },
            graph_runtime(),
            locks,
            None,
        )
        .await
        .expect("discover structural role succeeds");
        serde_json::from_str(&text(&result)).expect("discover response JSON")
    }

    for (role, expected_detail_role) in [
        (StructuralRole::Unsafe, "unsafe"),
        (StructuralRole::UnboundedChannel, "unbounded_channel"),
        (StructuralRole::FunctionBodyPattern, "function_body_pattern"),
    ] {
        let json = run_role(
            &workspace,
            &locks,
            role,
            matches!(role, StructuralRole::FunctionBodyPattern)
                .then(|| vec![crate::params::FunctionBodyPattern::Unwrap]),
            matches!(role, StructuralRole::FunctionBodyPattern),
        )
        .await;
        assert!(json.get("request_kind").is_none(), "{json}");
        assert_ne!(json["diagnostics"][0]["kind"], "unsupported", "{json}");
        // On-point slice 6b: no fixed-prose `cost_note`; the scan time stays in `timings`.
        assert!(
            json["diagnostics"]
                .as_array()
                .map_or(true, |diagnostics| diagnostics
                    .iter()
                    .all(|diagnostic| diagnostic["kind"] != "cost_note")),
            "{json}"
        );
        assert!(
            json["timings"]["syntax_audit_ms"].as_u64().is_some(),
            "{json}"
        );
        let candidates = json["candidates"].as_array().expect("candidates");
        assert!(!candidates.is_empty(), "{json}");
        assert_eq!(
            candidates[0]["details"]["role"], expected_detail_role,
            "{json}"
        );
        assert_eq!(json["page"]["total"], 2, "{json}");
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate["target"]["qualified_name"].as_str().is_some()),
            "free-function finding should keep a resolved qualified target: {json}"
        );
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate["target"]["qualified_name"].as_str().is_some()),
            "native source anchors should resolve free and method findings: {json}"
        );
        if matches!(role, StructuralRole::FunctionBodyPattern) {
            assert_eq!(
                json["summary"]["mode_metadata"]["patterns_used"],
                serde_json::json!(["unwrap"]),
                "{json}"
            );
            assert!(
                candidates[0]["details"].get("context").is_none(),
                "summary=true should omit fn-body context: {json}"
            );
        }
    }
}
