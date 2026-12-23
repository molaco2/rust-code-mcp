use super::*;
use crate::readiness::{ReadinessEvidence, SessionSource, assess};
use rmc_runtime_search::test_support::EvidenceFixture;

#[tokio::test]
async fn foreign_registry_evidence_is_refused_before_observation() {
    let fixture = EvidenceFixture::new();
    let runtime = RuntimeState::standalone_legacy_cargo(
        ArtifactRoot::open(fixture._artifacts.path()).unwrap(),
    )
    .unwrap();
    let foreign = crate::WorkspaceLockRegistry::new();
    let guard = foreign
        .lock_shared_root(&fixture.store.workspace(), fixture.workspace.path())
        .await;
    let before = rmc_graph_store::store_read_counts();
    let error = ReadinessEvidence::observe(
        &runtime,
        &guard,
        SessionSource::Observe,
        Some(&fixture.paths),
    )
    .err()
    .expect("foreign guard refused");
    assert_eq!(
        error.downcast_ref::<crate::WorkspaceLockError>(),
        Some(&crate::WorkspaceLockError::WrongRegistry)
    );
    assert_eq!(
        rmc_graph_store::store_read_counts(),
        before,
        "refusal precedes store reads"
    );
    drop(guard);
    let own = runtime
        .workspace_locks()
        .lock_shared_root(&fixture.store.workspace(), fixture.workspace.path())
        .await;
    let evidence =
        ReadinessEvidence::observe(&runtime, &own, SessionSource::Observe, None).unwrap();
    assert!(
        assess(&evidence, &fixture.backend).is_fresh(),
        "runtime-owned guards still observe readiness"
    );
}
