// rmc-boundary: legacy-cargo
use std::path::Path;
use std::sync::Mutex;
use std::sync::OnceLock;

use rmc_edit_driver::{
    CallsiteFill, CascadeKind, CascadePolicy, EditClass, EditError, EditSession, EditVerb, Effects,
    ParameterChange, RustVisibility, SignatureCallsitePolicy, SignatureChange, VerbTarget,
    apply_effects as apply_effects_with_artifact, compute_effects,
};
use rmc_graph_build::{BuildOptions, build_and_persist};
use rmc_graph_store::{
    OpenedSnapshot, WorkspaceGraphStore, clear_workspace_snapshots, open_current, test_graph_store,
    test_workspace,
};
use rmc_indexing::indexing::{IncrementalIndexRequest, index_project_incrementally};
use rmc_runtime::GateBoundaryMatch as BoundaryMatch;
use rmc_runtime::{
    ActEdit, ArtifactRoot, GateReason, GateVerdict, ReadFreshness, RuntimeClearRequest,
    RuntimeClearScope, RuntimeState, WorkspaceRoot, apply_edit_with_refresh,
};
use rmc_workspace_fs::{ArtifactFs, ArtifactRel, MAX_FILES_OPENED};

static SERIAL: Mutex<()> = Mutex::new(());

fn open_session(root: &Path) -> anyhow::Result<EditSession> {
    let workspace = WorkspaceRoot::open(root)?.handle();
    let toolchain = rmc_graph_build::live_toolchain_identity(&workspace)?;
    Ok(EditSession::open_with_toolchain(
        workspace,
        graph_store(root)?,
        &toolchain,
    )?)
}

fn graph_store(root: &Path) -> anyhow::Result<WorkspaceGraphStore> {
    static ARTIFACT_ROOT: OnceLock<std::path::PathBuf> = OnceLock::new();
    let artifacts = ARTIFACT_ROOT.get_or_init(|| tempfile::tempdir().unwrap().keep());
    test_graph_store(artifacts, root)
}

fn apply_effects(
    session: &mut EditSession,
    effects: &Effects,
) -> rmc_edit_driver::EditResult<rmc_edit_driver::EditOutcome> {
    let artifact_dir = tempfile::tempdir().map_err(|source| EditError::Io {
        path: std::path::PathBuf::from("."),
        op: "create test artifact root",
        source,
    })?;
    let artifact = ArtifactRoot::open(artifact_dir.path()).map_err(|source| EditError::Io {
        path: std::path::PathBuf::from("."),
        op: "open test artifact root",
        source: std::io::Error::other(source.to_string()),
    })?;
    apply_effects_with_artifact(session, &artifact.handle(), effects)
}

fn test_runtime() -> RuntimeState {
    let path = tempfile::tempdir().unwrap().keep();
    RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&path).unwrap()).unwrap()
}

const CARGO_TOML: &str = r#"
[package]
name = "rmc_refresh_fixture"
version = "0.1.0"
edition = "2021"

[lib]
path = "src/lib.rs"

[workspace]
"#;

const LIB_RS: &str = r#"
pub mod a;
pub mod dest;

pub fn root_anchor() -> u32 {
    0
}
"#;

const A_RS: &str = r#"
pub fn item() -> u32 {
    1
}
"#;

const DEST_RS: &str = r#"
pub fn dest_anchor() -> u32 {
    0
}
"#;

#[test]
#[ignore = "expensive all-target edit E2E; run this test explicitly and serially"]
fn refresh_retry_after_structural_apply_matches_cold_rebuild() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/edit-refresh-e2e");
    std::fs::create_dir_all(&target)?;
    let directory = tempfile::tempdir_in(std::fs::canonicalize(target)?)?;
    let workspace_path = directory.path().join("workspace");
    let artifact_path = directory.path().join("artifacts");
    std::fs::create_dir(&workspace_path)?;
    std::fs::create_dir(&artifact_path)?;
    let root = workspace_path.as_path();
    materialize_fixture(root)?;
    let workspace = WorkspaceRoot::open(root)?.handle();
    let artifacts = ArtifactRoot::open(&artifact_path)?.handle();
    let store =
        rmc_graph_store::GraphStoreRoot::new(artifacts.clone())?.for_workspace(&workspace)?;
    let rebuild = || -> anyhow::Result<()> {
        build_and_persist(
            &workspace,
            &store,
            BuildOptions {
                force_rebuild: true,
                ..BuildOptions::legacy_cargo()
            },
        )?;
        Ok(())
    };

    rebuild()?;
    let mut session = EditSession::open_with_toolchain(
        workspace.clone(),
        store.clone(),
        &rmc_graph_build::live_toolchain_identity(&workspace)?,
    )?;
    let move_module = EditVerb::MoveModule {
        module: q("rmc_refresh_fixture::a"),
        destination_parent: q("rmc_refresh_fixture::dest"),
    };
    let effects = compute_effects(&mut session, &move_module)?;
    assert!(
        effects
            .edits()
            .iter()
            .any(|edit| edit.has_file_operations())
    );
    let moved = apply_effects_with_artifact(&mut session, &artifacts, &effects)?;
    assert!(moved.applied());
    assert!(session.needs_refresh());
    assert!(!root.join("src/a.rs").exists());
    assert!(root.join("src/dest/a.rs").exists());

    let modify_moved_item = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::dest::a::item"),
        replacement_body: "{\n    41\n}".to_string(),
    };
    let refreshed = apply_edit_with_refresh(
        &mut session,
        &artifacts,
        &modify_moved_item,
        &rmc_graph_build::BuildOptions::legacy_cargo(),
        |_root| rebuild(),
    )?;
    assert!(refreshed.refreshed);
    assert!(refreshed.outcome.applied());
    assert!(std::fs::read_to_string(root.join("src/dest/a.rs"))?.contains("41"));

    rebuild()?;
    let snapshot = open_current(&store)?.expect("snapshot after refresh");
    let post_refresh_signature = graph_signature(&snapshot)?;
    assert!(
        snapshot
            .lookup_by_qualified_name("rmc_refresh_fixture::dest::a::item")?
            .is_some()
    );
    assert!(
        snapshot
            .lookup_by_qualified_name("rmc_refresh_fixture::a::item")?
            .is_none()
    );

    drop(snapshot);
    drop(session);
    let cleared = clear_workspace_snapshots(&store, false);
    anyhow::ensure!(
        cleared.errors.is_empty(),
        "failed to clear graph snapshots: {:?}",
        cleared.errors
    );
    rebuild()?;
    let snapshot = open_current(&store)?.expect("snapshot after cold rebuild");
    let cold_signature = graph_signature(&snapshot)?;
    assert_eq!(post_refresh_signature, cold_signature);

    drop(snapshot);
    let cleared = clear_workspace_snapshots(&store, false);
    anyhow::ensure!(
        cleared.errors.is_empty(),
        "failed to clear graph snapshots: {:?}",
        cleared.errors
    );
    Ok(())
}

/// 2d apply-boundary proof: a `modify_body` whose new block INTRODUCES `unsafe` is refused by the
/// unsafe delta-gate at the pre-write boundary — `apply_effects` returns `GateRefused` and NOTHING
/// from those effects reaches disk (the gate runs before planning or durable intent), and the
/// session revision does not advance. A SAFE `modify_body` on the same pristine target then applies
/// cleanly (control), proving the refusal is the gate's doing — not a broken edit.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn unsafe_gate_refuses_modify_body_without_writing() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let target = "rmc_refresh_fixture::a::item";
    let a_rs = root.join("src/a.rs");

    // PROOF — an `unsafe { … }` body trips the unsafe gate. `compute_effects` succeeds (it only
    // projects + stamps the firing signal); `apply_effects` refuses BEFORE any write.
    let pristine = std::fs::read_to_string(&a_rs)?;
    let rev_before = session.rev();
    let unsafe_verb = EditVerb::ModifyBody {
        target: q(target),
        replacement_body: "{\n    unsafe { 3 }\n}".to_string(),
    };
    let unsafe_effects = compute_effects(&mut session, &unsafe_verb)?;
    assert!(
        unsafe_effects.introduces_unsafe(),
        "modify_body adding an `unsafe` block must flag introduces_unsafe"
    );
    let refused = apply_effects(&mut session, &unsafe_effects)
        .expect_err("the unsafe gate must refuse the apply");
    match refused {
        EditError::GateRefused { reasons } => assert!(
            reasons.iter().any(|r| r.code == "unsafe_introduced"),
            "expected an unsafe_introduced refusal, got {reasons:?}"
        ),
        other => panic!("expected GateRefused, got {other:?}"),
    }
    // Nothing from those effects hit disk, and the session did not advance.
    assert_eq!(
        std::fs::read_to_string(&a_rs)?,
        pristine,
        "a gate-refused apply must not write to disk"
    );
    assert_eq!(
        session.rev(),
        rev_before,
        "a gate-refused apply must not advance rev"
    );

    // CONTROL — a SAFE body on the same target passes the gate, writes, and advances rev.
    let safe_verb = EditVerb::ModifyBody {
        target: q(target),
        replacement_body: "{\n    2\n}".to_string(),
    };
    let safe_effects = compute_effects(&mut session, &safe_verb)?;
    assert!(
        !safe_effects.introduces_unsafe(),
        "a safe body must not flag introduces_unsafe"
    );
    let applied = apply_effects(&mut session, &safe_effects)?;
    assert!(applied.applied());
    assert!(
        std::fs::read_to_string(&a_rs)?.contains("2"),
        "the safe edit must land on disk"
    );
    assert_ne!(session.rev(), rev_before, "a clean apply advances rev");

    // The store refuses to clear a snapshot database still open in this process; release the
    // session (and its redb handle) before teardown, matching the file's other tests.
    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// §3.4-b step 10 apply-boundary proof: a `modify_body` whose new body REGRESSES cyclomatic complexity
/// past the policy cap (25) is refused by the complexity delta-gate at the pre-write boundary —
/// `apply_effects` returns `GateRefused { complexity_regression }`, NOTHING from those effects reaches
/// disk (the gate precedes planning and durable intent), and the session rev does not advance. A
/// simple body that holds complexity then applies cleanly (control), proving the refusal is the gate's
/// doing — not a broken edit.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn complexity_gate_refuses_modify_body_without_writing() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let target = "rmc_refresh_fixture::a::item";
    let a_rs = root.join("src/a.rs");
    let pristine = std::fs::read_to_string(&a_rs)?;
    let rev_before = session.rev();

    // PROOF — 26 `if`s is cyclomatic 27, well past the cap of 25; the original `{ 1 }` is 1, so this is
    // a genuine regression. `compute_effects` projects the `ComplexityDelta`; `apply_effects` refuses at
    // the gate BEFORE any write.
    let mut over_cap = String::from("{\n");
    for i in 0..26u32 {
        over_cap.push_str(&format!("    if x{i} {{}}\n"));
    }
    over_cap.push('}');
    let regress = EditVerb::ModifyBody {
        target: q(target),
        replacement_body: over_cap,
    };
    let regress_effects = compute_effects(&mut session, &regress)?;
    let refused = apply_effects(&mut session, &regress_effects)
        .expect_err("the complexity gate must refuse the apply");
    match refused {
        EditError::GateRefused { reasons } => assert!(
            reasons.iter().any(|r| r.code == "complexity_regression"),
            "expected a complexity_regression refusal, got {reasons:?}"
        ),
        other => panic!("expected GateRefused, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&a_rs)?,
        pristine,
        "a gate-refused apply must not write to disk"
    );
    assert_eq!(
        session.rev(),
        rev_before,
        "a gate-refused apply must not advance rev"
    );

    // CONTROL — a simple body holds complexity at 1; the gate passes and it lands.
    let simple = EditVerb::ModifyBody {
        target: q(target),
        replacement_body: "{\n    2\n}".to_string(),
    };
    let simple_effects = compute_effects(&mut session, &simple)?;
    let applied = apply_effects(&mut session, &simple_effects)?;
    assert!(applied.applied());
    assert!(
        std::fs::read_to_string(&a_rs)?.contains('2'),
        "the simple edit must land on disk"
    );
    assert_ne!(session.rev(), rev_before, "a clean apply advances rev");

    // The store refuses to clear a snapshot database still open in this process; release the
    // session (and its redb handle) before teardown, matching the file's other tests.
    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// §3.4-b step 9 apply-boundary proof: a `modify_signature` that WIDENS a `pub(crate)` item to `pub`
/// while its only consumer is in-crate is refused by the visibility-widening delta-gate at the pre-write
/// boundary — `apply_effects` returns `GateRefused { visibility_widened }`, NOTHING reaches disk, and
/// the session rev does not advance. A non-widening signature edit (return type only, still
/// `pub(crate)`) then applies cleanly (control).
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn visibility_gate_refuses_modify_signature_without_writing() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    // `m::helper` is `pub(crate)` and referenced ONLY in-crate (by `root_use`), so the visibility gate
    // can prove that widening it to `pub` exceeds what its workspace consumers require.
    materialize(
        root,
        "vis_fixture",
        &[
            (
                "lib.rs",
                "pub mod m;\npub fn root_use() -> u32 {\n    crate::m::helper(0)\n}\n",
            ),
            (
                "m.rs",
                "pub(crate) fn helper(seed: u32) -> u32 {\n    0\n}\n",
            ),
        ],
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let m_rs = root.join("src/m.rs");
    let pristine = std::fs::read_to_string(&m_rs)?;
    let rev_before = session.rev();

    // PROOF — `pub(crate)` -> `pub` is a gratuitous widening (the sole consumer is same-crate).
    // Raw `replacement_signature` edits are withdrawn (GN-I26/GN-I63), so the widening is issued
    // through the typed `change_visibility` verb; `compute_effects` projects the
    // `VisibilityDelta { before: Crate, after: Public }` and `apply_effects` refuses at the gate
    // before any write.
    let widen = EditVerb::ChangeVisibility {
        target: q("vis_fixture::m::helper"),
        visibility: RustVisibility::Public,
    };
    let widen_effects = compute_effects(&mut session, &widen)?;
    let refused = apply_effects(&mut session, &widen_effects)
        .expect_err("the visibility gate must refuse the apply");
    match refused {
        EditError::GateRefused { reasons } => assert!(
            reasons.iter().any(|r| r.code == "visibility_widened"),
            "expected a visibility_widened refusal, got {reasons:?}"
        ),
        other => panic!("expected GateRefused, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&m_rs)?,
        pristine,
        "a gate-refused apply must not write to disk"
    );
    assert_eq!(
        session.rev(),
        rev_before,
        "a gate-refused apply must not advance rev"
    );

    // CONTROL — a typed signature edit that does NOT touch visibility (parameter rename only)
    // passes the gate and lands.
    let narrow = SignatureChange::new_parameter_change(
        q("vis_fixture::m::helper"),
        ParameterChange::Rename {
            from: "seed".to_string(),
            to: "base".to_string(),
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::RefuseIfMissing,
    );
    let narrow_effects =
        compute_effects(&mut session, &EditVerb::ModifySignature { change: narrow })?;
    let applied = apply_effects(&mut session, &narrow_effects)?;
    assert!(applied.applied());
    assert!(
        std::fs::read_to_string(&m_rs)?.contains("base"),
        "the non-widening edit must land on disk"
    );
    assert_ne!(session.rev(), rev_before, "a clean apply advances rev");

    // The store refuses to clear a snapshot database still open in this process; release the
    // session (and its redb handle) before teardown, matching the file's other tests.
    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn simulate_edit_annotates_workspace_allowlisted_gate_reason() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let verb = visibility_widening_edit();

    let allowlisted = tempfile::tempdir()?;
    let allowlisted_root = allowlisted.path();
    materialize_visibility_fixture(allowlisted_root)?;
    write_visibility_allowlist(allowlisted_root, "vis_fixture::m::helper")?;
    clear_default_snapshots(allowlisted_root)?;
    force_build(allowlisted_root)?;

    let runtime = test_runtime();
    let sim = runtime.simulate_edit(allowlisted_root, &verb).await?;
    let reason = visibility_gate_reason(&sim.gate);
    assert_eq!(reason.origin, "visibility");
    assert_eq!(reason.boundary.as_deref(), Some("vis_fixture::m::helper"));
    let hit = reason
        .allowlist_hit
        .as_ref()
        .expect("exact workspace allowlist entry annotates simulate output");
    assert_eq!(hit.entry_index, 0);
    assert_eq!(hit.match_kind, BoundaryMatch::Exact);
    assert_eq!(hit.origin.as_deref(), Some("visibility"));
    assert_eq!(hit.boundary.as_deref(), Some("vis_fixture::m::helper"));

    let exact_miss = tempfile::tempdir()?;
    let exact_miss_root = exact_miss.path();
    materialize_visibility_fixture(exact_miss_root)?;
    write_visibility_allowlist(exact_miss_root, "vis_fixture::m::helper ")?;
    clear_default_snapshots(exact_miss_root)?;
    force_build(exact_miss_root)?;

    let runtime = test_runtime();
    let sim = runtime.simulate_edit(exact_miss_root, &verb).await?;
    let reason = visibility_gate_reason(&sim.gate);
    assert_eq!(reason.boundary.as_deref(), Some("vis_fixture::m::helper"));
    assert!(
        reason.allowlist_hit.is_none(),
        "boundary matching is exact; a trailing-space config entry must not annotate simulate output"
    );

    clear_default_snapshots(allowlisted_root)?;
    clear_default_snapshots(exact_miss_root)?;
    Ok(())
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn check_edit_annotates_workspace_allowlisted_gate_reason() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let verb = visibility_widening_edit();

    let allowlisted = tempfile::tempdir()?;
    let allowlisted_root = allowlisted.path();
    materialize_visibility_fixture(allowlisted_root)?;
    write_visibility_allowlist(allowlisted_root, "vis_fixture::m::helper")?;
    clear_default_snapshots(allowlisted_root)?;
    force_build(allowlisted_root)?;

    let runtime = test_runtime();
    // The read-only check session deliberately never rebuilds (edit_sessions.rs:621-627), so
    // seed the runtime's own graph store first: `force_build` above writes to the E2E harness's
    // shared static artifact root, which the runtime cannot see, while simulate's rebuild
    // publishes the snapshot into the runtime's root.
    runtime.simulate_edit(allowlisted_root, &verb).await?;
    let checked = runtime.check_edit(allowlisted_root, &verb).await?;
    let reason = visibility_gate_reason(&checked.gate);
    let hit = reason
        .allowlist_hit
        .as_ref()
        .expect("exact workspace allowlist entry annotates check output");
    assert_eq!(hit.match_kind, BoundaryMatch::Exact);
    assert_eq!(hit.boundary.as_deref(), Some("vis_fixture::m::helper"));

    let exact_miss = tempfile::tempdir()?;
    let exact_miss_root = exact_miss.path();
    materialize_visibility_fixture(exact_miss_root)?;
    write_visibility_allowlist(exact_miss_root, "vis_fixture::m::helper ")?;
    clear_default_snapshots(exact_miss_root)?;
    force_build(exact_miss_root)?;

    let runtime = test_runtime();
    // Same seeding as above: publish the snapshot into the runtime's own graph store before the
    // read-only check.
    runtime.simulate_edit(exact_miss_root, &verb).await?;
    let checked = runtime.check_edit(exact_miss_root, &verb).await?;
    let reason = visibility_gate_reason(&checked.gate);
    assert_eq!(reason.boundary.as_deref(), Some("vis_fixture::m::helper"));
    assert!(
        reason.allowlist_hit.is_none(),
        "boundary matching is exact; a trailing-space config entry must not annotate check output"
    );

    clear_default_snapshots(allowlisted_root)?;
    clear_default_snapshots(exact_miss_root)?;
    Ok(())
}

/// 4a / PR-34 (M-038) coordinator proof: canonical [`RuntimeState::act_edit`] opens the warm session
/// itself, applies a structural move under the workspace exclusive lock, runs the post-apply graph
/// refresh, and a follow-up body edit into the moved subtree applies against the refreshed graph.
/// Throwaway fixture only (never monorepo HEAD).
///
/// Default-CI subset (PR-34): SERIAL serializes RA builds; prefer `--test-threads=1` with siblings.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn coordinator_apply_edit_opens_applies_and_refreshes_under_lock() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();

    // Structural move lands on disk; post-apply graph refresh republishes CURRENT (clears pending).
    let move_module = EditVerb::MoveModule {
        module: q("rmc_refresh_fixture::a"),
        destination_parent: q("rmc_refresh_fixture::dest"),
    };
    let moved = runtime.act_edit(root, &move_module, None).await?;
    match moved {
        ActEdit::Applied {
            applied, freshness, ..
        } => {
            assert!(applied, "structural apply must succeed");
            assert!(
                freshness.graph.succeeded,
                "post-apply graph refresh must succeed so the session sees the move, got {freshness:?}"
            );
        }
        other => panic!("expected Applied structural move, got {other:?}"),
    }
    assert!(root.join("src/dest/a.rs").exists());
    assert!(
        !runtime.edit_sessions().has_pending_edits(root),
        "successful post-apply republish clears the transient pending flag"
    );

    // Follow-up into the moved subtree: either the post-apply refresh already published the new
    // node-set, or the coordinator rebuild-retries on RefreshNeeded — either way the body lands.
    let modify_moved = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::dest::a::item"),
        replacement_body: "{\n    9\n}".to_string(),
    };
    let refreshed = runtime.act_edit(root, &modify_moved, None).await?;
    assert!(matches!(refreshed, ActEdit::Applied { applied: true, .. }));
    assert!(std::fs::read_to_string(root.join("src/dest/a.rs"))?.contains("9"));

    clear_default_snapshots(root)?;
    Ok(())
}

/// 4d / PR-34 (M-038): a SUCCESSFUL `build_hypergraph`-equivalent republish must (a) SERIALIZE
/// against a competing workspace-lock holder through to its publish, and (b) afterwards EVICT the
/// warm `EditSession` + CLEAR any pending-edits flag. Deferred act with a pre-republish token then
/// REFUSES with "session gone" (no reopen) — throwaway fixture only.
///
/// Warm session comes from `simulate` (post-apply act already republishes and would clear the
/// session). Pending is seeded explicitly to prove the clear half under concurrent rebuild.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn build_hypergraph_republish_clears_pending_and_refuses_stale_graph_token_under_lock()
-> anyhow::Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();

    let deferred = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    3\n}".to_string(),
    };
    let sim = runtime.simulate_edit(root, &deferred).await?;
    assert!(
        matches!(sim.gate, GateVerdict::Pass),
        "simulate over a safe body must pass the gate, got {:?}",
        sim.gate
    );
    // Seed pending the way a mid-flight apply would before post-apply republish.
    runtime.edit_sessions().mark_pending(root);
    assert!(runtime.edit_sessions().has_pending_edits(root));

    // --- SERIALIZATION: a competing holder owns the workspace lock; the build-equivalent
    //     (lock → build_and_persist → notify_snapshot_republished) must BLOCK until release. ---
    let guard = runtime.workspace_locks().lock_exclusive(root).await?;
    let build_runtime = runtime.clone();
    let build_root = root.to_path_buf();
    let build = tokio::spawn(async move {
        let lock = build_runtime
            .workspace_locks()
            .lock_exclusive(&build_root)
            .await?;
        let dir = build_root.clone();
        // Add an unrelated file so rebuilding advances `CURRENT`'s `graph_id` while leaving `a.rs`
        // untouched.
        std::fs::write(dir.join("src/extra_republish.rs"), "pub fn extra() {}\n")?;
        tokio::task::spawn_blocking(move || force_build(&dir))
            .await
            .expect("build join")?;
        build_runtime.notify_snapshot_republished(&lock)?;
        anyhow::Ok(())
    });

    runtime.workspace_locks().await_contention(1).await;
    assert!(
        !build.is_finished(),
        "the republish must block on the held workspace lock (serialization)"
    );

    drop(guard);
    build.await.expect("build task panicked")?;

    assert!(
        !runtime.edit_sessions().has_pending_edits(root),
        "a successful republish must clear the pending-edits flag"
    );

    let acted = runtime.act_edit(root, &deferred, Some(sim.token)).await?;
    match acted {
        ActEdit::Refused { reason, .. } => assert!(
            reason.contains("graph rebuilt since simulate"),
            "a deferred act after republish must refuse on stale graph_id, got: {reason}"
        ),
        other => panic!("expected Refused after republish, got {other:?}"),
    }

    clear_default_snapshots(root)?;
    Ok(())
}

