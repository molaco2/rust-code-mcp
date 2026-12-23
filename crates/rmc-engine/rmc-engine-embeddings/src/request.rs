//! Request DTOs sent to the OpenRouter embeddings endpoint.

use crate::config::OpenRouterProviderPreferences;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(crate) struct EmbeddingRequest<'a> {
    pub(crate) model: &'a str,
    pub(crate) input: &'a [String],
    pub(crate) encoding_format: &'a str,
    pub(crate) dimensions: usize,
    pub(crate) input_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<&'a OpenRouterProviderPreferences>,
}

#[cfg(test)]
#[path = "../tests/request_tests.rs"]
mod tests;
