// rmc-boundary: legacy-cargo
use crate::state::test_support::*;
use crate::state::*;
use rmc_workspace_fs::{ArtifactRel, FileKind};

/// `mutation_fixture` plus `src/other.rs` (a module that does not use `value`): an analyzed
/// input that a rename of `value` neither reads nor writes.
fn with_other_module(fixture: &MutationFixture) {
    std::fs::write(
        fixture.workspace.join("src/other.rs"),
        "pub fn other() -> i32 { 3 }\n",
    )
    .unwrap();
    std::fs::write(
        &fixture.source,
        "pub mod other;\npub fn value() -> i32 { 1 }\n",
    )
    .unwrap();
}

/// A synthetic token bound to the current published `graph_id` with `base_hashes`.
fn current_token(
    fixture: &MutationFixture,
    base_hashes: std::collections::BTreeMap<String, String>,
) -> PlanToken {
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let graph_store = fixture
        .runtime
        .workspace_graph_store(&workspace_fs)
        .unwrap();
    let graph_id = rmc_graph_store::current_graph_id(&graph_store)
        .unwrap()
        .expect("published snapshot");
    PlanToken {
        graph_id,
        base_hashes,
        plan_hash: "p".into(),
        proof_digest: None,
    }
}

#[tokio::test]
async fn development_retains_immediate_and_tokened_act_paths() {
    let immediate = mutation_fixture();
    assert!(matches!(
        immediate
            .runtime
            .act_edit(&immediate.workspace, &immediate.op, None)
            .await
            .unwrap(),
        ActEdit::Applied { applied: true, .. }
    ));
    assert!(
        std::fs::read_to_string(&immediate.source)
            .unwrap()
            .contains("{ 2 }")
    );

    let tokened = mutation_fixture();
    let token = tokened
        .runtime
        .simulate_edit(&tokened.workspace, &tokened.op)
        .await
        .unwrap()
        .token;
    assert!(matches!(
        tokened
            .runtime
            .act_edit(&tokened.workspace, &tokened.op, Some(token))
            .await
            .unwrap(),
        ActEdit::Applied { applied: true, .. }
    ));
    assert!(
        std::fs::read_to_string(&tokened.source)
            .unwrap()
            .contains("{ 2 }")
    );
}

#[tokio::test]
async fn canonical_act_fails_closed_when_pre_apply_graph_refresh_fails_and_recovers() {
    let fixture = mutation_fixture();
    let original = std::fs::read_to_string(&fixture.source).unwrap();
    let manifest_path = fixture.workspace.join("Cargo.toml");
    let original_manifest = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::remove_file(&manifest_path).unwrap();
    let rename = EditVerb::Rename {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::value".into()),
        new_name: "renamed".into(),
    };

    let error = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename, None)
        .await
        .expect_err("a failed pre-apply graph refresh must refuse the edit");
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("Cargo.toml") || rendered.contains("cargo metadata"),
        "{rendered}"
    );
    assert_eq!(std::fs::read_to_string(&fixture.source).unwrap(), original);

    std::fs::write(&manifest_path, original_manifest).unwrap();
    let recovered = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename, None)
        .await
        .unwrap();
    assert!(matches!(
        recovered,
        ActEdit::Applied {
            applied: true,
            freshness: FreshnessReport {
                graph: DomainFreshness {
                    needed: true,
                    attempted: true,
                    succeeded: true,
                },
                ..
            },
            ..
        }
    ));
    assert!(
        std::fs::read_to_string(&fixture.source)
            .unwrap()
            .contains("fn renamed")
    );
    assert_eq!(
        fixture.runtime.read_freshness(&fixture.workspace),
        ReadFreshness::Fresh
    );
}

