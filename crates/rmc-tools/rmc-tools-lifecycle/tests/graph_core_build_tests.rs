use super::*;
use crate::response::{SnapshotAdmission, admit_workspace_snapshot};
use crate::test_support::{
    EnvVarGuard, FASTEMBED_CACHE_ENV_LOCK, first_text, graph_runtime, write_minimal_cargo_workspace,
};
use rmc_engine_embeddings::EmbeddingBackend;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

async fn build_hypergraph_t(
    params: crate::params::BuildHypergraphParams,
) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
    build_hypergraph(params, graph_runtime()).await
}

/// The runtime policy (never a request parameter) names the unit-input file; its witness is the absolute path and digest.
///
/// It gets its own artifact root: a snapshot with a recorded input-file witness, left in the shared
/// test artifact root, is found again by a later test whose temporary directory reuses the same
/// device and inode, and that test then fails reading the deleted `units.json`.
#[cfg(feature = "rust-edit")]
fn explicit_policy_runtime(units: &Path) -> rmc_runtime::RuntimeState {
    let root = rmc_workspace_fs::ArtifactRoot::open(&tempfile::tempdir().unwrap().keep()).unwrap();
    rmc_runtime::RuntimeState::standalone_with_input_policy(
        root,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units.to_path_buf())),
    )
    .unwrap()
}

#[tokio::test]
#[ignore = "heavy: real build_and_persist / RA snapshot — run with -- --ignored"]
async fn build_hypergraph_embeds_selected_profile_only() {
    let td = TempDir::new().unwrap();
    let _env_lock = FASTEMBED_CACHE_ENV_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap();
    let _cache_guard = EnvVarGuard::set("FASTEMBED_CACHE_DIR", td.path().join("fastembed-cache"));
    let workspace = td.path().join("fixture");
    write_minimal_cargo_workspace(
        &workspace,
        "phase2-hypergraph-embed",
        "pub fn warm_answer() -> i32 { 41 }\n",
    );

    let selected_profile = "local-cpu-small";
    let backend = EmbeddingBackend::from_profile_name(selected_profile).unwrap();
    if EmbeddingGenerator::with_backend(backend.clone()).is_err() {
        return;
    }

    let response = build_hypergraph_t(BuildHypergraphParams {
        directory: workspace.display().to_string(),
        native_fact_scope: None,
        force_rebuild: Some(true),
        embed_items: Some(true),
        embedding_profile: Some(selected_profile.to_string()),
    })
    .await
    .expect("build_hypergraph warms selected profile");

    let body = first_text(&response);
    let value: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|err| panic!("build_hypergraph response was invalid JSON: {err}: {body}"));
    assert!(
        value["embedded_items"].as_u64().unwrap_or(0) > 0,
        "selected profile warmup should embed at least one item: {body}"
    );
    assert_eq!(value["embedding_profile"].as_str(), Some(selected_profile));
    assert_eq!(
        value["embedder_version"].as_str(),
        Some(backend.identity().as_str())
    );
    // A local profile spends no provider money, and the response says so
    // structurally instead of omitting the block.
    let usage = &value["provider_usage"];
    assert_eq!(
        usage["provider_reported"],
        serde_json::json!(false),
        "{body}"
    );
    assert_eq!(usage["request_count"], serde_json::json!(0), "{body}");
    assert!(usage["cost"].is_null(), "{body}");
    assert_eq!(
        usage["cost_source"],
        serde_json::json!("unavailable"),
        "{body}"
    );

    let snap = match admit_workspace_snapshot(graph_runtime(), &workspace.display().to_string())
        .expect("snapshot opens")
    {
        SnapshotAdmission::Ready(snap) => snap,
        SnapshotAdmission::RequiresSetup(_) => panic!("build_hypergraph must publish a snapshot"),
    };
    let rtxn = snap.read_txn().unwrap();
    let mut profiles = HashSet::new();
    for entry in rtxn.embeddings().unwrap() {
        let rec = entry.unwrap();
        profiles.insert(rec.embedder_version);
    }
    assert!(
        !profiles.is_empty(),
        "expected at least one warm embedding row"
    );
    assert_eq!(profiles.len(), 1);
    assert!(profiles.contains(&backend.identity()));
}

/// 4d: after typed admission, `build_hypergraph` must take the workspace exclusive lock before build
/// work, so a (re)build serializes against a live `EditSession` / `clear` / sync holding the same
/// lock and cannot publish a snapshot out from under an in-flight edit (the router-path race).
///
/// Bounded and RA-free: the waiter is cancelled while the admitted workspace lock is still held,
/// before it can reach `build_and_persist` or the native frontend.
#[tokio::test]
async fn build_hypergraph_serializes_on_the_workspace_lock() {
    let runtime = crate::test_support::test_runtime();
    let td = TempDir::new().unwrap();
    let dir = td.path().join("workspace");
    std::fs::create_dir(&dir).unwrap();
    let dir_str = dir.display().to_string();
    let workspace = runtime.admit_workspace(&dir).unwrap();

    // Hold the workspace exclusive lock via the runtime's own registry (a clone shares it, so the
    // waiter's `build_hypergraph` contends on the SAME lock).
    let guard = runtime
        .workspace_locks()
        .lock_exclusive_root(&workspace, &dir)
        .await;

    let waiter_runtime = runtime.clone();
    let waiter = tokio::spawn(async move {
        build_hypergraph(
            BuildHypergraphParams {
                directory: dir_str,
                native_fact_scope: None,
                force_rebuild: None,
                embed_items: None,
                embedding_profile: None,
            },
            &waiter_runtime,
        )
        .await
    });

    // While the lock is held, build_hypergraph cannot proceed (it blocks on lock_exclusive).
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        !waiter.is_finished(),
        "build_hypergraph must block on the held workspace lock (4d serialization)"
    );

    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    drop(guard);
}

