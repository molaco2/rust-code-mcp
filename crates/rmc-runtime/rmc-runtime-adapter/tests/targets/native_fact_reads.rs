//! S03 reads use published facts, not live source or new edit authority.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use rmc_graph_build::native::{CompilationDomain, PlanningProcessObserver};
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceDiscovery, SourceOwnership,
    SourceRootInput, UnitInputSet, UnitInputs,
};
use rmc_graph_build::{BuildOptions, UnitPlanSource};
#[cfg(feature = "rust-edit")]
use rmc_graph_model::SourceFileKind;
use rmc_graph_model::{
    CoverageState, DispatchKind, FactProofState, ResolutionScope, SemanticCapability,
};
use rmc_graph_query::calls::CallConfidence;
use rmc_graph_query::semantic_facts::SemanticReadLimits;
use rmc_graph_query::{SnapshotCallsExt, SnapshotSemanticFactsExt};
use rmc_graph_store::{OpenedSnapshot, open_current};
#[cfg(feature = "rust-edit")]
use rmc_runtime::ActEdit;
use rmc_runtime::RuntimeState;
use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
use sha2::{Digest, Sha256};

const MIXED: &str = "#![no_implicit_prelude]\npub fn direct() {}\npub fn mixed(left: i32, right: i32, callback: fn()) { direct(); callback(); let _ = direct; let _ = left + right; }\n";

struct Fixture {
    directory: tempfile::TempDir,
    runtime: RuntimeState,
    workspace: rmc_workspace_fs::WorkspaceFs,
}

impl Fixture {
    fn new(source: &str) -> Result<Self> {
        Self::with_sources(&[("src/lib.rs", source)], Vec::new())
    }

    /// One supplied unit rooted at `src/lib.rs` with these sources and discovery observations.
    fn with_sources(files: &[(&str, &str)], discovery: Vec<SourceDiscovery>) -> Result<Self> {
        Self::with_units(files, vec![unit("fixture", "src/lib.rs", files, discovery)])
    }

    /// The supplied `units` over the workspace `files`.
    fn with_units(files: &[(&str, &str)], units: Vec<UnitInputs>) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let workspace_path = directory.path().join("workspace");
        let artifacts_path = directory.path().join("artifacts");
        std::fs::create_dir_all(workspace_path.join("src"))?;
        std::fs::create_dir(&artifacts_path)?;
        // No Cargo.toml: this exact supplied unit must never use Cargo discovery.
        for (path, source) in files {
            std::fs::write(workspace_path.join(path), source)?;
        }
        let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
        let inputs = UnitInputSet {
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
            units,
            declared_digest: None,
            cfg_profiles: Default::default(),
            external_packages: Default::default(),
        };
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

    fn source_path(&self) -> std::path::PathBuf {
        self.directory.path().join("workspace/src/lib.rs")
    }
}

/// A supplied library unit `id` rooted at `root` with these sources and discovery observations.
fn unit(
    id: &str,
    root: &str,
    files: &[(&str, &str)],
    discovery: Vec<SourceDiscovery>,
) -> UnitInputs {
    UnitInputs {
        external_aliases: Default::default(),
        cfg_profile: None,
        external_names: Default::default(),
        id: id.into(),
        package_id: format!("{id}@1"),
        package_name: id.into(),
        crate_name: id.into(),
        target_name: id.into(),
        target_kind: "lib".into(),
        source_root: "workspace".into(),
        root: root.into(),
        edition: "2021".into(),
        target_triple: "fixture-target".into(),
        domain: CompilationDomain::Target,
        cfg: BTreeSet::new(),
        cfg_completeness: InputCompleteness::Complete,
        features: BTreeSet::new(),
        check_cfg: BTreeSet::new(),
        semantic_options: BTreeMap::new(),
        dependency_aliases: BTreeMap::new(),
        sources: files
            .iter()
            .map(|(path, source)| (path.to_string(), Sha256::digest(source.as_bytes()).into()))
            .collect(),
        discovery,
        generated: GeneratedInputs {
            completeness: InputCompleteness::Complete,
            ..Default::default()
        },
    }
}

