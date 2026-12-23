use super::*;
use rmc_graph_model::{GapId, SourceFileId};

fn macro_gap(key: GapKey) -> DigestEntry {
    DigestEntry {
        section: "node",
        capability: "references".to_string(),
        state: "incomplete",
        gaps: vec![(key, "generated_macro".to_string())],
        census_unmatched: false,
    }
}

fn row(entries: Vec<DigestEntry>) -> CoverageDigest {
    CoverageDigest {
        entries,
        ..Default::default()
    }
}

/// One gap site that the coverage of many rows reports counts once, with the rows that carry
/// it. Gaps with no site keep their own ids, so they are never merged.
#[test]
fn page_summary_counts_distinct_gap_sites_and_their_rows() {
    let file = SourceFileId::from_components(&["crates/domain/src/record.rs"]);
    let shared = GapKey::Site(file, (5442, 5567));
    let mut summary = CoverageSummary::default();
    for name in ["domain::cache", "domain::id", "domain::tool"] {
        summary.add(name, &row(vec![macro_gap(shared)]));
    }
    let stats = &summary.sections["node"]["references"];
    assert_eq!(stats.gaps["generated_macro"].len(), 1);
    assert_eq!(stats.gap_rows["generated_macro"], 3);

    // Two siteless gaps of the same reason stay two gaps; a row with two entries for one
    // capability and reason counts as one row.
    let first = GapKey::Id(GapId::from_components(&["first"]));
    let second = GapKey::Id(GapId::from_components(&["second"]));
    summary.add(
        "domain::session",
        &row(vec![macro_gap(first), macro_gap(second)]),
    );
    let stats = &summary.sections["node"]["references"];
    assert_eq!(stats.gaps["generated_macro"].len(), 3);
    assert_eq!(stats.gap_rows["generated_macro"], 4);

    // The same span in another file is another gap.
    let other = SourceFileId::from_components(&["crates/domain/src/session.rs"]);
    summary.add(
        "domain::thinking",
        &row(vec![macro_gap(GapKey::Site(other, (5442, 5567)))]),
    );
    let stats = &summary.sections["node"]["references"];
    assert_eq!(stats.gaps["generated_macro"].len(), 4);
    assert_eq!(stats.gap_rows["generated_macro"], 5);
    assert_eq!(summary.distinct_gap_count(), 4);
}

/// The total `gaps` of a summary counts one gap once, also when several capabilities or sections
/// report it.
#[test]
fn the_total_gap_count_counts_each_gap_once() {
    let file = SourceFileId::from_components(&["crates/app/src/lib.rs"]);
    let shared = GapKey::Site(file, (10, 20));
    let mut calls = macro_gap(shared);
    calls.capability = "calls".to_string();
    let mut source = macro_gap(shared);
    source.section = "source_file";
    let other = macro_gap(GapKey::Site(file, (30, 40)));
    let mut summary = CoverageSummary::default();
    summary.add("app::a", &row(vec![macro_gap(shared), calls, source]));
    summary.add("app::b", &row(vec![other]));
    assert_eq!(summary.distinct_gap_count(), 2);
    assert_eq!(CoverageSummary::default().distinct_gap_count(), 0);
}

/// Output-9 step 7: the fixed explanation of the block is in the tool description, so a response
/// gives a `detail` line only when some rows were not read, and that line is short.
#[test]
fn the_summary_detail_is_one_short_line_only_for_rows_that_were_not_read() {
    assert_eq!(summary_detail(&[]), None);
    let detail = summary_detail(&[
        ("app::a".to_string(), "read_limit"),
        ("app::b".to_string(), "read_limit"),
        ("app::c".to_string(), "unreadable"),
    ])
    .expect("rows that were not read give a detail line");
    assert_eq!(
        detail,
        "the claims of 3 row(s) were not read (2 read_limit, 1 unreadable), so row_claim_gaps does not count them: their gaps are unknown, not 0"
    );
    assert!(detail.len() < 160, "{detail}");
}

