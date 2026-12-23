// rmc-boundary: legacy-cargo
use super::*;

fn node_id(byte: u8) -> NodeId {
    NodeId::from_raw_bytes([byte; 32])
}

#[test]
fn audit_dto_rendering_converts_mut_static_ids_to_hex() {
    let item = node_id(9);
    let rows = render_mut_static_findings(vec![MutStaticFinding {
        item,
        qualified_name: "crate::STATE".to_string(),
        matched_pattern: "OnceLock".to_string(),
        type_string: "OnceLock<String>".to_string(),
        file: Some("src/state.rs".to_string()),
        span: Some((30, 42)),
    }]);

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].item, item.to_hex());
    assert_eq!(rows[0].qualified_name, "crate::STATE");
    assert_eq!(rows[0].matched_pattern, "OnceLock");
    assert_eq!(rows[0].type_string, "OnceLock<String>");
    assert_eq!(rows[0].file.as_deref(), Some("src/state.rs"));
    assert_eq!(rows[0].span, Some((30, 42)));
}

fn native_audit_snapshot(source: &str) -> (tempfile::TempDir, tempfile::TempDir, OpenedSnapshot) {
    native_audit_snapshot_with_manifest(
        source,
        "[package]\nname='audit-fixture'\nversion='0.1.0'\nedition='2024'\n",
    )
}

fn native_audit_snapshot_with_manifest(
    source: &str,
    manifest: &str,
) -> (tempfile::TempDir, tempfile::TempDir, OpenedSnapshot) {
    native_audit_snapshot_with_files(manifest, &[("src/lib.rs", source)])
}