/// 4g-a / PR-34 (§3.5 freshness spine): a `simulate` mints a freshness token WITHOUT writing or
/// marking the workspace pending; a deferred `act` presenting that token while the session is
/// unchanged passes every freshness channel and APPLIES on a throwaway fixture.
///
/// Default-CI subset (PR-34 / M-038).
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn simulate_then_deferred_act_applies_when_fresh() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let a_rs = root.join("src/a.rs");
    let pristine = std::fs::read_to_string(&a_rs)?;

    let verb = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    7\n}".to_string(),
    };

    let sim = runtime.simulate_edit(root, &verb).await?;
    assert!(
        matches!(sim.gate, GateVerdict::Pass),
        "a safe body passes the dry gate, got {:?}",
        sim.gate
    );
    assert_eq!(
        sim.token.plan_hash.len(),
        64,
        "the token carries a canonical SHA-256 plan hash"
    );
    assert_eq!(
        std::fs::read_to_string(&a_rs)?,
        pristine,
        "simulate must not write to disk"
    );
    assert!(
        !runtime.edit_sessions().has_pending_edits(root),
        "simulate must not mark the workspace pending"
    );

    let acted = runtime.act_edit(root, &verb, Some(sim.token)).await?;
    match acted {
        ActEdit::Applied {
            applied, freshness, ..
        } => {
            assert!(applied, "a fresh deferred act applies");
            assert!(
                freshness.graph.succeeded,
                "the post-apply graph refresh succeeds"
            );
        }
        ActEdit::Refused { reason, .. } => {
            panic!("a fresh deferred act must apply, got Refused: {reason}")
        }
    }
    assert!(
        std::fs::read_to_string(&a_rs)?.contains("7"),
        "the deferred act lands on disk"
    );
    assert!(
        !runtime.edit_sessions().has_pending_edits(root),
        "a successful graph republish clears the now-satisfied pending marker"
    );

    clear_default_snapshots(root)?;
    Ok(())
}

/// PR-34 stale-token E2E (complements PR-25 / M-058 unit proof): an intervening apply rewrites disk
/// (and post-apply republish may drop the warm session). A previously minted token must REFUSE
/// without writing the stale plan — either as freshness drift or session-gone. Throwaway only.
///
/// Default-CI subset (PR-34 / M-038).
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn deferred_act_refused_after_intervening_in_session_edit() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let a_rs = root.join("src/a.rs");

    let planned = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    7\n}".to_string(),
    };
    let sim = runtime.simulate_edit(root, &planned).await?;

    let intervening = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    8\n}".to_string(),
    };
    let mid = runtime.act_edit(root, &intervening, None).await?;
    assert!(
        matches!(mid, ActEdit::Applied { applied: true, .. }),
        "the intervening edit applies, got {mid:?}"
    );

    let acted = runtime.act_edit(root, &planned, Some(sim.token)).await?;
    match acted {
        ActEdit::Refused { reason, .. } => {
            assert!(
                reason.contains("re-simulate")
                    || reason.contains("session gone")
                    || reason.contains("no warm session")
                    || reason.contains("tracked file changed"),
                "stale deferred act must refuse with a re-simulate/session-gone signal, got: {reason}"
            );
        }
        ActEdit::Applied { .. } => panic!("a stale deferred act must be refused, not applied"),
    }
    let on_disk = std::fs::read_to_string(&a_rs)?;
    assert!(on_disk.contains("8"), "the intervening edit stands");
    assert!(
        !on_disk.contains("7"),
        "the refused stale plan never reached disk"
    );

    clear_default_snapshots(root)?;
    Ok(())
}

/// PR-16 runtime drift path: a real `simulate` seeds the external baseline; a direct disk edit then
/// makes the next real `simulate` hit `ExternalDrift` before it can produce new effects. The runtime
/// still counts that observation and status reports the workspace dirty with the incremented epoch.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn simulate_external_edit_then_simulate_error_bumps_external_epoch() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let a_rs = root.join("src/a.rs");
    let verb = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    7\n}".to_string(),
    };

    let _sim = runtime.simulate_edit(root, &verb).await?;
    assert_eq!(runtime.workspace_freshness(root).external_edit_epoch, 0);

    std::fs::write(&a_rs, "pub fn item() -> u32 {\n    2\n}\n")?;
    let err = runtime
        .simulate_edit(root, &verb)
        .await
        .expect_err("the second simulate must observe ExternalDrift");
    assert!(format!("{err:#}").contains("external drift"), "{err:#}");

    let status = runtime.workspace_freshness(root);
    assert!(status.externally_dirty);
    assert_eq!(status.external_edit_epoch, 1);
    assert_eq!(status.externally_dirty_files, vec!["src/a.rs".to_string()]);

    clear_default_snapshots(root)?;
    Ok(())
}

/// PR-16 runtime drift path: a token-bearing `act` observes disk-hash drift before recomputing
/// effects, refuses cleanly, and increments the same external-edit epoch that status surfaces.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn simulate_external_edit_then_token_act_refusal_bumps_external_epoch() -> anyhow::Result<()>
{
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let a_rs = root.join("src/a.rs");
    let verb = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    7\n}".to_string(),
    };

    let sim = runtime.simulate_edit(root, &verb).await?;
    std::fs::write(&a_rs, "pub fn item() -> u32 {\n    2\n}\n")?;

    let acted = runtime.act_edit(root, &verb, Some(sim.token)).await?;
    match acted {
        ActEdit::Refused { reason, .. } => {
            assert!(reason.contains("tracked file changed"), "{reason}");
            assert!(reason.contains("re-simulate"), "{reason}");
        }
        ActEdit::Applied { .. } => panic!("a token with external disk drift must be refused"),
    }
    assert!(
        !std::fs::read_to_string(&a_rs)?.contains("7"),
        "the refused token act must not write"
    );

    let status = runtime.workspace_freshness(root);
    assert!(status.externally_dirty);
    assert_eq!(status.external_edit_epoch, 1);
    assert_eq!(status.externally_dirty_files, vec!["src/a.rs".to_string()]);

    clear_default_snapshots(root)?;
    Ok(())
}

/// PR-16 act baseline path: a no-token `act` with no prior simulate still inserts a baseline for the
/// source file it touched, so a later direct disk edit is visible in runtime status.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn no_token_act_baselines_body_edit_for_external_status() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let a_rs = root.join("src/a.rs");
    let verb = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    7\n}".to_string(),
    };

    match runtime.act_edit(root, &verb, None).await? {
        ActEdit::Applied { applied: true, .. } => {}
        other => panic!("the no-token act must apply, got {other:?}"),
    }
    assert!(
        !runtime.workspace_freshness(root).externally_dirty,
        "the act's own source write is immediately baselined"
    );

    std::fs::write(&a_rs, "pub fn item() -> u32 {\n    9\n}\n")?;
    let status = runtime.workspace_freshness(root);
    assert!(status.externally_dirty);
    assert_eq!(status.externally_dirty_files, vec!["src/a.rs".to_string()]);

    clear_default_snapshots(root)?;
    Ok(())
}

/// PR-16 act baseline path: an act-created file (split_module's new sibling module) is inserted into
/// the external baseline even though it was intentionally absent from the simulate token read-set.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn split_module_no_token_act_baselines_created_file_for_external_status() -> anyhow::Result<()>
{
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_split_module_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let verb = EditVerb::SplitModule {
        module: q("acme::foo::bar"),
        new_module: "baz".to_string(),
        items: vec!["pulled".to_string()],
    };

    match runtime.act_edit(root, &verb, None).await? {
        ActEdit::Applied { applied: true, .. } => {}
        other => panic!("the split_module act must apply, got {other:?}"),
    }
    let baz_rs = root.join("src/foo/baz.rs");
    assert!(
        baz_rs.exists(),
        "split_module created the new sibling module file"
    );
    assert!(
        !runtime.workspace_freshness(root).externally_dirty,
        "the act-created file is clean immediately after baseline refresh"
    );

    std::fs::write(&baz_rs, "pub fn pulled() -> u32 {\n    99\n}\n")?;
    let status = runtime.workspace_freshness(root);
    assert!(status.externally_dirty);
    assert_eq!(
        status.externally_dirty_files,
        vec!["src/foo/baz.rs".to_string()]
    );

    clear_default_snapshots(root)?;
    Ok(())
}

/// PR-16 act baseline path: a file move baselines the destination and the absent source, so the move
/// itself is clean while later direct edits to the destination are reported.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn move_module_no_token_act_baselines_destination_and_absent_source() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_move_module_fixture(root)?;
    // This test checks the PR-16 baselines of a file move, not the enum-variant repath. The native
    // graph publishes no Bindings coverage for `EnumVariant` nodes, so a move of a module that holds
    // an enum refuses (`move_module_repaths_references_on_disk` keeps that case). Drop the enum.
    std::fs::write(
        root.join("src/foo/bar.rs"),
        "pub fn item() -> u32 {\n    1\n}\n",
    )?;
    std::fs::write(
        root.join("src/variant.rs"),
        "pub fn cv() -> u32 {\n    crate::foo::bar::item()\n}\n",
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let verb = EditVerb::MoveModule {
        module: q("acme::foo::bar"),
        destination_parent: q("acme::dest"),
    };

    match runtime.act_edit(root, &verb, None).await? {
        ActEdit::Applied { applied: true, .. } => {}
        other => panic!("the move_module act must apply, got {other:?}"),
    }
    let old = root.join("src/foo/bar.rs");
    let moved = root.join("src/dest/bar.rs");
    assert!(!old.exists(), "move_module removed the old source path");
    assert!(moved.exists(), "move_module wrote the destination path");
    assert!(
        !runtime.workspace_freshness(root).externally_dirty,
        "the act move is immediately clean"
    );

    std::fs::write(&moved, "pub fn item() -> u32 {\n    88\n}\n")?;
    let status = runtime.workspace_freshness(root);
    assert!(status.externally_dirty);
    assert_eq!(
        status.externally_dirty_files,
        vec!["src/dest/bar.rs".to_string()]
    );

    clear_default_snapshots(root)?;
    Ok(())
}

/// 4g-a (§3.5 check): `check` returns the gate verdict + a diff preview and writes NOTHING, mints no
/// token, marks no pending — the "would this be refused, and what would it touch?" probe.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn check_edit_returns_verdict_and_writes_nothing() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();
    let a_rs = root.join("src/a.rs");
    let pristine = std::fs::read_to_string(&a_rs)?;

    let verb = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    7\n}".to_string(),
    };
    // The read-only check session never rebuilds, and `force_build` above writes to the E2E
    // harness's shared static artifact root, which the runtime cannot see. Seed the runtime's own
    // graph store the way `check_edit_annotates_workspace_allowlisted_gate_reason` does: simulate
    // publishes the snapshot into the runtime's root and writes nothing or marks nothing pending.
    runtime.simulate_edit(root, &verb).await?;
    let checked = runtime.check_edit(root, &verb).await?;
    assert!(
        matches!(checked.gate, GateVerdict::Pass),
        "a safe body passes the dry gate, got {:?}",
        checked.gate
    );
    assert_eq!(
        checked.diff_summary.source_edit_count, 1,
        "modify_body projects exactly one body-block source edit"
    );
    assert!(
        checked
            .diff_summary
            .files_touched
            .iter()
            .any(|f| f.ends_with("a.rs")),
        "the diff preview names the touched file, got {:?}",
        checked.diff_summary.files_touched
    );
    assert!(!checked.diff_summary.introduces_unsafe);
    // check writes nothing + marks no pending.
    assert_eq!(
        std::fs::read_to_string(&a_rs)?,
        pristine,
        "check must not write to disk"
    );
    assert!(
        !runtime.edit_sessions().has_pending_edits(root),
        "check must not mark the workspace pending"
    );

    clear_default_snapshots(root)?;
    Ok(())
}

