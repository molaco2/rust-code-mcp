use super::*;
use crate::defaults::automatic_embedding_backend;
use rmc_workspace_fs::ArtifactRoot;

fn artifact_root(path: &std::path::Path) -> ArtifactFs {
    ArtifactRoot::open(path).unwrap().handle()
}

/// An unindexed workspace has nothing to refresh — the reindex skips cleanly (no error, 0 files),
/// before ever touching the indexer. Hermetic: the guard returns when the artifact is absent.
///
/// The content-refresh behavior (a post-edit keyword search reflecting the edit) is deliberately
/// The indexed refresh path itself is covered in `rmc-indexing`; this test covers the absent-index guard.
#[tokio::test]
async fn reindex_skips_cleanly_when_no_index_exists() {
    let td = tempfile::tempdir().expect("tempdir");
    let codebase = td.path().join("codebase");
    std::fs::create_dir_all(&codebase).expect("mk codebase");
    let root = artifact_root(td.path());
    let rel = ArtifactRel::new("missing-tantivy").unwrap();
    let workspace = rmc_workspace_fs::WorkspaceRoot::open(&codebase)
        .unwrap()
        .handle();
    let reindexed = reindex_bm25_incremental(
        workspace,
        &root,
        &rel,
        automatic_embedding_backend(),
        &BuildInputPolicy::default(),
    )
    .await
    .expect("skip is not an error");
    assert_eq!(reindexed, 0);
}

/// The PURE three-way policy (the 4e-review fix): refreshed on `Ok`, invalidated on
/// `Err` + removed, invalidation-FAILED on `Err` + still-present — all branches WITHOUT
/// simulating a real fs-removal failure (the `removed` post-condition is injected directly).
#[test]
fn invalidation_outcome_classifies_all_three_branches() {
    // Reindex succeeded → refreshed with the file count (the `removed` flag is irrelevant).
    assert!(matches!(
        invalidation_outcome(Ok(7), false),
        RefreshOutcome::Refreshed
    ));
    // Reindex failed but the stale index was removed → invalidated ("no stale results" is honest).
    assert!(matches!(
        invalidation_outcome(Err(anyhow::anyhow!("boom")), true),
        RefreshOutcome::Invalidated(_)
    ));
    // Reindex failed AND removal failed / index still present → invalidation failed (may persist).
    assert!(matches!(
        invalidation_outcome(Err(anyhow::anyhow!("boom")), false),
        RefreshOutcome::InvalidationFailed(_)
    ));
}

/// The IMPURE wrapper wires the pure policy to the real fs: a reindex ERROR removes the on-disk
/// index (→ `Invalidated`, removal succeeds on a normal temp dir) and a SUCCESS leaves it intact
/// (→ `Refreshed`). Hermetic over a temp dir.
#[test]
fn invalidate_index_on_error_removes_then_classifies() {
    let td = tempfile::tempdir().expect("tempdir");
    let root = artifact_root(td.path());
    let index = ArtifactRel::new("tantivy").unwrap();

    // Error path: an existing (stale/partial) index is removed → Invalidated.
    root.create_subroot(&index).expect("mk index");
    let out = invalidate_index_on_error(&root, &index, Err(anyhow::anyhow!("reindex boom")));
    assert!(matches!(out, RefreshOutcome::Invalidated(_)));
    assert!(
        root.stat_optional(&index).unwrap().is_none(),
        "a failed reindex invalidates (removes) the stale index so search won't serve it"
    );

    // Success path: the freshly-reindexed index is left intact → Refreshed.
    root.create_subroot(&index).expect("re-mk index");
    let out = invalidate_index_on_error(&root, &index, Ok(3));
    assert!(matches!(out, RefreshOutcome::Refreshed));
    assert!(
        root.stat_optional(&index).unwrap().is_some(),
        "a successful reindex leaves the index in place"
    );
}

