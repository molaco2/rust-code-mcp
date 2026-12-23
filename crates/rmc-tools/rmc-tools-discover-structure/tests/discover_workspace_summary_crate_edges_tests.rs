// rmc-boundary: legacy-cargo
use super::*;
use rmc_graph_query::model::EdgeSymbol;

/// One synthetic cross-crate edge with an anchor symbol plus
/// `bulky_symbol_count` marker-bearing bulky symbols. Every symbol carries
/// `per_symbol_refs` refs, so the edge weight is
/// `per_symbol_refs * (1 + bulky_symbol_count)`.
fn synthetic_crate_edge(
    consumer: &str,
    producer: &str,
    per_symbol_refs: usize,
    bulky_symbol_count: usize,
) -> CrateEdge {
    let mut symbols = vec![EdgeSymbol {
        target_qualified: format!("{producer}::anchor"),
        target_kind: "Function".to_string(),
        binding_kind: Some("Use".to_string()),
        import_count: per_symbol_refs,
        usage_count: 0,
    }];
    for idx in 0..bulky_symbol_count {
        symbols.push(EdgeSymbol {
            target_qualified: format!("{producer}::bulky_symbol_marker_{idx}_{}", "x".repeat(96)),
            target_kind: "Struct".to_string(),
            binding_kind: None,
            import_count: 0,
            usage_count: per_symbol_refs,
        });
    }
    let unique_symbols = symbols.len();
    let total_refs_via_imports = symbols.iter().map(|symbol| symbol.import_count).sum();
    let total_refs_via_usages = symbols.iter().map(|symbol| symbol.usage_count).sum();
    CrateEdge {
        consumer_crate: consumer.to_string(),
        producer_crate: producer.to_string(),
        unique_symbols,
        total_refs_via_imports,
        total_refs_via_usages,
        direct_cargo_dep: true,
        symbols,
    }
}

fn role_crate(name: &str, slot: u8, kind: CrateTargetKind, role: CodeRole) -> RoleCrate {
    RoleCrate {
        id: synthetic_node_id(slot),
        name: name.to_string(),
        target_kind: kind,
        role,
        package_dir: Some(format!("crates/{name}")),
    }
}

/// Production lib → lib edges, every site of production role.
fn role_edges(edges: Vec<CrateEdge>) -> RoleEdges {
    let edges = edges
        .into_iter()
        .enumerate()
        .map(|(idx, edge)| {
            let slot = (idx * 2) as u8 + 100;
            RoleEdge {
                consumer: role_crate(
                    &edge.consumer_crate,
                    slot,
                    CrateTargetKind::Lib,
                    CodeRole::Production,
                ),
                producer: role_crate(
                    &edge.producer_crate,
                    slot + 1,
                    CrateTargetKind::Lib,
                    CodeRole::Production,
                ),
                refs_by_role: [(
                    CodeRole::Production,
                    edge.total_refs_via_imports + edge.total_refs_via_usages,
                )]
                .into_iter()
                .collect(),
                edge,
            }
        })
        .collect();
    RoleEdges {
        edges,
        ..RoleEdges::default()
    }
}

/// Six edges with distinct weights 4, 8, .., 24 (heaviest = producer_5),
/// each carrying 3 bulky marker symbols on top of its anchor.
fn synthetic_crate_edges() -> Vec<CrateEdge> {
    (0..6)
        .map(|idx| {
            synthetic_crate_edge(
                &format!("consumer_{idx}"),
                &format!("producer_{idx}"),
                idx + 1,
                3,
            )
        })
        .collect()
}

/// The aggregate of a `crate_edges` response: its role, its rows, and no `rows_meta` (the
/// response `list_meta` pages the rows, which are the only list).
fn edge_rows(response: &DiscoverResponse) -> (&serde_json::Value, Vec<serde_json::Value>) {
    assert!(response.rows_only, "{response:#?}");
    assert!(response.candidates.is_empty(), "{response:#?}");
    let wire = serde_json::to_value(response).expect("serialize response");
    assert!(
        wire.get("candidates").is_none(),
        "no candidates key: {wire:#}"
    );
    let aggregate = response
        .summary
        .as_ref()
        .expect("summary")
        .structural_aggregate
        .as_ref()
        .expect("aggregate");
    assert_eq!(aggregate.role, "crate_edges");
    assert!(aggregate.rows_meta.is_none(), "{aggregate:#?}");
    let rows = aggregate.rows["edges"]
        .as_array()
        .expect("edges rows")
        .clone();
    (&aggregate.rows["totals"], rows)
}