fn native_audit_snapshot_with_files(
    manifest: &str,
    files: &[(&str, &str)],
) -> (tempfile::TempDir, tempfile::TempDir, OpenedSnapshot) {
    use rmc_graph_build::native::{build_declaration_graph, plan_workspace};
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};

    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(workspace_dir.path().join("Cargo.toml"), manifest).unwrap();
    for (path, text) in files {
        let path = workspace_dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let plan = plan_workspace(&workspace).unwrap();
    let graph = build_declaration_graph(&workspace, &plan).unwrap();
    let artifacts = tempfile::tempdir().unwrap();
    let store = GraphStoreRoot::new(ArtifactRoot::open(artifacts.path()).unwrap().handle())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    persist_sealed_graph(
        &store,
        "audit-fixture",
        &graph,
        "native-audit-test",
        "test",
        "all-targets",
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    (workspace_dir, artifacts, snapshot)
}

#[test]
fn source_pattern_audits_do_not_claim_call_type_or_drop_proofs() {
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(
        "pub async fn patterns(x: Missing) { let _guard = mutex.lock(); x.unwrap(); work().await; }\n",
    );
    assert!(
        !snapshot
            .resolution_gaps_for_capability(SemanticCapability::Calls)
            .unwrap()
            .is_empty()
    );
    let output = run_fn_body_audit(
        snapshot.workspace_root(),
        &snapshot,
        FnBodyAuditOptions {
            crate_name: None,
            patterns: Some(vec!["unwrap".into(), "await_in_guard_scope".into()]),
            skip_test_fns: false,
            compilations: None,
        },
    )
    .unwrap();
    assert!(
        output
            .findings
            .iter()
            .any(|finding| finding.pattern == "unwrap")
    );
    assert!(
        output
            .findings
            .iter()
            .any(|finding| finding.pattern == "await_in_guard_scope")
    );
    assert!(
        !output
            .uncertainties
            .iter()
            .any(|uncertainty| uncertainty.capability == "calls")
    );
    assert!(
        output
            .uncertainties
            .iter()
            .any(|uncertainty| uncertainty.capability == "types"
                && uncertainty.reason == "source_spelling_guard_scope_fallback")
    );
    let unsafe_output = run_unsafe_audit(snapshot.workspace_root(), &snapshot).unwrap();
    assert!(
        !unsafe_output
            .uncertainties
            .iter()
            .any(|uncertainty| matches!(
                uncertainty.capability.as_str(),
                "types" | "drop_sites" | "implicit_sites" | "calls"
            ))
    );
}

#[test]
fn requested_typed_audit_capability_needs_positive_evidence_even_with_no_sites() {
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot("pub fn empty() {}\n");
    let source_only = AuditContext::load(&snapshot, None, SOURCE_AUDIT_CAPABILITIES).unwrap();
    assert!(
        source_only.uncertainties.is_empty(),
        "{:?}",
        source_only.uncertainties
    );
    for capability in [
        SemanticCapability::DropSites,
        SemanticCapability::ImplicitSites,
        SemanticCapability::Expansion,
        SemanticCapability::PatternCoverage,
    ] {
        let requested = AuditContext::load(
            &snapshot,
            None,
            &[
                SemanticCapability::SourceParsing,
                SemanticCapability::Declarations,
                capability,
            ],
        )
        .unwrap();
        assert!(
            requested
                .uncertainties
                .iter()
                .any(|uncertainty| uncertainty.reason.starts_with("missing_positive_")),
            "absent {capability:?} must not become an empty complete audit: {:?}",
            requested.uncertainties
        );
    }
}

/// Review R5 m5: ImplicitSites and DropSites coverage is published per
/// source file; the audit reads that key, so a file whose coverage is
/// published (complete or not) is no missing-coverage uncertainty.
#[test]
fn implicit_and_drop_coverage_is_read_at_file_scope() {
    use rmc_graph_build::{
        native::{DEFAULT_NATIVE_LIMITS, build_declaration_graph_with_policy, plan_workspace},
        promotion::PromotionPolicy,
    };
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        "[package]\nname='audit-fixture'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("src/lib.rs"),
        "pub fn add(a: u32, b: u32) -> u32 { a + b }\n",
    )
    .unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let plan = plan_workspace(&workspace).unwrap();
    let policy = PromotionPolicy::with_implicit_for_test();
    let (graph, _) = build_declaration_graph_with_policy(
        &workspace,
        &plan,
        None,
        DEFAULT_NATIVE_LIMITS.start().unwrap(),
        policy.clone(),
    )
    .unwrap();
    let artifacts = tempfile::tempdir().unwrap();
    let store = GraphStoreRoot::new(ArtifactRoot::open(artifacts.path()).unwrap().handle())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    persist_sealed_graph(
        &store,
        "audit-fixture",
        &graph,
        "native-audit-test",
        "test",
        &policy.stated_policy_identity("all-targets"),
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    for capability in [
        SemanticCapability::ImplicitSites,
        SemanticCapability::DropSites,
    ] {
        let requested = AuditContext::load(
            &snapshot,
            None,
            &[
                SemanticCapability::SourceParsing,
                SemanticCapability::Declarations,
                capability,
            ],
        )
        .unwrap();
        assert!(
            !requested
                .uncertainties
                .iter()
                .any(|uncertainty| uncertainty.reason.starts_with("missing_positive_")),
            "{capability:?}: the file's coverage is published: {:?}",
            requested.uncertainties
        );
    }
}

/// P09 S13c (09.34): PatternCoverage is published per source file, as
/// the model keys it; the audit reads that key, not one per callable.
#[test]
fn pattern_coverage_is_read_at_file_scope() {
    use rmc_graph_build::{
        native::{DEFAULT_NATIVE_LIMITS, build_declaration_graph_with_policy, plan_workspace},
        promotion::PromotionPolicy,
    };
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        "[package]\nname='audit-fixture'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    std::fs::write(
        workspace_dir.path().join("src/lib.rs"),
        "pub enum E { A, B }\npub fn pick(e: E) -> u8 { match e { E::A => 0, _ => 1 } }\n",
    )
    .unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let plan = plan_workspace(&workspace).unwrap();
    let policy = PromotionPolicy::with_patterns_for_test();
    let (graph, _) = build_declaration_graph_with_policy(
        &workspace,
        &plan,
        None,
        DEFAULT_NATIVE_LIMITS.start().unwrap(),
        policy.clone(),
    )
    .unwrap();
    assert!(graph.coverage().keys().any(|key| key.capability
        == SemanticCapability::PatternCoverage
        && matches!(
            key.scope,
            rmc_graph_model::ResolutionScope::SourceFile { .. }
        )));
    let artifacts = tempfile::tempdir().unwrap();
    let store = GraphStoreRoot::new(ArtifactRoot::open(artifacts.path()).unwrap().handle())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    persist_sealed_graph(
        &store,
        "audit-fixture",
        &graph,
        "native-audit-test",
        "test",
        &policy.stated_policy_identity("all-targets"),
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    let requested = AuditContext::load(
        &snapshot,
        None,
        &[
            SemanticCapability::SourceParsing,
            SemanticCapability::Declarations,
            SemanticCapability::PatternCoverage,
        ],
    )
    .unwrap();
    assert!(
        !requested
            .uncertainties
            .iter()
            .any(|uncertainty| uncertainty.reason.starts_with("missing_positive_")),
        "the file's PatternCoverage is published: {:?}",
        requested.uncertainties
    );
}

#[test]
fn native_syntax_audits_use_graph_calls_anchors_and_cfg() {
    let source = r#"
pub fn risky() { unsafe { core::ptr::read(0 as *const u8); } }
pub fn channels() {
    let _ = std::sync::mpsc::channel::<u8>();
    let _ = std::sync::mpsc::sync_channel::<u8>(64);
}
pub fn patterns() {
    let _ = Some(1).unwrap();
    let _ = Some(1).expect("value");
    let _ = Some(1).unwrap_unchecked();
    panic!("boom");
    loop { let _ = 1; }
}
pub async fn guarded(mutex: GuardLike) { let guard = mutex.lock(); work().await; drop(guard); }
pub fn recursive() { recursive(); }
pub fn transmute_it() { unsafe { let _: u8 = std::mem::transmute(0u8); } }
#[cfg(test)] pub fn test_only() { let _ = Some(1).unwrap(); }
"#;
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(source);
    let unsafe_output = run_unsafe_audit(snapshot.workspace_root(), &snapshot).unwrap();
    assert_eq!(unsafe_output.findings.len(), 2);
    assert!(unsafe_output.findings.iter().all(|finding| {
        finding.enclosing_function.is_some()
            && finding.kind == rmc_graph_query::model::UnsafeKind::Block
    }));

    let channel_output = run_channel_capacity_audit(
        snapshot.workspace_root(),
        &snapshot,
        ChannelCapacityAuditOptions {
            crate_name: Some("audit_fixture".to_string()),
            skip_test_fns: true,
            compilations: None,
        },
    )
    .unwrap();
    assert!(
        channel_output
            .findings
            .iter()
            .any(|finding| finding.kind == "std_mpsc" && !finding.bounded),
        "{channel_output:#?}"
    );
    assert!(
        channel_output
            .findings
            .iter()
            .any(|finding| finding.kind == "std_sync_channel" && finding.capacity == Some(64)),
        "{channel_output:#?}"
    );
    assert!(
        channel_output
            .uncertainties
            .iter()
            .any(|uncertainty| uncertainty.reason == "source_spelling_channel_fallback")
    );

    let body_output = run_fn_body_audit(
        snapshot.workspace_root(),
        &snapshot,
        FnBodyAuditOptions {
            crate_name: None,
            patterns: None,
            skip_test_fns: true,
            compilations: None,
        },
    )
    .unwrap();
    for pattern in [
        "unwrap",
        "expect",
        "panic_macros",
        "unwrap_unchecked",
        "transmute",
        "await_in_guard_scope",
        "self_recursion",
        "unbounded_loop",
    ] {
        assert!(
            body_output
                .findings
                .iter()
                .any(|finding| finding.pattern == pattern),
            "missing {pattern}: {:#?}",
            body_output.findings
        );
    }
    assert_eq!(
        body_output
            .findings
            .iter()
            .filter(|finding| finding.pattern == "unwrap")
            .count(),
        1
    );
    assert!(
        body_output
            .uncertainties
            .iter()
            .any(|uncertainty| uncertainty.reason == "source_spelling_transmute_fallback")
    );
}

#[test]
fn native_call_audits_do_not_classify_shadowed_canonical_paths() {
    let source = r#"
mod std {
    pub mod sync {
        pub mod mpsc {
            pub fn channel<T>() {}
            pub fn sync_channel<T>(_: usize) {}
        }
    }
    pub mod mem {
        pub unsafe fn transmute<T, U>(_: T) -> U { loop {} }
    }
}
mod tokio {
    pub mod sync {
        pub mod mpsc {
            pub fn channel<T>(_: usize) {}
            pub fn unbounded_channel<T>() {}
        }
    }
}
pub fn shadowed() {
    std::sync::mpsc::channel::<u8>();
    std::sync::mpsc::sync_channel::<u8>(8);
    tokio::sync::mpsc::channel::<u8>(8);
    tokio::sync::mpsc::unbounded_channel::<u8>();
    unsafe { let _: u8 = std::mem::transmute(0u8); }
}
"#;
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(source);
    let channels = run_channel_capacity_audit(
        snapshot.workspace_root(),
        &snapshot,
        ChannelCapacityAuditOptions {
            crate_name: None,
            skip_test_fns: false,
            compilations: None,
        },
    )
    .unwrap();
    assert!(channels.findings.is_empty(), "{channels:#?}");
    assert!(
        !channels
            .uncertainties
            .iter()
            .any(|uncertainty| { uncertainty.reason == "unresolved_channel_constructor" }),
        "{channels:#?}"
    );

    let body = run_fn_body_audit(
        snapshot.workspace_root(),
        &snapshot,
        FnBodyAuditOptions {
            crate_name: None,
            patterns: Some(vec!["transmute".to_string()]),
            skip_test_fns: false,
            compilations: None,
        },
    )
    .unwrap();
    assert!(body.findings.is_empty(), "{body:#?}");
}

#[test]
fn recursion_check_surfaces_incomplete_call_coverage() {
    // `unresolved_api` names no item. The closed-world lookup proves the name absent, so the build
    // records no `unresolved_path` gap; the call site keeps its typed `calls` gaps instead
    // (`missing_typed_input`, `unsupported_inference`). The check must surface them at the call.
    let (_workspace, _artifacts, snapshot) =
        native_audit_snapshot("pub fn caller() { unresolved_api(); }\n");
    let output = run_recursion_check(
        &snapshot,
        RecursionCheckOptions {
            crate_name: None,
            max_cycle_length: None,
            compilations: None,
        },
    )
    .unwrap();
    assert!(output.cycles.is_empty());
    assert!(
        output.uncertainties.iter().any(|uncertainty| {
            uncertainty.capability == "calls"
                && uncertainty.file.as_deref() == Some("src/lib.rs")
                && uncertainty.span == Some((18, 32))
        }),
        "{output:#?}"
    );
}

#[test]
fn recursion_check_excludes_function_value_references_from_call_cycles() {
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(
        r#"
pub fn function_value() {
    let _callback = reverse_caller;
}

pub fn reverse_caller() {
    function_value();
}
"#,
    );
    let function_value = snapshot
        .lookup_by_qualified_name("audit_fixture::function_value")
        .unwrap()
        .unwrap()
        .0;
    let reverse_caller = snapshot
        .lookup_by_qualified_name("audit_fixture::reverse_caller")
        .unwrap()
        .unwrap()
        .0;
    let transaction = snapshot.read_txn().unwrap();
    let function_value_usages = snapshot
        .usages_for_consumer_function(&transaction, function_value)
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
    assert!(function_value_usages.iter().any(|usage| {
        usage.target == reverse_caller
            && usage.reference_kind == rmc_graph_model::ReferenceKind::UnresolvedReference
    }));
    let reverse_usages = snapshot
        .usages_for_consumer_function(&transaction, reverse_caller)
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
    assert!(reverse_usages.iter().any(|usage| {
        usage.target == function_value
            && usage.reference_kind == rmc_graph_model::ReferenceKind::DirectCall
    }));
    drop(transaction);

    let output = run_recursion_check(
        &snapshot,
        RecursionCheckOptions {
            crate_name: None,
            max_cycle_length: None,
            compilations: None,
        },
    )
    .unwrap();
    assert!(output.cycles.is_empty(), "{output:#?}");
}

#[test]
fn recursion_check_preserves_missing_root_source_uncertainty() {
    use rmc_graph_build::native::{build_declaration_graph, plan_workspace};
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};

    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        "[package]\nname='missing-root-audit'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    let source = workspace_dir.path().join("src/lib.rs");
    std::fs::write(&source, "pub fn present_during_planning() {}\n").unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let plan = plan_workspace(&workspace).unwrap();
    std::fs::remove_file(source).unwrap();
    let graph = build_declaration_graph(&workspace, &plan).unwrap();
    let artifact_dir = tempfile::tempdir().unwrap();
    let store = GraphStoreRoot::new(ArtifactRoot::open(artifact_dir.path()).unwrap().handle())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    persist_sealed_graph(&store, "missing-root-audit", &graph, "test", "test", "test").unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();

    let output = run_recursion_check(
        &snapshot,
        RecursionCheckOptions {
            crate_name: None,
            max_cycle_length: None,
            compilations: None,
        },
    )
    .unwrap();
    assert!(
        output.uncertainties.iter().any(|uncertainty| {
            uncertainty.file.is_none()
                && uncertainty.reason == "missing_source"
                && matches!(
                    uncertainty.capability.as_str(),
                    "source_parsing" | "declarations"
                )
        }),
        "{output:#?}"
    );
}

