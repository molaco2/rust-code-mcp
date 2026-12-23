// rmc-boundary: legacy-cargo
use crate::state::test_support::*;
use crate::state::*;

fn assert_unwrap_body_preflight(error: &anyhow::Error) {
    let edit_error = error
        .downcast_ref::<EditError>()
        .unwrap_or_else(|| panic!("expected EditError::BodyPreflight, got {error:#}"));
    let EditError::BodyPreflight { findings } = edit_error else {
        panic!("expected EditError::BodyPreflight, got {edit_error}");
    };
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].code, "panic_unwrap_forbidden");
    assert_eq!(findings[0].byte_start, 8);
    assert_eq!(findings[0].byte_end, 14);
    assert_eq!(findings[0].line, 1);
    assert_eq!(findings[0].column, 9);
}

#[tokio::test]
async fn semantic_simulate_check_act_preserve_effects() {
    let fixture = mutation_fixture();
    let original = std::fs::read(&fixture.source).unwrap();
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &fixture.op)
        .await
        .unwrap();
    let checked = fixture
        .runtime
        .check_edit(&fixture.workspace, &fixture.op)
        .await
        .unwrap();
    assert_eq!(checked.diff_summary, diff_summary(&simulated.effects));
    assert_eq!(checked.gate, simulated.gate);
    assert_eq!(checked.quality, simulated.quality);
    assert_eq!(std::fs::read(&fixture.source).unwrap(), original);
    let acted = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, Some(simulated.token))
        .await
        .unwrap();
    assert!(matches!(
        acted,
        ActEdit::Applied { applied: true, ref quality, .. } if quality == &simulated.quality
    ));
    assert_eq!(
        std::fs::read_to_string(&fixture.source).unwrap(),
        "pub fn value() -> i32 { 2 }\n"
    );
}

fn build_real_snapshot(fixture: &MutationFixture) -> String {
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    fixture
        .runtime
        .build_graph_snapshot(&workspace_fs, BuildOptions::legacy_cargo())
        .unwrap();
    let graph_store = fixture
        .runtime
        .workspace_graph_store(&workspace_fs)
        .unwrap();
    rmc_graph_store::current_graph_id(&graph_store)
        .unwrap()
        .expect("published snapshot")
}

#[tokio::test]
async fn check_on_a_stale_cargo_snapshot_refuses_without_rebuilding() {
    let fixture = mutation_fixture();
    fixture
        .runtime
        .simulate_edit(&fixture.workspace, &rename_value())
        .await
        .unwrap();
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let graph_store = fixture
        .runtime
        .workspace_graph_store(&workspace_fs)
        .unwrap();
    let graph_before = rmc_graph_store::current_graph_id(&graph_store)
        .unwrap()
        .expect("published snapshot");
    // An analyzed input appears after the snapshot was published; check never rebuilds.
    std::fs::write(
        fixture.workspace.join("src/extra.rs"),
        "pub fn extra() {}\n",
    )
    .unwrap();
    let original = std::fs::read(&fixture.source).unwrap();
    let _ = graph_publish_probe::take();
    let error = fixture
        .runtime
        .check_edit(&fixture.workspace, &rename_value())
        .await
        .expect_err("a stale snapshot refuses the check");
    assert!(
        matches!(
            error.downcast_ref::<EditSessionError>(),
            Some(EditSessionError::StaleSnapshot(_))
        ),
        "expected typed EditSessionError::StaleSnapshot, got: {error:#}"
    );
    assert_eq!(
        graph_publish_probe::take(),
        0,
        "check never rebuilds or publishes"
    );
    assert_eq!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .as_deref(),
        Some(graph_before.as_str()),
        "CURRENT snapshot is unchanged"
    );
    assert_no_write(&fixture, &original);
}