#[tokio::test]
async fn build_hypergraph_maps_typed_workspace_admission_failure() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing-workspace");
    let error = build_hypergraph(
        BuildHypergraphParams {
            directory: missing.display().to_string(),
            native_fact_scope: None,
            force_rebuild: None,
            embed_items: None,
            embedding_profile: None,
        },
        &runtime,
    )
    .await
    .unwrap_err();
    assert!(error.message.contains("cannot admit workspace"));
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn explicit_policy_file_drives_the_build_and_the_later_checks() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("workspace");
    fs::create_dir_all(root.join("src"))?;
    let text = "pub fn value() -> u32 { 1 }\n";
    fs::write(root.join("src/lib.rs"), text)?;
    let source_hash: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {"producer": "tool-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
        "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": root, "ownership": "workspace"}],
        "units": [{"id": "tool-fixture-lib", "package_id": "tool-fixture@1", "package_name": "tool_fixture", "crate_name": "tool_fixture", "target_name": "tool_fixture", "target_kind": "lib",
            "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
            "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
            "sources": {"src/lib.rs": source_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
        "declared_digest": null,
    });
    // The file lives outside the workspace: only the runtime policy points at it.
    let units = temp.path().join("units.json");
    fs::write(&units, serde_json::to_vec(&inputs)?)?;
    let runtime = explicit_policy_runtime(&units);
    let params = |force: bool| BuildHypergraphParams {
        directory: root.display().to_string(),
        force_rebuild: Some(force),
        native_fact_scope: Some(crate::params::NativeFactScopeParam::WorkspaceAndDependencies),
        embed_items: Some(false),
        embedding_profile: None,
    };
    build_hypergraph(params(true), &runtime).await?;
    let workspace = runtime.admit_workspace(&root)?;
    let options = runtime.build_options_for(&workspace)?;
    assert!(matches!(
        options.plan_source,
        rmc_graph_build::UnitPlanSource::Explicit(_)
    ));
    let witness = options
        .input_file_witness
        .clone()
        .expect("the policy file is witnessed");
    assert!(witness.absolute && witness.path == units, "{witness:?}");
    let snapshot = rmc_graph_store::open_current(&runtime.workspace_graph_store(&workspace)?)?
        .expect("explicit graph");
    assert!(
        snapshot
            .manifest()
            .explicit_inputs
            .as_ref()
            .is_some_and(|catalog| catalog.selected_input_file.as_ref() == Some(&witness))
    );
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("tool_fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    runtime.check_edit(&root, &op).await?;
    let graph_id = snapshot.graph_id().to_owned();
    // The build reads the file once; a change between that read and the build is refused and keeps the graph.
    let mut stale = runtime.build_options_for(&workspace)?;
    stale.force_rebuild = true;
    let mut changed = inputs.clone();
    changed["units"][0]["cfg"] = serde_json::json!(["changed_input"]);
    fs::write(&units, serde_json::to_vec(&changed)?)?;
    let refused = runtime.build_graph_snapshot(&workspace, stale).unwrap_err();
    assert!(
        format!("{refused:#}").contains("selected unit input file changed"),
        "{refused:#}"
    );
    assert_eq!(
        rmc_graph_store::open_current(&runtime.workspace_graph_store(&workspace)?)?
            .expect("preserved graph")
            .graph_id(),
        graph_id
    );
    // The published snapshot witnessed the old file digest, so the next check refuses it until a build resolves the new file.
    let drift = runtime.check_edit(&root, &op).await.unwrap_err();
    assert!(
        format!("{drift:#}").contains("selected unit input file changed"),
        "{drift:#}"
    );
    build_hypergraph(params(false), &runtime).await?;
    runtime.check_edit(&root, &op).await?;
    // The file names one workspace; any other workspace is a setup result, not a Cargo run.
    let other = temp.path().join("other");
    fs::create_dir(&other)?;
    let setup = runtime
        .build_options_for(&runtime.admit_workspace(&other)?)
        .unwrap_err();
    assert!(
        matches!(setup.reason, rmc_runtime::SetupReason::InvalidInputs(_)),
        "{setup}"
    );
    Ok(())
}

/// The endpoint-level stale-witness check (kept from before S5a, where a request parameter chose the file): a forced
/// `build_hypergraph` whose runtime options carry a witness of a file that has since changed is refused and keeps the graph.
#[tokio::test]
async fn forced_build_hypergraph_with_a_stale_input_witness_is_refused_and_keeps_the_graph()
-> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("workspace");
    fs::create_dir_all(root.join("src"))?;
    let text = "pub fn value() -> u32 { 1 }\n";
    fs::write(root.join("src/lib.rs"), text)?;
    let source_hash: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {"producer": "tool-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
        "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": root, "ownership": "workspace"}],
        "units": [{"id": "tool-fixture-lib", "package_id": "tool-fixture@1", "package_name": "tool_fixture", "crate_name": "tool_fixture", "target_name": "tool_fixture", "target_kind": "lib",
            "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
            "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
            "sources": {"src/lib.rs": source_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
        "declared_digest": null,
    });
    let bytes = serde_json::to_vec(&inputs)?;
    fs::write(root.join("units.json"), &bytes)?;
    let options = rmc_graph_build::BuildOptions {
        plan_source: rmc_graph_build::UnitPlanSource::Explicit(
            rmc_graph_build::UnitInputSet::from_json(&bytes)?,
        ),
        input_file_witness: Some(rmc_graph_store::ExplicitInputFile::in_workspace(
            "units.json".into(),
            Sha256::digest(&bytes).into(),
        )),
        ..Default::default()
    };
    // Own artifact root (see `explicit_policy_runtime`): the shared one would keep this snapshot for later tests.
    let artifacts = rmc_workspace_fs::ArtifactRoot::open(&tempfile::tempdir()?.keep())?;
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(artifacts, options)?;
    let params = || BuildHypergraphParams {
        directory: root.display().to_string(),
        force_rebuild: Some(true),
        native_fact_scope: None,
        embed_items: Some(false),
        embedding_profile: None,
    };
    build_hypergraph(params(), &runtime).await?;
    let workspace = runtime.admit_workspace(&root)?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let graph_id = rmc_graph_store::open_current(&store)?
        .expect("published graph")
        .graph_id()
        .to_owned();
    let mut changed = bytes.clone();
    changed.push(b'\n');
    fs::write(root.join("units.json"), changed)?;
    let refused = build_hypergraph(params(), &runtime)
        .await
        .expect_err("a stale witness is refused");
    assert!(
        refused.message.contains("selected unit input file changed"),
        "{refused:?}"
    );
    assert_eq!(
        rmc_graph_store::open_current(&store)?
            .expect("preserved graph")
            .graph_id(),
        graph_id
    );
    Ok(())
}

