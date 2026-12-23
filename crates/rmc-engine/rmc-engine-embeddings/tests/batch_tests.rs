
use super::*;
use crate::config::OpenRouterEncodingFormat;

#[test]
fn sorts_openrouter_inputs_by_token_length_then_original_index() {
    let mut inputs = vec![
        openrouter_input(2, "c", 4),
        openrouter_input(0, "a", 8),
        openrouter_input(1, "b", 4),
    ];

    sort_openrouter_inputs(&mut inputs);

    let original_indices: Vec<usize> = inputs.iter().map(|input| input.original_index).collect();
    assert_eq!(original_indices, vec![1, 2, 0]);
}

#[test]
fn plans_openrouter_batches_by_input_count() {
    let batches = plan_remote_input_batches(
        vec!["a", "b", "c", "d", "e"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        vec![1, 1, 1, 1, 1],
        test_config(2, 100, 4),
    );

    let batch_lens: Vec<usize> = batches.iter().map(OpenRouterInputBatch::len).collect();
    assert_eq!(batch_lens, vec![2, 2, 1]);
}

#[test]
fn plans_openrouter_batches_by_padded_token_budget() {
    let batches = plan_remote_input_batches(
        vec!["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        vec![4, 4, 8, 8],
        test_config(4, 16, 4),
    );

    let batch_lens: Vec<usize> = batches.iter().map(OpenRouterInputBatch::len).collect();
    let padded_tokens: Vec<usize> = batches
        .iter()
        .map(OpenRouterInputBatch::padded_tokens)
        .collect();

    assert_eq!(batch_lens, vec![2, 2]);
    assert_eq!(padded_tokens, vec![8, 16]);
}

#[test]
fn plans_openrouter_oversize_input_as_single_batch() {
    let batches = plan_remote_input_batches(
        vec!["oversize", "small"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        vec![32, 2],
        test_config(4, 16, 4),
    );

    assert!(batches.iter().any(|batch| {
        batch.len() == 1 && batch.inputs[0].original_index == 0 && batch.inputs[0].token_len == 32
    }));
}

#[test]
fn openrouter_planner_keeps_original_indices_for_order_restoration() {
    let batches = plan_remote_input_batches(
        vec!["third", "first", "second"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        vec![9, 3, 6],
        test_config(8, 100, 4),
    );
    let pairs: Vec<(usize, Embedding)> = batches
        .into_iter()
        .flat_map(|batch| batch.inputs)
        .map(|input| (input.original_index, vec![input.original_index as f32]))
        .collect();

    let restored = restore_original_embedding_order(3, pairs).unwrap();

    assert_eq!(restored, vec![vec![0.0], vec![1.0], vec![2.0]]);
}

#[test]
fn openrouter_planner_benchmark_shape_targets_fewer_requests() {
    let text_count = 2084;
    let batches = plan_remote_input_batches(
        (0..text_count).map(|idx| format!("chunk {idx}")).collect(),
        vec![300; text_count],
        test_config(128, 131_072, 4),
    );

    assert!(
        (8..=20).contains(&batches.len()),
        "expected 8-20 batches, got {}",
        batches.len()
    );
}

#[test]
fn fallback_token_estimate_is_deterministic_and_nonzero() {
    assert_eq!(fallback_token_estimate(""), 1);
    assert_eq!(fallback_token_estimate("abcd"), 1);
    assert_eq!(fallback_token_estimate("abcde"), 2);
}

fn openrouter_input(original_index: usize, text: &str, token_len: usize) -> OpenRouterInput {
    OpenRouterInput {
        original_index,
        text: text.to_string(),
        token_len,
    }
}

fn test_config(
    max_batch_inputs: usize,
    max_batch_tokens: usize,
    concurrency: usize,
) -> OpenRouterRuntimeConfig {
    OpenRouterRuntimeConfig {
        max_batch_inputs,
        max_batch_tokens,
        concurrency,
        encoding_format: OpenRouterEncodingFormat::Float,
        provider: None,
    }
}