/// P09 SF4 (review R5 finding 1): a delete-cascade discovery never builds, publishes, or runs a
/// resolving `cargo metadata` (which writes `Cargo.lock`). Without `Cargo.lock` the locked probe
/// refuses cleanly; after a real build it reads the fresh snapshot read-only; after a source
/// change it refuses as `StaleSnapshot` without rebuilding or touching `Cargo.lock`.
#[tokio::test]
async fn delete_cascade_discovery_never_builds_publishes_evicts_or_resolves_the_lock() {
    let fixture = mutation_fixture();
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let graph_store = fixture
        .runtime
        .workspace_graph_store(&workspace_fs)
        .unwrap();
    let synthetic_graph = rmc_graph_store::open_current(&graph_store)
        .unwrap()
        .expect("a published snapshot")
        .graph_id()
        .to_owned();
    let lock = fixture.workspace.join("Cargo.lock");
    assert!(
        !lock.exists(),
        "fixture starts without Cargo.lock so locked probe can be tested"
    );
    let target = rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::value".into());
    let limits = rmc_edit_driver::DeleteCascadeLimits::default();

    let _ = graph_publish_probe::take();
    let error = fixture
        .runtime
        .discover_delete_cascade(&fixture.workspace, &target, limits)
        .await
        .expect_err("the locked probe does not admit a workspace without Cargo.lock");
    assert_eq!(
        graph_publish_probe::take(),
        0,
        "no rebuild on missing Cargo.lock"
    );
    assert!(
        error.downcast_ref::<EditSessionError>().is_some(),
        "a typed session refusal: {error:#}"
    );
    assert!(
        !lock.exists(),
        "no resolving `cargo metadata` wrote Cargo.lock"
    );
    assert_eq!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .as_deref(),
        Some(synthetic_graph.as_str()),
        "nothing was published"
    );

    let real_graph = build_real_snapshot(&fixture);
    let locked_bytes = std::fs::read(&lock).expect("real build wrote Cargo.lock");
    let _ = graph_publish_probe::take();
    let read = fixture
        .runtime
        .discover_delete_cascade(&fixture.workspace, &target, limits)
        .await;
    assert_eq!(
        graph_publish_probe::take(),
        0,
        "no ensure_snapshot_current or rebuild"
    );
    match read {
        Ok(proposal) => assert!(!proposal.executable, "a public root: {proposal:?}"),
        Err(error) => assert!(
            error.downcast_ref::<EditSessionError>().is_none(),
            "fresh snapshot must be admitted read-only: {error:#}"
        ),
    }
    assert_eq!(std::fs::read(&lock).unwrap(), locked_bytes);
    assert_eq!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .as_deref(),
        Some(real_graph.as_str()),
    );

    let original = std::fs::read(&fixture.source).unwrap();
    std::fs::write(&fixture.source, "pub fn value() -> i32 { 5 }\n").unwrap();
    let changed = std::fs::read(&fixture.source).unwrap();
    let _ = graph_publish_probe::take();
    let error = fixture
        .runtime
        .discover_delete_cascade(&fixture.workspace, &target, limits)
        .await
        .expect_err("a stale snapshot refuses");
    assert_eq!(
        graph_publish_probe::take(),
        0,
        "no ensure_snapshot_current or rebuild"
    );
    assert!(
        matches!(
            error.downcast_ref::<EditSessionError>(),
            Some(EditSessionError::StaleSnapshot(_))
        ),
        "{error:#}"
    );
    assert_eq!(std::fs::read(&fixture.source).unwrap(), changed);
    assert_eq!(std::fs::read(&lock).unwrap(), locked_bytes);
    assert_eq!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .as_deref(),
        Some(real_graph.as_str()),
    );
    std::fs::write(&fixture.source, &original).unwrap();
    assert_no_write(&fixture, &original);
}