#[tokio::test]
async fn canonical_act_reports_reindex_and_invalidation_failure() {
    let fixture = mutation_fixture();
    let backend = automatic_embedding_backend();
    let paths = crate::project_paths::ProjectPaths::from_directory(&fixture.workspace, &backend);
    fixture
        .runtime
        .artifact_root()
        .mkdir_all(&ArtifactRel::new("index").unwrap())
        .unwrap();
    fixture
        .runtime
        .artifact_root()
        .write_new_bounded(&paths.tantivy_rel, b"not a tantivy directory")
        .unwrap();

    let degraded = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, None)
        .await
        .unwrap();
    match degraded {
        ActEdit::Applied {
            applied,
            freshness,
            warnings,
            ..
        } => {
            assert!(applied);
            assert_eq!(freshness.search, DomainFreshness::failed());
            assert!(warnings.iter().any(|warning| {
                warning.contains("reindex failed AND could not be invalidated")
            }));
        }
        ActEdit::Refused { reason, .. } => panic!("canonical act unexpectedly refused: {reason}"),
    }
    assert_eq!(
        fixture
            .runtime
            .artifact_root()
            .stat(&paths.tantivy_rel)
            .unwrap()
            .file_type(),
        FileKind::Regular,
        "failed invalidation leaves the stale artifact present",
    );
    fixture
        .runtime
        .artifact_root()
        .remove_file(&paths.tantivy_rel)
        .unwrap();
}

#[tokio::test]
async fn local_composite_simulate_and_tokened_act_preserve_local_class() {
    let mut fixture = mutation_fixture();
    fixture.op = EditVerb::Composite {
        children: vec![fixture.op.clone()],
    };
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &fixture.op)
        .await
        .unwrap();
    assert_eq!(simulated.effects.class(), rmc_edit_driver::EditClass::Local);
    assert!(matches!(
        fixture
            .runtime
            .act_edit(&fixture.workspace, &fixture.op, Some(simulated.token))
            .await
            .unwrap(),
        ActEdit::Applied { applied: true, .. }
    ));
    assert!(
        std::fs::read_to_string(&fixture.source)
            .unwrap()
            .contains("{ 2 }")
    );
}

#[tokio::test]
async fn development_tokened_act_refuses_read_set_drift_without_writing() {
    let fixture = mutation_fixture();
    let token = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &fixture.op)
        .await
        .unwrap()
        .token;
    std::fs::write(&fixture.source, "pub fn value() -> i32 { 7 }\n").unwrap();
    let drifted = std::fs::read(&fixture.source).unwrap();

    let result = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, Some(token))
        .await
        .unwrap();
    assert!(matches!(result, ActEdit::Refused { .. }));
    assert_no_write(&fixture, &drifted);
}

/// M-058: a stale deferred token must refuse before any graph publish (`build_and_persist`).
/// Disk drift after simulate would otherwise make `ensure_snapshot_current` rebuild first.
#[tokio::test]
async fn stale_tokened_act_refuses_without_graph_publish() {
    let fixture = mutation_fixture();
    let token = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &fixture.op)
        .await
        .unwrap()
        .token;
    std::fs::write(&fixture.source, "pub fn value() -> i32 { 7 }\n").unwrap();
    let drifted = std::fs::read(&fixture.source).unwrap();

    let _ = graph_publish_probe::take();
    let result = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, Some(token))
        .await
        .unwrap();
    assert!(
        matches!(
            result,
            ActEdit::Refused { ref reason, .. }
                if reason.contains("tracked file changed on disk since simulate")
        ),
        "expected read-set drift refuse, got {result:?}"
    );
    assert_eq!(
        graph_publish_probe::take(),
        0,
        "stale token must not call ensure_snapshot_current / rebuild_snapshot"
    );
    assert_no_write(&fixture, &drifted);
}

#[tokio::test]
async fn deferred_proof_dependent_act_carries_its_digest_and_applies_when_fresh() {
    let fixture = mutation_fixture();
    with_other_module(&fixture);
    // Simulate publishes a real Cargo snapshot and mints a stateless content-addressed token.
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &rename_value())
        .await
        .unwrap();
    let proof = simulated
        .effects
        .proof()
        .expect("rename is proof-dependent");
    assert_eq!(
        simulated.token.proof_digest.as_deref(),
        Some(proof.content_digest().as_str())
    );
    assert!(simulated.token.base_hashes.contains_key("src/lib.rs"));
    let acted = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename_value(), Some(simulated.token))
        .await
        .unwrap();
    assert!(
        matches!(acted, ActEdit::Applied { applied: true, .. }),
        "{acted:?}"
    );
    assert!(
        std::fs::read_to_string(&fixture.source)
            .unwrap()
            .contains("fn renamed")
    );
}