/// Exercise the actual endpoint, build and notify seam. Explicit inputs keep the native build
/// small and process-free; the pause occurs only after a successful publication, never before it.
#[cfg(feature = "rust-edit")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_build_hypergraph_keeps_the_guard_until_real_session_eviction()
-> anyhow::Result<()> {
    use super::operation_test_hook::{self, Point};
    use sha2::{Digest, Sha256};
    const HANG: std::time::Duration = std::time::Duration::from_secs(120);
    let temp = TempDir::new()?;
    let root = temp.path().join("workspace");
    fs::create_dir_all(root.join("src"))?;
    let source = "pub fn value() -> u32 { 1 }\n";
    fs::write(root.join("src/lib.rs"), source)?;
    let source_hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {"producer": "cancel-build-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
        "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": root, "ownership": "workspace"}],
        "units": [{"id": "cancel-build-lib", "package_id": "cancel-build@1", "package_name": "cancel_build", "crate_name": "cancel_build", "target_name": "cancel_build", "target_kind": "lib",
            "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
            "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
            "sources": {"src/lib.rs": source_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
        "declared_digest": null,
    });
    fs::write(root.join("units.json"), serde_json::to_vec(&inputs)?)?;
    let params = |directory: &Path| BuildHypergraphParams {
        directory: directory.display().to_string(),
        force_rebuild: Some(true),
        native_fact_scope: Some(crate::params::NativeFactScopeParam::WorkspaceAndDependencies),
        embed_items: Some(false),
        embedding_profile: None,
    };
    let runtime = explicit_policy_runtime(&root.join("units.json"));
    tokio::time::timeout(HANG, build_hypergraph(params(&root), &runtime)).await??;
    let workspace = runtime.admit_workspace(&root)?;
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("cancel_build::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    let simulated = tokio::time::timeout(HANG, runtime.simulate_edit(&root, &op)).await??;
    assert!(
        matches!(simulated.gate, rmc_runtime::GateVerdict::Pass),
        "{:?}",
        simulated.gate
    );
    runtime.edit_sessions().mark_pending(&root);

    let pause = operation_test_hook::install(workspace.identity(), Point::AfterBuild);
    let (request_runtime, request_root) = (runtime.clone(), root.clone());
    let mut request =
        tokio::spawn(
            async move { build_hypergraph(params(&request_root), &request_runtime).await },
        );
    tokio::time::timeout(HANG, async {
        tokio::select! {
            _ = pause.await_arrivals(1) => {},
            result = &mut request => panic!("build ended before the publish hook: {result:?}"),
        }
    })
    .await?;
    assert!(
        runtime.edit_sessions().has_pending_edits(&root),
        "the real build reached publication but not pending-flag clear"
    );
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let (writer_runtime, writer_root, writer_workspace) =
        (runtime.clone(), root.clone(), workspace.clone());
    let writer = tokio::spawn(async move {
        let _guard = writer_runtime
            .workspace_locks()
            .lock_exclusive_root(&writer_workspace, &writer_root)
            .await;
        writer_runtime
            .edit_sessions()
            .has_pending_edits(&writer_root)
    });
    tokio::time::timeout(HANG, runtime.workspace_locks().await_contention(1)).await?;
    assert!(
        !writer.is_finished(),
        "cancelling the request unlocked before notify"
    );
    assert!(runtime.edit_sessions().has_pending_edits(&root));
    pause.release();
    let pending = tokio::time::timeout(HANG, writer).await??;
    assert!(
        !pending,
        "the contender entered before pending state was cleared"
    );
    let _ = simulated.token;
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs"))?,
        source,
        "build does not edit source"
    );
    Ok(())
}