/// P10 R4: `check_edit` runs its whole locked sequence on one blocking task that owns the
/// exclusive guard, so a cancelled request keeps the lock until that task ends.
#[tokio::test]
async fn cancelled_check_request_keeps_lock_until_its_blocking_sequence_ends() {
    let fixture = mutation_fixture();
    build_real_snapshot(&fixture);
    let original = std::fs::read(&fixture.source).unwrap();
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let _hook = super::before_check_plan_hook::install(workspace_fs.identity(), move |_| {
        let _ = started_tx.send(());
        let _ = release_rx.recv();
    });

    let (runtime, workspace, op) = (
        fixture.runtime.clone(),
        fixture.workspace.clone(),
        fixture.op.clone(),
    );
    let request = tokio::spawn(async move { runtime.check_edit(&workspace, &op).await });
    started_rx
        .await
        .expect("check_edit entered its blocking task under the exclusive lock");

    let locks = fixture.runtime.workspace_locks().clone();
    let contender_workspace = fixture.workspace.clone();
    let contender = tokio::spawn(async move {
        let _guard = locks.lock_exclusive(&contender_workspace).await.unwrap();
    });
    fixture.runtime.workspace_locks().await_contention(1).await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert!(
        !contender.is_finished(),
        "request cancellation released the check's lock early"
    );

    release_tx.send(()).unwrap();
    contender.await.unwrap();
    assert_no_write(&fixture, &original);
}

#[tokio::test]
async fn development_check_is_read_only() {
    let fixture = mutation_fixture();
    build_real_snapshot(&fixture);
    let original = std::fs::read(&fixture.source).unwrap();

    let checked = fixture
        .runtime
        .check_edit(&fixture.workspace, &fixture.op)
        .await
        .unwrap();
    assert!(matches!(checked.gate, GateVerdict::Pass));
    assert_no_write(&fixture, &original);
}

#[tokio::test]
async fn check_simulate_and_act_share_body_preflight() {
    let fixture = mutation_fixture();
    build_real_snapshot(&fixture);
    let workspace = fixture.workspace;
    let config = "[enforcement.body_preflight]\nforbid_unwrap = true\n";
    std::fs::write(workspace.join("rmc.toml"), config).unwrap();
    let op = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::value".to_string()),
        replacement_body: "{ value.unwrap() }".to_string(),
    };

    let check_error = fixture
        .runtime
        .check_edit(&workspace, &op)
        .await
        .expect_err("configured unwrap must refuse check");
    assert_unwrap_body_preflight(&check_error);

    let simulate_error = fixture
        .runtime
        .simulate_edit(&workspace, &op)
        .await
        .expect_err("configured unwrap must refuse simulate");
    assert_unwrap_body_preflight(&simulate_error);

    let act_error = fixture
        .runtime
        .act_edit(&workspace, &op, None)
        .await
        .expect_err("configured unwrap must refuse act");
    assert_unwrap_body_preflight(&act_error);

    assert_eq!(
        std::fs::read_to_string(workspace.join("rmc.toml")).unwrap(),
        config
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("src/lib.rs")).unwrap(),
        "pub fn value() -> i32 { 1 }\n"
    );
}

/// Slice 5a review finding 1: simulating an edit in `a.rs` warms the session; adding a new
/// function to an untracked file `b.rs` must cause a subsequent `simulate` targeting `b::added`
/// to see the stale source fingerprint, rebuild `CURRENT`, and succeed (never `TargetNotFound`)
/// while preserving the tracked baseline for `a.rs`.
#[tokio::test]
async fn warm_simulate_rebuilds_when_untracked_file_adds_a_new_function() {
    let fixture = mutation_fixture();
    let workspace = fixture.workspace;
    std::fs::write(workspace.join("src/lib.rs"), "pub mod a;\npub mod b;\n").unwrap();
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        workspace.join("src/b.rs"),
        "pub fn existing() -> i32 { 2 }\n",
    )
    .unwrap();

    let edit_a = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::a::first".to_string()),
        replacement_body: "{ 10 }".to_string(),
    };
    fixture
        .runtime
        .simulate_edit(&workspace, &edit_a)
        .await
        .expect("initial simulate in a.rs warms the session");

    // Add a brand-new function to existing `src/b.rs` (untracked by the first simulate).
    std::fs::write(
        workspace.join("src/b.rs"),
        "pub fn existing() -> i32 { 2 }\npub fn added() -> i32 { 9 }\n",
    )
    .unwrap();

    let edit_b_added = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::b::added".to_string()),
        replacement_body: "{ 99 }".to_string(),
    };
    let simulated = fixture
        .runtime
        .simulate_edit(&workspace, &edit_b_added)
        .await
        .expect("warm simulate must rebuild when untracked b.rs adds a new function");
    assert!(matches!(simulated.gate, GateVerdict::Pass));

    // The baseline for `src/a.rs` survived the rebuild, so a later external edit to `a.rs` is
    // still detected.
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 77 }\n").unwrap();
    let freshness = fixture.runtime.workspace_freshness(&workspace);
    assert!(freshness.externally_dirty);
    assert_eq!(
        freshness.externally_dirty_files,
        vec!["src/a.rs".to_string()]
    );
}

