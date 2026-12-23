// rmc-boundary: test-tooling
use super::super::tests::{read_set_of, workspace_handle};
use super::*;
use std::path::PathBuf;
use tempfile::TempDir;

#[test]
fn record_read_set_bumps_epoch_when_reobserving_a_changed_file() {
    // A successful re-observation bumps the epoch — plain detection does not. `external_edit_state`
    // is PURE, so a status poll during an in-flight act can never inflate it.
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let x = workspace.join("src/x.rs");
    std::fs::write(&x, b"v0").unwrap();

    // First observation → baseline seeded, epoch 0 (a brand-new file never bumps).
    registry.record_read_set(&workspace, &read_set_of(&[("src/x.rs", &x)]));
    assert_eq!(
        registry.external_edit_state(&workspace).external_edit_epoch,
        0
    );

    // An OUT-OF-BAND write → detection sees it LIVE (dirty), but the epoch is NOT yet bumped, and
    // a repeated detection never bumps it (pure).
    std::fs::write(&x, b"v1").unwrap();
    let live = registry.external_edit_state(&workspace);
    assert!(live.externally_dirty);
    assert_eq!(live.changed_files, vec!["src/x.rs".to_string()]);
    assert_eq!(
        live.external_edit_epoch, 0,
        "detection is pure — no bump until re-observed"
    );
    assert_eq!(
        registry.external_edit_state(&workspace).external_edit_epoch,
        0,
        "a second detection still does not bump (pure)"
    );

    // A later simulate RE-OBSERVES x changed → record_read_set bumps the epoch to 1 + re-baselines.
    registry.record_read_set(&workspace, &read_set_of(&[("src/x.rs", &x)]));
    let observed = registry.external_edit_state(&workspace);
    assert_eq!(
        observed.external_edit_epoch, 1,
        "re-observing a changed file bumps the epoch"
    );
    assert!(
        !observed.externally_dirty,
        "the re-observation re-baselined to current disk → clean"
    );

    // Re-observing with NO further change does not bump.
    registry.record_read_set(&workspace, &read_set_of(&[("src/x.rs", &x)]));
    assert_eq!(
        registry.external_edit_state(&workspace).external_edit_epoch,
        1,
        "re-observing an unchanged file does not bump"
    );
}

#[test]
fn observed_external_drift_bumps_epoch_once_per_dirty_hash() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let file = workspace.join("src/x.rs");
    std::fs::write(&file, b"v0").unwrap();
    registry.record_read_set(&workspace, &read_set_of(&[("src/x.rs", &file)]));

    let drifted: BTreeSet<String> = ["src/x.rs".to_string()].into_iter().collect();
    let root = workspace_handle(&workspace);
    std::fs::write(&file, b"v1").unwrap();
    registry.record_observed_external_drift(&root, &drifted);
    assert_eq!(
        registry.external_edit_state(&workspace).external_edit_epoch,
        1
    );

    registry.record_observed_external_drift(&root, &drifted);
    assert_eq!(
        registry.external_edit_state(&workspace).external_edit_epoch,
        1,
        "the same dirty bytes are counted once until re-baselined"
    );

    std::fs::write(&file, b"v2").unwrap();
    registry.record_observed_external_drift(&root, &drifted);
    assert_eq!(
        registry.external_edit_state(&workspace).external_edit_epoch,
        2,
        "a second external write before re-baseline is a new observed drift"
    );
}

