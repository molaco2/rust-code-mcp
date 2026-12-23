use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use rmc_graph_build::native::{CompilationDomain, PlanningProcessObserver};
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceOwnership, SourceRootInput,
    UnitInputSet, UnitInputs,
};
use rmc_graph_build::{BuildOptions, UnitPlanSource};
use rmc_graph_model::{CoverageKey, CoverageState, NodeId, SemanticCapability};
use rmc_graph_query::semantic_facts::SemanticReadLimits;
use rmc_graph_query::{SnapshotCallsExt, SnapshotSemanticFactsExt};
use rmc_graph_store::{OpenedSnapshot, open_current};
use rmc_runtime::RuntimeState;
use rmc_tools_common::native_fact_reads::{
    read_calls, read_census, read_node, wire_for_test as wire,
};
use rmc_tools_common::response_shape::RenderPolicy;
use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MIXED: &str = "#![no_implicit_prelude]\npub fn direct() {}\npub fn mixed(left: i32, right: i32, callback: fn()) { direct(); callback(); let _ = direct; let _ = left + right; }\npub struct Thing;\nimpl Thing { pub fn value() -> i32 { 1 } }\nmacro_rules! make { () => { pub fn made() { crate::direct(); } }; }\nmake!();\n";

struct Fixture {
    directory: tempfile::TempDir,
    runtime: RuntimeState,
    workspace: rmc_workspace_fs::WorkspaceFs,
}

/// The one exact supplied unit of `source` under `workspace_path`.
fn fixture_inputs(workspace_path: &std::path::Path, source: &str) -> UnitInputSet {
    UnitInputSet {
        schema: 1,
        producer: ProducerIdentity {
            producer: "native-fact-reads-v1".into(),
            compiler: "supplied-compiler-v1".into(),
            bridge: "supplied-bridge-v1".into(),
        },
        host_triple: "fixture-target".into(),
        target_triple: "fixture-target".into(),
        source_roots: vec![SourceRootInput {
            id: "workspace".into(),
            path: workspace_path.display().to_string(),
            ownership: SourceOwnership::Workspace,
        }],
        units: vec![UnitInputs {
            external_aliases: Default::default(),
            cfg_profile: None,
            external_names: Default::default(),
            id: "fixture".into(),
            package_id: "fixture@1".into(),
            package_name: "fixture".into(),
            crate_name: "fixture".into(),
            target_name: "fixture".into(),
            target_kind: "lib".into(),
            source_root: "workspace".into(),
            root: "src/lib.rs".into(),
            edition: "2021".into(),
            target_triple: "fixture-target".into(),
            domain: CompilationDomain::Target,
            cfg: BTreeSet::new(),
            cfg_completeness: InputCompleteness::Complete,
            features: BTreeSet::new(),
            check_cfg: BTreeSet::new(),
            semantic_options: BTreeMap::new(),
            dependency_aliases: BTreeMap::new(),
            sources: BTreeMap::from([(
                "src/lib.rs".into(),
                Sha256::digest(source.as_bytes()).into(),
            )]),
            discovery: Vec::new(),
            generated: GeneratedInputs {
                completeness: InputCompleteness::Complete,
                ..Default::default()
            },
        }],
        declared_digest: None,
        cfg_profiles: Default::default(),
        external_packages: Default::default(),
    }
}

impl Fixture {
    fn new(source: &str) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let workspace_path = directory.path().join("workspace");
        let artifacts_path = directory.path().join("artifacts");
        std::fs::create_dir_all(workspace_path.join("src"))?;
        std::fs::create_dir(&artifacts_path)?;
        // No Cargo.toml: this exact supplied unit must never use Cargo discovery.
        std::fs::write(workspace_path.join("src/lib.rs"), source)?;
        let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
        let inputs = fixture_inputs(&workspace_path, source);
        let options = BuildOptions {
            plan_source: UnitPlanSource::Explicit(inputs),
            ..Default::default()
        };
        let runtime = RuntimeState::standalone_with_build_options(
            ArtifactRoot::open(&artifacts_path)?,
            options.clone(),
        )?;
        let observer = PlanningProcessObserver::install(true);
        let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
        runtime.build_graph_snapshot(&workspace, options)?;
        assert_eq!(observer.attempts(), 0);
        assert_eq!(store_guard.attempts(), 0);
        Ok(Self {
            directory,
            runtime,
            workspace,
        })
    }

    fn snapshot(&self) -> Result<OpenedSnapshot> {
        open_current(&self.runtime.workspace_graph_store(&self.workspace)?)?
            .ok_or_else(|| anyhow::anyhow!("missing native snapshot"))
    }

    #[cfg(feature = "rust-edit")]
    fn source_path(&self) -> std::path::PathBuf {
        self.directory.path().join("workspace/src/lib.rs")
    }
}

/// Parse a finalized envelope-v2 tool result and merge `data` into the top-level object so
/// assertions can read hoisted slots (`status`, `diagnostics`, `page`) and payload fields uniformly.
fn flatten_v2_envelope(result: &rmcp::model::CallToolResult) -> Result<Value> {
    let mut env: Value =
        serde_json::from_str(&result.content[0].as_text().expect("JSON text").text)?;
    assert_eq!(env["v"], 2, "expected envelope v2: {env:#}");
    let data = env
        .as_object_mut()
        .expect("envelope object")
        .remove("data")
        .expect("envelope data");
    if let Value::Object(fields) = data {
        let root = env.as_object_mut().expect("envelope object");
        for (key, value) in fields {
            root.entry(key).or_insert(value);
        }
    }
    Ok(env)
}

/// `show_callers` with the focal node's own `semantic_facts` (`include_coverage`), which these
/// tests read. On-point slice 6b (changed on purpose): the typed call sites and the census hash
/// lists are the internal accounting of `debug: true` (or `detail: debug`), so the call asks for it.
async fn observe(fixture: &Fixture, name: &str, limit: Option<usize>) -> Result<Value> {
    let params = serde_json::from_value(json!({
        "workspace": fixture.directory.path().join("workspace").display().to_string(),
        "request": {"lens": "show_callers", "params": {
            "qualified_name": name,
            "callsite_limit": limit, "include_coverage": true, "debug": true}}}))?;
    let result = rmc_tools_observe::observe::observe(params, &fixture.runtime).await?;
    flatten_v2_envelope(&result)
}