#[test]
fn recursion_check_coalesces_shared_source_compilation_instances() {
    let manifest = "\
[package]\n\
name='audit-fixture'\n\
version='0.1.0'\n\
edition='2024'\n\
[[test]]\n\
name='shared-test'\n\
path='src/lib.rs'\n";
    let (_workspace, _artifacts, snapshot) =
        native_audit_snapshot_with_manifest("pub fn recursive() { recursive(); }\n", manifest);
    let txn = snapshot.read_txn().unwrap();
    let instances = txn
        .signatures()
        .unwrap()
        .filter(|row| {
            row.as_ref()
                .ok()
                .and_then(|(id, _)| txn.node(*id).ok().flatten())
                .is_some_and(|node| node.qualified_name.ends_with("::recursive"))
        })
        .count();
    drop(txn);
    assert!(
        instances >= 2,
        "fixture must produce duplicate semantic instances"
    );

    let output = run_recursion_check(
        &snapshot,
        RecursionCheckOptions {
            crate_name: None,
            max_cycle_length: None,
            compilations: None,
        },
    )
    .unwrap();
    assert_eq!(output.cycles.len(), 1, "{output:#?}");
    assert!(output.cycles[0].direct_recursion);
}

#[test]
fn recursion_check_crate_filter_includes_same_source_test_compilation() {
    let (_workspace, _artifacts, snapshot) =
        native_audit_snapshot("#[cfg(test)]\npub fn test_recursive() { test_recursive(); }\n");

    let output = run_recursion_check(
        &snapshot,
        RecursionCheckOptions {
            crate_name: Some("audit_fixture".to_string()),
            max_cycle_length: None,
            compilations: None,
        },
    )
    .unwrap();

    assert_eq!(output.cycles.len(), 1, "{output:#?}");
    assert!(output.cycles[0].direct_recursion);
    assert_eq!(output.cycles[0].fns[0], "audit_fixture::test_recursive");
}