#[test]
fn native_reads_keep_typed_calls_coverage_and_legacy_meanings() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let snapshot = fixture.snapshot()?;
    let caller = snapshot
        .lookup_by_qualified_name("fixture::mixed")?
        .expect("mixed function")
        .0;
    let direct = snapshot
        .lookup_by_qualified_name("fixture::direct")?
        .expect("direct function")
        .0;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let facts = snapshot.node_semantic_facts(caller, SemanticReadLimits::default())?;
    assert!(
        facts.typed_signature.is_some(),
        "published typed signature is visible"
    );
    assert!(
        !facts.types.is_empty(),
        "signature types remain table-bound"
    );
    let coverage = facts
        .coverage
        .iter()
        .find(|row| row.key.capability == SemanticCapability::Calls)
        .expect("node-scoped Calls coverage");
    assert!(
        matches!(coverage.state, Some(CoverageState::Incomplete { .. })),
        "unsupported sites keep their scope incomplete"
    );
    assert!(
        coverage.accounting.is_none(),
        "source-file census must not be claimed as node census"
    );
    let types_coverage = facts
        .coverage
        .iter()
        .find(|row| row.key.capability == SemanticCapability::Types)
        .expect("node-scoped Types coverage");
    assert!(
        types_coverage.accounting.is_some(),
        "stored node signature census remains visible"
    );
    let origin = facts
        .origins
        .first()
        .expect("captured signature source origin");
    let source_coverage = facts
        .source_coverage
        .iter()
        .find(|row| {
            row.key.capability == SemanticCapability::Calls
                && row.key.scope
                    == (ResolutionScope::SourceFile {
                        file: origin.origin.file,
                        compilation: origin.origin.compilation,
                    })
        })
        .expect("exact captured source-file Calls scope");
    assert!(
        matches!(
            source_coverage.state,
            Some(CoverageState::Incomplete { .. })
        ),
        "source-call gaps remain visible"
    );
    let accounting = source_coverage
        .accounting
        .as_ref()
        .expect("independent source-file syntax census");
    assert_eq!(accounting.key, source_coverage.key);
    assert_eq!(accounting.compilation, origin.origin.compilation);
    assert_eq!(accounting.unit, origin.origin.unit);
    assert!(!accounting.expected_sites.is_empty());
    assert_eq!(accounting.expected_sites.len(), accounting.sites.len());
    assert!(
        !source_coverage.lookup_evidence.is_empty(),
        "census does not replace lookup evidence"
    );
    let calls = snapshot.typed_calls_from(caller, SemanticReadLimits::default())?;
    let static_call = calls
        .typed_calls
        .iter()
        .find(|row| row.call.target == Some(direct) && row.call.dispatch == DispatchKind::Static)
        .expect("proved static direct call");
    assert_eq!(
        static_call.proof.as_ref().expect("static proof").state,
        FactProofState::Proved
    );
    assert_eq!(static_call.confidence, CallConfidence::ProvedStatic);
    assert!(static_call.call.legacy_usage.is_some());
    let unresolved = calls
        .typed_calls
        .iter()
        .filter(|row| row.call.dispatch == DispatchKind::Unresolved)
        .collect::<Vec<_>>();
    assert!(
        !unresolved.is_empty(),
        "non-static sites are reported, not omitted"
    );
    assert!(
        unresolved
            .iter()
            .all(|row| row.call.legacy_usage.is_none() && !row.call.gaps.is_empty())
    );
    assert!(
        unresolved
            .iter()
            .all(|row| row.confidence == CallConfidence::NonStatic)
    );
    assert!(
        calls
            .legacy_edges
            .iter()
            .any(|edge| edge.usage.target == direct
                && edge.confidence == CallConfidence::ProvedStatic)
    );
    assert!(
        calls
            .legacy_edges
            .iter()
            .any(|edge| edge.usage.target == direct
                && edge.confidence == CallConfidence::UnprovedReference),
        "bare function references remain separate from call proofs"
    );
    assert_eq!(
        snapshot
            .calls_from(caller)?
            .iter()
            .filter(|edge| edge.callee_qualified_name == "fixture::direct")
            .count(),
        1,
        "bare references and unsupported calls never become direct-call edges"
    );
    assert_eq!(
        snapshot
            .who_calls(direct)?
            .iter()
            .filter(|edge| edge.caller_qualified_name.as_deref() == Some("fixture::mixed"))
            .count(),
        1
    );
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    assert_eq!(std::fs::read_to_string(fixture.source_path())?, MIXED);
    Ok(())
}

#[test]
fn native_reads_hold_one_named_snapshot_across_source_drift_and_reload() -> Result<()> {
    let fixture = Fixture::new(MIXED)?;
    let snapshot = fixture.snapshot()?;
    let caller = snapshot
        .lookup_by_qualified_name("fixture::mixed")?
        .expect("mixed function")
        .0;
    let graph_id = snapshot.graph_id().to_owned();
    let before = snapshot.node_semantic_facts(caller, SemanticReadLimits::default())?;
    let calls_before = snapshot.typed_calls_from(caller, SemanticReadLimits::default())?;
    std::fs::write(fixture.source_path(), "pub fn replacement() {}\n")?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    assert_eq!(
        snapshot.node_semantic_facts(caller, SemanticReadLimits::default())?,
        before
    );
    assert_eq!(
        snapshot.typed_calls_from(caller, SemanticReadLimits::default())?,
        calls_before
    );
    drop(snapshot);
    // Remove the live source too: reopening may read only the saved graph.
    std::fs::remove_file(fixture.source_path())?;
    let reopened = fixture.snapshot()?;
    assert_eq!(reopened.graph_id(), graph_id);
    assert_eq!(
        reopened.node_semantic_facts(caller, SemanticReadLimits::default())?,
        before
    );
    assert_eq!(
        reopened.typed_calls_from(caller, SemanticReadLimits::default())?,
        calls_before
    );
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[test]
fn native_reads_keep_generated_origins_read_only() -> Result<()> {
    let source = "#![no_implicit_prelude]\npub fn direct() {}\nmacro_rules! make { () => { pub fn made() { crate::direct(); } }; }\nmake!();\n";
    let fixture = Fixture::new(source)?;
    let snapshot = fixture.snapshot()?;
    let generated = snapshot
        .lookup_by_qualified_name("fixture::made")?
        .expect("generated function")
        .0;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let facts = snapshot.node_semantic_facts(generated, SemanticReadLimits::default())?;
    assert!(facts.typed_signature.is_some());
    let origins = facts
        .origins
        .iter()
        .filter(|row| matches!(row.source_file.kind, SourceFileKind::Expansion { .. }))
        .collect::<Vec<_>>();
    assert!(
        !origins.is_empty(),
        "generated definition retains its captured virtual source"
    );
    for origin in origins {
        assert!(
            origin.is_read_only(),
            "expanded display source has no write authority"
        );
        let SourceFileKind::Expansion { text, .. } = &origin.source_file.kind else {
            unreachable!()
        };
        assert!(!text.is_empty());
        assert!(
            !fixture
                .workspace
                .admitted_label()
                .join(&origin.source_file.path)
                .exists(),
            "a display span is not a writable source path"
        );
    }
    let calls = snapshot.typed_calls_from(generated, SemanticReadLimits::default())?;
    assert!(
        calls
            .typed_calls
            .iter()
            .any(|row| row.call.dispatch == DispatchKind::Static
                && matches!(
                    row.origin.source_file.kind,
                    SourceFileKind::Expansion { .. }
                ))
    );
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        source,
        "reads leave macro source unchanged"
    );
    Ok(())
}

