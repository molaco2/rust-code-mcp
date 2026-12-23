// rmc-boundary: test-tooling
//! A competing writer's lease is checked before its transaction metadata is recovered.

use std::collections::BTreeMap;
use std::path::Path;

use rmc_edit_driver::{EditVerb, VerbTarget};
use rmc_graph_store::{WORKSPACE_SESSION_BUSY, WorkspaceEditLease, WorkspaceSessionBusy};
use rmc_runtime_context::SearchRuntimeCacheKey;
use rmc_runtime_edit_sessions::ReadFreshness;
use rmc_runtime_state::edit_plan::ActEdit;
use rmc_runtime_state::{
    RecoveryOutcome, RecoverySourceState, RuntimeState, WorkspaceRecovery,
    WorkspaceRecoveryRequired,
};
use rmc_workspace_fs::{ArtifactRoot, MAX_READ_BYTES, WorkspaceFs, WorkspaceRel, WorkspaceRoot};
use sha2::{Digest, Sha256};

#[tokio::test]
async fn act_refuses_busy_lease_before_journal_recovery() -> anyhow::Result<()> {
    let target =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/shared-recovery-lease");
    std::fs::create_dir_all(&target)?;
    let directory = tempfile::tempdir_in(target)?;
    let workspace_path = directory.path().join("workspace");
    let artifact_path = directory.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifact_path)?;
    let source = workspace_path.join("src/lib.rs");
    let original = b"pub fn value() -> u32 { 1 }\n";
    std::fs::write(&source, original)?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let root = ArtifactRoot::open(&artifact_path)?;
    let artifacts = root.handle();
    let held = WorkspaceEditLease::acquire(&artifacts, &workspace)?;
    // An incomplete metadata write belongs to the live writer. Recovery must not examine it.
    let transaction = artifact_path.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        workspace.identity().device(),
        workspace.identity().inode()
    ));
    std::fs::create_dir_all(&transaction)?;
    let pending = transaction.join("intent.tmp");
    let marker = b"incomplete metadata owned by the live writer";
    std::fs::write(&pending, marker)?;
    let runtime = RuntimeState::standalone(root)?;
    let operation = EditVerb::ModifyBody {
        target: VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    let error = runtime
        .act_edit(&workspace_path, &operation, None)
        .await
        .expect_err("the competing writer must refuse before recovery or input setup");
    assert!(
        format!("{error:#}").contains(WORKSPACE_SESSION_BUSY),
        "{error:#}"
    );
    assert_eq!(std::fs::read(&pending)?, marker);
    assert_eq!(std::fs::read(&source)?, original);
    drop(held);
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn create_record(
    workspace: &WorkspaceFs,
    stage: &str,
    target: &str,
) -> anyhow::Result<(String, String)> {
    let relative = WorkspaceRel::new(stage)?;
    let identity = workspace.stat(&relative)?;
    let bytes = workspace.read_bounded(&relative, MAX_READ_BYTES)?;
    let expected = format!(
        "{}:{}:{}",
        identity.size(),
        workspace.mode(&relative)?,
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
    Ok((
        format!(
            "op create {} {} {expected}\n",
            hex(stage.as_bytes()),
            hex(target.as_bytes())
        ),
        format!(
            "op create {} {} {payload}\n",
            hex(stage.as_bytes()),
            hex(target.as_bytes())
        ),
    ))
}

fn insert_snapshot(
    runtime: &RuntimeState,
    workspace: &WorkspaceFs,
    workspace_path: &Path,
) -> anyhow::Result<()> {
    let store = runtime.workspace_graph_store(workspace)?;
    let workspace_id = rmc_graph_model::NodeId::from_components(&["workspace"]);
    let model = rmc_graph_model::ExtractionModel {
        workspace_root: workspace_path.to_path_buf(),
        workspace_hash: rmc_graph_model::workspace_hash(workspace_path),
        workspace_id,
        nodes: BTreeMap::from([(
            workspace_id,
            rmc_graph_model::Node {
                id: workspace_id,
                kind: rmc_graph_model::NodeKind::Workspace,
                display_name: "workspace".into(),
                qualified_name: "workspace".into(),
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
    rmc_graph_store::persist_complete_synthetic_model_with_editions(
        &store,
        &rmc_graph_store::compute_fingerprint(workspace)?,
        &model,
        BTreeMap::new(),
        rmc_graph_store::GRAPH_NATIVE_EXTRACTOR_VERSION,
        "none: synthetic model",
        rmc_graph_store::GRAPH_NATIVE_EXTRACTION_POLICY_ID,
    )?;
    Ok(())
}

#[tokio::test]
async fn partial_recovery_failure_evicts_warm_session_and_marks_reads_pending() -> anyhow::Result<()>
{
    partial_recovery_failure(false).await
}

#[tokio::test]
async fn recovery_only_partial_failure_evicts_warm_session_and_marks_reads_pending()
-> anyhow::Result<()> {
    partial_recovery_failure(true).await
}

async fn partial_recovery_failure(recover_only: bool) -> anyhow::Result<()> {
    let target =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/shared-recovery-lease");
    std::fs::create_dir_all(&target)?;
    let directory = tempfile::tempdir_in(target)?;
    let workspace_path = directory.path().join("workspace");
    let artifact_path = directory.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifact_path)?;
    std::fs::write(
        workspace_path.join("Cargo.toml"),
        "[package]\nname=\"recovery_fixture\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
    )?;
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )?;
    let workspace_path = std::fs::canonicalize(workspace_path)?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let runtime = RuntimeState::standalone(ArtifactRoot::open(&artifact_path)?)?;
    insert_snapshot(&runtime, &workspace, &workspace_path)?;
    assert_eq!(
        runtime.read_freshness(&workspace_path),
        ReadFreshness::Fresh
    );
    let cache_key =
        SearchRuntimeCacheKey::new(&workspace, &workspace_path, "test-recovery-profile");
    runtime
        .search_cache()
        .seed_loading_for_test(cache_key.clone());
    assert!(runtime.search_cache().is_loading_for_test(&cache_key));

    std::fs::write(workspace_path.join("src/.rmc-first"), "first recovered\n")?;
    std::fs::write(workspace_path.join("src/.rmc-second"), "second recovered\n")?;
    std::fs::write(workspace_path.join("src/conflict.rs"), "keep existing\n")?;
    let first = create_record(&workspace, "src/.rmc-first", "src/recovered.rs")?;
    let second = create_record(&workspace, "src/.rmc-second", "src/conflict.rs")?;
    let artifacts = runtime.artifact_root();
    let journal_directory = artifact_path.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        workspace.identity().device(),
        workspace.identity().inode()
    ));
    std::fs::create_dir_all(&journal_directory)?;
    let header = format!(
        "txn {}\nworkspace {} {}\nartifact {} {}\n",
        hex(b"partial-recovery"),
        workspace.identity().device(),
        workspace.identity().inode(),
        artifacts.identity().device(),
        artifacts.identity().inode()
    );
    std::fs::write(
        journal_directory.join("intent"),
        format!("rmc-intent v1\n{header}{}{}", first.0, second.0),
    )?;
    std::fs::write(
        journal_directory.join("journal"),
        format!("rmc-journal v3\n{header}{}{}", first.1, second.1),
    )?;
    if recover_only {
        let report = runtime.recover_workspace(&workspace_path).await?;
        assert_eq!(report.outcome, RecoveryOutcome::Failed);
        assert_eq!(report.source_state, RecoverySourceState::MayHaveChanged);
        assert!(report.graph_refresh_required);
        assert!(!report.graph_refreshed);
        assert!(!report.edit_applied);
        assert!(
            report
                .detail
                .as_deref()
                .unwrap()
                .contains("do not repeat the original edit")
        );
    } else {
        let operation = EditVerb::ModifyBody {
            target: VerbTarget::Qualified("fixture::value".into()),
            replacement_body: "{ 2 }".into(),
        };
        let outcome = runtime.act_edit(&workspace_path, &operation, None).await?;
        assert!(
            matches!(outcome, ActEdit::Refused { reason, .. } if reason.contains("workspace recovery failed"))
        );
    }
    assert_eq!(
        std::fs::read_to_string(workspace_path.join("src/recovered.rs"))?,
        "first recovered\n",
        "recovery must actually change source before the later operation fails"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_path.join("src/conflict.rs"))?,
        "keep existing\n"
    );
    let status = runtime.workspace_freshness(&workspace_path);
    assert!(status.has_pending_edits);
    assert_eq!(status.read_freshness, ReadFreshness::PendingOrInterrupted);
    assert!(matches!(status.recovery, WorkspaceRecovery::Failed { .. }));
    assert!(!runtime.search_cache().is_loading_for_test(&cache_key));
    WorkspaceEditLease::acquire(runtime.artifact_root(), &workspace)?;
    Ok(())
}

struct RecoveryFixture {
    _directory: tempfile::TempDir,
    workspace_path: std::path::PathBuf,
    workspace: WorkspaceFs,
    journal: std::path::PathBuf,
    runtime: RuntimeState,
}

impl RecoveryFixture {
    fn new() -> anyhow::Result<Self> {
        let target =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/shared-recovery-lease");
        std::fs::create_dir_all(&target)?;
        let directory = tempfile::tempdir_in(target)?;
        let workspace_path = directory.path().join("workspace");
        let artifact_path = directory.path().join("artifacts");
        std::fs::create_dir_all(workspace_path.join("src"))?;
        std::fs::create_dir(&artifact_path)?;
        std::fs::write(
            workspace_path.join("src/lib.rs"),
            "pub fn value() -> u32 { 1 }\n",
        )?;
        let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
        let runtime = RuntimeState::standalone(ArtifactRoot::open(&artifact_path)?)?;
        let journal = artifact_path.join(format!(
            ".rmc-journal/workspace-{:016x}-{:016x}",
            workspace.identity().device(),
            workspace.identity().inode()
        ));
        Ok(Self {
            _directory: directory,
            workspace_path,
            workspace,
            journal,
            runtime,
        })
    }

    fn stage(&self) -> anyhow::Result<()> {
        std::fs::write(
            self.workspace_path.join("src/.rmc-stage"),
            "recovered transaction bytes\n",
        )?;
        let record = create_record(&self.workspace, "src/.rmc-stage", "src/recovered.rs")?;
        let artifacts = self.runtime.artifact_root();
        let header = format!(
            "txn {}\nworkspace {} {}\nartifact {} {}\n",
            hex(b"recovery-only"),
            self.workspace.identity().device(),
            self.workspace.identity().inode(),
            artifacts.identity().device(),
            artifacts.identity().inode()
        );
        std::fs::create_dir_all(&self.journal)?;
        std::fs::write(
            self.journal.join("intent"),
            format!("rmc-intent v1\n{header}{}", record.0),
        )?;
        std::fs::write(
            self.journal.join("journal"),
            format!("rmc-journal v3\n{header}{}", record.1),
        )?;
        Ok(())
    }
}

fn request() -> EditVerb {
    EditVerb::ModifyBody {
        target: VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 999 }".into(),
    }
}

#[tokio::test]
async fn recovery_only_clean_workspace_needs_no_graph_or_build_inputs() -> anyhow::Result<()> {
    let fixture = RecoveryFixture::new()?;
    let report = fixture
        .runtime
        .recover_workspace(&fixture.workspace_path)
        .await?;
    assert_eq!(report.outcome, RecoveryOutcome::Clean);
    assert_eq!(report.source_state, RecoverySourceState::Unchanged);
    assert!(!report.edit_applied);
    assert!(!report.graph_refreshed);
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?,
        "pub fn value() -> u32 { 1 }\n"
    );
    assert!(!fixture.journal.join("journal").exists());
    assert!(matches!(
        fixture
            .runtime
            .workspace_freshness(&fixture.workspace_path)
            .recovery,
        WorkspaceRecovery::Clean
    ));
    Ok(())
}

