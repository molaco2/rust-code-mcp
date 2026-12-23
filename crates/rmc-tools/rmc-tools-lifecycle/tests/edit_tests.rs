use super::*;
use crate::edit_params::{ActEditParams, EditOp, SimulateEditParams, VerbTargetDto};
use rmc_edit_driver::{EditRefusalCode, EditRefusalOperand, EditRefusalStage};

/// Parse an endpoint's primary JSON content block.
fn result_json(result: &CallToolResult) -> serde_json::Value {
    let text = result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.clone())
        .expect("primary text content");
    serde_json::from_str(&text).expect("primary content is JSON")
}

#[test]
fn check_and_simulate_recovery_refusals_keep_native_next_step() {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/edit-recovery-wire-tests");
    std::fs::create_dir_all(&target).unwrap();
    let directory = tempfile::tempdir_in(target).unwrap();
    let artifacts = directory.path().join("artifacts");
    std::fs::create_dir(&artifacts).unwrap();
    let runtime =
        RuntimeState::standalone(rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap())
            .unwrap();
    let workspace = directory.path().join("workspace");
    let verb = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    let recovery_error = || {
        anyhow::Error::new(rmc_runtime::WorkspaceRecoveryRequired)
            .context("read-only planning did not recover the journal")
    };
    let simulate =
        seam_error_to_result(&runtime, &verb, "simulate", &workspace, recovery_error()).unwrap();
    let workspace_label = workspace.display().to_string();
    let check = check_error_to_result(
        &runtime,
        &verb,
        &ReadOnlyCheckContext {
            workspace: &workspace,
            caller_workspace: &workspace_label,
            raw_op: None,
            hunk_cursor: 0,
            hunk_limit: 20,
        },
        recovery_error(),
    )
    .unwrap();
    for result in [simulate, check] {
        assert!(!result.is_error.unwrap_or(false));
        let result = result_json(&result);
        assert_eq!(result["code"], "recovery_required");
        assert_eq!(result["setup_action"]["tool"], "act");
        assert_eq!(
            result["setup_action"]["arguments"]["workspace"],
            workspace.display().to_string()
        );
        assert_eq!(result["setup_action"]["arguments"]["action"], "recover");
        assert_eq!(result["source_state"], "unchanged");
        assert_eq!(result["edit_applied"], false);
        assert_eq!(result["graph_refreshed"], false);
    }
}

/// F5: a malformed node-id hex fails in `EditOp::into_verb` BEFORE the runtime seam is reached,
/// so the endpoint returns an INVALID_PARAMS `McpError` and a never-built `standalone()` runtime
/// is never touched (bounded / RA-free — no snapshot, no `build_and_persist`).
#[tokio::test]
async fn simulate_edit_rejects_malformed_node_hex_as_invalid_params() {
    let runtime = crate::test_support::test_runtime();
    let params = SimulateEditParams::edit(
        "/nonexistent/ws",
        EditOp::Inline {
            target: VerbTargetDto::Node {
                hex: "zz".repeat(32),
            },
        },
    );
    let err = simulate_edit(&runtime, params)
        .await
        .expect_err("a malformed node hex must be rejected at the endpoint");
    assert_eq!(
        err.code,
        rmcp::model::ErrorCode::INVALID_PARAMS,
        "a malformed DTO is an invalid-params error, not an internal error"
    );
    let msg = err.message.as_ref();
    assert!(msg.contains("hex"), "message names the hex fault: {msg}");
}

