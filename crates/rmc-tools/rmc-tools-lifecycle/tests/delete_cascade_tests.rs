use super::*;
use crate::edit::simulate_edit_with_session;
use crate::edit_params::{EditOp, SimulateEditParams};
use rmc_graph_model::{ItemKind, NodeId};
use std::collections::BTreeMap;

fn text(result: &CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .expect("primary text content")
}

fn cascade_id(seed: u8) -> NodeId {
    NodeId::from_raw_bytes([seed; 32])
}

fn cascade_site(
    file: &str,
    start: u32,
    reason: rmc_edit_driver::CascadeReason,
) -> rmc_edit_driver::CascadeSite {
    rmc_edit_driver::CascadeSite {
        file: file.into(),
        start,
        end: start + 4,
        reason,
    }
}

fn cascade_node(
    seed: u8,
    name: &str,
    start: u32,
    sites: Vec<rmc_edit_driver::CascadeSite>,
) -> rmc_edit_driver::CascadeNode {
    rmc_edit_driver::CascadeNode {
        node: cascade_id(seed),
        qualified_name: name.into(),
        item_kind: ItemKind::Function,
        file: "src/lib.rs".into(),
        start,
        end: start + 20,
        sites,
    }
}

fn cascade_proposal(
    boundaries: Vec<rmc_edit_driver::CascadeBoundary>,
) -> rmc_edit_driver::DeleteCascadeProposal {
    let executable = boundaries.is_empty();
    rmc_edit_driver::DeleteCascadeProposal {
        root: cascade_id(1),
        selected: vec![
            cascade_node(
                1,
                "k::leaf",
                0,
                vec![cascade_site(
                    "src/lib.rs",
                    0,
                    rmc_edit_driver::CascadeReason::Root,
                )],
            ),
            cascade_node(
                2,
                "k::mid",
                30,
                vec![
                    cascade_site(
                        "src/lib.rs",
                        40,
                        rmc_edit_driver::CascadeReason::Uses {
                            target: cascade_id(1),
                        },
                    ),
                    cascade_site(
                        "src/other.rs",
                        4,
                        rmc_edit_driver::CascadeReason::ImportRemoved,
                    ),
                ],
            ),
        ],
        boundaries,
        complete: true,
        executable,
        identity: rmc_edit_driver::CascadeIdentity {
            graph_id: "graph-1".into(),
            policy_identity: "policy-1".into(),
            files: BTreeMap::from([
                ("src/lib.rs".into(), "0a".repeat(32)),
                ("src/other.rs".into(), "0b".repeat(32)),
            ]),
        },
        digest: "c".repeat(64),
    }
}

fn cascade_limits() -> rmc_edit_driver::DeleteCascadeLimits {
    rmc_edit_driver::DeleteCascadeLimits { max_nodes: 16 }
}

fn cascade_result_json(result: Result<CallToolResult, McpError>) -> serde_json::Value {
    serde_json::from_str(&text(&result.expect("a tool result"))).expect("json")
}

fn default_call_ctx() -> CascadeCallContext<'static> {
    CascadeCallContext {
        workspace: "./caller-ws",
        full_policy_identity: None,
        mint_token: None,
        hunk_cursor: 0,
        hunk_limit: 20,
    }
}

