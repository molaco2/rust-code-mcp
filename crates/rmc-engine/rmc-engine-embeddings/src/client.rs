//! HTTP orchestration and the `OpenRouterEmbedder` embedder type.

use crate::batch::{
    OpenRouterBatchError, OpenRouterInputBatch, fallback_token_estimate, plan_remote_input_batches,
    restore_original_embedding_order,
};
use crate::config::{
    ApiKey, BASE_URL_ENV, DEFAULT_BASE_URL, OpenRouterEncodingFormat, OpenRouterRuntimeConfig,
    resolve_api_key, resolve_openrouter_runtime_config, resolve_remote_auth,
};
use crate::metrics::{
    OpenRouterMetricsHandle, OpenRouterRequestMetrics, log_openrouter_request_metrics,
};
use crate::provider_usage::{EmbeddingProviderUsage, EmbeddingRun};
use crate::request::EmbeddingRequest;
use crate::response::parse_embeddings_response;
use crate::retry::{
    MAX_RETRIES, body_snippet, is_payload_too_large, is_retryable_reqwest_error,
    is_retryable_status, sleep_for_retry,
};
use crate::{Embedding, EmbeddingError, EmbeddingTokenCounter};
use futures::stream::{self, StreamExt};
use rmc_engine_embedding_types::{
    DimensionWirePolicy, EmbeddingBackend, EmbeddingRuntime, EncodingFormat, QueryPolicy,
};
use std::collections::VecDeque;
use std::env::VarError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) struct OpenRouterEmbedder {
    client: reqwest::Client,
    api_key: Option<ApiKey>,
    base_url: String,
    model: String,
    dim: usize,
    query_policy: QueryPolicy,
    dimensions_policy: DimensionWirePolicy,
    encoding_format: EncodingFormat,
    send_provider_prefs: bool,
    provider_label: &'static str,
    config: OpenRouterRuntimeConfig,
    token_counter: Option<EmbeddingTokenCounter>,
}

impl OpenRouterEmbedder {
    pub(crate) fn new(backend: &EmbeddingBackend) -> Result<Self, EmbeddingError> {
        Self::new_with_env(backend, |key| std::env::var(key))
    }

    fn new_with_env<F>(backend: &EmbeddingBackend, mut get_var: F) -> Result<Self, EmbeddingError>
    where
        F: FnMut(&str) -> Result<String, VarError>,
    {
        let (send_provider_prefs, provider_label) = match backend.runtime {
            EmbeddingRuntime::OpenRouter => (true, "OpenRouter"),
            EmbeddingRuntime::OpenAiCompatible => (false, "OpenAI-compatible"),
            _ => {
                return Err(EmbeddingError::model_init(format!(
                    "embedding profile `{}` is not a remote HTTP profile",
                    backend.profile.name()
                )));
            }
        };
        let config = resolve_openrouter_runtime_config(&mut get_var);
        let spec = backend.remote_spec();
        let spec_url = spec
            .and_then(|s| s.endpoint.as_ref())
            .map(|e| e.as_str().to_owned());
        let base_url = if send_provider_prefs {
            get_var(BASE_URL_ENV)
                .ok()
                .filter(|u| !u.trim().is_empty())
                .or(spec_url)
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
        } else {
            spec_url.ok_or_else(|| {
                EmbeddingError::model_init(format!(
                    "embedding profile `{}` requires an endpoint URL",
                    backend.profile.name()
                ))
            })?
        };
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        let api_key = match spec {
            Some(spec) => resolve_remote_auth(&spec.auth, &mut get_var)?,
            None => Some(ApiKey::new(resolve_api_key(&mut get_var)?)),
        };
        let dimensions_policy = spec.map_or(DimensionWirePolicy::Send, |s| s.dimensions);
        let default_encoding = if send_provider_prefs {
            match config.encoding_format {
                OpenRouterEncodingFormat::Float => EncodingFormat::Float,
                OpenRouterEncodingFormat::Base64 => EncodingFormat::Base64,
            }
        } else {
            EncodingFormat::Omit
        };
        let encoding_format = spec
            .and_then(|s| s.encoding_format)
            .unwrap_or(default_encoding);
        let model = backend.model_id().to_string();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| EmbeddingError::model_init(e.to_string()))?;
        let token_counter = match EmbeddingTokenCounter::from_backend(backend) {
            Ok(counter) if counter.is_local_estimate() => {
                tracing::info!(
                    max_len = counter.max_len(),
                    profile = backend.profile.name(),
                    "{provider_label} using local cl100k-style token estimate (no HuggingFace tokenizer HTTP)"
                );
                Some(counter)
            }
            Ok(counter) => {
                tracing::info!(
                    max_len = counter.max_len(),
                    "{provider_label} token counter initialized"
                );
                Some(counter)
            }
            Err(_) if backend.tokenizer_model_id_opt().is_none() => {
                tracing::debug!(
                    profile = backend.profile.name(),
                    "{provider_label} profile has no tokenizer_model_id; remote batches will use text-length estimates"
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "{provider_label} token counter unavailable; remote batches will use text-length estimates"
                );
                None
            }
        };