/// A discover call whose rows keep their own `semantic_facts` (`include_coverage`).
async fn discover(fixture: &Fixture, name: &str, summary: bool, signature: bool) -> Result<Value> {
    discover_with(fixture, name, summary, signature, true).await
}

async fn discover_with(
    fixture: &Fixture,
    name: &str,
    summary: bool,
    signature: bool,
    include_coverage: bool,
) -> Result<Value> {
    let request = if signature {
        json!({"mode":"by_signature","params":{"scope":{"crate_name":"fixture"}}})
    } else {
        json!({"mode":"lookup","params":{"name":name}})
    };
    let params = serde_json::from_value(
        json!({"workspace": fixture.directory.path().join("workspace").display().to_string(),
        "request": request, "summary": summary, "include_coverage": include_coverage}),
    )?;
    let result = rmc_tools_discover::discover::discover(
        params,
        &fixture.runtime,
        fixture.runtime.workspace_locks(),
        None,
    )
    .await?;
    flatten_v2_envelope(&result)
}

/// 06.36: a trait call's record names the trait method it calls through,
/// with that method's substitutions, apart from its target; a caller-bound
/// call is not a proved static call, and its implementations stay open with
/// a named open-dispatch gap. The production policy keeps the trait-call
/// families in comparison mode (review F1): the runtime's snapshot has only
/// the site's named gap, so the record is read from a build under a
/// test-only policy that promotes them.
#[tokio::test]
async fn observe_native_fact_reads_name_the_trait_method_apart() -> Result<()> {
    use rmc_graph_build::promotion::{PromotionPolicy, TraitCallFamily};
    let source = "#![no_implicit_prelude]\npub trait Shape { fn area(&self) -> i32; }\npub fn generic<T: Shape>(value: &T) -> i32 { value.area() }\n";
    let fixture = Fixture::new(source)?;
    let result = observe(&fixture, "fixture::generic", None).await?;
    let sites = result["callgraph"]["typed_calls"]["outgoing"]["sites"]
        .as_array()
        .expect("typed calls");
    assert!(
        sites
            .iter()
            .all(|site| site["trait_method"].is_null() && site["dispatch"] != "TraitBound"),
        "{sites:?}"
    );
    assert!(
        sites.iter().any(|site| site["dispatch"] == "Unresolved"
            && site["gaps"].as_array().is_some_and(|gaps| !gaps.is_empty())),
        "{sites:?}"
    );

    let plan = rmc_graph_build::native::plan_from_unit_inputs(
        &fixture.workspace,
        &fixture_inputs(&fixture.directory.path().join("workspace"), source),
    )?;
    let (graph, _) = rmc_graph_build::native::build_declaration_graph_with_policy(
        &fixture.workspace,
        &plan,
        None,
        rmc_graph_build::native::DEFAULT_NATIVE_LIMITS.start()?,
        PromotionPolicy::first_slice().with_trait_calls(TraitCallFamily::ALL),
    )?;
    let artifacts = tempfile::tempdir()?;
    let store =
        rmc_graph_store::GraphStoreRoot::new(ArtifactRoot::open(artifacts.path())?.handle())?
            .for_workspace(&fixture.workspace)?;
    rmc_graph_store::persist_sealed_graph(
        &store,
        &rmc_graph_store::compute_fingerprint(&fixture.workspace)?,
        &graph,
        rmc_graph_store::GRAPH_NATIVE_EXTRACTOR_VERSION,
        "trait-call-render",
        rmc_graph_store::GRAPH_NATIVE_EXTRACTION_POLICY_ID,
    )?;
    let snapshot =
        open_current(&store)?.ok_or_else(|| anyhow::anyhow!("missing promoted snapshot"))?;
    let generic = graph
        .nodes()
        .values()
        .find(|node| node.qualified_name == "fixture::generic")
        .expect("caller")
        .id;
    let calls = read_calls(
        &snapshot,
        generic,
        SemanticReadLimits::default(),
        &RenderPolicy::default(),
        false,
        None,
        (None, None),
    )?;
    let sites = calls["sites"].as_array().expect("typed calls");
    let site = sites
        .iter()
        .find(|site| site["dispatch"] == "TraitBound")
        .expect("a trait-bound record");
    assert_eq!(
        site["trait_method"]["target"]["qualified_name"],
        "fixture::Shape::area"
    );
    assert_eq!(site["trait_method"]["target"], site["target"]);
    assert_eq!(site["trait_method"]["substitutions"], site["substitutions"]);
    assert_eq!(
        site["trait_method"]["substitutions"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "`Self` first"
    );
    assert_eq!(site["confidence"], "NonStatic");
    assert_eq!(site["completeness"], "Unknown");
    assert_eq!(site["proof"]["state"], "Proved");
    assert!(
        site["gaps"]
            .as_array()
            .is_some_and(|gaps| gaps.len() == 1 && gaps[0]["reason"] == "dynamic_dispatch"),
        "{site}"
    );
    Ok(())
}

#[tokio::test]
async fn observe_native_fact_reads_keep_nonstatic_calls_and_census() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let result = observe(&fixture, "fixture::mixed", None).await?;
    let calls = &result["callgraph"]["typed_calls"]["outgoing"];
    let sites = calls["sites"].as_array().expect("typed calls");
    assert!(
        sites
            .iter()
            .any(|site| site["dispatch"] == "Static" && site["proof"]["state"] == "Proved")
    );
    assert!(sites.iter().any(|site| site["dispatch"] != "Static"));
    assert!(
        result["callgraph"]["semantic_coverage"]["scope_accounting"].is_null(),
        "no node census may be invented from source evidence"
    );
    assert_eq!(
        result["callgraph"]["semantic_coverage"]["accounting_available"],
        false
    );
    let source = result["focal_node"]["semantic_facts"]["source_coverage"]
        .as_array()
        .expect("source coverage")
        .iter()
        .find(|row| row["scope"]["kind"] == "source_file" && row["capability"] == "calls")
        .expect("separate exact SourceFile Calls scope");
    assert!(
        source["scope_accounting"]["expected_site_count"]
            .as_u64()
            .is_some_and(|count| count > 0)
    );
    // The census of the claim's own SourceFile scope: the claim names the scope once.
    assert_eq!(source["scope"]["kind"], "source_file");
    assert!(
        source["scope_accounting"].get("scope").is_none(),
        "{source:#}"
    );
    assert_eq!(
        source["scope_accounting"]["expected_site_count"],
        source["scope_accounting"]["accounted_site_count"]
    );
    let callers = observe(&fixture, "fixture::direct", None).await?;
    let incoming = callers["callgraph"]["typed_calls"]["incoming"]["legacy_records"]
        .as_array()
        .expect("incoming evidence");
    assert!(
        incoming
            .iter()
            .any(|row| row["confidence"] == "ProvedStatic")
    );
    assert!(
        incoming
            .iter()
            .any(|row| row["confidence"] == "UnprovedReference")
    );
    let generated = observe(&fixture, "fixture::made", None).await?;
    let origins = generated["focal_node"]["semantic_facts"]["origins"]
        .as_array()
        .expect("generated origins");
    assert!(!origins.is_empty());
    assert!(origins.iter().all(|row| row["read_only"] == true));
    Ok(())
}

