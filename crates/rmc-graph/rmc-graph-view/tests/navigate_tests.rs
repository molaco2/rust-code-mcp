// rmc-boundary: legacy-cargo
use super::*;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::test_support::{fixture, id};
use crate::{
    ContextScale, Location, NavStep, NavigationTarget, Navigator, SpanTranslator, TrailKind,
    ViewError,
};
use rmc_graph_model::{ExtractionModel, ItemKind, Node, Usage, UsageCategory, workspace_hash};
use rmc_graph_store::{
    compute_fingerprint, open_current, persist_complete_synthetic_model, test_graph_store,
    test_workspace,
};

fn indexed_id(prefix: u8, index: u32) -> NodeId {
    let mut bytes = [prefix; 32];
    bytes[28..].copy_from_slice(&index.to_be_bytes());
    NodeId::from_raw_bytes(bytes)
}

#[test]
fn goto_zoom_callers_and_trails_work_over_synthetic_snapshot() {
    let fixture = fixture();
    let nav = Navigator::new(&fixture.snap).with_budget(20_000);

    let callee_view = nav
        .goto_target(NavigationTarget::QualifiedName(
            "fixture::callee".to_string(),
        ))
        .expect("goto callee");
    assert_eq!(callee_view.focus(), &Location::Item(fixture.callee_id));
    assert_eq!(
        callee_view
            .focal_node()
            .expect("focal node")
            .qualified_name(),
        "fixture::callee"
    );

    let body_view = nav.zoom_in(&callee_view).expect("zoom into body");
    assert_eq!(body_view.scale(), ContextScale::Body);
    let item_view = nav.zoom_out(&body_view).expect("zoom out to item");
    assert_eq!(item_view.focus(), &Location::Item(fixture.callee_id));

    let calls_view = nav.show_callers(&callee_view, 2).expect("show callers");
    let calls = calls_view.callgraph().expect("callgraph");
    assert_eq!(calls.depth(), 2);
    assert_eq!(calls.callers().len(), 1);
    assert_eq!(
        calls.callers()[0].caller_qualified_name.as_deref(),
        Some("fixture::caller")
    );

    let trail_view = nav
        .follow_hyperedge(&callee_view, TrailKind::Callers)
        .expect("caller trail");
    assert!(
        trail_view
            .trail()
            .iter()
            .any(|slot| slot.label() == "fixture::caller")
    );

    let followed = nav
        .follow_trail(
            NavigationTarget::QualifiedName("fixture::caller".to_string()),
            &[NavStep::FollowTrail(TrailKind::Callees)],
        )
        .expect("follow callee trail");
    assert!(
        followed
            .trail()
            .iter()
            .any(|slot| slot.label() == "fixture::callee")
    );
}

/// Output-7 step 16b: a zoom in from an item gives the body rule and one candidate, and a callers
/// or callees trail row gives the file and the byte span of its call.
#[test]
fn zoom_in_pick_from_an_item_and_call_trail_rows_with_their_call_sites() {
    let fixture = fixture();
    let nav = Navigator::new(&fixture.snap).with_budget(20_000);
    let callee_view = nav
        .goto_target(NavigationTarget::QualifiedName(
            "fixture::callee".to_string(),
        ))
        .expect("goto callee");
    let (body_view, pick) = nav.zoom_in_with_pick(&callee_view).expect("zoom into body");
    assert_eq!(pick.rule(), crate::ZOOM_RULE_ITEM);
    assert_eq!(pick.candidates().len(), 1);
    assert_eq!(pick.candidates()[0].location(), body_view.focus());
    assert_eq!(pick.candidates()[0].qualified_name(), "fixture::callee");

    for (focus, kind) in [
        (&callee_view, TrailKind::Callers),
        (
            &nav.goto_target(NavigationTarget::QualifiedName(
                "fixture::caller".to_string(),
            ))
            .expect("goto caller"),
            TrailKind::Callees,
        ),
    ] {
        let trail = nav.follow_hyperedge(focus, kind).expect("call trail");
        assert!(!trail.trail().is_empty(), "{kind:?} trail has rows");
        for slot in trail.trail() {
            let site = slot
                .call_site()
                .expect("a call trail row has its call site");
            assert!(!site.file().is_empty());
            assert!(site.span()[0] < site.span()[1], "{:?}", site.span());
        }
    }
}

#[test]
fn follow_trail_views_gives_the_start_view_and_one_view_per_step() {
    let fixture = fixture();
    let nav = Navigator::new(&fixture.snap).with_budget(20_000);
    let start = NavigationTarget::QualifiedName("fixture::caller".to_string());
    let steps = [
        NavStep::FollowTrail(TrailKind::Callees),
        NavStep::Goto(NavigationTarget::QualifiedName(
            "fixture::callee".to_string(),
        )),
        NavStep::ShowCallers(1),
    ];
    let views = nav
        .follow_trail_views(start.clone(), &steps)
        .expect("trail views");
    assert_eq!(views.len(), steps.len() + 1);
    assert_eq!(views[0].focus(), &Location::Item(fixture.caller_id));
    assert!(views[0].trail().is_empty());
    assert!(
        views[1]
            .trail()
            .iter()
            .any(|slot| slot.label() == "fixture::callee")
    );
    assert_eq!(views[2].focus(), &Location::Item(fixture.callee_id));
    assert!(views[2].callgraph().is_none());
    assert!(views[3].callgraph().is_some());
    // The last view is the trail's result.
    let followed = nav.follow_trail(start, &steps).expect("follow trail");
    assert_eq!(followed.focus(), views[3].focus());
    assert_eq!(
        followed.callgraph().map(|calls| calls.callers().len()),
        views[3].callgraph().map(|calls| calls.callers().len())
    );
}

#[test]
fn reverse_call_tree_excludes_function_value_references() {
    let fixture = fixture();
    let nav = Navigator::new(&fixture.snap).with_budget(20_000);
    let callee_view = nav
        .goto_target(NavigationTarget::QualifiedName(
            "fixture::callee".to_string(),
        ))
        .expect("goto callee");

    let calls_view = nav
        .show_callers(&callee_view, 2)
        .expect("show recursive callers");
    let calls = calls_view.callgraph().expect("callgraph");
    assert_eq!(calls.callers().len(), 1, "the direct call remains visible");

    let reverse = calls.callers_tree().expect("reverse caller tree");
    assert_eq!(reverse.fn_qualified_name, "fixture::callee");
    assert_eq!(reverse.callees.len(), 1, "caller directly invokes callee");
    assert_eq!(reverse.callees[0].fn_qualified_name, "fixture::caller");
    assert!(
        reverse.callees[0].callees.is_empty(),
        "callee merely takes caller as a function value; that reference must not create the reverse edge caller <- callee or a false call cycle"
    );
    assert!(!reverse.callees[0].truncated_at_cycle);
}
struct ShiftTranslator {
    file: PathBuf,
    delta: u32,
}

impl SpanTranslator for ShiftTranslator {
    fn to_current(&self, file: &Path, start: u32, end: u32) -> Option<(u32, u32)> {
        (file == self.file).then_some((start + self.delta, end + self.delta))
    }
}

