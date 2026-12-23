use super::*;

#[test]
fn exposed_modes_deserialize() {
    let samples = [
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": { "mode": "workspace_overview", "params": {} }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": { "mode": "lookup", "params": { "name": "my_crate::Thing" } }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "by_content",
                "params": { "query": "target discovery", "kind": "hybrid" }
            }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "similar_to",
                "params": { "anchor": { "qualified_name": "my_crate::Thing" } }
            }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "cluster",
                "params": { "substrate": "items", "scope": { "crate_name": "my_crate" } }
            }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "by_signature",
                "params": { "scope": { "crate_name": "my_crate" }, "is_async": true }
            }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "by_attribute",
                "params": { "scope": { "crate_name": "my_crate" }, "pattern": "derive" }
            }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": { "mode": "structural", "params": { "role": "missing_docs" } }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "structural_summary",
                "params": { "role": "crate_metrics" }
            }
        }),
        serde_json::json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "list_contents",
                "params": { "target": { "qualified_name": "my_crate" } }
            }
        }),
    ];

    for sample in samples {
        serde_json::from_value::<DiscoverParams>(sample).expect("discover mode should deserialize");
    }
}

#[test]
fn discover_drops_legacy_semantic_lookup_provider() {
    let err = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "lookup",
            "params": { "name": "Thing", "provider": "semantic" }
        }
    }))
    .expect_err("lookup provider should not be part of 67-5 discover");
    assert!(err.to_string().contains("unknown field"));
}

#[test]
fn discover_drops_chunk_similarity_space() {
    let err = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "similar_to",
            "params": {
                "anchor": { "qualified_name": "my_crate::Thing" },
                "similarity_space": "chunk"
            }
        }
    }))
    .expect_err("chunk similarity space should not be part of 67-5 discover");
    assert!(err.to_string().contains("unknown field"));
}

#[test]
fn discover_rejects_legacy_readiness_and_population_modes() {
    for mode in [
        "chunk_vectors",
        "descriptions",
        "populate_item_embeddings",
        "by_description",
    ] {
        let result = serde_json::from_value::<DiscoverParams>(serde_json::json!({
            "directory": "/tmp/ws",
            "request": { "mode": mode, "params": {} }
        }));
        let err = match result {
            Ok(_) => panic!("{mode} should not be a discover mode"),
            Err(err) => err,
        };
        let message = err.to_string();
        assert!(message.contains("unknown variant"), "{message}");
        assert!(message.contains(mode), "{message}");
    }
}

#[test]
fn structural_summary_include_symbols_deserializes_and_defaults_off() {
    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "structural_summary",
            "params": { "role": "crate_edges", "include_symbols": true }
        }
    }))
    .expect("include_symbols should deserialize");
    let DiscoverRequest::StructuralSummary(summary) = params.request else {
        panic!("expected structural_summary request");
    };
    assert_eq!(summary.include_symbols, Some(true));

    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "structural_summary",
            "params": { "role": "dead_pub_report" }
        }
    }))
    .expect("structural_summary without include_symbols should deserialize");
    let DiscoverRequest::StructuralSummary(summary) = params.request else {
        panic!("expected structural_summary request");
    };
    assert_eq!(summary.include_symbols, None);
}

#[test]
fn cluster_cost_controls_deserialize() {
    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "cluster",
            "params": {
                "substrate": "functions",
                "estimate_only": true,
                "max_scan_items": 2000,
                "max_scored_pairs": 12000,
                "max_emitted_edges": 3000
            }
        }
    }))
    .expect("cluster cost-control params should deserialize");
    let DiscoverRequest::Cluster(cluster) = params.request else {
        panic!("expected cluster request");
    };
    assert_eq!(cluster.estimate_only, Some(true));
    assert_eq!(cluster.max_scan_items, Some(2000));
    assert_eq!(cluster.max_scored_pairs, Some(12000));
    assert_eq!(cluster.max_emitted_edges, Some(3000));
}