/// P11 S5a: an unconfigured runtime (no input file at the policy's expected path) answers build, simulate, check and
/// act with the `requires_unit_inputs` setup result as a NORMAL tool result: no RPC error, no process, no write.
#[tokio::test]
async fn missing_unit_inputs_are_a_normal_setup_result_from_build_simulate_check_and_act() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).expect("canonical base");
    let (workspace, artifacts) = (base.join("workspace"), base.join("artifacts"));
    std::fs::create_dir_all(workspace.join("src")).expect("workspace");
    std::fs::create_dir(&artifacts).expect("artifacts");
    let source = "pub fn value() -> u32 { 1 }\n";
    std::fs::write(workspace.join("src/lib.rs"), source).expect("source");
    let runtime = rmc_runtime::RuntimeState::standalone(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).expect("artifact root"),
    )
    .expect("unconfigured runtime");
    // The per-workspace file is named by the graph store's layout key (root identity), not by a digest of the label.
    let key = rmc_graph_store::workspace_layout_key(
        runtime
            .admit_workspace(&workspace)
            .expect("workspace")
            .identity(),
    );
    let expected = artifacts.join("unit-inputs").join(format!("{key}.json"));
    let op = || EditOp::Inline {
        target: VerbTargetDto::Node {
            hex: "00".repeat(32),
        },
    };
    let results = [
        (
            "build_hypergraph",
            crate::graph_core_build::build_hypergraph(
                crate::params::BuildHypergraphParams {
                    directory: workspace.display().to_string(),
                    force_rebuild: None,
                    native_fact_scope: None,
                    embed_items: None,
                    embedding_profile: None,
                },
                &runtime,
            )
            .await,
        ),
        (
            "simulate_edit",
            simulate_edit(
                &runtime,
                SimulateEditParams::edit(workspace.display().to_string(), op()),
            )
            .await,
        ),
        (
            "simulate_read_only",
            simulate_edit(
                &runtime,
                SimulateEditParams::check(workspace.display().to_string(), op(), 0, 20),
            )
            .await,
        ),
        (
            "act_edit",
            act_edit(
                &runtime,
                ActEditParams::apply(workspace.display().to_string(), op(), None),
            )
            .await,
        ),
    ];
    for (name, result) in results {
        let result = result.unwrap_or_else(|error| {
            panic!("{name}: a setup result is a tool result, not an RPC error: {error:?}")
        });
        let data = result_json(&result);
        assert_eq!(data["status"], "requires_setup", "{name}: {data}");
        assert_eq!(
            data["workspace_root"],
            workspace.display().to_string(),
            "{name}"
        );
        assert_eq!(data["setup_action"], "capture_unit_inputs", "{name}");
        let diagnostic = &data["diagnostics"][0];
        assert_eq!(diagnostic["kind"], "requires_unit_inputs", "{name}: {data}");
        assert_eq!(diagnostic["reason"], "missing_inputs", "{name}");
        assert_eq!(
            diagnostic["expected_path"],
            expected.display().to_string(),
            "{name}"
        );
        assert_eq!(
            diagnostic["capture_command"],
            format!(
                "rmc-input-capture --workspace {} --output {}",
                workspace.display(),
                expected.display()
            ),
            "{name}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(workspace.join("src/lib.rs")).expect("source"),
        source,
        "no source write"
    );
    let workspace_fs = runtime.admit_workspace(&workspace).expect("workspace");
    assert!(
        rmc_graph_store::open_current(
            &runtime.workspace_graph_store(&workspace_fs).expect("store")
        )
        .expect("open")
        .is_none(),
        "no store write"
    );
}

