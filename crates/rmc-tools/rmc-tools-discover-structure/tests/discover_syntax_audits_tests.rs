// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::discover::*;

use rmc_tools_test_support::discover_syntax_support::*;
#[test]
fn syntax_target_soundness_rejects_same_file_span_collision() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_syntax_structural_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    let snap = readiness.snapshot.expect("synthetic snapshot");
    let free_id = synthetic_node_id(13).to_hex();
    let method_id = synthetic_node_id(17).to_hex();
    let (free_span, method_span) = {
        let rtxn = snap.read_txn().expect("read txn");
        let free_node = snap
            .node(&rtxn, synthetic_node_id(13))
            .expect("read free node")
            .expect("free node");
        let method_node = snap
            .node(&rtxn, synthetic_node_id(17))
            .expect("read method node")
            .expect("method node");
        (
            free_node.span.expect("free span"),
            method_node.span.expect("method span"),
        )
    };

    assert!(syntax_resolved_target_is_sound(
        snap,
        Some(&free_id),
        "src/lib.rs",
        free_span
    ));
    assert!(syntax_resolved_target_is_sound(
        snap,
        Some(&method_id),
        "src/lib.rs",
        method_span
    ));
    assert!(
        !syntax_resolved_target_is_sound(snap, Some(&free_id), "src/lib.rs", method_span),
        "same-file name collision must not reuse a free-function target for a method finding"
    );
    assert!(!syntax_resolved_target_is_sound(
        snap,
        Some(&method_id),
        "src/other.rs",
        method_span
    ));
    assert!(!syntax_resolved_target_is_sound(
        snap,
        Some("not-a-node-id"),
        "src/lib.rs",
        method_span
    ));
}

/// On-point slice 6b: a source scan sends no fixed-prose `cost_note` (the schema says how the scan
/// reads the code); with no uncertainty it sends no diagnostic, and an advisory-free response with
/// a finding stays `ok`.
#[test]
fn cost_note_serializes_and_is_advisory() {
    assert!(audit_diagnostics(StructuralRole::FunctionBodyPattern, 0).is_empty());
    let with_uncertainty = audit_diagnostics(StructuralRole::FunctionBodyPattern, 3);
    let json = serde_json::to_value(&with_uncertainty).unwrap();
    assert!(
        json.as_array()
            .expect("diagnostics")
            .iter()
            .all(|diagnostic| diagnostic["kind"] != "cost_note"),
        "{json:#}"
    );

    let mut response = empty_response("structural", "/tmp/ws".to_string(), cluster_page());
    response.candidates.push(candidate_from_finding(
        "krate::thing".to_string(),
        None,
        None,
        MatchSource::Structural,
        1,
        None,
    ));
    assert_eq!(
        rmc_tools_discover_model::discover::response::compute_response_facts(&response),
        rmc_tools_common::wire_shape::StatusFacts::of_word("ok")
    );
}

#[test]
fn syntax_candidates_prefer_stable_target_and_fall_back_to_span() {
    let fn_node = test_function_node();
    let stable = candidate_from_syntax_finding(
        Some("krate::module::work".to_string()),
        Some((fn_node.id, &fn_node)),
        "function body pattern",
        "src/lib.rs".to_string(),
        (10, 20),
        1,
        None,
    );
    assert_eq!(
        stable.target.qualified_name.as_deref(),
        Some("krate::module::work")
    );
    assert_eq!(stable.declaration_node_id, Some(fn_node.id));
    assert_eq!(stable.item_kind, Some(rmc_graph_model::ItemKind::Function));
    assert!(stable.target.file.is_none());
    assert_eq!(stable.file.as_deref(), Some("src/lib.rs"));
    assert_eq!(stable.span, Some((10, 20)));

    let unresolved_name = candidate_from_syntax_finding(
        Some("krate::module::Thing::work".to_string()),
        None,
        "function body pattern",
        "src/lib.rs".to_string(),
        (20, 30),
        2,
        None,
    );
    assert!(unresolved_name.target.qualified_name.is_none());
    assert_eq!(unresolved_name.target.file.as_deref(), Some("src/lib.rs"));
    assert_eq!(unresolved_name.target.byte_start, Some(20));
    assert_eq!(unresolved_name.target.byte_end, Some(30));
    assert!(unresolved_name.qualified_name.is_none());
    assert!(unresolved_name.kind.is_none());
    assert_eq!(unresolved_name.display_name.as_deref(), Some("work"));
    assert_eq!(unresolved_name.file.as_deref(), Some("src/lib.rs"));
    assert_eq!(unresolved_name.span, Some((20, 30)));

    let fallback = candidate_from_syntax_finding(
        None,
        None,
        "unsafe block",
        "src/lib.rs".to_string(),
        (30, 40),
        3,
        None,
    );
    assert!(fallback.target.qualified_name.is_none());
    assert_eq!(fallback.target.file.as_deref(), Some("src/lib.rs"));
    assert_eq!(fallback.target.byte_start, Some(30));
    assert_eq!(fallback.target.byte_end, Some(40));
    assert_eq!(fallback.display_name.as_deref(), Some("unsafe block"));
}