        tracing::info!(
            max_batch_inputs = config.max_batch_inputs,
            max_batch_tokens = config.max_batch_tokens,
            concurrency = config.concurrency,
            encoding_format = encoding_format.as_wire_str().unwrap_or("omit"),
            provider_preferences = send_provider_prefs && config.provider.is_some(),
            "{provider_label} embedding runtime configured"
        );

        Ok(Self {
            client,
            api_key,
            base_url,
            model,
            dim: backend.dim(),
            query_policy: backend.profile.query_policy.clone(),
            dimensions_policy,
            encoding_format,
            send_provider_prefs,
            provider_label,
            config,
            token_counter,
        })
    }

    pub(crate) fn dim(&self) -> usize {
        self.dim
    }

    pub(crate) async fn embed_documents(
        &self,
        texts: Vec<String>,
    ) -> Result<EmbeddingRun, EmbeddingError> {
        let input_type = self.query_policy.input_types().map(|(doc, _)| doc);
        self.embed_with_split(texts, input_type).await
    }

    pub(crate) async fn embed_queries(
        &self,
        texts: Vec<String>,
    ) -> Result<EmbeddingRun, EmbeddingError> {
        let texts = if matches!(self.query_policy, QueryPolicy::InstructionPrefix(_)) {
            texts
                .iter()
                .map(|t| self.query_policy.format_query(t))
                .collect()
        } else {
            texts
        };
        let input_type = self.query_policy.input_types().map(|(_, query)| query);
        self.embed_with_split(texts, input_type).await
    }

    fn plan_remote_batches(&self, texts: Vec<String>) -> Vec<OpenRouterInputBatch> {
        let token_lengths = self.estimate_token_lengths(&texts);
        plan_remote_input_batches(texts, token_lengths, self.config)
    }

    fn estimate_token_lengths(&self, texts: &[String]) -> Vec<usize> {
        if let Some(counter) = self.token_counter.as_ref() {
            match counter.count_batch(texts) {
                Ok(lengths) => {
                    return lengths
                        .into_iter()
                        .map(|len| len.capped_tokens.max(1))
                        .collect();
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "OpenRouter token counting failed; remote batches will use text-length estimates"
                    );
                }
            }
        }

        texts
            .iter()
            .map(|text| fallback_token_estimate(text).max(1))
            .collect()
    }

    async fn embed_with_split(
        &self,
        texts: Vec<String>,
        input_type: Option<&str>,
    ) -> Result<EmbeddingRun, EmbeddingError> {
        if texts.is_empty() {
            // No request was issued, so the run spent nothing.
            return Ok(EmbeddingRun {
                embeddings: Vec::new(),
                provider_usage: Some(EmbeddingProviderUsage::default()),
            });
        }

        let expected_count = texts.len();
        let batches = self.plan_remote_batches(texts);
        let embed_start = Instant::now();
        let metrics = Arc::new(Mutex::new(OpenRouterRequestMetrics::default()));
        tracing::info!(
            inputs = expected_count,
            request_batches = batches.len(),
            concurrency = self.config.concurrency,
            max_batch_inputs = self.config.max_batch_inputs,
            max_batch_tokens = self.config.max_batch_tokens,
            "OpenRouter embedding request plan"
        );

        let mut request_stream = stream::iter(batches)
            .map(|batch| self.request_batch_with_split(batch, input_type, metrics.clone()))
            .buffer_unordered(self.config.concurrency);
        let mut ordered_embeddings = Vec::with_capacity(expected_count);

        while let Some(result) = request_stream.next().await {
            match result {
                Ok(mut embeddings) => ordered_embeddings.append(&mut embeddings),
                Err(OpenRouterBatchError::PayloadTooLarge(msg)) => {
                    log_openrouter_request_metrics(
                        &metrics.lock().unwrap(),
                        embed_start.elapsed(),
                        ordered_embeddings.len(),
                    );
                    return Err(EmbeddingError::embed_failed(format!(
                        "{} rejected a single embedding input as too large: {msg}",
                        self.provider_label
                    )));
                }
                Err(OpenRouterBatchError::Fatal(msg)) => {
                    log_openrouter_request_metrics(
                        &metrics.lock().unwrap(),
                        embed_start.elapsed(),
                        ordered_embeddings.len(),
                    );
                    return Err(EmbeddingError::embed_failed(msg));
                }
            }
        }

        let provider_usage = {
            let metrics = metrics.lock().unwrap();
            log_openrouter_request_metrics(
                &metrics,
                embed_start.elapsed(),
                ordered_embeddings.len(),
            );
            metrics.provider_usage_snapshot()
        };

        let embeddings = restore_original_embedding_order(expected_count, ordered_embeddings)
            .map_err(EmbeddingError::embed_failed)?;
        Ok(EmbeddingRun {
            embeddings,
            provider_usage: Some(provider_usage),
        })
    }

    async fn request_batch_with_split(
        &self,
        batch: OpenRouterInputBatch,
        input_type: Option<&str>,
        metrics: OpenRouterMetricsHandle,
    ) -> Result<Vec<(usize, Embedding)>, OpenRouterBatchError> {
        let mut ordered_embeddings = Vec::with_capacity(batch.len());
        let mut pending = VecDeque::from([batch]);

        while let Some(batch) = pending.pop_front() {
            let texts = batch.texts();
            let estimated_tokens = batch.padded_tokens();
            match self
                .request_batch(&texts, input_type, estimated_tokens, metrics.clone())
                .await
            {
                Ok(embeddings) => {
                    ordered_embeddings.extend(
                        batch
                            .inputs
                            .into_iter()
                            .zip(embeddings)
                            .map(|(input, embedding)| (input.original_index, embedding)),
                    );
                }
                Err(OpenRouterBatchError::PayloadTooLarge(msg)) if batch.len() > 1 => {
                    let batch_len = batch.len();
                    let (left, right) = batch.split_at(batch_len / 2);
                    metrics.lock().unwrap().record_split();
                    pending.push_front(right);
                    pending.push_front(left);
                    tracing::warn!(
                        batch_len,
                        "OpenRouter embedding batch was too large; splitting batch: {}",
                        msg
                    );
                }
                Err(err) => return Err(err),
            }
        }

        Ok(ordered_embeddings)
    }

    async fn request_batch(
        &self,
        texts: &[String],
        input_type: Option<&str>,
        estimated_tokens: usize,
        metrics: OpenRouterMetricsHandle,
    ) -> Result<Vec<Embedding>, OpenRouterBatchError> {
        let provider = if self.send_provider_prefs {
            self.config.provider.as_ref()
        } else {
            None
        };
        let request = EmbeddingRequest {
            model: &self.model,
            input: texts,
            encoding_format: self.encoding_format.as_wire_str(),
            dimensions: (self.dimensions_policy == DimensionWirePolicy::Send).then_some(self.dim),
            input_type,
            provider,
        };

        let mut last_retryable = None;
        for attempt in 0..=MAX_RETRIES {
            let request_index = metrics.lock().unwrap().start_request();
            let request_start = Instant::now();
            let mut req = self
                .client
                .post(&self.base_url)
                .header("Content-Type", "application/json")
                .json(&request);
            if let Some(api_key) = self.api_key.as_ref() {
                req = req.bearer_auth(api_key.as_str());
            }
            let response = req.send().await;

            match response {
                Ok(response) if response.status().is_success() => {
                    let status = response.status();
                    let body = response.text().await.map_err(|e| {
                        let latency = request_start.elapsed();
                        metrics.lock().unwrap().record_request(
                            latency,
                            texts.len(),
                            estimated_tokens,
                            0,
                            self.dim,
                            true,
                        );
                        tracing::debug!(
                            openrouter_request_index = request_index,
                            openrouter_retry_attempt = attempt,
                            openrouter_input_count = texts.len(),
                            openrouter_estimated_tokens = estimated_tokens,
                            openrouter_latency_secs = latency.as_secs_f64(),
                            http_status = status.as_u16(),
                            "OpenRouter embedding response body read failed"
                        );
                        OpenRouterBatchError::Fatal(format!(
                            "{} response body read failed after {status}: {e}",
                            self.provider_label
                        ))
                    })?;
                    let latency = request_start.elapsed();
                    let parsed = match parse_embeddings_response(&body, self.dim, texts.len()) {
                        Ok(parsed) => parsed,
                        Err(err) => {
                            metrics.lock().unwrap().record_request(
                                latency,
                                texts.len(),
                                estimated_tokens,
                                0,
                                self.dim,
                                true,
                            );
                            tracing::debug!(
                                openrouter_request_index = request_index,
                                openrouter_retry_attempt = attempt,
                                openrouter_input_count = texts.len(),
                                openrouter_estimated_tokens = estimated_tokens,
                                openrouter_latency_secs = latency.as_secs_f64(),
                                http_status = status.as_u16(),
                                "OpenRouter embedding response parse failed"
                            );
                            return Err(OpenRouterBatchError::Fatal(err));
                        }
                    };
                    {
                        let mut metrics = metrics.lock().unwrap();
                        metrics.record_request(
                            latency,
                            texts.len(),
                            estimated_tokens,
                            parsed.embeddings.len(),
                            self.dim,
                            false,
                        );
                        if let Some(usage) = parsed.usage.as_ref() {
                            metrics.record_provider_usage(usage);
                        }
                    }
                    tracing::debug!(
                        openrouter_request_index = request_index,
                        openrouter_retry_attempt = attempt,
                        openrouter_input_count = texts.len(),
                        openrouter_estimated_tokens = estimated_tokens,
                        openrouter_provider_prompt_tokens =
                            parsed.usage.as_ref().and_then(|u| u.prompt_tokens),
                        openrouter_provider_total_tokens =
                            parsed.usage.as_ref().and_then(|u| u.total_tokens),
                        openrouter_provider_cost = parsed.usage.as_ref().and_then(|u| u.cost),
                        openrouter_latency_secs = latency.as_secs_f64(),
                        http_status = status.as_u16(),
                        openrouter_response_vectors = parsed.embeddings.len(),
                        openrouter_response_dim = self.dim,
                        "OpenRouter embedding request completed"
                    );
                    return Ok(parsed.embeddings);
                }
                Ok(response) => {
                    let status = response.status();
                    let body = response.text().await.unwrap_or_default();
                    let latency = request_start.elapsed();
                    metrics.lock().unwrap().record_request(
                        latency,
                        texts.len(),
                        estimated_tokens,
                        0,
                        self.dim,
                        true,
                    );
                    tracing::debug!(
                        openrouter_request_index = request_index,
                        openrouter_retry_attempt = attempt,
                        openrouter_input_count = texts.len(),
                        openrouter_estimated_tokens = estimated_tokens,
                        openrouter_latency_secs = latency.as_secs_f64(),
                        http_status = status.as_u16(),
                        "OpenRouter embedding request failed"
                    );
                    let msg = format!(
                        "{} embeddings request failed with HTTP {status}: {}",
                        self.provider_label,
                        body_snippet(&body)
                    );
                    if is_payload_too_large(status, &body) {
                        return Err(OpenRouterBatchError::PayloadTooLarge(msg));
                    }
                    if is_retryable_status(status) && attempt < MAX_RETRIES {
                        metrics.lock().unwrap().record_retry();
                        last_retryable = Some(msg);
                        sleep_for_retry(attempt).await;
                        continue;
                    }
                    return Err(OpenRouterBatchError::Fatal(msg));
                }
                Err(err) if is_retryable_reqwest_error(&err) && attempt < MAX_RETRIES => {
                    let latency = request_start.elapsed();
                    metrics.lock().unwrap().record_request(
                        latency,
                        texts.len(),
                        estimated_tokens,
                        0,
                        self.dim,
                        true,
                    );
                    tracing::debug!(
                        openrouter_request_index = request_index,
                        openrouter_retry_attempt = attempt,
                        openrouter_input_count = texts.len(),
                        openrouter_estimated_tokens = estimated_tokens,
                        openrouter_latency_secs = latency.as_secs_f64(),
                        "OpenRouter embedding request transport failed"
                    );
                    metrics.lock().unwrap().record_retry();
                    last_retryable = Some(format!("{} request failed: {err}", self.provider_label));
                    sleep_for_retry(attempt).await;
                    continue;
                }
                Err(err) => {
                    let latency = request_start.elapsed();
                    metrics.lock().unwrap().record_request(
                        latency,
                        texts.len(),
                        estimated_tokens,
                        0,
                        self.dim,
                        true,
                    );
                    tracing::debug!(
                        openrouter_request_index = request_index,
                        openrouter_retry_attempt = attempt,
                        openrouter_input_count = texts.len(),
                        openrouter_estimated_tokens = estimated_tokens,
                        openrouter_latency_secs = latency.as_secs_f64(),
                        "OpenRouter embedding request transport failed"
                    );
                    return Err(OpenRouterBatchError::Fatal(format!(
                        "{} request failed: {err}",
                        self.provider_label
                    )));
                }
            }
        }

        Err(OpenRouterBatchError::Fatal(last_retryable.unwrap_or_else(
            || format!("{} request failed", self.provider_label),
        )))
    }
}

#[cfg(test)]
#[path = "../tests/client-tests.rs"]
mod tests;