/// Output-9 step 7: a row list gives its count, and the names only when they tell which rows
/// (not all rows are in it) or with `include_coverage`.
#[test]
fn a_row_list_gives_names_only_when_they_tell_which_rows() {
    let names = vec!["app::a".to_string(), "app::b".to_string()];
    let mut all = serde_json::Map::new();
    insert_row_list(&mut all, "truncated_rows", &names, 2, false);
    assert_eq!(all.get("truncated_rows_count"), Some(&json!(2)));
    assert!(all.get("truncated_rows").is_none());

    let mut some = serde_json::Map::new();
    insert_row_list(&mut some, "truncated_rows", &names, 5, false);
    assert_eq!(some.get("truncated_rows"), Some(&json!(names)));

    let mut opt_in = serde_json::Map::new();
    insert_row_list(&mut opt_in, "truncated_rows", &names, 2, true);
    assert_eq!(opt_in.get("truncated_rows"), Some(&json!(names)));

    let mut none = serde_json::Map::new();
    insert_row_list(&mut none, "truncated_rows", &[], 2, false);
    assert!(none.is_empty());
    assert_eq!(
        short_fingerprint("7ce9eb5917a24b26e169d060c4eda5d4"),
        "7ce9eb5917a24b26"
    );
}

/// Output-9 step 3: a row whose claims were not read is counted as a row, but not as a read row,
/// so a summary with only such rows does not say "0 gaps" as if it were proved.
#[test]
fn rows_that_were_not_read_do_not_count_as_zero_gaps() {
    let file = SourceFileId::from_components(&["crates/app/src/lib.rs"]);
    let mut summary = CoverageSummary::default();
    summary.add(
        "app::read",
        &row(vec![macro_gap(GapKey::Site(file, (10, 20)))]),
    );
    summary.add(
        "app::not_read",
        &CoverageDigest {
            unavailable: Some("read_limit"),
            ..Default::default()
        },
    );
    assert_eq!(summary.rows, 2);
    assert_eq!(summary.rows - summary.unavailable_rows.len(), 1);
    assert_eq!(summary.distinct_gap_count(), 1);
    let detail = summary_detail(&summary.unavailable_rows).expect("one row was not read");
    assert!(
        detail.contains("the claims of 1 row(s) were not read"),
        "{detail}"
    );
}

/// Output-9 step 7: a row that was not read does not make every capability `mixed` with a
/// `no_fact` count; the states are counted over the read rows.
#[test]
fn a_row_that_was_not_read_does_not_make_the_capabilities_mixed() {
    let file = SourceFileId::from_components(&["crates/app/src/lib.rs"]);
    let complete = |capability: &str| DigestEntry {
        section: "node",
        capability: capability.to_string(),
        state: "complete",
        gaps: Vec::new(),
        census_unmatched: false,
    };
    let mut summary = CoverageSummary::default();
    for name in ["app::a", "app::b"] {
        summary.add(
            name,
            &row(vec![
                complete("calls"),
                macro_gap(GapKey::Site(file, (10, 20))),
            ]),
        );
    }
    summary.add(
        "app::not_read",
        &CoverageDigest {
            unavailable: Some("read_limit"),
            ..Default::default()
        },
    );
    let node = &summary.section_values()["node"];
    assert_eq!(node["complete"], json!(["calls"]), "{node:#}");
    assert!(node.get("mixed").is_none(), "{node:#}");
    assert_eq!(
        node["incomplete"]["references"]["generated_macro"]["rows"],
        2
    );

    // A capability that one read row lacks is still mixed, with its `no_fact` count.
    summary.add(
        "app::c",
        &row(vec![macro_gap(GapKey::Site(file, (10, 20)))]),
    );
    let node = &summary.section_values()["node"];
    assert_eq!(
        node["mixed"]["calls"],
        json!({"complete": 2, "no_fact": 1}),
        "{node:#}"
    );
}

/// Output-9 step 3: gap rows come in file, span, and reason order, whatever the stored order.
#[test]
fn gap_rows_are_sorted_by_file_span_and_reason() {
    let gap = |file: Option<&str>, span: Option<(u32, u32)>, reason: &str| {
        (
            (file.map(str::to_owned), span, reason.to_string()),
            json!({"file": file, "snapshot_span": span, "reason": reason}),
        )
    };
    let rows = sorted_gaps(vec![
        gap(Some("src/b.rs"), Some((5, 9)), "unresolved_path"),
        gap(Some("src/a.rs"), Some((40, 50)), "generated_macro"),
        gap(None, None, "missing_source"),
        gap(Some("src/a.rs"), Some((3, 4)), "unresolved_path"),
        gap(Some("src/a.rs"), Some((3, 4)), "generated_macro"),
    ]);
    let order: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["file"].clone(),
                row["snapshot_span"][0].clone(),
                row["reason"].clone(),
            )
        })
        .collect();
    assert_eq!(
        order,
        vec![
            (json!(null), json!(null), json!("missing_source")),
            (json!("src/a.rs"), json!(3), json!("generated_macro")),
            (json!("src/a.rs"), json!(3), json!("unresolved_path")),
            (json!("src/a.rs"), json!(40), json!("generated_macro")),
            (json!("src/b.rs"), json!(5), json!("unresolved_path")),
        ]
    );
}

