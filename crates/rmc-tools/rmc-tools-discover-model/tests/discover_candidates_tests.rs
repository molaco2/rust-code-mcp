// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::discover::*;
use rmc_graph_model::{GenericBound, Param};

/// On-point slice 4b: a node of a macro expansion file (a derived member) is targeted by its
/// qualified name, never by bytes of a file that no reader can open; a workspace node keeps its
/// file and bytes.
#[test]
fn an_expansion_node_is_targeted_by_name() {
    let mut node = test_function_node();
    let by_file = target_from_node(&node);
    assert_eq!(by_file.file.as_deref(), Some("src/lib.rs"));
    assert!(by_file.qualified_name.is_none());
    node.file = Some("__rmc_expansion/0f2f.rs".to_string());
    let by_name = target_from_node(&node);
    assert_eq!(by_name.qualified_name.as_deref(), Some("demo::compute"));
    assert!(by_name.file.is_none() && by_name.byte_start.is_none());
}

#[test]
fn lookup_preview_uses_doc_comments_and_signature_with_cap() {
    let node = test_function_node();
    let signature = FunctionSignature {
        is_async: true,
        self_param: None,
        params: vec![Param {
            name: "value".to_string(),
            ty: "u32".to_string(),
            by_ref: false,
            mutability: false,
        }],
        return_type: "bool".to_string(),
        generics: vec![GenericBound {
            name: "T".to_string(),
            bounds: vec!["Send".to_string()],
        }],
    };

    let preview = lookup_preview_from_parts(None, &node, Some(&signature), true).expect("preview");

    assert!(preview.contains("First preview line."));
    assert!(preview.contains("Second preview line."));
    assert!(preview.contains("pub async fn compute<T: Send>(value: u32) -> bool"));
    assert!(!preview.contains("#[inline]"));
    assert!(!preview.contains("Third preview line"));
    assert!(preview.lines().count() <= DISCOVER_PREVIEW_MAX_LINES);
    assert!(preview.chars().count() <= DISCOVER_PREVIEW_MAX_CHARS);
}

#[test]
fn lookup_preview_falls_back_to_source_declaration() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("create src");
    let source = "\
/// Docs are absent from the graph node in this fixture.
#[derive(Debug)]
pub struct Thing {
    value: u32,
}
";
    std::fs::write(temp.path().join("src/lib.rs"), source).expect("write source");
    let mut node = test_function_node();
    node.display_name = "Thing".to_string();
    node.qualified_name = "demo::Thing".to_string();
    node.item_kind = Some(ItemKind::Struct);
    node.attributes = Vec::new();
    node.span = Some((0, source.len() as u32));

    let root = rmc_workspace_fs::WorkspaceRoot::open(temp.path()).unwrap();
    let workspace = root.handle();
    let preview = lookup_preview_from_parts(Some(&workspace), &node, None, true).expect("preview");

    // On-point slice 6a: the one declaration renderer of both tools gives the header alone.
    assert_eq!(preview, "pub struct Thing");
    assert!(lookup_preview_from_parts(Some(&workspace), &node, None, false).is_none());
}

#[test]
fn capped_preview_limits_lines_and_characters() {
    let preview = capped_preview_from_lines(["one", "two", "three", "four"]).expect("line preview");
    assert_eq!(preview, "one\ntwo\nthree");

    let long = "x".repeat(DISCOVER_PREVIEW_MAX_CHARS + 20);
    let preview = capped_preview_from_lines([long.as_str()]).expect("char preview");
    assert_eq!(preview.chars().count(), DISCOVER_PREVIEW_MAX_CHARS);
}