#[test]
fn cluster_cost_controls_default_to_none() {
    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": { "mode": "cluster", "params": { "substrate": "items" } }
    }))
    .expect("cluster params without cost controls should deserialize");
    let DiscoverRequest::Cluster(cluster) = params.request else {
        panic!("expected cluster request");
    };
    assert_eq!(cluster.estimate_only, None);
    assert_eq!(cluster.max_scan_items, None);
    assert_eq!(cluster.max_scored_pairs, None);
    assert_eq!(cluster.max_emitted_edges, None);
}

#[test]
fn structural_ra_work_controls_deserialize() {
    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "structural",
            "params": {
                "role": "unsafe",
                "estimate_only": true,
                "max_scan_items": 4000
            }
        }
    }))
    .expect("structural work controls should deserialize");
    let DiscoverRequest::Structural(structural) = params.request else {
        panic!("expected structural request");
    };
    assert_eq!(structural.estimate_only, Some(true));
    assert_eq!(structural.max_scan_items, Some(4000));
}

#[test]
fn similar_to_work_controls_are_distinct_from_output_limits() {
    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "limit": 10,
        "request": {
            "mode": "similar_to",
            "params": {
                "anchor": { "qualified_name": "my_crate::Thing" },
                "max_results": 25,
                "estimate_only": true,
                "max_scan_items": 5000
            }
        }
    }))
    .expect("similar_to work controls should deserialize");
    let DiscoverRequest::SimilarTo(similar) = params.request else {
        panic!("expected similar_to request");
    };
    assert_eq!(params.pagination.limit, Some(10));
    assert_eq!(similar.max_results, Some(25));
    assert_eq!(similar.estimate_only, Some(true));
    assert_eq!(similar.max_scan_items, Some(5000));
}

#[test]
fn by_content_exact_literal_and_normalized_filters_deserialize() {
    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "by_content",
            "params": {
                "query": "Result::<T, E>",
                "kind": "exact_literal",
                "scope": { "crate_name": "crate_a" },
                "filters": {
                    "path_contains": "src/",
                    "item_kinds": ["function", "method"],
                    "target_kinds": ["lib", "test"],
                    "test": false
                }
            }
        }
    }))
    .expect("exact literal filters should deserialize");
    let DiscoverRequest::ByContent(content) = params.request else {
        panic!("expected by_content request");
    };
    assert!(matches!(content.kind, ByContentKind::ExactLiteral));
    assert_eq!(
        content.scope.and_then(|scope| scope.crate_name).as_deref(),
        Some("crate_a")
    );
    assert_eq!(content.filters.path_contains.as_deref(), Some("src/"));
    assert_eq!(
        content.filters.item_kinds,
        vec!["function".to_string(), "method".to_string()]
    );
    assert_eq!(
        content.filters.target_kinds,
        vec![CrateTargetKind::Lib, CrateTargetKind::Test]
    );
    assert_eq!(content.filters.test, Some(false));
}

#[test]
fn structural_function_body_patterns_deserialize() {
    let params = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "structural",
            "params": {
                "role": "function_body_pattern",
                "patterns": ["unwrap", "panic_macros"],
                "skip_tests": false
            }
        }
    }))
    .expect("function_body_pattern patterns should deserialize");
    let DiscoverRequest::Structural(structural) = params.request else {
        panic!("expected structural request");
    };
    assert!(matches!(
        structural.role,
        StructuralRole::FunctionBodyPattern
    ));
    let patterns = structural.patterns.as_deref().expect("patterns");
    assert_eq!(
        patterns,
        &[
            FunctionBodyPattern::Unwrap,
            FunctionBodyPattern::PanicMacros
        ]
    );
    assert_eq!(structural.skip_tests, Some(false));
}