#[test]
fn syntax_and_call_audits_read_only_the_admitted_compilations() {
    let manifest = "\
[package]\n\
name='audit-fixture'\n\
version='0.1.0'\n\
edition='2024'\n\
[[example]]\n\
name='demo'\n\
path='examples/demo.rs'\n";
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot_with_files(
        manifest,
        &[
            (
                "src/lib.rs",
                "pub fn prod(x: Option<u8>) -> u8 { x.unwrap() }\n",
            ),
            (
                "examples/demo.rs",
                "fn spin() { spin(); }\nfn main() { let _ = Some(1u8).unwrap(); spin(); }\n",
            ),
        ],
    );
    let txn = snapshot.read_txn().unwrap();
    let mut libraries = std::collections::BTreeSet::new();
    let mut examples = 0;
    for row in txn.nodes().unwrap() {
        let (id, node) = row.unwrap();
        if node.kind != NodeKind::Crate {
            continue;
        }
        match node.crate_target_kind.as_deref() {
            Some("lib") => {
                libraries.insert(id);
            }
            Some("example") => examples += 1,
            _ => {}
        }
    }
    drop(txn);
    assert_eq!(libraries.len(), 1);
    assert_eq!(examples, 1, "the fixture must have an example target");

    let unwrap_files = |compilations: Option<std::collections::BTreeSet<NodeId>>| {
        let output = run_fn_body_audit(
            snapshot.workspace_root(),
            &snapshot,
            FnBodyAuditOptions {
                crate_name: None,
                patterns: Some(vec!["unwrap".into()]),
                skip_test_fns: true,
                compilations,
            },
        )
        .unwrap();
        let mut files = output
            .findings
            .iter()
            .map(|finding| finding.file.clone())
            .collect::<Vec<_>>();
        files.sort();
        files.dedup();
        files
    };
    assert_eq!(unwrap_files(None), ["examples/demo.rs", "src/lib.rs"]);
    assert_eq!(unwrap_files(Some(libraries.clone())), ["src/lib.rs"]);

    let cycles = |compilations: Option<std::collections::BTreeSet<NodeId>>| {
        run_recursion_check(
            &snapshot,
            RecursionCheckOptions {
                crate_name: None,
                max_cycle_length: None,
                compilations,
            },
        )
        .unwrap()
        .cycles
        .into_iter()
        .flat_map(|cycle| cycle.fns)
        .collect::<Vec<_>>()
    };
    assert_eq!(cycles(None), ["demo::spin"]);
    assert!(cycles(Some(libraries)).is_empty());
}

#[test]
fn structural_audits_expand_and_coalesce_shared_source_compilations() {
    use std::collections::{BTreeSet, HashSet};

    use rmc_graph_model::ItemKind;

    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(
        "pub struct Common;\n\
             #[cfg(test)]\npub struct TestOnly;\n\
             pub static mut STATE: u8 = 0;\n",
    );
    let kinds = HashSet::from([ItemKind::Struct]);
    let docs = run_missing_docs_audit(
        &snapshot,
        MissingDocsAuditOptions {
            crate_name: Some("audit_fixture".to_string()),
            kind_filter: Some(kinds.clone()),
            skip_test_items: false,
            compilations: None,
        },
    )
    .unwrap();
    assert_eq!(
        docs.iter()
            .map(|finding| finding.qualified_name.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["audit_fixture::Common", "audit_fixture::TestOnly",])
    );
    assert_eq!(docs.len(), 2, "{docs:#?}");

    let derives = run_derive_audit(
        &snapshot,
        DeriveAuditOptions {
            crate_name: Some("audit_fixture".to_string()),
            kind_filter: Some(kinds),
            required_derives: HashSet::from(["Debug".to_string()]),
            pub_only: true,
            skip_test_items: false,
            compilations: None,
        },
    )
    .unwrap();
    assert_eq!(
        derives
            .iter()
            .map(|finding| finding.qualified_name.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["audit_fixture::Common", "audit_fixture::TestOnly",])
    );
    assert_eq!(derives.len(), 2, "{derives:#?}");

    let statics = run_mut_static_audit(&snapshot).unwrap();
    assert_eq!(statics.len(), 1, "{statics:#?}");
    assert_eq!(statics[0].qualified_name, "audit_fixture::STATE");
}

