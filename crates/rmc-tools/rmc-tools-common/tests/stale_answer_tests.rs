use super::*;

#[test]
fn the_message_is_one_short_sentence_without_repeating_file_lists_or_errors() {
    let running = StaleRebuild::Running {
        started_secs_ago: 3,
        waited_out: true,
    };
    let text = stale_message(1, false, true, &running);
    assert!(
        text.starts_with("answered from the last published snapshot"),
        "{text}"
    );
    assert!(text.contains("1 changed source file"), "{text}");
    assert!(text.contains("background rebuild is running"), "{text}");
    assert!(!text.contains("src/a.rs"), "{text}");

    let many = stale_message(20, false, true, &StaleRebuild::Idle);
    assert!(many.contains("20 changed source files"), "{many}");
    assert!(!many.contains("workspace(action=\"prepare\")"), "{many}");

    let failed = stale_message(
        0,
        true,
        true,
        &StaleRebuild::Failed {
            finished_secs_ago: 2,
            error: "boom".to_string(),
        },
    );
    assert!(failed.contains("non-source inputs changed"), "{failed}");
    assert!(
        failed.contains("last background rebuild failed"),
        "{failed}"
    );
    assert!(
        !failed.contains("boom"),
        "do not repeat rebuild.error: {failed}"
    );

    let unknown = stale_message(0, true, false, &StaleRebuild::Idle);
    assert!(unknown.contains("could not be computed"), "{unknown}");
}

fn marker() -> StaleAnswer {
    StaleAnswer {
        snapshot_fingerprint: short("94a3796e1234567890"),
        workspace_fingerprint: short(""),
        changed_files: vec!["src/a.rs".to_string()],
        changed_file_count: 1,
        changed_files_page: None,
        other_inputs_changed: false,
        rebuild: StaleRebuild::Running {
            started_secs_ago: 0,
            waited_out: false,
        },
        capture: None,
        setup_action: SetupAction::workspace_prepare("/ws"),
        message: "answered from the last published snapshot (1 changed source file); a background rebuild is running".to_string(),
    }
}

#[test]
fn the_marker_is_one_advisory_diagnostic_of_kind_stale_answer() {
    assert_eq!(
        marker().diagnostic(),
        serde_json::json!({
            "kind": "stale_answer",
            "snapshot_fingerprint": "94a3796e1234",
            "workspace_fingerprint": "unknown",
            "changed_files": ["src/a.rs"],
            "changed_file_count": 1,
            "rebuild": {"state": "running", "started_secs_ago": 0},
            "setup_action": {"tool": "workspace", "arguments": {"workspace": "/ws", "action": "prepare"}},
            "message": "answered from the last published snapshot (1 changed source file); a background rebuild is running",
        })
    );
}

fn setup(reason: rmc_runtime::SetupReason) -> SetupRequired {
    SetupRequired {
        workspace: std::path::PathBuf::from("/ws"),
        expected_path: std::path::PathBuf::from("/art/unit-inputs/ws.json"),
        reason,
    }
}

/// Changed on purpose in on-point slice 4b and kNN fix 6.1: `blocked_by` sets `rebuild` to
/// `blocked` (`blocked_by`, `reason`), names the capture once in `capture`, and keeps `message`
/// to one short sentence without repeating commands or file names.
#[test]
fn a_blocked_rebuild_says_why_instead_of_a_running_one() {
    let missing = setup(rmc_runtime::SetupReason::MissingInputs);
    let blocked = marker().blocked_by(&missing, Vec::new(), 0);
    assert_eq!(
        blocked.rebuild,
        StaleRebuild::Blocked {
            blocked_by: "capture_unit_inputs",
            reason: "missing_inputs",
        }
    );
    assert_eq!(
        blocked.message,
        "answered from the last published snapshot; rebuild blocked until unit inputs are captured"
    );
    assert_eq!(
        blocked.setup_action,
        SetupAction::host_action("capture_unit_inputs")
    );
    let json = blocked.diagnostic();
    assert!(json.get("rebuild_blocked").is_none(), "{json}");
    let text = serde_json::to_string(&json).unwrap();
    assert_eq!(text.matches("rmc-input-capture").count(), 1, "{text}");
}