#[tokio::test]
async fn observe_native_fact_reads_cap_sites_and_keep_named_gaps() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let result = observe(&fixture, "fixture::mixed", Some(1)).await?;
    let calls = &result["callgraph"]["typed_calls"]["outgoing"];
    assert_eq!(calls["returned"], 1);
    assert_eq!(calls["truncated"], true);
    assert_eq!(
        result["callgraph"]["semantic_coverage"]["state"],
        "incomplete"
    );
    assert!(
        !result["callgraph"]["semantic_coverage"]["gaps"]
            .as_array()
            .expect("named gaps")
            .is_empty()
    );
    assert!(result["callgraph"]["semantic_coverage"]["scope_accounting"].is_null());
    assert!(
        result["focal_node"]["semantic_facts"]["source_coverage"]
            .as_array()
            .expect("source coverage")
            .iter()
            .any(|row| row["scope"]["kind"] == "source_file"
                && row["capability"] == "calls"
                && row["scope_accounting"]["expected_site_count"]
                    .as_u64()
                    .is_some_and(|count| count > 0))
    );
    let snapshot = fixture.snapshot()?;
    let caller = snapshot
        .lookup_by_qualified_name("fixture::mixed")?
        .expect("caller")
        .0;
    let limited = read_node(
        &snapshot,
        caller,
        SemanticReadLimits {
            max_rows: 1,
            ..Default::default()
        },
        &RenderPolicy::default(),
        false,
    )?;
    assert_eq!(limited["reason"], "read_limit");
    assert_eq!(limited["truncated"], true);
    assert!(limited["scope_accounting"].is_null());
    assert!(
        !snapshot.calls_from(caller)?.is_empty(),
        "additive typed limits do not remove legacy calls"
    );
    let origin = snapshot
        .node_semantic_facts(caller, SemanticReadLimits::default())?
        .origins[0]
        .origin
        .clone();
    assert!(
        read_census(
            &snapshot,
            &CoverageKey::new(
                rmc_graph_model::ResolutionScope::SourceFile {
                    file: origin.file,
                    compilation: origin.compilation
                },
                SemanticCapability::Calls
            ),
            &RenderPolicy::default()
        )?
        .is_object(),
        "unrelated typed limits cannot hide the separately scoped source Calls census"
    );
    Ok(())
}