// ---- 08.12.edit: stale edit tokens on the native snapshot still refuse, with no mutation ----

#[cfg(feature = "rust-edit")]
const EDIT_LIB: &str = "pub mod consumer;\npub fn target() -> u32 { 1 }\n";
#[cfg(feature = "rust-edit")]
const EDIT_CONSUMER: &str = "pub fn consume() -> u32 { 2 }\n";
#[cfg(feature = "rust-edit")]
const EDIT_CRATE_LIB: &str = "pub fn target() -> u32 { 1 }\n";

#[cfg(feature = "rust-edit")]
impl Fixture {
    /// `src/lib.rs` (the rename's write target) and the module `src/consumer.rs`, which the rename of
    /// `fixture::target` does not write.
    fn edit() -> Result<Self> {
        Self::with_sources(
            &[("src/lib.rs", EDIT_LIB), ("src/consumer.rs", EDIT_CONSUMER)],
            vec![SourceDiscovery::Absent {
                path: "src/consumer/mod.rs".into(),
            }],
        )
    }

    /// P09 E3b: `src/lib.rs` (the rename's write target, no module) and `src/consumer.rs`, the root
    /// of a second library unit `consumer` that depends on `fixture`. The rename's consumer-scope
    /// census covers the crate `fixture` only, so the consumer stays a proof-only input (admitted
    /// source, no token baseline) as the one-unit layout's module was before the census.
    fn edit_consumer_crate() -> Result<Self> {
        let files = [
            ("src/lib.rs", EDIT_CRATE_LIB),
            ("src/consumer.rs", EDIT_CONSUMER),
        ];
        let mut consumer = unit("consumer", "src/consumer.rs", &files[1..], Vec::new());
        consumer
            .dependency_aliases
            .insert("fixture".into(), "fixture".into());
        Self::with_units(
            &files,
            vec![
                unit("fixture", "src/lib.rs", &files[..1], Vec::new()),
                consumer,
            ],
        )
    }

    fn workspace_path(&self) -> std::path::PathBuf {
        self.directory.path().join("workspace")
    }

    /// Both sources, after checking that no transaction left residue: no journal file under the
    /// artifact root, nothing for journal recovery, and no `.rmc-txn-*` entry anywhere in the workspace.
    fn sources(&self) -> Result<[Vec<u8>; 2]> {
        let journal = self.directory.path().join("artifacts/.rmc-journal");
        let mut pending = vec![journal];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries {
                let path = entry?.path();
                assert!(path.is_dir(), "journal residue: {}", path.display());
                pending.push(path);
            }
        }
        assert!(
            !rmc_edit_driver::recover_workspace_journal(
                &self.workspace,
                self.runtime.artifact_root()
            )?,
            "no transaction is left to recover"
        );
        let mut pending = vec![self.workspace_path()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                assert!(
                    !entry.file_name().to_string_lossy().starts_with(".rmc-txn-"),
                    "stage residue: {}",
                    entry.path().display()
                );
                if entry.file_type()?.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Ok([
            std::fs::read(self.source_path())?,
            std::fs::read(self.workspace_path().join("src/consumer.rs"))?,
        ])
    }
}

