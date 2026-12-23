// rmc-boundary: legacy-cargo
use crate::state::test_support::*;
use crate::state::*;

/// A runtime with a synthetic snapshot marked pending so reads classify it as
/// `ReadFreshness::PendingOrInterrupted`.
struct PendingReadFixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    workspace_fs: WorkspaceFs,
    runtime: RuntimeState,
}

const READ_HANG: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(feature = "rust-edit")]
fn hex(path: &str) -> String {
    bytes_hex(path.as_bytes())
}

#[cfg(feature = "rust-edit")]
fn bytes_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(feature = "rust-edit")]
fn install_create_recovery_journal(fixture: &MutationFixture, temp: &str, target: &str) {
    use sha2::{Digest, Sha256};
    let workspace = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let temp_rel = rmc_workspace_fs::WorkspaceRel::new(temp).unwrap();
    let identity = workspace.stat(&temp_rel).unwrap();
    let kind = match identity.file_type() {
        rmc_workspace_fs::FileKind::Regular => "f",
        rmc_workspace_fs::FileKind::Directory => "d",
    };
    let file_identity = format!(
        "{}:{}:{kind}:{}:{}:{}",
        identity.device(),
        identity.inode(),
        identity.size(),
        identity.mtime_ns(),
        identity.ctime_ns(),
    );
    let bytes = workspace
        .read_bounded(&temp_rel, rmc_workspace_fs::MAX_READ_BYTES)
        .unwrap();
    let expected = format!(
        "{}:{}:{}",
        identity.size(),
        workspace.mode(&temp_rel).unwrap(),
        bytes_hex(&Sha256::digest(bytes.bytes())),
    );
    let payload = format!("{file_identity}@{expected}");
    let artifact = fixture.runtime.artifact_root();
    let directory = rmc_workspace_fs::ArtifactRel::new(&format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        workspace.identity().device(),
        workspace.identity().inode(),
    ))
    .unwrap();
    artifact.mkdir_all(&directory).unwrap();
    let intent_path = directory.join("intent").unwrap();
    let live = directory.join("journal").unwrap();
    let intent = format!(
        "rmc-intent v1\ntxn {}\nworkspace {} {}\nartifact {} {}\nop create {} {} {}\n",
        hex("recovery"),
        workspace.identity().device(),
        workspace.identity().inode(),
        artifact.identity().device(),
        artifact.identity().inode(),
        hex(temp),
        hex(target),
        expected,
    );
    let journal = format!(
        "rmc-journal v3\ntxn {}\nworkspace {} {}\nartifact {} {}\nop create {} {} {}\n",
        hex("recovery"),
        workspace.identity().device(),
        workspace.identity().inode(),
        artifact.identity().device(),
        artifact.identity().inode(),
        hex(temp),
        hex(target),
        payload,
    );
    artifact
        .write_new_bounded(&intent_path, intent.as_bytes())
        .unwrap();
    artifact
        .write_new_bounded(&live, journal.as_bytes())
        .unwrap();
}

fn pending_read_fixture() -> PendingReadFixture {
    pending_read_fixture_with_runtime(test_runtime())
}