/// Compound case of Slice 5a review finding 1: `a.rs` (tracked) is edited externally AND a new
/// function is added to `b.rs` (untracked). Simulating `b::added` must still find and plan
/// `b::added` while preserving `a.rs`'s external drift and bumped epoch.
#[tokio::test]
async fn warm_simulate_rebuilds_for_new_function_while_preserving_tracked_file_drift() {
    let fixture = mutation_fixture();
    let workspace = fixture.workspace;
    std::fs::write(workspace.join("src/lib.rs"), "pub mod a;\npub mod b;\n").unwrap();
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        workspace.join("src/b.rs"),
        "pub fn existing() -> i32 { 2 }\n",
    )
    .unwrap();

    let edit_a = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::a::first".to_string()),
        replacement_body: "{ 10 }".to_string(),
    };
    fixture
        .runtime
        .simulate_edit(&workspace, &edit_a)
        .await
        .expect("initial simulate in a.rs warms the session");

    // Edit tracked `src/a.rs` AND add a new function to untracked `src/b.rs`.
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 42 }\n").unwrap();
    std::fs::write(
        workspace.join("src/b.rs"),
        "pub fn existing() -> i32 { 2 }\npub fn added() -> i32 { 9 }\n",
    )
    .unwrap();

    let edit_b_added = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::b::added".to_string()),
        replacement_body: "{ 99 }".to_string(),
    };
    let simulated = fixture
        .runtime
        .simulate_edit(&workspace, &edit_b_added)
        .await
        .expect(
            "simulate targeting newly added b::added must succeed despite tracked drift in a.rs",
        );
    assert!(matches!(simulated.gate, GateVerdict::Pass));

    let freshness = fixture.runtime.workspace_freshness(&workspace);
    assert!(
        freshness.externally_dirty,
        "tracked drift in src/a.rs must be preserved after rebuild"
    );
    assert_eq!(freshness.external_edit_epoch, 1);
    assert_eq!(
        freshness.externally_dirty_files,
        vec!["src/a.rs".to_string()]
    );
}