/// P11 S5b-2: typed `InputsChanged` is a NORMAL setup result too. A new source without a declared probe (found by the
/// build) is `sources_changed` with the capture command; a recaptured input file (found by check and act) is
/// `inputs_recaptured` and names `build_hypergraph` as the next step. Neither writes a source file.
#[tokio::test]
async fn changed_unit_inputs_are_a_normal_setup_result_from_build_check_and_act() {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).expect("canonical base");
    let (workspace, artifacts) = (base.join("workspace"), base.join("artifacts"));
    std::fs::create_dir_all(workspace.join("src")).expect("workspace");
    std::fs::create_dir(&artifacts).expect("artifacts");
    let source = "pub fn value() -> u32 { 1 }\n";
    std::fs::write(workspace.join("src/lib.rs"), source).expect("source");
    let hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    let inputs = |cfg: &[&str]| {
        serde_json::json!({
            "schema": 1,
            "producer": {"producer": "changed-inputs-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
            "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
            "source_roots": [{"id": "workspace", "path": workspace, "ownership": "workspace"}],
            "units": [{"id": "fixture-lib", "package_id": "fixture@1", "package_name": "fixture", "crate_name": "fixture", "target_name": "fixture", "target_kind": "lib",
                "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
                "cfg": cfg, "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
                "sources": {"src/lib.rs": hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
            "declared_digest": null,
        })
    };
    let units = base.join("units.json");
    std::fs::write(&units, serde_json::to_vec(&inputs(&[])).expect("inputs")).expect("inputs file");
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).expect("artifact root"),
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units.clone())),
    )
    .expect("runtime");
    let build = |force: bool| {
        crate::graph_core_build::build_hypergraph(
            crate::params::BuildHypergraphParams {
                directory: workspace.display().to_string(),
                force_rebuild: Some(force),
                native_fact_scope: None,
                embed_items: Some(false),
                embedding_profile: None,
            },
            &runtime,
        )
    };
    let first = build(true).await.expect("first build");
    assert!(result_json(&first).get("graph_id").is_some(), "{first:?}");
    let op = || EditOp::ModifyBody {
        target: VerbTargetDto::Qualified {
            path: "fixture::value".into(),
        },
        replacement_body: "{ 2 }".into(),
    };
    // A new module file that no probe declares: the build finds it and answers with the capture command.
    let grown = format!("{source}pub mod fresh;\n");
    std::fs::write(workspace.join("src/lib.rs"), &grown).expect("source");
    std::fs::write(workspace.join("src/fresh.rs"), "pub fn added() {}\n").expect("new source");
    let data = result_json(&build(false).await.expect("a setup result is a tool result"));
    assert_eq!(
        (&data["status"], &data["setup_action"]),
        (
            &serde_json::json!("requires_setup"),
            &serde_json::json!("capture_unit_inputs")
        ),
        "{data}"
    );
    let diagnostic = &data["diagnostics"][0];
    assert_eq!(
        (&diagnostic["kind"], &diagnostic["reason"]),
        (
            &serde_json::json!("requires_unit_inputs"),
            &serde_json::json!("sources_changed")
        ),
        "{data}"
    );
    assert!(
        diagnostic["capture_command"]
            .as_str()
            .is_some_and(|command| command.starts_with("rmc-input-capture --workspace ")),
        "{data}"
    );
    assert!(
        diagnostic["message"]
            .as_str()
            .is_some_and(|message| message.contains("src/fresh.rs")),
        "{data}"
    );
    std::fs::write(workspace.join("src/lib.rs"), source).expect("restore");
    std::fs::remove_file(workspace.join("src/fresh.rs")).expect("restore");
    build(false)
        .await
        .expect("the restored workspace builds again");
    // A recaptured input file: check and act refuse with the next step `build_hypergraph`, and nothing is written.
    std::fs::write(
        &units,
        serde_json::to_vec(&inputs(&["recaptured"])).expect("inputs"),
    )
    .expect("new capture");
    let results = [
        (
            "simulate_read_only",
            simulate_edit(
                &runtime,
                SimulateEditParams::check(workspace.display().to_string(), op(), 0, 20),
            )
            .await,
        ),
        (
            "act_edit",
            act_edit(
                &runtime,
                ActEditParams::apply(workspace.display().to_string(), op(), None),
            )
            .await,
        ),
    ];
    for (name, result) in results {
        let data =
            result_json(&result.unwrap_or_else(|error| {
                panic!("{name}: a setup result is a tool result: {error:?}")
            }));
        assert_eq!(
            (&data["status"], &data["setup_action"]),
            (
                &serde_json::json!("requires_setup"),
                &serde_json::json!({
                    "tool": "workspace",
                    "arguments": {
                        "workspace": workspace.display().to_string(),
                        "action": "prepare",
                    }
                })
            ),
            "{name}: {data}"
        );
        let diagnostic = &data["diagnostics"][0];
        assert_eq!(
            (&diagnostic["kind"], &diagnostic["reason"]),
            (
                &serde_json::json!("requires_unit_inputs"),
                &serde_json::json!("inputs_recaptured")
            ),
            "{name}: {data}"
        );
        assert!(
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("workspace(action=\"prepare\")")),
            "{name}: {data}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(workspace.join("src/lib.rs")).expect("source"),
        source,
        "no source write"
    );
    build(false).await.expect("the named next step works");
    let checked = simulate_edit(
        &runtime,
        SimulateEditParams::check(workspace.display().to_string(), op(), 0, 20),
    )
    .await
    .expect("read-only simulate check after the rebuild");
    let checked_json = result_json(&checked);
    assert_eq!(checked_json["gate"]["verdict"], "pass", "{checked_json}");
    assert!(
        checked_json.get("token").is_none(),
        "allow_rebuild=false must not mint a token: {checked_json}"
    );
    assert!(checked_json["diff"]["hunks"].is_array(), "{checked_json}");

    // Parity: simulate(allow_rebuild=true) returns the same gate/diff PLUS a stateless PlanToken.
    let simulated = simulate_edit(
        &runtime,
        SimulateEditParams::edit(workspace.display().to_string(), op()),
    )
    .await
    .expect("simulate after the rebuild");
    let sim_json = result_json(&simulated);
    assert_eq!(sim_json["gate"], checked_json["gate"], "{sim_json}");
    assert_eq!(
        sim_json["diff_summary"], checked_json["diff_summary"],
        "{sim_json}"
    );
    assert_eq!(sim_json["diff"], checked_json["diff"], "{sim_json}");
    assert!(sim_json["token"]["plan_hash"].is_string(), "{sim_json}");
}