/// On-point slice 2 (changed on purpose; it was `show_body_refuses_stale_snapshot_...`): without a
/// translator, a body is refused when its own file changed (`BodyFileChanged`), and served when the
/// snapshot is stale only because of another file.
#[test]
fn show_body_refuses_a_changed_body_file_without_translator_and_uses_translated_span() {
    let fixture = fixture();
    let nav = Navigator::new(&fixture.snap).with_budget(20_000);
    let callee_view = nav
        .goto_target(NavigationTarget::QualifiedName(
            "fixture::callee".to_string(),
        ))
        .expect("goto callee");

    // Another source file makes the snapshot stale; the body file is unchanged and is served.
    std::fs::write(
        fixture.workspace_root.path().join("src/other.rs"),
        "pub fn other() {}\n",
    )
    .expect("add a file");
    assert!(
        crate::snapshot_freshness::snapshot_freshness(&fixture.snap)
            .expect("freshness")
            .stale,
        "a new source file makes the snapshot stale"
    );
    let served = nav
        .show_body(&callee_view)
        .expect("the body of an unchanged file is served from a stale snapshot");
    assert!(
        served
            .body()
            .expect("body")
            .text()
            .contains("pub fn callee() -> i32")
    );

    let prefix = "// inserted line\n";
    std::fs::write(
        fixture.workspace_root.path().join("src/lib.rs"),
        format!("{prefix}{}", fixture.source),
    )
    .expect("rewrite lib.rs");
    let error = nav
        .show_body(&callee_view)
        .expect_err("a changed body file is refused without translator");
    assert!(
        matches!(&error, ViewError::BodyFileChanged { file, .. } if file == "src/lib.rs"),
        "{error:?}"
    );

    let translator = ShiftTranslator {
        file: PathBuf::from("src/lib.rs"),
        delta: prefix.len() as u32,
    };
    let translated = Navigator::new(&fixture.snap)
        .with_budget(20_000)
        .with_span_translator(&translator)
        .show_body(&callee_view)
        .expect("translated body");
    let body = translated.body().expect("body");
    assert!(body.text().contains("pub fn callee() -> i32"));
    assert_eq!(
        body.bytes().start(),
        fixture.callee_span.0 + prefix.len() as u32
    );
}
#[derive(Clone, Copy)]
struct ChildSpec {
    name: &'static str,
    kind: NodeKind,
    item_kind: Option<ItemKind>,
    visibility: Option<&'static str>,
    span_len: u32,
    call_sites: u32,
    distinct_callers: u32,
}

impl ChildSpec {
    fn item(
        name: &'static str,
        item_kind: ItemKind,
        visibility: Option<&'static str>,
        span_len: u32,
    ) -> Self {
        Self {
            name,
            kind: NodeKind::Item,
            item_kind: Some(item_kind),
            visibility,
            span_len,
            call_sites: 0,
            distinct_callers: 0,
        }
    }

    fn submodule(name: &'static str, visibility: Option<&'static str>) -> Self {
        Self {
            name,
            kind: NodeKind::Module,
            item_kind: None,
            visibility,
            span_len: 10,
            call_sites: 0,
            distinct_callers: 0,
        }
    }

    fn with_callers(mut self, callers: u32) -> Self {
        self.call_sites = callers;
        self.distinct_callers = u32::from(callers > 0);
        self
    }

    fn with_distinct_callers(mut self, callers: u32) -> Self {
        self.call_sites = callers;
        self.distinct_callers = callers;
        self
    }
}

struct SalienceFixture {
    _data_dir: tempfile::TempDir,
    _workspace_root: tempfile::TempDir,
    snap: OpenedSnapshot,
    module_id: NodeId,
    ids: HashMap<&'static str, NodeId>,
}