#[tokio::test]
async fn deferred_act_refuses_a_changed_proof_only_input_without_rebuilding() {
    let fixture = mutation_fixture();
    // P09 (09.44): the rename's API-change census reads every file of `value`'s crate, so the
    // analyzed input the proof does not read is a file of another target (a bin).
    std::fs::create_dir_all(fixture.workspace.join("src/bin")).unwrap();
    std::fs::write(fixture.workspace.join("src/bin/other.rs"), "fn main() {}\n").unwrap();
    let token = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &rename_value())
        .await
        .unwrap()
        .token;
    assert!(token.proof_digest.is_some() && !token.base_hashes.contains_key("src/bin/other.rs"));
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let graph_store = fixture
        .runtime
        .workspace_graph_store(&workspace_fs)
        .unwrap();
    let graph_before = rmc_graph_store::current_graph_id(&graph_store)
        .unwrap()
        .expect("published snapshot");
    // The write target stays; a proof-only input changes.
    std::fs::write(
        fixture.workspace.join("src/bin/other.rs"),
        "fn main() { let _ = 4; }\n",
    )
    .unwrap();
    let sources = ["src/lib.rs", "src/bin/other.rs"]
        .map(|path| std::fs::read(fixture.workspace.join(path)).unwrap());
    let result = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename_value(), Some(token))
        .await
        .unwrap();
    assert!(
        matches!(&result, ActEdit::Refused { reason, .. }
            if reason.starts_with("refresh-needed (") && reason.ends_with("; re-simulate")),
        "{result:?}"
    );
    assert_eq!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .as_deref(),
        Some(graph_before.as_str()),
        "no rebuild before the refusal"
    );
    for (path, before) in ["src/lib.rs", "src/bin/other.rs"].iter().zip(&sources) {
        assert_eq!(
            &std::fs::read(fixture.workspace.join(path)).unwrap(),
            before,
            "{path}"
        );
    }
    assert_no_residue(&fixture);
}

#[tokio::test]
async fn deferred_cargo_act_with_a_proof_commitment_refuses_a_changed_toolchain_identity() {
    // The fixture's synthetic snapshot was persisted with "none: synthetic model".
    let fixture = mutation_fixture();
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let graph_store = fixture
        .runtime
        .workspace_graph_store(&workspace_fs)
        .unwrap();
    let graph_before = rmc_graph_store::current_graph_id(&graph_store)
        .unwrap()
        .expect("published snapshot");
    let token = PlanToken {
        graph_id: graph_before.clone(),
        base_hashes: std::collections::BTreeMap::new(),
        plan_hash: "p".into(),
        proof_digest: Some("0".repeat(64)),
    };
    let original = std::fs::read(&fixture.source).unwrap();
    let result = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, Some(token))
        .await
        .unwrap();
    assert!(
        matches!(&result, ActEdit::Refused { reason, .. } if reason.contains("toolchain identity") && reason.ends_with("re-simulate")),
        "{result:?}"
    );
    assert_eq!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .as_deref(),
        Some(graph_before.as_str()),
    );
    assert_no_write(&fixture, &original);
}

#[tokio::test]
async fn immediate_act_refuses_a_proof_input_changed_after_compute_at_the_apply_admission() {
    let fixture = mutation_fixture();
    with_other_module(&fixture);
    let other = fixture.workspace.join("src/other.rs");
    let changed = other.clone();
    // The hook runs inside the runtime's blocking apply, keyed by the workspace directory.
    let _hook = rmc_edit_driver::test_support::install_apply_hook(
        &fixture.workspace,
        rmc_edit_driver::test_support::ApplyHook::BeforeAdmission,
        move || std::fs::write(changed, "pub fn other() -> i32 { 4 }\n").unwrap(),
    )
    .unwrap();
    let original = std::fs::read(&fixture.source).unwrap();
    let error = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename_value(), None)
        .await
        .expect_err("apply admission refuses");
    let edit_error = error
        .downcast_ref::<EditError>()
        .expect("an edit-domain refusal");
    assert!(
        matches!(edit_error, EditError::StaleProof { paths, .. } if paths.contains(&"src/other.rs".to_string())),
        "{error:#}"
    );
    assert_eq!(
        rmc_edit_driver::EditRefusal::from_error(&rename_value(), edit_error)
            .unwrap()
            .code,
        rmc_edit_driver::EditRefusalCode::ApplyRejected
    );
    assert_eq!(
        std::fs::read_to_string(&other).unwrap(),
        "pub fn other() -> i32 { 4 }\n",
        "the hook ran"
    );
    assert_no_write(&fixture, &original);
}