/// Review R2 finding 6: a tracked file replaced by a directory is skipped (logged), the other
/// paths are still recorded, and nothing fails.
#[test]
fn observed_external_drift_skips_an_unhashable_path_and_records_the_rest() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let (a, b) = (workspace.join("src/a.rs"), workspace.join("src/b.rs"));
    std::fs::write(&a, b"a0").unwrap();
    std::fs::write(&b, b"b0").unwrap();
    registry.record_read_set(
        &workspace,
        &read_set_of(&[("src/a.rs", &a), ("src/b.rs", &b)]),
    );
    std::fs::remove_file(&a).unwrap();
    std::fs::create_dir(&a).unwrap();
    std::fs::write(&b, b"b1").unwrap();
    let drifted: BTreeSet<String> = ["src/a.rs".to_string(), "src/b.rs".to_string()]
        .into_iter()
        .collect();
    registry.record_observed_external_drift(&workspace_handle(&workspace), &drifted);
    assert_eq!(
        registry.external_edit_state(&workspace).external_edit_epoch,
        1,
        "only the hashable drift is counted"
    );
}

#[test]
fn refresh_read_set_absorbs_only_the_written_files() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let x = workspace.join("src/x.rs");
    std::fs::write(&x, b"before").unwrap();
    registry.record_read_set(&workspace, &read_set_of(&[("src/x.rs", &x)]));

    // The edit path writes x under the lock, then refreshes EXACTLY {x} → absorbed, dirty false.
    std::fs::write(&x, b"after apply").unwrap();
    assert!(
        registry.external_edit_state(&workspace).externally_dirty,
        "before the absorb, the write looks like drift"
    );
    let written: BTreeSet<String> = ["src/x.rs".to_string()].into_iter().collect();
    registry
        .refresh_read_set(&workspace_handle(&workspace), &written)
        .unwrap();
    let after = registry.external_edit_state(&workspace);
    assert!(
        !after.externally_dirty,
        "refresh_read_set absorbs exactly the written file"
    );
    assert!(after.changed_files.is_empty());
}

#[test]
fn refresh_read_set_inserts_a_newly_touched_existing_file() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let file = workspace.join("src/new.rs");
    std::fs::write(&file, b"created by act").unwrap();

    let touched: BTreeSet<String> = ["src/new.rs".to_string()].into_iter().collect();
    registry
        .refresh_read_set(&workspace_handle(&workspace), &touched)
        .unwrap();
    assert!(
        !registry.external_edit_state(&workspace).externally_dirty,
        "the act-created file is baselined immediately"
    );

    std::fs::write(&file, b"external edit after act").unwrap();
    let state = registry.external_edit_state(&workspace);
    assert!(state.externally_dirty);
    assert_eq!(state.changed_files, vec!["src/new.rs".to_string()]);
}

#[test]
fn refresh_read_set_baselines_absent_touched_paths_for_deletes_and_move_sources() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let from = workspace.join("src/from.rs");
    let to = workspace.join("src/to.rs");
    std::fs::write(&from, b"before move").unwrap();
    registry.record_read_set(&workspace, &read_set_of(&[("src/from.rs", &from)]));

    std::fs::rename(&from, &to).unwrap();
    let touched: BTreeSet<String> = ["src/from.rs".to_string(), "src/to.rs".to_string()]
        .into_iter()
        .collect();
    let root = workspace_handle(&workspace);
    registry.refresh_read_set(&root, &touched).unwrap();
    let clean = registry.external_edit_state(&workspace);
    assert!(
        !clean.externally_dirty,
        "the act's move source removal is absorbed"
    );

    std::fs::write(&to, b"external edit to moved destination").unwrap();
    let dirty = registry.external_edit_state(&workspace);
    assert!(dirty.externally_dirty);
    assert_eq!(
        dirty.changed_files,
        vec!["src/to.rs".to_string()],
        "the move destination was inserted as the tracked live path"
    );

    registry.refresh_read_set(&root, &touched).unwrap();
    std::fs::write(&from, b"external recreate of old source").unwrap();
    let recreated = registry.external_edit_state(&workspace);
    assert!(recreated.externally_dirty);
    assert_eq!(
        recreated.changed_files,
        vec!["src/from.rs".to_string()],
        "the absent move source baseline detects later external recreation"
    );
}