/// 4g-b (3.1-b carry-forward, §8.9): a SEQUENCE of two `modify_body` edits in ONE file lands the
/// correct final text via the per-file `OffsetMap` overlay. `beta` is resolved AFTER `alpha`'s edit,
/// so its CURRENT span is derived through `alpha`'s fold — the load-bearing frozen↔current bridge
/// across a two-edit sequence. Asserts byte-equal final source, one BodyOnly source edit per compute,
/// one rev bump per apply, and no external-drift on a re-read (the session re-baselined its own write).
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn two_body_edits_in_one_file_land_correct_final_text() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize(
        root,
        "body_pair",
        &[(
            "lib.rs",
            "pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { 2 }\n",
        )],
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;
    let lib_rs = root.join("src/lib.rs");
    let counter_before = session.rev().counter();

    // Edit 1: alpha's body `{ 1 }` -> `{ 10 }`.
    let edit_alpha = EditVerb::ModifyBody {
        target: q("body_pair::alpha"),
        replacement_body: "{ 10 }".to_string(),
    };
    let effects_a = compute_effects(&mut session, &edit_alpha)?;
    assert!(
        effects_a
            .edits()
            .iter()
            .all(|e| matches!(e.cascade(), CascadeKind::BodyOnly)),
        "modify_body is a BodyOnly cascade"
    );
    assert_eq!(
        source_edit_count(&effects_a),
        1,
        "modify_body projects exactly one body edit"
    );
    apply_effects(&mut session, &effects_a)?;

    // Edit 2: beta's body `{ 2 }` -> `{ 20 }`, resolved AFTER alpha's replacement grew the file — its
    // current span comes through alpha's `OffsetMap` fold (the two-edit bridge under test).
    let edit_beta = EditVerb::ModifyBody {
        target: q("body_pair::beta"),
        replacement_body: "{ 20 }".to_string(),
    };
    let effects_b = compute_effects(&mut session, &edit_beta)?;
    assert!(
        effects_b
            .edits()
            .iter()
            .all(|e| matches!(e.cascade(), CascadeKind::BodyOnly)),
        "modify_body is a BodyOnly cascade"
    );
    assert_eq!(source_edit_count(&effects_b), 1);
    apply_effects(&mut session, &effects_b)?;

    // The load-bearing check: beta landed at the correct CURRENT offset after alpha grew the file.
    assert_eq!(
        std::fs::read_to_string(&lib_rs)?,
        "pub fn alpha() -> u32 { 10 }\npub fn beta() -> u32 { 20 }\n",
        "both body edits land at correct offsets — byte-equal final source"
    );
    assert_eq!(
        session.rev().counter() - counter_before,
        2,
        "exactly one rev bump per apply"
    );
    // The session's own writes were re-baselined — re-reading must NOT raise external drift.
    session.current_text(Path::new("src/lib.rs"))?;

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// 4g-b (3.1-c carry-forward, §8.11): `modify_signature` rewrites the def signature at CURRENT coords
/// AND each live cross-file callsite's argument list. A param REORDER `f(a, b)` -> `f(b, a)` under the
/// `Rewrite` policy: the def params reorder, and the callsite `f(10, 20)` becomes `f(20, 10)` (new
/// order `[b, a]`), proving the frozen usage span translated to CURRENT (`Mapped`) and spliced.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn modify_signature_reorder_rewrites_def_and_callsite() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_sig_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let change = SignatureChange::new_parameter_change(
        q("sig_callsite::callee::f"),
        ParameterChange::Reorder {
            order: vec!["b".to_string(), "a".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let effects = compute_effects(&mut session, &EditVerb::ModifySignature { change })?;
    // Two source edits: the def signature (callee.rs) + the one callsite arg list (caller.rs).
    assert_eq!(
        source_edit_count(&effects),
        2,
        "def signature + one callsite"
    );
    apply_effects(&mut session, &effects)?;

    let callee = std::fs::read_to_string(root.join("src/callee.rs"))?;
    assert!(
        callee.contains("f(b: u32, a: u32)"),
        "def params reordered, got: {callee}"
    );
    let caller = std::fs::read_to_string(root.join("src/caller.rs"))?;
    assert!(
        caller.contains("(20, 10)"),
        "callsite args reordered to new param order, got: {caller}"
    );
    assert!(
        !caller.contains("(10, 20)"),
        "the old arg order must be gone, got: {caller}"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 7 (§1.1/§7-H): a callsite CLOBBERED by a prior in-session edit translates to `Overlapped`.
/// `modify_signature` REFUSES at compute — it does NOT re-discover the call syntactically, because
/// matching by name cannot re-establish the callsite's IDENTITY (only a graph refresh can). Set up: a
/// `modify_body` on the caller replaces its whole body (so the frozen `f(10, 20)` span is
/// `Overlapped`); the signature reorder then refuses rather than blind-splice into stale bytes.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn modify_signature_refuses_callsite_overlapped_by_prior_edit() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_sig_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    // Clobber the callsite: replace `calls_f`'s whole body (the `crate::callee::f(10, 20)` call lives
    // inside it), so the frozen callsite span now intersects an in-session edit.
    let body_edit = EditVerb::ModifyBody {
        target: q("sig_callsite::caller::calls_f"),
        replacement_body: "{ 0 }".to_string(),
    };
    let body_effects = compute_effects(&mut session, &body_edit)?;
    apply_effects(&mut session, &body_effects)?;

    let change = SignatureChange::new_parameter_change(
        q("sig_callsite::callee::f"),
        ParameterChange::Reorder {
            order: vec!["b".to_string(), "a".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let refused = compute_effects(&mut session, &EditVerb::ModifySignature { change }).expect_err(
        "a callsite clobbered by a prior in-session edit must refuse, not blind-splice",
    );
    match refused {
        EditError::UnsupportedOperation { verb, message } => {
            assert_eq!(verb, "modify_signature");
            assert!(
                message.contains("clobbered") && message.contains("refresh"),
                "names the clobber + refresh path, got: {message}"
            );
        }
        other => panic!("expected UnsupportedOperation (overlapped callsite), got {other:?}"),
    }

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 7 soundness (reviewer High): a clobbered callsite must NOT be re-resolved by NAME, because an
/// unrelated same-named call can be misidentified. The caller calls BOTH the target
/// `crate::callee::f(10, 20)` AND an unrelated `crate::other::f(7)` (different item, same final name).
/// A `modify_body` removes the target call but leaves `other::f(7)` in frozen-pre-image territory, so a
/// name+count re-resolver would have found exactly one surviving `f(...)` and rewritten it — the WRONG
/// call. `modify_signature` instead REFUSES (the target's usage is `Overlapped`), proving it never
/// misrewrites the unrelated `other::f`.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn modify_signature_refuses_overlapped_rather_than_misrewrite_same_named() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize(
        root,
        "sig_misident",
        &[
            (
                "lib.rs",
                "pub mod callee;\npub mod other;\npub mod caller;\n",
            ),
            ("callee.rs", "pub fn f(a: u32, b: u32) -> u32 {\n    b\n}\n"),
            ("other.rs", "pub fn f(x: u32) -> u32 {\n    x\n}\n"),
            (
                "caller.rs",
                "pub fn calls_f() -> u32 {\n    crate::other::f(7);\n    crate::callee::f(10, 20)\n}\n",
            ),
        ],
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    // Remove the TARGET call but keep the unrelated same-named `other::f(7)` (it survives untouched).
    let body_edit = EditVerb::ModifyBody {
        target: q("sig_misident::caller::calls_f"),
        replacement_body: "{\n    crate::other::f(7);\n    0\n}".to_string(),
    };
    let body_effects = compute_effects(&mut session, &body_edit)?;
    apply_effects(&mut session, &body_effects)?;

    let change = SignatureChange::new_parameter_change(
        q("sig_misident::callee::f"),
        ParameterChange::Reorder {
            order: vec!["b".to_string(), "a".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let refused = compute_effects(&mut session, &EditVerb::ModifySignature { change }).expect_err(
        "a clobbered target must refuse, never misrewrite an unrelated same-named call",
    );
    match refused {
        EditError::UnsupportedOperation { verb, .. } => assert_eq!(verb, "modify_signature"),
        other => panic!("expected UnsupportedOperation (clobbered target), got {other:?}"),
    }
    // The unrelated `other::f(7)` was never touched (compute refused; nothing applied).
    let caller = std::fs::read_to_string(root.join("src/caller.rs"))?;
    assert!(
        caller.contains("crate::other::f(7)"),
        "unrelated same-named call must be untouched, got: {caller}"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 7 recordability preflight (simulate==act): a nested callsite rewrite whose arg-list edit
/// ENCLOSES an earlier in-session edit cannot fold into the A′ `OffsetMap`. `calls_f` calls
/// `f(g(1, 2), 3)`; reordering `g` first rewrites `g(1, 2)` -> `g(2, 1)` (inside `f`'s args, recorded
/// cleanly), then reordering `f` would rewrite `f`'s whole arg list, ENCLOSING `g`'s recorded edit.
/// The compute-time preflight catches it (no compute-success / apply-failure split).
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn modify_signature_refuses_nested_callsite_enclosing_prior_edit() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize(
        root,
        "sig_nested",
        &[
            ("lib.rs", "pub mod callee;\npub mod caller;\n"),
            (
                "callee.rs",
                "pub fn f(a: u32, b: u32) -> u32 {\n    b\n}\npub fn g(c: u32, d: u32) -> u32 {\n    d\n}\n",
            ),
            (
                "caller.rs",
                "pub fn calls_f() -> u32 {\n    crate::callee::f(crate::callee::g(1, 2), 3)\n}\n",
            ),
        ],
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    // Reorder `g` first: its callsite `g(1, 2)` -> `g(2, 1)` records cleanly (Mapped).
    let g_change = SignatureChange::new_parameter_change(
        q("sig_nested::callee::g"),
        ParameterChange::Reorder {
            order: vec!["d".to_string(), "c".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let g_effects = compute_effects(
        &mut session,
        &EditVerb::ModifySignature { change: g_change },
    )?;
    apply_effects(&mut session, &g_effects)?;

    // Reorder `f`: its arg list `(crate::callee::g(2, 1), 3)` ENCLOSES `g`'s recorded edit, so the
    // callsite edit has no clean frozen pre-image — REFUSE at compute.
    let f_change = SignatureChange::new_parameter_change(
        q("sig_nested::callee::f"),
        ParameterChange::Reorder {
            order: vec!["b".to_string(), "a".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let refused = compute_effects(
        &mut session,
        &EditVerb::ModifySignature { change: f_change },
    )
    .expect_err("a callsite edit enclosing a prior in-session edit must refuse at compute");
    match refused {
        EditError::UnsupportedOperation { verb, message } => {
            assert_eq!(verb, "modify_signature");
            assert!(
                message.contains("no frozen pre-image"),
                "names the recordability ceiling, got: {message}"
            );
        }
        other => panic!("expected UnsupportedOperation (enclosing edit), got {other:?}"),
    }

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 7 preflight on the NO-USAGES fast path (simulate==act): a repeated `modify_signature` on an
/// UNREFERENCED function re-edits the SAME signature byte range, which `record_edit` rejects at apply.
/// The compute-time preflight now covers this path too (not only the callsite path), so the second
/// edit REFUSES at compute rather than computing OK and failing at apply.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn modify_signature_no_usages_refuses_repeated_edit_of_same_signature() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize(
        root,
        "sig_lonely",
        &[
            ("lib.rs", "pub mod m;\n"),
            ("m.rs", "pub fn lonely(a: u32, b: u32) -> u32 {\n    b\n}\n"),
        ],
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    // `lonely` has no callers, so both ops take the no-usages path (def-signature edit only).
    let first = SignatureChange::new_parameter_change(
        q("sig_lonely::m::lonely"),
        ParameterChange::Reorder {
            order: vec!["b".to_string(), "a".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let e1 = compute_effects(&mut session, &EditVerb::ModifySignature { change: first })?;
    assert_eq!(
        source_edit_count(&e1),
        1,
        "no-usages: a single def-signature edit"
    );
    apply_effects(&mut session, &e1)?;

    // The second reorder targets the SAME (now already-edited) signature range — unrecordable.
    let second = SignatureChange::new_parameter_change(
        q("sig_lonely::m::lonely"),
        ParameterChange::Reorder {
            order: vec!["a".to_string(), "b".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let refused = compute_effects(&mut session, &EditVerb::ModifySignature { change: second })
        .expect_err("re-editing an already-edited signature range must refuse at compute");
    match refused {
        EditError::UnsupportedOperation { verb, message } => {
            assert_eq!(verb, "modify_signature");
            assert!(
                message.contains("no frozen pre-image"),
                "names the recordability ceiling, got: {message}"
            );
        }
        other => panic!("expected UnsupportedOperation (repeated no-usages edit), got {other:?}"),
    }

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// 4g-b refusal (§8.13): a replacement signature whose fn NAME differs from the target's is a rename,
/// not a signature change — splicing it over the def while only arg-rewriting callsites would leave
/// callers calling a now-nonexistent name. `modify_signature` REFUSES up front, directing to `rename`.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn modify_signature_refuses_a_rename() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_sig_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    // The typed signature-edit vocabulary cannot express a fn rename at all (typed parameter and
    // generic changes preserve the fn name by construction), so a rename attempt via
    // `modify_signature` is only expressible as a raw `replacement_signature` — and raw shapes are
    // withdrawn (GN-I26/GN-I63): the attempt refuses up front, directing the caller to the closed
    // typed APIs instead of splicing a renamed def over callers of a now-nonexistent name.
    let change = SignatureChange::new(
        q("sig_callsite::callee::f"),
        "fn g(a: u32, b: u32) -> u32",
        SignatureCallsitePolicy::Rewrite,
    );
    let callee_rs = root.join("src/callee.rs");
    let pristine = std::fs::read_to_string(&callee_rs)?;
    let refused = compute_effects(&mut session, &EditVerb::ModifySignature { change })
        .expect_err("a rename attempt via modify_signature must refuse");
    match refused {
        EditError::UnsupportedOperation { verb, message } => {
            assert_eq!(verb, "modify_signature");
            assert!(
                message.contains("new_parameter_change") && message.contains("new_generic_change"),
                "refusal must direct callers to the closed typed APIs: {message}"
            );
        }
        other => panic!("expected UnsupportedOperation (rename via signature), got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&callee_rs)?,
        pristine,
        "a refused rename attempt must not write to disk"
    );

    // CONTROL — the direction the refusal points to actually works: the `rename` verb renames the
    // def and every reference.
    let renamed = compute_effects(
        &mut session,
        &EditVerb::Rename {
            target: q("sig_callsite::callee::f"),
            new_name: "g".to_string(),
        },
    )?;
    let applied = apply_effects(&mut session, &renamed)?;
    assert!(applied.applied());
    let callee = std::fs::read_to_string(&callee_rs)?;
    assert!(
        callee.contains("fn g("),
        "the rename verb renames the def, got: {callee}"
    );
    let caller = std::fs::read_to_string(root.join("src/caller.rs"))?;
    assert!(
        caller.contains("::g(10, 20)"),
        "the rename verb rewrites the callsite, got: {caller}"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// 4g-b refusal (§8.13): when the target symbol is used as a VALUE (not called) — here returned as a
/// `fn` pointer — that reference is NOT a direct callsite, so `locate_call_arg_list` refuses and
/// `modify_signature` REFUSES (`UnsupportedOperation`) rather than mis-rewriting a non-call as a call.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn modify_signature_refuses_higher_order_value_use() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_higher_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let change = SignatureChange::new_parameter_change(
        q("sig_higher::callee::f"),
        ParameterChange::Reorder {
            order: vec!["b".to_string(), "a".to_string()],
        },
        SignatureCallsitePolicy::Rewrite,
        CallsiteFill::Todo,
    );
    let refused = compute_effects(&mut session, &EditVerb::ModifySignature { change })
        .expect_err("a higher-order value use is not a callsite — must refuse, not mis-rewrite");
    match refused {
        EditError::UnsupportedOperation { verb, .. } => assert_eq!(verb, "modify_signature"),
        EditError::UnsupportedOperationForOperand { verb, .. } => {
            assert_eq!(verb, "modify_signature")
        }
        other => panic!("expected UnsupportedOperation (higher-order use), got {other:?}"),
    }

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// 4g-d (§3.5 race ii): `clear_runtime` during a live session SERIALIZES on the workspace exclusive
/// lock — it cannot evict a snapshot/session out from under an in-flight edit — and, once it runs,
/// EVICTS the warm `EditSession` + clears the pending flag. Observed via the deferred-act token path:
/// a token minted against the warm session is REFUSED "session gone" after the clear (the coordinator
/// finds no warm handle and refuses WITHOUT reopening), the direct user-visible consequence.
// The `SERIAL` guard spans the whole async body to serialize RA builds with the sibling `#[ignore]`
// tests; run with `--test-threads=1`, so holding the std mutex across `.await` cannot deadlock.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn clear_runtime_serializes_under_lock_while_stateless_token_survives() -> anyhow::Result<()>
{
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();

    let warm = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    2\n}".to_string(),
    };
    let applied = runtime.act_edit(root, &warm, None).await?;
    assert!(matches!(applied, ActEdit::Applied { applied: true, .. }));

    // Mint a stateless content-addressed token (no warm session held).
    let deferred = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    3\n}".to_string(),
    };
    let sim = runtime.simulate_edit(root, &deferred).await?;
    runtime.edit_sessions().mark_pending(root);
    assert!(runtime.edit_sessions().has_pending_edits(root));

    let guard = runtime.workspace_locks().lock_exclusive(root).await?;
    let clear_runtime = runtime.clone();
    let clear_root = root.to_path_buf();
    let clear_task = tokio::spawn(async move {
        clear_runtime
            .clear(RuntimeClearRequest {
                scope: RuntimeClearScope::All,
                workspace: Some(clear_root),
            })
            .await
    });

    runtime.workspace_locks().await_contention(1).await;
    assert!(
        !clear_task.is_finished(),
        "clear_runtime must block on the held workspace lock (serialization)"
    );

    drop(guard);
    let report = clear_task.await.expect("clear task panicked")?;

    assert_eq!(
        report.edit_sessions_cleared, 1,
        "clear_runtime clears the pending workspace state"
    );
    assert!(
        !runtime.edit_sessions().has_pending_edits(root),
        "clear_runtime drops the pending-edits flag"
    );

    // Because PlanToken is stateless and content-addressed, clearing runtime state does not
    // invalidate an unchanged deferred plan on disk.
    let acted = runtime.act_edit(root, &deferred, Some(sim.token)).await?;
    assert!(
        matches!(acted, ActEdit::Applied { applied: true, .. }),
        "stateless PlanToken must apply cleanly after runtime clear on unchanged files, got: {acted:?}"
    );

    clear_default_snapshots(root)?;
    Ok(())
}

/// Stateless read freshness reports `PendingOrInterrupted` whenever an applied edit has not yet
/// republished `CURRENT`, and returns to `Fresh` once republished.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
async fn read_freshness_marks_pending_or_interrupted_until_republish() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;

    let runtime = test_runtime();

    assert_eq!(runtime.read_freshness(root), ReadFreshness::Fresh);

    let local = EditVerb::ModifyBody {
        target: q("rmc_refresh_fixture::a::item"),
        replacement_body: "{\n    2\n}".to_string(),
    };
    apply_in_fresh_session_without_republish(&runtime, root, &local).await?;
    assert_eq!(
        runtime.read_freshness(root),
        ReadFreshness::PendingOrInterrupted,
        "an unrefreshed edit marks reads pending_or_interrupted"
    );

    force_build(root)?;
    let guard = runtime.workspace_locks().lock_exclusive(root).await?;
    runtime.notify_snapshot_republished(&guard)?;
    drop(guard);
    assert_eq!(runtime.read_freshness(root), ReadFreshness::Fresh);

    clear_default_snapshots(root)?;
    Ok(())
}

async fn apply_in_fresh_session_without_republish(
    runtime: &RuntimeState,
    root: &Path,
    verb: &EditVerb,
) -> anyhow::Result<()> {
    let guard = runtime.workspace_locks().lock_exclusive(root).await?;
    let mut session = open_session(root)?;
    let effects = compute_effects(&mut session, verb)?;
    assert!(apply_effects(&mut session, &effects)?.applied());
    drop(session);
    runtime.edit_sessions().mark_pending(root);
    drop(guard);
    Ok(())
}

/// MF-04: source-equivalent test/example contexts contain generated macro output.
/// Native rename must refuse the whole shared-source edit instead of returning a
/// partial plan that ignores one compilation context.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn rename_refuses_macro_contaminated_source_equivalent_contexts() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_rename_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let foo_rs = root.join("src/foo.rs");
    let consumer_rs = root.join("src/consumer.rs");
    let api_rs = root.join("src/api.rs");
    let alias_consumer_rs = root.join("src/alias_consumer.rs");
    let glob_consumer_rs = root.join("src/glob_consumer.rs");
    let workspace_test_rs = root.join("tests/rename_usage.rs");
    let example_rs = root.join("examples/rename_usage.rs");

    // --- Cheap refusals over the SAME pristine snapshot (compute-only, nothing written). The target
    //     must still resolve for both, so they run BEFORE the positive apply renames it away. ---
    let no_op = compute_effects(
        &mut session,
        &EditVerb::Rename {
            target: q("acme::foo::target"),
            new_name: "target".into(),
        },
    )
    .expect_err("renaming to the current name is a no-op");
    assert!(
        matches!(no_op, EditError::InvalidRequest { .. }),
        "a no-op rename is refused as InvalidRequest, got {no_op:?}"
    );
    let bad_ident = compute_effects(
        &mut session,
        &EditVerb::Rename {
            target: q("acme::foo::target"),
            new_name: "1bad".into(),
        },
    )
    .expect_err("an invalid identifier is rejected");
    assert!(
        matches!(bad_ident, EditError::InvalidRequest { .. }),
        "an invalid-identifier rename is refused as InvalidRequest, got {bad_ident:?}"
    );
    // Neither refusal touched disk — the target def is still pristine.
    assert!(
        std::fs::read_to_string(&foo_rs)?.contains("fn target"),
        "a refused compute must not write"
    );

    let before = [
        &foo_rs,
        &consumer_rs,
        &api_rs,
        &alias_consumer_rs,
        &glob_consumer_rs,
        &workspace_test_rs,
        &example_rs,
    ]
    .into_iter()
    .map(|path| std::fs::read_to_string(path).map(|source| (path.clone(), source)))
    .collect::<std::io::Result<Vec<_>>>()?;
    let verb = EditVerb::Rename {
        target: q("acme::foo::target"),
        new_name: "renamed".into(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("macro-contaminated source-equivalent contexts must defer rename");
    // The purpose is a whole-edit refusal, not one message. Several checks refuse this shared
    // source (the Bindings or Declarations coverage of a rewritten module, or the module's
    // compilation contexts), and the first one to fire has changed between runs.
    assert!(
        matches!(
            error,
            EditError::UnsupportedOperation { .. } | EditError::IncompleteCoverage { .. }
        ),
        "expected a refusal of the whole shared-source edit, got {error:#}",
    );
    for (path, original) in before {
        assert_eq!(std::fs::read_to_string(path)?, original);
    }

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// MF-04 native positive: a lib-only, macro-free workspace has complete bindings.
/// Rename rewrites the definition, normal re-export, direct importer, alias source,
/// and glob-confirmed call without another engine.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn rename_rewrites_macro_free_complete_namespace_on_disk() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_macro_free_rename_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;
    let effects = compute_effects(
        &mut session,
        &EditVerb::Rename {
            target: q("native_rename::foo::target"),
            new_name: "renamed".into(),
        },
    )?;
    assert_eq!(effects.class(), EditClass::Structural);
    assert!(!effects.invalidated_nodes().is_empty());
    assert!(apply_effects(&mut session, &effects)?.applied());

    let foo = std::fs::read_to_string(root.join("src/foo.rs"))?;
    let api = std::fs::read_to_string(root.join("src/api.rs"))?;
    let consumer = std::fs::read_to_string(root.join("src/consumer.rs"))?;
    let alias = std::fs::read_to_string(root.join("src/alias_consumer.rs"))?;
    let glob = std::fs::read_to_string(root.join("src/glob_consumer.rs"))?;
    assert!(foo.contains("fn renamed") && !foo.contains("fn target"));
    assert!(api.contains("pub use crate::foo::renamed;"));
    assert!(consumer.contains("use crate::api::renamed;") && consumer.contains("renamed()"));
    assert!(
        alias.contains("use crate::foo::renamed as call_target;")
            && alias.contains("call_target()")
    );
    assert!(
        glob.contains("use crate::foo::*;")
            && glob.contains("renamed()")
            && !glob.contains("target()")
    );
    assert!(session.needs_refresh());

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// RW-01: each deferred rename class refuses with a stable typed error and leaves
/// every workspace source file byte-identical. No rust-analyzer path.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn rename_refuses_deferred_classes_without_source_writes() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    for case in deferred_rename_cases() {
        let workspace = tempfile::tempdir()?;
        let root = workspace.path();
        materialize_lib_only_sources(root, case.package, case.lib_rs)?;
        if let Some(build_rs) = case.build_rs {
            std::fs::write(root.join("build.rs"), build_rs)?;
        }
        clear_default_snapshots(root)?;
        force_build(root)?;
        let mut session = open_session(root)?;

        let lib_rs = root.join("src/lib.rs");
        let before = std::fs::read(&lib_rs)?;
        let error = compute_effects(
            &mut session,
            &EditVerb::Rename {
                target: q(case.target),
                new_name: "renamed".into(),
            },
        )
        .expect_err(&format!(
            "{}: deferred rename must refuse, not produce a plan",
            case.label
        ));
        assert!(
            matches!(error, EditError::UnsupportedOperation { .. }),
            "{}: expected UnsupportedOperation, got {error:#}",
            case.label,
        );
        let message = error.to_string();
        let normalized = message.to_ascii_lowercase();
        assert!(
            case.reason_substrings
                .iter()
                .any(|needle| normalized.contains(&needle.to_ascii_lowercase())),
            "{}: expected one of {:?}, got {message:#}",
            case.label,
            case.reason_substrings,
        );
        assert_eq!(
            std::fs::read(&lib_rs)?,
            before,
            "{}: refused rename must not write source",
            case.label,
        );
        assert!(
            !session.needs_refresh(),
            "{}: refused projection must not dirty the session",
            case.label,
        );

        drop(session);
        clear_default_snapshots(root)?;
    }
    Ok(())
}

/// Binding-provenance safety boundary — an importer module with no span-backed item child has no
/// persisted physical `use` anchor. The module-file convention can locate a likely file, but cannot
/// prove that the same bytes resolve to the same target in every Cargo context or `#[path]` owner.
/// Rename therefore fails closed before producing effects and leaves both definition and importer
/// unchanged.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn rename_refuses_item_less_importer_without_binding_provenance() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_item_less_importer_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let model_rs = root.join("src/model.rs");
    let glue_rs = root.join("src/glue.rs");

    // Precondition: the importer module is genuinely ITEM-LESS — only a `mod` decl + a `use` of the
    // target, NO `fn`/`struct` to give it a span-backed item child (the shape that pre-fix refused).
    let glue_before = std::fs::read_to_string(&glue_rs)?;
    assert!(
        glue_before.contains("use crate::model::thing;"),
        "precondition: the glue module imports the target, got: {glue_before}"
    );
    assert!(
        !glue_before.contains("fn ") && !glue_before.contains("struct "),
        "precondition: the importer module is item-less (no fn/struct to anchor it), got: {glue_before}"
    );

    let model_before = std::fs::read_to_string(&model_rs)?;
    // Rename the free function `acme::model::thing` → `renamed`. Its only importer is item-less, so
    // the graph cannot prove the physical binding identity across every possible owner/context.
    let verb = EditVerb::Rename {
        target: q("acme::model::thing"),
        new_name: "renamed".into(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("item-less importers must fail closed without physical binding provenance");
    assert!(
        error.to_string().contains("itemless")
            || error.to_string().contains("span-backed item child"),
        "{error:#}",
    );
    assert_eq!(
        std::fs::read_to_string(&model_rs)?,
        model_before,
        "the definition must remain unchanged after refusal",
    );
    assert_eq!(
        std::fs::read_to_string(&glue_rs)?,
        glue_before,
        "the item-less importer must remain unchanged after refusal",
    );
    assert!(
        !session.needs_refresh(),
        "a refused projection must not dirty the session"
    );

    // The store refuses to clear a snapshot database still open in this process; release the
    // session (and its redb handle) before teardown, matching the file's other tests.
    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 4 (§3.3-a / delete) — the rewriter-driven `delete` proof. Delete a FREE `fn gone` that is
/// `use`-imported by a consumer which does NOT call it, and prove BOTH on-disk effects land with NO
/// live semantic host (the default RA-free path): `foo.rs` no longer declares `gone`
/// AND the consumer's `use crate::foo::gone;` import line is removed (the shared `plan_reference_change`
/// rewriter, not the old bespoke parser). `compute_effects` classifies the edit `Structural` and
/// stamps the removed node into `invalidated_nodes`; `apply_effects` writes the two-file diff; the
/// Structural edit dirties the warm session (`needs_refresh`).
///
/// A cheap up-front refusal shares the SAME built snapshot (no extra RA build): deleting a CALLED leaf
/// (`used`, invoked by `consumer::c`) returns `UnsupportedOperation` (a live non-import usage) from
/// `compute_effects` BEFORE any write — and runs FIRST, since the positive apply removes `gone`. Using
/// a sibling called leaf (rather than calling `gone` itself, which would block the positive delete)
/// proves the same live-usage refusal path on one build.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn delete_removes_leaf_and_cleans_imports_on_disk() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_delete_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let foo_rs = root.join("src/foo.rs");
    let consumer_rs = root.join("src/consumer.rs");

    // --- REFUSAL (cheap, compute-only over the pristine snapshot, nothing written): deleting a leaf
    //     with a LIVE non-import usage (`used`, called by `consumer::c`) is refused. Runs first. ---
    let refused = compute_effects(
        &mut session,
        &EditVerb::Delete {
            target: q("acme::foo::used"),
            cascade: CascadePolicy::Conservative,
        },
    )
    .expect_err("deleting a leaf with a live usage must refuse");
    match refused {
        EditError::UnsupportedOperation { verb, message } => {
            assert_eq!(verb, "delete");
            assert!(
                message.contains("live usage"),
                "the refusal names the live usage, got: {message}"
            );
        }
        other => panic!("expected UnsupportedOperation (live usage), got {other:?}"),
    }
    // Neither refusal touched disk — both files are still pristine.
    assert!(
        std::fs::read_to_string(&foo_rs)?.contains("fn used"),
        "a refused compute must not write"
    );
    assert!(
        std::fs::read_to_string(&consumer_rs)?.contains("use crate::foo::gone;"),
        "a refused compute must not write"
    );

    // --- POSITIVE: delete `gone` (imported by `consumer` but NEVER called → no live usages). ---
    let verb = EditVerb::Delete {
        target: q("acme::foo::gone"),
        cascade: CascadePolicy::Conservative,
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a delete removes a node → Structural"
    );
    assert!(
        !effects.invalidated_nodes().is_empty(),
        "a Structural delete stamps the removed node into invalidated_nodes"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the delete applies");

    // The deleted leaf's def is gone from foo.rs (the sibling `used` is untouched).
    let foo = std::fs::read_to_string(&foo_rs)?;
    assert!(
        !foo.contains("fn gone"),
        "the deleted leaf's def is gone, got: {foo}"
    );
    assert!(
        foo.contains("fn used"),
        "the sibling leaf is untouched, got: {foo}"
    );

    // The importer `use` line is cleaned up by the rewriter-driven import cleanup.
    let consumer = std::fs::read_to_string(&consumer_rs)?;
    assert!(
        !consumer.contains("use crate::foo::gone;"),
        "the `use crate::foo::gone;` import is removed, got: {consumer}"
    );
    assert!(
        consumer.contains("crate::foo::used()"),
        "the unrelated call is untouched, got: {consumer}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural delete marks the session dirty (needs_refresh)"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 5 (§3.2-d) — the rewriter-driven REFERENCED-`move_item` proof. Move a free `fn thing` from
/// module `foo` into module `dest` and prove the def RELOCATION plus every reference REPATH land ON
/// DISK with NO live semantic host (the default RA-free path): the def leaves
/// `foo.rs` and appears in `dest.rs`; the importer's `use crate::foo::thing;` becomes
/// `use crate::dest::thing;`; the QUALIFIED inline `crate::foo::thing()` becomes `crate::dest::thing()`;
/// and — the move-specific distinction — the UNQUALIFIED imported call `thing()` is UNCHANGED (its
/// import repath covers it; the inline pass skips a bare reference). A move is NAME-STABLE, so there
/// is no re-export refusal (unlike `delete`/`rename`). `compute_effects` classifies the edit
/// `Structural` and stamps the moved node into `invalidated_nodes`; `apply_effects` writes the
/// multi-file diff; the Structural edit dirties the warm session (`needs_refresh`).
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn move_item_repaths_references_on_disk() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_move_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let foo_rs = root.join("src/foo.rs");
    let dest_rs = root.join("src/dest.rs");
    let consumer_rs = root.join("src/consumer.rs");
    let qual_rs = root.join("src/qual.rs");

    // Move `acme::foo::thing` into the existing module `acme::dest`.
    let verb = EditVerb::Move {
        target: q("acme::foo::thing"),
        destination_module: q("acme::dest"),
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a move relocates a node → Structural"
    );
    assert!(
        !effects.invalidated_nodes().is_empty(),
        "a Structural move stamps the moved node into invalidated_nodes"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the move applies");

    // The def left foo.rs and landed in dest.rs (alongside the untouched dest anchor).
    let foo = std::fs::read_to_string(&foo_rs)?;
    assert!(
        !foo.contains("fn thing"),
        "the moved def is gone from foo.rs, got: {foo}"
    );
    let dest = std::fs::read_to_string(&dest_rs)?;
    assert!(
        dest.contains("fn thing"),
        "the moved def landed in dest.rs, got: {dest}"
    );
    assert!(
        dest.contains("fn dest_anchor"),
        "the dest anchor item is untouched, got: {dest}"
    );

    // The importer `use` is repathed foo → dest; the bare imported call is UNCHANGED.
    let consumer = std::fs::read_to_string(&consumer_rs)?;
    assert!(
        consumer.contains("use crate::dest::thing;"),
        "the importer `use` is repathed to the new module, got: {consumer}"
    );
    assert!(
        !consumer.contains("use crate::foo::thing;"),
        "the old import path is gone, got: {consumer}"
    );
    assert!(
        consumer.contains("thing()"),
        "the UNQUALIFIED imported call is unchanged (its import repath covers it), got: {consumer}"
    );

    // The QUALIFIED inline reference is repathed foo → dest.
    let qual = std::fs::read_to_string(&qual_rs)?;
    assert!(
        qual.contains("crate::dest::thing()"),
        "the qualified inline ref is repathed to the new module, got: {qual}"
    );
    assert!(
        !qual.contains("crate::foo::thing()"),
        "the old qualified inline path is gone, got: {qual}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural move marks the session dirty (needs_refresh)"
    );

    // The store refuses to clear a snapshot database still open in this process; release the
    // session (and its redb handle) before teardown, matching the file's other tests.
    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 6 (§3.2-e) — the rewriter-driven REFERENCED-`move_module` proof. Move a FILE-BACKED LEAF
/// module `acme::foo::bar` (in `src/foo/bar.rs`) under `acme::dest` and prove the module file MOVES
/// plus every reference REPATHs land ON DISK with NO live semantic host (the default
/// RA-free path): `src/foo/bar.rs` → `src/dest/bar.rs`; `pub mod bar;` leaves `foo.rs` and appears in
/// `dest.rs` WITH ITS `pub` VISIBILITY PRESERVED (a demotion to private would dangle every repathed
/// cross-module consumer); the module-importer's `use crate::foo::bar;` becomes `use crate::dest::bar;`;
/// the item-importer's `use crate::foo::bar::item;` becomes `use crate::dest::bar::item;` while its
/// UNQUALIFIED `item()` call is UNCHANGED (its import repath covers it; the inline pass skips a bare
/// ref); the qualified inline `crate::foo::bar::item()` becomes `crate::dest::bar::item()`; and
/// qualified references to the descendant enum variants `Choice::{Left,Right}` repath too (variants
/// are children of the enum item, not direct module children). A move is NAME-STABLE, so there is no
/// re-export refusal (like `move_item`, unlike `delete`/`rename`).
/// `compute_effects` classifies the edit `Structural` and stamps the moved module into
/// `invalidated_nodes`; `apply_effects` writes the multi-file diff + the file move; the Structural edit
/// dirties the warm session (`needs_refresh`).
///
/// NOTE on the module-importer's `bar::item()`: the frontend records the usage at the `item` leaf, so
/// the shared rewriter expands the qualifier and repaths it to `crate::dest::bar::item()` (still
/// correct — the `use crate::dest::bar;` then becomes a redundant import Rust accepts as a lint). The
/// assertions therefore pin the robust facts (the module import is repathed; NO `crate::foo` survives)
/// rather than the exact call form.
///
/// KNOWN FAILURE (2026-10-12): the native graph publishes no Bindings coverage for `EnumVariant`
/// nodes, so the importer check refuses the move of a module that holds `Choice`.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn move_module_repaths_references_on_disk() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_move_module_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let foo_rs = root.join("src/foo.rs");
    let dest_rs = root.join("src/dest.rs");
    let consumer_rs = root.join("src/consumer.rs");
    let item_importer_rs = root.join("src/item_importer.rs");
    let qual_rs = root.join("src/qual.rs");
    let variant_rs = root.join("src/variant.rs");

    // Move the file-backed LEAF module `acme::foo::bar` under the existing parent `acme::dest`.
    let verb = EditVerb::MoveModule {
        module: q("acme::foo::bar"),
        destination_parent: q("acme::dest"),
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a move_module relocates a node → Structural"
    );
    assert!(
        effects.invalidated_nodes().len() >= 5,
        "a Structural move_module invalidates the module plus its direct/deeper semantic descendants, \
         got {} nodes",
        effects.invalidated_nodes().len()
    );
    assert!(
        effects
            .edits()
            .iter()
            .any(|edit| edit.has_file_operations()),
        "move_module carries a FileOp::Move"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the move_module applies");

    // The module file moved: old path gone, new path present.
    assert!(
        !root.join("src/foo/bar.rs").exists(),
        "the module file left its old path"
    );
    assert!(
        root.join("src/dest/bar.rs").exists(),
        "the module file landed at its new path"
    );

    // The `mod bar;` decl is removed from the OLD parent (foo.rs) and added to the DEST (dest.rs) WITH
    // ITS VISIBILITY PRESERVED — `pub mod bar;`, NOT a bare private `mod bar;`. A demotion to private
    // would make every repathed `crate::dest::bar(::item)` consumer fail to compile (`bar` no longer
    // visible outside `dest`); the text-only assertions below would still pass, so this pins the
    // step-6 visibility-preservation soundness fix.
    let foo = std::fs::read_to_string(&foo_rs)?;
    assert!(
        !foo.contains("mod bar;"),
        "the old `mod bar;` decl is gone from foo.rs, got: {foo}"
    );
    let dest = std::fs::read_to_string(&dest_rs)?;
    assert!(
        dest.contains("pub mod bar;"),
        "the dest gained `pub mod bar;` (visibility PRESERVED across the move, not demoted to private), \
         got: {dest}"
    );

    // The module-import is repathed foo → dest; no reference to the OLD module path survives.
    let consumer = std::fs::read_to_string(&consumer_rs)?;
    assert!(
        consumer.contains("use crate::dest::bar;"),
        "the module import is repathed to the new parent, got: {consumer}"
    );
    assert!(
        !consumer.contains("crate::foo"),
        "no reference to the old module path survives in the module-importer, got: {consumer}"
    );

    // The item-import is repathed foo → dest; the UNQUALIFIED imported call is unchanged.
    let item_importer = std::fs::read_to_string(&item_importer_rs)?;
    assert!(
        item_importer.contains("use crate::dest::bar::item;"),
        "the item import is repathed to the new path, got: {item_importer}"
    );
    assert!(
        !item_importer.contains("crate::foo"),
        "the old item-import path is gone, got: {item_importer}"
    );
    assert!(
        item_importer.contains("item()"),
        "the UNQUALIFIED imported call is unchanged (its import repath covers it), got: {item_importer}"
    );

    // The QUALIFIED inline reference is repathed foo → dest.
    let qual = std::fs::read_to_string(&qual_rs)?;
    assert!(
        qual.contains("crate::dest::bar::item()"),
        "the qualified inline ref is repathed to the new path, got: {qual}"
    );
    assert!(
        !qual.contains("crate::foo"),
        "the old qualified inline path is gone, got: {qual}"
    );

    // Descendant semantic leaves move too. `Choice::{Left,Right}` are EnumVariant nodes parented by
    // the direct `Choice` item, so a direct-module-child-only scan would leave these old paths behind.
    let variant = std::fs::read_to_string(&variant_rs)?;
    assert!(
        variant.contains("crate::dest::bar::Choice::Left")
            && variant.contains("crate::dest::bar::Choice::Right"),
        "qualified enum-variant refs are repathed with the leaf module, got: {variant}"
    );
    assert!(
        !variant.contains("crate::foo"),
        "no old module path survives in descendant enum-variant refs, got: {variant}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural move_module marks the session dirty (needs_refresh)"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// Step 6 NON-LEAF half (§3.2-e / `compute_non_leaf_move`) — the rewriter-driven WHOLE-SUBTREE
/// `move_module` proof. Move a NON-LEAF module `acme::foo::bar` (`src/foo/bar.rs` declaring
/// `pub mod sub;` + defining `pub fn top()`, plus the submodule `src/foo/bar/sub.rs` defining
/// `pub fn deep()`) under `acme::dest` and prove the WHOLE `bar/` subtree relocates with NO
/// live semantic host (the default RA-free path):
///   - `src/foo/bar.rs` → `src/dest/bar.rs` AND `src/foo/bar/sub.rs` → `src/dest/bar/sub.rs` (the
///     directory relocation: N file moves, not one) with contents preserved;
///   - `pub mod bar;` leaves `foo.rs` and appears in `dest.rs` WITH ITS `pub` VISIBILITY preserved;
///   - the `top` item-importer's `use crate::foo::bar::top;` → `use crate::dest::bar::top;`;
///   - the `deep` item-importer's `use crate::foo::bar::sub::deep;` → `use crate::dest::bar::sub::deep;`
///     (a DEEP, two-levels-down subtree reference) while its UNQUALIFIED `deep()` call is unchanged;
///   - the qualified inline `crate::foo::bar::sub::deep()` → `crate::dest::bar::sub::deep()`.
/// `compute_effects` classifies the edit `Structural`, stamps the subtree nodes into
/// `invalidated_nodes`, and carries multiple `FileOp::Move`s; `apply_effects` writes the multi-file
/// diff + the directory move; the Structural edit dirties the warm session (`needs_refresh`). The
/// internal `mod sub;` decl inside `bar.rs` is layout-stable (it resolves to `dest/bar/sub.rs` after
/// the move) and is NOT edited. The emptied `src/foo/bar/` directory is left on disk (harmless).
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn move_module_relocates_non_leaf_subtree_on_disk() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_move_module_nonleaf_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let foo_rs = root.join("src/foo.rs");
    let dest_rs = root.join("src/dest.rs");
    let top_importer_rs = root.join("src/top_importer.rs");
    let deep_importer_rs = root.join("src/deep_importer.rs");
    let qual_rs = root.join("src/qual.rs");

    // Move the NON-LEAF module `acme::foo::bar` (file + its `bar/` submodule subtree) under `acme::dest`.
    let verb = EditVerb::MoveModule {
        module: q("acme::foo::bar"),
        destination_parent: q("acme::dest"),
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a non-leaf move_module relocates nodes → Structural"
    );
    assert!(
        !effects.invalidated_nodes().is_empty(),
        "a Structural non-leaf move_module stamps the subtree nodes into invalidated_nodes"
    );
    // The directory relocation emits MORE than one FileOp::Move (the module file + each submodule file).
    let move_ops: usize = effects
        .edits()
        .iter()
        .map(|edit| edit.file_moves().count())
        .sum();
    assert!(
        move_ops >= 2,
        "a non-leaf move_module emits one FileOp::Move per subtree file (module + submodule), got {move_ops}"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the non-leaf move_module applies");

    // The module file moved: old path gone, new path present (contents preserved).
    assert!(
        !root.join("src/foo/bar.rs").exists(),
        "the module file left its old path"
    );
    assert!(
        root.join("src/dest/bar.rs").exists(),
        "the module file landed at its new path"
    );
    let moved_bar = std::fs::read_to_string(root.join("src/dest/bar.rs"))?;
    assert!(
        moved_bar.contains("pub fn top"),
        "the moved module body is preserved, got: {moved_bar}"
    );
    assert!(
        moved_bar.contains("pub mod sub;"),
        "the internal `mod sub;` decl is layout-stable and preserved, got: {moved_bar}"
    );

    // The SUBMODULE file moved with the directory: old path gone, new path present (contents preserved).
    assert!(
        !root.join("src/foo/bar/sub.rs").exists(),
        "the submodule file left its old subtree directory"
    );
    assert!(
        root.join("src/dest/bar/sub.rs").exists(),
        "the submodule file landed under the new subtree directory"
    );
    let moved_sub = std::fs::read_to_string(root.join("src/dest/bar/sub.rs"))?;
    assert!(
        moved_sub.contains("pub fn deep"),
        "the moved submodule body is preserved, got: {moved_sub}"
    );
    // The submodule file's NON-EMPTY inline `mod inner {…}` survives intact — `bar::sub` and
    // `bar::sub::inner` both anchored to this one file, so the move-dedup collapsed the duplicate
    // `FileOp::Move` (an undeduped duplicate would have made `Journal::validate` refuse the apply).
    assert!(
        moved_sub.contains("pub mod inner") && moved_sub.contains("pub fn x"),
        "the submodule's inline `mod inner` relocated WITH its file (dedup let the apply succeed), got: {moved_sub}"
    );

    // The `mod bar;` decl is removed from the OLD parent (foo.rs) and added to the DEST (dest.rs) WITH
    // ITS VISIBILITY PRESERVED — `pub mod bar;`, NOT a demoted private `mod bar;`.
    let foo = std::fs::read_to_string(&foo_rs)?;
    assert!(
        !foo.contains("mod bar;"),
        "the old `mod bar;` decl is gone from foo.rs, got: {foo}"
    );
    let dest = std::fs::read_to_string(&dest_rs)?;
    assert!(
        dest.contains("pub mod bar;"),
        "the dest gained `pub mod bar;` (visibility preserved), got: {dest}"
    );

    // The `top` item-import is repathed foo → dest; the unqualified call is unchanged.
    let top_importer = std::fs::read_to_string(&top_importer_rs)?;
    assert!(
        top_importer.contains("use crate::dest::bar::top;"),
        "the `top` item import is repathed to the new path, got: {top_importer}"
    );
    assert!(
        !top_importer.contains("crate::foo"),
        "no old path survives in the top importer, got: {top_importer}"
    );
    assert!(
        top_importer.contains("top()"),
        "the unqualified `top()` call is unchanged, got: {top_importer}"
    );

    // The DEEP (two-levels-down) `sub::deep` item-import is repathed foo → dest; the call is unchanged.
    let deep_importer = std::fs::read_to_string(&deep_importer_rs)?;
    assert!(
        deep_importer.contains("use crate::dest::bar::sub::deep;"),
        "the deep `sub::deep` item import is repathed to the new path, got: {deep_importer}"
    );
    assert!(
        !deep_importer.contains("crate::foo"),
        "no old path survives in the deep importer, got: {deep_importer}"
    );
    assert!(
        deep_importer.contains("deep()"),
        "the unqualified `deep()` call is unchanged, got: {deep_importer}"
    );

    // The qualified inline reference into the subtree is repathed foo → dest.
    let qual = std::fs::read_to_string(&qual_rs)?;
    assert!(
        qual.contains("crate::dest::bar::sub::deep()"),
        "the qualified inline ref is repathed to the new path, got: {qual}"
    );
    assert!(
        !qual.contains("crate::foo"),
        "the old qualified inline path is gone, got: {qual}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural non-leaf move_module marks the session dirty (needs_refresh)"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// §3.2 (structural verb #1) `split_module` flagship — the rewriter-driven `split_module` proof. Extract
/// the free item `pulled` out of the file-backed module `acme::foo::bar` (in `src/foo/bar.rs`) into a
/// NEW file-backed SIBLING `acme::foo::baz` and prove the new module is materialized + every reference
/// REPATHs land ON DISK with NO live semantic host (the default RA-free path):
/// `src/foo/baz.rs` is CREATED holding `pub fn pulled`; `pulled` LEAVES `src/foo/bar.rs` while its
/// sibling `stays` REMAINS; `pub mod baz;` is added to `src/foo.rs` right after `pub mod bar;` WITH `bar`'s
/// `pub` VISIBILITY INHERITED (a private `mod baz;` would dangle the repathed `crate::foo::baz::pulled`
/// consumers); the item-importer's `use crate::foo::bar::pulled;` becomes `use crate::foo::baz::pulled;`
/// while its UNQUALIFIED `pulled()` call is unchanged; and the qualified inline `crate::foo::bar::pulled()`
/// becomes `crate::foo::baz::pulled()`. A split is NAME-STABLE, so each moved item keeps its name (only
/// its module path changes `bar` → `baz`). `compute_effects` classifies the edit `Structural` and stamps
/// the moved item into `invalidated_nodes`; `apply_effects` writes the multi-file diff + the file create;
/// the Structural edit dirties the warm session (`needs_refresh`).
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn split_module_extracts_items_into_new_sibling_on_disk() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_split_module_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let foo_rs = root.join("src/foo.rs");
    let bar_rs = root.join("src/foo/bar.rs");
    let baz_rs = root.join("src/foo/baz.rs");
    let consumer_rs = root.join("src/consumer.rs");
    let qual_rs = root.join("src/qual.rs");

    // Extract `pulled` out of `acme::foo::bar` into a NEW sibling module `baz` (a child of `acme::foo`).
    let verb = EditVerb::SplitModule {
        module: q("acme::foo::bar"),
        new_module: "baz".to_string(),
        items: vec!["pulled".to_string()],
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a split_module relocates items → Structural"
    );
    assert!(
        !effects.invalidated_nodes().is_empty(),
        "a Structural split_module stamps the moved item(s) into invalidated_nodes"
    );
    assert!(
        effects
            .edits()
            .iter()
            .any(|edit| edit.file_creates().count() > 0),
        "split_module carries a FileOp::Create for the new sibling module file"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the split_module applies");

    // The new sibling module file was CREATED on disk holding the extracted item.
    assert!(
        baz_rs.exists(),
        "the new sibling module file `src/foo/baz.rs` was created"
    );
    let baz = std::fs::read_to_string(&baz_rs)?;
    assert!(
        baz.contains("pub fn pulled"),
        "the extracted item lives in the new module, got: {baz}"
    );

    // The extracted item LEFT `bar`; the sibling `stays` REMAINS in `bar`.
    let bar = std::fs::read_to_string(&bar_rs)?;
    assert!(
        !bar.contains("pub fn pulled"),
        "the extracted item left bar.rs, got: {bar}"
    );
    assert!(
        bar.contains("pub fn stays"),
        "the non-extracted sibling remains in bar.rs, got: {bar}"
    );

    // `pub mod baz;` was added to the parent (foo.rs) WITH `bar`'s `pub` visibility INHERITED, and the
    // existing `pub mod bar;` is untouched. A demotion to private `mod baz;` would dangle every repathed
    // `crate::foo::baz::pulled` consumer; the text-only assertions below would still pass, so this pins
    // the visibility-inheritance soundness fix.
    let foo = std::fs::read_to_string(&foo_rs)?;
    assert!(
        foo.contains("pub mod baz;"),
        "the parent gained `pub mod baz;` (visibility INHERITED from `bar`, not demoted), got: {foo}"
    );
    assert!(
        foo.contains("pub mod bar;"),
        "the original `pub mod bar;` is untouched, got: {foo}"
    );

    // The item-import is repathed bar → baz; no reference to the OLD module path survives; the
    // UNQUALIFIED imported call is unchanged (its import repath covers it).
    let consumer = std::fs::read_to_string(&consumer_rs)?;
    assert!(
        consumer.contains("use crate::foo::baz::pulled;"),
        "the item import is repathed to the new sibling, got: {consumer}"
    );
    assert!(
        !consumer.contains("crate::foo::bar"),
        "no reference to the old module path survives in the importer, got: {consumer}"
    );
    assert!(
        consumer.contains("pulled()"),
        "the UNQUALIFIED imported call is unchanged, got: {consumer}"
    );

    // The QUALIFIED inline reference is repathed bar → baz.
    let qual = std::fs::read_to_string(&qual_rs)?;
    assert!(
        qual.contains("crate::foo::baz::pulled()"),
        "the qualified inline ref is repathed to the new sibling, got: {qual}"
    );
    assert!(
        !qual.contains("crate::foo::bar"),
        "the old qualified inline path is gone, got: {qual}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural split_module marks the session dirty (needs_refresh)"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// §3.2 (structural verb #2) `merge_modules` flagship — the rewriter-driven `merge_modules` proof and the
/// INVERSE of `split_module`. Merge the LEAF file-backed module `acme::foo::gone` (in `src/foo/gone.rs`,
/// defining `pub fn pulled`) into its EXISTING sibling `acme::foo::kept` (`src/foo/kept.rs`) and prove the
/// dissolve lands ON DISK with NO live semantic host (the default RA-free path):
/// `src/foo/gone.rs` is DELETED; `pub fn pulled` is appended into `src/foo/kept.rs` (which keeps its own
/// `dest_anchor`); `pub mod gone;` is removed from `src/foo.rs` while `pub mod kept;` is untouched; the
/// item-importer's `use crate::foo::gone::pulled;` becomes `use crate::foo::kept::pulled;` (its
/// UNQUALIFIED `pulled()` call unchanged); the qualified inline `crate::foo::gone::pulled()` becomes
/// `crate::foo::kept::pulled()`; and the MODULE-importer's `use crate::foo::gone;` is REDIRECTED to
/// `use crate::foo::kept;` while its inline `gone::pulled()` is repathed to the crate-qualified
/// `crate::foo::kept::pulled()`. `compute_effects` classifies the edit `Structural` and stamps the
/// dissolved module + the moved item into `invalidated_nodes`; `apply_effects` writes the multi-file diff
/// + the file DELETE; the Structural edit dirties the warm session (`needs_refresh`).
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn merge_modules_merges_leaf_into_sibling_on_disk() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_merge_modules_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let foo_rs = root.join("src/foo.rs");
    let kept_rs = root.join("src/foo/kept.rs");
    let consumer_rs = root.join("src/consumer.rs");
    let qual_rs = root.join("src/qual.rs");
    let mod_importer_rs = root.join("src/mod_importer.rs");

    // Merge the LEAF module `acme::foo::gone` into its existing sibling `acme::foo::kept`.
    let verb = EditVerb::MergeModules {
        source: q("acme::foo::gone"),
        destination: q("acme::foo::kept"),
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a merge_modules dissolves a module + relocates items → Structural"
    );
    assert!(
        !effects.invalidated_nodes().is_empty(),
        "a Structural merge_modules stamps the dissolved module + moved item(s) into invalidated_nodes"
    );
    assert!(
        effects
            .edits()
            .iter()
            .any(|edit| edit.file_deletes().count() > 0),
        "merge_modules carries a FileOp::Delete for the dissolved source module file"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the merge_modules applies");

    // The source module file was DELETED on disk.
    assert!(
        !root.join("src/foo/gone.rs").exists(),
        "the dissolved source module file `src/foo/gone.rs` was deleted"
    );

    // The merged item now lives in the destination, alongside the destination's own item.
    let kept = std::fs::read_to_string(&kept_rs)?;
    assert!(
        kept.contains("pub fn pulled"),
        "the merged item lives in the destination, got: {kept}"
    );
    assert!(
        kept.contains("pub fn dest_anchor"),
        "the destination's own item remains, got: {kept}"
    );

    // `pub mod gone;` was removed from the parent (foo.rs); `pub mod kept;` is untouched.
    let foo = std::fs::read_to_string(&foo_rs)?;
    assert!(
        !foo.contains("mod gone"),
        "the `mod gone;` decl is gone from foo.rs, got: {foo}"
    );
    assert!(
        foo.contains("pub mod kept;"),
        "the destination `pub mod kept;` is untouched, got: {foo}"
    );

    // The item-import is repathed gone → kept; no reference to the OLD module path survives; the
    // UNQUALIFIED imported call is unchanged.
    let consumer = std::fs::read_to_string(&consumer_rs)?;
    assert!(
        consumer.contains("use crate::foo::kept::pulled;"),
        "the item import is repathed to the destination, got: {consumer}"
    );
    assert!(
        !consumer.contains("crate::foo::gone"),
        "no reference to the old module path survives in the item-importer, got: {consumer}"
    );
    assert!(
        consumer.contains("pulled()"),
        "the UNQUALIFIED imported call is unchanged, got: {consumer}"
    );

    // The QUALIFIED inline reference is repathed gone → kept.
    let qual = std::fs::read_to_string(&qual_rs)?;
    assert!(
        qual.contains("crate::foo::kept::pulled()"),
        "the qualified inline ref is repathed to the destination, got: {qual}"
    );
    assert!(
        !qual.contains("crate::foo::gone"),
        "the old qualified inline path is gone, got: {qual}"
    );

    // The MODULE import is REDIRECTED gone → kept; its inline `gone::pulled()` is repathed to the
    // crate-qualified destination path. No reference to the old module path survives.
    let mod_importer = std::fs::read_to_string(&mod_importer_rs)?;
    assert!(
        mod_importer.contains("use crate::foo::kept;"),
        "the module import is redirected to the destination, got: {mod_importer}"
    );
    assert!(
        mod_importer.contains("crate::foo::kept::pulled()"),
        "the module-qualified inline `gone::pulled()` is repathed to the destination, got: {mod_importer}"
    );
    assert!(
        !mod_importer.contains("foo::gone"),
        "no reference to the old module path survives in the module-importer, got: {mod_importer}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural merge_modules marks the session dirty (needs_refresh)"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// §3.7-c `lift_to_crate` (CORE) — the rewriter + manifest-helper + file-op proof. Promote the LEAF,
/// FILE-BACKED, self-contained module `origin::outer::widgets` (`crates/origin/src/outer/widgets.rs`,
/// defining `pub fn seed() -> u32 { 42 }`) into a NEW workspace-member crate `k` and prove, with NO
/// live semantic host (the default RA-free path), that the whole promotion lands ON
/// DISK in ONE atomic apply:
///   - `crates/k/Cargo.toml` is CREATED (naming the crate `k`, from the manifest helper) and
///     `crates/k/src/lib.rs` is CREATED holding `widgets`'s items verbatim (`pub fn seed`);
///   - `crates/origin/src/outer/widgets.rs` is DELETED (its items now live in `k`);
///   - the ROOT `Cargo.toml` gains the `crates/k` member; the ORIGIN `Cargo.toml` gains the
///     `k = { path = "../k" }` path-dependency;
///   - `mod widgets;` is removed from `crates/origin/src/outer.rs`;
///   - the ORIGIN-internal consumer (`crates/origin/src/outer/inhouse.rs`) is REPATHED
///     `crate::outer::widgets::seed()` → `k::seed()` (so it resolves against the new crate dependency).
/// `compute_effects` classifies the edit `Structural`, stamps `widgets` + `seed` into
/// `invalidated_nodes`, and carries file operations (two creates + a delete); `apply_effects` commits
/// the multi-file diff + the file ops; the Structural edit dirties the warm session (`needs_refresh`).
///
/// A CROSS-CRATE consumer is REFUSED, not exercised here (only the origin crate gains the `k`
/// dependency, so a consumer in another crate repathed to `k::seed` would not compile) — the soundness
/// wall the CORE deliberately declines rather than mis-rewrite. The fixture therefore keeps `widgets`'s
/// only consumer inside the origin crate.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_promotes_leaf_module_into_new_crate() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let verb = EditVerb::LiftToCrate {
        module: q("origin::outer::widgets"),
        crate_name: "k".to_string(),
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a lift_to_crate relocates nodes into a new crate → Structural"
    );
    assert!(
        !effects.invalidated_nodes().is_empty(),
        "a Structural lift_to_crate stamps the module + its items into invalidated_nodes"
    );
    assert!(
        effects
            .edits()
            .iter()
            .any(|edit| edit.has_file_operations()),
        "lift_to_crate carries file operations (create k's manifest + lib.rs, delete M's file)"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the lift_to_crate applies");

    // The new crate is CREATED: a `Cargo.toml` naming `k` + a `src/lib.rs` holding M's items.
    assert!(
        root.join("crates/k/Cargo.toml").exists(),
        "k's Cargo.toml was created"
    );
    let k_manifest = std::fs::read_to_string(root.join("crates/k/Cargo.toml"))?;
    assert!(
        k_manifest.contains("name = \"k\""),
        "k's manifest names the crate, got: {k_manifest}"
    );
    assert!(
        root.join("crates/k/src/lib.rs").exists(),
        "k's lib.rs was created"
    );
    let k_lib = std::fs::read_to_string(root.join("crates/k/src/lib.rs"))?;
    assert!(
        k_lib.contains("pub fn seed"),
        "k's lib.rs holds M's items, got: {k_lib}"
    );

    // M's old file is DELETED (its items moved to k).
    assert!(
        !root.join("crates/origin/src/outer/widgets.rs").exists(),
        "M's old file was removed"
    );

    // The ROOT manifest gains the member; the ORIGIN manifest gains the path-dependency.
    let root_manifest = std::fs::read_to_string(root.join("Cargo.toml"))?;
    assert!(
        root_manifest.contains("crates/k"),
        "the root manifest gained the `crates/k` member, got: {root_manifest}"
    );
    let origin_manifest = std::fs::read_to_string(root.join("crates/origin/Cargo.toml"))?;
    assert!(
        origin_manifest.contains("[dependencies]") && origin_manifest.contains("../k"),
        "the origin manifest gained the `k = {{ path = \"../k\" }}` dependency, got: {origin_manifest}"
    );

    // `mod widgets;` is removed from `outer.rs` (M's parent file).
    let outer = std::fs::read_to_string(root.join("crates/origin/src/outer.rs"))?;
    assert!(
        !outer.contains("mod widgets;"),
        "the `mod widgets;` decl was removed from M's parent file, got: {outer}"
    );

    // The origin-internal consumer is repathed to the new crate.
    let inhouse = std::fs::read_to_string(root.join("crates/origin/src/outer/inhouse.rs"))?;
    assert!(
        inhouse.contains("k::seed"),
        "the origin-internal consumer is repathed to `k::seed`, got: {inhouse}"
    );
    assert!(
        !inhouse.contains("crate::outer::widgets"),
        "no reference to the old `crate::outer::widgets` path survives, got: {inhouse}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural lift_to_crate marks the session dirty (needs_refresh)"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_refuses_consumer_root_shadow_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    std::fs::write(
        root.join("crates/origin/src/outer/inhouse.rs"),
        "pub mod k {\n    pub fn unrelated() -> u32 { 0 }\n}\n\n\
         pub fn use_seed() -> u32 {\n    crate::outer::widgets::seed()\n}\n",
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let watched = [
        "Cargo.toml",
        "crates/origin/Cargo.toml",
        "crates/origin/src/outer.rs",
        "crates/origin/src/outer/widgets.rs",
        "crates/origin/src/outer/inhouse.rs",
    ];
    let before = watched
        .iter()
        .map(|path| Ok((path, std::fs::read(root.join(path))?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let verb = EditVerb::LiftToCrate {
        module: q("origin::outer::widgets"),
        crate_name: "k".to_string(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("a consumer-local module must not capture the new external-crate root");
    assert!(
        matches!(error, EditError::InvalidRequest { .. }),
        "the shadow must fail as a clean request refusal: {error:#}",
    );
    assert!(
        error.to_string().contains("binding named `k`")
            || error.to_string().contains("declaration named `k`"),
        "the refusal must identify the consumer namespace collision: {error:#}",
    );
    for (path, expected) in before {
        assert_eq!(
            std::fs::read(root.join(path))?,
            expected,
            "refused lift mutated {path}",
        );
    }
    assert!(
        !root.join("crates/k").exists(),
        "refused lift must not create the destination crate",
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

fn assert_lift_refusal_is_zero_mutation(
    root: &Path,
    crate_name: &str,
    expected_message: &str,
    extra_watched: &[&str],
) -> anyhow::Result<()> {
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;
    let mut watched = vec![
        "Cargo.toml",
        "crates/origin/Cargo.toml",
        "crates/origin/src/outer.rs",
        "crates/origin/src/outer/widgets.rs",
        "crates/origin/src/outer/inhouse.rs",
    ];
    watched.extend_from_slice(extra_watched);
    let before = watched
        .iter()
        .map(|path| Ok((*path, std::fs::read(root.join(path))?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let verb = EditVerb::LiftToCrate {
        module: q("origin::outer::widgets"),
        crate_name: crate_name.to_string(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("the lift naming preflight must refuse before effects are assembled");
    assert!(
        error.to_string().contains(expected_message),
        "unexpected lift refusal: {error:#}",
    );
    for (path, expected) in before {
        assert_eq!(
            std::fs::read(root.join(path))?,
            expected,
            "refused lift mutated {path}",
        );
    }
    assert!(
        !root.join("crates").join(crate_name).exists(),
        "refused lift created its destination package",
    );
    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_refuses_origin_root_alias_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    std::fs::write(
        root.join("crates/origin/src/lib.rs"),
        "extern crate core as k;\n\npub mod outer;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
    )?;
    assert_lift_refusal_is_zero_mutation(root, "k", "`k`", &["crates/origin/src/lib.rs"])
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_refuses_origin_ancestor_alias_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    std::fs::write(
        root.join("crates/origin/src/outer.rs"),
        "extern crate core as k;\n\npub mod widgets;\npub mod inhouse;\n\npub fn outer_anchor() -> u32 {\n    0\n}\n",
    )?;
    assert_lift_refusal_is_zero_mutation(root, "k", "`k`", &[])
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_refuses_function_generic_root_shadow_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    std::fs::write(
        root.join("crates/origin/src/outer/inhouse.rs"),
        "pub fn use_seed<k>() -> u32 {\n    crate::outer::widgets::seed()\n}\n",
    )?;
    assert_lift_refusal_is_zero_mutation(root, "k", "function generic", &[])
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_refuses_origin_crate_alias_in_lifted_source_without_mutation() -> anyhow::Result<()>
{
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    std::fs::write(
        root.join("crates/origin/src/outer/widgets.rs"),
        "use crate as origin;\n\npub fn seed() -> u32 {\n    origin::root_anchor()\n}\n",
    )?;
    assert_lift_refusal_is_zero_mutation(root, "k", "aliases the origin crate root", &[])
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_scans_implicit_path_member_package_names() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    std::fs::write(
        root.join("crates/origin/Cargo.toml"),
        "[package]\nname = \"origin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"src/lib.rs\"\n\n\
         [dependencies]\nhidden = { package = \"k\", path = \"../hidden\" }\n",
    )?;
    std::fs::create_dir_all(root.join("crates/hidden/src"))?;
    std::fs::write(
        root.join("crates/hidden/Cargo.toml"),
        "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\nname = \"different\"\npath = \"src/lib.rs\"\n",
    )?;
    std::fs::write(
        root.join("crates/hidden/src/lib.rs"),
        "pub fn hidden() {}\n",
    )?;
    assert_lift_refusal_is_zero_mutation(
        root,
        "k",
        "workspace package `k`",
        &["crates/hidden/Cargo.toml", "crates/hidden/src/lib.rs"],
    )
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lift_to_crate_scans_all_origin_dependency_alias_tables() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lift_to_crate_fixture(root)?;
    std::fs::write(
        root.join("crates/origin/Cargo.toml"),
        "[package]\nname = \"origin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"src/lib.rs\"\n\n\
         [dev-dependencies]\nshadow_crate = { package = \"hidden-dep\", path = \"../hidden\" }\n",
    )?;
    std::fs::create_dir_all(root.join("crates/hidden/src"))?;
    std::fs::write(
        root.join("crates/hidden/Cargo.toml"),
        "[package]\nname = \"hidden-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"src/lib.rs\"\n",
    )?;
    std::fs::write(
        root.join("crates/hidden/src/lib.rs"),
        "pub fn hidden() {}\n",
    )?;
    // The native graph records the dev-dependency alias as the extern-prelude binding
    // `shadow_crate` (kind `ExternCrateImport`) in origin's test compilation, so the semantic
    // namespace check refuses the colliding lib name before the manifest scan. The manifest scan
    // of `[dev-dependencies]` is unit-tested in `rmc-edit-lift-targets`
    // (`all_origin_dependency_tables_refuse_normalized_alias_collisions`).
    assert_lift_refusal_is_zero_mutation(
        root,
        "shadow-crate",
        "already contains a binding named `shadow_crate`",
        &["crates/hidden/Cargo.toml", "crates/hidden/src/lib.rs"],
    )
}

/// §3.7-d `lower_to_module` (CORE) — the INVERSE of `lift_to_crate`: the rewriter + manifest-helper +
/// move/delete file-op proof. DEMOTE the SINGLE-consumer, DEPENDENCY-FREE, single-`lib.rs` member crate
/// `k` (`crates/k/src/lib.rs`, defining `pub fn seed() -> u32 { 42 }`) into a NEW file-backed module
/// `lowered` under its consumer crate `consumer`'s file-backed module `shell`, and prove, with NO
/// live semantic host (the default RA-free path), that the whole demotion lands ON DISK
/// in ONE atomic apply:
///   - `crates/consumer/src/shell/lowered.rs` is CREATED (the MOVE destination) holding `k`'s lib
///     content verbatim (`pub fn seed`); `crates/k/src/lib.rs` (the MOVE source) and
///     `crates/k/Cargo.toml` (DELETED) are gone;
///   - the ROOT `Cargo.toml` loses the `crates/k` member; the CONSUMER `Cargo.toml` loses the `k`
///     dependency;
///   - `pub(crate) mod lowered;` is added to `crates/consumer/src/shell.rs` (the destination parent file);
///   - the consumer reference `k::seed()` in `crates/consumer/src/client.rs` is REPATHED to
///     `…shell::lowered::seed()` (so it resolves against the new in-crate module, not the gone dependency).
/// `compute_effects` classifies the edit `Structural`, stamps `k`'s crate + root module + `seed` into
/// `invalidated_nodes`, and carries file operations (a move + a delete); `apply_effects` commits the
/// multi-file diff + the file ops; the Structural edit dirties the warm session (`needs_refresh`).
///
/// A SECOND consumer crate is REFUSED, not exercised here (a reference in another crate would strand once
/// `k` leaves the workspace) — the soundness wall the CORE declines rather than orphan. The fixture
/// therefore keeps `k`'s only consumer inside `consumer`.
///
/// KNOWN FAILURE (2026-10-12): the native graph publishes no Bindings coverage for `Crate` nodes, so
/// `lower_to_module: crate/root importers of k` refuses on every fixture.
#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lower_to_module_demotes_single_consumer_crate_into_a_module() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lower_to_module_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;
    let k_context_ids = {
        let txn = session.snapshot().read_txn()?;
        let mut ids = Vec::new();
        for row in txn.nodes()? {
            let (_, node) = row?;
            if node.qualified_name == "k"
                && matches!(
                    node.kind,
                    rmc_graph_model::NodeKind::Crate | rmc_graph_model::NodeKind::Module
                )
            {
                ids.push(node.id);
            }
        }
        ids
    };
    assert!(
        k_context_ids.len() >= 4,
        "the fixture must expose distinct lib/test crate+root graph identities, got {k_context_ids:?}",
    );

    let verb = EditVerb::LowerToModule {
        crate_name: "k".to_string(),
        destination_parent: q("consumer::shell"),
        module_name: "lowered".to_string(),
    };
    let effects = compute_effects(&mut session, &verb)?;
    assert_eq!(
        effects.class(),
        EditClass::Structural,
        "a lower_to_module dissolves a crate into a module → Structural"
    );
    assert!(
        !effects.invalidated_nodes().is_empty(),
        "a Structural lower_to_module stamps k's crate + module + items into invalidated_nodes"
    );
    assert!(
        k_context_ids
            .iter()
            .all(|node_id| effects.invalidated_nodes().contains(node_id)),
        "every accepted lib/unit-test crate and root identity must be invalidated; expected \
         {k_context_ids:?}, got {:?}",
        effects.invalidated_nodes(),
    );
    assert!(
        effects
            .edits()
            .iter()
            .any(|edit| edit.has_file_operations()),
        "lower_to_module carries file operations (move k's lib.rs, delete k's Cargo.toml)"
    );

    let applied = apply_effects(&mut session, &effects)?;
    assert!(applied.applied(), "the lower_to_module applies");

    // The lowered module file is CREATED (the MOVE destination) holding k's items verbatim.
    assert!(
        root.join("crates/consumer/src/shell/lowered.rs").exists(),
        "k's lib.rs was moved to the lowered module file"
    );
    let lowered = std::fs::read_to_string(root.join("crates/consumer/src/shell/lowered.rs"))?;
    assert!(
        lowered.contains("pub fn seed"),
        "the lowered module holds k's items, got: {lowered}"
    );

    // k's old crate files are GONE (lib.rs moved away, Cargo.toml deleted).
    assert!(
        !root.join("crates/k/src/lib.rs").exists(),
        "k's lib.rs was moved away"
    );
    assert!(
        !root.join("crates/k/Cargo.toml").exists(),
        "k's Cargo.toml was deleted"
    );

    // The ROOT manifest loses the member; the CONSUMER manifest loses the dependency.
    let root_manifest = std::fs::read_to_string(root.join("Cargo.toml"))?;
    assert!(
        !root_manifest.contains("crates/k"),
        "the root manifest lost the `crates/k` member, got: {root_manifest}"
    );
    let consumer_manifest = std::fs::read_to_string(root.join("crates/consumer/Cargo.toml"))?;
    assert!(
        !consumer_manifest.contains("../k"),
        "the consumer manifest lost the `k = {{ path = \"../k\" }}` dependency, got: {consumer_manifest}"
    );

    // `pub(crate) mod lowered;` is added to the destination parent file.
    let shell = std::fs::read_to_string(root.join("crates/consumer/src/shell.rs"))?;
    assert!(
        shell.contains("mod lowered;"),
        "the `mod lowered;` decl was added to the destination parent file, got: {shell}"
    );

    // The consumer reference is repathed to the new in-crate module.
    let client = std::fs::read_to_string(root.join("crates/consumer/src/client.rs"))?;
    assert!(
        client.contains("lowered::seed"),
        "the consumer reference is repathed into the lowered module, got: {client}"
    );
    assert!(
        !client.contains("k::seed"),
        "no reference to the old crate path `k::seed` survives, got: {client}"
    );

    // The Structural edit dirtied the warm session → it owes a C rebuild before the next op.
    assert!(
        session.needs_refresh(),
        "a Structural lower_to_module marks the session dirty (needs_refresh)"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// A package may expose a library and a binary with the same Cargo target name. Both graph Crate
/// nodes then have qualified name `k`, but the binary's `src/main.rs` is not the library root being
/// demoted. `lower_to_module` must inspect every same-name compilation and refuse before producing
/// effects instead of selecting whichever row happens to be visited last.
#[test]
#[ignore = "builds a native multi-target graph snapshot; run this test explicitly and serially"]
fn lower_to_module_refuses_same_named_lib_and_bin_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lower_to_module_same_named_bin_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let watched = [
        "Cargo.toml",
        "crates/k/Cargo.toml",
        "crates/k/src/lib.rs",
        "crates/k/src/main.rs",
        "crates/consumer/Cargo.toml",
        "crates/consumer/src/shell.rs",
        "crates/consumer/src/client.rs",
    ]
    .into_iter()
    .map(|relative| Ok((relative, std::fs::read(root.join(relative))?)))
    .collect::<anyhow::Result<Vec<_>>>()?;

    let verb = EditVerb::LowerToModule {
        crate_name: "k".to_string(),
        destination_parent: q("consumer::shell"),
        module_name: "lowered".to_string(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("a same-name lib/bin Cargo target set must be refused before effects");
    match error {
        EditError::UnsupportedOperationForOperand {
            operand, message, ..
        } => {
            assert_eq!(operand, rmc_edit_driver::EditErrorOperand::Target);
            assert!(
                message.contains("Cargo `bin` target"),
                "unexpected refusal: {message}"
            );
        }
        other => panic!("expected a source-target ambiguity refusal, got {other:?}"),
    }
    for (relative, before) in watched {
        assert_eq!(
            std::fs::read(root.join(relative))?,
            before,
            "`{relative}` changed despite projection-time refusal",
        );
    }
    assert!(
        !root.join("crates/consumer/src/shell/lowered.rs").exists(),
        "no lowered module file may be created on refusal",
    );
    assert!(
        !session.needs_refresh(),
        "a refused projection must not dirty the session"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// A differently named binary is not discoverable by resolving the library crate's qualified name,
/// but Cargo still owns that target and `lower_to_module` would delete its manifest. The CURRENT
/// manifest/filesystem gate must find the conventional `src/bin/tool.rs` root and refuse before any
/// effects are produced.
#[test]
#[ignore = "builds a native multi-target graph snapshot; run this test explicitly and serially"]
fn lower_to_module_refuses_differently_named_auto_bin_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lower_to_module_differently_named_bin_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let watched = [
        "Cargo.toml",
        "crates/k/Cargo.toml",
        "crates/k/src/lib.rs",
        "crates/k/src/bin/tool.rs",
        "crates/consumer/Cargo.toml",
        "crates/consumer/src/shell.rs",
        "crates/consumer/src/client.rs",
    ]
    .into_iter()
    .map(|relative| Ok((relative, std::fs::read(root.join(relative))?)))
    .collect::<anyhow::Result<Vec<_>>>()?;

    let verb = EditVerb::LowerToModule {
        crate_name: "k".to_string(),
        destination_parent: q("consumer::shell"),
        module_name: "lowered".to_string(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("a differently named auto-discovered bin must be refused before effects");
    match error {
        EditError::UnsupportedOperationForOperand {
            operand, message, ..
        } => {
            assert_eq!(operand, rmc_edit_driver::EditErrorOperand::Target);
            assert!(
                message.contains("Cargo `bin` target"),
                "unexpected refusal: {message}"
            );
            assert!(
                message.contains("src/bin/tool.rs"),
                "unexpected refusal: {message}"
            );
        }
        other => panic!("expected an auto-bin target refusal, got {other:?}"),
    }
    for (relative, before) in watched {
        assert_eq!(
            std::fs::read(root.join(relative))?,
            before,
            "`{relative}` changed despite projection-time refusal",
        );
    }
    assert!(
        !root.join("crates/consumer/src/shell/lowered.rs").exists(),
        "no lowered module file may be created on refusal",
    );
    assert!(
        !session.needs_refresh(),
        "a refused projection must not dirty the session"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

/// An explicit test target may use an arbitrary name and non-conventional root, so neither qualified
/// lookup nor conventional-directory scanning is sufficient. The projection must fail closed, with the
/// same zero-mutation guarantee. The native graph models the explicit `[[test]]` target as a third
/// compilation context that consumes `k`, so the semantic context-closure check refuses first: the
/// destination exists in 2 contexts (consumer lib and unit test), the relocated declarations have 3
/// consumers. The ordinary fixture passes that check (it has 2 consumers). The manifest-table refusal
/// is unit-tested in `rmc-edit-lower-environment`
/// (`cargo_target_policy_refuses_every_explicit_non_library_target`).
#[test]
#[ignore = "builds a native multi-target graph snapshot; run this test explicitly and serially"]
fn lower_to_module_refuses_explicit_test_target_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    materialize_lower_to_module_explicit_test_fixture(root)?;
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;

    let watched = [
        "Cargo.toml",
        "crates/k/Cargo.toml",
        "crates/k/src/lib.rs",
        "crates/k/quality/integration.rs",
        "crates/consumer/Cargo.toml",
        "crates/consumer/src/shell.rs",
        "crates/consumer/src/client.rs",
    ]
    .into_iter()
    .map(|relative| Ok((relative, std::fs::read(root.join(relative))?)))
    .collect::<anyhow::Result<Vec<_>>>()?;

    let verb = EditVerb::LowerToModule {
        crate_name: "k".to_string(),
        destination_parent: q("consumer::shell"),
        module_name: "lowered".to_string(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("an explicit integration-test target must be refused before effects");
    match error {
        EditError::UnsupportedOperation { verb, message } => {
            assert_eq!(verb, "lower_to_module");
            assert!(
                message.contains("absent from one or more compilation contexts that consume"),
                "unexpected refusal: {message}"
            );
            assert!(
                message.contains("(destination: 2, required consumers: 3)"),
                "the explicit test target must be the third consumer context: {message}"
            );
        }
        other => panic!("expected an explicit-test target refusal, got {other:?}"),
    }
    for (relative, before) in watched {
        assert_eq!(
            std::fs::read(root.join(relative))?,
            before,
            "`{relative}` changed despite projection-time refusal",
        );
    }
    assert!(
        !root.join("crates/consumer/src/shell/lowered.rs").exists(),
        "no lowered module file may be created on refusal",
    );
    assert!(
        !session.needs_refresh(),
        "a refused projection must not dirty the session"
    );

    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

fn assert_lower_projection_refuses_unchanged(root: &Path, expected: &str) -> anyhow::Result<()> {
    clear_default_snapshots(root)?;
    force_build(root)?;
    let mut session = open_session(root)?;
    let watched = [
        "Cargo.toml",
        "crates/k/Cargo.toml",
        "crates/k/src/lib.rs",
        "crates/consumer/Cargo.toml",
        "crates/consumer/src/lib.rs",
        "crates/consumer/src/shell.rs",
        "crates/consumer/src/client.rs",
    ]
    .into_iter()
    .map(|relative| Ok((relative, std::fs::read(root.join(relative))?)))
    .collect::<anyhow::Result<Vec<_>>>()?;
    let verb = EditVerb::LowerToModule {
        crate_name: "k".to_string(),
        destination_parent: q("consumer::shell"),
        module_name: "lowered".to_string(),
    };
    let error = compute_effects(&mut session, &verb)
        .expect_err("the unsafe package projection must refuse before producing effects");
    assert!(
        error.to_string().contains(expected),
        "expected refusal containing `{expected}`, got {error:?}",
    );
    for (relative, before) in watched {
        assert_eq!(
            std::fs::read(root.join(relative))?,
            before,
            "`{relative}` changed despite projection-time refusal",
        );
    }
    assert!(
        !root.join("crates/consumer/src/shell/lowered.rs").exists(),
        "no lowered module file may be created on refusal",
    );
    assert!(
        !session.needs_refresh(),
        "a refused projection must not dirty the session"
    );
    drop(session);
    clear_default_snapshots(root)?;
    Ok(())
}

#[test]
#[ignore = "builds native graph snapshots; run this test explicitly and serially"]
fn lower_to_module_refuses_surviving_manifest_references_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");

    let workspace = tempfile::tempdir()?;
    materialize_lower_to_module_fixture(workspace.path())?;
    let consumer_manifest = workspace.path().join("crates/consumer/Cargo.toml");
    let mut consumer = std::fs::read_to_string(&consumer_manifest)?;
    consumer.push_str("\n[dev-dependencies]\nk = { path = \"../k\" }\n");
    std::fs::write(&consumer_manifest, consumer)?;
    assert_lower_projection_refuses_unchanged(
        workspace.path(),
        "retains a normal/build/dev/target dependency",
    )?;

    let workspace = tempfile::tempdir()?;
    materialize_lower_to_module_fixture(workspace.path())?;
    let root_manifest = workspace.path().join("Cargo.toml");
    let mut root_src = std::fs::read_to_string(&root_manifest)?;
    root_src.push_str(
        "\n[workspace.dependencies]\nk_shared = { package = \"k\", path = \"crates/k\" }\n",
    );
    std::fs::write(&root_manifest, root_src)?;
    assert_lower_projection_refuses_unchanged(workspace.path(), "retains a path dependency")?;

    let workspace = tempfile::tempdir()?;
    materialize_lower_to_module_fixture(workspace.path())?;
    let consumer_manifest = workspace.path().join("crates/consumer/Cargo.toml");
    let mut consumer = std::fs::read_to_string(&consumer_manifest)?;
    consumer.push_str("d = { path = \"../d\" }\n");
    std::fs::write(&consumer_manifest, consumer)?;
    std::fs::create_dir_all(workspace.path().join("crates/d/src"))?;
    std::fs::write(
        workspace.path().join("crates/d/Cargo.toml"),
        "[package]\nname = \"d\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    std::fs::write(
        workspace.path().join("crates/d/src/lib.rs"),
        "pub fn d() {}\n",
    )?;
    assert_lower_projection_refuses_unchanged(workspace.path(), "implicit workspace member")?;
    Ok(())
}

#[test]
#[ignore = "builds a native graph snapshot; run this test explicitly and serially"]
fn lower_to_module_refuses_special_library_artifacts_without_mutation() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    materialize_lower_to_module_fixture(workspace.path())?;
    std::fs::write(
        workspace.path().join("crates/k/Cargo.toml"),
        "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"src/lib.rs\"\ncrate-type = [\"rlib\", \"cdylib\"]\n",
    )?;
    assert_lower_projection_refuses_unchanged(workspace.path(), "Cargo `special-library` target")
}

/// KNOWN FAILURE (2026-10-12), second half only: the `crate/root importers of k` Bindings check
/// refuses before the crate-environment check, because the native graph publishes no Bindings
/// coverage for `Crate` nodes. The inner-attribute refusal is unit-tested in
/// `rmc-edit-lower-environment` (`cross_crate_inner_attributes_fail_closed`).
#[test]
#[ignore = "builds native graph snapshots; run this test explicitly and serially"]
fn lower_to_module_refuses_incompatible_crate_environments_without_mutation() -> anyhow::Result<()>
{
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");

    let workspace = tempfile::tempdir()?;
    materialize_lower_to_module_fixture(workspace.path())?;
    std::fs::write(
        workspace.path().join("crates/k/Cargo.toml"),
        "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2015\"\n\n\
         [lib]\npath = \"src/lib.rs\"\n",
    )?;
    assert_lower_projection_refuses_unchanged(workspace.path(), "requires equal editions")?;

    let workspace = tempfile::tempdir()?;
    materialize_lower_to_module_fixture(workspace.path())?;
    let consumer_lib = workspace.path().join("crates/consumer/src/lib.rs");
    let source = std::fs::read_to_string(&consumer_lib)?;
    std::fs::write(&consumer_lib, format!("#![no_std]\n{source}"))?;
    assert_lower_projection_refuses_unchanged(workspace.path(), "crate-level inner attribute")?;
    Ok(())
}

/// 4g-e (§3.5 race iv — the BM25/search freshness domain, SEPARATE from the hypergraph): after a
/// source-changing `act_edit`, a keyword search reflects the NEW content rather than pre-edit hits.
///
/// NON-HERMETIC by nature: it builds a real BM25/Tantivy index AND the incremental Merkle snapshot at
/// the process-global, codebase-hashed `ProjectDirs` path that `act_edit`'s post-apply reindex (4e)
/// uses — the indexer keys its snapshot globally, so a temp-dir override would NOT be the path
/// act_edit reindexes. The fresh per-run tempdir codebase makes that global key unique, and the test
/// purges its index artifacts on both ends so it neither inherits nor leaks global state.
///
/// Proof: build the index → a fresh search finds the OLD body token; `act_edit` rewrites the body
/// token old→new (the reindex runs under the still-held workspace exclusive lock) → a fresh search
/// now finds the NEW token (proves a real REFRESH — an invalidated/empty index would return 0 here
/// too) and NO LONGER finds the OLD one (proves the changed chunk was REPLACED, not appended).
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore = "non-hermetic: builds a real BM25 index + Merkle snapshot at the global ProjectDirs path; run explicitly and serially"]
async fn act_edit_reindexes_bm25_so_search_reflects_new_content() -> anyhow::Result<()> {
    let _serial = SERIAL.lock().expect("serialize graph-store e2e test");
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    // A distinctive token lives in `item`'s BODY, so a `modify_body` rewrites it.
    materialize(
        root,
        "rmc_search_fixture",
        &[
            ("lib.rs", "pub mod a;\n"),
            (
                "a.rs",
                "pub fn item() -> u32 {\n    let zzqqx_oldneedle = 1;\n    zzqqx_oldneedle\n}\n",
            ),
        ],
    )?;
    clear_default_snapshots(root)?;
    force_build(root)?; // publish the graph snapshot act_edit resolves against

    // Resolve the GLOBAL BM25 index + Merkle snapshot + cache paths exactly as act_edit's reindex
    // does (these paths are backend-independent), and purge any leftover so the build starts clean.
    let backend = rmc_runtime::automatic_embedding_backend();
    let paths = rmc_runtime::project_paths::ProjectPaths::from_directory(root, &backend);
    let runtime = test_runtime();
    // The cleanup guard purges the global ProjectDirs artifacts on Drop — including on a panic mid-test
    // (after the index is built) — closing the leak the explicit end-purge alone could not (review Low).
    let artifacts = IndexArtifacts::for_paths(runtime.artifact_root().clone(), &paths);
    artifacts.purge();
    let tantivy_root = runtime.create_tantivy_root(&paths.tantivy_rel)?;

    // Build the initial BM25 index from scratch (force a full build → creates the index + a fresh
    // Merkle snapshot recording a.rs's OLD content). BM25-only: no embedding model is loaded.
    let workspace = WorkspaceRoot::open(root)?.handle();
    let edition_source = runtime.edition_source(&workspace, None);
    let built = index_project_incrementally(IncrementalIndexRequest {
        workspace,
        tantivy_root,
        backend: backend.clone(),
        codebase_loc: None,
        force_reindex: true,
        snapshot: None,
        edition_source,
    })
    .await?;
    assert!(
        built.stats.indexed_files >= 1,
        "the initial build indexes a.rs"
    );

    // Pre-edit: the OLD body token is searchable; the NEW one is not.
    assert!(
        bm25_hits(
            runtime.artifact_root(),
            &paths.tantivy_rel,
            "zzqqx_oldneedle"
        )? >= 1,
        "the pre-edit body token must be indexed before the edit"
    );
    assert_eq!(
        bm25_hits(
            runtime.artifact_root(),
            &paths.tantivy_rel,
            "zzqqx_newneedle"
        )?,
        0,
        "the post-edit token must be absent before the edit"
    );

    // act_edit: a modify_body swaps the body token old→new. It applies under the workspace exclusive
    // lock, then runs the post-apply BM25 reindex (4e) under that same still-held lock.
    let edit = EditVerb::ModifyBody {
        target: q("rmc_search_fixture::a::item"),
        replacement_body: "{\n    let zzqqx_newneedle = 2;\n    zzqqx_newneedle\n}".to_string(),
    };
    match runtime.act_edit(root, &edit, None).await? {
        ActEdit::Applied {
            applied, warnings, ..
        } => {
            assert!(applied, "the safe body edit applies");
            // A successful reindex pushes NO warning (warnings appear only on Invalidated/Failed) —
            // so an empty warning set independently corroborates the Refreshed path.
            assert!(
                warnings.is_empty(),
                "a successful reindex warns about nothing, got {warnings:?}"
            );
        }
        ActEdit::Refused { reason, .. } => {
            panic!("the safe body edit must apply, got Refused: {reason}")
        }
    }
    assert!(std::fs::read_to_string(root.join("src/a.rs"))?.contains("zzqqx_newneedle"));

    // Post-edit: a FRESH search reflects the edit. Finding the NEW token proves the index was truly
    // REFRESHED; the OLD token being gone proves the changed chunk was REPLACED, not appended.
    assert!(
        bm25_hits(
            runtime.artifact_root(),
            &paths.tantivy_rel,
            "zzqqx_newneedle"
        )? >= 1,
        "act_edit's post-apply reindex must make the new body token searchable"
    );
    assert_eq!(
        bm25_hits(
            runtime.artifact_root(),
            &paths.tantivy_rel,
            "zzqqx_oldneedle"
        )?,
        0,
        "the stale pre-edit token must be gone — search reflects the edit, not pre-edit hits"
    );

    // The `artifacts` guard purges the global index / snapshot / cache on Drop at scope exit.
    clear_default_snapshots(root)?;
    Ok(())
}

/// Open the on-disk BM25 index FRESH (exactly as `search` does on every call) and return the hit
/// count for `query` across the content/symbol_name/docstring fields.
fn bm25_hits(
    artifact_root: &ArtifactFs,
    tantivy_rel: &ArtifactRel,
    query: &str,
) -> anyhow::Result<usize> {
    let tantivy_root = artifact_root.open_subroot(tantivy_rel)?;
    let search = rmc_indexing::indexing::open_bm25_search(tantivy_root)
        .map_err(|e| anyhow::anyhow!("open BM25 index: {e}"))?;
    let hits = search
        .search(query, 10)
        .map_err(|e| anyhow::anyhow!("BM25 search: {e}"))?;
    Ok(hits.len())
}

/// RAII purge of the process-global BM25 index, Merkle snapshot, and metadata cache for this codebase,
/// so the non-hermetic test neither inherits nor leaks global `ProjectDirs` state. Cleanup runs on
/// Drop, so a panic mid-test (after the index is created) still removes the artifacts (review Low).
struct IndexArtifacts {
    artifact_root: ArtifactFs,
    tantivy_rel: ArtifactRel,
}

impl IndexArtifacts {
    fn for_paths(
        artifact_root: ArtifactFs,
        paths: &rmc_runtime::project_paths::ProjectPaths,
    ) -> Self {
        Self {
            artifact_root,
            tantivy_rel: paths.tantivy_rel.clone(),
        }
    }

    fn purge(&self) {
        let _ = self
            .artifact_root
            .remove_tree_bounded(&self.tantivy_rel, MAX_FILES_OPENED);
    }
}

impl Drop for IndexArtifacts {
    fn drop(&mut self) {
        self.purge();
    }
}

fn q(name: &str) -> VerbTarget {
    VerbTarget::Qualified(name.to_string())
}

fn visibility_widening_edit() -> EditVerb {
    // Raw `replacement_signature` edits are withdrawn (GN-I26/GN-I63), so the visibility widening
    // is issued through the typed `change_visibility` verb — it projects the same
    // `VisibilityDelta { before: Crate, after: Public }` on `vis_fixture::m::helper` that the gate
    // and its allowlist annotation reason over.
    EditVerb::ChangeVisibility {
        target: q("vis_fixture::m::helper"),
        visibility: RustVisibility::Public,
    }
}

fn visibility_gate_reason(gate: &GateVerdict) -> &GateReason {
    let GateVerdict::Refused { reasons } = gate else {
        panic!("visibility widening edit must be refused, got {gate:?}");
    };
    reasons
        .iter()
        .find(|reason| reason.code == "visibility_widened")
        .expect("visibility_widened reason")
}

fn write_visibility_allowlist(root: &Path, boundary: &str) -> anyhow::Result<()> {
    std::fs::write(
        root.join("rmc.toml"),
        format!(
            r#"
[enforcement]

[[enforcement.allowlist]]
origin = "visibility"
boundary = "{boundary}"
"#
        ),
    )?;
    Ok(())
}

/// Total `SourceEdit`s a plan projects, summed across its `ProjectedEdit`s.
fn source_edit_count(effects: &Effects) -> usize {
    effects
        .edits()
        .iter()
        .map(|edit| edit.source_edits().len())
        .sum()
}

/// A minimal standalone-workspace `Cargo.toml` for a throwaway fixture crate named `name`.
fn cargo_toml(name: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n\n[workspace]\n"
    )
}

/// Materialize a throwaway fixture crate: a `Cargo.toml` for `crate_name` plus each `src/<rel>` file.
fn materialize(root: &Path, crate_name: &str, files: &[(&str, &str)]) -> anyhow::Result<()> {
    std::fs::write(root.join("Cargo.toml"), cargo_toml(crate_name))?;
    for (rel, contents) in files {
        let path = root.join("src").join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
    }
    Ok(())
}

/// `sig_callsite`: a callable `f(a, b)` in `callee` with ONE live cross-module callsite in `caller`.
/// The body is deliberately operator-free: under GN-I103 an operator expression would leave `f`'s
/// own Calls coverage incomplete, and `modify_signature`'s typed-path coverage gate would refuse
/// before the callsite behavior these tests pin.
fn materialize_sig_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "sig_callsite",
        &[
            ("lib.rs", "pub mod callee;\npub mod caller;\n"),
            ("callee.rs", "pub fn f(a: u32, b: u32) -> u32 {\n    b\n}\n"),
            (
                "caller.rs",
                "pub fn calls_f() -> u32 {\n    crate::callee::f(10, 20)\n}\n",
            ),
        ],
    )
}

fn materialize_visibility_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "vis_fixture",
        &[
            (
                "lib.rs",
                "pub mod m;\npub fn root_use() -> u32 {\n    crate::m::helper()\n}\n",
            ),
            ("m.rs", "pub(crate) fn helper() -> u32 {\n    0\n}\n"),
        ],
    )
}

/// `sig_higher`: `f(a, b)` in `callee`, used as a VALUE (returned `fn` pointer) in `caller` — never
/// called, so the reference is a higher-order use, not a callsite. The body is operator-free for the
/// same GN-I103 coverage-gate reason as `materialize_sig_fixture`.
fn materialize_higher_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "sig_higher",
        &[
            ("lib.rs", "pub mod callee;\npub mod caller;\n"),
            ("callee.rs", "pub fn f(a: u32, b: u32) -> u32 {\n    b\n}\n"),
            (
                "caller.rs",
                "pub fn higher() -> fn(u32, u32) -> u32 {\n    crate::callee::f\n}\n",
            ),
        ],
    )
}

/// `acme`: a free `fn target()` in `foo`, re-exported by `api`, consumed through that public path,
/// imported under an alias, and reached through a glob. The fixture pins declaration, re-export,
/// downstream import, alias-preservation, and graph-confirmed glob-call propagation in one RA-free
/// production plan. Item functions anchor each importer module; `root_anchor` anchors the crate root.
fn materialize_rename_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod foo;\npub mod api;\npub mod consumer;\npub mod alias_consumer;\npub mod glob_consumer;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            ("foo.rs", "pub fn target() -> u32 {\n    1\n}\n"),
            (
                "api.rs",
                "pub use crate::foo::target;\n\npub fn api_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "consumer.rs",
                "use crate::api::target;\n\npub fn c() -> u32 {\n    target()\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn in_module_call() {\n        assert_eq!(target(), 1);\n    }\n}\n",
            ),
            (
                "alias_consumer.rs",
                "use crate::foo::target as call_target;\n\npub fn aliased() -> u32 {\n    call_target()\n}\n",
            ),
            (
                "glob_consumer.rs",
                "use crate::foo::*;\n\npub fn globbed() -> u32 {\n    target()\n}\n",
            ),
        ],
    )?;
    std::fs::create_dir_all(root.join("tests"))?;
    std::fs::write(
        root.join("tests/rename_usage.rs"),
        "use acme::api::target;\n\n#[test]\nfn workspace_call() {\n    assert_eq!(target(), 1);\n}\n",
    )?;
    std::fs::create_dir_all(root.join("examples"))?;
    std::fs::write(
        root.join("examples/rename_usage.rs"),
        "use acme::api::target;\n\nfn main() {\n    let _ = target();\n}\n",
    )?;
    Ok(())
}

fn materialize_macro_free_rename_fixture(root: &Path) -> anyhow::Result<()> {
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='native_rename'\nversion='0.1.0'\nedition='2021'\n\
         [lib]\npath='src/lib.rs'\ntest=false\ndoctest=false\n\n[workspace]\n",
    )?;
    for (relative, source) in [
        (
            "lib.rs",
            "pub mod foo;\npub mod api;\npub mod consumer;\npub mod alias_consumer;\npub mod glob_consumer;\n",
        ),
        ("foo.rs", "pub fn target() -> u32 { 1 }\n"),
        (
            "api.rs",
            "pub use crate::foo::target;\npub fn api_anchor() {}\n",
        ),
        (
            "consumer.rs",
            "use crate::api::target;\npub fn call() -> u32 { target() }\n",
        ),
        (
            "alias_consumer.rs",
            "use crate::foo::target as call_target;\npub fn call() -> u32 { call_target() }\n",
        ),
        (
            "glob_consumer.rs",
            "use crate::foo::*;\npub fn call() -> u32 { target() }\n",
        ),
    ] {
        let path = root.join("src").join(relative);
        std::fs::create_dir_all(path.parent().expect("fixture file parent"))?;
        std::fs::write(path, source)?;
    }
    Ok(())
}

/// Lib-only package used by RW-01 deferred rename cases (`test=false`/`doctest=false`
/// so source-equivalent test contexts do not expand the matrix).
fn materialize_lib_only_sources(root: &Path, package: &str, lib_rs: &str) -> anyhow::Result<()> {
    std::fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname='{package}'\nversion='0.1.0'\nedition='2021'\n\
             [lib]\npath='src/lib.rs'\ntest=false\ndoctest=false\n\n[workspace]\n"
        ),
    )?;
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::write(root.join("src/lib.rs"), lib_rs)?;
    Ok(())
}

struct DeferredRenameCase {
    label: &'static str,
    package: &'static str,
    target: &'static str,
    lib_rs: &'static str,
    /// A `build.rs` for the package, written beside `Cargo.toml` when present.
    build_rs: Option<&'static str>,
    /// Substrings accepted in the stable refusal (case-insensitive).
    reason_substrings: &'static [&'static str],
}

fn deferred_rename_cases() -> &'static [DeferredRenameCase] {
    // Stable refuse text comes from complete Bindings/Declarations coverage (and
    // related incomplete-coverage paths). Any listed substring is sufficient.
    const COVERAGE: &[&str] = &[
        "complete Bindings coverage",
        "complete Declarations coverage",
        "incomplete",
    ];
    &[
        DeferredRenameCase {
            label: "GeneratedMacro",
            package: "defer_macro",
            target: "defer_macro::target",
            lib_rs: "pub fn target() {}\ngenerated_item!();\n",
            build_rs: None,
            reason_substrings: COVERAGE,
        },
        DeferredRenameCase {
            label: "thread_local",
            package: "defer_tls",
            target: "defer_tls::target",
            lib_rs: "pub fn target() {}\nthread_local! {\n    static SLOT: u32 = 0;\n}\n",
            build_rs: None,
            reason_substrings: COVERAGE,
        },
        DeferredRenameCase {
            label: "UnknownCfg",
            package: "defer_cfg",
            target: "defer_cfg::target",
            lib_rs: "pub fn target() {}\n#[cfg(native_frontend_unknown)]\nmod hidden;\n",
            // A build script can emit `cargo:rustc-cfg=native_frontend_unknown`, so the name stays
            // unknown (rust-frontend coverage step 1.4: without a build script the cfg world is
            // closed, and the inactive `mod hidden;` gives a plan, not a refusal).
            build_rs: Some("fn main() {}\n"),
            reason_substrings: COVERAGE,
        },
        DeferredRenameCase {
            label: "AmbiguousPath",
            package: "defer_ambig",
            target: "defer_ambig::target",
            lib_rs: "mod left { pub fn shared() {} }\nmod right { pub fn shared() {} }\n\
use left::*;\nuse right::*;\npub fn target() {}\n",
            build_rs: None,
            reason_substrings: COVERAGE,
        },
    ]
}

/// `acme` for the item-less-importer binding-provenance refusal: `acme::model::thing` is imported by
/// `glue` — a module of ONLY a child `mod` decl + a `use` of the target, with
/// NO `fn`/`struct` item child to anchor it (a glue / prelude / re-export-routing shape). `glue` is
/// FILE-BACKED at `src/glue.rs` (declared `pub mod glue;` in `lib.rs`); its own `helper` submodule
/// lives at `src/glue/helper.rs`. `root_anchor` anchors the crate root. The unused
/// `use crate::model::thing;` produces a binding, but `glue` itself has no span-backed item and is
/// therefore refused by binding-changing edits.
fn materialize_item_less_importer_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod model;\npub mod glue;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            ("model.rs", "pub fn thing() {}\n"),
            ("glue.rs", "pub mod helper;\nuse crate::model::thing;\n"),
            ("glue/helper.rs", "pub fn noop() {}\n"),
        ],
    )
}

/// `acme` for the rewriter-driven `delete`: a free `fn gone()` in `foo` is `use`-imported by
/// `consumer` but NEVER called (so `usages_of(gone)` is empty → it deletes, and its import is cleaned
/// up). A sibling `fn used()` IS called by `consumer::c` (`usages_of(used)` non-empty → the live-usage
/// refusal target). `fn c` gives the importer module a span-backed child to anchor it (67-5 module
/// nodes carry no file/span); `root_anchor` anchors the crate root.
fn materialize_delete_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod foo;\npub mod consumer;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo.rs",
                "pub fn gone() -> u32 {\n    1\n}\n\npub fn used() -> u32 {\n    2\n}\n",
            ),
            (
                "consumer.rs",
                "use crate::foo::gone;\n\npub fn c() -> u32 {\n    crate::foo::used()\n}\n",
            ),
        ],
    )
}

/// `acme` for the rewriter-driven referenced `move_item`: a free `fn thing()` lives in `foo`; module
/// `dest` is an existing destination (its `dest_anchor` gives it a span-backed child to anchor the
/// file + insert point — 67-5 module nodes carry no file/span). `consumer` IMPORTS the item
/// (`use crate::foo::thing;`) and calls it UNQUALIFIED (`thing()`); `qual` references it QUALIFIED
/// inline (`crate::foo::thing()`). So a move must: relocate the def foo → dest, repath the importer's
/// `use` and the qualified inline ref foo → dest, and leave the bare imported call alone. `fn c`/`fn
/// uses_qualified` anchor their modules; `root_anchor` anchors the crate root.
fn materialize_move_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod foo;\npub mod dest;\npub mod consumer;\npub mod qual;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            ("foo.rs", "pub fn thing() -> u32 {\n    1\n}\n"),
            ("dest.rs", "pub fn dest_anchor() -> u32 {\n    0\n}\n"),
            (
                "consumer.rs",
                "use crate::foo::thing;\n\npub fn c() -> u32 {\n    thing()\n}\n",
            ),
            (
                "qual.rs",
                "pub fn uses_qualified() -> u32 {\n    crate::foo::thing()\n}\n",
            ),
        ],
    )
}

/// `acme` for the rewriter-driven referenced `move_module` (step 6): a FILE-BACKED LEAF module
/// `acme::foo::bar` lives in `src/foo/bar.rs` (declared `pub mod bar;` in `src/foo.rs`) and defines
/// `pub fn item()`; `dest` is an existing destination parent (its `dest_anchor` gives it a span-backed
/// child to anchor the file — 67-5 module nodes carry no file/span). `foo`'s `foo_anchor` likewise
/// anchors the OLD-parent file so `mod bar;` is locatable. Four consumers exercise the repath:
/// `consumer` IMPORTS the MODULE (`use crate::foo::bar;`) and calls `bar::item()`; `item_importer`
/// IMPORTS the ITEM (`use crate::foo::bar::item;`) and calls it UNQUALIFIED (`item()`); `qual`
/// references the item QUALIFIED inline (`crate::foo::bar::item()`); and `variant` references
/// `Choice::{Left,Right}`, whose graph nodes are descendants of the direct enum item. So moving `bar`
/// foo → dest must: move the file, repath `mod bar;` foo → dest, repath the module/item/variant
/// references foo → dest, and leave the bare imported `item()` alone. `root_anchor` anchors the crate
/// root.
fn materialize_move_module_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod foo;\npub mod dest;\npub mod consumer;\npub mod item_importer;\npub mod qual;\npub mod variant;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo.rs",
                "pub mod bar;\n\npub fn foo_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo/bar.rs",
                "pub fn item() -> u32 {\n    1\n}\n\npub enum Choice {\n    Left,\n    Right,\n}\n",
            ),
            ("dest.rs", "pub fn dest_anchor() -> u32 {\n    0\n}\n"),
            (
                "consumer.rs",
                "use crate::foo::bar;\n\npub fn c() -> u32 {\n    bar::item()\n}\n",
            ),
            (
                "item_importer.rs",
                "use crate::foo::bar::item;\n\npub fn ci() -> u32 {\n    item()\n}\n",
            ),
            (
                "qual.rs",
                "pub fn cq() -> u32 {\n    crate::foo::bar::item()\n}\n",
            ),
            (
                "variant.rs",
                "pub fn cv() -> u32 {\n    match crate::foo::bar::Choice::Left {\n        crate::foo::bar::Choice::Left => 1,\n        crate::foo::bar::Choice::Right => 2,\n    }\n}\n",
            ),
        ],
    )
}

/// `acme` for the NON-LEAF (submodule) `move_module` (step 6's deferred half): a NON-LEAF module
/// `acme::foo::bar` lives in `src/foo/bar.rs` (declared `pub mod bar;` in `src/foo.rs`), declares its
/// OWN submodule `pub mod sub;` (file `src/foo/bar/sub.rs`), and defines `pub fn top()`; the submodule
/// defines `pub fn deep()` AND carries a NON-EMPTY inline `mod inner {…}` (so `bar::sub` and
/// `bar::sub::inner` both anchor to the one `sub.rs` file — exercising the duplicate-`FileOp::Move`
/// dedup). So `bar`'s subtree is the `bar.rs` file PLUS the `bar/` directory holding `sub.rs`. `dest` is an existing destination parent (its `dest_anchor` gives it a span-backed child
/// to anchor the file). `foo`'s `foo_anchor` anchors the OLD-parent file so `mod bar;` is locatable.
/// Three consumers exercise the WHOLE-subtree repath: `top_importer` imports the top item
/// (`use crate::foo::bar::top;` + `top()`); `deep_importer` imports the DEEP item two levels down
/// (`use crate::foo::bar::sub::deep;` + `deep()`); `qual` references it qualified inline
/// (`crate::foo::bar::sub::deep()`). Moving `bar` foo → dest must: move BOTH files (the directory
/// relocation), repath `mod bar;` foo → dest, repath every consumer foo → dest, and leave the bare
/// imported calls alone. `root_anchor` anchors the crate root.
fn materialize_move_module_nonleaf_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod foo;\npub mod dest;\npub mod top_importer;\npub mod deep_importer;\npub mod qual;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo.rs",
                "pub mod bar;\n\npub fn foo_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo/bar.rs",
                "pub mod sub;\n\npub fn top() -> u32 {\n    1\n}\n",
            ),
            // `sub.rs` also carries a NON-EMPTY inline `mod inner {…}` — so `bar::sub` AND
            // `bar::sub::inner` BOTH anchor to this one file. Without the move-dedup, that emits the
            // same `FileOp::Move` twice and `Journal::validate` refuses the whole apply. Exercises it.
            (
                "foo/bar/sub.rs",
                "pub fn deep() -> u32 {\n    2\n}\n\npub mod inner {\n    pub fn x() -> u32 {\n        3\n    }\n}\n",
            ),
            ("dest.rs", "pub fn dest_anchor() -> u32 {\n    0\n}\n"),
            (
                "top_importer.rs",
                "use crate::foo::bar::top;\n\npub fn ct() -> u32 {\n    top()\n}\n",
            ),
            (
                "deep_importer.rs",
                "use crate::foo::bar::sub::deep;\n\npub fn cd() -> u32 {\n    deep()\n}\n",
            ),
            (
                "qual.rs",
                "pub fn cq() -> u32 {\n    crate::foo::bar::sub::deep()\n}\n",
            ),
        ],
    )
}

/// `acme` for the rewriter-driven `split_module` (§3.2): a FILE-BACKED module `acme::foo::bar` lives in
/// `src/foo/bar.rs` (declared `pub mod bar;` in `src/foo.rs`) and defines TWO free items — `pub fn pulled`
/// (the one to extract) and `pub fn stays` (the one to keep). `foo`'s `foo_anchor` anchors the OLD-parent
/// file so `mod bar;` is locatable + `mod baz;` can be inserted after it. Two consumers exercise the
/// repath: `consumer` IMPORTS the ITEM (`use crate::foo::bar::pulled;`) and calls it UNQUALIFIED
/// (`pulled()`); `qual` references it QUALIFIED inline (`crate::foo::bar::pulled()`). So splitting `pulled`
/// into a new sibling `acme::foo::baz` must: CREATE `src/foo/baz.rs` with `pulled`, remove `pulled` from
/// `bar.rs`, add `pub mod baz;` to `foo.rs` (after `pub mod bar;`, visibility inherited), repath the
/// item `use` + the qualified inline `bar` → `baz`, and leave the bare imported `pulled()` alone.
/// `root_anchor` anchors the crate root.
fn materialize_split_module_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod foo;\npub mod consumer;\npub mod qual;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo.rs",
                "pub mod bar;\n\npub fn foo_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo/bar.rs",
                "pub fn pulled() -> u32 {\n    1\n}\n\npub fn stays() -> u32 {\n    2\n}\n",
            ),
            (
                "consumer.rs",
                "use crate::foo::bar::pulled;\n\npub fn c() -> u32 {\n    pulled()\n}\n",
            ),
            (
                "qual.rs",
                "pub fn cq() -> u32 {\n    crate::foo::bar::pulled()\n}\n",
            ),
        ],
    )
}

/// `acme` for the rewriter-driven `merge_modules` (§3.2, the INVERSE of split_module): a LEAF FILE-BACKED
/// source module `acme::foo::gone` lives in `src/foo/gone.rs` (declared `pub mod gone;` in `src/foo.rs`)
/// and defines ONE free item `pub fn pulled`; its EXISTING sibling destination `acme::foo::kept` lives in
/// `src/foo/kept.rs` (declared `pub mod kept;`) and defines `pub fn dest_anchor` (so `kept` has a
/// span-backed child to anchor its file + is file-backed — 67-5 module nodes carry no file/span). `foo`'s
/// `foo_anchor` anchors the PARENT file so `mod gone;` is locatable. Three consumers exercise the repath:
/// `consumer` IMPORTS the ITEM (`use crate::foo::gone::pulled;`) and calls it UNQUALIFIED (`pulled()`);
/// `qual` references it QUALIFIED inline (`crate::foo::gone::pulled()`); `mod_importer` IMPORTS the
/// MODULE (`use crate::foo::gone;`) and calls `gone::pulled()`. So merging `gone` into `kept` must: DELETE
/// `src/foo/gone.rs`, append `pulled` into `src/foo/kept.rs`, remove `pub mod gone;` from `src/foo.rs`,
/// repath the item `use` + the qualified inline gone → kept, and REDIRECT the module import + repath its
/// inline `gone::pulled()`. `root_anchor` anchors the crate root.
fn materialize_merge_modules_fixture(root: &Path) -> anyhow::Result<()> {
    materialize(
        root,
        "acme",
        &[
            (
                "lib.rs",
                "pub mod foo;\npub mod consumer;\npub mod qual;\npub mod mod_importer;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
            ),
            (
                "foo.rs",
                "pub mod gone;\npub mod kept;\n\npub fn foo_anchor() -> u32 {\n    0\n}\n",
            ),
            ("foo/gone.rs", "pub fn pulled() -> u32 {\n    1\n}\n"),
            ("foo/kept.rs", "pub fn dest_anchor() -> u32 {\n    0\n}\n"),
            (
                "consumer.rs",
                "use crate::foo::gone::pulled;\n\npub fn c() -> u32 {\n    pulled()\n}\n",
            ),
            (
                "qual.rs",
                "pub fn cq() -> u32 {\n    crate::foo::gone::pulled()\n}\n",
            ),
            (
                "mod_importer.rs",
                "use crate::foo::gone;\n\npub fn cm() -> u32 {\n    gone::pulled()\n}\n",
            ),
        ],
    )
}

/// A MULTI-crate workspace for the rewriter-driven `lift_to_crate` (§3.7-c). Unlike the single-crate
/// `materialize` helper, this lays out a real cargo workspace: a VIRTUAL root manifest
/// (`[workspace] members = ["crates/origin"]`, no `[package]`) plus the member crate `origin` under
/// `crates/origin/`. `origin`'s crate root declares `pub mod outer;`; `outer` declares the LEAF,
/// FILE-BACKED, self-contained module to lift — `widgets` (`src/outer/widgets.rs`, defining
/// `pub fn seed() -> u32 { 42 }`, referencing only a primitive) — plus an ORIGIN-INTERNAL consumer
/// `inhouse` (`src/outer/inhouse.rs`, `crate::outer::widgets::seed()`). `outer_anchor` anchors `outer`'s
/// file (so `mod widgets;` is locatable, mirroring move_module's `foo_anchor`); `root_anchor` anchors
/// the crate root. There is deliberately NO cross-crate consumer (the CORE refuses one). Lifting
/// `origin::outer::widgets` into a new crate `k` must: create `crates/k/{Cargo.toml,src/lib.rs}`, delete
/// `widgets.rs`, add the `crates/k` member (root manifest) + the `k = { path = "../k" }` dep (origin
/// manifest, since `widgets`'s crate is at `crates/origin/`), remove `mod widgets;` from `outer.rs`, and
/// repath the in-house consumer `crate::outer::widgets::seed()` → `k::seed()`.
fn materialize_lift_to_crate_fixture(root: &Path) -> anyhow::Result<()> {
    let write = |rel: &str, contents: &str| -> anyhow::Result<()> {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
        Ok(())
    };
    write(
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\n    \"crates/origin\",\n]\n",
    )?;
    write(
        "crates/origin/Cargo.toml",
        "[package]\nname = \"origin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n",
    )?;
    write(
        "crates/origin/src/lib.rs",
        "pub mod outer;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
    )?;
    write(
        "crates/origin/src/outer.rs",
        "pub mod widgets;\npub mod inhouse;\n\npub fn outer_anchor() -> u32 {\n    0\n}\n",
    )?;
    write(
        "crates/origin/src/outer/widgets.rs",
        "pub fn seed() -> u32 {\n    42\n}\n",
    )?;
    write(
        "crates/origin/src/outer/inhouse.rs",
        "pub fn use_seed() -> u32 {\n    crate::outer::widgets::seed()\n}\n",
    )?;
    Ok(())
}

/// A MULTI-crate workspace for the rewriter-driven `lower_to_module` (§3.7-d) — the INVERSE of the
/// `lift_to_crate` fixture. A VIRTUAL root manifest lists two members: `consumer` and the
/// SINGLE-consumer, DEPENDENCY-FREE, single-`lib.rs` crate `k` (`crates/k/src/lib.rs`, defining
/// `pub fn seed() -> u32 { 42 }`, NO `[dependencies]`). `consumer` depends on `k` (`k = { path = "../k" }`);
/// its crate root declares `pub mod shell;` (the destination parent — file-backed via `shell_anchor`,
/// mirroring lift's `outer_anchor`) plus `pub mod client;` (a consumer module calling `k::seed()`).
/// Lowering `k` into a module `lowered` under `consumer::shell` must: move `crates/k/src/lib.rs` to
/// `crates/consumer/src/shell/lowered.rs`, delete `crates/k/Cargo.toml`, drop the `crates/k` member (root
/// manifest) + the `k` dependency (consumer manifest), add `pub(crate) mod lowered;` to `shell.rs`, and
/// repath the consumer reference `k::seed()` → `…shell::lowered::seed()`.
fn materialize_lower_to_module_fixture(root: &Path) -> anyhow::Result<()> {
    let write = |rel: &str, contents: &str| -> anyhow::Result<()> {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
        Ok(())
    };
    write(
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\n    \"crates/consumer\",\n    \"crates/k\",\n]\ndefault-members = [\"crates/consumer\", \"crates/k\"]\n",
    )?;
    write(
        "crates/k/Cargo.toml",
        "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n",
    )?;
    write("crates/k/src/lib.rs", "pub fn seed() -> u32 {\n    42\n}\n")?;
    write(
        "crates/consumer/Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n\n[dependencies]\nk = { path = \"../k\" }\n",
    )?;
    write(
        "crates/consumer/src/lib.rs",
        "pub mod shell;\npub mod client;\n\npub fn root_anchor() -> u32 {\n    0\n}\n",
    )?;
    write(
        "crates/consumer/src/shell.rs",
        "pub fn shell_anchor() -> u32 {\n    0\n}\n",
    )?;
    write(
        "crates/consumer/src/client.rs",
        "pub fn use_seed() -> u32 {\n    k::seed()\n}\n",
    )?;
    Ok(())
}

/// The ordinary lower fixture plus a binary target deliberately named `k`, matching the library
/// crate name while owning a distinct `src/main.rs` root.
fn materialize_lower_to_module_same_named_bin_fixture(root: &Path) -> anyhow::Result<()> {
    materialize_lower_to_module_fixture(root)?;
    std::fs::write(
        root.join("crates/k/Cargo.toml"),
        "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"k\"\npath = \"src/main.rs\"\n",
    )?;
    std::fs::write(root.join("crates/k/src/main.rs"), "fn main() {}\n")?;
    Ok(())
}

/// The ordinary lower fixture plus Cargo's conventional, auto-discovered `tool` binary. Its target
/// name deliberately differs from the package/library name `k`.
fn materialize_lower_to_module_differently_named_bin_fixture(root: &Path) -> anyhow::Result<()> {
    materialize_lower_to_module_fixture(root)?;
    std::fs::create_dir_all(root.join("crates/k/src/bin"))?;
    std::fs::write(root.join("crates/k/src/bin/tool.rs"), "fn main() {}\n")?;
    Ok(())
}

/// The ordinary lower fixture plus an explicitly declared integration-test target at a
/// non-conventional path. Its Cargo target name also differs from the package/library name `k`.
fn materialize_lower_to_module_explicit_test_fixture(root: &Path) -> anyhow::Result<()> {
    materialize_lower_to_module_fixture(root)?;
    std::fs::write(
        root.join("crates/k/Cargo.toml"),
        "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\npath = \"src/lib.rs\"\n\n[[test]]\nname = \"integration\"\n\
         path = \"quality/integration.rs\"\n",
    )?;
    std::fs::create_dir_all(root.join("crates/k/quality"))?;
    std::fs::write(
        root.join("crates/k/quality/integration.rs"),
        "#[test]\nfn integration_target_builds() {\n    assert_eq!(k::seed(), 42);\n}\n",
    )?;
    Ok(())
}

fn materialize_fixture(root: &Path) -> anyhow::Result<()> {
    std::fs::write(root.join("Cargo.toml"), CARGO_TOML.trim_start())?;
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::write(root.join("src/lib.rs"), LIB_RS.trim_start())?;
    std::fs::write(root.join("src/a.rs"), A_RS.trim_start())?;
    std::fs::write(root.join("src/dest.rs"), DEST_RS.trim_start())?;
    Ok(())
}

fn force_build(root: &Path) -> anyhow::Result<()> {
    build_and_persist(
        &test_workspace(root)?,
        &graph_store(root)?,
        BuildOptions {
            force_rebuild: true,
            ..BuildOptions::legacy_cargo()
        },
    )?;
    Ok(())
}

fn clear_default_snapshots(root: &Path) -> anyhow::Result<()> {
    let report = clear_workspace_snapshots(&graph_store(root)?, false);
    if report.errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("failed to clear graph snapshots: {:?}", report.errors)
    }
}

fn lookup(root: &Path, name: &str) -> anyhow::Result<Option<rmc_graph_model::Node>> {
    Ok(snapshot(root)?
        .lookup_by_qualified_name(name)?
        .map(|(_id, node)| node))
}

fn graph_signature(snap: &OpenedSnapshot) -> anyhow::Result<Vec<String>> {
    let txn = snap.read_txn()?;
    let mut rows = Vec::new();

    for entry in txn.nodes()? {
        let (id, node) = entry?;
        rows.push(format!(
            "node:{}:{:?}:{:?}:{}:{:?}:{:?}:{:?}:{:?}:{:?}",
            id.to_hex(),
            node.kind,
            node.item_kind,
            node.qualified_name,
            node.crate_id.map(|id| id.to_hex()),
            node.parent_id.map(|id| id.to_hex()),
            node.file,
            node.span,
            node.visibility
        ));
    }
    for entry in txn.bindings()? {
        let (id, binding) = entry?;
        rows.push(format!(
            "binding:{}:{}:{:?}:{}:{}:{:?}:{:?}:{}",
            id.to_hex(),
            binding.from_module.to_hex(),
            binding.namespace,
            binding.visible_name,
            binding.target.to_hex(),
            binding.kind,
            binding.visibility,
            binding.is_explicit_pub_use
        ));
    }
    for entry in txn.contains()? {
        let (parent, child) = entry?;
        rows.push(format!("child:{}:{}", parent.to_hex(), child.to_hex()));
    }
    for entry in txn.usages()? {
        let (id, usage) = entry?;
        rows.push(format!(
            "usage:{}:{}:{}:{}:{}:{}:{:?}:{:?}",
            id.to_hex(),
            usage.target.to_hex(),
            usage.consumer_module.to_hex(),
            usage.file,
            usage.start,
            usage.end,
            usage.category,
            usage.consumer_function.map(|id| id.to_hex())
        ));
    }
    for entry in txn.signatures()? {
        let (target, signature) = entry?;
        rows.push(format!("signature:{}:{signature:?}", target.to_hex()));
    }
    for entry in txn.static_metadata_entries()? {
        let (target, metadata) = entry?;
        rows.push(format!("static:{}:{metadata:?}", target.to_hex()));
    }

    rows.sort();
    Ok(rows)
}

fn snapshot(root: &Path) -> anyhow::Result<OpenedSnapshot> {
    open_current(&graph_store(root)?)?.ok_or_else(|| anyhow::anyhow!("missing snapshot"))
}