/// The file `name` inside the directory named `dir_name`, searched under `root`.
fn find_in_named_dir(root: &Path, dir_name: &str, name: &str) -> Option<std::path::PathBuf> {
    for entry in fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.file_name().is_some_and(|file| file == dir_name) && path.join(name).is_file() {
            return Some(path.join(name));
        }
        if let Some(found) = find_in_named_dir(&path, dir_name, name) {
            return Some(found);
        }
    }
    None
}

/// After an identity bump, the CURRENT manifest states an earlier explicit extraction policy, so
/// this binary refuses to open it. A build without `force_rebuild` (here after a new capture)
/// must replace it as a normal rebuild, not fail with the manifest error (search-fixes-2,
/// problem 7). The refused snapshot is never reused.
#[tokio::test]
async fn build_hypergraph_replaces_a_current_snapshot_of_an_earlier_policy() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("workspace");
    fs::create_dir_all(root.join("src"))?;
    let text = "pub fn value() -> u32 { 1 }\n";
    fs::write(root.join("src/lib.rs"), text)?;
    let source_hash: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {"producer": "tool-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
        "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": root, "ownership": "workspace"}],
        "units": [{"id": "tool-fixture-lib", "package_id": "tool-fixture@1", "package_name": "tool_fixture", "crate_name": "tool_fixture", "target_name": "tool_fixture", "target_kind": "lib",
            "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
            "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
            "sources": {"src/lib.rs": source_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
        "declared_digest": null,
    });
    let units = temp.path().join("units.json");
    fs::write(&units, serde_json::to_vec(&inputs)?)?;
    let artifacts = temp.path().join("artifacts");
    fs::create_dir_all(&artifacts)?;
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts)?,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units.clone())),
    )?;
    let params = |force: bool| BuildHypergraphParams {
        directory: root.display().to_string(),
        force_rebuild: Some(force),
        native_fact_scope: Some(crate::params::NativeFactScopeParam::WorkspaceAndDependencies),
        embed_items: Some(false),
        embedding_profile: None,
    };
    build_hypergraph(params(true), &runtime).await?;
    let workspace = runtime.admit_workspace(&root)?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let earlier = rmc_graph_store::current_graph_id(&store)?.expect("a current graph");

    // Rewrite the CURRENT manifest as an earlier extraction policy wrote it.
    let manifest_path = find_in_named_dir(&artifacts, &earlier, "manifest.json")
        .expect("the current manifest file");
    let mut manifest: serde_json::Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    manifest["policy_identity"] = serde_json::json!(format!(
        "{}-earlier",
        rmc_graph_store::GRAPH_EXPLICIT_EXTRACTION_POLICY_ID
    ));
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
    let refused = rmc_graph_store::current_manifest(&store).unwrap_err();
    assert!(
        format!("{refused:#}").contains("written by another version"),
        "{refused:#}"
    );

    // A new capture, then a build without force_rebuild: a normal rebuild.
    let mut recaptured = inputs.clone();
    recaptured["units"][0]["cfg"] = serde_json::json!(["recaptured_input"]);
    fs::write(&units, serde_json::to_vec(&recaptured)?)?;
    let result = build_hypergraph(params(false), &runtime).await?;
    assert!(
        !first_text(&result).contains("build_hypergraph failed"),
        "{}",
        first_text(&result)
    );
    let current = rmc_graph_store::open_current(&store)?.expect("the rebuilt graph");
    assert_ne!(
        current.graph_id(),
        earlier,
        "the refused snapshot is not reused"
    );
    assert_eq!(
        current.manifest().policy_identity,
        rmc_graph_store::GRAPH_EXPLICIT_EXTRACTION_POLICY_ID
    );
    Ok(())
}

