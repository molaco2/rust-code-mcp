use super::*;

#[tokio::test]
async fn health_status_reports_missing_snapshot_for_fresh_directory() {
    let temp = tempfile::TempDir::new().unwrap();
    let runtime = crate::test_support::test_runtime();
    let admitted = runtime.admit_workspace(temp.path()).unwrap();
    let health = workspace_health_status(Some((&admitted, temp.path())), None, &runtime)
        .await
        .expect("workspace_health_status ok");
    let json = serde_json::to_value(&health).expect("serialize health");
    assert_eq!(json["snapshot_state"], "missing");
    assert_eq!(json["bm25_state"], "missing");
    // M-073 / H-107: structured health names the active embed profile being assessed.
    assert_eq!(json["embedding_profile"], "local-cpu-small", "{json}");
}

/// A full read-admission queue is a stable, retryable refusal, not an internal error.
#[tokio::test]
async fn health_status_refuses_retryably_when_the_read_queue_is_full() {
    use std::sync::Arc;
    use std::time::Duration;
    let temp = tempfile::TempDir::new().unwrap();
    let runtime = crate::test_support::test_runtime();
    let workspace = runtime.admit_workspace(temp.path()).unwrap();
    let locks = runtime.workspace_locks().clone();
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    // Occupy the workspace's admission, then fill the queue behind it.
    let mut readers = Vec::new();
    let total = rmc_runtime::WORKSPACE_READ_LIMIT + rmc_runtime::READ_ADMISSION_QUEUE_LIMIT;
    for _ in 0..total {
        let guard = locks.lock_shared_root(&workspace, temp.path()).await;
        let hold = Arc::clone(&hold);
        readers.push(tokio::spawn(async move {
            guard
                .run_read(move |_guard| async move { drop(hold.acquire().await) })
                .await
        }));
    }
    tokio::time::timeout(
        Duration::from_secs(30),
        locks.await_contention(rmc_runtime::READ_ADMISSION_QUEUE_LIMIT),
    )
    .await
    .expect("the queue fills");
    let error = workspace_health_status(Some((&workspace, temp.path())), None, &runtime)
        .await
        .expect_err("a full queue refuses");
    assert_eq!(
        error.code,
        rmcp::model::ErrorCode::INVALID_PARAMS,
        "{error:?}"
    );
    assert_ne!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    let data = error.data.expect("structured refusal");
    assert_eq!(data["kind"], crate::response::READ_QUEUE_FULL_KIND);
    assert_eq!(data["retryable"], true);
    assert_eq!(data["queue_limit"], rmc_runtime::READ_ADMISSION_QUEUE_LIMIT);
    hold.add_permits(total);
    for reader in readers {
        tokio::time::timeout(Duration::from_secs(30), reader)
            .await
            .expect("reader finishes")
            .unwrap()
            .unwrap();
    }
}

#[test]
fn overall_is_healthy_when_bm25_and_semantic_ready_even_if_merkle_degraded() {
    let mut health = HealthStatus {
        overall: Status::Degraded,
        bm25: ComponentHealth::healthy("BM25 search operational", Some(1)),
        semantic: None,
    };
    let report = ReadinessReport {
        profile: "local-cpu-small".to_string(),
        snapshot_state: "fresh",
        bm25_state: "fresh",
        embedded_items: 7,
        total_eligible_items: 7,
        bm25_available: true,
        diagnostics: Vec::new(),
    };
    health.semantic = Some(semantic_component(&report));

    assert_eq!(
        effective_overall_status(&health, Some(&report)),
        Status::Healthy
    );
}

#[test]
fn semantic_component_empty_cache_names_profile_and_prepare_action() {
    // Fresh hypergraph with an empty per-profile cache: the degraded message must name
    // the active profile, state coverage, and give the exact copy-pasteable remedy.
    let report = ReadinessReport {
        profile: "local-cpu-small".to_string(),
        snapshot_state: "fresh",
        bm25_state: "missing",
        embedded_items: 0,
        total_eligible_items: 9,
        bm25_available: false,
        diagnostics: Vec::new(),
    };
    let component = semantic_component(&report);
    assert_eq!(component.status, Status::Degraded);
    assert!(
        component.message.contains("local-cpu-small"),
        "{}",
        component.message
    );
    assert!(
        component.message.contains(
            "workspace(action=\"prepare\", embed_items=true, embedding_profile=\"local-cpu-small\")"
        ),
        "{}",
        component.message
    );
    assert!(component.message.contains("0 / 9"), "{}", component.message);
}

#[test]
fn overall_is_not_healthy_when_bm25_index_is_stale() {
    let mut health = HealthStatus {
        overall: Status::Healthy,
        bm25: ComponentHealth::healthy("BM25 search operational", Some(1)),
        semantic: None,
    };
    let report = ReadinessReport {
        profile: "local-cpu-small".to_string(),
        snapshot_state: "fresh",
        bm25_state: "stale",
        embedded_items: 7,
        total_eligible_items: 7,
        bm25_available: true,
        diagnostics: Vec::new(),
    };
    let component =
        bm25_staleness_override(&report).expect("stale BM25 must downgrade the component");
    assert_eq!(component.status, Status::Degraded);
    assert!(
        component
            .message
            .contains("workspace(action=\"prepare\", force_rebuild=true)"),
        "{}",
        component.message
    );
    health.bm25 = component;
    health.semantic = Some(semantic_component(&report));

    assert_ne!(
        effective_overall_status(&health, Some(&report)),
        Status::Healthy
    );
}

#[test]
fn stale_bm25_sync_hint_names_knob_only_when_stale_and_sync_disabled() {
    let hint = stale_bm25_sync_hint("stale", false)
        .expect("stale BM25 with sync disabled must produce a hint");
    assert!(hint.contains(BACKGROUND_SYNC_ENV), "{}", hint);
    assert!(hint.contains("workspace(action=\"prepare\")"), "{}", hint);
    assert!(stale_bm25_sync_hint("stale", true).is_none());
    assert!(stale_bm25_sync_hint("fresh", false).is_none());
    assert!(stale_bm25_sync_hint("missing", false).is_none());
}

#[test]
fn bm25_staleness_override_leaves_fresh_and_missing_alone() {
    let mut report = ReadinessReport {
        profile: "local-cpu-small".to_string(),
        snapshot_state: "fresh",
        bm25_state: "fresh",
        embedded_items: 7,
        total_eligible_items: 7,
        bm25_available: true,
        diagnostics: Vec::new(),
    };
    assert!(bm25_staleness_override(&report).is_none());
    report.bm25_state = "missing";
    report.bm25_available = false;
    assert!(bm25_staleness_override(&report).is_none());
}

#[test]
fn overall_is_unhealthy_when_bm25_and_semantic_are_both_unavailable() {
    let mut health = HealthStatus {
        overall: Status::Degraded,
        bm25: ComponentHealth::degraded("BM25 search not configured"),
        semantic: None,
    };
    let report = ReadinessReport {
        profile: "local-cpu-small".to_string(),
        snapshot_state: "missing",
        bm25_state: "missing",
        embedded_items: 0,
        total_eligible_items: 0,
        bm25_available: false,
        diagnostics: Vec::new(),
    };
    health.semantic = Some(semantic_component(&report));

    assert_eq!(
        effective_overall_status(&health, Some(&report)),
        Status::Unhealthy
    );
}