#[cfg(feature = "rust-edit")]
fn rename_target() -> rmc_edit_driver::EditVerb {
    rmc_edit_driver::EditVerb::Rename {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::target".into()),
        new_name: "renamed".into(),
    }
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn stale_edit_token_refuses_after_its_write_target_changes() -> Result<()> {
    let fixture = Fixture::edit()?;
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.workspace_path(), &rename_target())
        .await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs")
    );
    let graph_id = fixture.snapshot()?.graph_id().to_owned();
    std::fs::write(
        fixture.source_path(),
        "pub mod consumer;\npub fn target() -> u32 { 7 }\n",
    )?;
    let before = fixture.sources()?;
    let outcome = fixture
        .runtime
        .act_edit(
            &fixture.workspace_path(),
            &rename_target(),
            Some(simulated.token),
        )
        .await?;
    assert!(
        matches!(&outcome, ActEdit::Refused { reason, .. } if reason == "a tracked file changed on disk since simulate; re-simulate"),
        "{outcome:?}"
    );
    assert_eq!(fixture.sources()?, before, "no mutation");
    assert_eq!(fixture.snapshot()?.graph_id(), graph_id, "no rebuild");
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn stale_edit_token_refuses_after_a_proof_only_file_changes() -> Result<()> {
    let fixture = Fixture::edit_consumer_crate()?;
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.workspace_path(), &rename_target())
        .await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && !simulated.token.base_hashes.contains_key("src/consumer.rs"),
        "the consumer is no write target and no token baseline"
    );
    let graph_id = fixture.snapshot()?.graph_id().to_owned();
    std::fs::write(
        fixture.workspace_path().join("src/consumer.rs"),
        "pub fn consume() -> u32 { fixture::target() }\n",
    )?;
    let before = fixture.sources()?;
    let outcome = fixture
        .runtime
        .act_edit(
            &fixture.workspace_path(),
            &rename_target(),
            Some(simulated.token),
        )
        .await?;
    // The explicit catalog re-admission runs first on a deferred act and refuses the changed input.
    assert!(
        matches!(&outcome, ActEdit::Refused { reason, .. }
        if reason.starts_with("explicit input admission failed: ") && reason.ends_with("; re-simulate")),
        "{outcome:?}"
    );
    assert_eq!(fixture.sources()?, before, "no mutation");
    assert_eq!(fixture.snapshot()?.graph_id(), graph_id, "no rebuild");
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn stale_edit_token_refuses_after_the_graph_is_republished() -> Result<()> {
    let fixture = Fixture::edit_consumer_crate()?;
    let path = fixture.workspace_path();
    let token = fixture
        .runtime
        .simulate_edit(&path, &rename_target())
        .await?
        .token;
    assert!(
        !token.base_hashes.contains_key("src/consumer.rs"),
        "src/consumer.rs is outside token.base_hashes so refusal is driven by graph_id drift"
    );
    let graph_id = fixture.snapshot()?.graph_id().to_owned();
    // Change a sibling crate file and republish so `CURRENT` advances to a distinct `graph_id`
    // while `src/lib.rs` stays byte-identical.
    std::fs::write(
        fixture.workspace_path().join("src/consumer.rs"),
        "pub fn consume() -> u32 { 99 }\n",
    )?;
    let before = fixture.sources()?;
    let mut options = fixture.runtime.build_options_for(&fixture.workspace)?;
    let UnitPlanSource::Explicit(set) = &options.plan_source else {
        anyhow::bail!("fixture uses explicit inputs")
    };
    options.plan_source =
        UnitPlanSource::Explicit(set.recapture_workspace_sources(&fixture.workspace)?);
    options.force_rebuild = true;
    let rebuilt = fixture
        .runtime
        .build_graph_snapshot(&fixture.workspace, options.clone())?;
    fixture
        .runtime
        .set_build_options(&fixture.workspace, options);
    assert!(!rebuilt.reused);
    assert_ne!(
        rebuilt.graph_id, graph_id,
        "updated workspace inputs publish a distinct graph id"
    );
    let lock = fixture
        .runtime
        .workspace_locks()
        .lock_exclusive(&path)
        .await?;
    fixture.runtime.notify_snapshot_republished(&lock)?;
    drop(lock);
    let outcome = fixture
        .runtime
        .act_edit(&path, &rename_target(), Some(token.clone()))
        .await?;
    assert!(
        matches!(&outcome, ActEdit::Refused { reason, .. } if reason == "graph rebuilt since simulate; re-simulate"),
        "{outcome:?}"
    );
    assert_eq!(fixture.sources()?, before, "no mutation");
    // A new simulate on the republished graph does not revive the old token.
    fixture
        .runtime
        .simulate_edit(&path, &rename_target())
        .await?;
    let outcome = fixture
        .runtime
        .act_edit(&path, &rename_target(), Some(token))
        .await?;
    assert!(
        matches!(&outcome, ActEdit::Refused { reason, .. } if reason == "graph rebuilt since simulate; re-simulate"),
        "{outcome:?}"
    );
    assert_eq!(fixture.sources()?, before, "no mutation");
    assert_eq!(fixture.snapshot()?.graph_id(), rebuilt.graph_id);
    Ok(())
}

// ---- P09 S10: a proof-dependent create_inherent_impl through the runtime token path ----------------

#[cfg(feature = "rust-edit")]
const IMPL_LIB: &str =
    "pub struct S {\n    pub value: u32,\n}\npub fn make() -> S { S { value: 1 } }\n";