/// Slice 5a: `build_hypergraph` embedding warm-up runs under `run_exclusive_async` without
/// acquiring read-admission semaphores, so saturated readers on other workspaces can neither stall
/// it nor trigger `ReadError::QueueFull`.
#[tokio::test]
async fn build_hypergraph_embedding_warmup_bypasses_read_semaphores() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};

    let temp = TempDir::new()?;
    let root = temp.path().join("workspace");
    let busy_ws = temp.path().join("busy-readers");
    let busy_ws_2 = temp.path().join("busy-readers-2");
    let artifacts = temp.path().join("artifacts");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(&busy_ws)?;
    fs::create_dir_all(&busy_ws_2)?;
    fs::create_dir_all(&artifacts)?;
    let text = "pub fn value() -> u32 { 1 }\n";
    fs::write(root.join("src/lib.rs"), text)?;
    let source_hash: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {"producer": "tool-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
        "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": root, "ownership": "workspace"}],
        "units": [{"id": "tool-fixture-lib", "package_id": "tool-fixture@1", "package_name": "tool_fixture", "crate_name": "tool_fixture", "target_name": "tool_fixture", "target_kind": "lib",
            "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
            "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
            "sources": {"src/lib.rs": source_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
        "declared_digest": null,
    });
    let units = temp.path().join("units.json");
    fs::write(&units, serde_json::to_vec(&inputs)?)?;
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts)?,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units)),
    )?;

    // Saturate all READ_ADMISSION_LIMIT global read permits across two other workspaces (12 + 1).
    let entered = Arc::new(tokio::sync::Barrier::new(
        rmc_runtime::READ_ADMISSION_LIMIT + 1,
    ));
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let mut readers = Vec::new();
    for idx in 0..rmc_runtime::READ_ADMISSION_LIMIT {
        let dir = if idx < rmc_runtime::WORKSPACE_READ_LIMIT {
            busy_ws.clone()
        } else {
            busy_ws_2.clone()
        };
        let locks = runtime.workspace_locks().clone();
        let entered = Arc::clone(&entered);
        let mut release = release_rx.clone();
        readers.push(tokio::spawn(async move {
            let guard = locks.lock_shared(&dir).await.unwrap();
            guard
                .run_read(move |guard| async move {
                    let _guard = guard;
                    entered.wait().await;
                    let _ = release.wait_for(|done| *done).await;
                })
                .await
                .unwrap();
        }));
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.wait())
        .await
        .expect("all global read permits acquired");

    // Trigger the embed_items warmup branch with an unknown profile so the warmup closure executes
    // deterministically without needing model weights; under the old `run_read` path this would
    // stall behind the saturated read semaphores instead of reaching profile resolution.
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        build_hypergraph(
            BuildHypergraphParams {
                directory: root.display().to_string(),
                native_fact_scope: None,
                force_rebuild: Some(true),
                embed_items: Some(true),
                embedding_profile: Some("nonexistent-profile-for-lock-test".to_string()),
            },
            &runtime,
        ),
    )
    .await
    .expect("build_hypergraph embedding warm-up must not stall behind saturated read semaphores")
    .expect_err("unknown embedding profile returns invalid_params inside warmup");
    assert!(
        err.message.contains("nonexistent-profile-for-lock-test")
            || err.message.contains("profile"),
        "expected warmup profile error (not read-admission error), got: {err:?}"
    );

    let _ = release_tx.send(true);
    for reader in readers {
        reader.await.unwrap();
    }
    Ok(())
}

/// On-point slice 2 (proposal 8.6) found why `prepare` rebuilt an unchanged workspace: the
/// Frontend refused warm reuse of any snapshot with a `generated_macro` gap (on the fixture: its
/// serde and thiserror derives and its unexpanded body macros), so a second `prepare` rebuilt the
/// same graph id with `rebuild_reason: expansion_input_gap`. Slice 4 fixed it in the Frontend: only
/// an `include_macro` input marker (a builtin that read an environment variable or a file) and the
/// origin chain refuse reuse now. The fixture still has `generated_macro` gaps and reads no such
/// input, so a second `prepare` with no change reuses the snapshot and does not rebuild.
#[tokio::test]
async fn an_unchanged_prepare_reuses_the_snapshot_despite_generated_macro_gaps() {
    use rmc_tools_test_support::on_point_fixture::{OnPoint, off_runtime, tool_json};
    let fixture = off_runtime(|| OnPoint::build("reuse"));
    let (before, generated) = {
        let snapshot = fixture.snapshot();
        let rtxn = snapshot.read_txn().unwrap();
        let generated = rtxn
            .resolution_gaps()
            .unwrap()
            .filter_map(Result::ok)
            .filter(|gap| {
                matches!(
                    gap.reason,
                    rmc_graph_model::ResolutionGapKind::GeneratedMacro
                )
            })
            .count();
        (snapshot.graph_id().to_string(), generated)
    };
    assert!(generated > 0, "the fixture has generated-macro gaps");
    let params: crate::params::BuildHypergraphParams =
        serde_json::from_value(serde_json::json!({ "directory": fixture.directory() })).unwrap();
    let response = tool_json(build_hypergraph(params, fixture.runtime()).await);
    assert_eq!(response["reused"], true, "{response:#}");
    assert!(
        response
            .get("rebuild_reason")
            .is_none_or(serde_json::Value::is_null),
        "{response:#}"
    );
    assert_eq!(
        response["graph_changed"], false,
        "the same inputs keep the same graph id: {response:#}"
    );
    assert_eq!(response["graph_id"], before, "{response:#}");
}

