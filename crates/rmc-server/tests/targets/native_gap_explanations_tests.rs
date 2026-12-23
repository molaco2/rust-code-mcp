// P00/S01: call-list paging is not a semantic completeness proof.

use std::fs;

use rmc_graph_build::native::{build_declaration_graph, plan_workspace};
use rmc_graph_store::{
    GRAPH_NATIVE_EXTRACTION_POLICY_ID, GRAPH_NATIVE_EXTRACTOR_VERSION, compute_fingerprint,
    persist_sealed_graph,
};
use rmc_runtime::RuntimeState;
#[cfg(feature = "rust-edit")]
use rmc_tools_lifecycle::edit::simulate_edit;
#[cfg(feature = "rust-edit")]
use rmc_tools_lifecycle::edit_params::{
    EditOp, ParameterChangeDto, SignatureCallsitePolicyDto, SimulateEditParams, VerbTargetDto,
};
use rmc_tools_observe::observe::observe;
#[cfg(feature = "rust-edit")]
use rmc_tools_params_request::CallListParam;
use rmc_tools_params_request::{
    NavigationTargetParams, ObserveParams, ObserveRequest, ReadViewOptionsParams, ShowCallersParams,
};
use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
use serde_json::Value;

struct Fixture {
    runtime: RuntimeState,
    workspace: tempfile::TempDir,
    _artifacts: tempfile::TempDir,
}