#[test]
fn structural_audits_fail_closed_on_declaration_uncertainty() {
    use std::collections::HashSet;

    // An item macro that the build cannot expand (no definition in the analyzed crate) keeps a
    // `declarations:generated_macro` gap. A local `macro_rules!` call is now expanded and
    // publishes its items, so it no longer gives this gap.
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(
        "external_items!();\n\
             pub struct Visible;\n",
    );
    let docs_error = run_missing_docs_audit(
        &snapshot,
        MissingDocsAuditOptions {
            crate_name: None,
            kind_filter: None,
            skip_test_items: false,
            compilations: None,
        },
    )
    .unwrap_err();
    let derive_error = run_derive_audit(
        &snapshot,
        DeriveAuditOptions {
            crate_name: None,
            kind_filter: None,
            required_derives: HashSet::from(["Debug".to_string()]),
            pub_only: true,
            skip_test_items: false,
            compilations: None,
        },
    )
    .unwrap_err();
    let static_error = run_mut_static_audit(&snapshot).unwrap_err();

    for (audit, error) in [
        ("missing_docs_audit", docs_error),
        ("derive_audit", derive_error),
        ("mut_static_audit", static_error),
    ] {
        assert!(
            matches!(
                error.downcast_ref::<GraphAuditError>(),
                Some(GraphAuditError::IncompleteCoverage { .. })
            ),
            "{error:#}"
        );
        let message = error.to_string();
        assert!(message.contains(audit), "{message}");
        assert!(
            message.contains("declarations:generated_macro"),
            "{message}"
        );
    }
}

/// Step 7 (output-7): a finding is proved when no uncertainty that can change its item covers
/// it.
#[test]
fn proved_output_keeps_only_the_findings_that_no_uncertainty_covers() {
    let uncertainty =
        |file: Option<&str>, span: Option<(u32, u32)>, reason: &str| AuditUncertainty {
            file: file.map(str::to_string),
            span,
            capability: "declarations".to_string(),
            reason: reason.to_string(),
            gap_ids: Vec::new(),
        };
    type Finding = (Option<&'static str>, Option<(u32, u32)>, &'static str);
    let findings: Vec<Finding> = vec![
        (Some("src/a.rs"), Some((10, 20)), "overlapped"),
        (Some("src/a.rs"), Some((20, 30)), "touching"),
        (Some("src/a.rs"), Some((30, 40)), "clear"),
        (Some("src/a.rs"), Some((50, 60)), "derive_output"),
        (Some("src/b.rs"), Some((5, 6)), "whole_file"),
        (None, None, "no_location"),
    ];
    let uncertainties = vec![
        uncertainty(Some("src/a.rs"), Some((15, 16)), "unknown_cfg"),
        uncertainty(Some("src/a.rs"), Some((40, 41)), "unknown_cfg"),
        // The output of a derive and the target of a path cannot change their item.
        uncertainty(Some("src/a.rs"), Some((50, 60)), "generated_macro"),
        uncertainty(Some("src/a.rs"), Some((52, 55)), "unresolved_path"),
        uncertainty(
            Some("src/b.rs"),
            None,
            "missing_positive_declarations_coverage",
        ),
        // A compilation gap with no file can hide an item, but it changes no finding.
        uncertainty(None, None, "unknown_cfg"),
    ];
    let output = proved_output(findings, uncertainties, |finding: &Finding| {
        (finding.0, finding.1)
    });
    let names = output
        .findings
        .iter()
        .map(|finding| finding.2)
        .collect::<Vec<_>>();
    assert_eq!(names, ["touching", "clear", "derive_output"]);
    assert_eq!(output.unproved_findings, 3);
    assert_eq!(output.uncertainties.len(), 6);

    // With no uncertainty, every finding is proved, also one with no location.
    let output = proved_output(
        vec![(None, None, "no_location")],
        Vec::new(),
        |finding: &Finding| (finding.0, finding.1),
    );
    assert_eq!(output.findings.len(), 1);
    assert_eq!(output.unproved_findings, 0);
}

/// Step 7 (output-7): the proved audits give their rows under a declaration uncertainty, where
/// the granular audits refuse.
#[test]
fn proved_audits_give_rows_under_declaration_uncertainty() {
    use std::collections::HashSet;

    use rmc_graph_model::ItemKind;

    let (workspace, _artifacts, snapshot) = native_audit_snapshot(
        "external_items!();\n\
             pub struct Visible;\n\
             pub static mut STATE: u8 = 0;\n",
    );
    let structs = || Some(HashSet::from([ItemKind::Struct]));
    let generated = |uncertainties: &[AuditUncertainty]| {
        uncertainties.iter().any(|uncertainty| {
            uncertainty.capability == "declarations" && uncertainty.reason == "generated_macro"
        })
    };
    let docs = run_missing_docs_audit_proved(
        &snapshot,
        MissingDocsAuditOptions {
            crate_name: None,
            kind_filter: structs(),
            skip_test_items: false,
            compilations: None,
        },
    )
    .unwrap();
    assert_eq!(
        docs.findings
            .iter()
            .map(|finding| finding.qualified_name.as_str())
            .collect::<Vec<_>>(),
        ["audit_fixture::Visible"]
    );
    assert_eq!(docs.unproved_findings, 0, "{docs:#?}");
    assert!(generated(&docs.uncertainties), "{docs:#?}");

    let derives = run_derive_audit_proved(
        &snapshot,
        DeriveAuditOptions {
            crate_name: Some("audit_fixture".to_string()),
            kind_filter: structs(),
            required_derives: HashSet::from(["Debug".to_string()]),
            pub_only: true,
            skip_test_items: false,
            compilations: None,
        },
    )
    .unwrap();
    assert_eq!(derives.findings.len(), 1, "{derives:#?}");
    assert_eq!(derives.findings[0].missing_derives, ["Debug"]);
    assert!(generated(&derives.uncertainties), "{derives:#?}");

    let statics = run_mut_static_audit_proved(&snapshot, MutStaticAuditOptions::default()).unwrap();
    assert_eq!(statics.findings.len(), 1, "{statics:#?}");
    assert_eq!(statics.findings[0].qualified_name, "audit_fixture::STATE");
    assert!(generated(&statics.uncertainties), "{statics:#?}");

    // A source that changed since the snapshot is uncertain as a whole file: its findings are
    // not proved, and the granular audit still refuses.
    let lib = workspace.path().join("src/lib.rs");
    let mut source = std::fs::read_to_string(&lib).unwrap();
    source.push_str("// changed\n");
    std::fs::write(&lib, source).unwrap();
    let options = || MissingDocsAuditOptions {
        crate_name: None,
        kind_filter: structs(),
        skip_test_items: false,
        compilations: None,
    };
    let changed = run_missing_docs_audit_proved(&snapshot, options()).unwrap();
    assert!(changed.findings.is_empty(), "{changed:#?}");
    assert_eq!(changed.unproved_findings, 1, "{changed:#?}");
    assert!(
        changed
            .uncertainties
            .iter()
            .any(
                |uncertainty| uncertainty.reason == "source_changed_since_snapshot"
                    && uncertainty.span.is_none()
            ),
        "{changed:#?}"
    );
    let error = run_missing_docs_audit(&snapshot, options()).unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<GraphAuditError>(),
            Some(GraphAuditError::IncompleteCoverage { .. })
        ),
        "{error:#}"
    );
}

