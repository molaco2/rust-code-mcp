use super::*;

#[test]
fn request_metrics_tracks_counts_and_latency() {
    let mut metrics = OpenRouterRequestMetrics::default();

    assert_eq!(metrics.start_request(), 1);
    metrics.record_request(Duration::from_millis(100), 4, 40, 4, 4096, false);
    metrics.record_retry();
    metrics.record_split();
    assert_eq!(metrics.start_request(), 2);
    metrics.record_request(Duration::from_millis(300), 2, 20, 0, 4096, true);

    assert_eq!(metrics.request_count, 2);
    assert_eq!(metrics.retry_count, 1);
    assert_eq!(metrics.split_count, 1);
    assert_eq!(metrics.failed_request_count, 1);
    assert_eq!(metrics.total_request_inputs, 6);
    assert_eq!(metrics.max_request_inputs, 4);
    assert_eq!(metrics.total_estimated_tokens, 60);
    assert_eq!(metrics.max_estimated_tokens, 40);
    assert_eq!(metrics.response_vector_count, 4);
    assert_eq!(metrics.response_dim, Some(4096));
    assert_eq!(metrics.min_latency, Some(Duration::from_millis(100)));
    assert_eq!(metrics.max_latency, Duration::from_millis(300));
    assert_eq!(metrics.avg_latency(), Duration::from_millis(200));
}

#[test]
fn records_provider_usage_without_inventing_cost() {
    let mut metrics = OpenRouterRequestMetrics::default();
    metrics.record_provider_usage(&ProviderUsage {
        prompt_tokens: Some(10),
        total_tokens: Some(10),
        cost: Some(0.001),
    });
    metrics.record_provider_usage(&ProviderUsage {
        prompt_tokens: Some(5),
        total_tokens: None,
        cost: None,
    });

    assert_eq!(metrics.provider_usage_samples, 2);
    assert_eq!(metrics.total_provider_prompt_tokens, Some(15));
    assert_eq!(metrics.total_provider_total_tokens, Some(10));
    assert_eq!(metrics.provider_cost_samples, 1);
    assert!((metrics.total_provider_cost.unwrap() - 0.001).abs() < f64::EPSILON);
}

#[test]
fn snapshot_reports_counts_without_provider_usage() {
    let mut metrics = OpenRouterRequestMetrics::default();
    metrics.start_request();
    metrics.record_request(Duration::from_millis(50), 3, 30, 3, 4096, false);

    let snapshot = metrics.provider_usage_snapshot();
    assert_eq!(snapshot.request_count, 1);
    assert_eq!(snapshot.input_count, 3);
    assert_eq!(snapshot.estimated_tokens, 30);
    assert_eq!(snapshot.usage_sample_count, 0);
    assert_eq!(snapshot.prompt_tokens, None);
    assert_eq!(snapshot.total_tokens, None);
    assert_eq!(snapshot.cost, None);
    assert_eq!(snapshot.cost_sample_count, 0);
}

#[test]
fn snapshot_carries_reported_tokens_and_cost() {
    let mut metrics = OpenRouterRequestMetrics::default();
    metrics.start_request();
    metrics.record_request(Duration::from_millis(50), 2, 20, 2, 4096, false);
    metrics.record_provider_usage(&ProviderUsage {
        prompt_tokens: Some(18),
        total_tokens: Some(18),
        cost: Some(0.0004),
    });

    let snapshot = metrics.provider_usage_snapshot();
    assert_eq!(snapshot.usage_sample_count, 1);
    assert_eq!(snapshot.prompt_tokens, Some(18));
    assert_eq!(snapshot.total_tokens, Some(18));
    assert_eq!(snapshot.cost, Some(0.0004));
    assert_eq!(snapshot.cost_sample_count, 1);
}
