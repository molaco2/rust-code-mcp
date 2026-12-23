//! Provider-reported usage for one embedding run.
//!
//! Honesty rule: every field here is either counted client-side (requests,
//! inputs, estimated tokens) or copied from what the provider actually
//! returned. Token and cost fields stay `None` when the provider omitted
//! them; a cost is never derived from token estimates.

use rmc_engine_embedding_types::Embedding;

/// Aggregated provider usage for one embedding call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EmbeddingProviderUsage {
    /// Requests issued to the provider (including retries).
    pub request_count: u64,
    /// Inputs sent across those requests.
    pub input_count: u64,
    /// Client-side token estimate for those inputs, not a provider number.
    pub estimated_tokens: u64,
    /// Responses that carried a non-empty provider `usage` object.
    pub usage_sample_count: u64,
    /// Provider-reported prompt tokens, summed over reporting responses.
    pub prompt_tokens: Option<u64>,
    /// Provider-reported total tokens, summed over reporting responses.
    pub total_tokens: Option<u64>,
    /// Provider-reported cost, summed over reporting responses.
    pub cost: Option<f64>,
    /// Responses that reported a cost.
    pub cost_sample_count: u64,
}

impl EmbeddingProviderUsage {
    /// Sum another run's usage into this one. Absent values stay absent.
    pub fn merge(&mut self, other: &Self) {
        self.request_count = self.request_count.saturating_add(other.request_count);
        self.input_count = self.input_count.saturating_add(other.input_count);
        self.estimated_tokens = self.estimated_tokens.saturating_add(other.estimated_tokens);
        self.usage_sample_count = self
            .usage_sample_count
            .saturating_add(other.usage_sample_count);
        self.prompt_tokens = sum_reported(self.prompt_tokens, other.prompt_tokens);
        self.total_tokens = sum_reported(self.total_tokens, other.total_tokens);
        self.cost = match (self.cost, other.cost) {
            (Some(left), Some(right)) => Some(left + right),
            (Some(left), None) => Some(left),
            (None, right) => right,
        };
        self.cost_sample_count = self
            .cost_sample_count
            .saturating_add(other.cost_sample_count);
    }
}

fn sum_reported(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        (Some(left), None) => Some(left),
        (None, right) => right,
    }
}

/// Embeddings plus the provider usage that producing them reported.
///
/// Local backends spend no provider money and return `provider_usage: None`.
#[derive(Debug, Clone, Default)]
pub struct EmbeddingRun {
    pub embeddings: Vec<Embedding>,
    pub provider_usage: Option<EmbeddingProviderUsage>,
}

impl EmbeddingRun {
    /// A run from a backend that reports no provider usage.
    pub fn local(embeddings: Vec<Embedding>) -> Self {
        Self {
            embeddings,
            provider_usage: None,
        }
    }
}

#[cfg(test)]
#[path = "../tests/provider_usage_tests.rs"]
mod tests;