/// Output-7 step 10, through `observe`: by default `typed_calls` gives its one input scope as a
/// key and a site count, and no legacy records (only their count). A callees page keeps only the
/// outgoing sites of its rows, and its status is the status of the unpaged view.
#[tokio::test]
async fn observe_show_callers_sends_one_input_scope_and_pages_its_typed_sites() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let directory = fixture
        .directory
        .path()
        .join("workspace")
        .display()
        .to_string();
    let call = |params: Value| {
        let runtime = &fixture.runtime;
        let workspace = directory.clone();
        async move {
            let params = serde_json::from_value(
                json!({"workspace": workspace, "request": {"lens": "show_callers", "params": params}}),
            )?;
            let result = rmc_tools_observe::observe::observe(params, runtime).await?;
            flatten_v2_envelope(&result)
        }
    };
    // On-point slice 6b (changed on purpose; report section 11, cut 10): the typed call sites are
    // the internal accounting of `debug: true` or `detail: debug`; a plain call has none.
    let plain = call(json!({"qualified_name": "fixture::mixed"})).await?;
    assert!(plain["callgraph"].get("typed_calls").is_none(), "{plain:#}");
    let default = call(json!({"qualified_name": "fixture::mixed", "debug": true})).await?;
    let typed = &default["callgraph"]["typed_calls"];
    let sites = typed["outgoing"]["sites"].as_array().expect("typed sites");
    assert!(sites.len() > 1, "{typed:#}");
    let entries = typed["input_scopes"]["entries"]
        .as_array()
        .expect("one table");
    assert_eq!(entries.len(), 1, "{typed:#}");
    assert!(entries[0].get("config").is_none(), "{typed:#}");
    assert!(
        sites
            .iter()
            .all(|site| site["origin"].get("input_scope").is_none())
    );
    assert!(
        typed["outgoing"].get("legacy_records").is_none(),
        "{typed:#}"
    );
    assert!(
        typed["outgoing"]["legacy_record_count"]
            .as_u64()
            .is_some_and(|count| count > 0)
    );

    let paged = call(json!({"qualified_name": "fixture::mixed",
        "list": "callees", "limit": 1, "debug": true}))
    .await?;
    let typed = &paged["callgraph"]["typed_calls"];
    assert!(typed.get("incoming").is_none(), "{typed:#}");
    let page_sites = typed["outgoing"]["sites"].as_array().expect("page sites");
    assert!(page_sites.len() <= sites.len(), "{typed:#}");
    assert_eq!(typed["outgoing"]["returned"], page_sites.len());
    assert_eq!(
        paged["callgraph"]["callees"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(paged["status"], default["status"]);
    // A page after the last row lists no row, so it has no typed site: a site that no row lists is
    // on the first page only.
    let rows = default["callgraph"]["callees_page"]["total"]
        .as_u64()
        .or_else(|| {
            default["callgraph"]["callees"]
                .as_array()
                .map(|rows| rows.len() as u64)
        })
        .expect("callee total");
    let end = call(json!({"qualified_name": "fixture::mixed",
        "list": "callees", "offset": rows, "limit": 1, "debug": true}))
    .await?;
    let typed = &end["callgraph"]["typed_calls"];
    assert_eq!(
        typed["outgoing"]["sites"].as_array().map(Vec::len),
        Some(0),
        "{typed:#}"
    );
    assert!(typed.get("input_scopes").is_none(), "{typed:#}");

    let debug = call(json!({"qualified_name": "fixture::mixed", "detail": "debug"})).await?;
    let typed = &debug["callgraph"]["typed_calls"];
    assert!(
        typed["input_scopes"]["entries"][0]["config"].is_object(),
        "{typed:#}"
    );
    assert!(typed["outgoing"]["legacy_records"].is_array(), "{typed:#}");
    Ok(())
}

#[tokio::test]
async fn observe_native_fact_reads_missing_accounting_stays_unavailable() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let snapshot = fixture.snapshot()?;
    let nodes = snapshot.read_txn()?.nodes()?.collect::<Result<Vec<_>>>()?;
    let root = nodes
        .iter()
        .find(|(_, node)| {
            node.kind == rmc_graph_model::NodeKind::Module && node.qualified_name == "fixture"
        })
        .expect("real fixture root module")
        .0;
    let workspace = nodes
        .iter()
        .find(|(_, node)| node.kind == rmc_graph_model::NodeKind::Workspace)
        .expect("real workspace node")
        .0;
    let state_name = |state: Option<&CoverageState>| match state {
        Some(CoverageState::Complete) => "complete",
        Some(CoverageState::NotApplicable) => "not_applicable",
        Some(CoverageState::Incomplete { .. }) => "incomplete",
        None => "unavailable",
    };
    let raw = snapshot.node_semantic_facts(root, SemanticReadLimits::default())?;
    assert!(
        raw.coverage
            .iter()
            .any(|row| row.key.capability == SemanticCapability::Bindings
                && row.state == Some(CoverageState::Complete)),
        "checked root module binding traversal earns raw Complete"
    );
    let facts = read_node(
        &snapshot,
        root,
        SemanticReadLimits::default(),
        &RenderPolicy::default(),
        false,
    )?;
    assert_eq!(
        facts["coverage"].as_array().expect("coverage").len(),
        raw.coverage.len()
    );
    for (stored, rendered) in raw
        .coverage
        .iter()
        .zip(facts["coverage"].as_array().expect("coverage"))
    {
        assert_eq!(rendered["capability"], wire(&stored.key.capability)?);
        assert_eq!(rendered["state"], state_name(stored.state.as_ref()));
        assert_eq!(rendered["accounting_available"], false);
        assert!(rendered["scope_accounting"].is_null());
    }
    let coverage = rmc_tools_observe::observe::native_call_coverage_for_test(&snapshot, root)?;
    let calls = raw
        .coverage
        .iter()
        .find(|row| row.key.capability == SemanticCapability::Calls)
        .expect("raw Calls state");
    assert_eq!(coverage["state"], state_name(calls.state.as_ref()));
    assert_eq!(
        coverage["complete_calls_proof"],
        matches!(
            calls.state,
            Some(CoverageState::Complete | CoverageState::NotApplicable)
        )
    );
    assert_eq!(coverage["proof_source"], "stored_coverage_state");
    assert_eq!(coverage["census_proof_complete"], false);
    assert_eq!(coverage["accounting_available"], false);
    assert!(coverage["scope_accounting"].is_null());
    let workspace_raw = snapshot.node_semantic_facts(workspace, SemanticReadLimits::default())?;
    let bindings = workspace_raw
        .coverage
        .iter()
        .find(|row| row.key.capability == SemanticCapability::Bindings)
        .expect("workspace Bindings read");
    assert!(
        bindings.state.is_none(),
        "workspace Bindings has no blanket Complete seed"
    );
    let workspace_facts = read_node(
        &snapshot,
        workspace,
        SemanticReadLimits::default(),
        &RenderPolicy::default(),
        false,
    )?;
    let binding_capability = wire(&SemanticCapability::Bindings)?;
    let bindings = workspace_facts["coverage"]
        .as_array()
        .expect("workspace coverage")
        .iter()
        .find(|row| row["capability"] == binding_capability)
        .expect("rendered workspace Bindings");
    assert_eq!(bindings["state"], "unavailable");
    assert_eq!(bindings["accounting_available"], false);
    assert!(bindings["scope_accounting"].is_null());
    let unknown = NodeId::from_raw_bytes([231; 32]);
    let facts = read_node(
        &snapshot,
        unknown,
        SemanticReadLimits::default(),
        &RenderPolicy::default(),
        false,
    )?;
    for row in facts["coverage"].as_array().expect("coverage") {
        assert_eq!(row["state"], "unavailable");
        assert_eq!(row["accounting_available"], false);
        assert!(row["scope_accounting"].is_null());
    }
    assert!(
        read_census(
            &snapshot,
            &CoverageKey::new(
                rmc_graph_model::ResolutionScope::SemanticNode(unknown),
                SemanticCapability::Calls
            ),
            &RenderPolicy::default()
        )?
        .is_null()
    );
    Ok(())
}

#[tokio::test]
async fn discover_native_fact_reads_prefer_typed_signature_and_impl_membership() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let result = discover(&fixture, "fixture::Thing", false, false).await?;
    let facts = &result["candidates"][0]["semantic_facts"];
    assert!(facts["inherent_impls"].is_object());
    assert!(
        !facts["inherent_impls"]["members"]
            .as_array()
            .expect("impl members")
            .is_empty()
    );
    let signature = discover(&fixture, "", false, true).await?;
    let row = signature["candidates"]
        .as_array()
        .expect("functions")
        .iter()
        .find(|row| row["qualified_name"] == "fixture::mixed")
        .expect("typed mixed signature");
    // The row gives the one-line signature; its structured form is the typed signature of the
    // facts, which include_coverage sends.
    assert!(row["signature"].is_string(), "{row:#}");
    assert!(
        row["semantic_facts"]["typed_signature"].is_object(),
        "{row:#}"
    );
    assert!(
        !row["semantic_facts"]["types"]
            .as_array()
            .expect("bound types")
            .is_empty()
    );
    let snapshot = fixture.snapshot()?;
    let target = snapshot
        .lookup_by_qualified_name("fixture::mixed")?
        .expect("mixed")
        .0;
    let mut signature = snapshot
        .node_semantic_facts(target, SemanticReadLimits::default())?
        .typed_signature
        .expect("signature")
        .signature
        .signature;
    signature.value.inputs = vec![signature.value.inputs[0]; 32];
    assert_eq!(
        wire(&signature)?["value"]["inputs"]
            .as_array()
            .expect("32 type inputs stay an array")
            .len(),
        32
    );
    Ok(())
}