#[test]
fn structural_schema_describes_syntax_scan_roles_and_patterns() {
    let schema = serde_json::to_string(&schemars::schema_for!(DiscoverParams))
        .expect("discover schema should serialize");
    for needle in [
        "patterns",
        "function_body_pattern",
        "unsafe",
        "unbounded_channel",
        "Syntax-scan roles",
        "shared parser facade",
    ] {
        assert!(schema.contains(needle), "schema missing {needle}: {schema}");
    }
}

/// On-point slice 1 (proposal 7.4.9, defect `06 I-10`): `include_tests` and `skip_tests` on
/// `dead_pub` are documented. They keep or drop the findings in test code; the consumers are
/// chosen by `consumer_target_kinds` only.
#[test]
fn dead_pub_role_flags_say_that_consumer_target_kinds_chooses_the_consumers() {
    let schema = serde_json::to_value(schemars::schema_for!(StructuralParams))
        .expect("structural schema should serialize");
    for field in ["include_tests", "skip_tests"] {
        let text = schema["properties"][field]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("dead_pub"), "{field}: {text}");
        assert!(
            text.contains("consumer") && text.contains("never changes the consumers")
                || text.contains("consumer_target_kinds only"),
            "{field}: {text}"
        );
    }
    let consumers = schema["properties"]["consumer_target_kinds"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(consumers.contains("the only option"), "{consumers}");
}

/// On-point slice 5 (proposal 11, "every audit rule is written into the schema"; defects
/// `07 I-3`, `07 I-10`, `07 I-11`, `01 I-13`, `0a 03-9`, `0a 04-7`): the schema states the audit
/// rules, the crate-edge counts, the metrics, the text tokenizer, and that `max_cluster_size`
/// drops a cluster.
#[test]
fn the_schema_states_the_audit_rules_and_the_search_limits() {
    let structural =
        serde_json::to_value(schemars::schema_for!(StructuralParams)).expect("structural schema");
    let role = structural["properties"]["role"]["description"]
        .as_str()
        .unwrap_or_default();
    for rule in [
        "dead_pub =",
        "signature",
        "missing_docs =",
        "kinds_checked",
        "withheld_findings",
        "missing_required_derive =",
        "hand-written impl",
        "SAFETY comment",
        "`use` imports",
        "macro arguments",
    ] {
        assert!(role.contains(rule), "structural role: {rule}: {role}");
    }
    let summary = serde_json::to_value(schemars::schema_for!(StructuralSummaryParams))
        .expect("structural_summary schema");
    let role = summary["properties"]["role"]["description"]
        .as_str()
        .unwrap_or_default();
    for rule in [
        "crate_edges =",
        "re-export counts for the crate that defines the item",
        "by namespace",
        "centrality = afferent + efferent",
        "abstractness = (traits + pub type aliases) / items",
        "module_shadow",
        "only where that crate is a dependency",
    ] {
        assert!(
            role.contains(rule),
            "structural_summary role: {rule}: {role}"
        );
    }
    let discover =
        serde_json::to_string(&schemars::schema_for!(DiscoverParams)).expect("discover schema");
    for limit in [
        "`TranscriptRecord` does not match `transcript record`",
        "Drop (not split) every cluster",
        "`method` has a `self` receiver and `assoc_function` has none",
        "include_variants",
    ] {
        assert!(discover.contains(limit), "discover schema: {limit}");
    }
}

/// On-point slice 1 (proposal 7.4.5, defect `01 I-2`): `profile` is a closed, lower-case set.
#[test]
fn workspace_overview_profile_is_a_closed_set() {
    for (profile, accepted) in [
        ("landing", true),
        ("all", true),
        ("All", false),
        ("ALL", false),
        ("bogus", false),
    ] {
        let parsed = serde_json::from_value::<DiscoverParams>(serde_json::json!({
            "workspace": "/tmp/ws",
            "request": { "mode": "workspace_overview", "params": { "profile": profile } }
        }));
        assert_eq!(parsed.is_ok(), accepted, "{profile}: {parsed:?}");
    }
}