/// On-point slice 4b + kNN fix 6.1: a rebuild stopped by a new source file names the exact step
/// once in `capture` (command, paths, new files) without repeating them in `message` or `rebuild`.
#[test]
fn a_new_file_names_the_capture_its_paths_and_the_new_files() {
    let new_file = setup(rmc_runtime::SetupReason::SourcesChanged(
        "the path src/extra.rs is not declared by the unit inputs (a new file without a declared probe)"
            .to_string(),
    ));
    let blocked = marker().blocked_by(&new_file, vec!["src/extra.rs".to_string()], 1);
    let capture = blocked.capture.as_ref().expect("the capture step");
    assert_eq!(
        capture.command,
        "rmc-input-capture --workspace /ws --output /art/unit-inputs/ws.json"
    );
    assert_eq!(capture.workspace, "/ws");
    assert_eq!(capture.output, "/art/unit-inputs/ws.json");
    assert_eq!(capture.new_files, ["src/extra.rs"]);
    assert!(
        !blocked.message.contains("src/extra.rs"),
        "{}",
        blocked.message
    );
    assert!(
        !blocked.message.contains("rmc-input-capture"),
        "{}",
        blocked.message
    );
    let json = blocked.diagnostic();
    assert_eq!(json["setup_action"], "capture_unit_inputs");
    assert_eq!(json["rebuild"]["state"], "blocked");
    assert_eq!(json["rebuild"]["blocked_by"], "capture_unit_inputs");
    assert_eq!(json["rebuild"]["reason"], "sources_changed");
    assert_eq!(json["capture"]["new_file_count"], 1);
    // A new or gone file is answered stale; a file that cannot be read still refuses.
    assert!(answers_stale_until_captured(&new_file.reason));
    assert!(answers_stale_until_captured(
        &rmc_runtime::SetupReason::MissingInputs
    ));
    assert!(!answers_stale_until_captured(
        &rmc_runtime::SetupReason::InvalidInputs("unreadable".to_string())
    ));
    // After a recapture no capture is named: `workspace(action="prepare")` is next.
    let recaptured = setup(rmc_runtime::SetupReason::InputsRecaptured(
        "new".to_string(),
    ));
    let after = marker().blocked_by(&recaptured, Vec::new(), 0);
    assert!(after.capture.is_none());
    assert_eq!(
        after.rebuild,
        StaleRebuild::Blocked {
            blocked_by: "workspace_prepare",
            reason: "inputs_recaptured",
        }
    );
}

/// kNN fix 6.1 exit criteria: with 20 changed files (capped at `STALE_FILE_CAP = 10` + count) and
/// a blocked capture, every listed changed file, every new file, and `rmc-input-capture` each
/// appear exactly once in the rendered JSON, truncated files do not leak into prose, and the
/// token overhead of `stale_answer` stays under 300 tokens (well under 450 even with
/// `stale_snapshot`).
#[test]
fn knn_6_1_stale_answer_with_20_changed_files_and_blocked_capture_deduplicates_every_fact() {
    let all_changed: Vec<String> = (1..=20)
        .map(|i| format!("crates/demo/src/file_{i:02}.rs"))
        .collect();
    let listed_changed: Vec<String> = all_changed.iter().take(STALE_FILE_CAP).cloned().collect();
    let new_files = vec![
        "crates/demo/src/added_a.rs".to_string(),
        "crates/demo/src/added_b.rs".to_string(),
    ];
    let stale_setup = setup(rmc_runtime::SetupReason::SourcesChanged(
        "the path crates/demo/src/added_a.rs is not declared by the unit inputs".to_string(),
    ));
    let stale = StaleAnswer {
        snapshot_fingerprint: short("1111222233334444"),
        workspace_fingerprint: short("5555666677778888"),
        changed_files: listed_changed.clone(),
        changed_file_count: all_changed.len(),
        changed_files_page: (all_changed.len() > listed_changed.len()).then(|| {
            crate::wire_shape::WirePage::from_cut_list(
                (!listed_changed.is_empty()).then_some(listed_changed.len()),
                Some(all_changed.len()),
                true,
            )
            .with_order_by("path")
        }),
        other_inputs_changed: false,
        rebuild: StaleRebuild::Failed {
            finished_secs_ago: 1,
            error: stale_setup.to_string(),
        },
        capture: None,
        setup_action: SetupAction::workspace_prepare("/ws"),
        message: stale_message(all_changed.len(), false, true, &StaleRebuild::Idle),
    }
    .blocked_by(&stale_setup, new_files.clone(), new_files.len());

    let fresh_payload = serde_json::json!({
        "request_kind": "by_content",
        "status": "ok",
        "list_meta": {
            "total_match_count": 1,
            "offset": 0,
            "limit": 50,
            "summary": false,
            "returned_match_count": 1
        },
        "candidates": [{
            "qualified_name": "demo::alpha",
            "item_kind": "function",
            "file": "crates/demo/src/file_01.rs",
            "byte_start": 0,
            "byte_end": 20
        }],
        "diagnostics": [],
        "token_cost": 0
    });
    let mut stale_payload = fresh_payload.clone();
    stale_payload["diagnostics"] = serde_json::json!([
        {
            "kind": "stale_snapshot",
            "workspace_root": "/ws",
            "snapshot_fingerprint": "111122223333",
            "current_fingerprint": "555566667777",
            "setup_action": {
                "tool": "workspace",
                "arguments": {
                    "workspace": "/ws",
                    "action": "prepare",
                    "embed_items": true,
                    "embedding_profile": "openrouter-voyage-code-4"
                }
            },
            "message": "semantic discover is disabled while the hypergraph snapshot is stale; see stale_answer and fix"
        },
        stale.diagnostic()
    ]);

    let fresh_tokens = crate::response::v2_envelope_token_cost(fresh_payload.clone());
    let stale_tokens = crate::response::v2_envelope_token_cost(stale_payload.clone());
    let overhead = stale_tokens.saturating_sub(fresh_tokens);

    let mut shaped = stale_payload.clone();
    crate::wire_shape::drop_null_members(&mut shaped);
    let envelope = crate::wire_shape::read_envelope(shaped, Vec::new());
    let rendered = crate::wire_text::render_json(&envelope);
    let diag_rendered = crate::wire_text::render_json(&envelope["diagnostics"]);

    for file in &listed_changed {
        assert_eq!(
            diag_rendered.matches(file.as_str()).count(),
            1,
            "listed changed file {file} must appear exactly once in diagnostics:\n{diag_rendered}"
        );
    }
    for file in &all_changed[STALE_FILE_CAP..] {
        assert_eq!(
            diag_rendered.matches(file.as_str()).count(),
            0,
            "truncated changed file {file} must not leak into diagnostics:\n{diag_rendered}"
        );
    }
    for file in &new_files {
        assert_eq!(
            rendered.matches(file.as_str()).count(),
            1,
            "new file {file} must appear exactly once in response:\n{rendered}"
        );
    }
    assert_eq!(
        rendered.matches("rmc-input-capture").count(),
        1,
        "rmc-input-capture must appear exactly once in rendered response:\n{rendered}"
    );
    // Standalone `stale_answer` diagnostic alone (e.g. lookup / observe) is <= 335 tokens
    // (envelope-v2 `changed_files_page: WirePage` replaces the legacy boolean
    // `changed_files_truncated`, adding ~17 tokens over the pre-v2 310-token cap).
    let mut stale_only_payload = fresh_payload.clone();
    stale_only_payload["diagnostics"] = serde_json::json!([stale.diagnostic()]);
    let stale_only_tokens = crate::response::v2_envelope_token_cost(stale_only_payload);
    let stale_only_overhead = stale_only_tokens.saturating_sub(fresh_tokens);
    assert!(
        stale_only_overhead <= 335,
        "stale_answer overhead ({stale_only_overhead} tokens) must be <= 335 tokens"
    );
    // Degraded hybrid (`stale_snapshot` + `stale_answer`) stays well under 475 tokens
    // (down from 2,200-3,200 tokens before kNN fix 6.1; +17 tokens for v2 `changed_files_page`).
    assert!(
        overhead <= 475,
        "stale_snapshot + stale_answer overhead ({overhead} tokens; fresh={fresh_tokens}, stale={stale_tokens}) must be <= 475 tokens:\n{rendered}"
    );
}

