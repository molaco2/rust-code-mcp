// rmc-boundary: legacy-cargo
//! Shared test fixtures for the `codemap` family.
//!
//! Two fixtures are used across the family's `#[cfg(test)] mod tests` blocks:
//!
//! - [`hand_built_codemap`] builds a tiny in-memory `Codemap` literal (two
//!   functions in a single module + a `Calls` edge). Used by the render
//!   tests in `render.rs` which exercise `render_mermaid` / `render_outline`
//!   against a known-shape input.
//! - [`shared_fixture`] builds a one-shot `OpenedSnapshot` over a synthetic
//!   workspace via `build_and_persist` + `open_current`. Cached in a
//!   `OnceLock` so the build cost is paid at most once per test binary.
//!   Used by the fixture-dependent tests in `build.rs`, `render.rs`, and
//!   `seeds.rs`.

use std::sync::OnceLock;

use rmc_graph_model::{ItemKind, NodeId, NodeKind};
use rmc_graph_query::model::ModuleTreeNode;
use rmc_graph_store::OpenedSnapshot;

use crate::model::{Codemap, CodemapEdge, CodemapNode, CodemapStats, EdgeKind};

/// Create a RAII temporary directory under `target/test-data/<tag>` (never `/tmp`).
pub(crate) fn test_tempdir(tag: &str) -> tempfile::TempDir {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/test-data")
        .join(tag);
    std::fs::create_dir_all(&base).expect("create target/test-data dir");
    let canonical = std::fs::canonicalize(&base).expect("canonicalize target/test-data dir");
    tempfile::tempdir_in(canonical).expect("create tempdir under target/test-data")
}

/// Build a hex-filled NodeId from a single byte, e.g. `nid(0xAA)`
/// → `NodeId([0xAA; 32])`. Sufficient for renderer tests where we
/// just need stable, distinguishable IDs.
fn nid(byte: u8) -> NodeId {
    NodeId::from_raw_bytes([byte; 32])
}

#[track_caller]
fn make_node(
    id: NodeId,
    qualified_name: &str,
    kind: NodeKind,
    item_kind: Option<ItemKind>,
    is_seed: bool,
) -> CodemapNode {
    CodemapNode {
        id,
        qualified_name: qualified_name.to_string(),
        kind,
        item_kind,
        file: Some("src/lib.rs".to_string()),
        span: Some((0, 16)),
        line: Some(1),
        relevance: if is_seed { 1.0 } else { 0.2 },
        is_seed,
        snippet: None,
    }
}

/// Build a tiny hand-rolled `Codemap` with two functions in the
/// same module and a single `Calls` edge between them. Used by
/// the renderer smoke tests.
pub(crate) fn hand_built_codemap() -> Codemap {
    let caller_id = nid(0xAA);
    let callee_id = nid(0xBB);
    Codemap {
        prompt: String::new(),
        snapshot_id: "test_snapshot".to_string(),
        generated_at_unix: 0,
        seeds: vec![caller_id],
        nodes: vec![
            make_node(
                caller_id,
                "demo_crate::caller",
                NodeKind::Item,
                Some(ItemKind::Function),
                true,
            ),
            make_node(
                callee_id,
                "demo_crate::callee",
                NodeKind::Item,
                Some(ItemKind::Function),
                false,
            ),
        ],
        edges: vec![CodemapEdge {
            from: caller_id,
            to: callee_id,
            kind: EdgeKind::Calls,
            weight: 1,
        }],
        hierarchy: ModuleTreeNode {
            qualified_name: "demo_crate".to_string(),
            display_name: "demo_crate".to_string(),
            kind: "Crate".to_string(),
            item_kind: None,
            visibility: None,
            children: vec![
                ModuleTreeNode {
                    qualified_name: "demo_crate::callee".to_string(),
                    display_name: "callee".to_string(),
                    kind: "Item".to_string(),
                    item_kind: Some("Function".to_string()),
                    visibility: None,
                    children: vec![],
                },
                ModuleTreeNode {
                    qualified_name: "demo_crate::caller".to_string(),
                    display_name: "caller".to_string(),
                    kind: "Item".to_string(),
                    item_kind: Some("Function".to_string()),
                    visibility: None,
                    children: vec![],
                },
            ],
        },
        stats: CodemapStats {
            seed_count: 1,
            node_count: 2,
            edge_count: 1,
            embedded_nodes: 0,
            embeddings_computed: 0,
            total_ms: 0,
        },
        diagnostics: vec![],
        outline_order: vec![],
    }
}