#[test]
fn slice2_discover_params_deserialize_and_appear_in_schema() {
    let summary = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "structural_summary",
            "params": {
                "role": "forbidden_dependencies",
                "rules": [{
                    "consumer": "domain*",
                    "producer": "infra*",
                    "consumer_kinds": ["lib"],
                    "except": "domain_test",
                    "severity": "error",
                    "message": "domain must not depend on infra"
                }]
            }
        }
    }))
    .expect("forbidden_dependencies deserializes");
    let DiscoverRequest::StructuralSummary(summary) = summary.request else {
        panic!("expected structural_summary");
    };
    assert_eq!(summary.role, StructuralAggregateRole::ForbiddenDependencies);
    assert_eq!(summary.rules.as_ref().map(Vec::len), Some(1));

    let channel = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "structural",
            "params": { "role": "unbounded_channel", "include_bounded": true }
        }
    }))
    .expect("include_bounded deserializes");
    let DiscoverRequest::Structural(channel) = channel.request else {
        panic!("expected structural");
    };
    assert_eq!(channel.include_bounded, Some(true));

    let derive = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "structural",
            "params": { "role": "missing_required_derive", "pub_only": false }
        }
    }))
    .expect("pub_only deserializes");
    let DiscoverRequest::Structural(derive) = derive.request else {
        panic!("expected structural");
    };
    assert_eq!(derive.pub_only, Some(false));

    let sig = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "by_signature",
            "params": {
                "scope": { "crate_name": "app", "module": "app::sub" },
                "include_tests": true,
                "include_examples": false
            }
        }
    }))
    .expect("by_signature role flags deserialize");
    let DiscoverRequest::BySignature(sig) = sig.request else {
        panic!("expected by_signature");
    };
    assert_eq!(sig.include_tests, Some(true));
    assert_eq!(sig.include_examples, Some(false));

    let list = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "directory": "/tmp/ws",
        "request": {
            "mode": "list_contents",
            "params": {
                "target": { "qualified_name": "app" },
                "include_tests": true,
                "include_examples": true
            }
        }
    }))
    .expect("list_contents role flags deserialize");
    let DiscoverRequest::ListContents(list) = list.request else {
        panic!("expected list_contents");
    };
    assert_eq!(list.include_tests, Some(true));
    assert_eq!(list.include_examples, Some(true));

    let schema = serde_json::to_string(&schemars::schema_for!(DiscoverParams))
        .expect("discover schema serializes");
    for needle in [
        "forbidden_dependencies",
        "include_bounded",
        "pub_only",
        "\"rules\"",
    ] {
        assert!(schema.contains(needle), "discover schema missing {needle}");
    }
}

#[test]
fn discover_rejects_retired_delete_cascade_mode() {
    let err = serde_json::from_value::<DiscoverParams>(serde_json::json!({
        "workspace": "/tmp/ws",
        "request": {
            "mode": "delete_cascade",
            "params": { "target": { "kind": "qualified", "path": "my_crate::leaf" } }
        }
    }))
    .expect_err("delete_cascade moved from discover to simulate in Slice 7a");
    assert!(
        err.to_string().contains("unknown variant `delete_cascade`"),
        "{err}"
    );
    let schema_value =
        serde_json::to_value(schemars::schema_for!(DiscoverParams)).expect("discover schema value");
    let schema = serde_json::to_string(&schema_value).expect("discover schema should serialize");
    assert!(!schema.contains("delete_cascade"), "{schema}");
    assert!(
        schema_value["properties"].get("workspace").is_some(),
        "discover schema must advertise top-level workspace: {schema}"
    );
    assert!(
        !schema.contains("\"directory\""),
        "discover schema must not advertise legacy directory property: {schema}"
    );
}