fn pending_read_fixture_with_runtime(runtime: RuntimeState) -> PendingReadFixture {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = \"pending_reads\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("src/lib.rs"),
        "pub fn value() -> i32 { 1 }\n",
    )
    .unwrap();
    let workspace = std::fs::canonicalize(&workspace).unwrap();
    let workspace_id = rmc_graph_model::NodeId::from_components(&["workspace"]);
    let model = rmc_graph_model::ExtractionModel {
        workspace_root: workspace.clone(),
        workspace_hash: rmc_graph_model::workspace_hash(&workspace),
        workspace_id,
        nodes: std::collections::BTreeMap::from([(workspace_id, workspace_node(workspace_id))]),
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: Vec::new(),
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let workspace_fs = runtime.admit_workspace(&workspace).unwrap();
    let graph_store = runtime.workspace_graph_store(&workspace_fs).unwrap();
    let fingerprint = rmc_graph_store::compute_fingerprint(&workspace_fs).unwrap();
    rmc_graph_store::persist_complete_synthetic_model_with_editions(
        &graph_store,
        &fingerprint,
        &model,
        Default::default(),
        rmc_graph_store::GRAPH_NATIVE_EXTRACTOR_VERSION,
        "none: synthetic model",
        rmc_graph_store::GRAPH_NATIVE_EXTRACTION_POLICY_ID,
    )
    .unwrap();
    runtime.edit_sessions().mark_pending(&workspace);
    PendingReadFixture {
        _temp: temp,
        workspace,
        workspace_fs,
        runtime,
    }
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn lifecycle_recovery_reports_recovered_workspace() {
    let fixture = mutation_fixture();
    let temp = "src/.rmc-recovery-test";
    let target = "src/recovered.rs";
    std::fs::write(
        fixture.workspace.join(temp),
        "pub const RECOVERED: bool = true;\n",
    )
    .unwrap();
    install_create_recovery_journal(&fixture, temp, target);

    let act = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, None)
        .await
        .unwrap();
    assert!(matches!(
        act,
        ActEdit::Applied {
            applied: true,
            recovered_prior_transaction: true,
            ..
        }
    ));
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join(target)).unwrap(),
        "pub const RECOVERED: bool = true;\n"
    );
    assert!(!fixture.workspace.join(temp).exists());
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&fixture.workspace)
            .recovery,
        WorkspaceRecovery::Recovered
    );
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn lifecycle_recovery_invalidates_token_and_keeps_reads_stale() {
    let fixture = mutation_fixture();
    let token = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &fixture.op)
        .await
        .unwrap()
        .token;
    let temp = "src/.rmc-recovery-token";
    let target = "src/recovered-token.rs";
    std::fs::write(
        fixture.workspace.join(temp),
        "pub const RECOVERED: bool = true;\n",
    )
    .unwrap();
    install_create_recovery_journal(&fixture, temp, target);
    assert!(matches!(
        fixture.runtime.act_edit(&fixture.workspace, &fixture.op, Some(token)).await.unwrap(),
        ActEdit::Refused { reason, .. } if reason.contains("re-simulate")
    ));
    assert_eq!(
        fixture.runtime.read_freshness(&fixture.workspace),
        ReadFreshness::PendingOrInterrupted,
    );
    assert!(fixture.workspace.join(target).exists());
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn lifecycle_recovery_reports_clean_workspace() {
    let fixture = mutation_fixture();
    assert!(matches!(
        fixture
            .runtime
            .act_edit(&fixture.workspace, &fixture.op, None)
            .await
            .unwrap(),
        ActEdit::Applied { applied: true, .. }
    ));
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&fixture.workspace)
            .recovery,
        WorkspaceRecovery::Clean
    );
}

#[test]
fn lifecycle_recovery_reports_unknown_workspace_as_not_attempted() {
    let runtime = test_runtime();
    let workspace = tempfile::tempdir().unwrap();
    assert_eq!(
        runtime.workspace_freshness(workspace.path()).recovery,
        WorkspaceRecovery::NotAttempted
    );
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn lifecycle_recovery_failure_blocks_mutation_but_status_is_readable() {
    let fixture = mutation_fixture();
    let original = std::fs::read(&fixture.source).unwrap();
    let temp = "src/.rmc-recovery-conflict";
    let target = "src/recovery-conflict.rs";
    std::fs::write(fixture.workspace.join(temp), "new\n").unwrap();
    std::fs::write(fixture.workspace.join(target), "existing\n").unwrap();
    install_create_recovery_journal(&fixture, temp, target);
    let act = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, None)
        .await
        .unwrap();
    assert!(
        matches!(act, ActEdit::Refused { reason, .. } if reason.contains("workspace recovery failed"))
    );
    assert_eq!(std::fs::read(&fixture.source).unwrap(), original);
    assert!(matches!(
        fixture
            .runtime
            .workspace_freshness(&fixture.workspace)
            .recovery,
        WorkspaceRecovery::Failed { .. }
    ));
}

