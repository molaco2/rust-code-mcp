
use super::*;
use rmc_graph_build::native::{CompilationDomain, build_declaration_graph, plan_from_unit_inputs};
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceOwnership, SourceRootInput,
    UNIT_INPUT_SCHEMA, UnitInputSet, UnitInputs,
};
use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
use sha2::{Digest, Sha256};

fn native_audit_snapshot(source: &str) -> (tempfile::TempDir, tempfile::TempDir, OpenedSnapshot) {
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace_dir.path().join("src")).unwrap();
    std::fs::write(workspace_dir.path().join("src/lib.rs"), source).unwrap();
    let workspace = WorkspaceRoot::open(workspace_dir.path()).unwrap().handle();
    let inputs = UnitInputSet {
        schema: UNIT_INPUT_SCHEMA,
        producer: ProducerIdentity {
            producer: "audit-fixture-v1".into(),
            compiler: "fixture-compiler".into(),
            bridge: "fixture-bridge".into(),
        },
        host_triple: "fixture-host".into(),
        target_triple: "fixture-target".into(),
        declared_digest: None,
        cfg_profiles: Default::default(),
        external_packages: Default::default(),
        source_roots: vec![SourceRootInput {
            id: "workspace".into(),
            path: workspace_dir.path().to_str().unwrap().into(),
            ownership: SourceOwnership::Workspace,
        }],
        units: vec![UnitInputs {
            external_aliases: Default::default(),
            cfg_profile: None,
            external_names: Default::default(),
            id: "audit-fixture".into(),
            package_id: "audit-fixture@1".into(),
            package_name: "audit-fixture".into(),
            crate_name: "audit_fixture".into(),
            target_name: "audit-fixture".into(),
            target_kind: "lib".into(),
            source_root: "workspace".into(),
            root: "src/lib.rs".into(),
            edition: "2024".into(),
            target_triple: "fixture-target".into(),
            domain: CompilationDomain::Target,
            cfg: Default::default(),
            cfg_completeness: InputCompleteness::Complete,
            features: Default::default(),
            check_cfg: Default::default(),
            semantic_options: Default::default(),
            dependency_aliases: Default::default(),
            sources: std::collections::BTreeMap::from([(
                "src/lib.rs".into(),
                Sha256::digest(source.as_bytes()).into(),
            )]),
            discovery: Vec::new(),
            generated: GeneratedInputs {
                completeness: InputCompleteness::Complete,
                ..Default::default()
            },
        }],
    };
    let plan = plan_from_unit_inputs(&workspace, &inputs).unwrap();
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

