// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::*;

#[test]
fn cost_diagnostics_serialize_with_kind_tags() {
    let estimate = DiscoverDiagnostic::CostEstimate {
        substrate: "function",
        seed_count: 1199,
        candidate_pair_count: 718_201,
        scored_pair_cap: DEFAULT_MAX_SCORED_PAIRS,
        would_truncate: false,
        message: "estimate".to_string(),
    };
    let json = serde_json::to_value(&estimate).unwrap();
    assert_eq!(json["kind"], "cost_estimate");
    assert_eq!(json["would_truncate"], false);
    assert_eq!(json["seed_count"], 1199);

    let warning = DiscoverDiagnostic::CostWarning {
        reason: "scored_pair_cap_reached",
        substrate: None,
        seed_count: None,
        candidate_pair_count: 4_215_156,
        scored_pair_count: Some(1_000_000),
        scored_pair_cap: DEFAULT_MAX_SCORED_PAIRS,
        cap: None,
        actions: Vec::new(),
        message: "capped".to_string(),
    };
    let json = serde_json::to_value(&warning).unwrap();
    assert_eq!(json["kind"], "cost_warning");
    assert_eq!(json["reason"], "scored_pair_cap_reached");
    assert_eq!(json["scored_pair_count"], 1_000_000);
    // Skipped Option fields are omitted.
    assert!(json.get("substrate").is_none());
    assert!(json.get("seed_count").is_none());
}

#[test]
fn external_dirty_diagnostic_serializes_with_kind_tag_and_capped_files() {
    // PR-17: the advisory out-of-band diagnostic serializes under the `external_dirty` kind tag,
    // carrying its capped file sample + the shared remediation sentence.
    let diag = DiscoverDiagnostic::ExternalDirty {
        changed_files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
        changed_files_total_count: 2,
        changed_files_cap: 20,
        changed_files_page: None,
        remediation: "2 files were edited directly on disk (outside the edit surface)..."
            .to_string(),
    };
    let json = serde_json::to_value(&diag).unwrap();
    assert_eq!(json["kind"], "external_dirty");
    assert_eq!(
        json["changed_files"],
        serde_json::json!(["src/a.rs", "src/b.rs"])
    );
    assert_eq!(json["changed_files_total_count"], 2);
    assert_eq!(json["changed_files_cap"], 20);
    assert!(json.get("changed_files_page").is_none(), "{json}");
    assert!(json["remediation"].is_string());
}