pub(crate) struct FixtureSnap {
    pub _workspace_td: tempfile::TempDir,
    pub _data_td: tempfile::TempDir,
    pub snap: OpenedSnapshot,
}

// The empty `[workspace]` table makes this manifest a self-contained
// workspace root. Without it, `cargo metadata` walks up the directory
// tree looking for an enclosing `[workspace]` and can latch onto an
// unrelated `Cargo.toml` (e.g. a stray `/tmp/Cargo.toml`), causing the
// RA load to fail with "no targets specified in the manifest".
const FIXTURE_CARGO_TOML: &str = r#"
[package]
name = "synthetic_codemap_crate"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[workspace]
"#;

// Notably outer() and inner() both exist; the line-range lookup for
// inner()'s body should resolve to inner, not outer. The top-level
// caller()/callee() pair gives the raw-ID adapter tests a clean
// pair of qualified names to look up.
const FIXTURE_LIB_RS: &str = r#"
pub fn outer() {
    fn inner() {
        let _x = 1;
    }
    inner();
}

pub fn other() {
    let _y = 2;
}

pub fn callee() {}

pub fn caller() {
    callee();
    let _callee_value = callee;
}
"#;

/// Build a minimal one-shot `OpenedSnapshot` over a synthetic workspace
/// so we can exercise `line_to_byte` and `enclosing_item_for_line_range`
/// against a real snapshot handle. The fixture is cached across tests
/// in this module via a `OnceLock`.
pub(crate) fn shared_fixture() -> &'static FixtureSnap {
    use rmc_graph_build::{BuildOptions, build_and_persist};
    use rmc_graph_store::{open_current, test_graph_store, test_workspace};

    static CACHE: OnceLock<FixtureSnap> = OnceLock::new();
    CACHE.get_or_init(|| {
        let workspace_td = tempfile::tempdir().expect("create workspace tempdir");
        let workspace_path = workspace_td.path();
        std::fs::write(
            workspace_path.join("Cargo.toml"),
            FIXTURE_CARGO_TOML.trim_start(),
        )
        .expect("write Cargo.toml");
        std::fs::create_dir_all(workspace_path.join("src")).expect("create src dir");
        // Append 32 public free-fn seeds for T17 / PR-49 multi-seed stress
        // without disturbing the historical caller/callee/outer/other shapes.
        let mut lib_rs = FIXTURE_LIB_RS.trim_start().to_string();
        for i in 0..32 {
            lib_rs.push_str(&format!("pub fn seed_{i:02}() {{}}\n"));
        }
        std::fs::write(workspace_path.join("src").join("lib.rs"), lib_rs).expect("write lib.rs");

        let data_td = tempfile::tempdir().expect("create data tempdir");
        let store = test_graph_store(data_td.path(), workspace_path).unwrap();
        build_and_persist(
            &test_workspace(workspace_path).unwrap(),
            &store,
            BuildOptions::legacy_cargo(),
        )
        .expect("build_and_persist on synthetic fixture");

        let snap = open_current(&store)
            .expect("open_current succeeds")
            .expect("snapshot exists after build_and_persist");

        FixtureSnap {
            _workspace_td: workspace_td,
            _data_td: data_td,
            snap,
        }
    })
}

/// The source of [`indented_fixture`]: a method in an `impl` inside an inline module, with a doc
/// comment, so its lines are indented.
pub(crate) const INDENTED_LIB_RS: &str = "pub mod nested {
    pub struct Column;

    impl Column {
        /// Skip rows above the view.
        pub fn visible_rows(&self) -> usize {
            0
        }
    }
}
";

