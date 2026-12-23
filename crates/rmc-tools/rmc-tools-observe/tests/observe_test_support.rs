use super::*;
use rmc_runtime::RuntimeState;
use std::collections::BTreeMap;

pub struct SnapshotCleanup {
    pub graph_store: rmc_graph_store::WorkspaceGraphStore,
    pub(super) salience_module_id: rmc_graph_model::NodeId,
}

impl Drop for SnapshotCleanup {
    fn drop(&mut self) {
        let _ = rmc_graph_store::clear_workspace_snapshots(&self.graph_store, false);
    }
}

pub fn first_text(result: &CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.clone())
        .expect("text result")
}

pub(super) fn synthetic_node_id(byte: u8) -> rmc_graph_model::NodeId {
    rmc_graph_model::NodeId::from_raw_bytes([byte; 32])
}

/// Open a fixture snapshot directly; a fixture that failed to publish is a test bug.
pub fn open_test_snapshot(
    runtime: &RuntimeState,
    directory: &str,
) -> rmc_graph_store::OpenedSnapshot {
    match crate::response::admit_workspace_snapshot(runtime, directory)
        .expect("admit fixture workspace")
    {
        crate::response::SnapshotAdmission::Ready(snapshot) => snapshot,
        crate::response::SnapshotAdmission::RequiresSetup(_) => {
            panic!("fixture snapshot must be published")
        }
    }
}

/// Number of synthetic export bindings persisted on `fixture::salience`.
/// Chosen to sit above the Overview exports cap (25) and below the
/// Inspect cap (50) so default responses truncate and compact ones don't.
pub(super) const FIXTURE_EXPORT_COUNT: usize = 30;

pub fn persist_synthetic_observe_fixture(workspace_root: &Path) -> SnapshotCleanup {
    persist_synthetic_observe_fixture_with(workspace_root, |_| {}, false)
}

/// Toolchain label of a fixture published with the native extractor identity (`native`).
pub(super) const NATIVE_FIXTURE_TOOLCHAIN: &str = "none: synthetic model";