#[tokio::test]
async fn recovery_only_resumes_staged_transaction_without_new_edit_or_token() -> anyhow::Result<()>
{
    let fixture = RecoveryFixture::new()?;
    fixture.stage()?;
    let report = fixture
        .runtime
        .recover_workspace(&fixture.workspace_path)
        .await?;
    assert_eq!(report.outcome, RecoveryOutcome::Recovered);
    assert_eq!(report.source_state, RecoverySourceState::MayHaveChanged);
    assert!(report.graph_refresh_required);
    assert!(!report.graph_refreshed);
    assert!(!report.edit_applied);
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("src/recovered.rs"))?,
        "recovered transaction bytes\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?,
        "pub fn value() -> u32 { 1 }\n"
    );
    assert!(!fixture.journal.join("journal").exists());
    assert!(!fixture.journal.join("intent").exists());
    let repeat = fixture
        .runtime
        .recover_workspace(&fixture.workspace_path)
        .await?;
    assert_eq!(repeat.outcome, RecoveryOutcome::Clean);
    assert_eq!(repeat.source_state, RecoverySourceState::Unchanged);
    assert!(
        repeat.graph_refresh_required,
        "a no-op recovery must not clear the earlier pending graph"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?,
        "pub fn value() -> u32 { 1 }\n"
    );
    Ok(())
}