/// The default response keeps the fail-closed evidence (output-7 step 9): the rows carry no
/// `semantic_facts`, and one `summary.coverage` block gives the revision, every coverage state of
/// the row, every gap reason, and every unmatched census, with or without `summary`.
/// `include_coverage` brings the per-row block back, without the parts that copy the summary.
#[tokio::test]
async fn discover_native_fact_reads_summary_keeps_revision_and_census() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let default = discover_with(&fixture, "fixture::mixed", false, false, false).await?;
    let summary = discover_with(&fixture, "fixture::mixed", true, false, false).await?;
    let full = discover(&fixture, "fixture::mixed", false, false).await?;
    let with_facts = discover(&fixture, "fixture::mixed", true, false).await?;
    let full_facts = &full["candidates"][0]["semantic_facts"];
    assert!(full_facts.is_object(), "{full:#}");
    assert!(full_facts.get("snapshot").is_none(), "{full_facts:#}");
    assert!(
        full_facts.get("source_revision").is_none(),
        "{full_facts:#}"
    );

    for response in [&default, &summary] {
        assert!(
            response["candidates"][0].get("semantic_facts").is_none(),
            "{response:#}"
        );
    }
    assert_eq!(default["status"], full["status"]);
    assert_eq!(default["diagnostics"], full["diagnostics"]);
    // Final-review `03/I-3` / `01/I-11`: an exact lookup hit has `status.complete: true`, so
    // without `include_coverage` the contradictory all-capabilities coverage one-liner is omitted;
    // `include_coverage: true` returns the full `summary.coverage` block checked below.
    assert!(
        default["summary"].get("coverage").is_none(),
        "complete default lookup must omit contradictory coverage one-liner: {default:#}"
    );
    assert!(
        summary["summary"].get("coverage").is_none(),
        "complete summary lookup must omit contradictory coverage one-liner: {summary:#}"
    );
    let coverage = &full["summary"]["coverage"];
    assert_eq!(coverage["rows"], json!(1), "{coverage:#}");
    assert!(
        coverage["row_claim_gaps"]
            .as_u64()
            .is_some_and(|gaps| gaps >= 1),
        "{coverage:#}"
    );
    let label = |value: &Value| match value {
        Value::String(label) => label.clone(),
        Value::Object(object) => object.keys().next().cloned().expect("tagged label"),
        other => other.to_string(),
    };
    // On-point slice 6b (changed on purpose; report section 12, "shorten to item-level facts"):
    // a row gives its own claims; the claims of its whole file stay in the summary block
    // (`source_file`), and a claim's census is accounting, not sent.
    assert!(
        full_facts.get("source_coverage").is_none(),
        "{full_facts:#}"
    );
    assert!(coverage["source_file"].is_object(), "{coverage:#}");
    let mut incomplete_seen = 0;
    for (section, rows) in [("node", &full_facts["coverage"])] {
        let block = &coverage[section];
        for row in rows.as_array().expect("coverage rows") {
            let capability = row["capability"].as_str().expect("capability");
            let state = row["state"].as_str().expect("state");
            if state == "incomplete" {
                incomplete_seen += 1;
                let gaps = &block["incomplete"][capability];
                assert!(gaps.is_object(), "{section}.{capability}: {coverage:#}");
                for gap in row["gaps"].as_array().expect("gaps") {
                    let reason = label(&gap["reason"]);
                    // Distinct gaps and the rows that carry them, counted separately.
                    assert!(
                        gaps[&reason]["gaps"]
                            .as_u64()
                            .is_some_and(|count| count >= 1),
                        "{section}.{capability} gap {reason}: {coverage:#}"
                    );
                    assert_eq!(
                        gaps[&reason]["rows"],
                        json!(1),
                        "{section}.{capability} gap {reason}: {coverage:#}"
                    );
                }
            } else {
                assert!(
                    block[state]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|name| name == capability)),
                    "{section}.{capability} is {state}: {coverage:#}"
                );
            }
            assert!(row.get("scope_accounting").is_none(), "{row:#}");
        }
    }
    // The macro-made fixture leaves at least one incomplete claim, so the check above is not empty.
    assert!(incomplete_seen > 0, "{full_facts:#}");
    // Output-9 step 3: the opt-in row gives its claims, not a read-limit stub. Each gap names its
    // file (and its lines, when the file has a checked line table), and the gaps of a claim are
    // in file and span order.
    assert!(full_facts.get("status").is_none(), "{full_facts:#}");
    // On-point slice 6b (changed on purpose; report section 11, cut 13): a claim that is
    // `unavailable` with no gap is not sent; the summary block lists those capabilities.
    let claims = full_facts["coverage"].as_array().expect("coverage claims");
    assert!(!claims.is_empty() && claims.len() < 12, "{full_facts:#}");
    assert!(
        claims.iter().all(|claim| claim["state"] != "unavailable"
            || claim["gaps"]
                .as_array()
                .is_some_and(|gaps| !gaps.is_empty())),
        "{full_facts:#}"
    );
    assert!(
        coverage["node"]["unavailable"]
            .as_array()
            .is_some_and(|names| !names.is_empty()),
        "{coverage:#}"
    );
    // On-point slice 6b (changed on purpose): a row origin gives its file and its lines; its
    // input-scope hash is accounting.
    for origin in full_facts["origins"].as_array().expect("origins") {
        assert!(origin.get("input_scope").is_none(), "{origin:#}");
        assert!(origin["file"].is_string(), "{origin:#}");
    }
    let mut gaps_seen = 0;
    for rows in [&full_facts["coverage"]] {
        for row in rows.as_array().expect("coverage rows") {
            let gaps = row["gaps"].as_array().cloned().unwrap_or_default();
            // A row claim gives at most 10 gaps, and says so when it has more.
            assert!(gaps.len() <= 10, "{row:#}");
            if row["gaps_truncated"] == json!(true) {
                assert!(
                    row["gap_count"].as_u64().is_some_and(|count| count > 10),
                    "{row:#}"
                );
            }
            // On-point slice 6b (changed on purpose): a gap with lines gives no byte span, so the
            // order is read from the lines, or from the span of a gap that has no line.
            let order: Vec<_> = gaps
                .iter()
                .map(|gap| {
                    (
                        gap["file"].as_str().map(str::to_owned),
                        gap["line_start"].as_u64(),
                        gap["snapshot_span"][0].as_u64(),
                    )
                })
                .collect();
            let mut sorted = order.clone();
            sorted.sort();
            assert_eq!(order, sorted, "{row:#}");
            for gap in &gaps {
                gaps_seen += 1;
                let Some(file) = gap["file"].as_str() else {
                    continue;
                };
                if !file.contains("__rmc_expansion") {
                    assert!(
                        gap["line_start"].is_u64() || gap["snapshot_span"].is_array(),
                        "{gap:#}"
                    );
                }
                if gap["line_start"].is_u64() {
                    assert!(gap.get("snapshot_span").is_none(), "{gap:#}");
                }
            }
        }
    }
    assert!(gaps_seen > 0, "{full_facts:#}");

    let summary_facts = &with_facts["candidates"][0]["semantic_facts"];
    assert_eq!(summary_facts["coverage"], full_facts["coverage"]);
    assert_eq!(
        summary_facts["source_coverage"],
        full_facts["source_coverage"]
    );
    assert!(summary_facts["typed_signature"]["params"].is_null());
    assert!(
        !full_facts["typed_signature"]["params"].is_null(),
        "{full_facts:#}"
    );
    // On-point slice 6b (changed on purpose; cut 13): an origin no longer sends the content hash
    // of its file, and the block gives the short graph fingerprint in both shapes.
    assert!(summary_facts["origins"][0].get("source_revision").is_none());
    // The claims are the same with and without `summary`.
    let with_coverage = &with_facts["summary"]["coverage"];
    for key in [
        "rows",
        "rows_read",
        "row_claim_gaps",
        "node",
        "source_file",
        "snapshot",
    ] {
        assert_eq!(with_coverage[key], coverage[key], "{key}");
    }
    assert!(
        with_coverage["snapshot"]
            .as_str()
            .is_some_and(|key| key.len() == 16),
        "the short graph fingerprint with include_coverage: {with_coverage:#}"
    );
    assert!(
        with_coverage.get("source_revision").is_none(),
        "{with_coverage:#}"
    );
    // A row claim of its own node does not repeat the node, and a row keeps a census only when
    // the census exists.
    for claim in full_facts["coverage"].as_array().expect("coverage") {
        assert!(claim.get("accounting_available").is_none(), "{claim:#}");
        if claim["scope"]["kind"] == "semantic_node" {
            assert!(claim["scope"].get("node").is_none(), "{claim:#}");
        }
        assert!(claim.get("scope_accounting").is_none(), "{claim:#}");
    }
    Ok(())
}