#[test]
fn issue_10_cluster_and_by_signature_enums_deserialize_and_reject_unknown() {
    use serde_json::json;
    let parse = |request: serde_json::Value| {
        let args = json!({ "workspace": "/tmp/ws", "request": request });
        crate::guidance_params::parse_discover_params_v2(args.as_object().cloned().expect("object"))
    };
    for (params, want_purpose, want_mode) in [
        (
            json!({ "substrate": "items", "purpose": "duplicate_pairs", "output_mode": "clusters" }),
            Some(ClusterPurpose::DuplicatePairs),
            Some(ClusterOutputMode::Clusters),
        ),
        (
            json!({ "substrate": "items", "purpose": "families", "output_mode": "pairs" }),
            Some(ClusterPurpose::Families),
            Some(ClusterOutputMode::Pairs),
        ),
        (
            json!({ "substrate": "items", "purpose": null, "output_mode": null }),
            None,
            None,
        ),
    ] {
        let parsed = parse(json!({ "mode": "cluster", "params": params })).expect("valid cluster");
        let DiscoverRequest::Cluster(cluster) = parsed.request else {
            panic!("expected cluster");
        };
        assert_eq!(
            (cluster.purpose, cluster.output_mode),
            (want_purpose, want_mode)
        );
    }
    for (raw, want) in [
        (json!("none"), Some(BySignatureSelfKind::None)),
        (json!("owned"), Some(BySignatureSelfKind::Owned)),
        (json!("ref"), Some(BySignatureSelfKind::Ref)),
        (json!("ref_mut"), Some(BySignatureSelfKind::RefMut)),
        (serde_json::Value::Null, None),
    ] {
        let parsed = parse(json!({
            "mode": "by_signature",
            "params": { "scope": { "crate_name": "app" }, "self_kind": raw }
        }))
        .expect("valid self_kind");
        let DiscoverRequest::BySignature(sig) = parsed.request else {
            panic!("expected by_signature");
        };
        assert_eq!(sig.self_kind, want);
    }
    for (req, field, accepted) in [
        (
            json!({ "mode": "cluster", "params": { "substrate": "items", "purpose": "foo" } }),
            "request.params.purpose",
            json!(["duplicate_pairs", "families"]),
        ),
        (
            json!({ "mode": "cluster", "params": { "substrate": "items", "output_mode": "rows" } }),
            "request.params.output_mode",
            json!(["clusters", "pairs"]),
        ),
        (
            json!({ "mode": "by_signature", "params": { "scope": { "crate_name": "app" }, "self_kind": "mut" } }),
            "request.params.self_kind",
            json!(["none", "owned", "ref", "ref_mut"]),
        ),
    ] {
        let data = parse(req).expect_err("invalid enum").data.expect("data");
        assert_eq!(data["kind"], "unknown_value", "{data:#}");
        assert_eq!(data["field"], field, "{data:#}");
        assert_eq!(data["accepted"], accepted, "{data:#}");
    }
}

#[test]
fn gap_02_function_body_pattern_enum_deserializes_all_and_rejects_invalid() {
    use serde_json::json;
    let parse = |params: serde_json::Value| {
        let args = json!({
            "workspace": "/tmp/ws",
            "request": { "mode": "structural", "params": params }
        });
        crate::guidance_params::parse_discover_params_v2(args.as_object().cloned().expect("object"))
    };
    let expected: Vec<&str> = FunctionBodyPattern::ALL
        .iter()
        .map(FunctionBodyPattern::as_str)
        .collect();
    for (params, want) in [
        (
            json!({ "role": "function_body_pattern", "patterns": expected }),
            Some(FunctionBodyPattern::ALL.to_vec()),
        ),
        (
            json!({ "role": "function_body_pattern", "patterns": [] }),
            Some(vec![]),
        ),
        (
            json!({ "role": "function_body_pattern", "patterns": null }),
            None,
        ),
        (json!({ "role": "function_body_pattern" }), None),
    ] {
        let parsed = parse(params).expect("valid patterns deserialize");
        let DiscoverRequest::Structural(structural) = parsed.request else {
            panic!("expected structural");
        };
        assert_eq!(structural.patterns, want);
    }

    for (bad_list, field, value) in [
        (
            json!(["unwrap()"]),
            "request.params.patterns[0]",
            "unwrap()",
        ),
        (
            json!(["unwrap", "bogus"]),
            "request.params.patterns[1]",
            "bogus",
        ),
        (json!(["UNWRAP"]), "request.params.patterns[0]", "UNWRAP"),
    ] {
        let err = parse(json!({ "role": "function_body_pattern", "patterns": bad_list }))
            .expect_err("invalid pattern must fail at parse time");
        let data = err.data.expect("error data");
        assert_eq!(data["kind"], "unknown_value", "{data:#}");
        assert_eq!(data["field"], field, "{data:#}");
        assert_eq!(data["value"], value, "{data:#}");
        assert_eq!(data["accepted"], json!(expected), "{data:#}");
    }
}