/// Persist a synthetic single-module snapshot whose root module contains the
/// given children (plus, per child, synthetic call sites so `who_calls`
/// reports caller centrality). RA-free and deterministic.
fn salience_fixture(children: &[ChildSpec]) -> SalienceFixture {
    let workspace_root = tempfile::tempdir().expect("workspace tempdir");
    std::fs::write(
        workspace_root.path().join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::create_dir_all(workspace_root.path().join("src")).expect("create src");
    let source = " ".repeat(4096);
    std::fs::write(workspace_root.path().join("src/lib.rs"), &source).expect("write lib.rs");

    let workspace_id = id(1);
    let crate_id = id(2);
    let module_id = id(3);
    let shared_driver_id = indexed_id(200, 0);

    let mut nodes = BTreeMap::new();
    nodes.insert(
        workspace_id,
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "ws".to_string(),
            qualified_name: "ws".to_string(),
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
    );
    nodes.insert(
        module_id,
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
    );

    let mut contains = vec![(workspace_id, crate_id), (crate_id, module_id)];
    let mut usages = Vec::new();
    let mut ids = HashMap::new();
    let mut next_distinct_caller = 1u32;

    let add_caller_node = |nodes: &mut BTreeMap<NodeId, Node>, caller_id: NodeId, name: String| {
        nodes.entry(caller_id).or_insert_with(|| Node {
            id: caller_id,
            kind: NodeKind::Item,
            display_name: name.clone(),
            qualified_name: format!("fixture::{name}"),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            // Synthetic call sites are distributed across the fixture file.
            // Keep each modeled caller's lexical range large enough to own the
            // sites attributed to it under the sealed usage contract.
            span: Some((0, source.len() as u32)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        });
    };

    for (index, spec) in children.iter().enumerate() {
        let child_id = id(10 + index as u8);
        ids.insert(spec.name, child_id);
        nodes.insert(
            child_id,
            Node {
                id: child_id,
                kind: spec.kind,
                display_name: spec.name.to_string(),
                qualified_name: format!("fixture::{}", spec.name),
                crate_id: Some(crate_id),
                parent_id: Some(module_id),
                item_kind: spec.item_kind,
                file: Some("src/lib.rs".to_string()),
                span: Some((0, spec.span_len)),
                module_source_file: (spec.kind == NodeKind::Module)
                    .then(|| "src/lib.rs".to_string()),
                module_child_dir: (spec.kind == NodeKind::Module)
                    .then(|| format!("src/{}", spec.name)),
                visibility: spec.visibility.map(|v| v.to_string()),
                attributes: Vec::new(),
                crate_target_kind: None,
            },
        );
        contains.push((module_id, child_id));
        if spec.call_sites == 0 {
            continue;
        }

        let distinct_callers = spec.distinct_callers.max(1).min(spec.call_sites);
        let mut caller_ids = Vec::with_capacity(distinct_callers as usize);
        if distinct_callers == 1 {
            add_caller_node(&mut nodes, shared_driver_id, "driver".to_string());
            caller_ids.push(shared_driver_id);
        } else {
            for caller_index in 0..distinct_callers {
                let caller_id = indexed_id(201, next_distinct_caller);
                next_distinct_caller += 1;
                add_caller_node(
                    &mut nodes,
                    caller_id,
                    format!("driver_{}_{}", spec.name, caller_index),
                );
                caller_ids.push(caller_id);
            }
        }

        for site_index in 0..spec.call_sites {
            let caller_id = caller_ids[site_index as usize % caller_ids.len()];
            let start = index as u32 * 100 + site_index;
            usages.push(Usage {
                target: child_id,
                consumer_module: module_id,
                file: "src/lib.rs".to_string(),
                start,
                end: start + 1,
                category: UsageCategory::Read,
                reference_kind: rmc_graph_model::ReferenceKind::DirectCall,
                consumer_function: Some(caller_id),
            });
        }
    }
    let missing_contains: Vec<_> = nodes
        .values()
        .filter_map(|node| {
            node.parent_id
                .filter(|parent| !contains.contains(&(*parent, node.id)))
                .map(|parent| (parent, node.id))
        })
        .collect();
    contains.extend(missing_contains);

    let model = ExtractionModel {
        workspace_root: workspace_root.path().to_path_buf(),
        workspace_hash: workspace_hash(workspace_root.path()),
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages,
        contains,
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };

    let data_dir = tempfile::tempdir().expect("data tempdir");
    let store = test_graph_store(data_dir.path(), workspace_root.path()).unwrap();
    let fingerprint = compute_fingerprint(&store.workspace()).expect("compute fingerprint");
    persist_complete_synthetic_model(&store, &fingerprint, &model).expect("persist model");
    let snap = open_current(&store)
        .expect("open current")
        .expect("current snapshot");

    SalienceFixture {
        _data_dir: data_dir,
        _workspace_root: workspace_root,
        snap,
        module_id,
        ids,
    }
}

/// Zoom into the fixture's root module and return the resulting focus location.
fn zoom_into_module(fx: &SalienceFixture) -> Location {
    let nav = Navigator::new(&fx.snap).with_budget(50_000);
    let module_view = nav
        .goto(Location::Module(fx.module_id))
        .expect("goto module");
    nav.zoom_in(&module_view).expect("zoom in").focus().clone()
}

struct ExtractedSalienceFixture {
    _data_dir: tempfile::TempDir,
    _workspace_root: tempfile::TempDir,
    snap: OpenedSnapshot,
}

fn extracted_salience_fixture() -> ExtractedSalienceFixture {
    let workspace_root = tempfile::tempdir().expect("workspace tempdir");
    std::fs::write(
        workspace_root.path().join("Cargo.toml"),
        "[package]\nname = \"zoom_salience_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::create_dir_all(workspace_root.path().join("src")).expect("create src");
    std::fs::write(
        workspace_root.path().join("src/lib.rs"),
        r#"
pub mod visibility_rank {
    fn aaa_private() -> u32 {
        1
    }

    pub fn zzz_public() -> u32 {
        2
    }
}

pub mod size_rank {
    pub fn aaa_small() -> u32 {
        1
    }

    pub fn zzz_large() -> u32 {
        let values = [1, 2, 3, 4, 5, 6, 7, 8];
        values.iter().copied().sum()
    }
}
"#,
    )
    .expect("write lib.rs");

    let data_dir = tempfile::tempdir().expect("data tempdir");
    let store = test_graph_store(data_dir.path(), workspace_root.path()).unwrap();
    rmc_graph_build::build_and_persist(
        &test_workspace(workspace_root.path()).unwrap(),
        &store,
        rmc_graph_build::BuildOptions::legacy_cargo(),
    )
    .expect("build extracted snapshot");
    let snap = open_current(&store)
        .expect("open current")
        .expect("current snapshot");

    ExtractedSalienceFixture {
        _data_dir: data_dir,
        _workspace_root: workspace_root,
        snap,
    }
}

fn zoom_into_qualified_module(snap: &OpenedSnapshot, qualified_name: &str) -> String {
    let nav = Navigator::new(snap).with_budget(50_000);
    let module_view = nav
        .goto_target(NavigationTarget::QualifiedName(qualified_name.to_string()))
        .expect("goto module");
    nav.zoom_in(&module_view)
        .expect("zoom in")
        .focal_node()
        .expect("focal node")
        .qualified_name()
        .to_string()
}

#[test]
fn zoom_in_prefers_type_over_alphabetically_first_const() {
    // The const is alphabetically first AND larger, but a named type outranks a
    // bare constant, so zoom lands on the struct.
    let fx = salience_fixture(&[
        ChildSpec::item("aaa_const", ItemKind::Const, Some("pub"), 1000),
        ChildSpec::item("zzz_struct", ItemKind::Struct, Some("pub"), 1),
    ]);
    assert_eq!(zoom_into_module(&fx), Location::Item(fx.ids["zzz_struct"]));
}

/// Output-7 step 16b: the pick of a module zoom gives the salience rule and every child in rank
/// order, with its signals; the first candidate is the view that zoom in returns.
#[test]
fn zoom_in_pick_gives_the_module_rule_and_the_children_in_rank_order() {
    let fx = salience_fixture(&[
        ChildSpec::item("aaa_const", ItemKind::Const, Some("pub"), 1000),
        ChildSpec::item("zzz_struct", ItemKind::Struct, Some("pub"), 1),
    ]);
    let nav = Navigator::new(&fx.snap).with_budget(50_000);
    let module_view = nav
        .goto(Location::Module(fx.module_id))
        .expect("goto module");
    let (view, pick) = nav.zoom_in_with_pick(&module_view).expect("zoom in");
    assert_eq!(pick.rule(), crate::ZOOM_RULE_MODULE);
    let candidates = pick.candidates();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].location(), view.focus());
    assert_eq!(
        candidates[0].location(),
        &Location::Item(fx.ids["zzz_struct"])
    );
    assert_eq!(
        candidates[1].location(),
        &Location::Item(fx.ids["aaa_const"])
    );
    let first = candidates[0].salience().expect("module signals");
    let second = candidates[1].salience().expect("module signals");
    assert_eq!((first.kind_rank, second.kind_rank), (4, 1));
    assert_eq!(first.visibility.as_deref(), Some("pub"));
    assert_eq!(second.size_bytes, 1000);
}

#[test]
fn zoom_in_prefers_public_over_private_same_kind() {
    let fx = salience_fixture(&[
        ChildSpec::item("aaa_fn", ItemKind::Function, None, 10),
        ChildSpec::item("zzz_fn", ItemKind::Function, Some("pub"), 10),
    ]);
    assert_eq!(zoom_into_module(&fx), Location::Item(fx.ids["zzz_fn"]));
}

#[test]
fn zoom_in_prefers_more_central_same_kind_and_visibility() {
    let fx = salience_fixture(&[
        ChildSpec::item("aaa_fn", ItemKind::Function, Some("pub"), 10),
        ChildSpec::item("zzz_fn", ItemKind::Function, Some("pub"), 10).with_callers(2),
    ]);
    assert_eq!(zoom_into_module(&fx), Location::Item(fx.ids["zzz_fn"]));
}

#[test]
fn zoom_in_counts_distinct_callers_not_repeated_call_sites() {
    let fx = salience_fixture(&[
        ChildSpec::item("aaa_repeated", ItemKind::Function, Some("pub"), 10).with_callers(3),
        ChildSpec::item("zzz_distinct", ItemKind::Function, Some("pub"), 10)
            .with_distinct_callers(2),
    ]);
    assert_eq!(
        zoom_into_module(&fx),
        Location::Item(fx.ids["zzz_distinct"])
    );
}

#[test]
fn zoom_in_prefers_larger_when_kind_visibility_centrality_tie() {
    let fx = salience_fixture(&[
        ChildSpec::item("aaa_struct", ItemKind::Struct, Some("pub"), 1),
        ChildSpec::item("zzz_struct", ItemKind::Struct, Some("pub"), 1000),
    ]);
    assert_eq!(zoom_into_module(&fx), Location::Item(fx.ids["zzz_struct"]));
}

#[test]
fn zoom_in_prefers_submodule_over_const() {
    let fx = salience_fixture(&[
        ChildSpec::item("aaa_const", ItemKind::Const, Some("pub"), 10),
        ChildSpec::submodule("zzz_mod", Some("pub")),
    ]);
    assert_eq!(zoom_into_module(&fx), Location::Module(fx.ids["zzz_mod"]));
}

#[test]
fn zoom_in_is_deterministic_when_all_signals_tie() {
    // Fully-equal children fall back to (qualified_name, id): the alphabetically
    // first wins, stably regardless of insertion order.
    let fx = salience_fixture(&[
        ChildSpec::item("beta_fn", ItemKind::Function, Some("pub"), 10),
        ChildSpec::item("alpha_fn", ItemKind::Function, Some("pub"), 10),
    ]);
    assert_eq!(zoom_into_module(&fx), Location::Item(fx.ids["alpha_fn"]));
}

#[test]
fn zoom_in_uses_visibility_and_size_from_real_extracted_snapshot() {
    let fx = extracted_salience_fixture();

    let (_module_id, module_node) = fx
        .snap
        .lookup_by_qualified_name("zoom_salience_fixture::visibility_rank")
        .expect("lookup visibility module")
        .expect("visibility module");
    assert_eq!(module_node.kind, NodeKind::Module);
    assert_eq!(module_node.visibility.as_deref(), Some("pub"));
    assert!(module_node.span.is_some(), "module should have span");

    let (_private_id, private_node) = fx
        .snap
        .lookup_by_qualified_name("zoom_salience_fixture::visibility_rank::aaa_private")
        .expect("lookup private item")
        .expect("private item");
    let (_public_id, public_node) = fx
        .snap
        .lookup_by_qualified_name("zoom_salience_fixture::visibility_rank::zzz_public")
        .expect("lookup public item")
        .expect("public item");
    assert_eq!(private_node.item_kind, Some(ItemKind::Function));
    assert_eq!(public_node.item_kind, Some(ItemKind::Function));
    assert!(private_node.visibility.is_none());
    assert_eq!(public_node.visibility.as_deref(), Some("pub"));
    assert!(private_node.span.is_some(), "private item should have span");
    assert!(public_node.span.is_some(), "public item should have span");
    assert_eq!(
        zoom_into_qualified_module(&fx.snap, "zoom_salience_fixture::visibility_rank"),
        "zoom_salience_fixture::visibility_rank::zzz_public"
    );

    let (_small_id, small_node) = fx
        .snap
        .lookup_by_qualified_name("zoom_salience_fixture::size_rank::aaa_small")
        .expect("lookup small item")
        .expect("small item");
    let (_large_id, large_node) = fx
        .snap
        .lookup_by_qualified_name("zoom_salience_fixture::size_rank::zzz_large")
        .expect("lookup large item")
        .expect("large item");
    assert_eq!(small_node.item_kind, Some(ItemKind::Function));
    assert_eq!(large_node.item_kind, Some(ItemKind::Function));
    let small_size = small_node
        .span
        .map(|(start, end)| end.saturating_sub(start))
        .expect("small item span");
    let large_size = large_node
        .span
        .map(|(start, end)| end.saturating_sub(start))
        .expect("large item span");
    assert_eq!(small_node.visibility.as_deref(), Some("pub"));
    assert_eq!(large_node.visibility.as_deref(), Some("pub"));
    assert!(
        large_size > small_size,
        "large item span should exceed small item span"
    );
    assert_eq!(
        zoom_into_qualified_module(&fx.snap, "zoom_salience_fixture::size_rank"),
        "zoom_salience_fixture::size_rank::zzz_large"
    );
}

/// On-point slice 6c (the lean envelope): every `zoom in` rule has one short id, the ids differ,
/// and the rule of each scale that zooms in has one.
#[test]
fn every_zoom_rule_has_one_short_id() {
    let mut ids: Vec<&str> = ZOOM_RULE_IDS.iter().map(|(id, _)| *id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), ZOOM_RULE_IDS.len(), "{ZOOM_RULE_IDS:?}");
    for scale in [
        ContextScale::Workspace,
        ContextScale::Crate,
        ContextScale::Module,
        ContextScale::Item,
        ContextScale::File,
    ] {
        let rule = zoom_in_rule(scale).expect("a scale that zooms in has a rule");
        let id = zoom_rule_id(rule);
        assert!(id.len() < 32 && !id.contains(' '), "{scale:?}: {id}");
        assert!(ZOOM_RULE_IDS.contains(&(id, rule)), "{scale:?}: {id}");
    }
    assert_eq!(zoom_rule_id(ZOOM_RULE_MODULE), "most_salient_child");
}

