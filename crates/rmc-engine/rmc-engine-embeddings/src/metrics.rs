//! Request metrics aggregation and logging for the OpenRouter embeddings client.

use crate::provider_usage::EmbeddingProviderUsage;
use crate::response::ProviderUsage;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub(crate) struct OpenRouterRequestMetrics {
    pub(crate) request_count: usize,
    pub(crate) retry_count: usize,
    pub(crate) split_count: usize,
    pub(crate) failed_request_count: usize,
    pub(crate) total_latency: Duration,
    pub(crate) min_latency: Option<Duration>,
    pub(crate) max_latency: Duration,
    pub(crate) total_request_inputs: usize,
    pub(crate) max_request_inputs: usize,
    pub(crate) total_estimated_tokens: usize,
    pub(crate) max_estimated_tokens: usize,
    pub(crate) response_vector_count: usize,
    pub(crate) response_dim: Option<usize>,
    /// Responses that carried a non-empty provider `usage` object.
    pub(crate) provider_usage_samples: usize,
    /// `None` until a response actually reported the field; never estimated.
    pub(crate) total_provider_prompt_tokens: Option<u64>,
    pub(crate) total_provider_total_tokens: Option<u64>,
    pub(crate) provider_cost_samples: usize,
    pub(crate) total_provider_cost: Option<f64>,
}

pub(crate) type OpenRouterMetricsHandle = Arc<Mutex<OpenRouterRequestMetrics>>;

impl OpenRouterRequestMetrics {
    pub(crate) fn start_request(&mut self) -> usize {
        self.request_count += 1;
        self.request_count
    }

    pub(crate) fn record_request(
        &mut self,
        latency: Duration,
        input_count: usize,
        estimated_tokens: usize,
        response_vectors: usize,
        response_dim: usize,
        failed: bool,
    ) {
        self.total_latency += latency;
        self.min_latency = Some(
            self.min_latency
                .map(|min_latency| min_latency.min(latency))
                .unwrap_or(latency),
        );
        self.max_latency = self.max_latency.max(latency);
        self.total_request_inputs += input_count;
        self.max_request_inputs = self.max_request_inputs.max(input_count);
        self.total_estimated_tokens += estimated_tokens;
        self.max_estimated_tokens = self.max_estimated_tokens.max(estimated_tokens);
        self.response_vector_count += response_vectors;
        if response_vectors > 0 {
            self.response_dim = Some(response_dim);
        }
        if failed {
            self.failed_request_count += 1;
        }
    }

    pub(crate) fn record_retry(&mut self) {
        self.retry_count += 1;
    }

    pub(crate) fn record_split(&mut self) {
        self.split_count += 1;
    }

    /// Record provider-reported usage when present. Does not invent cost.
    pub(crate) fn record_provider_usage(&mut self, usage: &ProviderUsage) {
        self.provider_usage_samples += 1;
        if let Some(tokens) = usage.prompt_tokens {
            self.total_provider_prompt_tokens = Some(
                self.total_provider_prompt_tokens
                    .unwrap_or(0)
                    .saturating_add(tokens),
            );
        }
        if let Some(tokens) = usage.total_tokens {
            self.total_provider_total_tokens = Some(
                self.total_provider_total_tokens
                    .unwrap_or(0)
                    .saturating_add(tokens),
            );
        }
        if let Some(cost) = usage.cost {
            self.provider_cost_samples += 1;
            self.total_provider_cost = Some(self.total_provider_cost.unwrap_or(0.0) + cost);
        }
    }

    /// Public snapshot of what this run counted and what the provider
    /// reported. Unreported provider fields stay `None`.
    pub(crate) fn provider_usage_snapshot(&self) -> EmbeddingProviderUsage {
        EmbeddingProviderUsage {
            request_count: self.request_count as u64,
            input_count: self.total_request_inputs as u64,
            estimated_tokens: self.total_estimated_tokens as u64,
            usage_sample_count: self.provider_usage_samples as u64,
            prompt_tokens: self.total_provider_prompt_tokens,
            total_tokens: self.total_provider_total_tokens,
            cost: self.total_provider_cost,
            cost_sample_count: self.provider_cost_samples as u64,
        }
    }

    pub(crate) fn avg_latency(&self) -> Duration {
        if self.request_count == 0 {
            Duration::ZERO
        } else {
            self.total_latency / self.request_count as u32
        }
    }
}

pub(crate) fn log_openrouter_request_metrics(
    metrics: &OpenRouterRequestMetrics,
    elapsed: Duration,
    embedding_count: usize,
) {
    let min_latency = metrics.min_latency.unwrap_or(Duration::ZERO);
    let avg_latency = metrics.avg_latency();
    let padded_tokens_per_sec = if elapsed.is_zero() {
        0.0
    } else {
        metrics.total_estimated_tokens as f64 / elapsed.as_secs_f64()
    };

    tracing::info!(
        openrouter_request_count = metrics.request_count,
        openrouter_retry_count = metrics.retry_count,
        openrouter_split_count = metrics.split_count,
        openrouter_failed_request_count = metrics.failed_request_count,
        openrouter_total_request_latency_secs = metrics.total_latency.as_secs_f64(),
        openrouter_min_request_latency_secs = min_latency.as_secs_f64(),
        openrouter_avg_request_latency_secs = avg_latency.as_secs_f64(),
        openrouter_max_request_latency_secs = metrics.max_latency.as_secs_f64(),
        openrouter_total_request_inputs = metrics.total_request_inputs,
        openrouter_max_request_inputs = metrics.max_request_inputs,
        openrouter_total_estimated_tokens = metrics.total_estimated_tokens,
        openrouter_max_estimated_tokens = metrics.max_estimated_tokens,
        openrouter_provider_usage_samples = metrics.provider_usage_samples,
        openrouter_provider_prompt_tokens = metrics.total_provider_prompt_tokens.unwrap_or(0),
        openrouter_provider_total_tokens = metrics.total_provider_total_tokens.unwrap_or(0),
        openrouter_provider_cost_samples = metrics.provider_cost_samples,
        openrouter_provider_cost_sum = metrics.total_provider_cost.unwrap_or(0.0),
        openrouter_response_vector_count = metrics.response_vector_count,
        openrouter_response_dim = metrics.response_dim.unwrap_or(0),
        openrouter_embedding_count = embedding_count,
        openrouter_elapsed_secs = elapsed.as_secs_f64(),
        openrouter_padded_tokens_per_sec = padded_tokens_per_sec,
        "OpenRouter embedding request metrics"
    );
}

#[cfg(test)]
#[path = "../tests/metrics_tests.rs"]
mod tests;