#[test]
fn delete_cascade_dto_carries_the_witness_and_exact_selection_of_an_executable_proposal() {
    let proposal = cascade_proposal(Vec::new());
    let dto = DeleteCascadeProposalDto::of(&proposal, cascade_limits(), &[], default_call_ctx())
        .expect("maps");
    let witness = DeleteCascadeWitnessDto {
        graph_id: "graph-1".into(),
        digest: "c".repeat(64),
    };
    assert_eq!(dto.witness.as_ref(), Some(&witness));
    assert!(dto.complete && dto.executable && dto.boundaries.is_empty());
    assert_eq!(dto.root, cascade_id(1).to_hex());
    assert_eq!(dto.root_qualified_name.as_deref(), Some("k::leaf"));
    let value = serde_json::to_value(&dto).expect("serializes");
    assert_eq!(value["selected"][0]["item_kind"], "Function");
    assert_eq!(value["identity"]["files"]["src/other.rs"], "0b".repeat(32));
    assert_eq!(
        value["bounded_delete"],
        serde_json::json!({
            "verb": "bounded_delete",
            "root": {"kind": "node", "hex": cascade_id(1).to_hex()},
            "dependents": [{"kind": "node", "hex": cascade_id(2).to_hex()}],
            "witness": {"graph_id": "graph-1", "digest": "c".repeat(64)}
        })
    );
    let op: EditOp = serde_json::from_value(value["bounded_delete"].clone()).expect("an EditOp");
    assert_eq!(
        op.into_verb().expect("lowers"),
        proposal.bounded_delete().expect("executable")
    );
}

#[test]
fn delete_cascade_dto_of_a_non_executable_proposal_carries_boundaries_and_no_witness() {
    let boundary = rmc_edit_driver::CascadeBoundary {
        kind: rmc_edit_driver::CascadeBoundaryKind::Visibility,
        node: Some(cascade_id(3)),
        qualified_name: Some("k::api".into()),
        file: Some("src/lib.rs".into()),
        detail: "`k::api` in /abs/ws/src/lib.rs is declared `pub`; see /abs/ws".into(),
        sites: vec![cascade_site(
            "src/lib.rs",
            90,
            rmc_edit_driver::CascadeReason::Uses {
                target: cascade_id(2),
            },
        )],
        blocked_by: None,
    };
    let proposal = cascade_proposal(vec![boundary]);
    let dto = DeleteCascadeProposalDto::of(
        &proposal,
        cascade_limits(),
        &["/abs/ws/".into(), "/abs/ws".into()],
        default_call_ctx(),
    )
    .expect("maps");
    assert!(dto.complete && !dto.executable);
    assert_eq!(
        (dto.witness.as_ref(), dto.bounded_delete.as_ref()),
        (None, None)
    );
    assert_eq!(
        dto.boundaries[0].detail,
        "`k::api` in src/lib.rs is declared `pub`; see ."
    );
    let value = serde_json::to_value(&dto).expect("serializes");
    assert!(!value.to_string().contains("/abs/ws"), "{value}");
}

#[test]
fn delete_cascade_dto_fails_closed_on_a_non_relative_path() {
    let mut absolute = cascade_proposal(Vec::new());
    absolute.selected[0].file = "/abs/ws/src/lib.rs".into();
    let mut escaping = cascade_proposal(Vec::new());
    escaping.selected[1].sites[1].file = "../outside.rs".into();
    for proposal in [absolute, escaping] {
        let error =
            DeleteCascadeProposalDto::of(&proposal, cascade_limits(), &[], default_call_ctx())
                .expect_err("a host path fails closed");
        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert!(!error.message.contains("/abs/ws"), "{}", error.message);
    }
}

#[test]
fn delete_cascade_boundary_kinds_serialize_as_the_rmc_edit_labels() {
    use rmc_edit_driver::CascadeBoundaryKind as Kind;
    for kind in [
        Kind::OpenReachability,
        Kind::UnknownReachability,
        Kind::Visibility,
        Kind::EntryRoot,
        Kind::NonLeaf,
        Kind::UnattributedConsumer,
        Kind::UnsupportedRewrite,
        Kind::IncompleteCoverage,
        Kind::MultipleContexts,
        Kind::Attribute,
        Kind::Budget,
        Kind::ApplyBound,
        Kind::ApplyRefused,
    ] {
        assert_eq!(
            serde_json::to_value(CascadeBoundaryKindDto::from(kind)).unwrap(),
            kind.label()
        );
    }
}