#[test]
fn test_only_generated_impl_references_are_excluded_from_default_production_trail() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = 'gen_ref_case'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("build.rs", "fn main() {}\n"),
        (
            "src/lib.rs",
            r#"pub trait ForTest {}
pub trait ForUnknown {}
pub struct Only;
pub struct UnknownOnly;

macro_rules! emit_test_only {
    ($ty:ty) => {
        #[cfg(test)]
        impl ForTest for $ty {}
    };
}

macro_rules! emit_unknown_cfg {
    ($ty:ty) => {
        #[cfg(any(test, custom_flag))]
        impl ForUnknown for $ty {}
    };
}

emit_test_only!(Only);
emit_unknown_cfg!(UnknownOnly);
"#,
        ),
    ];

    let fixture =
        WorkspaceFixture::new("view-test-only-generated-refs", FILES).expect("write fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declaration graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");

    // Default (production-only): the `#[cfg(test)] impl ForTest for Only {}` emitted from a
    // production macro call exists only in the `cfg(test)` compilation and must be excluded.
    let prod_nav = Navigator::new(&snap);
    let only_focus = prod_nav
        .goto_target(NavigationTarget::QualifiedName(
            "gen_ref_case::Only".to_string(),
        ))
        .expect("goto Only");
    let prod_trail = prod_nav
        .follow_hyperedge(&only_focus, TrailKind::References)
        .expect("default references trail for Only");
    assert_eq!(
        prod_trail.trail().len(),
        0,
        "test-only generated impl reference must not leak into default production trail: {:?}",
        prod_trail.trail()
    );
    let (excluded, scope) = prod_trail
        .trail_excluded()
        .expect("trail_excluded recorded");
    assert_eq!(scope, "reference_sites");
    assert!(
        excluded.test >= 1,
        "test-only generated impl must be counted in excluded.test: {excluded:?}"
    );

    // With `include_tests: true`, the test-only generated impl reference comes back (1 row).
    let test_nav = Navigator::new(&snap)
        .with_view_options(crate::ViewOptions::default().with_roles(true, false));
    let test_trail = test_nav
        .follow_hyperedge(&only_focus, TrailKind::References)
        .expect("include_tests references trail for Only");
    assert_eq!(
        test_trail.trail().len(),
        1,
        "expected 1 generated reference with include_tests=true: {:?}",
        test_trail.trail()
    );
    assert_eq!(
        test_trail
            .trail_excluded()
            .map_or(0, |(counts, _)| counts.total()),
        0
    );

    // Unknown-cfg generated impl (`#[cfg(any(test, custom_flag))]`) must stay honestly
    // `CodeRole::Unknown` and remain admitted in default production trails.
    let unknown_focus = prod_nav
        .goto_target(NavigationTarget::QualifiedName(
            "gen_ref_case::UnknownOnly".to_string(),
        ))
        .expect("goto UnknownOnly");
    let unknown_trail = prod_nav
        .follow_hyperedge(&unknown_focus, TrailKind::References)
        .expect("default references trail for UnknownOnly");
    assert_eq!(
        unknown_trail.trail().len(),
        1,
        "unknown-cfg generated impl must remain admitted as Unknown: {:?}",
        unknown_trail.trail()
    );
    assert_eq!(
        unknown_trail
            .trail_excluded()
            .map_or(0, |(counts, _)| counts.test),
        0
    );
}

