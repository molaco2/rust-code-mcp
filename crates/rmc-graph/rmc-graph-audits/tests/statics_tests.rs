//! `mut_static_audit` over a persisted static fixture. Moved from the consumer target
//! `extraction` (`rmc-native-integration-tests`, integration-tests split step 7). The
//! static-metadata round trip of the same fixture is a rust-frontend test
//! (`rmc-graph-query-references`, `extraction_tests`).

use super::SnapshotAuditsExt;
use rmc_graph_model::{
    ExtractionModel, ItemKind, Node, NodeId, NodeKind, StaticMetadata, workspace_hash,
};
use rmc_graph_store::{OpenedSnapshot, persist_test_model_at};
use std::collections::BTreeMap;
use std::sync::OnceLock;

struct StaticFixtureSnap {
    _workspace_td: tempfile::TempDir,
    _data_td: tempfile::TempDir,
    snap: OpenedSnapshot,
}

fn static_fixture_snapshot() -> &'static OpenedSnapshot {
    static CACHE: OnceLock<StaticFixtureSnap> = OnceLock::new();
    &CACHE
        .get_or_init(|| {
            let workspace_td = tempfile::tempdir().expect("create workspace tempdir");
            let data_td = tempfile::tempdir().expect("create graph data tempdir");
            let workspace_hash = workspace_hash(workspace_td.path());
            let workspace_id = NodeId::from_components(&[&workspace_hash, "workspace"]);
            let crate_id = NodeId::from_components(&["static-fixture", "crate"]);
            let module_id = NodeId::from_components(&["static-fixture", "module"]);
            let global_count_id = NodeId::from_components(&["static-fixture", "GLOBAL_COUNT"]);
            let name_cache_id = NodeId::from_components(&["static-fixture", "NAME_CACHE"]);
            let values_id = NodeId::from_components(&["static-fixture", "VALUES"]);
            let mut nodes = BTreeMap::new();
            nodes.insert(
                workspace_id,
                Node {
                    id: workspace_id,
                    kind: NodeKind::Workspace,
                    display_name: "static fixture".into(),
                    qualified_name: "static_fixture_crate".into(),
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
                    display_name: "static_fixture_crate".into(),
                    qualified_name: "static_fixture_crate".into(),
                    crate_id: Some(crate_id),
                    parent_id: Some(workspace_id),
                    item_kind: None,
                    file: None,
                    span: None,
                    module_source_file: None,
                    module_child_dir: None,
                    visibility: None,
                    attributes: Vec::new(),
                    crate_target_kind: Some("lib".into()),
                },
            );
            nodes.insert(
                module_id,
                Node {
                    id: module_id,
                    kind: NodeKind::Module,
                    display_name: "static_fixture_crate".into(),
                    qualified_name: "static_fixture_crate".into(),
                    crate_id: Some(crate_id),
                    parent_id: Some(crate_id),
                    item_kind: None,
                    file: Some("src/lib.rs".into()),
                    span: Some((0, 1)),
                    module_source_file: Some("src/lib.rs".into()),
                    module_child_dir: Some("src".into()),
                    visibility: Some("pub".into()),
                    attributes: Vec::new(),
                    crate_target_kind: None,
                },
            );
            for (id, name, span) in [
                (global_count_id, "GLOBAL_COUNT", (0, 1)),
                (name_cache_id, "NAME_CACHE", (1, 2)),
                (values_id, "VALUES", (2, 3)),
            ] {
                nodes.insert(
                    id,
                    Node {
                        id,
                        kind: NodeKind::Item,
                        display_name: name.into(),
                        qualified_name: format!("static_fixture_crate::{name}"),
                        crate_id: Some(crate_id),
                        parent_id: Some(module_id),
                        item_kind: Some(ItemKind::Static),
                        file: Some("src/lib.rs".into()),
                        span: Some(span),
                        module_source_file: None,
                        module_child_dir: None,
                        visibility: Some("pub".into()),
                        attributes: Vec::new(),
                        crate_target_kind: None,
                    },
                );
            }
            let model = ExtractionModel {
                semantic_facts: Default::default(),
                workspace_root: workspace_td.path().to_path_buf(),
                workspace_hash,
                workspace_id,
                nodes,
                bindings: Vec::new(),
                usages: Vec::new(),
                contains: vec![
                    (workspace_id, crate_id),
                    (crate_id, module_id),
                    (module_id, global_count_id),
                    (module_id, name_cache_id),
                    (module_id, values_id),
                ],
                signatures: Vec::new(),
                statics: vec![
                    (
                        global_count_id,
                        StaticMetadata {
                            type_string: "usize".into(),
                            is_mut: true,
                        },
                    ),
                    (
                        name_cache_id,
                        StaticMetadata {
                            type_string: "OnceLock<String>".into(),
                            is_mut: false,
                        },
                    ),
                    (
                        values_id,
                        StaticMetadata {
                            type_string: "LazyLock<Vec<usize>>".into(),
                            is_mut: false,
                        },
                    ),
                ],
                trait_implementation_sets: Vec::new(),
            };
            let snap = persist_test_model_at(data_td.path(), &model)
                .expect("persist static fixture graph");
            StaticFixtureSnap {
                _workspace_td: workspace_td,
                _data_td: data_td,
                snap,
            }
        })
        .snap
}

#[test]
fn audit_smoke_does_not_error() {
    let snap = static_fixture_snapshot();
    let findings = snap
        .mut_static_audit()
        .expect("mut_static_audit should not error");
    for f in &findings {
        assert!(!f.qualified_name.is_empty());
        assert!(!f.matched_pattern.is_empty());
    }
}

#[test]
fn audit_detects_known_static_mut() {
    let snap = static_fixture_snapshot();
    let findings = snap
        .mut_static_audit()
        .expect("mut_static_audit should not error");
    let global_count = findings.iter().find(|f| {
        f.qualified_name == "static_fixture_crate::GLOBAL_COUNT"
            && f.matched_pattern == "static mut"
    });
    assert!(
        global_count.is_some(),
        "expected `static_fixture_crate::GLOBAL_COUNT` to surface as static mut; found: {:?}",
        findings
            .iter()
            .map(|f| (&f.qualified_name, &f.matched_pattern))
            .collect::<Vec<_>>()
    );
}