#[test]
fn crate_edges_summary_true_returns_compact_paged_aggregate() {
    // include_symbols=true must NOT resurrect symbol lists in summary mode
    // (summary wins over the opt-in).
    let mut response = crate_edges_response(
        "/tmp/ws",
        None,
        role_edges(synthetic_crate_edges()),
        ListPage {
            offset: 0,
            limit: 2,
            summary: true,
        },
        true,
    )
    .expect("crate_edges summary response");

    // The response list_meta pages the edge rows.
    assert_eq!(response.list_meta.total_match_count, 6);
    assert_eq!(response.list_meta.returned_match_count, 2);
    assert_eq!(response.list_meta.offset, 0);
    assert_eq!(response.list_meta.limit, 2);
    assert!(response.list_meta.summary);

    let (totals, rows) = edge_rows(&response);
    assert_eq!(totals["edge_count"], serde_json::json!(6));
    // Each edge has 1 anchor + 3 bulky symbols.
    assert_eq!(totals["unique_symbols"], serde_json::json!(24));
    // Anchor imports: 1+2+..+6 = 21; bulky usages: 3 * 21 = 63.
    assert_eq!(totals["refs_via_imports"], serde_json::json!(21));
    assert_eq!(totals["refs_via_usages"], serde_json::json!(63));

    // Heaviest-first ordering: producer_5 carries the most refs.
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0]["producer"]["qualified_name"],
        serde_json::json!("producer_5")
    );
    assert_eq!(
        rows[1]["producer"]["qualified_name"],
        serde_json::json!("producer_4")
    );
    assert!(rows[0].get("symbols").is_none(), "{rows:#?}");

    // Leakage: summary mode emits NO nested symbol lists anywhere, and no
    // candidate list repeats the first symbol of each edge.
    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert!(!serialized.contains("bulky_symbol_marker"), "{serialized}");
    assert!(!serialized.contains("anchor"), "{serialized}");

    // A rows-only page with rows is `ok`, not `empty`.
    finalize_response(&mut response, Instant::now());
    assert_eq!(
        response.status,
        rmc_tools_common::wire_shape::StatusFacts::of_word("ok")
    );
}

#[test]
fn crate_edges_default_pages_rows_without_duplication() {
    let response = crate_edges_response(
        "/tmp/ws",
        None,
        role_edges(synthetic_crate_edges()),
        ListPage {
            offset: 2,
            limit: 2,
            summary: false,
        },
        false,
    )
    .expect("crate_edges response");

    assert_eq!(response.list_meta.total_match_count, 6);
    assert_eq!(response.list_meta.offset, 2);
    assert_eq!(response.list_meta.limit, 2);
    assert_eq!(response.list_meta.returned_match_count, 2);
    assert!(!response.list_meta.summary);

    // The page window holds the 3rd/4th heaviest edges.
    let (_, rows) = edge_rows(&response);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0]["consumer"]["qualified_name"],
        serde_json::json!("consumer_3")
    );
    assert_eq!(
        rows[0]["producer"]["qualified_name"],
        serde_json::json!("producer_3")
    );
    assert_eq!(
        rows[1]["producer"]["qualified_name"],
        serde_json::json!("producer_2")
    );
    assert!(rows[0].get("unique_symbols").is_some(), "{rows:#?}");
    // PR-7 hard-cut: no nested `symbols` list without the explicit opt-in.
    assert!(rows[0].get("symbols").is_none(), "{rows:#?}");

    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert_eq!(
        serialized.matches("bulky_symbol_marker").count(),
        0,
        "{serialized}"
    );
}

#[test]
fn crate_edges_include_symbols_opts_into_edge_row_symbols() {
    let response = crate_edges_response(
        "/tmp/ws",
        None,
        role_edges(synthetic_crate_edges()),
        ListPage {
            offset: 2,
            limit: 2,
            summary: false,
        },
        true,
    )
    .expect("crate_edges response");

    let (_, rows) = edge_rows(&response);
    let symbols = rows[0]["symbols"]
        .as_array()
        .expect("symbols on the edge row");
    assert_eq!(symbols.len(), 4);
    assert_eq!(
        symbols[0]["qualified_name"],
        serde_json::json!("producer_3::anchor")
    );
    // Each bulky symbol name appears exactly once: 2 paged edges x 3 bulky
    // symbols = 6 occurrences.
    let serialized = serde_json::to_string(&response).expect("serialize response");
    assert_eq!(
        serialized.matches("bulky_symbol_marker").count(),
        6,
        "{serialized}"
    );
}