#[tokio::test]
async fn notify_snapshot_republished_clears_pending_and_no_ops_without_session() {
    // RA-FREE / bounded: pending-flag-clear + no-op eviction without a warm session.
    // Warm-session eviction under concurrent rebuild: see
    // `republish_under_lock_evicts_warm_session_and_refuses_deferred_token` (synthetic) and the
    // default-CI RA subset in `edit_refresh_e2e` (PR-34 / M-038).
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();

    let runtime = test_runtime();

    // A workspace marked pending (e.g. by a prior `apply_edit`) gets its read-side flag cleared
    // when a republish lands.
    runtime.edit_sessions().mark_pending(&workspace);
    assert!(runtime.edit_sessions().has_pending_edits(&workspace));
    let guard = runtime
        .workspace_locks()
        .lock_exclusive(&workspace)
        .await
        .unwrap();
    runtime.notify_snapshot_republished(&guard).unwrap();
    drop(guard);
    assert!(
        !runtime.edit_sessions().has_pending_edits(&workspace),
        "a republish must clear the workspace pending-edits flag"
    );

    // No warm session and nothing pending → a republish is a harmless no-op (must not panic, must
    // leave the flag clear).
    let other = temp.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let guard = runtime
        .workspace_locks()
        .lock_exclusive(&other)
        .await
        .unwrap();
    runtime.notify_snapshot_republished(&guard).unwrap();
    assert!(!runtime.edit_sessions().has_pending_edits(&other));
}

/// P10 R2: a republish notification under a shared guard, or under another workspace's guard,
/// is refused and evicts nothing (fail closed); the exclusive guard of the workspace evicts.
#[tokio::test]
async fn notify_snapshot_republished_refuses_shared_and_foreign_guards() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    let other = temp.path().join("other");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&other).unwrap();
    let runtime = test_runtime();
    let workspace_fs = runtime.admit_workspace(&workspace).unwrap();
    runtime.edit_sessions().mark_pending(&workspace);

    let shared = runtime
        .workspace_locks()
        .lock_shared(&workspace)
        .await
        .unwrap();
    assert_eq!(
        runtime.notify_snapshot_republished(&shared),
        Err(WorkspaceLockError::SharedGuard)
    );
    assert_eq!(
        runtime.notify_snapshot_republished_root(&workspace_fs, &shared),
        Err(WorkspaceLockError::SharedGuard)
    );
    drop(shared);
    let foreign = runtime
        .workspace_locks()
        .lock_exclusive(&other)
        .await
        .unwrap();
    assert_eq!(
        runtime.notify_snapshot_republished_root(&workspace_fs, &foreign),
        Err(WorkspaceLockError::OtherWorkspace)
    );
    drop(foreign);
    assert!(
        runtime.edit_sessions().has_pending_edits(&workspace),
        "a refused notification evicted state"
    );

    let exclusive = runtime
        .workspace_locks()
        .lock_exclusive_root(&workspace_fs, &workspace)
        .await;
    assert_eq!(
        runtime.notify_snapshot_republished_root(&workspace_fs, &exclusive),
        Ok(())
    );
    assert!(!runtime.edit_sessions().has_pending_edits(&workspace));
}

/// P10 R4 (build_hypergraph-style): a request that moved its exclusive guard into a
/// runtime-owned sequence (publish window, then eviction) is cancelled mid-sequence; the lock
/// stays held until the eviction ends, so a contender never sees the pre-eviction state.
#[tokio::test]
async fn cancelled_request_keeps_owned_sequence_lock_until_eviction_ends() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let runtime = test_runtime();
    runtime.edit_sessions().mark_pending(&workspace);

    let (published_tx, published_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (request_runtime, request_workspace) = (runtime.clone(), workspace.clone());
    let request = tokio::spawn(async move {
        let guard = request_runtime
            .workspace_locks()
            .lock_exclusive(&request_workspace)
            .await
            .unwrap();
        guard
            .run_owned(move |guard| async move {
                published_tx.send(()).unwrap();
                release_rx.await.unwrap();
                request_runtime.notify_snapshot_republished(&guard)
            })
            .await
    });
    published_rx.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());

    let (contender_runtime, contender_workspace) = (runtime.clone(), workspace.clone());
    let contender = tokio::spawn(async move {
        let _guard = contender_runtime
            .workspace_locks()
            .lock_exclusive(&contender_workspace)
            .await
            .unwrap();
        contender_runtime
            .edit_sessions()
            .has_pending_edits(&contender_workspace)
    });
    runtime.workspace_locks().await_contention(1).await;
    assert!(
        !contender.is_finished(),
        "request cancellation released the lock before the eviction"
    );
    assert!(runtime.edit_sessions().has_pending_edits(&workspace));
    release_tx.send(()).unwrap();
    let pending_at_entry = tokio::time::timeout(std::time::Duration::from_secs(30), contender)
        .await
        .expect("the contender enters after the sequence ends")
        .unwrap();
    assert!(
        !pending_at_entry,
        "the contender entered before the eviction ended"
    );
    assert_eq!(runtime.workspace_locks().waiting_count(), 0);
}