impl Fixture {
    fn new(source: &str) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        fs::write(
            workspace.path().join("Cargo.toml"),
            "[package]\nname='native-gap-explanations'\nversion='0.1.0'\nedition='2021'\n[lib]\ntest=false\ndoctest=false\n",
        )
        .unwrap();
        fs::create_dir(workspace.path().join("src")).unwrap();
        fs::write(workspace.path().join("src/lib.rs"), source).unwrap();
        let workspace_fs = WorkspaceRoot::open(workspace.path()).unwrap().handle();
        let plan = plan_workspace(&workspace_fs).unwrap();
        let graph = build_declaration_graph(&workspace_fs, &plan).unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let runtime =
            RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(artifacts.path()).unwrap())
                .unwrap();
        let store = runtime.workspace_graph_store(&workspace_fs).unwrap();
        let toolchain = rmc_graph_build::live_toolchain_identity_with_options(
            &workspace_fs,
            &rmc_graph_build::BuildOptions::legacy_cargo(),
        )
        .unwrap();
        persist_sealed_graph(
            &store,
            &compute_fingerprint(&workspace_fs).unwrap(),
            &graph,
            GRAPH_NATIVE_EXTRACTOR_VERSION,
            &toolchain,
            GRAPH_NATIVE_EXTRACTION_POLICY_ID,
        )
        .unwrap();
        Self {
            runtime,
            workspace,
            _artifacts: artifacts,
        }
    }

    fn callers(&self, item: &str) -> ShowCallersParams {
        ShowCallersParams {
            target: NavigationTargetParams {
                qualified_name: Some(format!("native_gap_explanations::{item}")),
                file: None,
                byte_start: None,
                byte_end: None,
                line_start: None,
                line_end: None,
                node_id: None,
            },
            depth: Some(1),
            budget: None,
            allow_stale_snapshot: None,
            cursor: None,
            list: None,
            offset: None,
            limit: None,
            caller_target_kinds: None,
            callee_target_kinds: None,
            caller_crate: None,
            include_references: None,
            view_options: ReadViewOptionsParams::default(),
        }
    }

    /// [`Self::callers`] with `debug: true`. On-point slice 6b (changed on purpose; report section
    /// 11, cut 9): the proof flags and the gap explanations are its internal accounting.
    #[cfg(feature = "rust-edit")]
    fn debug_callers(&self, item: &str) -> ShowCallersParams {
        let mut params = self.callers(item);
        params.view_options.debug = Some(true);
        params
    }

    async fn report(&self, params: ShowCallersParams) -> Value {
        let result = observe(
            ObserveParams {
                workspace: self.workspace.path().display().to_string(),
                request: ObserveRequest::ShowCallers(params),
            },
            &self.runtime,
        )
        .await
        .unwrap();
        assert_ne!(result.is_error, Some(true));
        serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap()
    }
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn empty_candidate_gap_explains_calls_and_edit_refusal_without_hiding_direct_calls() {
    let source = "pub fn direct() {}\npub fn mixed(left: i32, right: i32) -> i32 { direct(); left + right }\n";
    let fixture = Fixture::new(source);
    let report = fixture.report(fixture.debug_callers("mixed")).await;
    let calls = &report["callgraph"];
    assert_eq!(calls["callees_total"], 1);
    assert!(
        calls.get("callees_truncated").is_none(),
        "a complete list has no block"
    );
    assert_eq!(
        calls["callees"][0]["callee_qualified_name"],
        "native_gap_explanations::direct"
    );
    // On-point slice 6b (changed on purpose; lean call site): a direct call has no
    // `reference_kind`.
    assert!(calls["callees"][0].get("reference_kind").is_none());
    let coverage = &calls["semantic_coverage"];
    assert_eq!(coverage["scope"], "focal_node");
    assert_eq!(coverage["capability"], "calls");
    assert_eq!(coverage["state"], "incomplete");
    assert_eq!(coverage["complete_calls_proof"], false);
    assert_eq!(
        coverage["proof_required_edits"],
        "refused_without_complete_calls_coverage"
    );
    assert_eq!(coverage["refusal_code"], "incomplete_coverage");
    assert!(
        coverage.get("gaps_truncated").is_none(),
        "a complete list has no block"
    );
    assert_eq!(coverage["gaps"].as_array().map(Vec::len), Some(1));
    let gap = &coverage["gaps"][0];
    assert_eq!(gap["reason"], "unsupported_inference");
    assert_eq!(gap["explanation"], "The call target could not be proved.");
    // On-point slice 6b (changed on purpose): a gap with no candidate has no `candidate_count`,
    // and a gap with lines has no byte span (its line, 2, the line of `+`, is checked below).
    assert!(gap.get("candidate_count").is_none(), "{gap:#}");
    assert_eq!(gap["file"], "src/lib.rs");
    assert!(gap.get("snapshot_span").is_none(), "{gap:#}");
    assert!(gap.get("target").is_none());
    assert!(gap.get("candidates").is_none());
    // `debug: true` shows the internal ids; the default report keeps them hidden.
    let lean = fixture.report(fixture.callers("mixed")).await;
    assert!(
        lean["focal_node"].get("id").is_none(),
        "gap reporting keeps default ids hidden"
    );

    // Run a real stateless dry edit against the same published snapshot.
    // The server must send the missing proof as refusal data, not a fault.
    let edit = simulate_edit(
        &fixture.runtime,
        SimulateEditParams::check(
            fixture.workspace.path().display().to_string(),
            EditOp::ModifyParameters {
                target: VerbTargetDto::Qualified {
                    path: "native_gap_explanations::mixed".into(),
                },
                change: ParameterChangeDto::Reorder {
                    order: vec!["right".into(), "left".into()],
                },
                callsite_policy: SignatureCallsitePolicyDto::Rewrite,
            },
            0,
            20,
        ),
    )
    .await
    .expect("a missing call proof must be refusal data, not an MCP fault");
    assert_ne!(edit.is_error, Some(true));
    let edit: Value = serde_json::from_str(&edit.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(edit["outcome"], "refused");
    assert_eq!(edit["refusal"]["code"], coverage["refusal_code"]);
    assert_eq!(edit["refusal"]["stage"], "plan");
    assert!(
        edit["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("the calls of")
    );

    let direct = fixture.report(fixture.debug_callers("direct")).await;
    assert_eq!(
        direct["callgraph"]["semantic_coverage"]["state"],
        "complete"
    );
    assert_eq!(
        direct["callgraph"]["semantic_coverage"]["complete_calls_proof"],
        true
    );
    assert!(
        direct["callgraph"]["semantic_coverage"]
            .get("refusal_code")
            .is_none()
    );
    assert_eq!(
        direct["callgraph"]["callers"][0]["caller_qualified_name"],
        "native_gap_explanations::mixed"
    );

    let mut page = fixture.debug_callers("mixed");
    page.list = Some(CallListParam::Callees);
    page.offset = Some(1);
    page.limit = Some(1);
    let paged = fixture.report(page).await;
    assert_eq!(paged["callgraph"]["callees"], serde_json::json!([]));
    assert_eq!(
        &paged["callgraph"]["semantic_coverage"], coverage,
        "list pages never erase semantic gaps"
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.path().join("src/lib.rs")).unwrap(),
        source
    );

    fs::write(
        fixture.workspace.path().join("src/lib.rs"),
        "pub fn direct() {}\npub fn mixed(left: i32, _right: i32) -> i32 { direct(); left }\n",
    )
    .unwrap();
    let mut stale = fixture.debug_callers("mixed");
    stale.allow_stale_snapshot = Some(true);
    let stale = fixture.report(stale).await;
    assert_eq!(
        without_lines(&stale["callgraph"]["semantic_coverage"]),
        without_lines(coverage),
        "allowed stale reads must explain the held snapshot, not reparse live files"
    );
    // The lines come from the checked live text: the fresh read has them, and the stale read
    // has none, because the file no longer matches the snapshot.
    assert_eq!(coverage["gaps"][0]["line_start"], 2, "{coverage:#}");
    assert!(
        stale["callgraph"]["semantic_coverage"]["gaps"][0]
            .get("line_start")
            .is_none(),
        "{stale:#}"
    );
}

/// `value` without the `line_start` and `line_end` members that the response adds from the
/// live text, and without the byte span that a gap gives only when it has no line (on-point
/// slice 6b, changed on purpose).
#[cfg(feature = "rust-edit")]
fn without_lines(value: &Value) -> Value {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(object) => {
                object.remove("line_start");
                object.remove("line_end");
                object.remove("snapshot_span");
                object.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut value = value.clone();
    strip(&mut value);
    value
}

#[tokio::test]
async fn call_gap_reasons_are_bounded_separately_from_call_list_paging() {
    let mut source =
        "pub fn direct() {}\npub fn mixed(left: i32, right: i32) { direct();\n".to_string();
    for _ in 0..20 {
        source.push_str("let _ = left + right;\n");
    }
    source.push_str("}\n");
    let fixture = Fixture::new(&source);
    let report = fixture.report(fixture.callers("mixed")).await;
    let calls = &report["callgraph"];
    assert_eq!(calls["callees_total"], 1);
    assert!(
        calls.get("callees_truncated").is_none(),
        "a complete list has no block"
    );
    let coverage = &calls["semantic_coverage"];
    assert_eq!(coverage["state"], "incomplete");
    // On-point slice 1 (proposal 7.6.3): the cut gap list says that its cap is fixed.
    assert_eq!(
        coverage["gaps_truncated"],
        serde_json::json!({
            "returned": 12,
            "total": 20,
            "truncated": true,
            "hint": "fixed cap: the first 12 gaps by file and span; total counts all",
        })
    );
    let gaps = coverage["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 12);
    // On-point slice 6b (changed on purpose): a gap with no candidate has no `candidate_count`.
    assert!(gaps.iter().all(|gap| gap.get("candidate_count").is_none()));
    assert!(
        gaps.iter()
            .all(|gap| gap["reason"] == "unsupported_inference")
    );
}