/// Finding 4: a deferred act refuses a token over the base-hash bound unread, and compares the
/// token's graph, session and revision before it hashes any key (so a foreign token records no
/// drift); a token of the warm session hashes its keys and records the drift it refuses on.
#[tokio::test]
async fn deferred_act_bounds_base_hashes_and_checks_the_token_identity_before_hashing() {
    let fixture = mutation_fixture();
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let recorded = std::collections::BTreeMap::from([(
        "src/lib.rs".to_string(),
        crate::edit_plan::hash_file(&fixture.source),
    )]);
    fixture
        .runtime
        .edit_sessions()
        .record_read_set_root(&workspace_fs, &recorded);
    std::fs::write(&fixture.source, "pub fn value() -> i32 { 7 }\n").unwrap();
    let drifted = std::fs::read(&fixture.source).unwrap();
    let token = current_token(&fixture, recorded);
    let epoch = || {
        fixture
            .runtime
            .edit_sessions()
            .external_edit_state(&fixture.workspace)
            .external_edit_epoch
    };
    let act = |token: PlanToken| {
        fixture
            .runtime
            .act_edit(&fixture.workspace, &fixture.op, Some(token))
    };
    let over = PlanToken {
        base_hashes: (0..=crate::edit_plan::MAX_TOKEN_BASE_HASHES)
            .map(|index| (format!("src/f{index}.rs"), String::new()))
            .collect(),
        ..token.clone()
    };
    let result = act(over).await.unwrap();
    assert!(
        matches!(&result, ActEdit::Refused { reason, .. } if reason.starts_with("token carries too many base hashes (1153 > 1152)")),
        "{result:?}"
    );
    let result = act(PlanToken {
        graph_id: "another-graph".into(),
        ..token.clone()
    })
    .await
    .unwrap();
    assert!(
        matches!(&result, ActEdit::Refused { reason, .. } if reason == "graph rebuilt since simulate; re-simulate"),
        "{result:?}"
    );
    assert_eq!(
        epoch(),
        0,
        "no token key was hashed, so no drift was recorded"
    );
    let result = act(token).await.unwrap();
    assert!(
        matches!(&result, ActEdit::Refused { reason, .. } if reason == "a tracked file changed on disk since simulate; re-simulate"),
        "{result:?}"
    );
    assert_eq!(
        epoch(),
        1,
        "the token's own identity: its keys are hashed and the drift is recorded"
    );
    assert_no_write(&fixture, &drifted);
}

/// Finding 5: the deferred proof-dependent act's Cargo toolchain probe runs `cargo metadata
/// --locked --offline`. A manifest change that needs a lock update refuses as an unavailable
/// identity, and `Cargo.lock` stays byte-identical (no rewrite, no fetch).
#[tokio::test]
async fn deferred_cargo_act_refuses_a_lock_changing_manifest_without_writing_the_lock() {
    let fixture = mutation_fixture();
    let token = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &rename_value())
        .await
        .unwrap()
        .token;
    assert!(
        token.proof_digest.is_some() && !token.base_hashes.contains_key("Cargo.toml"),
        "the probe runs before any token drift"
    );
    let lock = fixture.workspace.join("Cargo.lock");
    let locked = std::fs::read(&lock).expect("the Cargo snapshot build wrote Cargo.lock");
    // A path dependency that the lock file does not name yet (resolvable without a network).
    let dependency = fixture.workspace.parent().unwrap().join("dependency");
    std::fs::create_dir_all(dependency.join("src")).unwrap();
    std::fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname=\"dependency\"\nversion=\"0.0.0\"\nedition=\"2021\"\n",
    )
    .unwrap();
    std::fs::write(dependency.join("src/lib.rs"), "pub fn dependency() {}\n").unwrap();
    let manifest = fixture.workspace.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap()
        + "\n[dependencies]\ndependency = { path = \"../dependency\" }\n";
    std::fs::write(&manifest, text).unwrap();
    let original = std::fs::read(&fixture.source).unwrap();
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let graph_store = fixture
        .runtime
        .workspace_graph_store(&workspace_fs)
        .unwrap();
    let graph_before = rmc_graph_store::current_graph_id(&graph_store)
        .unwrap()
        .expect("published snapshot");
    let result = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename_value(), Some(token))
        .await
        .unwrap();
    assert!(
        matches!(&result, ActEdit::Refused { reason, .. } if reason == "live toolchain identity unavailable; re-simulate"),
        "{result:?}"
    );
    assert_eq!(
        std::fs::read(&lock).unwrap(),
        locked,
        "Cargo.lock is byte-identical"
    );
    assert_eq!(
        rmc_graph_store::current_graph_id(&graph_store)
            .unwrap()
            .as_deref(),
        Some(graph_before.as_str()),
        "no rebuild or reopen"
    );
    assert_no_write(&fixture, &original);
}