/// Pending clear and stale-token refusal under concurrent rebuild. Locks serialize →
/// republish replaces `CURRENT` and clears pending → deferred token against the prior `graph_id`
/// refuses without writing.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn republish_under_lock_clears_pending_and_refuses_stale_graph_token() {
    let fixture = mutation_fixture();
    let original = std::fs::read_to_string(&fixture.source).unwrap();
    let deferred = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::value".into()),
        replacement_body: "{ 3 }".into(),
    };
    let sim = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &deferred)
        .await
        .unwrap();
    assert!(matches!(sim.gate, GateVerdict::Pass));
    fixture
        .runtime
        .edit_sessions()
        .mark_pending(&fixture.workspace);
    assert!(
        fixture
            .runtime
            .edit_sessions()
            .has_pending_edits(&fixture.workspace)
    );

    let guard = fixture
        .runtime
        .workspace_locks()
        .lock_exclusive(&fixture.workspace)
        .await
        .unwrap();
    let build_runtime = fixture.runtime.clone();
    let build_root = fixture.workspace.clone();
    let build = tokio::spawn(async move {
        let lock = build_runtime
            .workspace_locks()
            .lock_exclusive(&build_root)
            .await
            .unwrap();
        // Add an unrelated file so rebuilding CURRENT advances `graph_id` while `src/lib.rs`
        // remains untouched.
        std::fs::write(build_root.join("src/extra.rs"), "pub fn extra() {}\n").unwrap();
        let workspace_fs = build_runtime.admit_workspace(&build_root).unwrap();
        build_runtime
            .build_graph_snapshot(&workspace_fs, BuildOptions::legacy_cargo())
            .unwrap();
        build_runtime.notify_snapshot_republished(&lock).unwrap();
    });
    fixture.runtime.workspace_locks().await_contention(1).await;
    assert!(
        !build.is_finished(),
        "republish must block on the held workspace lock"
    );
    drop(guard);
    build.await.expect("build task panicked");

    assert!(
        !fixture
            .runtime
            .edit_sessions()
            .has_pending_edits(&fixture.workspace)
    );
    let acted = fixture
        .runtime
        .act_edit(&fixture.workspace, &deferred, Some(sim.token))
        .await
        .unwrap();
    match acted {
        ActEdit::Refused { reason, .. } => assert!(
            reason.contains("graph rebuilt since simulate"),
            "deferred act after republish must refuse on stale graph_id, got: {reason}"
        ),
        other => panic!("expected Refused after republish, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&fixture.source).unwrap(),
        original,
        "stale deferred plan must not write"
    );
}