#[test]
fn rejects_misplaced_limit_and_summary_inside_request() {
    use serde_json::{from_value, json};
    let err = from_value::<DiscoverParams>(json!({
        "workspace": "/abs/ws",
        "request": {
            "mode": "by_content",
            "params": { "query": "session", "kind": "text" },
            "limit": 15,
            "summary": true
        }
    }))
    .expect_err("misplaced limit/summary inside request must be rejected");
    assert!(err.to_string().contains(r#"expected "mode" or "params""#));

    let attr: ByAttributeParams = from_value(json!({
        "pattern": "test",
        "scope": { "crate_name": "app" },
        "include_doc_matches": true
    }))
    .expect("include_doc_matches");
    let edges: StructuralSummaryParams = from_value(json!({
        "role": "crate_edges",
        "crate_names": ["core", "cli"]
    }))
    .expect("crate_names");
    assert_eq!(attr.include_doc_matches, Some(true));
    assert_eq!(edges.crate_names, Some(vec!["core".into(), "cli".into()]));

    let schema = serde_json::to_string(&schemars::schema_for!(DiscoverParams)).unwrap();
    assert!(schema.contains("excluded by default") && schema.contains("include_doc_matches"));
    assert!(schema.contains("consumer ∈ S || producer ∈ S"));
}

#[test]
fn v6_slice_3_list_contents_format_and_max_bytes_deserialize_and_reject_invalid() {
    use serde_json::json;
    let parse = |params: serde_json::Value| {
        let args = json!({
            "workspace": "/tmp/ws",
            "request": { "mode": "list_contents", "params": params }
        });
        crate::guidance_params::parse_discover_params_v2(args.as_object().cloned().expect("object"))
    };
    for (raw_fmt, want_fmt, max_bytes) in [
        (json!("rows"), Some(ListContentsFormat::Rows), None),
        (
            json!("outline"),
            Some(ListContentsFormat::Outline),
            Some(16_384),
        ),
        (serde_json::Value::Null, None, None),
    ] {
        let mut p = json!({ "target": { "qualified_name": "app" }, "format": raw_fmt });
        if let Some(mb) = max_bytes {
            p["max_bytes"] = json!(mb);
        }
        let parsed = parse(p).expect("valid list_contents");
        let DiscoverRequest::ListContents(lc) = parsed.request else {
            panic!("expected list_contents");
        };
        assert_eq!((lc.format, lc.max_bytes), (want_fmt, max_bytes));
    }

    let err = parse(json!({ "target": { "qualified_name": "app" }, "format": "mermaid" }))
        .expect_err("invalid format must fail closed");
    let data = err.data.expect("error data");
    assert_eq!(data["kind"], "unknown_value", "{data:#}");
    assert_eq!(data["field"], "request.params.format", "{data:#}");
    assert_eq!(data["accepted"], json!(["rows", "outline"]), "{data:#}");
}