#[test]
fn scrub_host_roots_replaces_the_root_only_at_path_component_boundaries() {
    let roots = ["/ws/".to_owned(), "/ws".to_owned()];
    for (text, expected) in [
        ("/ws/src/a.rs", "src/a.rs"),
        ("/ws", "."),
        ("/ws2/x", "/ws2/x"),
        ("/a/ws/x", "/a/ws/x"),
        (
            "read (/ws/src/lib.rs) and /ws2/lib.rs at /ws",
            "read (src/lib.rs) and /ws2/lib.rs at .",
        ),
    ] {
        assert_eq!(scrub_host_roots(text, &roots), expected, "{text}");
    }
}

#[test]
fn delete_cascade_errors_are_typed_refusals_without_host_paths() {
    let roots = ["/abs/ws".to_owned()];
    let target = rmc_edit_driver::VerbTarget::Qualified("k::leaf".into());
    let error = |error: anyhow::Error| delete_cascade_error("ws", &target, error, &roots);
    let missing = cascade_result_json(error(
        rmc_runtime::EditSessionError::SnapshotMissing(PathBuf::from("/abs/ws")).into(),
    ));
    assert_eq!(missing["request_kind"], "delete_cascade");
    assert_eq!(missing["status"], "requires_setup");
    assert_eq!(missing["setup_action"]["tool"], "workspace");
    assert_eq!(missing["setup_action"]["arguments"]["action"], "prepare");

    let stale = cascade_result_json(error(
        rmc_runtime::EditSessionError::StaleSnapshot(PathBuf::from("/abs/ws")).into(),
    ));
    assert_eq!(stale["status"], "stale");
    assert!(stale.get("retry").is_none(), "{stale}");

    let dirty = cascade_result_json(error(
        rmc_edit_driver::EditError::refresh_needed("k::leaf").into(),
    ));
    assert_eq!(dirty["status"], "requires_setup");
    assert_eq!(dirty["diagnostics"][0]["kind"], "read_freshness_refusal");

    let refused = cascade_result_json(error(
        rmc_edit_driver::EditError::InvalidRequest {
            message: "no item at /abs/ws/src/lib.rs".into(),
        }
        .into(),
    ));
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["refusal"]["verb"], "delete_cascade");
    assert!(!refused.to_string().contains("/abs/ws"));
}

#[test]
fn a_delete_cascade_response_over_its_byte_bound_is_refused_whole() {
    let target = rmc_edit_driver::VerbTarget::Qualified("k::leaf".into());
    let response = |proposal| DeleteCascadeResponse {
        request_kind: DELETE_CASCADE,
        status: CascadeStatus::Ok,
        proposal,
        gate: None,
        diff_summary: None,
        diff: None,
        token: None,
        quality: None,
        diagnostics: Vec::new(),
        timings: CascadeTimings::default(),
        token_cost: 0,
    };
    let dto = DeleteCascadeProposalDto::of(
        &cascade_proposal(Vec::new()),
        cascade_limits(),
        &[],
        default_call_ctx(),
    )
    .expect("maps");
    let fits = cascade_result_json(delete_cascade_result(&response(dto.clone()), &target));
    assert_eq!(fits["proposal"]["digest"], "c".repeat(64));
    let mut large = dto;
    large.selected[0].qualified_name = "k".repeat(MAX_DELETE_CASCADE_RESPONSE_BYTES);
    let refused = cascade_result_json(delete_cascade_result(&response(large), &target));
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["refusal"]["code"], "incomplete_coverage");
    assert!(refused.get("proposal").is_none());
}