/// Phase 4: `build_hypergraph` (`workspace(action="prepare")`) holds `WorkspaceEditLease` across
/// both Entry point A and Entry point B refreshes without self-deadlock, persists `.prev` and
/// `.plan.json`, and serializes a concurrent `build_hypergraph` cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_hypergraph_auto_refreshes_modules_under_held_lease_and_serializes_parallel_prepare()
-> anyhow::Result<()> {
    use rmc_graph_build::UnitInputSet;
    use rmc_graph_build::unit_walk::{
        HostConfigScope, PlanSidecar, collect_plan_sidecar, sidecar_path_for,
    };
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/graph-core-build-tests");
    std::fs::create_dir_all(&base)?;
    let temp = tempfile::Builder::new()
        .prefix("auto-refresh-prepare-")
        .tempdir_in(&base)?;
    let root = std::fs::canonicalize(temp.path())?;
    let ws = root.join("ws");
    let artifacts = root.join("artifacts");
    let units_dir = artifacts.join("unit-inputs");
    let units_path = units_dir.join("units.json");
    std::fs::create_dir_all(ws.join("src"))?;
    std::fs::create_dir_all(&units_dir)?;
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"prep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    let lib_src = "pub fn seed() -> u32 { 1 }\n";
    std::fs::write(ws.join("src/lib.rs"), lib_src)?;
    let hash: [u8; 32] = Sha256::digest(lib_src.as_bytes()).into();
    let raw = serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "phase4-prepare-fixture-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
        "units": [{
            "id": "prep-lib",
            "package_id": "prep@0.1.0",
            "package_name": "prep",
            "crate_name": "prep",
            "target_name": "prep",
            "target_kind": "lib",
            "source_root": "workspace",
            "root": "src/lib.rs",
            "edition": "2021",
            "target_triple": "x86_64-unknown-linux-gnu",
            "domain": "target",
            "cfg": [],
            "cfg_completeness": "complete",
            "features": [],
            "check_cfg": [],
            "semantic_options": {},
            "dependency_aliases": {},
            "sources": {"src/lib.rs": hash},
            "discovery": [],
            "generated": {
                "completeness": "complete",
                "environment": {},
                "sources": [],
                "host_outputs": {}
            }
        }],
        "declared_digest": null
    });
    let mut set: UnitInputSet = serde_json::from_value(raw)?;
    set.declared_digest = Some(set.digest()?);
    std::fs::write(&units_path, serde_json::to_vec(&set)?)?;

    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts)?,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units_path.clone())),
    )?;
    let admitted = runtime.admit_workspace(&ws)?;
    let sidecar = collect_plan_sidecar(
        &admitted,
        &set,
        BTreeMap::from([("prep-lib".to_string(), true)]),
        BTreeMap::from([("prep-lib".to_string(), Default::default())]),
        &HostConfigScope::default(),
    )?;
    let sidecar_path = sidecar_path_for(&units_path);
    std::fs::write(&sidecar_path, sidecar.to_json_bytes()?)?;

    let make_params = || BuildHypergraphParams {
        directory: ws.display().to_string(),
        force_rebuild: Some(false),
        native_fact_scope: None,
        embed_items: Some(false),
        embedding_profile: None,
    };

    // Initial build.
    let initial = build_hypergraph(make_params(), &runtime).await?;
    let initial_json: serde_json::Value = serde_json::from_str(&first_text(&initial))?;
    assert!(initial_json.get("graph_id").is_some(), "{initial_json}");

    // Add a new module and run two `build_hypergraph` calls concurrently.
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub mod added;\npub fn seed() -> u32 { added::k() }\n",
    )?;
    std::fs::write(ws.join("src/added.rs"), "pub fn k() -> u32 { 7 }\n")?;

    let (r1, r2) = tokio::join!(
        build_hypergraph(make_params(), &runtime),
        build_hypergraph(make_params(), &runtime),
    );
    let j1: serde_json::Value = serde_json::from_str(&first_text(&r1?))?;
    let j2: serde_json::Value = serde_json::from_str(&first_text(&r2?))?;
    assert!(j1.get("graph_id").is_some(), "first prepare: {j1}");
    assert!(j2.get("graph_id").is_some(), "second prepare: {j2}");
    assert_eq!(j1["graph_id"], j2["graph_id"]);

    let disk_set = UnitInputSet::from_json(&std::fs::read(&units_path)?)?;
    let disk_side = PlanSidecar::from_json_bytes(&std::fs::read(&sidecar_path)?)?;
    assert_eq!(disk_set.declared_digest, Some(disk_side.unit_inputs_digest));
    assert!(disk_set.units[0].sources.contains_key("src/added.rs"));
    assert!(rmc_runtime::backup_path_for(&units_path).is_file());

    // Entry point A via `build_hypergraph`: remove `src/added.rs` under held lease.
    std::fs::remove_file(ws.join("src/added.rs"))?;
    std::fs::write(ws.join("src/lib.rs"), "pub fn seed() -> u32 { 9 }\n")?;
    let r3 = build_hypergraph(make_params(), &runtime).await?;
    let j3: serde_json::Value = serde_json::from_str(&first_text(&r3))?;
    assert!(j3.get("graph_id").is_some(), "third prepare: {j3}");
    let disk_set3 = UnitInputSet::from_json(&std::fs::read(&units_path)?)?;
    assert!(!disk_set3.units[0].sources.contains_key("src/added.rs"));
    Ok(())
}