/// A named clear admits A before waiting for its guard. Reusing that path for B must not let
/// the clear touch B's cache, tracking, or pending state while B's own shared guard is still held.
#[tokio::test]
async fn queued_clear_keeps_replacement_workspace_state_under_its_live_guard() {
    for scope in [
        RuntimeClearScope::All,
        RuntimeClearScope::Workspace,
        RuntimeClearScope::SearchCacheOnly,
        RuntimeClearScope::SyncTrackingOnly,
    ] {
        let sync = Arc::new(SyncManager::new(300));
        let runtime = RuntimeState::with_sync_manager(Arc::clone(&sync), artifact_root()).unwrap();
        let a = pending_read_fixture_with_runtime(runtime.clone());
        let b = pending_read_fixture_with_runtime(runtime.clone());
        let a_key = crate::SearchRuntimeCacheKey::new(&a.workspace_fs, &a.workspace, "test-clear");
        let b_key = crate::SearchRuntimeCacheKey::new(&b.workspace_fs, &b.workspace, "test-clear");
        runtime.search_cache().seed_loading_for_test(a_key.clone());
        runtime.search_cache().seed_loading_for_test(b_key.clone());
        sync.track_directory(a.workspace.clone()).await;
        sync.track_directory(b.workspace.clone()).await;

        let held_a = runtime
            .workspace_locks()
            .lock_exclusive_root(&a.workspace_fs, &a.workspace)
            .await;
        let held_b = runtime
            .workspace_locks()
            .lock_shared_root(&b.workspace_fs, &b.workspace)
            .await;
        assert_eq!(
            runtime.observe_session(&held_b).freshness,
            ReadFreshness::PendingOrInterrupted
        );
        let (clear_runtime, clear_label) = (runtime.clone(), a.workspace.clone());
        let clear = tokio::spawn(async move {
            clear_runtime
                .clear(RuntimeClearRequest {
                    scope,
                    workspace: Some(clear_label),
                })
                .await
        });
        tokio::time::timeout(READ_HANG, runtime.workspace_locks().await_contention(1))
            .await
            .expect("the clear queued after admitting A");
        assert!(!clear.is_finished());

        std::fs::rename(&a.workspace, a._temp.path().join("parked")).unwrap();
        std::fs::rename(&b.workspace, &a.workspace).unwrap();
        assert_eq!(
            runtime.admit_workspace(&a.workspace).unwrap().identity(),
            b.workspace_fs.identity()
        );
        drop(held_a);
        let report = tokio::time::timeout(READ_HANG, clear)
            .await
            .expect("A's clear finishes with B's guard still held")
            .expect("clear joins")
            .expect("clear succeeds");

        assert_eq!(report.scope, scope);
        assert_eq!(report.workspace, Some(a.workspace.display().to_string()));
        assert_eq!(
            report.search_cache_entries_cleared, 0,
            "loading slots are not counted as loaded entries"
        );
        let clears_session = matches!(scope, RuntimeClearScope::All | RuntimeClearScope::Workspace);
        let clears_cache = clears_session || scope == RuntimeClearScope::SearchCacheOnly;
        let clears_tracking = clears_session || scope == RuntimeClearScope::SyncTrackingOnly;
        assert_eq!(report.edit_sessions_cleared, usize::from(clears_session));
        assert_eq!(
            report.sync_directories_untracked,
            usize::from(clears_tracking)
        );
        assert_eq!(
            runtime.search_cache().is_loading_for_test(&a_key),
            !clears_cache
        );
        assert_eq!(
            runtime
                .edit_sessions()
                .has_pending_edits_root_for_test(&a.workspace_fs),
            !clears_session
        );

        assert!(
            runtime.search_cache().is_loading_for_test(&b_key),
            "B's in-flight cache slot was cleared under A's guard"
        );
        assert!(
            runtime
                .edit_sessions()
                .has_pending_edits_root_for_test(&b.workspace_fs),
            "B's pending state was cleared under A's guard"
        );
        assert_eq!(
            runtime.observe_session(&held_b).freshness,
            ReadFreshness::PendingOrInterrupted,
            "B's live freshness state is unchanged"
        );
        let mut expected_tracking = vec![b.workspace.clone()];
        if !clears_tracking {
            expected_tracking.push(a.workspace.clone());
        }
        expected_tracking.sort();
        assert_eq!(
            sync.get_tracked_directories().await,
            expected_tracking,
            "only A's captured tracking identity may be removed"
        );
        assert_eq!(runtime.workspace_locks().waiting_count(), 0);
    }
}