/// [`persist_synthetic_observe_fixture`] with `edit` applied to the model before it is published
/// (a republish of a changed graph over the same sources); `native` publishes it with the native
/// extractor identity, which a warm edit session admits.
pub(super) fn persist_synthetic_observe_fixture_with(
    workspace_root: &Path,
    edit: impl FnOnce(&mut rmc_graph_model::ExtractionModel),
    native: bool,
) -> SnapshotCleanup {
    use rmc_graph_model::{
        Binding, BindingKind, BindingVisibility, ExtractionModel, ItemKind, Namespace, Node,
        NodeKind, Usage, UsageCategory, workspace_hash,
    };
    use rmc_graph_store::{
        clear_workspace_snapshots, compute_fingerprint, persist_complete_synthetic_model,
        test_graph_store,
    };

    let graph_store = test_graph_store(
        crate::test_support::test_artifact_root_path(),
        workspace_root,
    )
    .expect("derive graph store");
    let _ = clear_workspace_snapshots(&graph_store, false);
    std::fs::create_dir_all(workspace_root.join("src")).expect("create src");
    std::fs::write(
        workspace_root.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    let source = "pub fn caller() {\n    callee();\n}\n\npub fn callee() -> i32 {\n    1\n}\n\npub mod salience {\n    pub fn aaa_repeated() -> i32 {\n        1\n    }\n\n    pub fn zzz_distinct() -> i32 {\n        2\n    }\n}\n";
    std::fs::write(workspace_root.join("src/lib.rs"), source).expect("write lib.rs");

    let workspace_id = synthetic_node_id(1);
    let crate_id = synthetic_node_id(2);
    let module_id = synthetic_node_id(3);
    let caller_id = synthetic_node_id(4);
    let callee_id = synthetic_node_id(5);
    let salience_module_id = synthetic_node_id(6);
    let repeated_id = synthetic_node_id(7);
    let distinct_id = synthetic_node_id(8);
    let distinct_driver_one_id = synthetic_node_id(9);
    let distinct_driver_two_id = synthetic_node_id(10);
    let caller_start = source.find("pub fn caller").expect("caller start") as u32;
    let caller_end = source.find("\n\npub fn callee").expect("caller end") as u32;
    let callee_start = source.find("pub fn callee").expect("callee start") as u32;
    let callee_end = source.find("\n\npub mod salience").expect("callee end") as u32;
    let salience_start = source.find("pub mod salience").expect("salience start") as u32;
    let salience_end = source.len() as u32;
    let repeated_start = source.find("pub fn aaa_repeated").expect("repeated start") as u32;
    let repeated_end = source
        .find("\n\n    pub fn zzz_distinct")
        .expect("repeated end") as u32;
    let distinct_start = source.find("pub fn zzz_distinct").expect("distinct start") as u32;
    let distinct_end = salience_end - 2;
    let call_start = source.find("callee();").expect("call start") as u32;
    let call_end = call_start + "callee".len() as u32;

    let mut nodes = BTreeMap::new();
    for node in [
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "fixture-workspace".to_string(),
            qualified_name: "fixture-workspace".to_string(),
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
        Node {
            id: crate_id,
            kind: NodeKind::Crate,
            display_name: "fixture".to_string(),
            qualified_name: "fixture".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(workspace_id),
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: Some("lib".to_string()),
        },
        Node {
            id: module_id,
            kind: NodeKind::Module,
            display_name: "fixture".to_string(),
            qualified_name: "fixture".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(crate_id),
            item_kind: None,
            file: Some("src/lib.rs".to_string()),
            span: Some((0, source.len() as u32)),
            module_source_file: Some("src/lib.rs".to_string()),
            module_child_dir: Some("src".to_string()),
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: caller_id,
            kind: NodeKind::Item,
            display_name: "caller".to_string(),
            qualified_name: "fixture::caller".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((caller_start, caller_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: callee_id,
            kind: NodeKind::Item,
            display_name: "callee".to_string(),
            qualified_name: "fixture::callee".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((callee_start, callee_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: salience_module_id,
            kind: NodeKind::Module,
            display_name: "salience".to_string(),
            qualified_name: "fixture::salience".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: None,
            file: Some("src/lib.rs".to_string()),
            span: Some((salience_start, salience_end)),
            module_source_file: Some("src/lib.rs".to_string()),
            module_child_dir: Some("src/salience".to_string()),
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: repeated_id,
            kind: NodeKind::Item,
            display_name: "aaa_repeated".to_string(),
            qualified_name: "fixture::salience::aaa_repeated".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(salience_module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((repeated_start, repeated_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: distinct_id,
            kind: NodeKind::Item,
            display_name: "zzz_distinct".to_string(),
            qualified_name: "fixture::salience::zzz_distinct".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(salience_module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((distinct_start, distinct_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: distinct_driver_one_id,
            kind: NodeKind::Item,
            display_name: "driver_one".to_string(),
            qualified_name: "fixture::driver_one".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            // Synthetic centrality call sites extend just past the real
            // caller item. Give the modeled drivers lexical ranges that
            // own those sites without entering the callee declaration.
            span: Some((caller_start, callee_start)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: distinct_driver_two_id,
            kind: NodeKind::Item,
            display_name: "driver_two".to_string(),
            qualified_name: "fixture::driver_two".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((caller_start, callee_start)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    ] {
        nodes.insert(node.id, node);
    }

    let mut usages = vec![Usage {
        target: callee_id,
        consumer_module: module_id,
        file: "src/lib.rs".to_string(),
        start: call_start,
        end: call_end,
        category: UsageCategory::Read,
        reference_kind: rmc_graph_model::ReferenceKind::DirectCall,
        consumer_function: Some(caller_id),
    }];
    for offset in 0..3 {
        usages.push(Usage {
            target: repeated_id,
            consumer_module: module_id,
            file: "src/lib.rs".to_string(),
            start: call_start + offset,
            end: call_start + offset + 1,
            category: UsageCategory::Read,
            reference_kind: rmc_graph_model::ReferenceKind::DirectCall,
            consumer_function: Some(caller_id),
        });
    }
    for (offset, caller_id) in [(10, distinct_driver_one_id), (11, distinct_driver_two_id)] {
        usages.push(Usage {
            target: distinct_id,
            consumer_module: module_id,
            file: "src/lib.rs".to_string(),
            start: call_start + offset,
            end: call_start + offset + 1,
            category: UsageCategory::Read,
            reference_kind: rmc_graph_model::ReferenceKind::DirectCall,
            consumer_function: Some(caller_id),
        });
    }

    // Synthetic exports on the salience module: enough bindings that the
    // Overview exports cap (25) truncates a module-focus view. Names are
    // zero-padded so the deterministic visible_name sort keeps
    // export_00..export_24 as the capped head.
    let bindings = (0..FIXTURE_EXPORT_COUNT)
        .map(|index| Binding {
            from_module: salience_module_id,
            namespace: Namespace::Value,
            visible_name: format!("export_{index:02}"),
            target: if index % 2 == 0 {
                repeated_id
            } else {
                distinct_id
            },
            kind: BindingKind::Declared,
            visibility: BindingVisibility::Public,
            is_explicit_pub_use: false,
        })
        .collect();

    let model = ExtractionModel {
        workspace_root: workspace_root.to_path_buf(),
        workspace_hash: workspace_hash(workspace_root),
        workspace_id,
        nodes,
        bindings,
        usages,
        contains: vec![
            (workspace_id, crate_id),
            (crate_id, module_id),
            (module_id, caller_id),
            (module_id, callee_id),
            (module_id, salience_module_id),
            (module_id, distinct_driver_one_id),
            (module_id, distinct_driver_two_id),
            (salience_module_id, repeated_id),
            (salience_module_id, distinct_id),
        ],
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let mut model = model;
    edit(&mut model);
    let fingerprint = compute_fingerprint(&graph_store.workspace()).expect("compute fingerprint");
    if native {
        rmc_graph_store::persist_complete_synthetic_model_with_editions(
            &graph_store,
            &fingerprint,
            &model,
            Default::default(),
            rmc_graph_store::GRAPH_NATIVE_EXTRACTOR_VERSION,
            NATIVE_FIXTURE_TOOLCHAIN,
            rmc_graph_store::GRAPH_NATIVE_EXTRACTION_POLICY_ID,
        )
        .expect("persist native synthetic snapshot");
    } else {
        persist_complete_synthetic_model(&graph_store, &fingerprint, &model)
            .expect("persist synthetic snapshot");
    }
    SnapshotCleanup {
        graph_store,
        salience_module_id,
    }
}

pub fn callee_target() -> NavigationTargetParams {
    NavigationTargetParams {
        qualified_name: Some("fixture::callee".to_string()),
        file: None,
        byte_start: None,
        byte_end: None,
        line_start: None,
        line_end: None,
        node_id: None,
    }
}

pub(super) fn goto_callee_with(
    view_options: ReadViewOptionsParams,
    directory: &str,
) -> ObserveParams {
    ObserveParams {
        workspace: directory.to_string(),
        request: ObserveRequest::Goto(GotoParams {
            target: callee_target(),
            budget: None,
            allow_stale_snapshot: None,
            exports_consumer: None,
            exports_kind: None,
            view_options,
        }),
    }
}

pub(super) async fn observe_json(
    params: ObserveParams,
    runtime: &RuntimeState,
) -> serde_json::Value {
    rmc_tools_test_support::on_point_fixture::v2_flat_json(observe(params, runtime).await)
}

pub(super) fn goto_salience_module_with(
    view_options: ReadViewOptionsParams,
    directory: &str,
) -> ObserveParams {
    ObserveParams {
        workspace: directory.to_string(),
        request: ObserveRequest::Goto(GotoParams {
            target: NavigationTargetParams {
                qualified_name: Some("fixture::salience".to_string()),
                file: None,
                byte_start: None,
                byte_end: None,
                line_start: None,
                line_end: None,
                node_id: None,
            },
            budget: None,
            allow_stale_snapshot: None,
            exports_consumer: None,
            exports_kind: None,
            view_options,
        }),
    }
}

pub fn paged_show_body(
    directory: String,
    target: NavigationTargetParams,
    cursor: Option<String>,
    line_offset: Option<u32>,
    line_limit: Option<u32>,
) -> ObserveParams {
    ObserveParams {
        workspace: directory,
        request: ObserveRequest::ShowBody(ShowBodyParams {
            target,
            budget: None,
            allow_stale_snapshot: None,
            cursor,
            line_offset,
            line_limit,
            view_options: ReadViewOptionsParams::default(),
        }),
    }
}

pub(super) fn named_target(name: &str) -> NavigationTargetParams {
    NavigationTargetParams {
        qualified_name: Some(name.to_string()),
        ..Default::default()
    }
}

pub fn lookup_callee(directory: String) -> crate::params::DiscoverParams {
    crate::params::DiscoverParams {
        workspace: directory,
        request: crate::params::DiscoverRequest::Lookup(crate::params::LookupParams {
            name: "fixture::callee".to_string(),
            fuzzy: false,
            scope: None,
            kind: None,
            min_score: None,
            include_tests: None,
            include_examples: None,
        }),
        allow_stale_snapshot: None,
        include_coverage: None,
        pagination: Default::default(),
    }
}

/// Longest run of ASCII hex-digit chars in `s`.
fn longest_hex_run(s: &str) -> usize {
    let mut best = 0usize;
    let mut current = 0usize;
    for c in s.chars() {
        if c.is_ascii_hexdigit() {
            current += 1;
            best = best.max(current);
        } else {
            current = 0;
        }
    }
    best
}

/// Recursively collect JSON paths whose string values embed a raw-id-sized
/// hex run. The threshold of 32 catches both 64-char NodeId hex and
/// 32-char cluster-id hex. Known non-node-id digest fields are EXCLUDED by
/// field name instead of weakening the threshold, per the plan's locked
/// decisions: snapshot `fingerprint`/`fingerprints` variants are explicitly
/// out of scope. `map_pane.key` is no longer excluded: since PR-6 it is
/// only emitted at Inspect+ verbosity, so an Overview response carrying it
/// IS a leak this scan must catch.
pub(super) fn collect_raw_id_leaks(value: &serde_json::Value, path: &str, leaks: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => {
            if longest_hex_run(s) >= 32 {
                leaks.push(format!("{path} = {s}"));
            }
        }
        serde_json::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_raw_id_leaks(item, &format!("{path}[{index}]"), leaks);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                if key.contains("fingerprint") {
                    continue;
                }
                collect_raw_id_leaks(item, &format!("{path}.{key}"), leaks);
            }
        }
        _ => {}
    }
}

// ---- P10 R6: snapshot-bound reads under concurrent readers ----

/// Hang bound only; every ordering below is proved with `await_contention` or a held guard.
pub const READ_HANG: std::time::Duration = std::time::Duration::from_secs(120);

/// The graph binding a paged `show_body` response minted: the revision it rendered.
pub async fn paged_body_graph_binding(runtime: &RuntimeState, directory: String) -> String {
    let result = observe(
        paged_show_body(directory, callee_target(), None, None, Some(1)),
        runtime,
    )
    .await
    .expect("paged show_body");
    let json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(result));
    assert!(
        json["body"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("pub fn callee")),
        "{json}"
    );
    let cursor = json["page"]["next_cursor"].as_str().expect("next cursor");
    decode_body_cursor(cursor)
        .expect("decode cursor")
        .graph_binding
}

pub fn snapshot_graph_binding(snapshot: &rmc_graph_store::OpenedSnapshot) -> String {
    graph_cursor_binding(snapshot)
}

// ---- On-point fixture (slice 0c part 2): the end-to-end defect tests of the observe lenses ----

/// One `observe` call on the shared on-point fixture
/// (`rmc_tools_test_support::on_point_fixture`): `request` is the wire `request` object. A
/// refused call gives `{"error": {"code", "message", "data"}}`.
pub async fn on_point_observe(request: serde_json::Value) -> serde_json::Value {
    let fixture = rmc_tools_test_support::on_point_fixture::on_point();
    on_point_observe_at(fixture.runtime(), &fixture.directory(), request).await
}

/// [`on_point_observe`] with another workspace path, for example one that does not exist.
pub async fn on_point_observe_at(
    runtime: &RuntimeState,
    workspace: &str,
    request: serde_json::Value,
) -> serde_json::Value {
    let arguments = serde_json::json!({ "workspace": workspace, "request": request });
    match serde_json::from_value::<ObserveParams>(arguments) {
        Ok(params) => {
            rmc_tools_test_support::on_point_fixture::v2_flat_json(observe(params, runtime).await)
        }
        Err(error) => {
            serde_json::json!({ "error": { "code": -32602, "message": error.to_string() } })
        }
    }
}

/// The shared copy and two more fresh copies of the fixture. Node ids hash the copy's path, so the
/// three copies order the per-build copies of an item independently. A defect that keeps one
/// per-build copy at random (root cause 6.1) hides in all three only by chance: at most 1 in 64
/// for the tests that use this.
pub fn on_point_copies() -> Vec<&'static rmc_tools_test_support::on_point_fixture::OnPoint> {
    use rmc_tools_test_support::on_point_fixture::{OnPoint, off_runtime, on_point};
    static EXTRA: std::sync::OnceLock<Vec<OnPoint>> = std::sync::OnceLock::new();
    let extra = EXTRA
        .get_or_init(|| off_runtime(|| vec![OnPoint::build("copy-a"), OnPoint::build("copy-b")]));
    std::iter::once(on_point()).chain(extra.iter()).collect()
}

/// [`on_point_observe`] on one copy of the fixture.
pub async fn on_point_observe_in(
    fixture: &rmc_tools_test_support::on_point_fixture::OnPoint,
    request: serde_json::Value,
) -> serde_json::Value {
    on_point_observe_at(fixture.runtime(), &fixture.directory(), request).await
}

/// The next page of `page`: its `next_cursor` sent to `lens`, with `extra` params beside it.
pub async fn on_point_next_page(
    page: &serde_json::Value,
    lens: &str,
    extra: serde_json::Value,
) -> serde_json::Value {
    let fixture = rmc_tools_test_support::on_point_fixture::on_point();
    on_point_next_page_in(fixture, page, lens, extra).await
}

/// [`on_point_next_page`] on one copy of the fixture.
pub async fn on_point_next_page_in(
    fixture: &rmc_tools_test_support::on_point_fixture::OnPoint,
    page: &serde_json::Value,
    lens: &str,
    extra: serde_json::Value,
) -> serde_json::Value {
    let cursor = page
        .pointer("/page/next_cursor")
        .cloned()
        .unwrap_or_else(|| panic!("a next cursor: {page:#}"));
    let mut params = serde_json::json!({ "cursor": cursor });
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            params[key] = value.clone();
        }
    }
    on_point_observe_in(
        fixture,
        serde_json::json!({ "lens": lens, "params": params }),
    )
    .await
}

/// The text of a response without its coverage blocks, lower case, to search for what it says.
pub fn on_point_said(value: &serde_json::Value) -> String {
    fn strip(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                map.remove("coverage");
                map.remove("semantic_coverage");
                map.values_mut().for_each(strip);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut value = value.clone();
    strip(&mut value);
    value.to_string().to_lowercase()
}