/// A one-shot snapshot of [`INDENTED_LIB_RS`], cached like [`shared_fixture`].
pub(crate) fn indented_fixture() -> &'static FixtureSnap {
    use rmc_graph_build::{BuildOptions, build_and_persist};
    use rmc_graph_store::{open_current, test_graph_store, test_workspace};

    static CACHE: OnceLock<FixtureSnap> = OnceLock::new();
    CACHE.get_or_init(|| {
        let workspace_td = tempfile::tempdir().expect("create workspace tempdir");
        let workspace_path = workspace_td.path();
        std::fs::write(
            workspace_path.join("Cargo.toml"),
            FIXTURE_CARGO_TOML.trim_start(),
        )
        .expect("write Cargo.toml");
        std::fs::create_dir_all(workspace_path.join("src")).expect("create src dir");
        std::fs::write(workspace_path.join("src").join("lib.rs"), INDENTED_LIB_RS)
            .expect("write lib.rs");
        let data_td = tempfile::tempdir().expect("create data tempdir");
        let store = test_graph_store(data_td.path(), workspace_path).unwrap();
        build_and_persist(
            &test_workspace(workspace_path).unwrap(),
            &store,
            BuildOptions::legacy_cargo(),
        )
        .expect("build_and_persist on the indented fixture");
        let snap = open_current(&store)
            .expect("open_current succeeds")
            .expect("snapshot exists after build_and_persist");
        FixtureSnap {
            _workspace_td: workspace_td,
            _data_td: data_td,
            snap,
        }
    })
}

const MULTI_TARGET_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = [\"core_lib\", \"apex\", \"replay\"]\nresolver = \"2\"\n",
    ),
    (
        "core_lib/Cargo.toml",
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    (
        "core_lib/src/lib.rs",
        "pub struct MovementPack;\n\n\
         impl Drop for MovementPack {\n\
             fn drop(&mut self) {}\n\
         }\n\n\
         pub fn tick(pack: &MovementPack) {\n\
             let _ = pack;\n\
             if false {\n\
                 tick(pack);\n\
             }\n\
         }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             fn test_helper() {}\n\n\
             #[test]\n\
             fn test_tick() {\n\
                 test_helper();\n\
                 super::tick(&super::MovementPack);\n\
             }\n\n\
             #[test]\n\
             fn test_caller() {\n\
                 test_tick();\n\
             }\n\
         }\n",
    ),
    (
        "apex/Cargo.toml",
        "[package]\nname = \"apex\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    ),
    (
        "apex/src/lib.rs",
        "pub enum Runner {\n\
             Step,\n\
         }\n\n\
         pub trait LocalTag {\n\
             fn tag(&self) -> u8;\n\
         }\n\n\
         impl LocalTag for core_lib::MovementPack {\n\
             fn tag(&self) -> u8 { 1 }\n\
         }\n\n\
         impl LocalTag for u32 {\n\
             fn tag(&self) -> u8 { 2 }\n\
         }\n\n\
         pub fn lib_entry() {\n\
             core_lib::tick(&core_lib::MovementPack);\n\
             shared_helper();\n\
         }\n\n\
         pub fn shared_helper() {}\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn lib_unit_test() {\n\
                 super::lib_entry();\n\
             }\n\
         }\n",
    ),
    (
        "apex/src/main.rs",
        "enum Runner {\n\
             MainStep,\n\
         }\n\n\
         fn main() {\n\
             let _ = Runner::MainStep;\n\
             core_lib::tick(&core_lib::MovementPack);\n\
             shared_helper();\n\
         }\n\n\
         fn shared_helper() {}\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn bin_unit_test() {\n\
                 super::main();\n\
             }\n\
         }\n",
    ),
    (
        "replay/Cargo.toml",
        "[package]\nname = \"replay\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    ),
    (
        "replay/src/lib.rs",
        "pub fn run_offline() {\n\
             core_lib::tick(&core_lib::MovementPack);\n\
         }\n\n\
         #[cfg(test)]\n\
         mod tests {\n\
             #[test]\n\
             fn test_replay() {\n\
                 super::run_offline();\n\
             }\n\
         }\n",
    ),
];

/// Multi-crate, multi-target workspace fixture (`lib` + `lib@test`, same-name
/// `lib` + `bin` + `bin@test`, `#[cfg(test)]`-only items, and recursive call)
/// cached in a `OnceLock` for Issue 16 deduplication and parity tests.
pub(crate) fn multi_target_fixture() -> &'static FixtureSnap {
    use rmc_graph_build::{BuildOptions, build_and_persist};
    use rmc_graph_store::{open_current, test_graph_store, test_workspace};

    static CACHE: OnceLock<FixtureSnap> = OnceLock::new();
    CACHE.get_or_init(|| {
        let workspace_td = test_tempdir("codemap-multi-target-ws");
        let workspace_path = workspace_td.path();
        for (rel, body) in MULTI_TARGET_FILES {
            let full = workspace_path.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("create fixture parent dir");
            }
            std::fs::write(full, body).expect("write multi-target fixture file");
        }
        let data_td = test_tempdir("codemap-multi-target-data");
        let store = test_graph_store(data_td.path(), workspace_path).unwrap();
        build_and_persist(
            &test_workspace(workspace_path).unwrap(),
            &store,
            BuildOptions::legacy_cargo(),
        )
        .expect("build_and_persist on multi-target fixture");
        let snap = open_current(&store)
            .expect("open_current succeeds")
            .expect("snapshot exists after build_and_persist");
        FixtureSnap {
            _workspace_td: workspace_td,
            _data_td: data_td,
            snap,
        }
    })
}