#[tokio::test]
async fn ensure_bm25_fresh_auto_indexes_missing_and_stale_without_cargo_metadata() {
    let td = tempfile::tempdir().expect("tempdir");
    let codebase = td.path().join("codebase");
    let artifacts_dir = td.path().join("artifacts");
    std::fs::create_dir_all(codebase.join("src")).expect("mk codebase");
    std::fs::create_dir_all(&artifacts_dir).expect("mk artifacts");
    std::fs::write(
        codebase.join("src/lib.rs"),
        "pub fn first_symbol() -> u32 { 1 }\n",
    )
    .unwrap();

    let workspace = rmc_workspace_fs::WorkspaceRoot::open(&codebase)
        .unwrap()
        .handle();
    let root = artifact_root(&artifacts_dir);
    let rel = ArtifactRel::new("tantivy-auto").unwrap();
    let locks = WorkspaceLockRegistry::new();
    let cache = SearchRuntimeCache::new();
    let policy = BuildInputPolicy::default();

    let cargo_before = rmc_indexing::indexing::cargo_metadata_runs();

    // 1. Cold workspace: upgrades Shared -> Exclusive, builds BM25, downgrades to Shared.
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let first = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("cold ensure_bm25_fresh");
    match first {
        EnsureBm25Outcome::Fresh {
            guard,
            auto_indexed,
            lock_reacquired,
        } => {
            assert!(auto_indexed, "cold call should auto-index");
            assert!(lock_reacquired, "cold call dropped and reacquired lock");
            assert!(!guard.is_exclusive(), "returned guard must be Shared");
            let search = open_bm25_search(root.open_subroot(&rel).unwrap()).unwrap();
            assert!(!search.search("first_symbol", 5).unwrap().is_empty());
            drop(guard);
        }
        other => panic!(
            "expected Fresh(auto_indexed=true), got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    // 2. Warm repeat: stays on Shared fast path with zero reindex.
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let second = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("warm ensure_bm25_fresh");
    assert!(matches!(
        second,
        EnsureBm25Outcome::Fresh {
            auto_indexed: false,
            lock_reacquired: false,
            ..
        }
    ));
    drop(second);

    // 3. Source edit: detects staleness and auto-refreshes transparently.
    std::fs::write(
        codebase.join("src/lib.rs"),
        "pub fn second_symbol() -> u32 { 2 }\n",
    )
    .unwrap();
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let third = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("stale ensure_bm25_fresh");
    match third {
        EnsureBm25Outcome::Fresh {
            guard,
            auto_indexed,
            ..
        } => {
            assert!(auto_indexed, "stale edit should auto-refresh");
            let search = open_bm25_search(root.open_subroot(&rel).unwrap()).unwrap();
            assert!(!search.search("second_symbol", 5).unwrap().is_empty());
            drop(guard);
        }
        _ => panic!("expected Fresh(auto_indexed=true) after source edit"),
    }

    assert_eq!(
        rmc_indexing::indexing::cargo_metadata_runs(),
        cargo_before,
        "default UnitInputs policy must never spawn cargo metadata during ensure_bm25_fresh"
    );
}

#[tokio::test]
async fn ensure_bm25_fresh_broken_file_loop_guard_skips_repeat_rebuilds_until_fixed() {
    let td = tempfile::tempdir().expect("tempdir");
    let codebase = td.path().join("codebase");
    let artifacts_dir = td.path().join("artifacts");
    std::fs::create_dir_all(codebase.join("src")).expect("mk codebase");
    std::fs::create_dir_all(&artifacts_dir).expect("mk artifacts");
    // Invalid UTF-8 triggers a deterministic indexing failure that leaves the marker absent.
    std::fs::write(codebase.join("src/lib.rs"), &[0xff, 0xfe, 0xfd]).unwrap();

    let workspace = rmc_workspace_fs::WorkspaceRoot::open(&codebase)
        .unwrap()
        .handle();
    let root = artifact_root(&artifacts_dir);
    let rel = ArtifactRel::new("tantivy-loop-guard").unwrap();
    let locks = WorkspaceLockRegistry::new();
    let cache = SearchRuntimeCache::new();
    let policy = BuildInputPolicy::default();

    // 1. First attempt fails and records the broken fingerprint in the loop guard.
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let first = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("broken-file first call returns structured outcome");
    let recorded_fp = match first {
        EnsureBm25Outcome::IncompleteOrFailed {
            guard,
            fingerprint: Some(fp),
            ..
        } => {
            assert!(!guard.is_exclusive());
            drop(guard);
            fp
        }
        _ => panic!("expected IncompleteOrFailed with fingerprint on broken file"),
    };

    // 2. Second attempt on unchanged broken workspace short-circuits immediately (no rebuild loop).
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let second = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("broken-file second call skips rebuild");
    match second {
        EnsureBm25Outcome::SkippedAfterFailure {
            guard,
            fingerprint,
            lock_reacquired,
        } => {
            assert!(!lock_reacquired);
            assert_eq!(fingerprint, recorded_fp);
            assert!(!guard.is_exclusive());
            drop(guard);
        }
        _ => panic!("expected SkippedAfterFailure on repeated broken workspace"),
    }

    // 3. Fixing the broken file changes the fingerprint, so the next search indexes cleanly.
    std::fs::write(
        codebase.join("src/lib.rs"),
        "pub fn repaired() -> u32 { 42 }\n",
    )
    .unwrap();
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let third = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("repaired workspace indexes cleanly");
    match third {
        EnsureBm25Outcome::Fresh {
            guard,
            auto_indexed,
            ..
        } => {
            assert!(auto_indexed);
            let search = open_bm25_search(root.open_subroot(&rel).unwrap()).unwrap();
            assert!(!search.search("repaired", 5).unwrap().is_empty());
            drop(guard);
        }
        _ => panic!("expected Fresh(auto_indexed=true) after repairing broken file"),
    }
}

#[tokio::test]
async fn ensure_bm25_fresh_transient_storage_error_does_not_poison_fingerprint() {
    let td = tempfile::tempdir().expect("tempdir");
    let codebase = td.path().join("codebase");
    let artifacts_dir = td.path().join("artifacts");
    std::fs::create_dir_all(codebase.join("src")).expect("mk codebase");
    std::fs::create_dir_all(&artifacts_dir).expect("mk artifacts");
    std::fs::write(
        codebase.join("src/lib.rs"),
        "pub fn recoverable_symbol() -> u32 { 7 }\n",
    )
    .unwrap();

    let workspace = rmc_workspace_fs::WorkspaceRoot::open(&codebase)
        .unwrap()
        .handle();
    let root = artifact_root(&artifacts_dir);
    let rel = ArtifactRel::new("tantivy-blocked").unwrap();
    // Place a regular file where the BM25 index directory must be created to simulate a transient
    // storage obstruction without modifying or corrupting any workspace source file.
    let blocker = artifacts_dir.join("tantivy-blocked");
    std::fs::write(&blocker, b"temporary storage obstruction").unwrap();

    let locks = WorkspaceLockRegistry::new();
    let cache = SearchRuntimeCache::new();
    let policy = BuildInputPolicy::default();

    // 1. Blocked storage returns IncompleteOrFailed with NO cached failure fingerprint.
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let blocked = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("storage obstruction returns structured IncompleteOrFailed");
    match blocked {
        EnsureBm25Outcome::IncompleteOrFailed {
            guard,
            fingerprint,
            error,
        } => {
            assert!(
                fingerprint.is_none(),
                "transient storage error must not cache a failed source fingerprint: {fingerprint:?}"
            );
            assert!(error.is_some());
            drop(guard);
        }
        _ => panic!("expected IncompleteOrFailed while index directory is blocked"),
    }

    // 2. Remove the storage obstruction WITHOUT editing any source file and WITHOUT resetting cache.
    std::fs::remove_file(&blocker).unwrap();

    // 3. The very next call must retry and index cleanly instead of SkippedAfterFailure.
    let shared = locks.lock_shared_root(&workspace, &codebase).await;
    let recovered = ensure_bm25_fresh(shared, &locks, &root, &rel, &policy, &cache)
        .await
        .expect("BM25 must recover automatically after storage obstruction is removed");
    match recovered {
        EnsureBm25Outcome::Fresh {
            guard,
            auto_indexed,
            ..
        } => {
            assert!(auto_indexed);
            let search = open_bm25_search(root.open_subroot(&rel).unwrap()).unwrap();
            assert!(!search.search("recoverable_symbol", 5).unwrap().is_empty());
            drop(guard);
        }
        EnsureBm25Outcome::SkippedAfterFailure { .. } => {
            panic!("transient storage error poisoned the broken-file loop guard");
        }
        EnsureBm25Outcome::IncompleteOrFailed { error, .. } => {
            panic!("expected Fresh after storage recovery, got IncompleteOrFailed: {error:?}");
        }
    }
}