/// P09 S10: `create_inherent_impl` is proof-dependent; its simulation mints a token that carries
/// the proof digest, and the deferred act with that token re-proves and applies the planned impl.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn create_inherent_impl_token_applies_through_a_deferred_act() -> Result<()> {
    let fixture = Fixture::new(IMPL_LIB)?;
    let path = fixture.workspace_path();
    let verb = rmc_edit_driver::EditVerb::CreateInherentImpl {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::S".into()),
        items: vec![rmc_edit_driver::NewAssociatedItem::Function {
            name: "get".into(),
            visibility: rmc_edit_driver::RustVisibility::Private,
            receiver: Some(rmc_edit_driver::NewMethodReceiver::Shared),
            parameters: Vec::new(),
            return_type: Some("u32".into()),
            body: "{ self.value }".into(),
            is_async: false,
            is_const: false,
        }],
    };
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs"),
        "a proof-dependent token carries its proof digest and write target"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        "pub struct S {\n    pub value: u32,\n}\n\nimpl S {\n    fn get(&self) -> u32 { self.value }\n}\npub fn make() -> S { S { value: 1 } }\n"
    );
    Ok(())
}

/// P09 S14a: `rename` of a container (a struct) is proof-dependent; its simulation mints a token
/// with the proof digest and its write target, and the deferred act re-proves and applies the
/// definition, the literal and the return type rewritten.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn struct_rename_token_applies_through_a_deferred_act() -> Result<()> {
    let fixture = Fixture::new(IMPL_LIB)?;
    let path = fixture.workspace_path();
    let verb = rmc_edit_driver::EditVerb::Rename {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::S".into()),
        new_name: "Sample".into(),
    };
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs"),
        "a proof-dependent token carries its proof digest and write target"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        IMPL_LIB
            .replace("S {", "Sample {")
            .replace("-> S ", "-> Sample ")
    );
    Ok(())
}

/// P09 S14c: `rename` of an inherent method through the token path: the simulation's token carries
/// the proof digest and the write target, and the deferred act re-proves the member's family and
/// dispatch claim and applies the definition, the method call and the type path rewritten.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn inherent_method_rename_token_applies_through_a_deferred_act() -> Result<()> {
    let lib = "pub(crate) struct S {\n    pub(crate) value: u32,\n}\n\nimpl S {\n    pub(crate) fn get(&self) -> u32 {\n        self.value\n    }\n}\n\n\
        pub(crate) fn call(s: &S) -> u32 {\n    s.get()\n}\n\npub(crate) fn path(s: &S) -> u32 {\n    S::get(s)\n}\n";
    let fixture = Fixture::new(lib)?;
    let path = fixture.workspace_path();
    let verb = rmc_edit_driver::EditVerb::Rename {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::S::get".into()),
        new_name: "fetch".into(),
    };
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs"),
        "a proof-dependent token carries its proof digest and write target"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib.replace("get", "fetch")
    );
    Ok(())
}

/// P09 S14b: `rename` of a `name.rs` file module through the token path: the simulation's token
/// carries the proof digest and the written and moved files, and the deferred act re-proves and
/// applies the `mod` token, the path segment and the move of `src/shapes.rs` to `src/forms.rs`.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn file_module_rename_token_moves_the_module_file_through_a_deferred_act() -> Result<()> {
    let lib = "mod shapes;\n\npub fn api() -> u32 {\n    shapes::area()\n}\n";
    let shapes = "pub(crate) fn area() -> u32 {\n    1\n}\n";
    let fixture = Fixture::with_sources(
        &[("src/lib.rs", lib), ("src/shapes.rs", shapes)],
        vec![SourceDiscovery::Absent {
            path: "src/shapes/mod.rs".into(),
        }],
    )?;
    let path = fixture.workspace_path();
    let verb = rmc_edit_driver::EditVerb::Rename {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::shapes".into()),
        new_name: "forms".into(),
    };
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs")
            && simulated.token.base_hashes.contains_key("src/shapes.rs"),
        "a proof-dependent token carries its proof digest and the moved file"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib.replace("shapes", "forms")
    );
    assert_eq!(
        std::fs::read_to_string(path.join("src/forms.rs"))?,
        shapes,
        "the module file moved unchanged"
    );
    assert!(
        !path.join("src/shapes.rs").exists(),
        "the old module file is gone"
    );
    Ok(())
}

/// P09 S11: `add_container_member` of an associated item is proof-dependent; the simulation's token
/// carries the proof digest and the file of the type's only inherent impl block (another file than
/// the type), and the deferred act with that token re-proves and applies the member there.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn add_container_member_token_applies_an_inherent_member_through_a_deferred_act() -> Result<()>
{
    let lib = "mod extra;\npub struct S {\n    pub value: u32,\n}\npub fn make() -> S { S { value: 1 } }\n";
    let extra = "impl crate::S {\n    pub fn get(&self) -> u32 { self.value }\n}\n";
    let fixture = Fixture::with_sources(
        &[("src/lib.rs", lib), ("src/extra.rs", extra)],
        vec![SourceDiscovery::Absent {
            path: "src/extra/mod.rs".into(),
        }],
    )?;
    let path = fixture.workspace_path();
    let verb = rmc_edit_driver::EditVerb::AddContainerMember {
        container: rmc_edit_driver::VerbTarget::Qualified("fixture::S".into()),
        member: rmc_edit_driver::NewContainerMember::Associated {
            item: rmc_edit_driver::NewAssociatedItem::Function {
                name: "doubled".into(),
                visibility: rmc_edit_driver::RustVisibility::Private,
                receiver: Some(rmc_edit_driver::NewMethodReceiver::Shared),
                parameters: Vec::new(),
                return_type: Some("u32".into()),
                body: "{ self.value }".into(),
                is_async: false,
                is_const: false,
            },
        },
    };
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/extra.rs"),
        "a proof-dependent token carries its proof digest and the impl block's file"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("src/extra.rs"))?,
        "impl crate::S {\n    pub fn get(&self) -> u32 { self.value }\n    fn doubled(&self) -> u32 { self.value }\n}\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib,
        "the type's file is not written"
    );
    Ok(())
}