#[test]
fn fill_row_declarations_uses_retained_node_id_over_hit_span() {
    let fixture = rmc_tools_test_support::role_fixture::RoleFixture::new("fill-row-declarations");
    let snap = &fixture.snapshot;
    let (prod_id, prod_node) = snap
        .lookup_by_qualified_name("app::prod")
        .expect("lookup app::prod")
        .expect("app::prod exists");
    let (crate_id, crate_node) = snap
        .lookup_all_by_qualified_name("app")
        .expect("lookup app crate")
        .into_iter()
        .find(|(_, node)| node.kind == NodeKind::Crate)
        .expect("app crate exists");
    assert_eq!(crate_node.kind, NodeKind::Crate);

    // 1. Exact literal hit whose file/span is an inner literal offset rather than the declaration
    //    span, with retained `declaration_node_id` from `candidate_from_node`.
    let mut exact_hit = candidate_from_node(&prod_node, MatchSource::Exact, ScoreKind::Boolean, 1);
    assert_eq!(exact_hit.declaration_node_id, Some(prod_id));
    exact_hit.visibility = None;
    exact_hit.signature = None;
    let inner_start = prod_node.span.map(|(s, _)| s + 2).unwrap_or(2);
    exact_hit.span = Some((inner_start, inner_start + 3));

    // 2. SimilarityItem row (`cluster` shape) with `declaration_node_id: None` resolves by
    //    `(file, span)` / qualified name fallback.
    let sim_item = SimilarityItem {
        qualified_name: prod_node.qualified_name.clone(),
        item_kind: prod_node.item_kind.map(|k| format!("{k:?}")),
        file: prod_node.file.clone(),
        span: prod_node.span,
        node_id: None,
    };
    let sim_candidate = candidate_from_similarity_item(
        &sim_item,
        MatchSource::VectorItem,
        ScoreKind::Similarity,
        2,
        None,
    );
    assert_eq!(sim_candidate.declaration_node_id, None);

    // 3. Crate candidate (`workspace_overview` shape) stays without signature.
    let mut crate_candidate =
        candidate_from_node(&crate_node, MatchSource::Structural, ScoreKind::Boolean, 3);
    assert_eq!(crate_candidate.declaration_node_id, Some(crate_id));
    crate_candidate.signature = None;

    let mut rows = vec![exact_hit, sim_candidate, crate_candidate];
    fill_row_declarations(snap, true, &mut rows);

    let exact_sig = rows[0]
        .signature
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("retained declaration_node_id must render signature despite inner hit span");
    assert!(exact_sig.contains("fn prod"), "{exact_sig}");
    assert!(rows[0].visibility.is_some(), "{:?}", rows[0].visibility);

    let sim_sig = rows[1]
        .signature
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("SimilarityItem fallback must render signature");
    assert!(sim_sig.contains("fn prod"), "{sim_sig}");
    assert!(rows[1].visibility.is_some(), "{:?}", rows[1].visibility);

    assert!(
        rows[2].signature.is_none(),
        "Crate candidates must never receive a declaration signature: {:?}",
        rows[2].signature
    );

    // `declaration_node_id` is internal and never serialized onto the wire.
    let wire = serde_json::to_value(&rows[0]).expect("serialize candidate");
    assert!(wire.get("declaration_node_id").is_none(), "{wire:#}");
}

