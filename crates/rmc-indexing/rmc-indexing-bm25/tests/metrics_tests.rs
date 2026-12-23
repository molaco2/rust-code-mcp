use super::*;

#[test]
fn test_metrics_creation() {
    let metrics = IndexingMetrics::new();
    assert_eq!(metrics.total_files, 0);
    assert_eq!(metrics.throughput(), 0.0);
}

#[test]
fn test_throughput_calculation() {
    let mut metrics = IndexingMetrics::new();
    metrics.indexed_files = 100;
    metrics.total_duration = Duration::from_secs(10);

    assert_eq!(metrics.throughput(), 10.0);
}

#[test]
fn test_percentile_calculation() {
    let mut metrics = IndexingMetrics::new();
    metrics.file_latencies = vec![
        Duration::from_millis(10),
        Duration::from_millis(20),
        Duration::from_millis(30),
        Duration::from_millis(40),
        Duration::from_millis(50),
    ];

    assert_eq!(metrics.p50(), Duration::from_millis(30));
    assert_eq!(metrics.p95(), Duration::from_millis(50));
}

#[test]
fn test_error_tracking() {
    let mut metrics = IndexingMetrics::new();
    metrics.total_files = 100;

    metrics.record_error("parse_error".to_string());
    metrics.record_error("parse_error".to_string());
    metrics.record_error("io_error".to_string());

    assert_eq!(metrics.error_count, 3);
    assert_eq!(metrics.error_rate(), 0.03);
    assert_eq!(metrics.errors_by_type.get("parse_error"), Some(&2));
    assert_eq!(metrics.errors_by_type.get("io_error"), Some(&1));
}