/// P09 SF1 (review finding 7): `add_container_member` of a provided member of a private trait
/// through the runtime token path: the simulation's token carries the proof digest and the trait's
/// file, and the deferred act re-proves and applies the member in the trait's body.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn add_container_member_token_applies_a_provided_trait_member_through_a_deferred_act()
-> Result<()> {
    let lib = "trait Tr {\n    fn get(&self) -> u32;\n}\npub struct S;\nimpl Tr for S {\n    fn get(&self) -> u32 { 1 }\n}\npub fn api() -> u32 {\n    S.get()\n}\n";
    let fixture = Fixture::new(lib)?;
    let path = fixture.workspace_path();
    let verb = rmc_edit_driver::EditVerb::AddContainerMember {
        container: rmc_edit_driver::VerbTarget::Qualified("fixture::Tr".into()),
        member: rmc_edit_driver::NewContainerMember::Associated {
            item: rmc_edit_driver::NewAssociatedItem::Function {
                name: "doubled".into(),
                visibility: rmc_edit_driver::RustVisibility::Private,
                receiver: Some(rmc_edit_driver::NewMethodReceiver::Shared),
                parameters: Vec::new(),
                return_type: Some("u32".into()),
                body: "{ self.get() }".into(),
                is_async: false,
                is_const: false,
            },
        },
    };
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs"),
        "a proof-dependent token carries its proof digest and the trait's file"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib.replace(
            "    fn get(&self) -> u32;\n}",
            "    fn get(&self) -> u32;\n    fn doubled(&self) -> u32 { self.get() }\n}"
        )
    );
    Ok(())
}

/// P09 S13f (row 09.15): the runtime builds with the production policy, which publishes no pattern
/// fact (the pattern family has no recorded gate), so an enum variant addition refuses at simulate
/// and at an immediate act, writes nothing and starts no rebuild; missing pattern facts are never
/// taken as the absence of pattern uses.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn add_container_member_variant_refuses_without_published_pattern_facts() -> Result<()> {
    let lib = "enum Mode {\n    On,\n    Off,\n}\npub fn api() -> u8 {\n    match Mode::On {\n        Mode::On => 1,\n        _ => 0,\n    }\n}\n";
    let fixture = Fixture::new(lib)?;
    let path = fixture.workspace_path();
    let graph_id = fixture.snapshot()?.graph_id().to_owned();
    let verb = rmc_edit_driver::EditVerb::AddContainerMember {
        container: rmc_edit_driver::VerbTarget::Qualified("fixture::Mode".into()),
        member: rmc_edit_driver::NewContainerMember::Variant {
            variant: rmc_edit_driver::NewVariant {
                name: "Idle".into(),
                fields: rmc_edit_driver::NewVariantFields::Unit,
            },
        },
    };
    let refused = |error: anyhow::Error| -> Result<()> {
        let edit_error = error
            .downcast_ref::<rmc_edit_driver::EditError>()
            .ok_or_else(|| anyhow::anyhow!("an edit-domain refusal: {error:#}"))?;
        assert!(
            matches!(
                edit_error,
                rmc_edit_driver::EditError::IncompleteCoverage { .. }
            ),
            "{edit_error:?}"
        );
        assert!(edit_error.to_string().contains("adding variant `Idle` to `fixture::Mode` needs pattern facts, but pattern facts are not published: \
            the pattern family has no recorded gate"), "{edit_error}");
        Ok(())
    };
    refused(
        fixture
            .runtime
            .simulate_edit(&path, &verb)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("simulate must refuse"))?,
    )?;
    refused(
        fixture
            .runtime
            .act_edit(&path, &verb, None)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("an immediate act must refuse"))?,
    )?;
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib,
        "a refused addition writes nothing"
    );
    assert_eq!(fixture.snapshot()?.graph_id(), graph_id, "no rebuild");
    Ok(())
}