/// Step 7 (output-7): the proved audits read only the admitted compilations, for the findings
/// and for the uncertainties.
#[test]
fn proved_audits_read_only_the_admitted_compilations() {
    use std::collections::{BTreeSet, HashSet};

    use rmc_graph_model::ItemKind;

    let manifest = "\
[package]\n\
name='audit-fixture'\n\
version='0.1.0'\n\
edition='2024'\n\
[[example]]\n\
name='demo'\n\
path='examples/demo.rs'\n";
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot_with_files(
        manifest,
        &[
            (
                "src/lib.rs",
                "pub struct Lib;\npub static mut LIB_STATE: u8 = 0;\n",
            ),
            (
                "examples/demo.rs",
                "external_items!();\npub struct Demo;\npub static mut DEMO_STATE: u8 = 0;\nfn main() {}\n",
            ),
        ],
    );
    let txn = snapshot.read_txn().unwrap();
    let mut libraries = BTreeSet::new();
    for row in txn.nodes().unwrap() {
        let (id, node) = row.unwrap();
        if node.kind == NodeKind::Crate && node.crate_target_kind.as_deref() == Some("lib") {
            libraries.insert(id);
        }
    }
    drop(txn);
    assert_eq!(libraries.len(), 1);

    let docs = |compilations: Option<BTreeSet<NodeId>>| {
        run_missing_docs_audit_proved(
            &snapshot,
            MissingDocsAuditOptions {
                crate_name: None,
                kind_filter: Some(HashSet::from([ItemKind::Struct])),
                skip_test_items: false,
                compilations,
            },
        )
        .unwrap()
    };
    let every = docs(None);
    let mut names = every
        .findings
        .iter()
        .map(|finding| finding.qualified_name.as_str())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["audit_fixture::Lib", "demo::Demo"], "{every:#?}");
    assert!(!every.uncertainties.is_empty(), "{every:#?}");

    let lib_only = docs(Some(libraries.clone()));
    assert_eq!(
        lib_only
            .findings
            .iter()
            .map(|finding| finding.qualified_name.as_str())
            .collect::<Vec<_>>(),
        ["audit_fixture::Lib"]
    );
    assert!(lib_only.uncertainties.is_empty(), "{lib_only:#?}");

    let statics = |compilations| {
        run_mut_static_audit_proved(
            &snapshot,
            MutStaticAuditOptions {
                crate_name: None,
                skip_test_items: false,
                compilations,
            },
        )
        .unwrap()
    };
    assert_eq!(statics(None).findings.len(), 2);
    let lib_statics = statics(Some(libraries));
    assert_eq!(lib_statics.findings.len(), 1, "{lib_statics:#?}");
    assert_eq!(
        lib_statics.findings[0].qualified_name,
        "audit_fixture::LIB_STATE"
    );
    assert!(lib_statics.uncertainties.is_empty(), "{lib_statics:#?}");
}

#[test]
fn native_audits_surface_persisted_uncertainty() {
    // An item macro that the build cannot expand persists `generated_macro` gaps; a local
    // `macro_rules!` call is now expanded and gives none.
    let (_workspace, _artifacts, snapshot) =
        native_audit_snapshot("external_items!();\npub fn visible() {}\n");
    let output = run_fn_body_audit(
        snapshot.workspace_root(),
        &snapshot,
        FnBodyAuditOptions {
            crate_name: None,
            patterns: None,
            skip_test_fns: true,
            compilations: None,
        },
    )
    .unwrap();
    assert!(
        output
            .uncertainties
            .iter()
            .any(|gap| gap.reason == "generated_macro")
    );
}

#[test]
fn native_audits_refuse_changed_source_as_explicit_uncertainty() {
    let (workspace, _artifacts, snapshot) =
        native_audit_snapshot("pub fn risky() { unsafe { core::ptr::read(0 as *const u8); } }\n");
    let path = workspace.path().join("src/lib.rs");
    let mut changed = std::fs::read(&path).unwrap();
    let position = changed.iter().position(|byte| *byte == b'r').unwrap();
    changed[position] = b'c';
    std::fs::write(&path, changed).unwrap();
    let output = run_unsafe_audit(snapshot.workspace_root(), &snapshot).unwrap();
    assert!(output.findings.is_empty());
    assert!(
        output
            .uncertainties
            .iter()
            .any(|gap| gap.reason == "source_changed_since_snapshot")
    );
}