/// Noise rules for one candidate: a `match` with no score information, a `display_name` that is
/// the last name segment, a `target` that is only the candidate's name, and a `details.target_kind`
/// that repeats the candidate's are not sent. Scores keep 4 decimals.
#[test]
fn candidate_serialization_drops_repeated_and_uninformative_fields() {
    let mut structural = candidate_from_finding(
        "crate_a::module::Widget".to_string(),
        None,
        None,
        MatchSource::Structural,
        1,
        Some(serde_json::json!({"target_kind": "lib", "centrality": 3})),
    );
    structural.target_kind = Some(crate::params::CrateTargetKind::Lib);
    structural.drop_repeated_names();
    let json = serde_json::to_value(&structural).unwrap();
    assert!(json.get("match").is_none(), "{json:#}");
    assert!(json.get("display_name").is_none(), "{json:#}");
    assert!(json.get("target").is_none(), "{json:#}");
    assert_eq!(json["qualified_name"], "crate_a::module::Widget");
    assert_eq!(json["details"], serde_json::json!({"centrality": 3}));
    assert_eq!(json["target_kind"], "lib");

    // A located finding: its file/span target only repeats the row's `file` and `span`, so it
    // is not sent (the row's site is the target). A display name that differs stays.
    let mut located = candidate_from_finding(
        "crate_a::Widget".to_string(),
        Some("src/lib.rs".to_string()),
        Some((4, 20)),
        MatchSource::Structural,
        2,
        None,
    );
    located.display_name = Some("widget literal".to_string());
    located.drop_repeated_names();
    let json = serde_json::to_value(&located).unwrap();
    assert!(json.get("target").is_none(), "{json:#}");
    assert_eq!(json["file"], "src/lib.rs");
    assert_eq!(json["byte_start"], 4);
    assert_eq!(json["byte_end"], 20);
    assert!(json.get("span").is_none(), "{json:#}");
    assert_eq!(json["display_name"], "widget literal");

    // A name target on a row with a site (a syntax finding resolved to its owner) stays: the
    // rule that rebuilds an absent target would give the site, not the name.
    let mut owned = located.clone();
    owned.target = DiscoverTarget {
        qualified_name: Some("crate_a::Widget".to_string()),
        file: None,
        byte_start: None,
        byte_end: None,
    };
    owned.drop_repeated_names();
    let json = serde_json::to_value(&owned).unwrap();
    assert_eq!(
        json["target"],
        serde_json::json!({"qualified_name": "crate_a::Widget"})
    );

    // A site target that differs from the row's span stays.
    let mut inner = located.clone();
    inner.target = DiscoverTarget {
        qualified_name: None,
        file: Some("src/lib.rs".to_string()),
        byte_start: Some(6),
        byte_end: Some(10),
    };
    inner.drop_repeated_names();
    let json = serde_json::to_value(&inner).unwrap();
    assert_eq!(json["target"]["byte_start"], 6, "{json:#}");

    // A real score keeps its match block, rounded to 4 decimals.
    let mut scored = located.clone();
    scored.match_info = DiscoverMatch {
        source: MatchSource::VectorItem,
        score: Some(0.936_712_3),
        raw_score: None,
        strength: None,
        rank: 1,
        fused_from: Vec::new(),
        score_kind: ScoreKind::Similarity,
        source_shown: false,
    };
    let json = serde_json::to_value(&scored).unwrap();
    assert_eq!(json["match"]["score"], serde_json::json!(0.9367));
    assert!(json["match"].get("strength").is_none(), "{json:#}");
    // kNN fix 5.4: `match.strength` serializes in snake_case alongside the raw score when set.
    for (strength, expected) in [
        (MatchStrength::Strong, "strong"),
        (MatchStrength::Related, "related"),
        (MatchStrength::Weak, "weak"),
    ] {
        scored.match_info.strength = Some(strength);
        let with_strength = serde_json::to_value(&scored).unwrap();
        assert_eq!(with_strength["match"]["score"], serde_json::json!(0.9367));
        assert_eq!(
            with_strength["match"]["strength"], expected,
            "{with_strength:#}"
        );
    }
    scored.match_info.strength = None;
    // On-point slice 6b: `rank`, `score_kind` and a `source` that every row shares are not sent.
    assert!(json["match"].get("score_kind").is_none(), "{json:#}");
    assert!(json["match"].get("rank").is_none(), "{json:#}");
    assert!(json["match"].get("source").is_none(), "{json:#}");
    scored.match_info.source_shown = true;
    let json = serde_json::to_value(&scored).unwrap();
    assert_eq!(json["match"]["source"], "vector_item", "{json:#}");
    scored.match_info.source_shown = false;
    // A boolean match whose score is 1.0 carries no information.
    scored.match_info.score_kind = ScoreKind::Boolean;
    scored.match_info.score = Some(1.0);
    assert!(scored.match_info.is_uninformative());
    scored.match_info.fused_from = vec![MatchSource::Bm25];
    assert!(!scored.match_info.is_uninformative());
}

#[test]
fn crate_metric_ratios_serialize_with_two_decimals() {
    let metric = rmc_graph_query::model::CrateMetric {
        crate_id: rmc_graph_model::NodeId::from_raw_bytes([9; 32]),
        crate_name: "core".to_string(),
        efferent: 2,
        afferent: 1,
        instability: 2.0 / 3.0,
        abstractness: 0.017_937_219_730_941_704,
        item_count: 4,
    };
    let row = serde_json::to_value(crate_metric_row(
        &metric,
        crate::params::CrateTargetKind::Lib,
    ))
    .unwrap();
    // Native envelope-v2: crate metric row names its crate via `qualified_name`, then `metrics`.
    assert_eq!(row["qualified_name"], serde_json::json!("core"));
    assert_eq!(row["metrics"]["instability"], serde_json::json!(0.67));
    assert_eq!(row["metrics"]["abstractness"], serde_json::json!(0.02));
    // The value the code reads is not rounded.
    assert_eq!(metric.instability, 2.0 / 3.0);
    assert_eq!(round_score(0.97), 0.97);
    assert_eq!(round_ratio(0.005), 0.01);
}

/// A rows-only mode (`structural_summary` crate_edges / crate_metrics) with no candidates
/// sends no `candidates` key; any other response keeps its list, also when it is empty.
#[test]
fn rows_only_response_sends_no_candidates_key() {
    let page = crate::response::ListPage {
        offset: 0,
        limit: 10,
        summary: true,
    };
    let mut rows_only =
        crate::discover::response::empty_response("structural_summary", "/w".to_string(), page);
    rows_only.rows_only = true;
    crate::discover::response::finalize_response(&mut rows_only, std::time::Instant::now());
    let json = serde_json::to_value(&rows_only).unwrap();
    assert!(json.get("candidates").is_none(), "{json:#}");
    assert!(json.get("request_kind").is_none(), "{json:#}");
    assert_eq!(json["page"]["list"], "rows", "{json:#}");

    let listed = crate::discover::response::empty_response("lookup", "/w".to_string(), page);
    let json = serde_json::to_value(&listed).unwrap();
    assert_eq!(json["candidates"], serde_json::json!([]), "{json:#}");
}