/// The typed graph-build backstop (a fixed-options runtime without a plan source) maps to the same setup result.
#[tokio::test]
async fn the_graph_build_backstop_maps_to_the_same_setup_result() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).expect("canonical base");
    let (workspace, artifacts) = (base.join("workspace"), base.join("artifacts"));
    std::fs::create_dir_all(workspace.join("src")).expect("workspace");
    std::fs::create_dir(&artifacts).expect("artifacts");
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).expect("artifact root"),
        rmc_graph_build::BuildOptions::default(),
    )
    .expect("runtime");
    let result = crate::graph_core_build::build_hypergraph(
        crate::params::BuildHypergraphParams {
            directory: workspace.display().to_string(),
            force_rebuild: None,
            native_fact_scope: None,
            embed_items: None,
            embedding_profile: None,
        },
        &runtime,
    )
    .await
    .expect("the backstop is a tool result");
    let data = result_json(&result);
    assert_eq!(data["status"], "requires_setup", "{data}");
    assert_eq!(
        data["diagnostics"][0]["kind"], "requires_unit_inputs",
        "{data}"
    );
}

/// A cold `check` over a workspace with no published snapshot is a bounded, read-only setup
/// refusal. In particular it must not create `CURRENT` by silently invoking the runtime's
/// rebuild-capable session opener.
#[tokio::test]
async fn check_edit_missing_snapshot_refuses_without_publishing() {
    let temp = tempfile::tempdir().expect("workspace tempdir");
    let workspace = std::fs::canonicalize(temp.path()).expect("canonical workspace");
    let runtime = crate::test_support::test_runtime();
    let workspace_fs = runtime.admit_workspace(&workspace).unwrap();
    let graph_store = runtime.workspace_graph_store(&workspace_fs).unwrap();
    assert!(
        rmc_graph_store::open_current(&graph_store)
            .unwrap()
            .is_none()
    );
    let params = SimulateEditParams::check(
        workspace.display().to_string(),
        EditOp::Inline {
            target: VerbTargetDto::Node {
                hex: "00".repeat(32),
            },
        },
        0,
        20,
    );
    let result = simulate_edit(&runtime, params)
        .await
        .expect("TM-01: a missing snapshot is a tool result, not a transport error");

    let data = result_json(&result);
    assert_eq!(data["status"], "requires_setup");
    assert_eq!(data["workspace_root"], workspace.display().to_string());
    assert_eq!(
        data["setup_action"],
        serde_json::json!({
            "tool": "workspace",
            "arguments": {
                "workspace": workspace.display().to_string(),
                "action": "prepare",
            }
        })
    );
    assert_eq!(data["diagnostics"][0]["kind"], "requires_hypergraph");
    assert_eq!(data["simulate_rebuilt_snapshot"], false);
    assert!(
        rmc_graph_store::open_current(&graph_store)
            .unwrap()
            .is_none(),
        "a read-only check must not publish CURRENT"
    );
}

/// TM-05 close bar: two consecutive `simulate` calls over a workspace with no published
/// snapshot each answer with the shared `requires_setup` result, each return in well under a
/// second, and neither publishes anything.
///
/// The wall-clock bound is the "no planning subprocess" proof: before this fix the call ran
/// `ensure_snapshot_current` → `build_and_persist` first, i.e. Cargo planning plus a native
/// graph build, which took ~60s on this exact input and cannot finish inside the bound on any
/// machine. One second is ~60x below that regression yet enormously generous for the work that
/// actually remains (one `CURRENT` pointer stat), so the assertion stays stable on a loaded CI
/// box while still failing loudly if hidden build work ever returns.
#[tokio::test]
async fn simulate_missing_snapshot_refuses_twice_without_planning_or_publishing() {
    let temp = tempfile::tempdir().expect("workspace tempdir");
    let workspace = std::fs::canonicalize(temp.path()).expect("canonical workspace");
    let runtime = crate::test_support::test_runtime();
    let workspace_fs = runtime.admit_workspace(&workspace).unwrap();
    let graph_store = runtime.workspace_graph_store(&workspace_fs).unwrap();
    assert!(
        rmc_graph_store::open_current(&graph_store)
            .unwrap()
            .is_none()
    );

    let params = || {
        SimulateEditParams::edit(
            workspace.display().to_string(),
            EditOp::Inline {
                target: VerbTargetDto::Node {
                    hex: "00".repeat(32),
                },
            },
        )
    };

    for call in 1..=2 {
        let started = std::time::Instant::now();
        let result = simulate_edit(&runtime, params())
            .await
            .expect("TM-05: a missing snapshot is a tool result, not a transport error");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "simulate call {call} must be admitted cheaply, took {elapsed:?}"
        );

        let data = result_json(&result);
        assert_eq!(data["status"], "requires_setup", "call {call}: {data}");
        assert_eq!(data["workspace_root"], workspace.display().to_string());
        assert_eq!(
            data["setup_action"],
            serde_json::json!({
                "tool": "workspace",
                "arguments": {
                    "workspace": workspace.display().to_string(),
                    "action": "prepare",
                }
            })
        );
        assert_eq!(data["diagnostics"][0]["kind"], "requires_hypergraph");
        assert_eq!(data["simulate_rebuilt_snapshot"], false);
        assert!(
            rmc_graph_store::open_current(&graph_store)
                .unwrap()
                .is_none(),
            "simulate call {call} must not publish CURRENT"
        );
    }
}