#[test]
fn shared_source_file_preserves_distinct_production_consumers_and_collapses_test_copies() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['shared', 'rolecase']\nresolver = '2'\n",
        ),
        (
            "shared/Cargo.toml",
            "[package]\nname = 'shared'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("shared/src/lib.rs", "pub trait SharedTrait {}\n"),
        (
            "rolecase/Cargo.toml",
            "[package]\nname = 'rolecase'\nversion = '0.1.0'\nedition = '2021'\n\n\
             [dependencies]\nshared = { path = '../shared' }\n\n\
             [lib]\nname = 'rolecase'\npath = 'src/lib.rs'\n\n\
             [[bin]]\nname = 'other'\npath = 'src/bin/other.rs'\n",
        ),
        ("rolecase/src/lib.rs", "pub mod reused;\n"),
        (
            "rolecase/src/bin/other.rs",
            "#[path = \"../reused.rs\"]\nmod reused;\nfn main() {}\n",
        ),
        (
            "rolecase/src/reused.rs",
            r#"macro_rules! emit_impl {
    ($ty:ty) => {
        impl shared::SharedTrait for $ty {}
    };
}

pub struct Local;
emit_impl!(Local);
"#,
        ),
    ];

    let fixture =
        WorkspaceFixture::new("view-shared-source-consumers", FILES).expect("write fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declaration graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");

    // Verify module equivalence classes: `lib` + `cfg(test)` share one representative, while
    // distinct production consumers (`rolecase::reused` vs `other::reused`) stay distinct.
    let roles = RoleMap::build(&snap).expect("build role map");
    let rolecase_mods: Vec<NodeId> = snap
        .lookup_all_by_qualified_name("rolecase::reused")
        .expect("lookup rolecase::reused")
        .into_iter()
        .filter(|(_, node)| node.kind == NodeKind::Module)
        .map(|(id, _)| id)
        .collect();
    let other_mods: Vec<NodeId> = snap
        .lookup_all_by_qualified_name("other::reused")
        .expect("lookup other::reused")
        .into_iter()
        .filter(|(_, node)| node.kind == NodeKind::Module)
        .map(|(id, _)| id)
        .collect();
    assert!(
        rolecase_mods.len() >= 2,
        "expected lib + cfg(test) copies for rolecase::reused, got {rolecase_mods:?}"
    );
    assert!(
        other_mods.len() >= 2,
        "expected bin + cfg(test) copies for other::reused, got {other_mods:?}"
    );
    let rolecase_rep = roles.representative(rolecase_mods[0]);
    let other_rep = roles.representative(other_mods[0]);
    assert!(
        rolecase_mods
            .iter()
            .all(|id| roles.representative(*id) == rolecase_rep),
        "rolecase::reused lib and cfg(test) copies must share one representative"
    );
    assert!(
        other_mods
            .iter()
            .all(|id| roles.representative(*id) == other_rep),
        "other::reused bin and cfg(test) copies must share one representative"
    );
    assert_ne!(
        rolecase_rep, other_rep,
        "distinct production consumers compiling the same file must have distinct representatives"
    );

    let prod_nav = Navigator::new(&snap);
    let trait_focus = prod_nav
        .goto_target(NavigationTarget::QualifiedName(
            "shared::SharedTrait".to_string(),
        ))
        .expect("goto SharedTrait");

    // Grouped summary trail must return BOTH distinct production consumer modules, each counted
    // once (collapsing lib/bin with their cfg(test) copies).
    let summary = prod_nav
        .follow_hyperedge_with_options(&trait_focus, TrailKind::References, true)
        .expect("grouped references trail");
    let mut summary_groups: Vec<(&str, usize)> = summary
        .trail()
        .iter()
        .map(|slot| {
            let detail = slot.usage_summary().expect("usage summary detail");
            (slot.label(), detail.total_count)
        })
        .collect();
    summary_groups.sort();
    assert_eq!(
        summary_groups,
        vec![("other::reused", 1), ("rolecase::reused", 1)],
        "both production consumers must survive deduplication without double-counting"
    );

    // Flat references trail must also return both production consumers (2 rows, not 1).
    let flat = prod_nav
        .follow_hyperedge(&trait_focus, TrailKind::References)
        .expect("flat references trail");
    let mut flat_modules: Vec<Option<&str>> = flat
        .trail()
        .iter()
        .map(|slot| {
            slot.reference_site()
                .expect("reference site")
                .consumer_module
                .as_deref()
        })
        .collect();
    flat_modules.sort();
    assert_eq!(
        flat_modules,
        vec![Some("other::reused"), Some("rolecase::reused")]
    );

    // With `include_tests: true`, genuine lib/bin + cfg(test) copies must still not double-count.
    let test_nav = Navigator::new(&snap)
        .with_view_options(crate::ViewOptions::default().with_roles(true, false));
    let summary_with_tests = test_nav
        .follow_hyperedge_with_options(&trait_focus, TrailKind::References, true)
        .expect("grouped references trail with include_tests");
    let mut test_groups: Vec<(&str, usize)> = summary_with_tests
        .trail()
        .iter()
        .map(|slot| {
            let detail = slot.usage_summary().expect("usage summary detail");
            (slot.label(), detail.total_count)
        })
        .collect();
    test_groups.sort();
    assert_eq!(
        test_groups,
        vec![("other::reused", 1), ("rolecase::reused", 1)],
        "cfg(test) copies must remain collapsed under include_tests=true"
    );
}

#[test]
fn follow_trail_views_indexed_reports_exact_failing_step_index_and_start_failure() {
    let fixture = fixture();
    let nav = Navigator::new(&fixture.snap).with_budget(20_000);

    // 3rd zoom_out from root module: module -> crate -> workspace -> fails at index 2.
    let callee_view = nav
        .goto_target(NavigationTarget::QualifiedName(
            "fixture::callee".to_string(),
        ))
        .expect("goto callee");
    let root_module_id = nav
        .zoom_out(&callee_view)
        .expect("zoom out to root module")
        .focus()
        .node_id()
        .expect("root module node id");
    let err = nav
        .follow_trail_views_indexed(
            NavigationTarget::NodeId(root_module_id.to_hex()),
            &[NavStep::ZoomOut, NavStep::ZoomOut, NavStep::ZoomOut],
        )
        .expect_err("3rd zoom_out from root module must fail");
    assert_eq!(err.0, Some(2));
    assert!(matches!(
        err.1,
        ViewError::NoZoomOut(ContextScale::Workspace)
    ));

    // 2nd zoom_in from item: item -> body -> fails at index 1.
    let err = nav
        .follow_trail_views_indexed(
            NavigationTarget::QualifiedName("fixture::callee".to_string()),
            &[NavStep::ZoomIn, NavStep::ZoomIn],
        )
        .expect_err("2nd zoom_in from item must fail");
    assert_eq!(err.0, Some(1));
    assert!(matches!(err.1, ViewError::NoZoomIn(ContextScale::Body)));

    // 2nd goto fails at index 1 (even when step 0 is also a goto).
    let err = nav
        .follow_trail_views_indexed(
            NavigationTarget::QualifiedName("fixture::caller".to_string()),
            &[
                NavStep::Goto(NavigationTarget::QualifiedName(
                    "fixture::callee".to_string(),
                )),
                NavStep::Goto(NavigationTarget::QualifiedName(
                    "fixture::missing".to_string(),
                )),
            ],
        )
        .expect_err("2nd goto must fail");
    assert_eq!(err.0, Some(1));
    assert!(matches!(&err.1, ViewError::Unresolved(name) if name == "fixture::missing"));

    // Start failure carries `None` (not `Some(0)`), even if step 0 repeats the same target.
    let err = nav
        .follow_trail_views_indexed(
            NavigationTarget::QualifiedName("fixture::missing_start".to_string()),
            &[NavStep::Goto(NavigationTarget::QualifiedName(
                "fixture::missing_start".to_string(),
            ))],
        )
        .expect_err("unresolved start must fail");
    assert_eq!(err.0, None);
    assert!(matches!(&err.1, ViewError::Unresolved(name) if name == "fixture::missing_start"));
}

