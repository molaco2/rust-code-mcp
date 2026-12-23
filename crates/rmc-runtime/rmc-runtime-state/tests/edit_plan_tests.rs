use super::*;
use rmc_edit_driver::GateRefusal;

fn sample_diff_summary() -> DiffSummary {
    DiffSummary {
        files_touched: vec!["src/a.rs".to_string()],
        source_edit_count: 1,
        file_op_count: 0,
        cascade: "body_only".to_string(),
        introduces_unsafe: false,
    }
}

fn sample_reviewable_diff() -> ReviewableDiff {
    ReviewableDiff {
        hunks: Vec::new(),
        cursor: 0,
        next_cursor: None,
        omitted_hunk_count: 0,
        total_hunk_count: 0,
        hunk_limit: 20,
    }
}

fn sample_quality_report() -> QualityDeltaReport {
    QualityDeltaReport {
        cascade: "body_only".to_string(),
        files_touched: 1,
        introduces_unsafe: false,
        visibility_delta_count: 0,
        complexity_delta_count: 0,
        call_edge_delta_count: 0,
    }
}

#[test]
fn simulate_original_hashes_are_exactly_the_token_base_hashes() {
    let hashes = BTreeMap::from([("src/lib.rs".to_string(), "ab".repeat(32))]);
    let simulated = SimulatedEdit {
        effects: Effects::empty(),
        original_content_hashes: hashes.clone(),
        gate: GateVerdict::Pass,
        diff_summary: sample_diff_summary(),
        diff: sample_reviewable_diff(),
        token: PlanToken {
            graph_id: "g".into(),
            base_hashes: hashes,
            plan_hash: "p".into(),
            proof_digest: None,
        },
        quality: sample_quality_report(),
    };
    assert_eq!(
        simulated.original_content_hashes,
        simulated.token.base_hashes
    );
}

fn refusal(code: &'static str, origin: &'static str, boundary: Option<&str>) -> GateRefusal {
    GateRefusal {
        code,
        message: format!("{code} explanation"),
        origin,
        boundary: boundary.map(str::to_string),
    }
}

fn allowlist_entry(
    origin: Option<&str>,
    boundary: Option<&str>,
    prefix: bool,
) -> rmc_config::config::BoundaryAllowlistEntry {
    rmc_config::config::BoundaryAllowlistEntry {
        origin: origin.map(str::to_string),
        boundary: boundary.map(str::to_string),
        prefix,
    }
}

#[test]
fn annotate_with_allowlist_marks_only_the_matching_reason() {
    let mut verdict = GateVerdict::refused(&[
        refusal(
            "visibility_widened",
            "visibility",
            Some("crate::a::legacy::item"),
        ),
        refusal("complexity_regression", "complexity", Some("deadbeefcafe")),
    ]);
    let allowlist = BoundaryAllowlist {
        entries: vec![allowlist_entry(
            Some("visibility"),
            Some("crate::a::legacy"),
            true,
        )],
    };

    annotate_with_allowlist(&mut verdict, &allowlist);

    let GateVerdict::Refused { reasons } = &verdict else {
        panic!("annotation must not change the Refused verdict");
    };
    let hit = reasons[0]
        .allowlist_hit
        .as_ref()
        .expect("visibility finding is allowlisted");
    assert_eq!(hit.entry_index, 0);
    assert_eq!(hit.match_kind, GateBoundaryMatch::Prefix);
    assert_eq!(hit.origin.as_deref(), Some("visibility"));
    assert!(reasons[1].allowlist_hit.is_none());
}

#[test]
fn annotate_with_allowlist_is_a_noop_on_pass_and_on_empty_allowlist() {
    let mut pass = GateVerdict::Pass;
    annotate_with_allowlist(
        &mut pass,
        &BoundaryAllowlist {
            entries: vec![allowlist_entry(Some("visibility"), None, false)],
        },
    );
    assert_eq!(pass, GateVerdict::Pass);

    let mut verdict = GateVerdict::refused(&[refusal("unsafe_introduced", "unsafe", None)]);
    annotate_with_allowlist(&mut verdict, &BoundaryAllowlist::default());
    let GateVerdict::Refused { reasons } = &verdict else {
        panic!("still refused");
    };
    assert!(reasons[0].allowlist_hit.is_none());
}

#[test]
fn allowlisted_and_non_allowlisted_reasons_differ_on_the_wire() {
    let mut verdict = GateVerdict::refused(&[
        refusal(
            "visibility_widened",
            "visibility",
            Some("crate::legacy::item"),
        ),
        refusal("complexity_regression", "complexity", Some("abc123")),
    ]);
    annotate_with_allowlist(
        &mut verdict,
        &BoundaryAllowlist {
            entries: vec![allowlist_entry(
                Some("visibility"),
                Some("crate::legacy::item"),
                false,
            )],
        },
    );

    let json = serde_json::to_value(&verdict).unwrap();
    let reasons = json["reasons"].as_array().expect("reasons array");
    assert_eq!(reasons[0]["origin"], "visibility");
    assert_eq!(reasons[0]["boundary"], "crate::legacy::item");
    assert_eq!(reasons[0]["allowlist_hit"]["entry_index"], 0);
    assert_eq!(reasons[0]["allowlist_hit"]["match_kind"], "exact");
    assert!(reasons[1].get("allowlist_hit").is_none());
}

fn applied_fixture() -> ActEdit {
    ActEdit::Applied {
        applied: true,
        warnings: Vec::new(),
        edit_seq: Some(1),
        recovered_prior_transaction: false,
        freshness: FreshnessReport::all_not_needed(),
        quality: sample_quality_report(),
        refresh_setup: None,
    }
}

#[test]
fn act_edit_freshness_and_result_dtos_serialize_cleanly() {
    let mut act = applied_fixture();
    act.set_freshness(FreshnessReport {
        graph: DomainFreshness::refreshed(),
        search: DomainFreshness::not_needed(),
    });
    let json = serde_json::to_value(&act).unwrap();
    assert_eq!(json["status"], "applied");
    assert_eq!(json["freshness"]["graph"]["succeeded"], true);
    assert_eq!(json["freshness"]["search"]["needed"], false);
    assert!(json.get("policy").is_none());

    let checked = CheckedEdit {
        gate: GateVerdict::Pass,
        diff_summary: sample_diff_summary(),
        diff: sample_reviewable_diff(),
        quality: sample_quality_report(),
    };
    let cj = serde_json::to_value(&checked).unwrap();
    assert_eq!(cj["quality"]["files_touched"], 1);
    assert!(cj.get("policy").is_none());

    let mut refused = ActEdit::Refused {
        reason: "stale".into(),
    };
    refused.set_freshness(FreshnessReport::all_not_needed());
    let rj = serde_json::to_value(&refused).unwrap();
    assert_eq!(rj["status"], "refused");
    assert!(rj.get("quality").is_none());
    assert!(rj.get("policy").is_none());
}