#[test]
fn plan_change_stale_answer_surfaces_trigger_and_keeps_single_capture_command_within_budget() {
    let plan_setup = setup(rmc_runtime::SetupReason::SourcesChanged(
        "plan input changed: Cargo.toml".to_string(),
    ));
    let blocked = marker().blocked_by(&plan_setup, Vec::new(), 0);
    let capture = blocked.capture.as_ref().expect("capture step");
    assert_eq!(
        capture.plan_trigger.as_deref(),
        Some("plan input changed: Cargo.toml")
    );
    assert!(
        blocked.message.contains("Cargo plan changed"),
        "{}",
        blocked.message
    );
    assert!(
        !blocked.message.contains("rmc-input-capture"),
        "{}",
        blocked.message
    );
    assert!(
        !blocked.message.contains("Cargo.toml"),
        "do not repeat plan_trigger in prose: {}",
        blocked.message
    );
    let diag = blocked.diagnostic();
    let rendered = crate::wire_text::render_json(&diag);
    assert_eq!(
        rendered.matches("rmc-input-capture").count(),
        1,
        "capture command must appear once:\n{rendered}"
    );
    assert_eq!(
        rendered.matches("Cargo.toml").count(),
        1,
        "changed plan path must appear once:\n{rendered}"
    );
    let diag_tokens = rendered.len().div_ceil(4);
    assert!(
        diag_tokens <= 310,
        "plan-change stale_answer ({diag_tokens} tokens) must stay <= 310 tokens:\n{rendered}"
    );

    let refused_setup = setup(rmc_runtime::SetupReason::SourcesChanged(
        "static plan refused: workspace root has no Cargo.lock".to_string(),
    ));
    let refused = marker().blocked_by(&refused_setup, Vec::new(), 0);
    assert_eq!(
        refused.capture.as_ref().unwrap().plan_trigger.as_deref(),
        Some("static plan refused: workspace root has no Cargo.lock")
    );
    assert!(
        refused
            .message
            .contains("automatic static planning refused"),
        "{}",
        refused.message
    );
    let refused_rendered = crate::wire_text::render_json(&refused.diagnostic());
    assert_eq!(refused_rendered.matches("rmc-input-capture").count(), 1);
    assert!(refused_rendered.len().div_ceil(4) <= 310);
}