/// Step 14: an audit row names the enclosing function and gives its id only as the short
/// 8-digit prefix (a `node_id` target accepts it), never as the 64-char hash.
#[test]
fn syntax_audit_rows_give_names_and_short_ids_in_place_of_hashes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_syntax_structural_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    let snap = readiness.snapshot.expect("synthetic snapshot");
    let free_hex = synthetic_node_id(13).to_hex();

    let unsafe_row = unsafe_finding_candidate(
        snap,
        rmc_graph_query::model::UnsafeAuditFinding {
            kind: rmc_graph_query::model::UnsafeKind::Block,
            file: "src/lib.rs".into(),
            span: (0, 1),
            line_count: 1,
            enclosing_function: Some(free_hex.clone()),
            enclosing_function_name: Some("syntax_fixture::free".into()),
            target_kind: Some("lib".into()),
            has_safety_comment: false,
            macro_output: None,
        },
        1,
    );
    let details = unsafe_row.details.expect("unsafe details");
    assert_eq!(
        details["enclosing_function"]["qualified_name"],
        "syntax_fixture::free"
    );
    assert_eq!(details["enclosing_function"]["id"], free_hex[..8]);
    assert!(
        details.get("enclosing_function_id").is_none(),
        "{details:#}"
    );
    assert!(
        details.get("enclosing_function_name").is_none(),
        "{details:#}"
    );

    let body_row = fn_body_finding_candidate(
        snap,
        rmc_graph_query::model::FnBodyAuditFinding {
            target: Some(free_hex.clone()),
            qualified_name: Some("syntax_fixture::free".into()),
            pattern: "unwrap".into(),
            file: "src/lib.rs".into(),
            span: (0, 1),
            context: "x.unwrap()".into(),
        },
        1,
        true,
    );
    let details = body_row.details.expect("body details");
    assert_eq!(details["node_id"], free_hex[..8]);
    assert!(details.get("target_node_id").is_none(), "{details:#}");

    assert_eq!(
        short_node_id(Some(&free_hex)).as_deref(),
        Some(&free_hex[..8])
    );
    assert_eq!(short_node_id(Some("abc")), None);
    assert_eq!(short_node_id(None), None);
}

#[test]
fn gap_02_function_body_pattern_enum_matches_fn_body_all_patterns() {
    use crate::params::FunctionBodyPattern;
    let enum_names: Vec<&str> = FunctionBodyPattern::ALL
        .iter()
        .map(FunctionBodyPattern::as_str)
        .collect();
    assert_eq!(
        enum_names.as_slice(),
        rmc_graph_audits::fn_body::ALL_PATTERNS,
        "FunctionBodyPattern variants must stay in exact 1:1 parity with fn_body::ALL_PATTERNS"
    );
}

#[test]
fn issue_23_syntax_findings_emit_top_level_item_kind_without_item_node_kind() {
    let (_temp, root) = rmc_tools_test_support::test_tempdir("issue-23-syntax");
    let workspace = root.join("workspace");
    let _cleanup = persist_synthetic_syntax_structural_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    let snap = readiness.snapshot.expect("synthetic snapshot");
    let free_hex = synthetic_node_id(13).to_hex();

    let rows = [
        unsafe_finding_candidate(
            snap,
            rmc_graph_query::model::UnsafeAuditFinding {
                kind: rmc_graph_query::model::UnsafeKind::Block,
                file: "src/lib.rs".into(),
                span: (0, 1),
                line_count: 1,
                enclosing_function: Some(free_hex.clone()),
                enclosing_function_name: Some("syntax_fixture::free".into()),
                target_kind: Some("lib".into()),
                has_safety_comment: false,
                macro_output: None,
            },
            1,
        ),
        channel_finding_candidate(
            snap,
            rmc_graph_query::model::ChannelCapacityFinding {
                crate_name: "syntax_fixture".into(),
                kind: "mpsc".into(),
                bounded: false,
                capacity: None,
                file: "src/lib.rs".into(),
                span: (0, 1),
                enclosing_function: Some(free_hex.clone()),
                enclosing_function_name: Some("syntax_fixture::free".into()),
            },
            2,
        ),
        fn_body_finding_candidate(
            snap,
            rmc_graph_query::model::FnBodyAuditFinding {
                target: Some(free_hex),
                qualified_name: Some("syntax_fixture::free".into()),
                pattern: "unwrap".into(),
                file: "src/lib.rs".into(),
                span: (0, 1),
                context: "x.unwrap()".into(),
            },
            3,
            true,
        ),
    ];
    for row in &rows {
        let wire = serde_json::to_value(row).unwrap();
        assert_eq!(wire["item_kind"], "function", "{wire:#}");
        assert!(wire.get("node_kind").is_none(), "{wire:#}");
    }
    let unresolved = unsafe_finding_candidate(
        snap,
        rmc_graph_query::model::UnsafeAuditFinding {
            kind: rmc_graph_query::model::UnsafeKind::Impl,
            file: "src/lib.rs".into(),
            span: (0, 1),
            line_count: 1,
            enclosing_function: None,
            enclosing_function_name: None,
            target_kind: Some("lib".into()),
            has_safety_comment: false,
            macro_output: None,
        },
        4,
    );
    let wire = serde_json::to_value(&unresolved).unwrap();
    assert!(wire.get("item_kind").is_none(), "{wire:#}");
    assert!(wire.get("node_kind").is_none(), "{wire:#}");
}