#[test]
fn importers_trail_attaches_proven_use_sites_and_omits_ambiguous() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['imp']\nresolver = '2'\n",
        ),
        (
            "imp/Cargo.toml",
            "[package]\nname = 'imp'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "imp/src/lib.rs",
            "pub mod def;\npub mod named;\npub mod renamed;\npub mod grouped;\npub mod inline_host;\npub mod glob_mod;\npub mod dup_mod;\n",
        ),
        ("imp/src/def.rs", "pub struct Target;\npub struct Other;\n"),
        ("imp/src/named.rs", "// pad\nuse crate::def::Target;\n"),
        (
            "imp/src/renamed.rs",
            "// l1\n// l2\nuse crate::def::Target as Alias;\n",
        ),
        (
            "imp/src/grouped.rs",
            "use crate::def::{\n    Other,\n    Target,\n};\n",
        ),
        (
            "imp/src/inline_host.rs",
            "pub mod inner {\n    use crate::def::Target;\n}\n",
        ),
        ("imp/src/glob_mod.rs", "// l1\nuse crate::def::*;\n"),
        (
            "imp/src/dup_mod.rs",
            "use crate::def::Target;\nuse crate::def::Target;\n",
        ),
    ];

    let fixture = WorkspaceFixture::new("view-importer-sites", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let nav = Navigator::new(&snap);
    let view = nav
        .goto_target(NavigationTarget::QualifiedName("imp::def::Target".into()))
        .expect("goto Target");
    let trail = nav
        .follow_hyperedge(&view, TrailKind::Importers)
        .expect("importers trail");

    let by_mod = |module: &str| {
        trail
            .trail()
            .iter()
            .find(|slot| slot.label() == module)
            .unwrap_or_else(|| panic!("missing importer {module}: {:?}", trail.trail()))
    };

    let named = by_mod("imp::named").site().expect("named site");
    assert_eq!(named.file(), "imp/src/named.rs");
    assert_eq!(named.line(), 2);

    let renamed = by_mod("imp::renamed").site().expect("renamed site");
    assert_eq!(renamed.file(), "imp/src/renamed.rs");
    assert_eq!(renamed.line(), 3);
    assert!(renamed.use_path().contains("Alias"), "{renamed:?}");

    let grouped = by_mod("imp::grouped").site().expect("grouped site");
    assert_eq!(grouped.file(), "imp/src/grouped.rs");
    assert_eq!(grouped.line(), 3);

    let inline = by_mod("imp::inline_host::inner")
        .site()
        .expect("inline site");
    assert_eq!(inline.file(), "imp/src/inline_host.rs");
    assert_eq!(inline.line(), 2);

    let glob = by_mod("imp::glob_mod").site().expect("glob site");
    assert_eq!(glob.file(), "imp/src/glob_mod.rs");
    assert_eq!(glob.line(), 2);
    assert!(glob.use_path().contains('*'), "{glob:?}");

    // Duplicate same-compilation `use` directives colliding on one BindingId fail closed to None.
    assert!(
        by_mod("imp::dup_mod").site().is_none(),
        "ambiguous same-compilation duplicate use must omit site: {:?}",
        by_mod("imp::dup_mod")
    );
}

#[test]
fn consecutive_callers_steps_preserve_converging_edges_and_stop_cycles() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['climb']\nresolver = '2'\n",
        ),
        (
            "climb/Cargo.toml",
            "[package]\nname = 'climb'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "climb/src/lib.rs",
            r#"// Diamond: A -> leaf, B -> leaf, A -> B, top -> A
pub fn leaf() {}
pub fn b() { leaf(); }
pub fn a() { leaf(); b(); }
pub fn top() { a(); }

// Mutual cycle: cyc_a <-> cyc_b
pub fn cyc_a(n: u32) {
    if n > 0 { cyc_b(n - 1); }
}
pub fn cyc_b(n: u32) {
    if n > 0 { cyc_a(n - 1); }
}
"#,
        ),
    ];

    let fixture = WorkspaceFixture::new("view-callers-climbing", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let nav = Navigator::new(&snap);

    // 1. Diamond: hop 1 = {a, b}, hop 2 emits BOTH `top -> a` AND converging edge `a -> b`,
    //    hop 3 must NOT re-expand `a` (so hop 3 is empty because `top` has no callers and `a` is already expanded).
    let diamond_views = nav
        .follow_trail_views(
            NavigationTarget::QualifiedName("climb::leaf".into()),
            &[
                NavStep::FollowTrail(TrailKind::Callers),
                NavStep::FollowTrail(TrailKind::Callers),
                NavStep::FollowTrail(TrailKind::Callers),
            ],
        )
        .expect("diamond climb");
    assert_eq!(diamond_views.len(), 4);

    let hop1_labels: Vec<&str> = diamond_views[1].trail().iter().map(|s| s.label()).collect();
    assert_eq!(hop1_labels, vec!["climb::a", "climb::b"]);
    assert!(
        diamond_views[1]
            .trail()
            .iter()
            .all(|s| s.call_site().and_then(|c| c.callee()).is_none()),
        "hop 1 must keep callee=None"
    );
    assert!(diamond_views[1].trail_frontier().is_empty());

    let hop2_edges: Vec<(&str, Option<&str>)> = diamond_views[2]
        .trail()
        .iter()
        .map(|s| (s.label(), s.call_site().and_then(|c| c.callee())))
        .collect();
    assert_eq!(
        hop2_edges,
        vec![
            ("climb::a", Some("climb::b")),
            ("climb::top", Some("climb::a")),
        ],
        "hop 2 must emit converging edge a -> b alongside top -> a"
    );
    assert_eq!(diamond_views[2].trail_frontier().len(), 2);

    assert!(
        diamond_views[3].trail().is_empty(),
        "hop 3 must not re-expand already-expanded `a`: {:?}",
        diamond_views[3].trail()
    );

    // 2. Cycle `cyc_a <-> cyc_b`: hop 1 emits `cyc_b -> cyc_a`, hop 2 emits `cyc_a -> cyc_b`,
    //    hop 3 terminates cleanly with `[]`.
    let cycle_views = nav
        .follow_trail_views(
            NavigationTarget::QualifiedName("climb::cyc_a".into()),
            &[
                NavStep::FollowTrail(TrailKind::Callers),
                NavStep::FollowTrail(TrailKind::Callers),
                NavStep::FollowTrail(TrailKind::Callers),
            ],
        )
        .expect("cycle climb");
    assert_eq!(
        cycle_views[1]
            .trail()
            .iter()
            .map(|s| s.label())
            .collect::<Vec<_>>(),
        vec!["climb::cyc_b"]
    );
    let cyc_hop2: Vec<(&str, Option<&str>)> = cycle_views[2]
        .trail()
        .iter()
        .map(|s| (s.label(), s.call_site().and_then(|c| c.callee())))
        .collect();
    assert_eq!(cyc_hop2, vec![("climb::cyc_a", Some("climb::cyc_b"))]);
    assert!(
        cycle_views[3].trail().is_empty(),
        "cycle hop 3 must terminate empty: {:?}",
        cycle_views[3].trail()
    );
}

#[test]
fn cfg_test_call_inside_production_fn_unifies_display_and_traversal_roles() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['mixed']\nresolver = '2'\n",
        ),
        (
            "mixed/Cargo.toml",
            "[package]\nname = 'mixed'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "mixed/src/lib.rs",
            r#"pub fn outer_caller() -> u32 {
    prod_fn()
}