/// M-007 / PR-10: alias/cast self-recursion must not look like a clean empty audit.
#[test]
fn m007_alias_self_recursion_is_not_clean_empty() {
    let (_workspace, _artifacts, snapshot) =
        native_audit_snapshot("pub fn recursive() { (recursive as fn())(); }\n");
    let output = run_fn_body_audit(
        snapshot.workspace_root(),
        &snapshot,
        FnBodyAuditOptions {
            crate_name: None,
            patterns: Some(vec!["self_recursion".to_string()]),
            skip_test_fns: true,
            compilations: None,
        },
    )
    .unwrap();
    let found = output
        .findings
        .iter()
        .any(|finding| finding.pattern == "self_recursion");
    let fail_open = output.uncertainties.iter().any(|uncertainty| {
        uncertainty.reason == "unresolved_self_recursion_alias_candidate"
            || uncertainty.reason == "unresolved_self_recursion_candidate"
    });
    assert!(
        found || fail_open,
        "M-007: alias self-recursion must yield a finding or uncertainty, got {output:#?}"
    );
}

/// M-007 / PR-10: complete parse/decl coverage allows definitive empty structural results.
#[test]
fn m007_complete_decl_coverage_allows_definitive_empty_structural_audit() {
    let (_workspace, _artifacts, snapshot) =
        native_audit_snapshot("/// documented\npub struct Documented;\n");
    let docs = run_missing_docs_audit(
        &snapshot,
        MissingDocsAuditOptions {
            crate_name: None,
            kind_filter: None,
            skip_test_items: true,
            compilations: None,
        },
    )
    .unwrap();
    assert!(
        docs.is_empty(),
        "fully documented unit with positive decl coverage may be empty: {docs:#?}"
    );
}