fn unsafe_token_span(source: &str, occurrence: usize) -> (u32, u32) {
    let needle = "unsafe";
    let mut from = 0;
    for index in 0..=occurrence {
        let relative = source[from..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing unsafe occurrence {index} in {source:?}"));
        let start = from + relative;
        if index == occurrence {
            return (start as u32, (start + needle.len()) as u32);
        }
        from = start + needle.len();
    }
    unreachable!()
}

/// On-point slice 5 (defect `06 I-5`): the whole comment block directly above the line counts
/// (it was a five-line window), and so does a comment on the same line; a comment above a line of
/// code belongs to that line.
#[test]
fn safety_comment_reads_the_whole_block_above_and_the_same_line() {
    let check = |source: &str| {
        has_safety_comment_in_preceding_lines(source, source.rfind("unsafe").unwrap())
    };
    assert!(check("// SAFETY: reason\n// next\nunsafe { call(); }"));
    assert!(check(
        "// SAFETY: reason\n// 1\n// 2\n// 3\n// 4\n// 5\nunsafe { call(); }"
    ));
    assert!(check("/* SAFETY: reason\n * more\n */\n#[allow(x)]\nunsafe { call(); }"));
    assert!(check("let x = unsafe { call() }; // SAFETY: reason"));
    // A blank line or a line of code ends the block.
    assert!(!check("// SAFETY: reason\n\nunsafe { call(); }"));
    assert!(!check(
        "// SAFETY: for the line below\nassert!(unsafe { a() });\nlet y = unsafe { b() };"
    ));
    assert!(!check("// no reason given\nunsafe { call(); }"));
}

#[test]
fn unsafe_audit_reports_block_fn_trait_impl_kinds_with_exact_spans() {
    // Four top-level kinds; exact spans for item kinds are the `unsafe` token.
    let source = "\
unsafe trait Marker {}\n\
unsafe impl Marker for () {}\n\
pub unsafe fn raw_ptr() {}\n\
pub fn uses_block() { unsafe { let _x = 1; } }\n";
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(source);
    let output = run(&snapshot, None, None, false).unwrap();

    let by_kind = |kind: UnsafeKind| -> Vec<&UnsafeAuditFinding> {
        output
            .findings
            .iter()
            .filter(|finding| finding.kind == kind)
            .collect()
    };

    let traits = by_kind(UnsafeKind::Trait);
    assert_eq!(traits.len(), 1, "{output:#?}");
    assert_eq!(traits[0].file, "src/lib.rs");
    assert_eq!(traits[0].span, unsafe_token_span(source, 0));
    assert_eq!(traits[0].target_kind.as_deref(), Some("lib"));

    let impls = by_kind(UnsafeKind::Impl);
    assert_eq!(impls.len(), 1, "{output:#?}");
    assert_eq!(impls[0].span, unsafe_token_span(source, 1));

    let functions = by_kind(UnsafeKind::Function);
    assert_eq!(functions.len(), 1, "{output:#?}");
    assert_eq!(functions[0].span, unsafe_token_span(source, 2));
    assert_eq!(
        functions[0].enclosing_function_name.as_deref(),
        Some("audit_fixture::raw_ptr")
    );

    let blocks = by_kind(UnsafeKind::Block);
    assert_eq!(blocks.len(), 1, "{output:#?}");
    let block_start = source.find("unsafe { let _x = 1; }").unwrap();
    let block_end = block_start + "unsafe { let _x = 1; }".len();
    assert_eq!(blocks[0].span, (block_start as u32, block_end as u32));
    assert_eq!(
        blocks[0].enclosing_function_name.as_deref(),
        Some("audit_fixture::uses_block")
    );

    assert_eq!(output.findings.len(), 4, "{output:#?}");
}

#[test]
fn unsafe_audit_reports_unsafe_methods_as_function_kind() {
    let source = "\
pub struct Holder;\n\
impl Holder {\n\
    pub unsafe fn method(&self) {}\n\
}\n\
pub trait Ops {\n\
    unsafe fn required(&self);\n\
}\n";
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(source);
    let output = run(&snapshot, None, None, false).unwrap();
    let functions: Vec<_> = output
        .findings
        .iter()
        .filter(|finding| finding.kind == UnsafeKind::Function)
        .collect();
    assert_eq!(functions.len(), 2, "{output:#?}");
    assert_eq!(functions[0].span, unsafe_token_span(source, 0));
    assert_eq!(functions[1].span, unsafe_token_span(source, 1));
    assert!(
        output
            .findings
            .iter()
            .all(|f| f.kind == UnsafeKind::Function)
    );
}

#[test]
fn unsafe_audit_leaves_out_cfg_test_code_only_when_asked() {
    // Output-9 step 5: the unsafe scan follows the role rule of the other source scans.
    let source = "\
pub fn production() { unsafe { let _x = 1; } }\n\
#[cfg(test)]\n\
mod tests {\n\
    fn helper() { unsafe { let _y = 2; } }\n\
    unsafe impl Send for super::Wrapper {}\n\
}\n\
pub struct Wrapper;\n";
    let (_workspace, _artifacts, snapshot) = native_audit_snapshot(source);
    let all = run(&snapshot, None, None, false).unwrap();
    let production_only = run(&snapshot, None, None, true).unwrap();
    assert_eq!(all.findings.len(), 3, "{all:#?}");
    assert_eq!(production_only.findings.len(), 1, "{production_only:#?}");
    assert_eq!(
        production_only.findings[0].enclosing_function_name.as_deref(),
        Some("audit_fixture::production")
    );
}