pub fn prod_fn() -> u32 {
    #[cfg(test)]
    tests::record_hook();
    42
}

#[cfg(test)]
pub mod tests {
    pub fn record_hook() {}
}
"#,
        ),
    ];

    let fixture = WorkspaceFixture::new("view-cfg-test-in-prod-fn", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let hook = NavigationTarget::QualifiedName("mixed::tests::record_hook".into());

    // 1. Default (`include_tests: false`): the `#[cfg(test)]` call site inside `prod_fn` exists
    //    only in the `cfg(test)` compilation, so `show_callers` (depth 1 & 2) AND `follow_trail`
    //    ([callers, callers]) must ALL exclude it and count it in `excluded.test`.
    let prod_nav = Navigator::new(&snap);
    let focus = prod_nav.goto_target(hook.clone()).expect("goto hook");
    let calls_prod = prod_nav
        .show_callers(&focus, 2)
        .expect("show_callers default");
    let slice_prod = calls_prod.callgraph().expect("callgraph");
    assert!(
        slice_prod.callers().is_empty(),
        "show_callers must exclude #[cfg(test)] call inside prod_fn by default: {:?}",
        slice_prod.callers()
    );
    assert!(
        slice_prod.excluded_callers().test >= 1,
        "excluded_callers.test must count the hidden site: {:?}",
        slice_prod.excluded_callers()
    );
    assert!(
        slice_prod
            .callers_tree()
            .expect("callers_tree")
            .callees
            .is_empty(),
        "reverse_call_graph must also exclude #[cfg(test)] call inside prod_fn by default"
    );

    let prod_trail = prod_nav
        .follow_trail_views(
            hook.clone(),
            &[
                NavStep::FollowTrail(TrailKind::Callers),
                NavStep::FollowTrail(TrailKind::Callers),
            ],
        )
        .expect("follow_trail default");
    assert!(
        prod_trail[1].trail().is_empty(),
        "hop 1 must exclude #[cfg(test)] call inside prod_fn by default: {:?}",
        prod_trail[1].trail()
    );
    let (hop1_excl, scope) = prod_trail[1].trail_excluded().expect("hop1 excluded");
    assert_eq!(scope, "caller_sites");
    assert!(
        hop1_excl.test >= 1,
        "hop 1 excluded_by_role.test must be >= 1: {hop1_excl:?}"
    );
    assert!(
        prod_trail[2].trail().is_empty(),
        "hop 2 must be empty when hop 1 admitted zero callers: {:?}",
        prod_trail[2].trail()
    );

    // 2. With `include_tests: true`: `prod_fn` is admitted in `show_callers` (and climbed in
    //    `callers_tree`), admitted at hop 1, and climbed at hop 2 to `outer_caller`.
    let test_nav = Navigator::new(&snap)
        .with_view_options(crate::ViewOptions::default().with_roles(true, false));
    let calls_test = test_nav
        .show_callers(&focus, 2)
        .expect("show_callers include_tests");
    let slice_test = calls_test.callgraph().expect("callgraph");
    let direct_callers: Vec<Option<&str>> = slice_test
        .callers()
        .iter()
        .map(|c| c.caller_qualified_name.as_deref())
        .collect();
    assert_eq!(direct_callers, vec![Some("mixed::prod_fn")]);
    let tree = slice_test.callers_tree().expect("callers_tree");
    assert_eq!(tree.callees.len(), 1);
    assert_eq!(tree.callees[0].fn_qualified_name, "mixed::prod_fn");
    assert_eq!(tree.callees[0].callees.len(), 1);
    assert_eq!(
        tree.callees[0].callees[0].fn_qualified_name,
        "mixed::outer_caller"
    );

    let test_trail = test_nav
        .follow_trail_views(
            hook,
            &[
                NavStep::FollowTrail(TrailKind::Callers),
                NavStep::FollowTrail(TrailKind::Callers),
            ],
        )
        .expect("follow_trail include_tests");
    let hop1_labels: Vec<&str> = test_trail[1].trail().iter().map(|s| s.label()).collect();
    assert_eq!(hop1_labels, vec!["mixed::prod_fn"]);
    let hop2_edges: Vec<(&str, Option<&str>)> = test_trail[2]
        .trail()
        .iter()
        .map(|s| (s.label(), s.call_site().and_then(|c| c.callee())))
        .collect();
    assert_eq!(
        hop2_edges,
        vec![("mixed::outer_caller", Some("mixed::prod_fn"))]
    );
}

#[test]
fn importers_trail_reads_sealed_line_start_without_disk_io() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['snapimp']\nresolver = '2'\n",
        ),
        (
            "snapimp/Cargo.toml",
            "[package]\nname = 'snapimp'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("snapimp/src/lib.rs", "pub mod def;\npub mod consumer;\n"),
        ("snapimp/src/def.rs", "pub struct Token;\n"),
        (
            "snapimp/src/consumer.rs",
            "// header\nuse crate::def::Token;\npub fn make() -> Token { Token }\n",
        ),
    ];

    let fixture = WorkspaceFixture::new("view-importer-snapshot-only", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let nav = Navigator::new(&snap);
    let view = nav
        .goto_target(NavigationTarget::QualifiedName(
            "snapimp::def::Token".into(),
        ))
        .expect("goto Token");

    let live_path = fixture.root().join("snapimp/src/consumer.rs");

    // 1. Mutate the live workspace file so its byte offsets and SHA-256 no longer match the
    //    sealed snapshot. `importers_trail` must still emit the sealed line (line 2) with zero
    //    disk reads.
    std::fs::write(
        &live_path,
        "// line 1\n// line 2\n// line 3\n// line 4\nuse crate::def::Token;\n",
    )
    .expect("modify live consumer.rs");
    let after_modify = nav
        .follow_hyperedge(&view, TrailKind::Importers)
        .expect("importers trail after modify");
    let mod_site = after_modify
        .trail()
        .iter()
        .find(|slot| slot.label() == "snapimp::consumer")
        .expect("consumer importer after modify")
        .site()
        .expect("sealed site must survive live file edit");
    assert_eq!(mod_site.file(), "snapimp/src/consumer.rs");
    assert_eq!(mod_site.line(), 2);
    assert!(mod_site.use_path().contains("Token"), "{mod_site:?}");

    // 2. Remove the live workspace file completely. `importers_trail` must still emit the exact
    //    sealed `ReexportSite` purely from the v45 snapshot table.
    std::fs::remove_file(&live_path).expect("remove live consumer.rs");
    let after_remove = nav
        .follow_hyperedge(&view, TrailKind::Importers)
        .expect("importers trail after remove");
    let rm_site = after_remove
        .trail()
        .iter()
        .find(|slot| slot.label() == "snapimp::consumer")
        .expect("consumer importer after remove")
        .site()
        .expect("sealed site must survive live file deletion");
    assert_eq!(rm_site.file(), "snapimp/src/consumer.rs");
    assert_eq!(rm_site.line(), 2);
    assert_eq!(rm_site.use_path(), mod_site.use_path());
}