#[test]
fn budget_boundary_next_step_points_to_callable_simulate_delete_cascade() {
    let budget = rmc_edit_driver::CascadeBoundary {
        kind: rmc_edit_driver::CascadeBoundaryKind::Budget,
        node: None,
        qualified_name: None,
        file: None,
        detail: "the cascade visits more than 16 nodes in /abs/host/ws/src/lib.rs".into(),
        sites: Vec::new(),
        blocked_by: None,
    };
    let ctx = CascadeCallContext {
        workspace: "./caller-ws",
        full_policy_identity: Some(true),
        mint_token: Some(true),
        hunk_cursor: 2,
        hunk_limit: 7,
    };
    let dto = DeleteCascadeProposalDto::of(
        &cascade_proposal(vec![budget]),
        cascade_limits(),
        &["/abs/host/ws".into()],
        ctx,
    )
    .expect("maps");
    // Host canonical path is scrubbed from prose detail and never leaked into next_step.
    assert!(!dto.boundaries[0].detail.contains("/abs/host/ws"));
    let step = dto.boundaries[0].next_step.as_ref().expect("next step");
    assert_eq!(step.tool, "simulate");
    assert!(
        !step.request.to_string().contains("/abs/host/ws"),
        "next_step must echo only caller-supplied workspace, never canonical host path: {}",
        step.request
    );
    // Verbatim deserialization with zero patching: workspace, mint_token, full_policy_identity,
    // and pagination options are all preserved.
    let parsed: SimulateEditParams = serde_json::from_value(step.request.clone())
        .expect("next_step parses verbatim as SimulateEditParams");
    match parsed.0 {
        crate::edit_params::SimulateRequest::DeleteCascade(cascade) => {
            assert_eq!(cascade.workspace, "./caller-ws");
            assert_eq!(
                cascade.delete_cascade.max_nodes,
                Some(rmc_edit_driver::MAX_DELETE_CASCADE_NODES)
            );
            assert_eq!(cascade.delete_cascade.mint_token, Some(true));
            assert_eq!(cascade.delete_cascade.full_policy_identity, Some(true));
            assert_eq!(cascade.hunk_cursor, 2);
            assert_eq!(cascade.hunk_limit, 7);
        }
        other => panic!("expected DeleteCascade, got {other:?}"),
    }
}

#[test]
fn incomplete_coverage_next_steps_parse_verbatim_as_observe_params() {
    use rmc_edit_driver::{CascadeBoundary, CascadeBoundaryKind, CascadeCoverageBlock};
    use rmc_graph_model::SemanticCapability;

    let refs_boundary = CascadeBoundary {
        kind: CascadeBoundaryKind::IncompleteCoverage,
        node: Some(cascade_id(2)),
        qualified_name: Some("k::mid".into()),
        file: Some("src/lib.rs".into()),
        detail: "references incomplete for /abs/host/ws/src/lib.rs".into(),
        sites: Vec::new(),
        blocked_by: Some(CascadeCoverageBlock {
            capability: SemanticCapability::References,
            scope: cascade_id(2),
            gap_count: Some(1),
        }),
    };
    let bindings_boundary = CascadeBoundary {
        kind: CascadeBoundaryKind::IncompleteCoverage,
        node: Some(cascade_id(3)),
        qualified_name: Some("k::reexp".into()),
        file: Some("src/lib.rs".into()),
        detail: "bindings incomplete for /abs/host/ws/src/lib.rs".into(),
        sites: Vec::new(),
        blocked_by: Some(CascadeCoverageBlock {
            capability: SemanticCapability::Bindings,
            scope: cascade_id(3),
            gap_count: None,
        }),
    };
    let dto = DeleteCascadeProposalDto::of(
        &cascade_proposal(vec![refs_boundary, bindings_boundary]),
        cascade_limits(),
        &["/abs/host/ws".into()],
        default_call_ctx(),
    )
    .expect("maps");

    let callers_step = dto.boundaries[0]
        .next_step
        .as_ref()
        .expect("show_callers next_step");
    assert_eq!(callers_step.tool, "observe");
    let parsed_callers: rmc_tools_params_request::ObserveParams =
        serde_json::from_value(callers_step.request.clone())
            .expect("show_callers next_step parses verbatim as ObserveParams");
    assert_eq!(parsed_callers.workspace, "./caller-ws");
    assert!(
        callers_step.request["request"]["params"]
            .get("directory")
            .is_none(),
        "observe next_step must use top-level workspace, not nested directory: {callers_step:?}"
    );
    match parsed_callers.request {
        rmc_tools_params_request::ObserveRequest::ShowCallers(params) => {
            assert_eq!(params.target.qualified_name.as_deref(), Some("k::mid"));
            assert_eq!(params.depth, Some(1));
        }
        other => panic!("expected ShowCallers, got {other:?}"),
    }

    let trail_step = dto.boundaries[1]
        .next_step
        .as_ref()
        .expect("follow_trail next_step");
    assert_eq!(trail_step.tool, "observe");
    let parsed_trail: rmc_tools_params_request::ObserveParams =
        serde_json::from_value(trail_step.request.clone())
            .expect("follow_trail next_step parses verbatim as ObserveParams");
    assert_eq!(parsed_trail.workspace, "./caller-ws");
    assert!(
        trail_step.request["request"]["params"]
            .get("directory")
            .is_none(),
        "observe next_step must use top-level workspace, not nested directory: {trail_step:?}"
    );
    match parsed_trail.request {
        rmc_tools_params_request::ObserveRequest::FollowTrail(params) => {
            assert_eq!(params.target.qualified_name.as_deref(), Some("k::reexp"));
            assert_eq!(params.steps.len(), 1);
        }
        other => panic!("expected FollowTrail, got {other:?}"),
    }
}