/// Named and global clears keep their guard through the awaited tracking removal and the
/// later pending-flag clear, even when the caller drops its request future at that await.
#[tokio::test]
async fn cancelled_clear_keeps_guard_until_untracking_and_session_eviction_end() {
    for named in [true, false] {
        let sync = Arc::new(SyncManager::new(300));
        let runtime = RuntimeState::with_sync_manager(Arc::clone(&sync), artifact_root()).unwrap();
        let fixture = pending_read_fixture_with_runtime(runtime.clone());
        let key = crate::SearchRuntimeCacheKey::new(
            &fixture.workspace_fs,
            &fixture.workspace,
            "test-cancel-clear",
        );
        runtime.search_cache().seed_loading_for_test(key.clone());
        sync.track_directory(fixture.workspace.clone()).await;
        let (held_tracking, untrack_started) = sync.hold_untracking_for_test().await;
        let (clear_runtime, clear_workspace) =
            (runtime.clone(), named.then(|| fixture.workspace.clone()));
        let request = tokio::spawn(async move {
            clear_runtime
                .clear(RuntimeClearRequest {
                    scope: RuntimeClearScope::All,
                    workspace: clear_workspace,
                })
                .await
        });
        tokio::time::timeout(READ_HANG, untrack_started)
            .await
            .expect("clear reached the awaited tracking lock")
            .expect("tracking signal");
        assert!(
            !runtime.search_cache().is_loading_for_test(&key),
            "clear's cache step already finished"
        );
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(
            runtime
                .edit_sessions()
                .has_pending_edits_root_for_test(&fixture.workspace_fs)
        );

        let (reader_runtime, workspace_fs, workspace) = (
            runtime.clone(),
            fixture.workspace_fs.clone(),
            fixture.workspace.clone(),
        );
        let reader = tokio::spawn(async move {
            let guard = reader_runtime
                .workspace_locks()
                .lock_shared_root(&workspace_fs, &workspace)
                .await;
            (
                reader_runtime.observe_session(&guard).freshness,
                reader_runtime
                    .edit_sessions()
                    .has_pending_edits_root_for_test(&workspace_fs),
            )
        });
        tokio::time::timeout(READ_HANG, runtime.workspace_locks().await_contention(1))
            .await
            .expect("reader queued behind the owned clear");
        assert!(
            !reader.is_finished(),
            "caller cancellation released clear's guard too early"
        );
        drop(held_tracking);
        let (freshness, pending) = tokio::time::timeout(READ_HANG, reader)
            .await
            .expect("reader enters after the whole clear ends")
            .expect("reader joins");
        assert_eq!(freshness, ReadFreshness::Fresh);
        assert!(!pending, "reader entered before pending clear ended");
        assert_eq!(sync.tracked_count().await, 0);
        assert_eq!(runtime.workspace_locks().waiting_count(), 0);
    }
}

/// Same-root guards from another registry do not exclude this runtime's edits. They must not
/// evict or clear runtime state; own exclusive guards succeed.
#[tokio::test]
async fn guards_from_another_registry_cannot_read_or_evict_runtime_sessions() {
    let fixture = pending_read_fixture();
    let other_locks = WorkspaceLockRegistry::new();
    let foreign = other_locks
        .lock_exclusive_root(&fixture.workspace_fs, &fixture.workspace)
        .await;
    assert_eq!(
        fixture.runtime.observe_session(&foreign).freshness,
        ReadFreshness::PendingOrInterrupted
    );
    assert_eq!(
        fixture.runtime.notify_snapshot_republished(&foreign),
        Err(WorkspaceLockError::WrongRegistry)
    );
    assert_eq!(
        fixture
            .runtime
            .notify_snapshot_republished_root(&fixture.workspace_fs, &foreign),
        Err(WorkspaceLockError::WrongRegistry)
    );
    assert!(
        fixture
            .runtime
            .edit_sessions()
            .has_pending_edits_root_for_test(&fixture.workspace_fs)
    );

    let own = fixture
        .runtime
        .workspace_locks()
        .lock_exclusive_root(&fixture.workspace_fs, &fixture.workspace)
        .await;
    assert_eq!(
        fixture.runtime.observe_session(&own).freshness,
        ReadFreshness::PendingOrInterrupted
    );
    assert_eq!(fixture.runtime.notify_snapshot_republished(&own), Ok(()));
    assert!(
        !fixture
            .runtime
            .edit_sessions()
            .has_pending_edits_root_for_test(&fixture.workspace_fs)
    );
    assert_eq!(
        fixture.runtime.observe_session(&own).freshness,
        ReadFreshness::Fresh
    );
}