/// Slice 5b review finding 1: an external edit to a tracked file causes a subsequent `simulate`
/// touching that same file to refuse with `ExternalDrift` (without silently adopting the drift as
/// the new baseline), while still allowing an unrelated file to be simulated cleanly.
#[tokio::test]
async fn simulate_refuses_external_drift_on_touched_file_while_allowing_unrelated_file() {
    let fixture = mutation_fixture();
    let workspace = fixture.workspace;
    std::fs::write(workspace.join("src/lib.rs"), "pub mod a;\npub mod b;\n").unwrap();
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 1 }\n").unwrap();
    std::fs::write(workspace.join("src/b.rs"), "pub fn second() -> i32 { 2 }\n").unwrap();

    let edit_a = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::a::first".to_string()),
        replacement_body: "{ 10 }".to_string(),
    };
    fixture
        .runtime
        .simulate_edit(&workspace, &edit_a)
        .await
        .expect("initial simulate seeds baseline for src/a.rs");
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&workspace)
            .external_edit_epoch,
        0
    );

    // Out-of-band edit to tracked `src/a.rs`.
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 42 }\n").unwrap();

    // Simulating an edit touching `src/a.rs` must refuse with ExternalDrift (not adopt the new bytes).
    let err = fixture
        .runtime
        .simulate_edit(&workspace, &edit_a)
        .await
        .expect_err("simulate touching externally edited src/a.rs must refuse with ExternalDrift");
    assert!(
        matches!(
            err.downcast_ref::<EditError>(),
            Some(EditError::SessionApply {
                source: EditSessionError::ExternalDrift(path),
            }) if path == Path::new("src/a.rs")
        ),
        "expected ExternalDrift(src/a.rs), got: {err:#}"
    );
    let status = fixture.runtime.workspace_freshness(&workspace);
    assert!(status.externally_dirty);
    assert_eq!(status.external_edit_epoch, 1);
    assert_eq!(status.externally_dirty_files, vec!["src/a.rs".to_string()]);

    // Repeated refused simulate on the same dirty bytes does not inflate the epoch.
    let err2 = fixture
        .runtime
        .simulate_edit(&workspace, &edit_a)
        .await
        .expect_err("repeated simulate on same dirty bytes must still refuse");
    assert!(format!("{err2:#}").contains("external drift"), "{err2:#}");
    assert_eq!(
        fixture
            .runtime
            .workspace_freshness(&workspace)
            .external_edit_epoch,
        1
    );

    // Simulating an unrelated file (`src/b.rs`) still succeeds while preserving `src/a.rs` drift.
    let edit_b = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::b::second".to_string()),
        replacement_body: "{ 20 }".to_string(),
    };
    let sim_b = fixture
        .runtime
        .simulate_edit(&workspace, &edit_b)
        .await
        .expect("unrelated file b.rs must remain simulatable");
    assert!(matches!(sim_b.gate, GateVerdict::Pass));
    let after = fixture.runtime.workspace_freshness(&workspace);
    assert!(after.externally_dirty);
    assert_eq!(after.external_edit_epoch, 1);
    assert_eq!(after.externally_dirty_files, vec!["src/a.rs".to_string()]);
}

/// Slice 5b review finding 2: read-only `check_edit` uses fingerprint-first + `--locked --offline`
/// probe and never creates a missing `Cargo.lock`, on either a fresh or stale snapshot.
#[tokio::test]
async fn check_edit_never_creates_missing_cargo_lock() {
    let fixture = mutation_fixture();
    let lock = fixture.workspace.join("Cargo.lock");
    assert!(!lock.exists(), "fixture starts without Cargo.lock");

    // Fresh synthetic snapshot without Cargo.lock: locked probe refuses cleanly without creating Cargo.lock.
    let err_fresh = fixture
        .runtime
        .check_edit(&fixture.workspace, &fixture.op)
        .await
        .expect_err("locked probe refuses workspace without Cargo.lock");
    assert!(
        err_fresh.downcast_ref::<EditSessionError>().is_some(),
        "expected typed EditSessionError, got: {err_fresh:#}"
    );
    assert!(
        !lock.exists(),
        "fresh check_edit must never create Cargo.lock"
    );

    // Stale synthetic snapshot without Cargo.lock: fingerprint check refuses as StaleSnapshot without Cargo.lock.
    std::fs::write(&fixture.source, "pub fn value() -> i32 { 9 }\n").unwrap();
    let err_stale = fixture
        .runtime
        .check_edit(&fixture.workspace, &fixture.op)
        .await
        .expect_err("stale snapshot refuses check_edit");
    assert!(
        matches!(
            err_stale.downcast_ref::<EditSessionError>(),
            Some(EditSessionError::StaleSnapshot(_))
        ),
        "expected StaleSnapshot, got: {err_stale:#}"
    );
    assert!(
        !lock.exists(),
        "stale check_edit must never create Cargo.lock"
    );
}

