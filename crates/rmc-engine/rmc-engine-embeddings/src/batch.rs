//! Batch planning, per-input bookkeeping, and order-restoration helpers for the
//! OpenRouter embeddings backend.

use crate::Embedding;
use crate::batching::{BatchPlan as OpenRouterBatchPlan, plan_batches};
use crate::config::OpenRouterRuntimeConfig;

#[derive(Debug)]
pub(crate) enum OpenRouterBatchError {
    PayloadTooLarge(String),
    Fatal(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenRouterInput {
    pub(crate) original_index: usize,
    pub(crate) text: String,
    pub(crate) token_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenRouterInputBatch {
    pub(crate) inputs: Vec<OpenRouterInput>,
}

impl OpenRouterInputBatch {
    pub(crate) fn texts(&self) -> Vec<String> {
        self.inputs.iter().map(|input| input.text.clone()).collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.inputs.len()
    }

    pub(crate) fn max_token_len(&self) -> usize {
        self.inputs
            .iter()
            .map(|input| input.token_len)
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn padded_tokens(&self) -> usize {
        self.len() * self.max_token_len()
    }

    pub(crate) fn split_at(self, mid: usize) -> (Self, Self) {
        let right = self.inputs[mid..].to_vec();
        let left = self.inputs[..mid].to_vec();
        (Self { inputs: left }, Self { inputs: right })
    }
}

pub(crate) fn plan_remote_input_batches(
    texts: Vec<String>,
    token_lengths: Vec<usize>,
    config: OpenRouterRuntimeConfig,
) -> Vec<OpenRouterInputBatch> {
    assert_eq!(
        texts.len(),
        token_lengths.len(),
        "OpenRouter planner requires one token length per text"
    );

    let mut inputs: Vec<OpenRouterInput> = texts
        .into_iter()
        .zip(token_lengths)
        .enumerate()
        .map(|(original_index, (text, token_len))| OpenRouterInput {
            original_index,
            text,
            token_len: token_len.max(1),
        })
        .collect();

    sort_openrouter_inputs(&mut inputs);
    plan_openrouter_batches(&inputs, config)
        .into_iter()
        .map(|plan| OpenRouterInputBatch {
            inputs: inputs[plan.start..plan.end].to_vec(),
        })
        .collect()
}

pub(crate) fn sort_openrouter_inputs(inputs: &mut [OpenRouterInput]) {
    inputs.sort_by_key(|input| (input.token_len, input.original_index));
}

fn plan_openrouter_batches(
    inputs: &[OpenRouterInput],
    config: OpenRouterRuntimeConfig,
) -> Vec<OpenRouterBatchPlan> {
    plan_batches(
        inputs,
        config.max_batch_inputs,
        config.max_batch_tokens,
        |input| input.token_len,
    )
}

pub(crate) fn fallback_token_estimate(text: &str) -> usize {
    text.len().div_ceil(4).max(1)
}

pub(crate) fn restore_original_embedding_order(
    expected_count: usize,
    embeddings: Vec<(usize, Embedding)>,
) -> Result<Vec<Embedding>, String> {
    let mut output: Vec<Option<Embedding>> = vec![None; expected_count];
    for (original_index, embedding) in embeddings {
        if original_index >= expected_count {
            return Err(format!(
                "OpenRouter embedding result had out-of-range original index {} for {} inputs",
                original_index, expected_count
            ));
        }
        output[original_index] = Some(embedding);
    }

    output
        .into_iter()
        .enumerate()
        .map(|(idx, maybe)| {
            maybe.ok_or_else(|| format!("OpenRouter embedding result omitted original index {idx}"))
        })
        .collect()
}

#[cfg(test)]
#[path = "../tests/batch_tests.rs"]
mod tests;