/// Per-call OS writer leases require an exclusive local guard (shared guards fail closed).
#[tokio::test]
async fn lease_under_requires_the_workspace_exclusive_guard() {
    let fixture = pending_read_fixture();
    let locks = fixture.runtime.workspace_locks();
    let shared = locks
        .lock_shared_root(&fixture.workspace_fs, &fixture.workspace)
        .await;
    let err = match fixture
        .runtime
        .edit_sessions()
        .lease_under(&shared, fixture.runtime.artifact_root())
    {
        Ok(_) => panic!("shared guard cannot acquire a writer lease"),
        Err(err) => err,
    };
    assert_eq!(
        err.downcast_ref::<WorkspaceLockError>(),
        Some(&WorkspaceLockError::SharedGuard)
    );
    drop(shared);

    let exclusive = locks
        .lock_exclusive_root(&fixture.workspace_fs, &fixture.workspace)
        .await;
    let lease = fixture
        .runtime
        .edit_sessions()
        .lease_under(&exclusive, fixture.runtime.artifact_root())
        .expect("exclusive guard acquires a per-call writer lease");
    drop(lease);
    // Dropping the per-call lease releases the OS lock immediately.
    rmc_graph_store::WorkspaceEditLease::acquire(
        fixture.runtime.artifact_root(),
        &fixture.workspace_fs,
    )
    .expect("dropping per-call lease releases OS lock immediately");
}

/// An edit in flight holds the exclusive guard. A guarded reader waits for the edit's exclusive
/// guard in the registry and then observes the post-edit freshness cleanly.
#[tokio::test]
async fn a_guarded_reader_waits_for_an_edit_in_flight_instead_of_reporting_busy() {
    let fixture = pending_read_fixture();
    let locks = fixture.runtime.workspace_locks().clone();
    let exclusive = locks
        .lock_exclusive_root(&fixture.workspace_fs, &fixture.workspace)
        .await;
    let lease = fixture
        .runtime
        .edit_sessions()
        .lease_under(&exclusive, fixture.runtime.artifact_root())
        .unwrap();
    assert_eq!(
        fixture.runtime.read_freshness(&fixture.workspace),
        ReadFreshness::PendingOrInterrupted
    );

    let (runtime, workspace_fs, workspace) = (
        fixture.runtime.clone(),
        fixture.workspace_fs.clone(),
        fixture.workspace.clone(),
    );
    let reader = tokio::spawn(async move {
        let guard = runtime
            .workspace_locks()
            .lock_shared_root(&workspace_fs, &workspace)
            .await;
        let (_guard, freshness) = guard
            .run_blocking(move |guard| runtime.observe_session(guard).freshness)
            .await
            .expect("read task");
        freshness
    });
    locks.await_contention(1).await;
    assert!(
        !reader.is_finished(),
        "the reader waits for the edit's exclusive guard"
    );
    drop(lease);
    drop(exclusive);
    let freshness = tokio::time::timeout(READ_HANG, reader)
        .await
        .expect("reader finishes")
        .expect("reader joins");
    assert_eq!(freshness, ReadFreshness::PendingOrInterrupted);
}

/// Concurrent guarded readers never contend with each other on any warm-session mutex. Twelve
/// readers hold the shared guard at the same time (a barrier on their blocking threads) and each
/// observes freshness cleanly.
#[tokio::test]
async fn guarded_session_reads_of_concurrent_readers_never_return_busy() {
    const READERS: usize = 12;
    let fixture = pending_read_fixture();
    let barrier = Arc::new(std::sync::Barrier::new(READERS));
    let readers = (0..READERS)
        .map(|_| {
            let (runtime, workspace_fs, workspace, barrier) = (
                fixture.runtime.clone(),
                fixture.workspace_fs.clone(),
                fixture.workspace.clone(),
                Arc::clone(&barrier),
            );
            tokio::spawn(async move {
                let guard = runtime
                    .workspace_locks()
                    .lock_shared_root(&workspace_fs, &workspace)
                    .await;
                let (_guard, reads) = guard
                    .run_blocking(move |guard| {
                        barrier.wait();
                        (0..200)
                            .map(|_| runtime.observe_session(guard).freshness)
                            .collect::<Vec<_>>()
                    })
                    .await
                    .expect("read task");
                reads
            })
        })
        .collect::<Vec<_>>();
    for reader in readers {
        let reads = tokio::time::timeout(READ_HANG, reader)
            .await
            .expect("reader finishes")
            .expect("reader joins");
        for freshness in reads {
            assert_eq!(freshness, ReadFreshness::PendingOrInterrupted);
        }
    }
}