#[test]
fn lightweight_zoom_location_matches_goto_target_across_all_scales() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['alpha', 'beta']\nresolver = '2'\n",
        ),
        (
            "alpha/Cargo.toml",
            "[package]\nname = 'alpha'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "alpha/src/lib.rs",
            "// file header comment\n\npub const FIRST: u32 = 1;\npub struct Widget;\npub trait Greet { fn greet(&self); }\nimpl Greet for Widget { fn greet(&self) {} }\npub fn helper() -> u32 { FIRST }\npub mod empty {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() { let _ = super::helper(); }\n}\n",
        ),
        (
            "beta/Cargo.toml",
            "[package]\nname = 'beta'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("beta/src/lib.rs", "pub fn beta_fn() {}\n"),
    ];

    let fixture = WorkspaceFixture::new("view-lightweight-zoom-parity", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let nav = Navigator::new(&snap);

    let assert_view_eq = |label: &str, actual: &ContextView, expected: &ContextView| {
        assert_eq!(actual.focus(), expected.focus(), "{label}: focus");
        assert_eq!(
            actual.focal_node(),
            expected.focal_node(),
            "{label}: focal_node"
        );
        assert_eq!(
            actual.neighbors(),
            expected.neighbors(),
            "{label}: neighbors"
        );
        assert_eq!(actual.exports(), expected.exports(), "{label}: exports");
        assert_eq!(actual.map_pane(), expected.map_pane(), "{label}: map_pane");
        assert_eq!(
            actual.token_cost(),
            expected.token_cost(),
            "{label}: token_cost"
        );
    };

    let assert_zoom_parity = |label: &str, target: NavigationTarget| {
        let start_view = nav
            .goto_target(target.clone())
            .unwrap_or_else(|e| panic!("{label}: goto_target failed: {e}"));
        let resolved_loc = nav
            .resolve_target_location(target)
            .unwrap_or_else(|e| panic!("{label}: resolve_target_location failed: {e}"));
        assert_eq!(&resolved_loc, start_view.focus(), "{label}: resolved loc");

        match (
            nav.zoom_in_location_with_pick(&resolved_loc),
            nav.zoom_in_with_pick(&start_view),
        ) {
            (Ok((loc_view, loc_pick)), Ok((view_view, view_pick))) => {
                assert_view_eq(&format!("{label} zoom_in"), &loc_view, &view_view);
                assert_eq!(loc_pick, view_pick, "{label}: zoom_in pick");
            }
            (Err(loc_err), Err(view_err)) => {
                assert_eq!(
                    loc_err.to_string(),
                    view_err.to_string(),
                    "{label}: zoom_in error"
                );
            }
            (loc_res, view_res) => {
                panic!("{label}: zoom_in mismatch: loc={loc_res:?} vs view={view_res:?}");
            }
        }

        match (
            nav.zoom_out_location(&resolved_loc),
            nav.zoom_out(&start_view),
        ) {
            (Ok(loc_view), Ok(view_view)) => {
                assert_view_eq(&format!("{label} zoom_out"), &loc_view, &view_view);
            }
            (Err(loc_err), Err(view_err)) => {
                assert_eq!(
                    loc_err.to_string(),
                    view_err.to_string(),
                    "{label}: zoom_out error"
                );
            }
            (loc_res, view_res) => {
                panic!("{label}: zoom_out mismatch: loc={loc_res:?} vs view={view_res:?}");
            }
        }
    };

    let helper_loc = nav
        .resolve_target_location(NavigationTarget::QualifiedName("alpha::helper".into()))
        .expect("resolve helper");
    let (helper_body_view, _) = nav
        .zoom_in_location_with_pick(&helper_loc)
        .expect("zoom helper to body");
    let helper_id_hex = helper_loc.node_id().expect("helper id").to_hex();

    let lib_src = FILES[2].1;
    let struct_pos = lib_src.find("pub struct Widget").expect("struct pos") as u32;
    let fn_pos = lib_src.find("pub fn helper").expect("fn pos") as u32;

    let trait_impl_qname = {
        let txn = snap.read_txn().expect("read txn");
        txn.nodes()
            .expect("nodes")
            .filter_map(Result::ok)
            .find(|(_, node)| {
                node.kind == NodeKind::Item
                    && node.parent_id.is_none()
                    && node.qualified_name.ends_with("::greet")
            })
            .expect("trait impl greet node")
            .1
            .qualified_name
    };

    // Every Location variant: Workspace, Crate, Module (salient & empty), Item (plain & trait-impl
    // member & NodeId), Body, File (whole file, multi-item span subset, uncovered comment span).
    let targets = [
        ("workspace", NavigationTarget::Location(Location::Workspace)),
        ("crate", NavigationTarget::QualifiedName("alpha".into())),
        (
            "module_empty",
            NavigationTarget::QualifiedName("alpha::empty".into()),
        ),
        (
            "item_fn",
            NavigationTarget::QualifiedName("alpha::helper".into()),
        ),
        ("item_by_node_id", NavigationTarget::NodeId(helper_id_hex)),
        (
            "item_trait_impl_member",
            NavigationTarget::QualifiedName(trait_impl_qname),
        ),
        (
            "body",
            NavigationTarget::Location(helper_body_view.focus().clone()),
        ),
        (
            "file_whole",
            NavigationTarget::FilePath("alpha/src/lib.rs".into()),
        ),
        (
            "file_span_subset",
            NavigationTarget::Location(Location::File {
                file: "alpha/src/lib.rs".into(),
                span: Some(Span::new(struct_pos, fn_pos + 12)),
            }),
        ),
        (
            "file_uncovered_comment_span",
            NavigationTarget::FileSpan {
                file: "alpha/src/lib.rs".into(),
                span: Span::new(0, 10),
            },
        ),
    ];
    for (label, target) in targets {
        assert_zoom_parity(label, target);
    }

    // Explicitly verify `Location::File` first-item source order (`FIRST` before `Widget` before
    // `helper`) and span-subset pick (`Widget` before `Greet`).
    let (_, file_pick) = nav
        .zoom_in_location_with_pick(&Location::File {
            file: "alpha/src/lib.rs".into(),
            span: None,
        })
        .expect("whole file zoom in");
    assert_eq!(file_pick.rule(), ZOOM_RULE_FILE);
    assert_eq!(file_pick.candidates()[0].qualified_name(), "alpha::FIRST");

    let (_, subset_pick) = nav
        .zoom_in_location_with_pick(&Location::File {
            file: "alpha/src/lib.rs".into(),
            span: Some(Span::new(struct_pos, fn_pos + 12)),
        })
        .expect("subset file zoom in");
    assert_eq!(subset_pick.rule(), ZOOM_RULE_FILE);
    assert_eq!(
        subset_pick.candidates()[0].qualified_name(),
        "alpha::Widget"
    );

    // Invalid / unresolved / ambiguous targets produce identical errors to `goto_target`.
    let invalid_targets = [
        (
            "unresolved_name",
            NavigationTarget::QualifiedName("alpha::does_not_exist".into()),
        ),
        (
            "unknown_node_id",
            NavigationTarget::NodeId("deadbeef00000000".into()),
        ),
        ("short_node_id", NavigationTarget::NodeId("dead".into())),
        (
            "invalid_span",
            NavigationTarget::FileSpan {
                file: "alpha/src/lib.rs".into(),
                span: Span::new(20, 10),
            },
        ),
        (
            "invalid_lines",
            NavigationTarget::FileLines {
                file: "alpha/src/lib.rs".into(),
                line_start: 999,
                line_end: 1000,
                span: None,
            },
        ),
        (
            "cluster_stub",
            NavigationTarget::Location(Location::Cluster(crate::ClusterId::new([0; 16]))),
        ),
    ];
    for (label, target) in invalid_targets {
        let loc_err = nav
            .resolve_target_location(target.clone())
            .expect_err(label);
        let goto_err = nav.goto_target(target).expect_err(label);
        assert_eq!(
            loc_err.to_string(),
            goto_err.to_string(),
            "{label}: error parity"
        );
    }
}