#[test]
fn crate_edges_summary_bytes_stay_bounded_on_bulky_input() {
    // 40 edges x 12 bulky ~120-char symbols each: the full serialization
    // is dominated by nested symbol lists.
    let edges: Vec<CrateEdge> = (0..40)
        .map(|idx| {
            synthetic_crate_edge(
                &format!("consumer_{idx:02}"),
                &format!("producer_{idx:02}"),
                idx + 1,
                12,
            )
        })
        .collect();
    let page = |summary| ListPage {
        offset: 0,
        limit: 10,
        summary,
    };
    // Full baseline = the heaviest shape: include_symbols opt-in.
    let full = crate_edges_response(
        "/tmp/ws",
        None,
        role_edges(edges.clone()),
        page(false),
        true,
    )
    .expect("full");
    let summary = crate_edges_response("/tmp/ws", None, role_edges(edges), page(true), false)
        .expect("summary");
    let full_bytes = serde_json::to_string(&full).expect("serialize full").len();
    let summary_bytes = serde_json::to_string(&summary)
        .expect("serialize summary")
        .len();
    assert!(
        summary_bytes < 4_000,
        "summary crate_edges response too large: {summary_bytes} bytes"
    );
    assert!(
        summary_bytes * 4 < full_bytes,
        "summary {summary_bytes} bytes should be a small fraction of full {full_bytes} bytes"
    );
}

#[test]
fn crate_edges_equal_weights_order_by_name() {
    let mut edges = vec![
        synthetic_crate_edge("b_crate", "x_prod", 1, 0),
        synthetic_crate_edge("a_crate", "z_prod", 1, 0),
        synthetic_crate_edge("a_crate", "y_prod", 1, 0),
    ];
    edges.push(CrateEdge {
        consumer_crate: "a_crate".to_string(),
        producer_crate: "w_prod".to_string(),
        unique_symbols: 0,
        total_refs_via_imports: 1,
        total_refs_via_usages: 0,
        direct_cargo_dep: true,
        symbols: Vec::new(),
    });
    let response = crate_edges_response(
        "/tmp/ws",
        None,
        role_edges(edges),
        ListPage {
            offset: 0,
            limit: 10,
            summary: false,
        },
        false,
    )
    .expect("crate_edges response");
    let (_, rows) = edge_rows(&response);
    let pairs: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["consumer"]["qualified_name"]
                    .as_str()
                    .expect("consumer"),
                row["producer"]["qualified_name"]
                    .as_str()
                    .expect("producer"),
            )
        })
        .collect();
    // Equal weights fall back to (consumer, producer) name order.
    assert_eq!(
        pairs,
        vec![
            ("a_crate", "w_prod"),
            ("a_crate", "y_prod"),
            ("a_crate", "z_prod"),
            ("b_crate", "x_prod")
        ]
    );
}

/// The rows of a lib and of an integration test that share a crate name never look alike, and
/// the totals give the removed and unknown sites.
#[test]
fn crate_edges_rows_label_their_crates_and_roles() {
    let mut edges = role_edges(vec![
        synthetic_crate_edge("app", "shared", 3, 0),
        synthetic_crate_edge("app", "shared", 2, 0),
    ]);
    // The second edge: the integration test `app` (same name as the lib) with test sites,
    // plus one site of unknown role.
    edges.edges[1].consumer = role_crate("app", 7, CrateTargetKind::Test, CodeRole::Test);
    edges.edges[1].refs_by_role = [(CodeRole::Test, 1), (CodeRole::Unknown, 1)]
        .into_iter()
        .collect();
    edges.excluded_by_role.test = 5;
    edges.unknown_role_refs = 1;
    let response = crate_edges_response(
        "/tmp/ws",
        None,
        edges,
        ListPage {
            offset: 0,
            limit: 10,
            summary: false,
        },
        false,
    )
    .expect("crate_edges response");
    let (totals, rows) = edge_rows(&response);
    // Step 11 (output-7): the role-filter counts are in the `role_filter` diagnostic only
    // (`a_role_filter_diagnostic_is_the_one_place_of_the_role_counts`), not in the totals.
    assert!(totals.get("excluded_by_role").is_none(), "{totals:#}");
    assert!(totals.get("unknown_role_refs").is_none(), "{totals:#}");
    assert_eq!(rows[0]["consumer"]["target_kind"], serde_json::json!("lib"));
    assert!(rows[0].get("consumer_role").is_none(), "{rows:#?}");
    assert!(rows[0].get("consumer_package").is_none(), "{rows:#?}");
    assert!(rows[0].get("refs_by_role").is_none(), "{rows:#?}");
    assert!(rows[0].get("producer_target_kind").is_none(), "{rows:#?}");
    assert_eq!(
        rows[1]["consumer"]["qualified_name"],
        serde_json::json!("app")
    );
    assert_eq!(
        rows[1]["consumer"]["target_kind"],
        serde_json::json!("test")
    );
    assert_eq!(rows[1]["consumer_role"], serde_json::json!("test"));
    assert_eq!(rows[1]["consumer_package"], serde_json::json!("crates/app"));
    assert_eq!(rows[1]["unknown_refs"], serde_json::json!(1));
    assert_eq!(rows[1]["refs_by_role"]["test"], serde_json::json!(1));
}