/// Return all `Item` compilation-copy `NodeId`s for `qn` in `snap`.
pub(crate) fn item_copies(snap: &OpenedSnapshot, qn: &str) -> Vec<NodeId> {
    snap.lookup_all_by_qualified_name(qn)
        .expect("lookup_all_by_qualified_name")
        .into_iter()
        .filter(|(_, node)| node.kind == NodeKind::Item)
        .map(|(id, _)| id)
        .collect()
}

/// Return `(representative, non_representative)` copy IDs for a multi-target item.
pub(crate) fn item_copy_pair(
    snap: &OpenedSnapshot,
    roles: &rmc_graph_roles::RoleMap,
    qn: &str,
) -> (NodeId, NodeId) {
    let copies = item_copies(snap, qn);
    assert!(copies.len() >= 2, "{qn} should have >=2 target copies");
    let rep = roles.representative(copies[0]);
    let other = copies
        .into_iter()
        .find(|&id| id != rep)
        .expect("non-representative copy exists");
    (rep, other)
}

/// Return the canonical `Item` `NodeId` for `qn` declared in `file`.
pub(crate) fn item_in_file(
    snap: &OpenedSnapshot,
    roles: &rmc_graph_roles::RoleMap,
    qn: &str,
    file: &str,
) -> NodeId {
    snap.lookup_all_by_qualified_name(qn)
        .expect("lookup_all_by_qualified_name")
        .into_iter()
        .find(|(_, node)| node.kind == NodeKind::Item && node.file.as_deref() == Some(file))
        .map(|(id, _)| roles.representative(id))
        .unwrap_or_else(|| panic!("expected item `{qn}` in `{file}`"))
}

/// Return canonical parentless trait-impl member `NodeId`s with `display_name` in `file`.
pub(crate) fn trait_impl_members_in_file(
    snap: &OpenedSnapshot,
    roles: &rmc_graph_roles::RoleMap,
    display_name: &str,
    file: &str,
) -> Vec<NodeId> {
    let rtxn = snap.read_txn().expect("read_txn");
    let mut reps: Vec<NodeId> = rtxn
        .nodes()
        .expect("nodes")
        .filter_map(|row| row.ok())
        .filter(|(_, node)| {
            node.kind == NodeKind::Item
                && node.parent_id.is_none()
                && node.display_name == display_name
                && node.file.as_deref() == Some(file)
        })
        .map(|(id, _)| roles.representative(id))
        .collect();
    reps.sort();
    reps.dedup();
    reps
}

/// Write `contents` to `path` and stamp its mtime to `secs` UNIX seconds.
pub(crate) fn write_stamped(path: &std::path::Path, contents: &str, secs: u64) {
    use std::fs::OpenOptions;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
    std::fs::write(path, contents).expect("write");
    let f = OpenOptions::new().write(true).open(path).expect("open");
    f.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .expect("set_modified");
    let actual = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .expect("metadata mtime")
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("post-epoch")
        .as_secs();
    assert_eq!(actual, secs, "platform did not honor mtime");
}

/// Read `newest_source_mtime` for `dir` via an opened workspace root.
pub(crate) fn mtime_of(dir: &std::path::Path) -> Option<u64> {
    crate::newest_source_mtime(&rmc_workspace_fs::WorkspaceRoot::open(dir).unwrap().handle())
}