#[test]
fn summary_cluster_rows_retain_node_id_and_fallback_fails_closed_on_collision() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['dup']\nresolver = '2'\n",
        ),
        (
            "dup/Cargo.toml",
            "[package]\nname = 'dup'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "dup/src/lib.rs",
            r#"#[cfg(not(test))]
pub fn collide(alpha: i32) -> i32 {
    alpha
}

#[cfg(test)]
pub(crate) fn collide(label: &str) -> usize {
    label.len()
}

pub fn unique_fn(flag: bool) -> bool {
    flag
}
"#,
        ),
    ];

    let fixture = DeclarationsFixture::with_files("summary-cluster-node-id", FILES);
    let snap = &fixture.snapshot;

    let collide_nodes: Vec<(NodeId, Node)> = snap
        .lookup_all_by_qualified_name("dup::collide")
        .expect("lookup dup::collide")
        .into_iter()
        .filter(|(_, n)| n.kind == NodeKind::Item)
        .collect();
    assert_eq!(
        collide_nodes.len(),
        2,
        "expected two distinct declarations sharing dup::collide: {collide_nodes:?}"
    );
    let (prod_id, _) = collide_nodes
        .iter()
        .find(|(_, n)| n.visibility.as_deref() == Some("pub"))
        .expect("prod dup::collide");
    let (test_id, _) = collide_nodes
        .iter()
        .find(|(_, n)| n.visibility.as_deref() != Some("pub"))
        .expect("test dup::collide");
    assert_ne!(prod_id, test_id);

    // 1. Summary-mode `SimilarityItem`s (`file: None, span: None`) carrying `node_id` preserve
    //    exact identity in `candidate_from_similarity_item` and enrich each declaration with its
    //    own signature & visibility without cross-contamination.
    let summary_prod = SimilarityItem {
        qualified_name: "dup::collide".to_string(),
        item_kind: Some("Function".to_string()),
        file: None,
        span: None,
        node_id: Some(*prod_id),
    };
    let summary_test = SimilarityItem {
        qualified_name: "dup::collide".to_string(),
        item_kind: Some("Function".to_string()),
        file: None,
        span: None,
        node_id: Some(*test_id),
    };
    let mut rows = vec![
        candidate_from_similarity_item(
            &summary_prod,
            MatchSource::VectorItem,
            ScoreKind::None,
            1,
            None,
        ),
        candidate_from_similarity_item(
            &summary_test,
            MatchSource::VectorItem,
            ScoreKind::None,
            2,
            None,
        ),
    ];
    assert_eq!(rows[0].declaration_node_id, Some(*prod_id));
    assert_eq!(rows[1].declaration_node_id, Some(*test_id));
    fill_row_declarations(snap, true, &mut rows);

    let prod_sig = rows[0]
        .signature
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("prod summary signature");
    let test_sig = rows[1]
        .signature
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("test summary signature");
    assert!(
        prod_sig.contains("alpha: i32") && prod_sig.contains("-> i32"),
        "prod row must keep its own signature: {prod_sig}"
    );
    assert_eq!(rows[0].visibility.as_deref(), Some("pub"));
    assert!(
        test_sig.contains("label: &str") && test_sig.contains("-> usize"),
        "test row must keep its own signature: {test_sig}"
    );
    assert_eq!(rows[1].visibility.as_deref(), Some("pub(crate)"));

    // 2. Without `declaration_node_id` and without `(file, span)`, `resolve_candidate_node` MUST
    //    fail closed (`None`) on multi-declaration collisions instead of guessing.
    let ambiguous = candidate_from_similarity_item(
        &SimilarityItem {
            qualified_name: "dup::collide".to_string(),
            item_kind: Some("Function".to_string()),
            file: None,
            span: None,
            node_id: None,
        },
        MatchSource::VectorItem,
        ScoreKind::None,
        3,
        None,
    );
    assert!(
        resolve_candidate_node(snap, &ambiguous).is_none(),
        "ambiguous summary fallback without node_id or file/span must fail closed"
    );

    // 3. Without `declaration_node_id` and without `(file, span)`, a unique declaration (even with
    //    multiple lib + cfg(test) compilation copies sharing the same concrete `(file, span)`)
    //    still resolves cleanly.
    let unique = candidate_from_similarity_item(
        &SimilarityItem {
            qualified_name: "dup::unique_fn".to_string(),
            item_kind: Some("Function".to_string()),
            file: None,
            span: None,
            node_id: None,
        },
        MatchSource::VectorItem,
        ScoreKind::None,
        4,
        None,
    );
    let (_, resolved_unique) = resolve_candidate_node(snap, &unique).expect(
        "unique declaration with compilation copies at identical (file, span) must resolve",
    );
    assert_eq!(resolved_unique.qualified_name, "dup::unique_fn");
}

#[test]
fn issue_22_normalizes_pub_self_and_backfills_private_module_visibility() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    let mut pub_self_node = test_function_node();
    for raw in ["pub(self)", "pub(in self)", "pub (self)"] {
        pub_self_node.visibility = Some(raw.to_owned());
        let row = candidate_from_node(&pub_self_node, MatchSource::Exact, ScoreKind::Boolean, 1);
        assert_eq!(row.visibility.as_deref(), Some("private"), "{raw}");
    }

    let fixture = DeclarationsFixture::single_crate(
        "issue-22-vis-backfill",
        "vis",
        &[(
            "src/lib.rs",
            "mod hidden { pub fn inside() {} }\npub mod api {}\npub(self) fn local() {}\n",
        )],
    );
    let snap = &fixture.snapshot;
    let node_of = |qname: &str| {
        snap.lookup_all_by_qualified_name(qname)
            .unwrap()
            .into_iter()
            .find(|(_, n)| matches!(n.kind, NodeKind::Module | NodeKind::Item))
            .expect(qname)
            .1
    };

    let mut local_raw = candidate_from_node(
        &node_of("vis::local"),
        MatchSource::Exact,
        ScoreKind::Boolean,
        3,
    );
    assert_eq!(local_raw.visibility.as_deref(), Some("private"));
    // Pre-populated raw `"pub(self)"` is normalized by `fill_row_declarations`.
    local_raw.visibility = Some("pub(in self)".to_owned());

    let mut rows = vec![
        candidate_from_node(
            &node_of("vis::hidden"),
            MatchSource::Structural,
            ScoreKind::None,
            1,
        ),
        candidate_from_node(
            &node_of("vis::api"),
            MatchSource::Structural,
            ScoreKind::None,
            2,
        ),
        local_raw,
        candidate_from_node(&node_of("vis"), MatchSource::Structural, ScoreKind::None, 4),
    ];
    fill_row_declarations(snap, true, &mut rows);

    assert_eq!(rows[0].visibility.as_deref(), Some("private"));
    assert_eq!(rows[0].signature, Some(serde_json::json!("mod hidden")));
    assert_eq!(rows[1].visibility.as_deref(), Some("pub"));
    assert_eq!(rows[1].signature, Some(serde_json::json!("pub mod api")));
    assert_eq!(rows[2].visibility.as_deref(), Some("private"));
    assert_eq!(rows[3].visibility.as_deref(), Some("pub"));
}