/// Slice 5b review finding 3: when `simulate_edit` republishes `CURRENT` (e.g. after an earlier
/// failed post-commit refresh left the workspace pending), it clears the pending flag so reads
/// return to `Fresh`, without erasing unrelated tracked external-drift baselines.
#[tokio::test]
async fn simulate_rebuild_clears_pending_freshness_without_erasing_external_drift() {
    let fixture = mutation_fixture();
    let workspace = fixture.workspace;
    std::fs::write(workspace.join("src/lib.rs"), "pub mod a;\npub mod b;\n").unwrap();
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 1 }\n").unwrap();
    std::fs::write(workspace.join("src/b.rs"), "pub fn second() -> i32 { 2 }\n").unwrap();

    let edit_a = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::a::first".to_string()),
        replacement_body: "{ 10 }".to_string(),
    };
    fixture
        .runtime
        .simulate_edit(&workspace, &edit_a)
        .await
        .expect("seed baseline for src/a.rs");

    // Simulate a failed post-commit refresh (pending flag set) + external edit on `src/a.rs` +
    // source update in `src/b.rs` forcing a graph rebuild on the next simulate.
    fixture.runtime.edit_sessions().mark_pending(&workspace);
    assert_eq!(
        fixture.runtime.read_freshness(&workspace),
        ReadFreshness::PendingOrInterrupted
    );
    std::fs::write(workspace.join("src/a.rs"), "pub fn first() -> i32 { 42 }\n").unwrap();
    std::fs::write(
        workspace.join("src/b.rs"),
        "pub fn second() -> i32 { 2 }\npub fn added() -> i32 { 3 }\n",
    )
    .unwrap();

    let edit_b = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::b::added".to_string()),
        replacement_body: "{ 30 }".to_string(),
    };
    fixture
        .runtime
        .simulate_edit(&workspace, &edit_b)
        .await
        .expect("simulate targeting b::added rebuilds CURRENT and succeeds");

    // Reads are unblocked (Fresh, pending cleared), while tracked external drift on `src/a.rs` survives.
    assert_eq!(
        fixture.runtime.read_freshness(&workspace),
        ReadFreshness::Fresh,
        "successful graph rebuild during simulate must clear PendingOrInterrupted"
    );
    let status = fixture.runtime.workspace_freshness(&workspace);
    assert!(!status.has_pending_edits);
    assert!(status.externally_dirty);
    assert_eq!(status.external_edit_epoch, 1);
    assert_eq!(status.externally_dirty_files, vec!["src/a.rs".to_string()]);
}

#[tokio::test]
async fn plan_drift_refuses_check_edit_and_freshness_as_stale_snapshot_without_writes() {
    let fixture = static_plan_edit_fixture("plan-drift-check-").await;
    let ws_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let graph_store = fixture.runtime.workspace_graph_store(&ws_fs).unwrap();
    let before_inputs = std::fs::read(&fixture.expected_inputs).unwrap();

    rmc_runtime_context::static_plan_test_hooks::update(&ws_fs, |cfg| {
        cfg.env = Some(std::collections::BTreeMap::from([(
            "CARGO_PROFILE_DEV_OVERFLOW_CHECKS".into(),
            "false".into(),
        )]));
    });
    let fresh_err = crate::state::planning::ensure_current_snapshot_fresh(
        &fixture.runtime,
        &ws_fs,
        &graph_store,
    )
    .expect_err("PlanDrift must refuse ensure_current_snapshot_fresh");
    assert!(matches!(
        fresh_err.downcast_ref::<EditSessionError>(),
        Some(EditSessionError::StaleSnapshot(_))
    ));
    let check_err = fixture
        .runtime
        .check_edit(&fixture.workspace, &fixture.op)
        .await
        .expect_err("PlanDrift must refuse check_edit as StaleSnapshot");
    assert!(matches!(
        check_err.downcast_ref::<EditSessionError>(),
        Some(EditSessionError::StaleSnapshot(_))
    ));
    assert_eq!(
        std::fs::read(&fixture.expected_inputs).unwrap(),
        before_inputs
    );
}