/// Output-7 step 10: unit key values that the build keeps as JSON text are sent as JSON values, at
/// every depth; other text stays a string.
#[test]
fn embedded_json_text_is_sent_as_json_values() {
    let wire = json!({
        "source": "[\"path+file:///w/app#0.1.0\",\"app\",\"app\",\"lib\",\"src/lib.rs\"]",
        "config": {
            "dependency_aliases": {"serde": "[\"serde\",\"registry#serde@1\",[[\"normal\",null]]]"},
            "semantic_options": {
                "rmc.derive_helpers.serde": "{\"Serialize\":[\"serde\"]}",
                "cargo.profile": "dev",
                "rmc.explicit.check_cfg": "[not json",
                "rustc.flags": "[]"
            }
        }
    });
    let decoded = decode_embedded_json(wire);
    assert_eq!(decoded["source"][3], "lib");
    assert_eq!(
        decoded["config"]["dependency_aliases"]["serde"][2][0][0],
        "normal"
    );
    let options = &decoded["config"]["semantic_options"];
    assert_eq!(options["rmc.derive_helpers.serde"]["Serialize"][0], "serde");
    assert_eq!(options["cargo.profile"], "dev");
    assert_eq!(options["rmc.explicit.check_cfg"], "[not json");
    assert_eq!(options["rustc.flags"], json!([]));
}

#[test]
fn embedded_json_text_decodes_past_sixteen_enclosing_containers() {
    let mut nested = json!("[1]");
    let mut double_nested = json!("[\"[2]\"]");
    for _ in 0..32 {
        nested = json!([nested]);
        double_nested = json!([double_nested]);
    }
    let decoded = decode_embedded_json(json!({
        "single": nested,
        "double": double_nested,
    }));

    let mut cur_single = &decoded["single"];
    let mut cur_double = &decoded["double"];
    for _ in 0..32 {
        cur_single = &cur_single[0];
        cur_double = &cur_double[0];
    }
    assert_eq!(*cur_single, json!([1]));
    assert_eq!(*cur_double, json!([[2]]));
}