/// M-007 / PR-10: absent SourceParsing/Declarations coverage refuses definitive empty.
#[test]
fn m007_absent_source_coverage_refuses_definitive_empty_structural_audit() {
    use rmc_graph_model::{
        AnchorKind, CoverageKey, CoverageState, ExtractionModel, GraphDraft, ItemKind, Node,
        NodeKind, ResolutionScope, RustEdition, SemanticCapability, SourceAnchor, SourceFileFact,
    };
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
    use std::collections::BTreeMap;

    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(
        workspace_dir.path().join("Cargo.toml"),
        "[package]\nname='audit-fixture'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    let source = "pub struct Visible;\n";
    std::fs::write(workspace_dir.path().join("src/lib.rs"), source).unwrap();

    let workspace_hash = rmc_graph_model::workspace_hash(workspace_dir.path());
    let workspace_id = NodeId::from_components(&["m007", "workspace"]);
    let crate_id = NodeId::from_components(&["m007", "crate"]);
    let module_id = NodeId::from_components(&["m007", "module"]);
    let item_id = NodeId::from_components(&["m007", "item"]);
    let mut nodes = BTreeMap::new();
    nodes.insert(
        workspace_id,
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "audit_fixture".into(),
            qualified_name: "audit_fixture".into(),
            crate_id: None,
            parent_id: None,
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: None,
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    );
    nodes.insert(
        crate_id,
        Node {
            id: crate_id,
            kind: NodeKind::Crate,
            display_name: "audit_fixture".into(),
            qualified_name: "audit_fixture".into(),
            crate_id: Some(crate_id),
            parent_id: Some(workspace_id),
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".into()),
            attributes: Vec::new(),
            crate_target_kind: Some("lib".into()),
        },
    );
    nodes.insert(
        module_id,
        Node {
            id: module_id,
            kind: NodeKind::Module,
            display_name: "audit_fixture".into(),
            qualified_name: "audit_fixture".into(),
            crate_id: Some(crate_id),
            parent_id: Some(crate_id),
            item_kind: None,
            file: Some("src/lib.rs".into()),
            span: Some((0, source.len() as u32)),
            module_source_file: Some("src/lib.rs".into()),
            module_child_dir: Some("src".into()),
            visibility: Some("pub".into()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    );
    nodes.insert(
        item_id,
        Node {
            id: item_id,
            kind: NodeKind::Item,
            display_name: "Visible".into(),
            qualified_name: "audit_fixture::Visible".into(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Struct),
            file: Some("src/lib.rs".into()),
            span: Some((0, source.len() as u32)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".into()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    );
    let model = ExtractionModel {
        workspace_root: workspace_dir.path().to_path_buf(),
        workspace_hash,
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: vec![
            (workspace_id, crate_id),
            (crate_id, module_id),
            (module_id, item_id),
        ],
        signatures: Vec::new(),
        statics: Vec::new(),
        semantic_facts: Default::default(),
        trait_implementation_sets: Vec::new(),
    };
    let mut draft = GraphDraft::from_extraction_model(model).unwrap();
    let file = SourceFileFact::new(
        draft.workspace_hash(),
        "src/lib.rs".into(),
        source,
        [(crate_id, RustEdition::Rust2024)].into_iter().collect(),
    )
    .unwrap();
    draft
        .add_source_file(file.clone(), source.to_string())
        .unwrap();
    for node in draft.nodes().values().cloned().collect::<Vec<_>>() {
        let Some((start, end)) = node.span else {
            continue;
        };
        let kind = if node.kind == NodeKind::Module {
            AnchorKind::Module
        } else {
            AnchorKind::Declaration
        };
        let anchor = SourceAnchor::new(file.id, start, end, kind);
        draft.add_source_anchor(anchor.clone()).unwrap();
        draft.attach_node_anchor(node.id, anchor.id).unwrap();
    }
    // Item seal requires Refs/Calls; deliberately omit SourceParsing/Declarations.
    for capability in [SemanticCapability::References, SemanticCapability::Calls] {
        draft
            .set_coverage(
                CoverageKey::new(ResolutionScope::SemanticNode(item_id), capability),
                CoverageState::Complete,
            )
            .unwrap();
    }
    let graph = draft.seal().unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let artifacts = tempfile::tempdir().unwrap();
    let store = GraphStoreRoot::new(ArtifactRoot::open(artifacts.path()).unwrap().handle())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    persist_sealed_graph(
        &store,
        "m007-absent-coverage",
        &graph,
        "test",
        "test",
        "test",
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();

    let error = run_missing_docs_audit(
        &snapshot,
        MissingDocsAuditOptions {
            crate_name: None,
            kind_filter: None,
            skip_test_items: false,
            compilations: None,
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<GraphAuditError>(),
            Some(GraphAuditError::IncompleteCoverage { .. })
        ),
        "{error:#}"
    );
    let message = error.to_string();
    assert!(
        message.contains("missing_positive_source_parsing_coverage")
            || message.contains("missing_positive_declarations_coverage"),
        "{message}"
    );
}

/// Output-9 step 5: an expansion file (`__rmc_expansion/<id>.rs`) is not on disk; the graph
/// stores its rendered text. The audits read that text, so an expansion file is never a
/// `source_missing_since_snapshot` uncertainty. A missing coverage key of an expansion file
/// means that its output is not proved complete: one `expansion_output_incomplete` uncertainty
/// for the file, not one for each capability. The copies of one macro call (one for each
/// compilation, with the same call site and output) are read one time.
#[test]
fn audits_read_the_stored_text_of_an_expansion_file() {
    let (workspace, _artifacts, snapshot) = native_audit_snapshot(
        "macro_rules! make {\n\
             () => {\n\
                 /// Generated.\n\
                 pub fn generated() { unsafe { let _x = 1; } }\n\
             };\n\
         }\n\
         make!();\n\
         /// Visible.\n\
         pub struct Visible;\n",
    );
    let output = run_unsafe_audit(snapshot.workspace_root(), &snapshot).unwrap();
    assert!(
        output
            .uncertainties
            .iter()
            .all(|uncertainty| uncertainty.reason != "source_missing_since_snapshot"),
        "{output:#?}"
    );
    let mut per_expansion = std::collections::BTreeMap::<&str, usize>::new();
    for uncertainty in &output.uncertainties {
        if let Some(file) = uncertainty.file.as_deref() {
            if file.starts_with("__rmc_expansion/") {
                *per_expansion.entry(file).or_default() += 1;
                assert_eq!(
                    uncertainty.reason, "expansion_output_incomplete",
                    "{output:#?}"
                );
            }
        }
    }
    assert!(
        per_expansion.values().all(|count| *count == 1),
        "{output:#?}"
    );
    // The `unsafe` block of the macro output is read in the stored expansion text. It is
    // reported one time, at the workspace call site of the macro, with the expansion named in
    // `macro_output`: the copies of one output (two origins of one call, and the cfg(test) copy)
    // count one time.
    let in_macro = output
        .findings
        .iter()
        .filter(|finding| finding.macro_output.is_some())
        .collect::<Vec<_>>();
    assert_eq!(in_macro.len(), 1, "{output:#?}");
    let text = std::fs::read_to_string(workspace.path().join("src/lib.rs")).unwrap();
    let call_start = text.find("make!()").expect("the macro call") as u32;
    assert_eq!(in_macro[0].span.0, call_start, "{output:#?}");
    assert_eq!(in_macro[0].file, "src/lib.rs", "{output:#?}");
    assert!(
        in_macro[0]
            .macro_output
            .as_deref()
            .is_some_and(|path| path.starts_with("__rmc_expansion/")),
        "{output:#?}"
    );
    assert!(
        output
            .findings
            .iter()
            .all(|finding| !finding.file.starts_with("__rmc_expansion/")),
        "{output:#?}"
    );
}

/// Output-9 step 5: `derive(Clone, Copy)` expands to the compiler's own marker impl
/// `unsafe impl ::core::clone::TrivialClone`. That is no `unsafe` code that anyone wrote, so the
/// unsafe audit does not report it, although it reads the macro outputs.
#[test]
fn the_trivial_clone_marker_of_a_derive_is_not_an_unsafe_finding() {
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(
        "/// A point.\n#[derive(Debug, Clone, Copy, PartialEq, Eq)]\npub struct Point;\n",
    );
    let output = run_unsafe_audit(snapshot.workspace_root(), &snapshot).unwrap();
    assert!(output.findings.is_empty(), "{output:#?}");
}

#[test]
fn syntax_audits_skip_inline_cfg_test_and_test_fns_only_when_requested() {
    let source = "\
pub fn prod() { let _ = Some(1).unwrap(); let _ = std::sync::mpsc::channel::<u8>(); unsafe { let _ = 1; } }\n\
#[cfg(not(test))]\npub fn prod_not_test() { let _ = Some(2).expect(\"keep\"); }\n\
#[cfg(test)]\nmod tests { fn helper() { let _ = Some(3).unwrap(); let _ = std::sync::mpsc::channel::<u8>(); unsafe { let _ = 2; } } }\n\
#[test]\nfn standalone() { let _ = Some(4).expect(\"skip\"); }\n\
#[tokio::test]\nasync fn async_test() { let _ = Some(5).unwrap(); }\n\
#[cfg(all(feature = \"extra\", test))]\nfn gated_test() { let _ = Some(6).unwrap(); }\n";
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(source);
    let patterns =
        fn_body::parse_pattern_filter(Some(&["unwrap".into(), "expect".into()])).unwrap();
    for (skip, body_len, chan_len, unsafe_len) in [(true, 2, 1, 1), (false, 6, 2, 2)] {
        let body = fn_body::run(&snapshot, None, None, patterns.clone(), skip).unwrap();
        assert_eq!(body.findings.len(), body_len, "skip={skip}: {body:#?}");
        if skip {
            assert!(body.findings.iter().all(|f| matches!(
                f.qualified_name.as_deref(),
                Some("audit_fixture::prod" | "audit_fixture::prod_not_test")
            )));
        }
        assert_eq!(
            channel::run(&snapshot, None, None, skip)
                .unwrap()
                .findings
                .len(),
            chan_len,
            "skip={skip}"
        );
        assert_eq!(
            unsafe_blocks::run(&snapshot, None, None, skip)
                .unwrap()
                .findings
                .len(),
            unsafe_len,
            "skip={skip}"
        );
    }
}