#[test]
fn refresh_read_set_leaves_an_external_edit_to_an_unwritten_file_detected() {
    // The core FIX-3 guarantee: refreshing ONLY the written files must NOT silently eat a genuine
    // external edit to a DIFFERENT tracked file (the old whole-baseline refresh did).
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let a = workspace.join("src/a.rs");
    let b = workspace.join("src/b.rs");
    std::fs::write(&a, b"a0").unwrap();
    std::fs::write(&b, b"b0").unwrap();
    registry.record_read_set(
        &workspace,
        &read_set_of(&[("src/a.rs", &a), ("src/b.rs", &b)]),
    );

    // The act WROTE a.rs; MEANWHILE b.rs was edited OUT-OF-BAND. Refresh only the written {a.rs}.
    std::fs::write(&a, b"a1 by act").unwrap();
    std::fs::write(&b, b"b1 external").unwrap();
    let written: BTreeSet<String> = ["src/a.rs".to_string()].into_iter().collect();
    registry
        .refresh_read_set(&workspace_handle(&workspace), &written)
        .unwrap();

    // a.rs is absorbed, but the external edit to the UNWRITTEN b.rs stays detected.
    let state = registry.external_edit_state(&workspace);
    assert!(
        state.externally_dirty,
        "the external edit to the unwritten b.rs survives the refresh"
    );
    assert_eq!(
        state.changed_files,
        vec!["src/b.rs".to_string()],
        "only the unwritten external edit remains; the written a.rs was absorbed"
    );
}

#[test]
fn refresh_read_set_continues_past_unreadable_file_and_tracks_unknown_baseline() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let a_target = workspace.join("src/a_real.rs");
    let a = workspace.join("src/a.rs");
    let b = workspace.join("src/b.rs");
    std::fs::write(&a_target, b"a0").unwrap();
    std::os::unix::fs::symlink("a_real.rs", &a).unwrap();
    std::fs::write(&b, b"b0").unwrap();

    let touched: BTreeSet<String> = ["src/a.rs".to_string(), "src/b.rs".to_string()]
        .into_iter()
        .collect();
    let err = registry
        .refresh_read_set(&workspace_handle(&workspace), &touched)
        .expect_err("unreadable symlink must still report an error");
    assert!(err.to_string().contains("src/a.rs"), "{err:#}");

    // `src/a.rs` has an unknown baseline (dirty), while `src/b.rs` was still baselined cleanly.
    let after_refresh = registry.external_edit_state(&workspace);
    assert!(after_refresh.externally_dirty);
    assert_eq!(after_refresh.changed_files, vec!["src/a.rs".to_string()]);

    // Modifying `src/b.rs` later MUST be detected — the unreadable `src/a.rs` did not hide it.
    std::fs::write(&b, b"b1 external").unwrap();
    let after_b_edit = registry.external_edit_state(&workspace);
    assert!(after_b_edit.externally_dirty);
    assert_eq!(
        after_b_edit.changed_files,
        vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
    );

    // Even if `src/a.rs` later becomes a regular file, its unknown baseline remains fail-closed
    // dirty rather than silently matching.
    std::fs::remove_file(&a).unwrap();
    std::fs::write(&a, b"a0").unwrap();
    let after_a_regular = registry.external_edit_state(&workspace);
    assert!(after_a_regular.externally_dirty);
    assert!(
        after_a_regular
            .changed_files
            .contains(&"src/a.rs".to_string()),
        "unknown baseline must stay dirty when unreadable file becomes readable: {:?}",
        after_a_regular.changed_files
    );
}

#[test]
fn external_edit_detection_uses_the_canonical_root() {
    // FIX-5: the baseline is keyed + read under the CANONICAL root, so a dotted/aliased `workspace`
    // arg resolves to the same record and reads the same files (never a wrong-path false-dirty).
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let x = workspace.join("src/x.rs");
    std::fs::write(&x, b"v0").unwrap();

    // Record via the plain path; detect via a DOTTED alias → same canonical record, clean.
    registry.record_read_set(&workspace, &read_set_of(&[("src/x.rs", &x)]));
    let dotted = workspace.join(".");
    assert!(
        !registry.external_edit_state(&dotted).externally_dirty,
        "a dotted alias resolves to the same canonical record and reads the same file"
    );

    // External write, detect again via the dotted alias → the canonical-root read finds the change.
    std::fs::write(&x, b"v1").unwrap();
    let via_dotted = registry.external_edit_state(&dotted);
    assert!(via_dotted.externally_dirty);
    assert_eq!(via_dotted.changed_files, vec!["src/x.rs".to_string()]);
}