/// Slice 7a: the tool-shaped delete-cascade flow under `simulate`.
/// - `simulate(delete_cascade)` returns a typed proposal read-only (workspace-relative paths,
///   nothing written, no token by default);
/// - a public root is a named boundary with no witness;
/// - `simulate(delete_cascade, mint_token: true)` mints a stateless `PlanToken` directly for
///   2-call bounded delete (`simulate` -> `act`).
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn simulate_delete_cascade_proposal_applies_as_its_exact_witnessed_bounded_delete()
-> Result<()> {
    let lib = "fn leaf() -> u32 {\n    1\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    let fixture = Fixture::new(lib)?;
    let workspace = fixture
        .directory
        .path()
        .join("workspace")
        .display()
        .to_string();
    let cascade = |path: &str, mint_token: bool| {
        serde_json::from_value::<rmc_tools_lifecycle::edit_params::SimulateEditParams>(json!({
            "workspace": workspace,
            "delete_cascade": {
                "target": {"kind": "qualified", "path": path},
                "mint_token": mint_token
            }
        }))
    };
    let text = |result: rmcp::model::CallToolResult| -> Result<Value> {
        Ok(serde_json::from_str(
            &result.content[0].as_text().expect("JSON text").text,
        )?)
    };

    let missing = text(
        rmc_tools_lifecycle::edit::simulate_edit(
            &fixture.runtime,
            cascade("fixture::missing", false)?,
        )
        .await?,
    )?;
    assert_eq!(
        (
            &missing["request_kind"],
            &missing["status"],
            &missing["refusal"]["verb"]
        ),
        (
            &json!("delete_cascade"),
            &json!("refused"),
            &json!("delete_cascade")
        ),
        "{missing}"
    );
    assert!(missing.get("proposal").is_none(), "{missing}");

    let public = text(
        rmc_tools_lifecycle::edit::simulate_edit(&fixture.runtime, cascade("fixture::api", true)?)
            .await?,
    )?;
    let proposal = &public["proposal"];
    assert_eq!(public["request_kind"], "delete_cascade");
    assert_eq!(proposal["executable"], false, "{public}");
    assert!(
        proposal["witness"].is_null()
            && proposal["bounded_delete"].is_null()
            && public.get("token").is_none(),
        "non-executable proposal must never mint a token: {public}"
    );
    assert!(
        proposal["boundaries"]
            .as_array()
            .is_some_and(|boundaries| !boundaries.is_empty()),
        "{public}"
    );

    // Read-only discovery (mint_token=false): returns proposal without token.
    let body = text(
        rmc_tools_lifecycle::edit::simulate_edit(
            &fixture.runtime,
            cascade("fixture::leaf", false)?,
        )
        .await?,
    )?;
    let proposal = &body["proposal"];
    assert_eq!(
        (
            &body["status"],
            &proposal["complete"],
            &proposal["executable"]
        ),
        (&json!("ok"), &json!(true), &json!(true)),
        "{body}"
    );
    assert!(body.get("token").is_none(), "{body}");
    let names = proposal["selected"]
        .as_array()
        .expect("selected")
        .iter()
        .map(|node| node["qualified_name"].as_str().unwrap_or_default())
        .collect::<BTreeSet<_>>();
    assert_eq!(names, BTreeSet::from(["fixture::leaf", "fixture::mid"]));
    assert_eq!(proposal["selected"][0]["file"], "src/lib.rs");
    assert_eq!(
        proposal["identity"]["graph_id"],
        fixture.snapshot()?.graph_id()
    );
    // Proposal evidence and witnesses must never leak host paths (neither canonical root nor
    // caller workspace spelling); callable next_step arguments echo only the caller-supplied
    // workspace (verified explicitly below).
    let canonical_workspace = std::fs::canonicalize(fixture.directory.path().join("workspace"))?
        .display()
        .to_string();
    let caller_workspace = format!("{canonical_workspace}/.");
    assert!(
        !proposal.to_string().contains(&workspace)
            && !proposal.to_string().contains(&canonical_workspace),
        "proposal evidence/witnesses must contain no host path: {proposal}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib,
        "discovery writes nothing"
    );

    // Budget-limited discovery with a distinct non-canonical caller workspace + mint_token=true +
    // custom pagination: proposal evidence stays free of canonical AND caller host paths, while
    // `next_step.request` echoes ONLY caller_workspace, preserves mint_token + pagination, and
    // replays verbatim to mint a valid PlanToken.
    let partial = text(
        rmc_tools_lifecycle::edit::simulate_edit(
            &fixture.runtime,
            serde_json::from_value(json!({
                "workspace": caller_workspace,
                "delete_cascade": {
                    "target": {"kind": "qualified", "path": "fixture::leaf"},
                    "max_nodes": 1,
                    "mint_token": true
                },
                "hunk_limit": 5
            }))?,
        )
        .await?,
    )?;
    assert_eq!(partial["status"], "partial", "{partial}");
    assert!(partial.get("token").is_none(), "{partial}");
    // Evidence fields (selected, identity, witness, bounded_delete, boundary prose/file/sites)
    // contain no host paths; only callable next_step.request echoes caller_workspace.
    let mut evidence_only = partial["proposal"].clone();
    for boundary in evidence_only["boundaries"]
        .as_array_mut()
        .expect("boundaries")
    {
        boundary.as_object_mut().expect("obj").remove("next_step");
    }
    assert!(
        !evidence_only.to_string().contains(&canonical_workspace)
            && !evidence_only.to_string().contains(&caller_workspace),
        "proposal evidence must never contain canonical or caller host paths: {evidence_only}"
    );
    let step = &partial["proposal"]["boundaries"][0]["next_step"];
    assert_eq!(step["tool"], "simulate", "{step}");
    assert_eq!(
        step["request"]["workspace"], caller_workspace,
        "next_step must echo only the caller-supplied workspace: {step}"
    );
    assert_eq!(step["request"]["delete_cascade"]["mint_token"], true);
    assert_eq!(step["request"]["hunk_limit"], 5);
    // Replay `next_step.request` verbatim (zero patching) and verify token + pagination.
    let replayed = text(
        rmc_tools_lifecycle::edit::simulate_edit(
            &fixture.runtime,
            serde_json::from_value(step["request"].clone())?,
        )
        .await?,
    )?;
    assert_eq!(replayed["status"], "ok", "{replayed}");
    assert_eq!(replayed["proposal"]["executable"], true, "{replayed}");
    assert_eq!(replayed["gate"]["verdict"], "pass", "{replayed}");
    assert_eq!(replayed["diff"]["hunk_limit"], 5, "{replayed}");
    assert!(
        replayed["token"]["proof_digest"].is_string(),
        "verbatim replay of budget retry must preserve mint_token=true: {replayed}"
    );

    // 2-call bounded delete: `simulate(delete_cascade, mint_token: true)` mints PlanToken + diff
    // directly, and passing `proposal.bounded_delete` + `token` to `act` commits cleanly.
    let minted = text(
        rmc_tools_lifecycle::edit::simulate_edit(&fixture.runtime, cascade("fixture::leaf", true)?)
            .await?,
    )?;
    assert_eq!(minted["gate"]["verdict"], "pass", "{minted}");
    assert!(
        minted["token"]["proof_digest"].is_string(),
        "mint_token=true must mint a proof-committed PlanToken: {minted}"
    );
    assert!(minted["diff"]["hunks"].is_array(), "{minted}");
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib,
        "simulate(delete_cascade, mint_token=true) writes nothing"
    );

    let op = minted["proposal"]["bounded_delete"].clone();
    assert_eq!(op["witness"], minted["proposal"]["witness"]);
    let acted = text(
        rmc_tools_lifecycle::edit::act_edit(
            &fixture.runtime,
            serde_json::from_value(
                json!({"workspace": workspace, "op": op, "token": minted["token"]}),
            )?,
        )
        .await?,
    )?;
    assert_eq!(
        (&acted["status"], &acted["applied"]),
        (&json!("applied"), &json!(true)),
        "{acted}"
    );
    let edited = std::fs::read_to_string(fixture.source_path())?;
    assert_eq!(
        edited.split_whitespace().collect::<String>(),
        "pubfnapi()->u32{2}",
        "{edited}"
    );
    Ok(())
}