/// P09 S12: `extract_trait` is proof-dependent; the simulation's token carries the proof digest and
/// both written files (the type's file and the consumer module's), and the deferred act with that
/// token re-proves and applies the trait, its impl and the consumer's `use … as _;` import.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn extract_trait_token_applies_the_trait_and_a_consumer_import_through_a_deferred_act()
-> Result<()> {
    let lib = "mod user;\n\npub(crate) struct Counter {\n    pub(crate) value: u32,\n}\n\nimpl Counter {\n    pub(crate) fn reading(&self) -> u32 {\n        self.value\n    }\n}\n";
    let user = "pub(crate) fn run(counter: &crate::Counter) -> u32 {\n    counter.reading()\n}\n";
    let fixture = Fixture::with_sources(
        &[("src/lib.rs", lib), ("src/user.rs", user)],
        vec![SourceDiscovery::Absent {
            path: "src/user/mod.rs".into(),
        }],
    )?;
    let path = fixture.workspace_path();
    let verb = rmc_edit_driver::EditVerb::ExtractTrait {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::Counter".into()),
        trait_name: "Measure".into(),
        methods: vec!["reading".into()],
        all_methods: false,
    };
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs")
            && simulated.token.base_hashes.contains_key("src/user.rs"),
        "a proof-dependent token carries its proof digest and both written files"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        "mod user;\n\npub(crate) struct Counter {\n    pub(crate) value: u32,\n}\n\npub(crate) trait Measure {\n    fn reading(&self) -> u32;\n}\n\nimpl Measure for Counter {\n    fn reading(&self) -> u32 {\n        self.value\n    }\n}\n"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("src/user.rs"))?,
        format!("use crate::Measure as _;\n\n{user}")
    );
    Ok(())
}

/// P09 S15a (09.22, 09.26.cascade): a delete-cascade proposal discovered read-only on its own
/// session of the published graph applies as its witnessed `bounded_delete` through the runtime
/// token path: the simulation re-runs the discovery in the proof window, its token carries the
/// proof digest and the write target, and the deferred act re-proves the witness and applies the
/// exact selection.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn delete_cascade_witness_token_applies_through_a_deferred_act() -> Result<()> {
    let lib = "fn leaf() -> u32 {\n    1\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    let fixture = Fixture::new(lib)?;
    let path = fixture.workspace_path();
    let options = fixture.runtime.build_options_for(&fixture.workspace)?;
    let identity =
        rmc_graph_build::live_toolchain_identity_with_options(&fixture.workspace, &options)?;
    let mut session = rmc_edit_driver::EditSession::open_with_toolchain(
        fixture.workspace.clone(),
        fixture.runtime.workspace_graph_store(&fixture.workspace)?,
        &identity,
    )?;
    let revision = session.rev();
    let proposal = rmc_edit_driver::discover_delete_cascade(
        &mut session,
        &rmc_edit_driver::VerbTarget::Qualified("fixture::leaf".into()),
        rmc_edit_driver::DeleteCascadeLimits::default(),
    )?;
    assert_eq!(session.rev(), revision, "discovery records no edit");
    assert!(
        proposal.executable && proposal.selected.len() == 2,
        "{proposal:?}"
    );
    let verb = proposal
        .bounded_delete()
        .ok_or_else(|| anyhow::anyhow!("an executable proposal"))?;
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs"),
        "a proof-dependent token carries its proof digest and write target"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib,
        "simulate writes nothing"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    let edited = std::fs::read_to_string(fixture.source_path())?;
    assert_eq!(
        edited.split_whitespace().collect::<String>(),
        "pubfnapi()->u32{2}",
        "{edited}"
    );
    Ok(())
}