#[tokio::test]
async fn prepare_drops_removed_mod_kept_on_disk_records_partial_and_fails_closed_on_mixed_pair()
-> anyhow::Result<()> {
    use rmc_graph_build::UnitInputSet;
    use rmc_graph_build::unit_walk::{
        HostConfigScope, PlanSidecar, collect_plan_sidecar, sidecar_path_for,
    };
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/lifecycle-graph-build-tests");
    std::fs::create_dir_all(&base)?;
    let temp = tempfile::Builder::new()
        .prefix("content-rewalk-prepare-")
        .tempdir_in(&base)?;
    let root = std::fs::canonicalize(temp.path())?;
    let ws = root.join("ws");
    let artifacts = root.join("artifacts");
    let units_dir = artifacts.join("unit-inputs");
    let units_path = units_dir.join("units.json");
    std::fs::create_dir_all(ws.join("src"))?;
    std::fs::create_dir_all(&units_dir)?;
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"keptdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    let lib_src = "pub mod kept;\npub fn seed() -> u32 { kept::val() }\n";
    let kept_src = "pub fn val() -> u32 { 1 }\n";
    std::fs::write(ws.join("src/lib.rs"), lib_src)?;
    std::fs::write(ws.join("src/kept.rs"), kept_src)?;
    let lib_hash: [u8; 32] = Sha256::digest(lib_src.as_bytes()).into();
    let kept_hash: [u8; 32] = Sha256::digest(kept_src.as_bytes()).into();

    let raw = serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "pass2-prepare-fixture-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
        "units": [{
            "id": "keptdemo-lib",
            "package_id": "keptdemo@0.1.0",
            "package_name": "keptdemo",
            "crate_name": "keptdemo",
            "target_name": "keptdemo",
            "target_kind": "lib",
            "source_root": "workspace",
            "root": "src/lib.rs",
            "edition": "2021",
            "target_triple": "x86_64-unknown-linux-gnu",
            "domain": "target",
            "cfg": [],
            "cfg_completeness": "complete",
            "features": [],
            "check_cfg": [],
            "semantic_options": {},
            "dependency_aliases": {},
            "sources": {"src/lib.rs": lib_hash, "src/kept.rs": kept_hash},
            "discovery": [],
            "generated": {
                "completeness": "complete",
                "environment": {},
                "sources": [],
                "host_outputs": {}
            }
        }],
        "declared_digest": null
    });
    let mut set: UnitInputSet = serde_json::from_value(raw)?;
    set.declared_digest = Some(set.digest()?);
    std::fs::write(&units_path, serde_json::to_vec(&set)?)?;

    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts)?,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units_path.clone())),
    )?;
    let admitted = runtime.admit_workspace(&ws)?;
    let sidecar = collect_plan_sidecar(
        &admitted,
        &set,
        BTreeMap::from([("keptdemo-lib".to_string(), true)]),
        BTreeMap::from([("keptdemo-lib".to_string(), Default::default())]),
        &HostConfigScope::default(),
    )?;
    let sidecar_path = sidecar_path_for(&units_path);
    std::fs::write(&sidecar_path, sidecar.to_json_bytes()?)?;

    let make_params = || BuildHypergraphParams {
        directory: ws.display().to_string(),
        force_rebuild: Some(false),
        native_fact_scope: None,
        embed_items: Some(false),
        embedding_profile: None,
    };

    // Initial build includes `src/kept.rs` and `complete`.
    let initial = build_hypergraph(make_params(), &runtime).await?;
    let initial_json: serde_json::Value = serde_json::from_str(&first_text(&initial))?;
    assert!(initial_json.get("graph_id").is_some(), "{initial_json}");

    // Remove `mod kept;` (leaving `src/kept.rs` on disk!) and add uncaptured `option_env!`.
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn seed() -> Option<&'static str> { option_env!(\"UNCAPTURED_REVIEW_VAR\") }\n",
    )?;
    assert!(ws.join("src/kept.rs").is_file());

    let refreshed = build_hypergraph(make_params(), &runtime).await?;
    let refreshed_json: serde_json::Value = serde_json::from_str(&first_text(&refreshed))?;
    assert!(refreshed_json.get("graph_id").is_some(), "{refreshed_json}");

    let store = runtime.workspace_graph_store(&admitted)?;
    let snap = rmc_graph_store::open_current(&store)?.expect("published snapshot");
    let catalog = snap.manifest().explicit_inputs.as_ref().unwrap();
    let unit = &catalog.unit_inputs["units"][0];
    assert!(
        unit["sources"].get("src/kept.rs").is_none(),
        "published catalog must drop unreferenced src/kept.rs: {unit}"
    );
    assert_eq!(
        unit["generated"]["completeness"], "partial",
        "published catalog must record Partial for uncaptured option_env!: {unit}"
    );

    // Mixed pair (mismatched `.plan.json`, NO `.plan.json.next`) after editing Cargo.toml ->
    // `prepare` must fail closed with `requires_setup`, NEVER publish!
    let mut bad_sidecar = PlanSidecar::from_json_bytes(&std::fs::read(&sidecar_path)?)?;
    bad_sidecar.unit_inputs_digest = [0xBB; 32];
    std::fs::write(&sidecar_path, bad_sidecar.to_json_bytes()?)?;
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"keptdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    let refused = build_hypergraph(make_params(), &runtime).await?;
    let refused_json: serde_json::Value = serde_json::from_str(&first_text(&refused))?;
    assert_eq!(
        refused_json["status"], "requires_setup",
        "mixed pair must fail closed with requires_setup: {refused_json}"
    );
    assert_eq!(
        refused_json["diagnostics"][0]["kind"], "requires_unit_inputs",
        "mixed pair must return requires_unit_inputs diagnostic: {refused_json}"
    );
    assert_eq!(
        refused_json["diagnostics"][0]["capture"]["plan_trigger"],
        "plan sidecar digest does not match unit input set",
        "{refused_json}"
    );
    Ok(())
}