/// Finding 6: a proof-read and tracked file replaced by a directory keeps every refusal a
/// refusal. The deferred act refuses on its token drift; the immediate act's proof admission
/// refuses as a stale proof; drift recording skips the unhashable path.
#[tokio::test]
async fn a_proof_read_file_replaced_by_a_directory_is_still_a_refusal() {
    let fixture = mutation_fixture();
    with_other_module(&fixture);
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &rename_value())
        .await
        .unwrap();
    let proof = simulated
        .effects
        .proof()
        .expect("rename is proof-dependent");
    assert!(proof.reads.reads.iter().any(|(key, expectation)| matches!((key, expectation),
            (rmc_graph_model::ProofReadKey::Path(path), rmc_graph_model::ProofExpectation::File { .. })
                if path.root == rmc_graph_model::ProofRoot::Workspace && path.path == "src/lib.rs")), "the proof reads src/lib.rs");
    let original = std::fs::read(&fixture.source).unwrap();
    let replace = |source: &Path| {
        std::fs::remove_file(source).unwrap();
        std::fs::create_dir(source).unwrap();
    };
    replace(&fixture.source);
    let result = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename_value(), Some(simulated.token))
        .await
        .unwrap();
    assert!(
        matches!(&result, ActEdit::Refused { reason, .. } if reason == "a tracked file changed on disk since simulate; re-simulate"),
        "{result:?}"
    );
    std::fs::remove_dir(&fixture.source).unwrap();
    std::fs::write(&fixture.source, &original).unwrap();
    let source = fixture.source.clone();
    let _hook = rmc_edit_driver::test_support::install_apply_hook(
        &fixture.workspace,
        rmc_edit_driver::test_support::ApplyHook::BeforeAdmission,
        move || replace(&source),
    )
    .unwrap();
    let error = fixture
        .runtime
        .act_edit(&fixture.workspace, &rename_value(), None)
        .await
        .expect_err("the proof admission refuses");
    let edit_error = error
        .downcast_ref::<EditError>()
        .expect("an edit-domain refusal, not an internal error");
    assert!(
        matches!(edit_error, EditError::StaleProof { paths, .. } if paths.contains(&"src/lib.rs".to_string())),
        "{error:#}"
    );
    std::fs::remove_dir(&fixture.source).unwrap();
    std::fs::write(&fixture.source, &original).unwrap();
    assert_no_write(&fixture, &original);
}