/// P09 S15b (09.40, 09.41, 09.25): discovery through the runtime entry
/// (`RuntimeState::discover_delete_cascade`) reads the warm session a simulate plans on and changes
/// nothing (same binding: revision, dirty state, graph); the tool-shaped `bounded_delete`, built
/// from the returned root, selection and witness, simulates and acts through a deferred token; a
/// witness made stale by an intervening applied edit refuses before any write.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn delete_cascade_discovered_through_the_runtime_applies_its_witness_and_refuses_a_stale_one()
-> Result<()> {
    let lib = "fn leaf() -> u32 {\n    1\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    let fixture = Fixture::new(lib)?;
    let path = fixture.workspace_path();
    let target = rmc_edit_driver::VerbTarget::Qualified("fixture::leaf".into());
    let limits = rmc_edit_driver::DeleteCascadeLimits::default();
    let stale = fixture
        .runtime
        .discover_delete_cascade(&path, &target, limits)
        .await?;
    assert!(stale.executable && stale.selected.len() == 2, "{stale:?}");
    let graph_before = fixture.snapshot()?.graph_id().to_owned();
    assert_eq!(
        fixture
            .runtime
            .discover_delete_cascade(&path, &target, limits)
            .await?,
        stale,
        "discovery is deterministic"
    );
    assert_eq!(
        fixture.snapshot()?.graph_id(),
        graph_before,
        "discovery does not rebuild or republish"
    );
    assert_eq!(
        fixture.runtime.read_freshness(&path),
        rmc_runtime::ReadFreshness::Fresh
    );
    assert!(
        !fixture.runtime.edit_sessions().has_pending_edits(&path),
        "discovery marks nothing pending"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        lib,
        "discovery writes nothing"
    );

    // The selection as a tool passes it: exact node targets and the proposal's witness.
    let witnessed =
        |proposal: &rmc_edit_driver::DeleteCascadeProposal| -> Result<rmc_edit_driver::EditVerb> {
            let witness = proposal
                .witness()
                .ok_or_else(|| anyhow::anyhow!("an executable proposal has a witness"))?;
            let dependents = proposal
                .selected
                .iter()
                .filter(|node| node.node != proposal.root)
                .map(|node| rmc_edit_driver::VerbTarget::Node(node.node))
                .collect();
            let verb = rmc_edit_driver::EditVerb::BoundedDelete {
                root: rmc_edit_driver::VerbTarget::Node(proposal.root),
                dependents,
                witness: Some(witness),
            };
            assert_eq!(
                serde_json::to_value(&verb)?,
                serde_json::to_value(proposal.bounded_delete())?,
                "the exact proposed apply"
            );
            Ok(serde_json::from_value(serde_json::to_value(&verb)?)?)
        };

    // An intervening applied edit makes the first witness stale: the act refuses before writing.
    let body = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::api".into()),
        replacement_body: "{ 3 }".into(),
    };
    assert!(matches!(
        fixture.runtime.act_edit(&path, &body, None).await?,
        ActEdit::Applied { applied: true, .. }
    ));
    let before = std::fs::read_to_string(fixture.source_path())?;
    assert_eq!(
        before.split_whitespace().collect::<String>(),
        "fnleaf()->u32{1}fnmid()->u32{leaf()+1}pubfnapi()->u32{3}",
        "{before}"
    );
    let error = fixture
        .runtime
        .act_edit(&path, &witnessed(&stale)?, None)
        .await
        .expect_err("a stale witness refuses");
    let refusal = error
        .downcast_ref::<rmc_edit_driver::EditError>()
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{error:#}"));
    assert!(
        refusal.contains("witness") && refusal.contains("is stale"),
        "{refusal}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        before,
        "no mutation"
    );

    // A fresh discovery applies through simulate and a deferred act with its token.
    let fresh = fixture
        .runtime
        .discover_delete_cascade(&path, &target, limits)
        .await?;
    assert!(
        fresh.executable && fresh.digest != stale.digest,
        "{fresh:?}"
    );
    let verb = witnessed(&fresh)?;
    let simulated = fixture.runtime.simulate_edit(&path, &verb).await?;
    assert!(
        simulated.token.proof_digest.is_some()
            && simulated.token.base_hashes.contains_key("src/lib.rs")
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        before,
        "simulate writes nothing"
    );
    let outcome = fixture
        .runtime
        .act_edit(&path, &verb, Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    let applied = std::fs::read_to_string(fixture.source_path())?;
    assert_eq!(
        applied.split_whitespace().collect::<String>(),
        "pubfnapi()->u32{3}",
        "{applied}"
    );
    Ok(())
}

/// P09 SF4 (review R5 findings 1 and 9): a token minted by the simulate of a witnessed apply,
/// deferred past an applied edit that made the witness stale, refuses without writing. Discovery
/// never rebuilds: after the act republished the graph a fresh discovery reads a warm session, and
/// after a later source change it refuses as a stale snapshot, keeping CURRENT, the warm session and
/// the sources unchanged.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn delete_cascade_deferred_stale_witness_and_stale_discovery_write_and_build_nothing()
-> Result<()> {
    let lib = "fn leaf() -> u32 {\n    1\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    let fixture = Fixture::new(lib)?;
    let path = fixture.workspace_path();
    let target = rmc_edit_driver::VerbTarget::Qualified("fixture::leaf".into());
    let limits = rmc_edit_driver::DeleteCascadeLimits::default();
    let proposal = fixture
        .runtime
        .discover_delete_cascade(&path, &target, limits)
        .await?;
    let verb = proposal
        .bounded_delete()
        .ok_or_else(|| anyhow::anyhow!("an executable proposal: {proposal:?}"))?;
    let token = fixture.runtime.simulate_edit(&path, &verb).await?.token;
    assert!(token.proof_digest.is_some());

    let body = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::api".into()),
        replacement_body: "{ 3 }".into(),
    };
    assert!(matches!(
        fixture.runtime.act_edit(&path, &body, None).await?,
        ActEdit::Applied { applied: true, .. }
    ));
    let edited = std::fs::read_to_string(fixture.source_path())?;
    let outcome = fixture.runtime.act_edit(&path, &verb, Some(token)).await?;
    assert!(matches!(outcome, ActEdit::Refused { .. }), "{outcome:?}");
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        edited,
        "the stale deferred act writes nothing"
    );

    let fresh = fixture
        .runtime
        .discover_delete_cascade(&path, &target, limits)
        .await?;
    assert!(
        fresh.executable && fresh.digest != proposal.digest,
        "{fresh:?}"
    );
    let graph = fixture.snapshot()?.graph_id().to_owned();
    let changed = format!("{edited}\nfn extra() -> u32 {{\n    leaf()\n}}\n");
    std::fs::write(fixture.source_path(), &changed)?;
    let error = fixture
        .runtime
        .discover_delete_cascade(&path, &target, limits)
        .await
        .expect_err("a stale snapshot refuses");
    assert!(
        matches!(
            error.downcast_ref::<rmc_runtime::EditSessionError>(),
            Some(rmc_runtime::EditSessionError::StaleSnapshot(_))
        ),
        "{error:#}"
    );
    assert_eq!(
        fixture.snapshot()?.graph_id(),
        graph,
        "nothing was rebuilt or published"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.source_path())?,
        changed,
        "nothing was written"
    );
    assert!(!path.join("Cargo.lock").exists());
    Ok(())
}