#[tokio::test]
async fn recovery_only_busy_lease_is_typed_and_does_not_touch_staged_source() -> anyhow::Result<()>
{
    let fixture = RecoveryFixture::new()?;
    fixture.stage()?;
    let before = std::fs::read(fixture.journal.join("journal"))?;
    let held = WorkspaceEditLease::acquire(fixture.runtime.artifact_root(), &fixture.workspace)?;
    let error = fixture
        .runtime
        .recover_workspace(&fixture.workspace_path)
        .await
        .expect_err("external writer owns transaction");
    assert!(
        error.downcast_ref::<WorkspaceSessionBusy>().is_some(),
        "{error:#}"
    );
    assert_eq!(std::fs::read(fixture.journal.join("journal"))?, before);
    assert!(!fixture.workspace_path.join("src/recovered.rs").exists());
    assert!(fixture.workspace_path.join("src/.rmc-stage").exists());
    drop(held);
    Ok(())
}

#[tokio::test]
async fn planning_refuses_pending_journal_without_source_writes_and_names_recovery()
-> anyhow::Result<()> {
    let fixture = RecoveryFixture::new()?;
    fixture.stage()?;
    let before = std::fs::read(fixture.journal.join("journal"))?;
    let check = fixture
        .runtime
        .check_edit(&fixture.workspace_path, &request())
        .await
        .expect_err("check must not replay source");
    let simulate = fixture
        .runtime
        .simulate_edit(&fixture.workspace_path, &request())
        .await
        .expect_err("simulate must not replay source");
    for error in [check, simulate] {
        assert!(
            error.downcast_ref::<WorkspaceRecoveryRequired>().is_some(),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains("act(action=\"recover\")"),
            "{error:#}"
        );
    }
    assert_eq!(std::fs::read(fixture.journal.join("journal"))?, before);
    assert!(!fixture.workspace_path.join("src/recovered.rs").exists());
    assert!(fixture.workspace_path.join("src/.rmc-stage").exists());
    Ok(())
}