#[tokio::test]
async fn prepare_wires_multi_worker_build_options_and_reuses_snapshot() -> anyhow::Result<()> {
    use rmc_graph_build::UnitInputSet;
    use sha2::{Digest, Sha256};

    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-data");
    fs::create_dir_all(&base)?;
    let td = tempfile::Builder::new()
        .prefix("prepare-workers-")
        .tempdir_in(&base)?;
    let ws = fs::canonicalize(td.path())?.join("ws");
    let artifacts = fs::canonicalize(td.path())?.join("artifacts");
    let units_path = artifacts.join("unit-inputs/units.json");
    fs::create_dir_all(ws.join("src"))?;
    fs::create_dir_all(units_path.parent().unwrap())?;

    let source = "pub fn answer() -> u32 { 42 }\n";
    fs::write(ws.join("src/lib.rs"), source)?;
    let hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    let raw = serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "prepare-workers-fixture-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
        "units": [{
            "id": "workers-lib",
            "package_id": "workers@1",
            "package_name": "workers",
            "crate_name": "workers",
            "target_name": "workers",
            "target_kind": "lib",
            "source_root": "workspace",
            "root": "src/lib.rs",
            "edition": "2021",
            "target_triple": "x86_64-unknown-linux-gnu",
            "domain": "target",
            "cfg": [],
            "cfg_completeness": "complete",
            "features": [],
            "check_cfg": [],
            "semantic_options": {},
            "dependency_aliases": {},
            "sources": {"src/lib.rs": hash},
            "discovery": [],
            "generated": {
                "completeness": "complete",
                "environment": {},
                "sources": [],
                "host_outputs": {}
            }
        }],
        "declared_digest": null
    });
    let mut set: UnitInputSet = serde_json::from_value(raw)?;
    set.declared_digest = Some(set.digest()?);
    fs::write(&units_path, serde_json::to_vec(&set)?)?;

    // Production `UnitInputs` policy resolves multi-worker batch defaults and
    // persists them across `workspace(action="prepare")` and warm reuse.
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts)?,
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units_path.clone())),
    )?;
    let admitted = runtime.admit_workspace(&ws)?;
    let params = || BuildHypergraphParams {
        directory: ws.display().to_string(),
        force_rebuild: Some(false),
        native_fact_scope: None,
        embed_items: Some(false),
        embedding_profile: None,
    };

    let first = build_hypergraph(params(), &runtime).await?;
    let first_json: serde_json::Value = serde_json::from_str(&first_text(&first))?;
    assert_eq!(first_json["reused"], false, "{first_json}");

    let expected_workers = rmc_runtime::prepare_build_workers();
    let persisted_workers = runtime.build_options_for(&admitted)?.workers;
    assert_eq!(persisted_workers, expected_workers);
    assert!(
        (1..=rmc_runtime::MAX_PREPARE_BUILD_WORKERS).contains(&persisted_workers),
        "persisted_workers={persisted_workers}"
    );
    if std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        > 1
    {
        assert!(
            persisted_workers > 1,
            "multi-core prepare must run with > 1 worker"
        );
    }

    // Warm repeat must reuse the snapshot with identical graph_id.
    let second = build_hypergraph(params(), &runtime).await?;
    let second_json: serde_json::Value = serde_json::from_str(&first_text(&second))?;
    assert_eq!(second_json["reused"], true, "{second_json}");
    assert_eq!(second_json["graph_id"], first_json["graph_id"]);

    // Explicit `Fixed` policy with `workers = 1` must be honored intact without
    // silently overriding the caller's explicit worker count.
    let fixed_artifacts = fs::canonicalize(td.path())?.join("fixed-artifacts");
    fs::create_dir_all(&fixed_artifacts)?;
    let mut fixed = runtime.build_options_for(&admitted)?;
    fixed.workers = 1;
    let fixed_runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        rmc_workspace_fs::ArtifactRoot::open(&fixed_artifacts)?,
        fixed,
    )?;
    let fixed_admitted = fixed_runtime.admit_workspace(&ws)?;
    let fixed_built = build_hypergraph(params(), &fixed_runtime).await?;
    let fixed_json: serde_json::Value = serde_json::from_str(&first_text(&fixed_built))?;
    assert_eq!(fixed_json["fingerprint"], first_json["fingerprint"]);
    assert_eq!(fixed_json["node_count"], first_json["node_count"]);
    let first_snap = rmc_graph_store::open_current(&runtime.workspace_graph_store(&admitted)?)?
        .expect("unit-inputs snapshot");
    let fixed_snap =
        rmc_graph_store::open_current(&fixed_runtime.workspace_graph_store(&fixed_admitted)?)?
            .expect("fixed snapshot");
    assert_eq!(
        fixed_snap.manifest().semantic_model_digest,
        first_snap.manifest().semantic_model_digest,
        "1-worker Fixed build and multi-worker UnitInputs build must produce identical semantic digest"
    );
    assert_eq!(
        fixed_runtime.build_options_for(&fixed_admitted)?.workers,
        1,
        "explicit Fixed(workers = 1) must be preserved intact"
    );
    Ok(())
}