#[test]
fn issue_23_backfills_kind_and_item_kind_and_suppresses_item_node_kind() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    let fixture = DeclarationsFixture::single_crate(
        "issue-23-kind-backfill",
        "kind_demo",
        &[(
            "src/lib.rs",
            "pub struct Thing;\npub fn work() {}\npub mod sub {}\n",
        )],
    );
    let snap = &fixture.snapshot;
    let (fn_id, fn_node) = snap
        .lookup_by_qualified_name("kind_demo::work")
        .unwrap()
        .expect("kind_demo::work");
    let (st_id, st_node) = snap
        .lookup_by_qualified_name("kind_demo::Thing")
        .unwrap()
        .expect("kind_demo::Thing");
    let (mod_id, mod_node) = snap
        .lookup_all_by_qualified_name("kind_demo::sub")
        .unwrap()
        .into_iter()
        .find(|(_, n)| n.kind == NodeKind::Module)
        .expect("kind_demo::sub");

    // 1. Pre-filled visibility/signature still backfills `kind` & `item_kind`.
    let mut finding = candidate_from_finding(
        fn_node.qualified_name.clone(),
        fn_node.file.clone(),
        fn_node.span,
        MatchSource::Structural,
        1,
        None,
    )
    .with_declaration_node(fn_id);
    finding.visibility = Some("pub".to_owned());
    finding.signature = Some(serde_json::json!("pub fn work()"));

    // 2. SimilarityItem with `item_kind: None` backfills via declarations pass.
    let sim_missing = candidate_from_similarity_item(
        &SimilarityItem {
            qualified_name: st_node.qualified_name.clone(),
            item_kind: None,
            file: st_node.file.clone(),
            span: st_node.span,
            node_id: Some(st_id),
        },
        MatchSource::VectorItem,
        ScoreKind::Similarity,
        2,
        None,
    );
    assert!(sim_missing.item_kind.is_none());

    // 3. SimilarityItem with `item_kind: Some(...)` populates immediately.
    let sim_parsed = candidate_from_similarity_item(
        &SimilarityItem {
            qualified_name: st_node.qualified_name.clone(),
            item_kind: Some("Struct".to_owned()),
            file: st_node.file.clone(),
            span: st_node.span,
            node_id: Some(st_id),
        },
        MatchSource::VectorItem,
        ScoreKind::Similarity,
        3,
        None,
    );
    assert_eq!(sim_parsed.item_kind, Some(ItemKind::Struct));

    // 4. Tentative `NodeKind::Item` without `item_kind` reconciles to `Module`.
    let mut tentative_mod = candidate_from_finding(
        mod_node.qualified_name.clone(),
        mod_node.file.clone(),
        mod_node.span,
        MatchSource::Structural,
        4,
        None,
    )
    .with_declaration_node(mod_id);
    tentative_mod.kind = Some(NodeKind::Item);

    let mut rows = vec![finding, sim_missing, tentative_mod];
    fill_row_declarations(snap, true, &mut rows);

    assert_eq!(rows[0].kind, Some(NodeKind::Item));
    assert_eq!(rows[0].item_kind, Some(ItemKind::Function));
    assert_eq!(rows[1].item_kind, Some(ItemKind::Struct));
    assert_eq!(rows[2].kind, Some(NodeKind::Module));
    assert!(rows[2].item_kind.is_none());
    for (row, expected) in [(&rows[0], "function"), (&rows[1], "struct")] {
        let wire = serde_json::to_value(row).unwrap();
        assert_eq!(wire["item_kind"], expected, "{wire:#}");
        assert!(wire.get("node_kind").is_none(), "{wire:#}");
    }
    let mod_wire = serde_json::to_value(&rows[2]).unwrap();
    assert_eq!(mod_wire["node_kind"], "module", "{mod_wire:#}");
    assert!(mod_wire.get("item_kind").is_none(), "{mod_wire:#}");
}