#[tokio::test]
async fn recovery_only_success_releases_lease_and_invalidates_search() -> anyhow::Result<()> {
    let fixture = RecoveryFixture::new()?;
    insert_snapshot(
        &fixture.runtime,
        &fixture.workspace,
        &fixture.workspace_path,
    )?;
    let cache_key = SearchRuntimeCacheKey::new(
        &fixture.workspace,
        &fixture.workspace_path,
        "recovery-success",
    );
    fixture
        .runtime
        .search_cache()
        .seed_loading_for_test(cache_key.clone());
    fixture.stage()?;
    let report = fixture
        .runtime
        .recover_workspace(&fixture.workspace_path)
        .await?;
    assert_eq!(report.outcome, RecoveryOutcome::Recovered);
    assert!(report.graph_refresh_required);
    let status = fixture.runtime.workspace_freshness(&fixture.workspace_path);
    assert!(status.has_pending_edits);
    assert_eq!(status.read_freshness, ReadFreshness::PendingOrInterrupted);
    assert!(matches!(status.recovery, WorkspaceRecovery::Recovered));
    assert!(
        !fixture
            .runtime
            .search_cache()
            .is_loading_for_test(&cache_key)
    );
    WorkspaceEditLease::acquire(fixture.runtime.artifact_root(), &fixture.workspace)?;
    Ok(())
}

#[tokio::test]
async fn recovery_only_noop_preserves_freshness_and_search() -> anyhow::Result<()> {
    let fixture = RecoveryFixture::new()?;
    insert_snapshot(
        &fixture.runtime,
        &fixture.workspace,
        &fixture.workspace_path,
    )?;
    let cache_key =
        SearchRuntimeCacheKey::new(&fixture.workspace, &fixture.workspace_path, "recovery-noop");
    fixture
        .runtime
        .search_cache()
        .seed_loading_for_test(cache_key.clone());
    let report = fixture
        .runtime
        .recover_workspace(&fixture.workspace_path)
        .await?;
    assert_eq!(report.outcome, RecoveryOutcome::Clean);
    assert!(!report.graph_refresh_required);
    let status = fixture.runtime.workspace_freshness(&fixture.workspace_path);
    assert!(!status.has_pending_edits);
    assert_eq!(status.read_freshness, ReadFreshness::Fresh);
    assert!(
        fixture
            .runtime
            .search_cache()
            .is_loading_for_test(&cache_key)
    );
    WorkspaceEditLease::acquire(fixture.runtime.artifact_root(), &fixture.workspace)?;
    Ok(())
}