/// Slice 7a review finding 1: a staged `.rmc-journal` refuses `simulate(delete_cascade)` for BOTH
/// `mint_token: false` and `mint_token: true`, on BOTH a fresh graph AND after a source file
/// changed (stale graph), directing the caller to callable `act(action="recover")`, while
/// preserving `busy` when a live writer holds the workspace edit lease.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn simulate_delete_cascade_journal_refuses_fresh_and_stale_while_preserving_busy()
-> Result<()> {
    let lib = "fn leaf() -> u32 {\n    1\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    let fixture = Fixture::new(lib)?;
    let workspace_path = std::fs::canonicalize(fixture.directory.path().join("workspace"))?;
    let artifact_path = fixture.directory.path().join("artifacts");
    let workspace_str = workspace_path.display().to_string();

    // Stage a real recoverable `.rmc-journal` transaction (creating `src/recovered.rs`).
    let stage_rel = "src/.rmc-staged";
    let target_rel = "src/recovered.rs";
    std::fs::write(workspace_path.join(stage_rel), "pub fn recovered() {}\n")?;
    let stage_ws_rel = rmc_workspace_fs::WorkspaceRel::new(stage_rel)?;
    let identity = fixture.workspace.stat(&stage_ws_rel)?;
    let bytes = fixture
        .workspace
        .read_bounded(&stage_ws_rel, rmc_workspace_fs::MAX_READ_BYTES)?;
    let hex = |raw: &[u8]| -> String { raw.iter().map(|b| format!("{b:02x}")).collect() };
    let expected = format!(
        "{}:{}:{}",
        identity.size(),
        fixture.workspace.mode(&stage_ws_rel)?,
        hex(&Sha256::digest(bytes.bytes()))
    );
    let payload = format!(
        "{}:{}:f:{}:{}:{}@{expected}",
        identity.device(),
        identity.inode(),
        identity.size(),
        identity.mtime_ns(),
        identity.ctime_ns()
    );
    let journal_dir = artifact_path.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        fixture.workspace.identity().device(),
        fixture.workspace.identity().inode()
    ));
    std::fs::create_dir_all(&journal_dir)?;
    let artifacts = fixture.runtime.artifact_root();
    let header = format!(
        "txn {}\nworkspace {} {}\nartifact {} {}\n",
        hex(b"delete-cascade-journal-test"),
        fixture.workspace.identity().device(),
        fixture.workspace.identity().inode(),
        artifacts.identity().device(),
        artifacts.identity().inode()
    );
    std::fs::write(
        journal_dir.join("intent"),
        format!(
            "rmc-intent v1\n{header}op create {} {} {expected}\n",
            hex(stage_rel.as_bytes()),
            hex(target_rel.as_bytes())
        ),
    )?;
    std::fs::write(
        journal_dir.join("journal"),
        format!(
            "rmc-journal v3\n{header}op create {} {} {payload}\n",
            hex(stage_rel.as_bytes()),
            hex(target_rel.as_bytes())
        ),
    )?;

    let call_cascade =
        |mint_token: bool| -> Result<rmc_tools_lifecycle::edit_params::SimulateEditParams> {
            Ok(serde_json::from_value(json!({
                "workspace": workspace_str,
                "delete_cascade": {
                    "target": {"kind": "qualified", "path": "fixture::leaf"},
                    "mint_token": mint_token
                }
            }))?)
        };
    let text = |result: rmcp::model::CallToolResult| -> Result<Value> {
        Ok(serde_json::from_str(
            &result.content[0].as_text().expect("JSON text").text,
        )?)
    };

    // 1. Fresh snapshot + staged journal: BOTH mint_token=false and mint_token=true must refuse
    //    with `recovery_required` and callable `act(action="recover")` (never `executable: true`).
    for mint_token in [false, true] {
        let body = text(
            rmc_tools_lifecycle::edit::simulate_edit(&fixture.runtime, call_cascade(mint_token)?)
                .await?,
        )?;
        assert_eq!(
            body["code"], "recovery_required",
            "mint_token={mint_token}: {body}"
        );
        assert!(
            body.get("proposal").is_none(),
            "mint_token={mint_token}: {body}"
        );
        assert_eq!(body["setup_action"]["tool"], "act", "{body}");
        assert_eq!(
            body["setup_action"]["arguments"]["workspace"],
            workspace_str
        );
        assert_eq!(body["setup_action"]["arguments"]["action"], "recover");
    }

    // 2. Stale snapshot (after a source file changed!) + staged journal: BOTH modes must STILL
    //    return `recovery_required` + callable `act(action="recover")`, NOT `status: "stale"`.
    std::fs::write(
        fixture.source_path(),
        format!("{lib}\nfn changed_after_crash() -> u32 {{ 9 }}\n"),
    )?;
    let mut recover_args = Value::Null;
    for mint_token in [false, true] {
        let body = text(
            rmc_tools_lifecycle::edit::simulate_edit(&fixture.runtime, call_cascade(mint_token)?)
                .await?,
        )?;
        assert_eq!(
            body["code"], "recovery_required",
            "stale snapshot + staged journal must still return recovery_required (mint_token={mint_token}): {body}"
        );
        assert_eq!(body["setup_action"]["tool"], "act", "{body}");
        assert_eq!(body["setup_action"]["arguments"]["action"], "recover");
        recover_args = body["setup_action"]["arguments"].clone();
    }

    // 3. Live writer holding the OS WorkspaceEditLease (even with the journal present): must
    //    return `busy` (`workspace_session_busy`), never misclassifying as crashed recovery.
    let held_lease = rmc_graph_store::WorkspaceEditLease::acquire(artifacts, &fixture.workspace)?;
    for mint_token in [false, true] {
        let body = text(
            rmc_tools_lifecycle::edit::simulate_edit(&fixture.runtime, call_cascade(mint_token)?)
                .await?,
        )?;
        assert_eq!(body["status"], "busy", "mint_token={mint_token}: {body}");
        assert_eq!(
            body["code"], "workspace_session_busy",
            "mint_token={mint_token}: {body}"
        );
    }
    drop(held_lease);

    // 4. Replaying the returned `setup_action` (`act(action="recover")`) verbatim recovers cleanly.
    let recovered = text(
        rmc_tools_lifecycle::edit::act_edit(
            &fixture.runtime,
            serde_json::from_value(recover_args)?,
        )
        .await?,
    )?;
    assert_eq!(recovered["outcome"], "recovered", "{recovered}");
    assert!(workspace_path.join(target_rel).exists());
    Ok(())
}