/// Finding 7: a proof-dependent edit with a Delete file operation (`merge_modules` deletes the
/// merged module's file) whose final window sees an input change: the refusal removes the
/// stages, the rollback sibling and the intent, and no source byte changes.
#[tokio::test]
async fn a_final_window_change_aborts_a_proof_dependent_delete_without_residue() {
    let fixture = mutation_fixture();
    std::fs::write(
        fixture.workspace.join("src/a.rs"),
        "pub fn one() -> i32 { 1 }\n",
    )
    .unwrap();
    std::fs::write(
        fixture.workspace.join("src/b.rs"),
        "pub fn two() -> i32 { 2 }\n",
    )
    .unwrap();
    std::fs::write(
        &fixture.source,
        "pub mod a;\npub mod b;\npub fn value() -> i32 { 1 }\n",
    )
    .unwrap();
    let op = EditVerb::MergeModules {
        source: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::a".into()),
        destination: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::b".into()),
    };
    // Simulate publishes the Cargo snapshot the immediate act then reuses.
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &op)
        .await
        .unwrap();
    assert!(simulated.effects.proof_required() && simulated.effects.edits().iter().flat_map(|edit| edit.file_operations())
            .any(|operation| matches!(operation, rmc_edit_driver::ProjectedFileOperation::Delete { path } if path == Path::new("src/a.rs"))),
            "a proof-dependent delete of src/a.rs");
    let paths = ["src/lib.rs", "src/a.rs", "src/b.rs"];
    let sources = paths.map(|path| std::fs::read(fixture.workspace.join(path)).unwrap());
    let window = Arc::new(Mutex::new(Vec::new()));
    let (root, seen) = (fixture.workspace.clone(), window.clone());
    let _hook = rmc_edit_driver::test_support::install_apply_hook(
        &fixture.workspace,
        rmc_edit_driver::test_support::ApplyHook::BeforeFinalCheck,
        move || {
            *seen.lock().unwrap() = std::fs::read_dir(root.join("src"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            std::fs::write(root.join("src/extra.rs"), "pub fn extra() {}\n").unwrap();
        },
    )
    .unwrap();
    let error = fixture
        .runtime
        .act_edit(&fixture.workspace, &op, None)
        .await
        .expect_err("the final check refuses");
    let edit_error = error
        .downcast_ref::<EditError>()
        .expect("an edit-domain refusal");
    assert!(
        matches!(edit_error, EditError::StaleProof { paths, .. } if paths.contains(&"src/extra.rs".to_string())),
        "{error:#}"
    );
    assert!(
        !edit_error.to_string().contains("manual cleanup"),
        "the abort succeeded: {error:#}"
    );
    assert!(
        window
            .lock()
            .unwrap()
            .iter()
            .any(|name| name.starts_with(".rmc-txn-")),
        "the final check ran with stages on disk"
    );
    std::fs::remove_file(fixture.workspace.join("src/extra.rs")).unwrap();
    for (path, before) in paths.iter().zip(&sources) {
        assert_eq!(
            &std::fs::read(fixture.workspace.join(path)).unwrap(),
            before,
            "{path}"
        );
    }
    assert_no_residue(&fixture);
}

#[tokio::test]
async fn concurrent_transaction_waits_for_workspace_mutation_guard() {
    let fixture = mutation_fixture();
    let original = std::fs::read(&fixture.source).unwrap();
    let guard = fixture
        .runtime
        .workspace_locks()
        .lock_exclusive(&fixture.workspace)
        .await
        .unwrap();
    let runtime = fixture.runtime.clone();
    let workspace = fixture.workspace.clone();
    let op = fixture.op.clone();
    let transaction = tokio::spawn(async move { runtime.act_edit(&workspace, &op, None).await });

    fixture.runtime.workspace_locks().await_contention(1).await;
    assert!(!transaction.is_finished());
    assert_no_write(&fixture, &original);
    drop(guard);

    assert!(matches!(
        transaction.await.unwrap().unwrap(),
        ActEdit::Applied { applied: true, .. }
    ));
}

/// T17 / PR-49: sole-lock act serialization under a forced barrier,
/// repeated ≥20 times. Product contract is single mutator per workspace
/// (not multi-writer); each trial proves the contender waits, then
/// exactly one act applies, with no lock wedge between trials.
#[tokio::test]
async fn sole_lock_act_serializes_across_twenty_barrier_trials() {
    use std::time::Instant;

    const TRIALS: usize = 20;
    let started = Instant::now();
    for trial in 0..TRIALS {
        let fixture = mutation_fixture();
        // Reset body so each trial's act has a clean "1 → 2" mutation.
        std::fs::write(&fixture.source, "pub fn value() -> i32 { 1 }\n").unwrap();
        let original = std::fs::read(&fixture.source).unwrap();
        let guard = fixture
            .runtime
            .workspace_locks()
            .lock_exclusive(&fixture.workspace)
            .await
            .unwrap();
        let runtime = fixture.runtime.clone();
        let workspace = fixture.workspace.clone();
        let op = fixture.op.clone();
        let transaction =
            tokio::spawn(async move { runtime.act_edit(&workspace, &op, None).await });

        fixture.runtime.workspace_locks().await_contention(1).await;
        assert!(
            !transaction.is_finished(),
            "trial {trial}: contender must wait on exclusive lock"
        );
        assert_no_write(&fixture, &original);
        drop(guard);

        let result = transaction
            .await
            .unwrap_or_else(|e| panic!("trial {trial}: join failed: {e}"))
            .unwrap_or_else(|e| panic!("trial {trial}: act_edit failed: {e}"));
        assert!(
            matches!(result, ActEdit::Applied { applied: true, .. }),
            "trial {trial}: expected single Applied winner, got {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&fixture.source).unwrap(),
            "pub fn value() -> i32 { 2 }\n",
            "trial {trial}: body must reflect exactly one apply"
        );
        // Lock wait queue must drain between trials (no wedge).
        assert_eq!(
            fixture.runtime.workspace_locks().waiting_count(),
            0,
            "trial {trial}: exclusive waiters must drain after apply"
        );
    }
    assert!(
        started.elapsed().as_secs() < 300,
        "20 sole-lock barrier trials must stay bounded (wall={:?})",
        started.elapsed()
    );
}

/// A cancelled request must not release the workspace mutation lock: `act_edit` hands the
/// exclusive guard to a runtime-owned task, so dropping the caller's future leaves that act
/// finishing — and applying — under the still-held lock.
#[tokio::test]
async fn cancelled_request_does_not_release_lock_while_runtime_owned_act_finishes() {
    let fixture = mutation_fixture();
    assert!(matches!(
        fixture
            .runtime
            .act_edit(&fixture.workspace, &fixture.op, None)
            .await
            .unwrap(),
        ActEdit::Applied { applied: true, .. }
    ));
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    // Second mutation (2 → 3) so the applied body proves THIS act finished after cancellation.
    let op = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::value".into()),
        replacement_body: "{ 3 }".into(),
    };
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let _hook = super::before_act_body_hook::install(workspace_fs.identity(), move |_| {
        let _ = started_tx.send(());
        let _ = release_rx.recv();
    });

    let runtime = fixture.runtime.clone();
    let workspace = fixture.workspace.clone();
    let request = tokio::spawn(async move { runtime.act_edit(&workspace, &op, None).await });
    started_rx
        .await
        .expect("runtime-owned act entered its blocking sequence under the exclusive lock");
    assert_eq!(
        std::fs::read_to_string(&fixture.source).unwrap(),
        "pub fn value() -> i32 { 2 }\n",
        "the second edit has not committed yet when caller cancellation happens"
    );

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
        "request cancellation released the mutation lock early"
    );

    release_tx.send(()).unwrap();
    contender.await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&fixture.source).unwrap(),
        "pub fn value() -> i32 { 3 }\n"
    );
}