struct RowReaderFixture {
    _dir: tempfile::TempDir,
    snapshot: OpenedSnapshot,
    file_a_nodes: [(NodeId, &'static str); 3],
    file_b_nodes: [(NodeId, &'static str); 2],
}

fn row_reader_fixture() -> RowReaderFixture {
    use rmc_graph_model::*;
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
    use std::collections::{BTreeMap, BTreeSet};

    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/test-data/row-fact-reader");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("issue40-")
        .tempdir_in(&base)
        .unwrap();
    let workspace = dir.path().join("workspace");
    let artifacts = dir.path().join("artifacts");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();
    let src_a = "pub fn a1() {}\npub fn a2() {}\npub fn a3() {}\n";
    let src_b = "pub fn b1() {}\npub fn b2() {}\n";
    std::fs::write(workspace.join("src/a.rs"), src_a).unwrap();
    std::fs::write(workspace.join("src/b.rs"), src_b).unwrap();
    let hash = workspace_hash(&workspace);

    let ws = NodeId::from_components(&["rfr", "workspace"]);
    let krate = NodeId::from_components(&["rfr", "crate"]);
    let module = NodeId::from_components(&["rfr", "module"]);
    let a1 = NodeId::from_components(&["rfr", "a1"]);
    let a2 = NodeId::from_components(&["rfr", "a2"]);
    let a3 = NodeId::from_components(&["rfr", "a3"]);
    let b1 = NodeId::from_components(&["rfr", "b1"]);
    let b2 = NodeId::from_components(&["rfr", "b2"]);

    let mk_node = |id, kind, name: &str, parent, file: Option<&str>, span| Node {
        id,
        kind,
        display_name: name.rsplit("::").next().unwrap().into(),
        qualified_name: name.into(),
        crate_id: (kind != NodeKind::Workspace).then_some(krate),
        parent_id: parent,
        item_kind: (kind == NodeKind::Item).then_some(ItemKind::Function),
        file: file.map(str::to_owned),
        span,
        module_source_file: (kind == NodeKind::Module).then(|| "src/a.rs".into()),
        module_child_dir: (kind == NodeKind::Module).then(|| "src".into()),
        visibility: Some("pub".into()),
        attributes: Vec::new(),
        crate_target_kind: (kind == NodeKind::Crate).then(|| "lib".into()),
    };

    let nodes = [
        mk_node(ws, NodeKind::Workspace, "workspace", None, None, None),
        mk_node(krate, NodeKind::Crate, "demo", Some(ws), None, None),
        mk_node(
            module,
            NodeKind::Module,
            "demo",
            Some(krate),
            Some("src/a.rs"),
            Some((0, src_a.len() as u32)),
        ),
        mk_node(
            a1,
            NodeKind::Item,
            "demo::a1",
            Some(module),
            Some("src/a.rs"),
            Some((0, 14)),
        ),
        mk_node(
            a2,
            NodeKind::Item,
            "demo::a2",
            Some(module),
            Some("src/a.rs"),
            Some((15, 29)),
        ),
        mk_node(
            a3,
            NodeKind::Item,
            "demo::a3",
            Some(module),
            Some("src/a.rs"),
            Some((30, 44)),
        ),
        mk_node(
            b1,
            NodeKind::Item,
            "demo::b1",
            Some(module),
            Some("src/b.rs"),
            Some((0, 14)),
        ),
        mk_node(
            b2,
            NodeKind::Item,
            "demo::b2",
            Some(module),
            Some("src/b.rs"),
            Some((15, 29)),
        ),
    ];

    let file_a = SourceFileFact::new(
        &hash,
        "src/a.rs".into(),
        src_a,
        BTreeMap::from([(krate, RustEdition::Rust2021)]),
    )
    .unwrap();
    let file_b = SourceFileFact::new(
        &hash,
        "src/b.rs".into(),
        src_b,
        BTreeMap::from([(krate, RustEdition::Rust2021)]),
    )
    .unwrap();

    let unit: UnitKey = serde_json::from_value(json!({
        "source": "rfr-demo",
        "config": {
            "domain": "Target",
            "target": "x86_64-unknown-linux-gnu",
            "cfg": { "atoms": [], "complete": true },
            "features": [],
            "edition": "2021",
            "semantic_options": {},
            "dependency_aliases": {}
        }
    }))
    .unwrap();
    let mut semantic_facts = SemanticFacts::default();
    semantic_facts.intern_unit(&unit);

    let file_a_calls = CoverageKey::new(
        ResolutionScope::SourceFile {
            file: file_a.id,
            compilation: krate,
        },
        SemanticCapability::Calls,
    );
    let mut ev1 = LookupEvidence {
        id: [0; 32],
        unit: unit.id(),
        compilation: krate,
        key: file_a_calls.clone(),
        kind: LookupKind::LexicalScope,
        source_inputs: BTreeMap::from([(file_a.id, file_a.content_hash.clone())]),
        positive_inputs: BTreeSet::new(),
        absent_probes: BTreeSet::new(),
        candidates: BTreeSet::new(),
        completeness: serde_json::from_value(json!("Complete")).unwrap(),
    };
    ev1.id = ev1.canonical_id();
    let mut ev2 = LookupEvidence {
        id: [0; 32],
        kind: LookupKind::TraitScope,
        ..ev1.clone()
    };
    ev2.id = ev2.canonical_id();
    semantic_facts.scope_accounting.insert(
        file_a_calls.clone(),
        ScopeAccountingFact {
            version: SEMANTIC_FACT_POLICY_VERSION,
            key: file_a_calls.clone(),
            unit: unit.id(),
            compilation: krate,
            expected_sites: BTreeSet::new(),
            sites: BTreeMap::new(),
            syntax_complete: true,
            lookup_evidence: BTreeSet::from([ev1.id, ev2.id]),
            applicability: Applicability::Applicable,
        },
    );
    semantic_facts.lookup_evidence.insert(ev1.id, ev1);
    semantic_facts.lookup_evidence.insert(ev2.id, ev2);

    let sig_a1 = FunctionSignature {
        is_async: false,
        self_param: None,
        params: Vec::new(),
        return_type: "()".into(),
        generics: Vec::new(),
    };

    let model = ExtractionModel {
        workspace_root: workspace.clone(),
        workspace_hash: hash,
        workspace_id: ws,
        nodes: nodes.into_iter().map(|n| (n.id, n)).collect(),
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: vec![
            (ws, krate),
            (krate, module),
            (module, a1),
            (module, a2),
            (module, a3),
            (module, b1),
            (module, b2),
        ],
        signatures: vec![(a1, sig_a1)],
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts,
    };
    let mut draft = GraphDraft::from_extraction_model(model.clone()).unwrap();
    draft.add_source_file(file_a.clone(), src_a.into()).unwrap();
    draft.add_source_file(file_b.clone(), src_b.into()).unwrap();
    for node in model.nodes.values() {
        if let (Some(path), Some((start, end))) = (node.file.as_deref(), node.span) {
            let file_id = if path == "src/a.rs" {
                file_a.id
            } else {
                file_b.id
            };
            let anchor = SourceAnchor::new(
                file_id,
                start,
                end,
                if node.kind == NodeKind::Module {
                    AnchorKind::Module
                } else {
                    AnchorKind::Declaration
                },
            );
            draft.add_source_anchor(anchor.clone()).unwrap();
            draft.attach_node_anchor(node.id, anchor.id).unwrap();
        }
        for capability in [
            SemanticCapability::References,
            SemanticCapability::Calls,
            SemanticCapability::Bindings,
        ] {
            draft
                .set_coverage(
                    CoverageKey::new(ResolutionScope::SemanticNode(node.id), capability),
                    CoverageState::Complete,
                )
                .unwrap();
        }
    }
    let gap = draft
        .record_gap(ResolutionGap::new(
            file_a_calls.scope.clone(),
            Some(file_a.id),
            Some((0, 14)),
            SemanticCapability::Calls,
            ResolutionGapKind::DynamicDispatch,
            Vec::new(),
        ))
        .unwrap();
    draft
        .set_coverage(
            file_a_calls,
            CoverageState::Incomplete {
                gaps: BTreeSet::from([gap]),
            },
        )
        .unwrap();
    draft
        .set_coverage(
            CoverageKey::new(
                ResolutionScope::SourceFile {
                    file: file_a.id,
                    compilation: krate,
                },
                SemanticCapability::Declarations,
            ),
            CoverageState::Complete,
        )
        .unwrap();
    for cap in [SemanticCapability::Calls, SemanticCapability::Declarations] {
        draft
            .set_coverage(
                CoverageKey::new(
                    ResolutionScope::SourceFile {
                        file: file_b.id,
                        compilation: krate,
                    },
                    cap,
                ),
                CoverageState::Complete,
            )
            .unwrap();
    }
    let sealed = draft.seal().unwrap();
    let ws_root = WorkspaceRoot::open(&workspace).unwrap().handle();
    let art_root = ArtifactRoot::open(&artifacts).unwrap().handle();
    let store = GraphStoreRoot::new(art_root)
        .unwrap()
        .for_workspace(&ws_root)
        .unwrap();
    persist_sealed_graph(
        &store,
        "rfr-fixture",
        &sealed,
        "caller-provided-semantic-model-v1",
        "none: semantic model supplied by caller",
        "caller-provided-semantic-model-v1",
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    RowReaderFixture {
        _dir: dir,
        snapshot,
        file_a_nodes: [(a1, "demo::a1"), (a2, "demo::a2"), (a3, "demo::a3")],
        file_b_nodes: [(b1, "demo::b1"), (b2, "demo::b2")],
    }
}

#[test]
fn row_fact_reader_reuses_shared_txn_memoizes_file_coverage_and_preserves_output() {
    let f = row_reader_fixture();
    let rows: Vec<(NodeId, &str)> = f.file_a_nodes.into_iter().chain(f.file_b_nodes).collect();

    // 1. Default (`include_coverage = false`): 5 rows across 2 files -> 4 source claim reads (2 per file).
    let mut lean = RowFactReader::new(&f.snapshot, RenderPolicy::default(), false, false);
    for &(id, name) in &rows {
        assert_eq!(lean.read(id, name).unwrap(), None);
    }
    assert_eq!(
        lean.source_claim_reads(),
        4,
        "5 rows across 2 (file, compilation) pairs must perform only 4 source claim reads"
    );
    assert_eq!(
        lean.function_signature(f.file_a_nodes[0].0)
            .unwrap()
            .map(|s| s.return_type),
        Some("()".to_string())
    );
    assert_eq!(lean.function_signature(f.file_b_nodes[0].0).unwrap(), None);
    assert_eq!(
        lean.summary(),
        Some(json!({ "state": "incomplete", "gap_count": 1 }))
    );

    // 2. `include_coverage = true` (default lean policy & debug policy):
    //    `node_semantic_facts` reuses the exact same cached source claims -> STILL only 4 reads!
    let debug_policy = RenderPolicy {
        verbosity: crate::response_shape::Verbosity::Debug,
        ..RenderPolicy::default()
    };
    for policy in [RenderPolicy::default(), debug_policy] {
        let mut reader = RowFactReader::new(&f.snapshot, policy, true, false);
        let mut rendered_rows = Vec::new();
        for &(id, name) in &rows {
            rendered_rows.push(reader.read(id, name).unwrap().expect("row facts"));
        }
        assert_eq!(
            reader.source_claim_reads(),
            4,
            "include_coverage=true must reuse memoized source claims across coverage + facts"
        );
        // Verify first row of each file matches a fresh single-row reader identically.
        let mut fresh_a1 = RowFactReader::new(&f.snapshot, policy, true, false);
        assert_eq!(
            rendered_rows[0],
            fresh_a1
                .read(f.file_a_nodes[0].0, f.file_a_nodes[0].1)
                .unwrap()
                .unwrap()
        );
        let mut fresh_b1 = RowFactReader::new(&f.snapshot, policy, true, false);
        assert_eq!(
            rendered_rows[3],
            fresh_b1
                .read(f.file_b_nodes[0].0, f.file_b_nodes[0].1)
                .unwrap()
                .unwrap()
        );
        // Under debug policy, subsequent rows in the same file keep `see_row` references to row 1 / row 4.
        if policy.shows_internals() {
            assert_eq!(rendered_rows[1]["source_coverage"][0]["see_row"], 1);
            assert_eq!(rendered_rows[4]["source_coverage"][0]["see_row"], 4);
        }
        let summary = reader.summary().expect("full summary");
        assert_eq!(summary["rows"], 5);
        assert_eq!(summary["rows_read"], 5);
        assert_eq!(summary["row_claim_gaps"], 1);
    }

    // 3. Tight limits fallback (`omitted_parts`): lean policy skips dead `LARGEST_READ_LIMITS`
    //    re-read while keeping identical lean `omitted` block; debug policy keeps `whole_facts`.
    let tight = SemanticReadLimits {
        max_rows: 2,
        ..SemanticReadLimits::default()
    };
    let mut lean_tight = RowFactReader::new(&f.snapshot, RenderPolicy::default(), true, false);
    let lean_fallback = lean_tight
        .read_with_limits(f.file_a_nodes[0].0, f.file_a_nodes[0].1, tight)
        .unwrap()
        .unwrap();
    assert_eq!(lean_fallback["truncated"], true);
    assert_eq!(lean_fallback["omitted"]["reason"], "read_limit");
    assert!(lean_fallback["omitted"].get("whole_facts").is_none());
    assert!(lean_fallback["omitted"].get("limits").is_none());
    assert_eq!(
        lean_tight.source_claim_reads(),
        2,
        "lean policy must not issue dead LARGEST_READ_LIMITS source reads when omitted.whole_facts is dropped"
    );

    let mut debug_tight = RowFactReader::new(&f.snapshot, debug_policy, true, false);
    let debug_fallback = debug_tight
        .read_with_limits(f.file_a_nodes[0].0, f.file_a_nodes[0].1, tight)
        .unwrap()
        .unwrap();
    assert_eq!(debug_fallback["truncated"], true);
    assert!(debug_fallback["omitted"]["whole_facts"].is_object());
    assert!(debug_fallback["omitted"]["limits"].is_object());
}