/// P09 SF4 (review R5 findings 1, 9): after a source change `simulate(delete_cascade)` refuses
/// with the stale readiness refusal (no retry, no proposal) and builds, publishes and writes nothing.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn simulate_delete_cascade_refuses_a_stale_fingerprint_without_building() -> Result<()> {
    let lib = "fn leaf() -> u32 {\n    1\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    let fixture = Fixture::new(lib)?;
    let workspace = fixture
        .directory
        .path()
        .join("workspace")
        .display()
        .to_string();
    let params = || {
        serde_json::from_value::<rmc_tools_lifecycle::edit_params::SimulateEditParams>(json!({
            "workspace": workspace,
            "delete_cascade": {"target": {"kind": "qualified", "path": "fixture::leaf"}}
        }))
    };
    let graph = fixture.snapshot()?.graph_id().to_owned();
    let changed = format!("{lib}\nfn extra() -> u32 {{\n    leaf()\n}}\n");
    std::fs::write(fixture.source_path(), &changed)?;
    let result = rmc_tools_lifecycle::edit::simulate_edit(&fixture.runtime, params()?).await?;
    let body: Value = serde_json::from_str(&result.content[0].as_text().expect("JSON text").text)?;
    assert_eq!(
        (
            &body["request_kind"],
            &body["status"],
            &body["setup_action"]
        ),
        (
            &json!("delete_cascade"),
            &json!("stale"),
            &json!({
                "tool": "workspace",
                "arguments": {
                    "workspace": workspace,
                    "action": "prepare",
                }
            })
        ),
        "{body}"
    );
    assert!(
        body.get("proposal").is_none() && body.get("retry").is_none(),
        "{body}"
    );
    assert_eq!(
        fixture.snapshot()?.graph_id(),
        graph,
        "nothing was built or published"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        changed,
        "nothing was written"
    );
    Ok(())
}
