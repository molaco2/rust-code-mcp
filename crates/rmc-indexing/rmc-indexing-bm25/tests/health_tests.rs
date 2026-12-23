
use super::*;

#[test]
fn test_component_health_constructors() {
    let healthy = ComponentHealth::healthy("All good", Some(50));
    assert_eq!(healthy.status, Status::Healthy);
    assert_eq!(healthy.latency_ms, Some(50));

    let degraded = ComponentHealth::degraded("Some issues");
    assert_eq!(degraded.status, Status::Degraded);
    assert_eq!(degraded.latency_ms, None);

    let unhealthy = ComponentHealth::unhealthy("Critical error");
    assert_eq!(unhealthy.status, Status::Unhealthy);
}

#[test]
fn test_overall_status_calculation() {
    let monitor = HealthMonitor { bm25: None };

    // All healthy
    let all_healthy = monitor.calculate_overall_status(&ComponentHealth::healthy("ok", None));
    assert_eq!(all_healthy, Status::Healthy);

    // One degraded
    let one_degraded = monitor.calculate_overall_status(&ComponentHealth::degraded("issues"));
    assert_eq!(one_degraded, Status::Degraded);

    // BM25 down
    let bm25_down = monitor.calculate_overall_status(&ComponentHealth::unhealthy("down"));
    assert_eq!(bm25_down, Status::Unhealthy);
}

#[test]
fn test_health_status_serialization() {
    let status = HealthStatus {
        overall: Status::Healthy,
        bm25: ComponentHealth::healthy("BM25 operational", Some(15)),
        semantic: None,
    };

    let json = serde_json::to_string_pretty(&status).unwrap();
    assert!(json.contains("\"overall\": \"healthy\""));
    assert!(json.contains("\"latency_ms\": 15"));
}