/// A stale cold snapshot is reported distinctly and its published graph identity is preserved.
/// The fixture is persisted directly from an empty model, so this regression remains RA-free.
#[tokio::test]
async fn check_edit_stale_snapshot_refuses_without_republishing() {
    struct SnapshotCleanup(rmc_graph_store::WorkspaceGraphStore);
    impl Drop for SnapshotCleanup {
        fn drop(&mut self) {
            let _ = rmc_graph_store::clear_workspace_snapshots(&self.0, false);
        }
    }

    let temp = tempfile::tempdir().expect("workspace tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("source dir");
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = \"cold_check_stale\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .expect("manifest");
    let source = temp.path().join("src/lib.rs");
    std::fs::write(&source, "pub fn value() -> i32 { 1 }\n").expect("source");
    let workspace = std::fs::canonicalize(temp.path()).expect("canonical workspace");
    let runtime = crate::test_support::test_runtime();
    let workspace_fs = runtime.admit_workspace(&workspace).unwrap();
    let graph_store = runtime.workspace_graph_store(&workspace_fs).unwrap();
    let _cleanup = SnapshotCleanup(graph_store.clone());

    let workspace_id = rmc_graph_model::NodeId::from_components(&["workspace"]);
    let model = rmc_graph_model::ExtractionModel {
        workspace_root: workspace.clone(),
        workspace_hash: rmc_graph_model::workspace_hash(&workspace),
        workspace_id,
        nodes: std::collections::BTreeMap::from([(
            workspace_id,
            rmc_graph_model::Node {
                id: workspace_id,
                kind: rmc_graph_model::NodeKind::Workspace,
                display_name: "workspace".to_string(),
                qualified_name: "workspace".to_string(),
                crate_id: None,
                parent_id: None,
                item_kind: None,
                file: None,
                span: None,
                module_source_file: None,
                module_child_dir: None,
                visibility: None,
                attributes: Vec::new(),
                crate_target_kind: None,
            },
        )]),
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: Vec::new(),
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let fingerprint =
        rmc_graph_store::compute_fingerprint(&graph_store.workspace()).expect("fingerprint");
    rmc_graph_store::persist_complete_synthetic_model(&graph_store, &fingerprint, &model)
        .expect("persist synthetic snapshot");
    let current_before = rmc_graph_store::open_current(&graph_store)
        .unwrap()
        .unwrap()
        .graph_id()
        .to_string();

    std::fs::write(&source, "pub fn value() -> i32 { 2 }\n").expect("make snapshot stale");
    assert!(
        !workspace.join("Cargo.lock").exists(),
        "fixture starts without Cargo.lock"
    );
    let params: SimulateEditParams = serde_json::from_value(serde_json::json!({
        "workspace": workspace.display().to_string(),
        "op": {
            "verb": "inline",
            "target": {
                "kind": "node",
                "hex": "00".repeat(32)
            }
        },
        "allow_rebuild": false,
        "hunk_cursor": 1,
        "hunk_limit": 5
    }))
    .expect("read-only simulate payload");
    let result = simulate_edit(&runtime, params)
        .await
        .expect("TM-01: a stale snapshot is a tool result, not a transport error");

    let data = result_json(&result);
    assert_eq!(data["status"], "stale");
    assert_eq!(data["diagnostics"][0]["kind"], "stale_snapshot");
    assert_eq!(data["simulate_rebuilt_snapshot"], false);
    assert!(
        data.get("retry").is_none(),
        "stale read-only simulate must NEVER recommend unsupported allow_stale_snapshot: {data}"
    );
    assert_eq!(data["setup_action"]["tool"], "workspace");
    assert_eq!(data["setup_action"]["arguments"]["action"], "prepare");
    assert_eq!(
        data["setup_action"]["arguments"]["workspace"],
        workspace.display().to_string()
    );
    // Primary intent-preserving guidance: prepare first, then replay read-only simulate verbatim.
    assert_eq!(data["retry_after_prepare"]["after_setup"], true);
    assert_eq!(data["retry_after_prepare"]["tool"], "simulate");
    let replay: SimulateEditParams =
        serde_json::from_value(data["retry_after_prepare"]["arguments"].clone())
            .expect("retry_after_prepare arguments parse verbatim as SimulateEditParams");
    match replay.0 {
        crate::edit_params::SimulateRequest::Edit(op) => {
            assert_eq!(op.workspace, workspace.display().to_string());
            assert!(!op.allow_rebuild, "retry_after_prepare must stay read-only");
            assert_eq!(op.hunk_cursor, 1);
            assert_eq!(op.hunk_limit, 5);
        }
        other => panic!("expected Edit replay, got {other:?}"),
    }
    // Non-read-only opt-in alternative is separated explicitly from the read-only replay.
    assert_eq!(data["rebuild_alternative"]["tool"], "simulate");
    assert!(
        data["rebuild_alternative"]["note"]
            .as_str()
            .is_some_and(|note| note.contains("PlanToken")),
        "{data}"
    );
    let alt: SimulateEditParams =
        serde_json::from_value(data["rebuild_alternative"]["arguments"].clone())
            .expect("rebuild_alternative arguments parse verbatim as SimulateEditParams");
    match alt.0 {
        crate::edit_params::SimulateRequest::Edit(op) => {
            assert_eq!(op.workspace, workspace.display().to_string());
            assert!(
                op.allow_rebuild,
                "rebuild_alternative sets allow_rebuild=true"
            );
            assert_eq!(op.hunk_cursor, 1);
            assert_eq!(op.hunk_limit, 5);
        }
        other => panic!("expected Edit alternative, got {other:?}"),
    }
    assert!(
        !workspace.join("Cargo.lock").exists(),
        "read-only simulate(allow_rebuild=false) must never create Cargo.lock"
    );
    assert_eq!(
        rmc_graph_store::open_current(&graph_store)
            .unwrap()
            .unwrap()
            .graph_id(),
        current_before,
        "check must preserve the published graph identity"
    );
}

/// F5: the F3 structured-refusal payload is SUCCESS data with a stable, self-describing shape —
/// an `outcome:"refused"` discriminator plus the full machine-readable `EditRefusal`. (Driving a
/// real refusal THROUGH the seam needs an RA-backed snapshot → the 4g `#[ignore]` runner; this
/// pure test pins the serialized shape `seam_error_to_result` emits.)
#[test]
fn structured_refusal_payload_serializes_with_outcome_and_refusal() {
    let refusal = EditRefusal::new(
        EditRefusalCode::TargetNotFound,
        "modify_body",
        EditRefusalStage::Plan,
        EditRefusalOperand::Target,
        Some("c::m::gone".to_string()),
        "target `c::m::gone` not found",
    );
    let payload = EditRefusalPayload {
        outcome: "refused",
        refusal: &refusal,
    };
    let json = serde_json::to_value(&payload).expect("serialize refusal payload");
    assert_eq!(json["outcome"], "refused", "self-describing discriminator");
    assert!(
        json.get("policy").is_none(),
        "removed policy field remained: {json}"
    );
    assert_eq!(json["refusal"]["code"], "target_not_found");
    assert_eq!(json["refusal"]["verb"], "modify_body");
    assert_eq!(json["refusal"]["stage"], "plan");
    assert_eq!(json["refusal"]["operand"], "target");
    assert_eq!(json["refusal"]["subject"], "c::m::gone");
    assert!(
        json.get("quality").is_none(),
        "edit-domain seam refusals omit quality by design: {json}"
    );
}

/// P09 E1: a transaction bound, at the plan-time preflight or at apply, is a caller-actionable
/// refusal on the wire (`outcome:"refused"`, code `transaction_limit_exceeded`, its stage, a
/// message with the limit, accounting value and maximum), never an internal error.
#[test]
fn a_transaction_limit_is_a_structured_refusal_not_an_internal_error() {
    let runtime = crate::test_support::test_runtime();
    let verb = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("c::m::f".into()),
        replacement_body: "{}".into(),
    };
    for (stage, wire) in [
        (rmc_edit_driver::ProofCheckStage::Plan, "plan"),
        (rmc_edit_driver::ProofCheckStage::Apply, "apply"),
    ] {
        let error = EditError::TransactionLimit {
            limit: rmc_edit_driver::TransactionLimit::IntentBytes,
            actual: 1_048_577,
            max: 1_048_576,
            stage,
        };
        let result = seam_error_to_result(
            &runtime,
            &verb,
            "simulate",
            std::path::Path::new("/ws"),
            anyhow::Error::new(error),
        )
        .expect("a transaction limit is refusal data, not an internal error");
        let json = result_json(&result);
        assert_eq!(json["outcome"], "refused");
        assert_eq!(json["refusal"]["code"], "transaction_limit_exceeded");
        assert_eq!(json["refusal"]["stage"], wire);
        let message = json["refusal"]["message"].as_str().expect("message");
        assert!(
            message.contains("intent_bytes")
                && message.contains("1048577")
                && message.contains("1048576"),
            "{message}"
        );
    }
}

/// P08: the simulate result shows a summary of the effects' edit proof (requirements, limits,
/// input categories, digest, read counts by kind), never its read list; the token keeps the
/// digest; proof-less results keep their shape.
#[test]
fn simulate_wire_view_summarizes_the_edit_proof_and_keeps_the_token_digest() {
    use rmc_graph_model::{
        ProofExpectation, ProofInputKey, ProofLimit, ProofPath, ProofPlanningMode, ProofReadKey,
        ProofReadSet, ProofRoot, ProofSnapshot,
    };
    let snapshot = ProofSnapshot {
        graph_id: "g".into(),
        policy_identity: "p".into(),
        planning_mode: ProofPlanningMode::LegacyCargo,
    };
    let mut reads = ProofReadSet::new(
        snapshot,
        std::collections::BTreeMap::from([
            (ProofInputKey::Host, [2; 32]),
            (ProofInputKey::WorkspaceSources, [1; 32]),
        ]),
    );
    let path = |path: &str| ProofReadKey::Path(ProofPath::new(ProofRoot::Workspace, path).unwrap());
    reads
        .reads
        .insert(path("src/lib.rs"), ProofExpectation::File { hash: [3; 32] });
    reads
        .reads
        .insert(path("src/gone.rs"), ProofExpectation::Absent);
    reads
        .reads
        .insert(path("src/new.rs"), ProofExpectation::Absent);
    reads.limits.insert(ProofLimit::ToolchainNotReprobed);
    let proof = rmc_edit_driver::EditProof {
        requirements: Default::default(),
        reads,
        session_epoch: 7,
        session_rev: 1,
    };
    let mut effects = serde_json::to_value(rmc_edit_driver::Effects::empty()).unwrap();
    effects["proof"] = serde_json::to_value(&proof).unwrap();
    let simulated = |effects: rmc_edit_driver::Effects, proof_digest: Option<String>| {
        rmc_runtime::SimulatedEdit {
            effects,
            original_content_hashes: Default::default(),
            gate: rmc_runtime::GateVerdict::Pass,
            diff_summary: rmc_runtime::DiffSummary {
                files_touched: Vec::new(),
                source_edit_count: 0,
                file_op_count: 0,
                cascade: String::new(),
                introduces_unsafe: false,
            },
            diff: rmc_runtime::ReviewableDiff {
                hunks: Vec::new(),
                cursor: 0,
                next_cursor: None,
                omitted_hunk_count: 0,
                total_hunk_count: 0,
                hunk_limit: 20,
            },
            token: rmc_runtime::PlanToken {
                graph_id: "g".into(),
                base_hashes: Default::default(),
                plan_hash: "p".into(),
                proof_digest,
            },
            quality: rmc_runtime::QualityDeltaReport {
                cascade: String::new(),
                files_touched: 0,
                introduces_unsafe: false,
                visibility_delta_count: 0,
                complexity_delta_count: 0,
                call_edge_delta_count: 0,
            },
        }
    };
    let with_proof = simulated(
        serde_json::from_value(effects).unwrap(),
        Some(proof.digest()),
    );
    let json = simulated_wire_view(&with_proof).unwrap();
    let view = &json["effects"]["proof"];
    assert!(view.get("reads").is_none(), "{view}");
    assert_eq!(
        view["read_counts"],
        serde_json::json!({"absent": 2, "file": 1})
    );
    assert_eq!(
        view["input_categories"],
        serde_json::json!(["WorkspaceSources", "Host"])
    );
    assert_eq!(view["limits"], serde_json::json!(["ToolchainNotReprobed"]));
    assert_eq!(view["digest"], proof.digest());
    assert!(view["requirements"].is_object());
    assert_eq!(json["token"]["proof_digest"], proof.digest());
    assert!(
        !json.to_string().contains(&"03".repeat(32)),
        "no read hash reaches the client: {json}"
    );
    let plain = simulated(rmc_edit_driver::Effects::empty(), None);
    assert_eq!(
        simulated_wire_view(&plain).unwrap(),
        serde_json::to_value(&plain).unwrap()
    );
    assert!(
        serde_json::to_value(&plain).unwrap()["token"]
            .get("proof_digest")
            .is_none()
    );
}

/// P09 EF2 (review composition finding 3): a consumer claim's closure reaches the client as its
/// summary (claim, kind, regions, surfaces, gaps, census mode and names, counts), never as its
/// file, absence, directory or occurrence lists; a proof without a closure keeps its requirements.
#[test]
fn simulate_wire_view_summarizes_a_consumer_scope_closure() {
    use rmc_graph_model::{NodeId, ProofPlanningMode, ProofReadSet, ProofSnapshot};
    use std::collections::{BTreeMap, BTreeSet};
    let (item, compilation) = (
        NodeId::from_components(&["wire", "item"]),
        NodeId::from_components(&["wire", "compilation"]),
    );
    let (item_json, compilation_json) = (
        serde_json::to_value(item).unwrap(),
        serde_json::to_value(compilation).unwrap(),
    );
    // The closure's own encoding (its types are crate-internal to rmc-edit outside its test support).
    let closure: rmc_edit_driver::ScopeClosure = serde_json::from_value(serde_json::json!({
            "reachability": {"kind": "open", "contexts": [compilation_json], "regions": [{"region": {"Crate": compilation_json}, "file": "src/lib.rs"}],
                "surfaces": ["PublicApi"], "gaps": [], "harness": false, "files": ["src/lib.rs", "src/scope_only.rs"], "absent": ["src/absent_probe.rs"],
                "closure": {"directories": ["src/listed_dir"], "unplanned": ["tools/unplanned_probe.rs"]}},
            "census": {"mode": {"References": {"analyzed_text_allowed": true, "new_name": "renamed"}}, "subjects": [{"node": item_json, "name": "target"}],
                "names": ["target"], "files": ["src/lib.rs", "src/scope_only.rs"], "absent": ["src/absent_probe.rs", "src/census_absent_probe.rs"],
                "occurrences": [{"file": "src/scope_only.rs", "start": 3, "end": 9, "line": 1, "name": "target", "shape": "Plain", "class": "AnalyzedText"}]},
        })).unwrap();
    let mut requirements = rmc_edit_driver::EditProofRequirements {
        consumer_claim: rmc_edit_driver::ConsumerClaim::ApiChange,
        ..Default::default()
    };
    requirements.consumer_scope = rmc_edit_driver::ConsumerScope::Compilations {
        compilations: BTreeSet::from([compilation]),
        open_world: true,
        closure: Some(closure),
    };
    let snapshot = ProofSnapshot {
        graph_id: "g".into(),
        policy_identity: "p".into(),
        planning_mode: ProofPlanningMode::ExplicitInputs,
    };
    let proof = rmc_edit_driver::EditProof {
        requirements,
        reads: ProofReadSet::new(snapshot, BTreeMap::new()),
        session_epoch: 7,
        session_rev: 1,
    };
    let view = serde_json::to_value(proof.wire_summary()).unwrap();
    let scope = &view["requirements"]["consumer_scope"]["Compilations"];
    assert_eq!(
        (
            &view["requirements"]["consumer_claim"],
            &scope["open_world"]
        ),
        (&serde_json::json!("ApiChange"), &serde_json::json!(true))
    );
    assert_eq!(
        scope["closure"],
        serde_json::json!({
            "claim": "ApiChange", "reachability": "open",
            "regions": [{"region": {"Crate": serde_json::to_value(compilation).unwrap()}, "file": "src/lib.rs"}],
            "surfaces": ["PublicApi"], "gaps": [], "harness": false, "contexts": 1,
            "files": 3, "absences": 2, "directories": 1, "occurrences": 1,
            "census": {"mode": {"References": {"analyzed_text_allowed": true, "new_name": "renamed"}}, "names": ["target"], "subjects": 1},
        })
    );
    let text = view.to_string();
    for listed in [
        "scope_only",
        "absent_probe",
        "listed_dir",
        "unplanned_probe",
        "\"start\"",
    ] {
        assert!(
            !text.contains(listed),
            "the wire view lists no closure input ({listed}): {text}"
        );
    }
    let plain = rmc_edit_driver::EditProof {
        requirements: Default::default(),
        ..proof
    };
    assert_eq!(
        serde_json::to_value(plain.wire_summary()).unwrap()["requirements"],
        serde_json::to_value(&plain.requirements).unwrap()
    );
}