/// Slice 5b: stateless content-addressed `PlanToken`s survive full server restarts
/// (`RuntimeState` drop and recreation) for both local (`ModifyBody`) and proof-dependent
/// (`Rename`) edits on unchanged files, while modified files refuse before any graph publish
/// (`M-058`).
#[tokio::test]
async fn deferred_act_succeeds_across_runtime_restart_on_unchanged_files() {
    let fixture = mutation_fixture();
    let workspace = fixture.workspace.clone();
    let artifacts = fixture.artifacts.clone();
    let source = fixture.source.clone();
    let op = fixture.op.clone();

    // 1. Local edit (`ModifyBody`): simulate on Runtime #1, drop Runtime #1, act on Runtime #2.
    let local_token = fixture
        .runtime
        .simulate_edit(&workspace, &op)
        .await
        .unwrap()
        .token;
    drop(fixture.runtime);

    let runtime2 =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifacts).unwrap()).unwrap();
    let acted_local = runtime2
        .act_edit(&workspace, &op, Some(local_token))
        .await
        .unwrap();
    assert!(
        matches!(acted_local, ActEdit::Applied { applied: true, .. }),
        "local PlanToken must apply across RuntimeState restart, got: {acted_local:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        "pub fn value() -> i32 { 2 }\n"
    );

    // 2. Proof-dependent edit (`Rename`): simulate on Runtime #2, drop Runtime #2, act on Runtime #3.
    let rename = rename_value();
    let rename_sim = runtime2.simulate_edit(&workspace, &rename).await.unwrap();
    assert!(
        rename_sim.token.proof_digest.is_some(),
        "rename must mint a content-addressed proof_digest"
    );
    drop(runtime2);

    let runtime3 =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifacts).unwrap()).unwrap();
    let acted_rename = runtime3
        .act_edit(&workspace, &rename, Some(rename_sim.token))
        .await
        .unwrap();
    assert!(
        matches!(acted_rename, ActEdit::Applied { applied: true, .. }),
        "proof-dependent PlanToken must apply across RuntimeState restart, got: {acted_rename:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        "pub fn renamed() -> i32 { 2 }\n"
    );

    // 3. Modified file across restart refuses BEFORE any graph publish (M-058).
    let modify_renamed = EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::renamed".into()),
        replacement_body: "{ 9 }".into(),
    };
    let drift_token = runtime3
        .simulate_edit(&workspace, &modify_renamed)
        .await
        .unwrap()
        .token;
    drop(runtime3);

    std::fs::write(&source, "pub fn renamed() -> i32 { 42 }\n").unwrap();
    let runtime4 =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifacts).unwrap()).unwrap();
    let _ = graph_publish_probe::take();
    let refused = runtime4
        .act_edit(&workspace, &modify_renamed, Some(drift_token))
        .await
        .unwrap();
    assert!(
        matches!(
            refused,
            ActEdit::Refused { ref reason, .. }
                if reason.contains("tracked file changed on disk since simulate")
        ),
        "modified file across restart must refuse on token drift, got: {refused:?}"
    );
    assert_eq!(
        graph_publish_probe::take(),
        0,
        "stale token across restart must not publish a graph (M-058)"
    );
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        "pub fn renamed() -> i32 { 42 }\n"
    );
}