#[test]
fn crate_edges_page_past_the_end_is_ok_not_empty() {
    let mut response = crate_edges_response(
        "/tmp/ws",
        None,
        role_edges(synthetic_crate_edges()),
        ListPage {
            offset: 10,
            limit: 2,
            summary: true,
        },
        false,
    )
    .expect("crate_edges response");
    finalize_response(&mut response, Instant::now());
    assert_eq!(response.list_meta.total_match_count, 6);
    assert_eq!(response.list_meta.returned_match_count, 0);
    assert_eq!(
        response.status,
        rmc_tools_common::wire_shape::StatusFacts::of_word("ok")
    );
}

/// Step 11 (output-7): the role-filter counts of an aggregate are in one place, the
/// `role_filter` diagnostic: the removed code by role, with its unit, the removed crate
/// targets, and the code of unknown role.
#[test]
fn a_role_filter_diagnostic_is_the_one_place_of_the_role_counts() {
    let mut response = crate_edges_response(
        "/tmp/ws",
        None,
        role_edges(vec![synthetic_crate_edge("app", "shared", 3, 0)]),
        ListPage {
            offset: 0,
            limit: 10,
            summary: false,
        },
        false,
    )
    .expect("crate_edges response");
    let mut excluded = ExcludedByRole::default();
    excluded.test = 5;
    let mut crates = ExcludedByRole::default();
    crates.test = 2;
    super::super::push_role_filter_diagnostic(
        &mut response,
        "structural_summary",
        RoleFilter::PRODUCTION,
        excluded,
        crates,
        Vec::new(),
        1,
        "reference sites",
    );
    let diagnostics = serde_json::to_value(&response.diagnostics).expect("diagnostics");
    let role_filter = &diagnostics[0];
    assert_eq!(role_filter["kind"], "role_filter", "{diagnostics:#}");
    assert_eq!(role_filter["unit"], "reference_sites");
    assert_eq!(role_filter["excluded_by_role"]["test"], 5);
    assert_eq!(role_filter["excluded_crates_by_role"]["test"], 2);
    assert_eq!(role_filter["unknown_role_items"], 1);
    let (totals, _) = edge_rows(&response);
    for copied in [
        "excluded_by_role",
        "excluded_crates_by_role",
        "unknown_role_refs",
    ] {
        assert!(totals.get(copied).is_none(), "{copied}: {totals:#}");
    }
}

/// output-9 step 8: an edge row lists at most `EDGE_SYMBOL_LIMIT` symbols, with the most
/// references first, and counts the rest. Each symbol gives its kind label (`Struct`, not
/// `Item.Struct`), and a symbol with no `use` binding says that it is reached through a path.
#[test]
fn crate_edges_symbols_have_a_limit_a_kind_label_and_a_binding_reason() {
    let mut edge = synthetic_crate_edge("consumer", "producer", 1, EDGE_SYMBOL_LIMIT + 5);
    edge.symbols[0].usage_count = 100;
    edge.symbols[1].target_kind = "Item.EnumVariant".to_string();
    let page = ListPage {
        offset: 0,
        limit: 10,
        summary: false,
    };
    // On-point slice 5: by default the variant is left out and counted.
    let response =
        crate_edges_response("/tmp/ws", None, role_edges(vec![edge.clone()]), page, true)
            .expect("crate_edges");
    let (_, rows) = edge_rows(&response);
    let symbols = rows[0]["symbols"].as_array().expect("symbols");
    assert_eq!(symbols.len(), EDGE_SYMBOL_LIMIT);
    assert_eq!(rows[0]["symbols_page"]["returned"], EDGE_SYMBOL_LIMIT);
    assert_eq!(rows[0]["symbols_page"]["total"], EDGE_SYMBOL_LIMIT + 5);
    assert_eq!(rows[0]["symbols_page"]["has_more"], true);
    assert_eq!(rows[0]["variants_left_out"], 1, "{:#}", rows[0]);
    assert!(
        symbols
            .iter()
            .all(|symbol| symbol["item_kind"] != "enum_variant"),
        "{symbols:#?}"
    );
    assert_eq!(
        symbols[0]["qualified_name"], "producer::anchor",
        "{symbols:#?}"
    );
    assert_eq!(symbols[0]["binding_kind"], "use");
    assert!(symbols[0].get("reached_by").is_none());
    // With `include_variants` the variant is a row, reached through a path.
    let with_variants = crate_edges_response_with_symbol_page(
        "/tmp/ws",
        None,
        role_edges(vec![edge]),
        page,
        true,
        EdgeSymbolPage::from_params(None, None, Some(true)),
    )
    .expect("crate_edges with variants");
    let (_, rows) = edge_rows(&with_variants);
    let symbols = rows[0]["symbols"].as_array().expect("symbols");
    assert_eq!(rows[0]["symbols_page"]["total"], EDGE_SYMBOL_LIMIT + 6);
    assert!(rows[0].get("variants_left_out").is_none(), "{:#}", rows[0]);
    let variant = symbols
        .iter()
        .find(|symbol| symbol["item_kind"] == "enum_variant")
        .expect("the variant row");
    assert!(variant.get("binding_kind").is_none(), "{variant:#}");
    assert_eq!(variant["reached_by"], "path");
    assert!(
        symbols
            .iter()
            .all(|symbol| symbol.get("target_kind").is_none()),
        "{symbols:#?}"
    );
}