#[test]
fn external_edit_state_reports_only_the_changed_tracked_files_sorted() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let a = workspace.join("src/a.rs");
    let b = workspace.join("src/b.rs");
    let c = workspace.join("src/c.rs");
    std::fs::write(&a, b"a0").unwrap();
    std::fs::write(&b, b"b0").unwrap();
    std::fs::write(&c, b"c0").unwrap();
    registry.record_read_set(
        &workspace,
        &read_set_of(&[("src/a.rs", &a), ("src/b.rs", &b), ("src/c.rs", &c)]),
    );

    // Edit only c then a (out of order) → changed_files lists just those two, sorted.
    std::fs::write(&c, b"c1").unwrap();
    std::fs::write(&a, b"a1").unwrap();
    let state = registry.external_edit_state(&workspace);
    assert!(state.externally_dirty);
    assert_eq!(
        state.changed_files,
        vec!["src/a.rs".to_string(), "src/c.rs".to_string()],
        "only the changed tracked files, sorted; the untouched b.rs is absent"
    );
}

#[test]
fn external_edit_state_counts_dirty_files_beyond_the_changed_file_sample_cap() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for i in 0..(EXTERNAL_CHANGED_FILES_CAP + 5) {
        let rel = format!("src/f{i:02}.rs");
        let abs = workspace.join(&rel);
        std::fs::write(&abs, format!("v0-{i}")).unwrap();
        entries.push((rel, abs));
    }
    let read_set = entries
        .iter()
        .map(|(rel, abs)| (rel.clone(), hash_file(abs)))
        .collect::<BTreeMap<_, _>>();
    registry.record_read_set(&workspace, &read_set);

    for (i, (_, abs)) in entries.iter().enumerate() {
        std::fs::write(abs, format!("v1-{i}")).unwrap();
    }

    let state = registry.external_edit_state(&workspace);
    assert!(state.externally_dirty);
    assert_eq!(state.changed_files.len(), EXTERNAL_CHANGED_FILES_CAP);
    assert_eq!(
        state.changed_files_total_count,
        EXTERNAL_CHANGED_FILES_CAP + 5
    );
    assert_eq!(state.changed_files_cap, EXTERNAL_CHANGED_FILES_CAP);
    assert!(state.changed_files_truncated);
    assert_eq!(state.changed_files[0], "src/f00.rs");
    assert_eq!(
        state.changed_files[EXTERNAL_CHANGED_FILES_CAP - 1],
        "src/f49.rs"
    );
    let remediation = state.remediation().expect("dirty state owes remediation");
    assert!(
        remediation.contains("55 files were edited directly on disk"),
        "{remediation}"
    );
    assert!(remediation.contains("and 45 more"), "{remediation}");
}

#[test]
fn external_edit_state_on_an_unknown_workspace_is_the_clean_default() {
    let registry = EditSessionRegistry::new();
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();

    // Nothing was ever recorded → clean default, and it must NOT create a record (a later record
    // then starts the epoch from 0).
    let state = registry.external_edit_state(&workspace);
    assert!(!state.externally_dirty);
    assert!(state.changed_files.is_empty());
    assert_eq!(state.external_edit_epoch, 0);
}