/// Slice 5a: a `refresh_read_set` failure AFTER disk edits have already committed must degrade to
/// a diagnostic warning on `ActEdit::Applied`, never turn a committed disk edit into `Err`.
#[tokio::test]
async fn post_commit_refresh_read_set_failure_warns_without_failing_committed_edit() {
    let fixture = mutation_fixture();
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    let committed_copy = fixture.workspace.join("src/lib.rs.committed");
    let source = fixture.source.clone();
    let copy_path = committed_copy.clone();
    let _hook = super::before_refresh_read_set_hook::install(workspace_fs.identity(), move |_| {
        let committed = std::fs::read_to_string(&source).unwrap();
        assert!(
            committed.contains("{ 2 }"),
            "edit must already be committed on disk before refresh_read_set runs: {committed}"
        );
        std::fs::rename(&source, &copy_path).unwrap();
        std::os::unix::fs::symlink("lib.rs.committed", &source).unwrap();
    });

    let result = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, None)
        .await
        .expect("a post-commit refresh_read_set error must not fail a committed disk edit");
    match result {
        ActEdit::Applied {
            applied, warnings, ..
        } => {
            assert!(applied, "committed edit must still report applied: true");
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("post-edit read-set baseline refresh failed")),
                "expected read-set refresh warning, got: {warnings:?}"
            );
        }
        other => panic!("expected ActEdit::Applied with warning, got {other:?}"),
    }
    assert!(
        std::fs::read_to_string(&committed_copy)
            .unwrap()
            .contains("{ 2 }"),
        "committed edit remains intact on disk"
    );
}

#[tokio::test]
async fn deferred_tokened_act_refuses_plan_drift_without_writes_or_publish() {
    let fixture = static_plan_edit_fixture("plan-drift-act-").await;
    let sim = fixture
        .runtime
        .simulate_edit(&fixture.workspace, &fixture.op)
        .await
        .expect("simulate mints token");
    let before_inputs = std::fs::read(&fixture.expected_inputs).unwrap();
    let before_src = std::fs::read_to_string(fixture.workspace.join("src/lib.rs")).unwrap();

    // Edit Cargo.toml (PlanDrift without touching tracked src/lib.rs).
    std::fs::write(
        fixture.workspace.join("Cargo.toml"),
        "[workspace]\n[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n# drift\n",
    )
    .unwrap();
    let _ = graph_publish_probe::take();
    let refused = fixture
        .runtime
        .act_edit(&fixture.workspace, &fixture.op, Some(sim.token))
        .await
        .expect("PlanDrift must return ActEdit::Refused");
    assert!(
        matches!(
            refused,
            ActEdit::Refused { ref reason }
                if reason.contains("plan drifted") && reason.contains("re-simulate")
        ),
        "expected plan-drift refusal, got {refused:?}"
    );
    assert_eq!(graph_publish_probe::take(), 0);
    assert_eq!(
        std::fs::read(&fixture.expected_inputs).unwrap(),
        before_inputs
    );
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("src/lib.rs")).unwrap(),
        before_src
    );
}