#[test]
fn crate_edges_symbols_support_paging_and_unlimited_mode() {
    let total = EDGE_SYMBOL_LIMIT + 6;
    let mut edge = synthetic_crate_edge("consumer", "producer", 1, EDGE_SYMBOL_LIMIT + 5);
    edge.symbols[0].usage_count = 100;
    let page = ListPage {
        offset: 0,
        limit: 10,
        summary: false,
    };

    // Page 1 (default): first 20 symbols, truncated without offset field.
    let page1 = crate_edges_response_with_symbol_page(
        "/tmp/ws",
        None,
        role_edges(vec![edge.clone()]),
        page,
        true,
        EdgeSymbolPage::default(),
    )
    .expect("page 1");
    let (_, rows1) = edge_rows(&page1);
    let syms1 = rows1[0]["symbols"].as_array().expect("page 1 symbols");
    assert_eq!(syms1.len(), EDGE_SYMBOL_LIMIT);
    assert_eq!(rows1[0]["symbols_page"]["returned"], EDGE_SYMBOL_LIMIT);
    assert_eq!(rows1[0]["symbols_page"]["total"], total);
    assert_eq!(
        rows1[0]["symbols_page"]["order_by"], EDGE_SYMBOLS_ORDER_BY,
        "symbols_page must advertise refs_desc_then_qualified_name: {}",
        rows1[0]["symbols_page"]
    );
    assert!(rows1[0]["symbols_page"].get("offset").is_none());

    // Page 2 (offset=20, limit=20): remaining 6 symbols with offset=20.
    let page2 = crate_edges_response_with_symbol_page(
        "/tmp/ws",
        None,
        role_edges(vec![edge.clone()]),
        page,
        true,
        EdgeSymbolPage::from_params(Some(EDGE_SYMBOL_LIMIT), Some(EDGE_SYMBOL_LIMIT), None),
    )
    .expect("page 2");
    let (_, rows2) = edge_rows(&page2);
    let syms2 = rows2[0]["symbols"].as_array().expect("page 2 symbols");
    assert_eq!(syms2.len(), 6);
    assert_eq!(rows2[0]["symbols_page"]["returned"], 6);
    assert_eq!(rows2[0]["symbols_page"]["total"], total);
    assert_eq!(rows2[0]["symbols_page"]["offset"], EDGE_SYMBOL_LIMIT);
    assert_eq!(
        rows2[0]["symbols_page"]["order_by"], EDGE_SYMBOLS_ORDER_BY,
        "page 2 symbols_page must carry refs_desc_then_qualified_name: {}",
        rows2[0]["symbols_page"]
    );

    // Verify emitted order actually matches `(import_count + usage_count) desc, qualified_name asc`.
    let rank_key = |row: &serde_json::Value| {
        let refs =
            row["import_count"].as_u64().unwrap_or(0) + row["usage_count"].as_u64().unwrap_or(0);
        let qn = row["qualified_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        (std::cmp::Reverse(refs), qn)
    };
    let page_keys: Vec<_> = syms1.iter().chain(syms2.iter()).map(rank_key).collect();
    let mut expected_keys = page_keys.clone();
    expected_keys.sort();
    assert_eq!(
        page_keys, expected_keys,
        "symbols_page rows must match refs_desc_then_qualified_name across pages"
    );

    // Unlimited (symbol_limit=0): all 26 symbols in one call, no truncation block.
    let all = crate_edges_response_with_symbol_page(
        "/tmp/ws",
        None,
        role_edges(vec![edge]),
        page,
        true,
        EdgeSymbolPage::from_params(None, Some(0), None),
    )
    .expect("unlimited");
    let (_, rows_all) = edge_rows(&all);
    let syms_all = rows_all[0]["symbols"].as_array().expect("all symbols");
    assert_eq!(syms_all.len(), total);
    assert!(
        rows_all[0].get("symbols_page").is_none(),
        "symbol_limit=0 returns all symbols without truncation: {}",
        rows_all[0]
    );

    let names = |list: &[serde_json::Value]| -> Vec<String> {
        list.iter()
            .map(|row| row["qualified_name"].as_str().unwrap().to_string())
            .collect()
    };
    let mut combined = names(syms1);
    combined.extend(names(syms2));
    assert_eq!(combined, names(syms_all));
}

#[test]
fn crate_names_filters_incident_edges_and_refuses_conflicts_or_unknown() {
    use rmc_tools_test_support::role_fixture::RoleFixture;
    use serde_json::json;

    let fixture = RoleFixture::new("crate-names-edges");
    let dir = fixture.root().display().to_string();
    let readiness = fresh_snapshot_readiness(&fixture.snapshot);
    let page = ListPage {
        offset: 0,
        limit: 50,
        summary: false,
    };
    let run = |body: serde_json::Value| {
        let params: StructuralSummaryParams = serde_json::from_value(body).expect("params");
        structural_summary(&dir, &readiness, params, page)
    };
    let pairs = |resp: &DiscoverResponse| -> std::collections::BTreeSet<(String, String)> {
        edge_rows(resp)
            .1
            .into_iter()
            .map(|r| {
                (
                    r["consumer"]["qualified_name"].as_str().unwrap().to_owned(),
                    r["producer"]["qualified_name"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };

    let multi = pairs(
        &run(json!({"role":"crate_edges","crate_names":["it","shared"],"include_tests":true}))
            .expect("multi-crate"),
    );
    let mut union = pairs(
        &run(json!({"role":"crate_edges","scope":{"crate_name":"it"},"include_tests":true}))
            .expect("it"),
    );
    union.extend(pairs(
        &run(json!({"role":"crate_edges","scope":{"crate_name":"shared"},"include_tests":true}))
            .expect("shared"),
    ));
    assert_eq!(multi, union);
    assert!(!multi.contains(&("app".into(), "support".into())));

    for (body, kind) in [
        (
            json!({"role":"crate_metrics","crate_names":["app"]}),
            "option_not_applicable",
        ),
        (
            json!({"role":"crate_edges","crate_names":[]}),
            "invalid_value",
        ),
        (
            json!({"role":"crate_edges","crate_names":["shared"],"scope":{"crate_name":"app"}}),
            "conflicting_fields",
        ),
        (
            json!({"role":"crate_edges","crate_names":["shared"],"scope":{"module":"app::tests"}}),
            "conflicting_fields",
        ),
        (
            json!({"role":"crate_edges","crate_names":["app","no-such-crate"]}),
            "unknown_crate",
        ),
    ] {
        assert_eq!(run(body).unwrap_err().data.unwrap()["kind"], kind);
    }

    let col = run(json!({"role":"name_collisions","include_tests":true})).expect("collisions");
    let count = col.summary.unwrap().structural_aggregate.unwrap().rows["totals"]["crate_count"]
        .as_u64()
        .unwrap_or(0);
    assert!(count >= 3, "expected audited crate_count >= 3, got {count}");
}

fn publish_workspace(
    name: &str,
    crates: &[(&str, &str, &str)],
    extra: &[(&str, &str)],
) -> (
    rmc_graph_build::WorkspaceFixture,
    rmc_graph_store::OpenedSnapshot,
) {
    let members: Vec<_> = crates.iter().map(|(c, _, _)| format!("'{c}'")).collect();
    let mut files = vec![(
        "Cargo.toml".to_owned(),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = '2'\n",
            members.join(", ")
        ),
    )];
    for &(c, deps, src) in crates {
        let toml = format!("[package]\nname = '{c}'\nversion = '0.1.0'\nedition = '2021'\n{deps}");
        files.push((format!("{c}/Cargo.toml"), toml));
        files.push((format!("{c}/src/lib.rs"), src.to_owned()));
    }
    files.extend(extra.iter().map(|&(p, s)| (p.to_owned(), s.to_owned())));
    let refs: Vec<_> = files
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let fixture = rmc_graph_build::WorkspaceFixture::new(name, &refs).expect("fixture");
    let snap = fixture
        .publish(&fixture.declaration_graph().expect("declarations"))
        .expect("publish");
    (fixture, snap)
}

fn run_summary(
    fixture: &rmc_graph_build::WorkspaceFixture,
    snap: &rmc_graph_store::OpenedSnapshot,
    body: serde_json::Value,
) -> DiscoverResponse {
    let dir = fixture.root().display().to_string();
    let readiness = fresh_snapshot_readiness(snap);
    let params: StructuralSummaryParams = serde_json::from_value(body).expect("params");
    let page = ListPage {
        offset: 0,
        limit: 50,
        summary: false,
    };
    structural_summary(&dir, &readiness, params, page).expect("structural_summary")
}

#[test]
fn crate_edges_and_forbidden_dependencies_handle_zero_ref_manifest_deps() {
    use serde_json::json;

    let (fixture, snap) = publish_workspace(
        "crate-edges-manifest-zero",
        &[
            (
                "app",
                "[dependencies]\nunused_dep = { path = '../unused_dep' }\n\
                 used_dep = { path = '../used_dep' }\n\
                 explicit_dep = { path = '../explicit_dep' }\n\
                 [dev-dependencies]\ndev_dep = { path = '../dev_dep' }\n",
                "extern crate explicit_dep;\npub fn run() { used_dep::a(); used_dep::b(); }\n",
            ),
            ("unused_dep", "", "pub fn idle() {}\n"),
            ("used_dep", "", "pub fn a() {}\npub fn b() {}\n"),
            ("explicit_dep", "", "pub fn keep() {}\n"),
            ("dev_dep", "", "pub fn helper() {}\n"),
        ],
        &[("app/tests/it.rs", "#[test]\nfn it() {}\n")],
    );
    let run = |body| run_summary(&fixture, &snap, body);

    let prod = run(json!({"role":"crate_edges","include_symbols":true}));
    let (totals, rows) = edge_rows(&prod);
    assert_eq!(totals["edge_count"], 3, "{totals:#}");
    assert_eq!(totals["unique_symbols"], 3, "{totals:#}");
    assert_eq!(totals["refs_via_imports"], 1, "{totals:#}");
    assert_eq!(totals["refs_via_usages"], 2, "{totals:#}");
    let ordered_producers: Vec<_> = rows
        .iter()
        .map(|r| r["producer"]["qualified_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        ordered_producers,
        vec!["used_dep", "explicit_dep", "unused_dep"],
        "heavier edges must sort before 0-ref manifest edges: {rows:#?}"
    );
    let find_row = |consumer: &str, producer: &str| {
        rows.iter()
            .find(|r| {
                r["consumer"]["qualified_name"] == consumer
                    && r["producer"]["qualified_name"] == producer
            })
            .cloned()
    };
    let unused = find_row("app", "unused_dep").expect("unused_dep row");
    assert_eq!(unused["direct_cargo_dep"], true, "{unused:#}");
    assert_eq!(unused["unique_symbols"], 0, "{unused:#}");
    assert_eq!(unused["total_refs_via_imports"], 0, "{unused:#}");
    assert_eq!(unused["total_refs_via_usages"], 0, "{unused:#}");
    assert_eq!(unused["symbols"], json!([]), "{unused:#}");

    let used = find_row("app", "used_dep").expect("used_dep row");
    assert_eq!(used["direct_cargo_dep"], true, "{used:#}");
    assert_eq!(used["unique_symbols"], 2, "{used:#}");
    assert_eq!(used["total_refs_via_imports"], 0, "{used:#}");
    assert_eq!(used["total_refs_via_usages"], 2, "{used:#}");
    assert!(
        used["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["qualified_name"] != "used_dep"),
        "{used:#}"
    );

    let explicit = find_row("app", "explicit_dep").expect("explicit_dep row");
    assert_eq!(explicit["direct_cargo_dep"], true, "{explicit:#}");
    assert_eq!(explicit["unique_symbols"], 1, "{explicit:#}");
    assert_eq!(explicit["total_refs_via_imports"], 1, "{explicit:#}");
    assert_eq!(explicit["total_refs_via_usages"], 0, "{explicit:#}");
    assert_eq!(
        explicit["symbols"][0]["binding_kind"],
        "extern_crate_import"
    );

    assert!(find_row("app", "dev_dep").is_none(), "{rows:#?}");
    assert!(find_row("it", "unused_dep").is_none(), "{rows:#?}");

    // Forbidden dependencies catches manifest-only unused dep and respects include_tests.
    let v_rows = |body| {
        run(body)
            .summary
            .unwrap()
            .structural_aggregate
            .unwrap()
            .rows
    };
    let unused_v = v_rows(json!({
        "role": "forbidden_dependencies",
        "rules": [{"consumer": "app", "producer": "unused_dep"}]
    }));
    assert_eq!(unused_v["totals"]["violation_count"], 1, "{unused_v:#}");
    assert_eq!(
        unused_v["violations"][0]["unique_symbols"], 0,
        "{unused_v:#}"
    );
    assert_eq!(unused_v["violations"][0]["total_refs"], 0, "{unused_v:#}");
    assert!(unused_v["violations"][0].get("sample_symbol").is_none());

    assert_eq!(
        v_rows(json!({
            "role": "forbidden_dependencies",
            "rules": [{"consumer": "app", "producer": "dev_dep"}]
        }))["totals"]["violation_count"],
        0
    );
    assert_eq!(
        v_rows(json!({
            "role": "forbidden_dependencies",
            "include_tests": true,
            "rules": [{"consumer": "app", "producer": "dev_dep"}]
        }))["totals"]["violation_count"],
        1
    );
}

#[test]
fn crate_edges_reports_direct_cargo_dep_at_crate_and_module_scope() {
    use serde_json::json;

    let (fixture, snap) = publish_workspace(
        "crate-edges-direct-cargo-dep",
        &[
            (
                "app",
                "[dependencies]\nfacade = { path = '../facade' }\n\
                 unused_dep = { path = '../unused_dep' }\n\
                 [dev-dependencies]\ndev_dep = { path = '../dev_dep' }\n",
                "pub mod sub;\npub fn root_call() -> facade::LeafItem { facade::bridge() }\n",
            ),
            (
                "facade",
                "[dependencies]\nleaf = { path = '../leaf' }\n",
                "pub use leaf::LeafItem;\npub fn bridge() -> LeafItem { LeafItem }\n",
            ),
            ("leaf", "", "pub struct LeafItem;\n"),
            ("unused_dep", "", "pub fn idle() {}\n"),
            ("dev_dep", "", "pub fn helper() {}\n"),
        ],
        &[(
            "app/src/sub.rs",
            "pub fn sub_call() -> facade::LeafItem { facade::bridge() }\n\
             #[cfg(test)]\nmod t { #[test] fn uses_dev() { dev_dep::helper(); } }\n",
        )],
    );
    let collect = |body| {
        let mut out: Vec<_> = edge_rows(&run_summary(&fixture, &snap, body))
            .1
            .into_iter()
            .map(|r| {
                (
                    r["consumer"]["qualified_name"].as_str().unwrap().to_owned(),
                    r["producer"]["qualified_name"].as_str().unwrap().to_owned(),
                    r["direct_cargo_dep"].as_bool().expect("direct_cargo_dep"),
                    r["unique_symbols"].as_u64().unwrap() > 0,
                )
            })
            .collect();
        out.sort();
        out
    };
    let cases: &[(&str, serde_json::Value, &[(&str, &str, bool, bool)])] = &[
        (
            "workspace scope",
            json!({"role":"crate_edges"}),
            &[
                ("app", "facade", true, true),
                ("app", "leaf", false, true),
                ("app", "unused_dep", true, false),
                ("facade", "leaf", true, true),
            ],
        ),
        (
            "crate scope includes 0-ref direct dep",
            json!({"role":"crate_edges","scope":{"crate_name":"app"}}),
            &[
                ("app", "facade", true, true),
                ("app", "leaf", false, true),
                ("app", "unused_dep", true, false),
            ],
        ),
        (
            "root-module scope suppresses 0-ref manifest rows",
            json!({"role":"crate_edges","scope":{"module":"app"}}),
            &[("app", "facade", true, true), ("app", "leaf", false, true)],
        ),
        (
            "consumer submodule recovers direct_cargo_dep and hides unused/dev",
            json!({"role":"crate_edges","scope":{"module":"app::sub"}}),
            &[("app", "facade", true, true), ("app", "leaf", false, true)],
        ),
        (
            "consumer submodule with include_tests includes direct dev_dep",
            json!({"role":"crate_edges","include_tests":true,"scope":{"module":"app::sub"}}),
            &[
                ("app", "dev_dep", true, true),
                ("app", "facade", true, true),
                ("app", "leaf", false, true),
            ],
        ),
        (
            "producer module scope reports incoming direct vs transitive edges",
            json!({"role":"crate_edges","scope":{"module":"leaf"}}),
            &[("app", "leaf", false, true), ("facade", "leaf", true, true)],
        ),
    ];
    for (label, query, expected) in cases {
        let want: Vec<_> = expected
            .iter()
            .map(|&(c, p, d, s)| (c.to_owned(), p.to_owned(), d, s))
            .collect();
        assert_eq!(collect(query.clone()), want, "{label}");
    }
}