#[tokio::test]
async fn simulate_delete_cascade_refuses_bad_bounds_pending_and_missing_snapshot_without_building()
{
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = std::fs::canonicalize(temp.path()).expect("canonical workspace");
    let runtime = crate::test_support::test_runtime();
    let target = VerbTargetDto::Qualified {
        path: "k::leaf".into(),
    };

    for (max_nodes, needle) in [(0, "1..=256"), (257, "1..=256")] {
        let params = SimulateEditParams::delete_cascade(
            "/nonexistent/ws",
            DeleteCascadeParams {
                target: target.clone(),
                max_nodes: Some(max_nodes),
                full_policy_identity: None,
                mint_token: None,
            },
        );
        let err = simulate_edit_with_session(&runtime, params, SessionSource::Observe)
            .await
            .expect_err(needle);
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains(needle), "{}", err.message);
    }

    // Pending/interrupted freshness refuses cleanly.
    let pending = simulate_edit_with_session(
        &runtime,
        SimulateEditParams::delete_cascade(
            workspace.display().to_string(),
            DeleteCascadeParams {
                target: target.clone(),
                max_nodes: None,
                full_policy_identity: None,
                mint_token: None,
            },
        ),
        SessionSource::Given(SessionEvidence {
            freshness: ReadFreshness::PendingOrInterrupted,
        }),
    )
    .await
    .expect("structured refusal");
    let pending_json: serde_json::Value = serde_json::from_str(&text(&pending)).unwrap();
    assert_eq!(pending_json["request_kind"], "delete_cascade");
    assert_eq!(pending_json["status"], "requires_setup");
    assert_eq!(
        pending_json["diagnostics"][0]["kind"],
        "read_freshness_refusal"
    );

    // Missing snapshot refuses without building or publishing CURRENT.
    let missing = simulate_edit_with_session(
        &runtime,
        SimulateEditParams::delete_cascade(
            workspace.display().to_string(),
            DeleteCascadeParams {
                target,
                max_nodes: None,
                full_policy_identity: None,
                mint_token: Some(true),
            },
        ),
        SessionSource::Observe,
    )
    .await
    .expect("structured missing refusal");
    let missing_json: serde_json::Value = serde_json::from_str(&text(&missing)).unwrap();
    assert_eq!(missing_json["request_kind"], "delete_cascade");
    assert_eq!(missing_json["status"], "requires_setup");
    assert_eq!(missing_json["setup_action"]["tool"], "workspace");
    assert_eq!(
        missing_json["setup_action"]["arguments"]["action"],
        "prepare"
    );
    assert!(missing_json.get("token").is_none());
    let ws = runtime.admit_workspace(&workspace).unwrap();
    assert!(
        rmc_graph_store::open_current(&runtime.workspace_graph_store(&ws).unwrap())
            .unwrap()
            .is_none()
    );
}
