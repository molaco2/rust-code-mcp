use super::*;

#[test]
fn merge_sums_counts_and_reported_tokens() {
    let mut total = EmbeddingProviderUsage {
        request_count: 2,
        input_count: 64,
        estimated_tokens: 900,
        usage_sample_count: 2,
        prompt_tokens: Some(880),
        total_tokens: Some(880),
        cost: Some(0.002),
        cost_sample_count: 2,
    };
    total.merge(&EmbeddingProviderUsage {
        request_count: 1,
        input_count: 8,
        estimated_tokens: 100,
        usage_sample_count: 1,
        prompt_tokens: Some(96),
        total_tokens: Some(96),
        cost: Some(0.001),
        cost_sample_count: 1,
    });

    assert_eq!(total.request_count, 3);
    assert_eq!(total.input_count, 72);
    assert_eq!(total.estimated_tokens, 1000);
    assert_eq!(total.usage_sample_count, 3);
    assert_eq!(total.prompt_tokens, Some(976));
    assert_eq!(total.total_tokens, Some(976));
    assert_eq!(total.cost_sample_count, 3);
    assert!((total.cost.unwrap() - 0.003).abs() < 1e-9);
}

#[test]
fn merge_keeps_unreported_fields_absent() {
    let mut total = EmbeddingProviderUsage {
        request_count: 1,
        input_count: 4,
        estimated_tokens: 40,
        usage_sample_count: 0,
        prompt_tokens: None,
        total_tokens: None,
        cost: None,
        cost_sample_count: 0,
    };
    total.merge(&EmbeddingProviderUsage {
        request_count: 1,
        input_count: 4,
        estimated_tokens: 40,
        usage_sample_count: 0,
        prompt_tokens: None,
        total_tokens: None,
        cost: None,
        cost_sample_count: 0,
    });

    assert_eq!(total.request_count, 2);
    assert_eq!(total.prompt_tokens, None);
    assert_eq!(total.total_tokens, None);
    assert_eq!(total.cost, None, "cost is never invented from estimates");
}

#[test]
fn merge_adopts_a_later_reported_value() {
    let mut total = EmbeddingProviderUsage {
        request_count: 1,
        usage_sample_count: 0,
        ..EmbeddingProviderUsage::default()
    };
    total.merge(&EmbeddingProviderUsage {
        request_count: 1,
        usage_sample_count: 1,
        prompt_tokens: Some(12),
        cost: Some(0.5),
        cost_sample_count: 1,
        ..EmbeddingProviderUsage::default()
    });

    assert_eq!(total.prompt_tokens, Some(12));
    assert_eq!(total.total_tokens, None);
    assert_eq!(total.cost, Some(0.5));
    assert_eq!(total.cost_sample_count, 1);
}