/// Build the 25-entry `(NodeId, score)` seed pool from `shared_fixture()`.
pub(crate) fn prompt_seed_pool(snap: &OpenedSnapshot) -> Vec<(NodeId, f32)> {
    let id = |qn: &str| {
        snap.lookup_by_qualified_name(qn)
            .expect("lookup_by_qualified_name")
            .unwrap_or_else(|| panic!("expected fixture item {qn}"))
            .0
    };
    std::iter::once((id("synthetic_codemap_crate::caller"), 100.0))
        .chain((0..24).map(|i| {
            let qn = format!("synthetic_codemap_crate::seed_{i:02}");
            (id(&qn), 99.0 - i as f32)
        }))
        .collect()
}

/// Run `build_codemap` against `shared_fixture()`.
pub(crate) async fn run_fixture(
    prompt: Option<&str>,
    override_seeds: Option<&[String]>,
    node_seeds: Option<&[(NodeId, f32)]>,
    options: &crate::model::CodemapOptions,
) -> Codemap {
    crate::build_codemap(
        &shared_fixture().snap,
        prompt,
        override_seeds,
        node_seeds,
        options,
        &[],
    )
    .await
    .expect("build_codemap fixture call succeeds")
}

/// Run `build_codemap` against `multi_target_fixture()`.
pub(crate) async fn run_multi_target(
    prompt: Option<&str>,
    override_seeds: Option<&[String]>,
    node_seeds: Option<&[(NodeId, f32)]>,
    options: &crate::model::CodemapOptions,
) -> Codemap {
    crate::build_codemap(
        &multi_target_fixture().snap,
        prompt,
        override_seeds,
        node_seeds,
        options,
        &[],
    )
    .await
    .expect("build_codemap on multi-target fixture")
}

/// Return sorted, deduplicated incoming caller qualified names for `target`.
pub(crate) fn incoming_callers(cm: &Codemap, target: NodeId) -> Vec<&str> {
    let qn_by_id: std::collections::HashMap<NodeId, &str> = cm
        .nodes
        .iter()
        .map(|n| (n.id, n.qualified_name.as_str()))
        .collect();
    let mut callers: Vec<&str> = cm
        .edges
        .iter()
        .filter(|e| e.to == target)
        .map(|e| qn_by_id[&e.from])
        .collect();
    callers.sort_unstable();
    callers.dedup();
    callers
}

/// Assert every name in `present` appears in `cm.nodes` and none in `absent` do.
#[track_caller]
pub(crate) fn assert_qns(cm: &Codemap, present: &[&str], absent: &[&str]) {
    let qns: std::collections::HashSet<&str> =
        cm.nodes.iter().map(|n| n.qualified_name.as_str()).collect();
    for &qn in present {
        assert!(qns.contains(qn), "expected node `{qn}` in {qns:?}");
    }
    for &qn in absent {
        assert!(!qns.contains(qn), "unexpected node `{qn}` in {qns:?}");
    }
}

/// Hand-built `Codemap` (empty `outline_order`) where `demo_crate::dup` is both
/// an unretained `Module` ancestor and a retained `Item.Function`.
pub(crate) fn hand_built_same_qn_mod_and_fn() -> Codemap {
    let mut cm = hand_built_codemap();
    cm.nodes[0].qualified_name = "demo_crate::dup".to_string();
    cm.nodes[1].qualified_name = "demo_crate::dup::inner".to_string();
    cm.hierarchy = ModuleTreeNode {
        qualified_name: "demo_crate".to_string(),
        display_name: "demo_crate".to_string(),
        kind: "Crate".to_string(),
        item_kind: None,
        visibility: None,
        children: vec![
            ModuleTreeNode {
                qualified_name: "demo_crate::dup".to_string(),
                display_name: "dup".to_string(),
                kind: "Module".to_string(),
                item_kind: None,
                visibility: None,
                children: vec![ModuleTreeNode {
                    qualified_name: "demo_crate::dup::inner".to_string(),
                    display_name: "inner".to_string(),
                    kind: "Item.Function".to_string(),
                    item_kind: Some("Item.Function".to_string()),
                    visibility: None,
                    children: vec![],
                }],
            },
            ModuleTreeNode {
                qualified_name: "demo_crate::dup".to_string(),
                display_name: "dup".to_string(),
                kind: "Item.Function".to_string(),
                item_kind: Some("Item.Function".to_string()),
                visibility: None,
                children: vec![],
            },
        ],
    };
    cm
}