#[test]
fn external_edit_state_serializes_with_snake_case_keys() {
    let state = ExternalEditState {
        externally_dirty: true,
        changed_files: vec!["src/a.rs".to_string()],
        changed_files_total_count: 1,
        changed_files_cap: EXTERNAL_CHANGED_FILES_CAP,
        changed_files_truncated: false,
        external_edit_epoch: 3,
    };
    let json = serde_json::to_value(&state).unwrap();
    assert_eq!(json["externally_dirty"], true);
    assert_eq!(json["changed_files"], serde_json::json!(["src/a.rs"]));
    assert_eq!(json["changed_files_total_count"], 1);
    assert_eq!(json["changed_files_cap"], EXTERNAL_CHANGED_FILES_CAP);
    assert!(json.get("changed_files_truncated").is_none(), "{json}");
    assert_eq!(json["external_edit_epoch"], 3);
}

// ---- PR-17: shared remediation + capped status-file summary helpers ----

#[test]
fn remediation_is_none_when_clean_and_some_when_dirty() {
    // A clean workspace owes no remediation (the shared helper drives observe/discover/status).
    assert!(ExternalEditState::default().remediation().is_none());

    let dirty = ExternalEditState {
        externally_dirty: true,
        changed_files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
        changed_files_total_count: 2,
        changed_files_cap: EXTERNAL_CHANGED_FILES_CAP,
        changed_files_truncated: false,
        external_edit_epoch: 1,
    };
    let text = dirty.remediation().expect("a dirty state owes remediation");
    // One compact sentence: the count, the drifted files, and the three remedies.
    assert!(
        text.contains("2 files were edited directly on disk"),
        "{text}"
    );
    assert!(text.contains("src/a.rs"), "{text}");
    assert!(text.contains("src/b.rs"), "{text}");
    assert!(text.contains("re-simulate"), "{text}");
    assert!(text.contains("workspace(action=\"prepare\")"), "{text}");
    assert!(text.contains("external evaluation"), "{text}");
}

#[test]
fn remediation_singularizes_one_file_and_summarizes_overflow() {
    let one = ExternalEditState {
        externally_dirty: true,
        changed_files: vec!["src/only.rs".to_string()],
        changed_files_total_count: 1,
        changed_files_cap: EXTERNAL_CHANGED_FILES_CAP,
        changed_files_truncated: false,
        external_edit_epoch: 0,
    };
    let text = one.remediation().unwrap();
    assert!(
        text.contains("1 file was edited directly on disk"),
        "{text}"
    );

    // More than the inline cap → the sentence names EXTERNAL_REMEDIATION_FILES_CAP and summarizes
    // the remainder as "and N more", never dumping an unbounded list.
    let many: Vec<String> = (0..15).map(|i| format!("src/f{i}.rs")).collect();
    let big = ExternalEditState {
        externally_dirty: true,
        changed_files: many,
        changed_files_total_count: 15,
        changed_files_cap: EXTERNAL_CHANGED_FILES_CAP,
        changed_files_truncated: false,
        external_edit_epoch: 0,
    };
    let text = big.remediation().unwrap();
    assert!(text.contains("15 files were edited"), "{text}");
    assert!(text.contains("and 5 more"), "{text}");
}

#[test]
fn status_files_caps_at_the_status_limit() {
    assert!(ExternalEditState::default().status_files().is_empty());

    let many: Vec<String> = (0..25).map(|i| format!("src/f{i:02}.rs")).collect();
    let state = ExternalEditState {
        externally_dirty: true,
        changed_files: many,
        changed_files_total_count: 25,
        changed_files_cap: EXTERNAL_CHANGED_FILES_CAP,
        changed_files_truncated: false,
        external_edit_epoch: 0,
    };
    let files = state.status_files();
    assert_eq!(
        files.len(),
        EXTERNAL_STATUS_FILES_CAP,
        "capped to the status limit"
    );
    assert_eq!(files[0], "src/f00.rs", "keeps the sorted head slice");
    assert_eq!(state.total_changed_files(), 25);
    assert_eq!(state.status_files_cap(), EXTERNAL_STATUS_FILES_CAP);
    assert!(state.status_files_truncated());
}
