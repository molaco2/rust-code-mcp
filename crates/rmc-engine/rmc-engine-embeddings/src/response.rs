//! Response DTOs and decoding helpers for the OpenRouter embeddings endpoint.

use crate::Embedding;
use serde::Deserialize;

/// Optional provider accounting fields when present on the embeddings response.
/// Never invent cost; only surface values the provider returned.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub(crate) struct ProviderUsage {
    pub(crate) prompt_tokens: Option<u64>,
    pub(crate) total_tokens: Option<u64>,
    pub(crate) cost: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct EmbeddingResponse {
    pub(crate) data: Vec<EmbeddingResponseItem>,
    #[serde(default)]
    pub(crate) usage: Option<ProviderUsage>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct EmbeddingResponseItem {
    pub(crate) embedding: EmbeddingResponseEmbedding,
    pub(crate) index: usize,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum EmbeddingResponseEmbedding {
    Float(Vec<f32>),
    Base64(String),
}

#[derive(Debug)]
pub(crate) struct ParsedEmbeddings {
    pub(crate) embeddings: Vec<Embedding>,
    pub(crate) usage: Option<ProviderUsage>,
}

impl EmbeddingResponseEmbedding {
    pub(crate) fn into_embedding(self) -> Result<Embedding, String> {
        match self {
            Self::Float(embedding) => Ok(embedding),
            Self::Base64(encoded) => decode_base64_f32_embedding(&encoded),
        }
    }
}

pub(crate) fn parse_embeddings_response(
    body: &str,
    expected_dim: usize,
    expected_count: usize,
) -> Result<ParsedEmbeddings, String> {
    let response: EmbeddingResponse = serde_json::from_str(body)
        .map_err(|e| format!("OpenRouter embeddings response was not valid JSON: {e}"))?;
    if response.data.len() != expected_count {
        return Err(format!(
            "OpenRouter returned {} embeddings for {} inputs",
            response.data.len(),
            expected_count
        ));
    }

    let mut output: Vec<Option<Embedding>> = vec![None; expected_count];
    for item in response.data {
        if item.index >= expected_count {
            return Err(format!(
                "OpenRouter returned out-of-range embedding index {} for {} inputs",
                item.index, expected_count
            ));
        }
        let embedding = item.embedding.into_embedding().map_err(|err| {
            format!(
                "OpenRouter returned invalid base64 embedding at index {}: {err}",
                item.index
            )
        })?;
        if embedding.len() != expected_dim {
            return Err(format!(
                "OpenRouter returned embedding dimension {} at index {}, expected {}",
                embedding.len(),
                item.index,
                expected_dim
            ));
        }
        output[item.index] = Some(embedding);
    }

    let embeddings = output
        .into_iter()
        .enumerate()
        .map(|(idx, maybe)| {
            maybe.ok_or_else(|| {
                format!("OpenRouter response omitted embedding for input index {idx}")
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(ParsedEmbeddings {
        embeddings,
        usage: response
            .usage
            .filter(|u| u.prompt_tokens.is_some() || u.total_tokens.is_some() || u.cost.is_some()),
    })
}

fn decode_base64_f32_embedding(encoded: &str) -> Result<Vec<f32>, String> {
    let bytes = decode_base64_standard(encoded)?;
    if bytes.len() % 4 != 0 {
        return Err(format!(
            "decoded byte length {} is not divisible by 4",
            bytes.len()
        ));
    }

    Ok(bytes
        .chunks_exact(4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect())
}

fn decode_base64_standard(encoded: &str) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    let mut quartet = [0u8; 4];
    let mut quartet_len = 0usize;
    let mut saw_padding = false;

    for byte in encoded.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if saw_padding && byte != b'=' {
            return Err("non-padding character after base64 padding".to_string());
        }

        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                saw_padding = true;
                64
            }
            _ => {
                return Err(format!("invalid base64 byte 0x{byte:02x}"));
            }
        };

        quartet[quartet_len] = value;
        quartet_len += 1;

        if quartet_len == 4 {
            let padding = quartet.iter().filter(|value| **value == 64).count();
            if padding > 2 {
                return Err("invalid base64 padding length".to_string());
            }
            if quartet[0] == 64 || quartet[1] == 64 {
                return Err("invalid base64 padding position".to_string());
            }
            if padding == 1 && quartet[3] != 64 {
                return Err("invalid base64 padding position".to_string());
            }
            if padding == 2 && (quartet[2] != 64 || quartet[3] != 64) {
                return Err("invalid base64 padding position".to_string());
            }

            let b0 = quartet[0] as u32;
            let b1 = quartet[1] as u32;
            let b2 = if quartet[2] == 64 {
                0
            } else {
                quartet[2] as u32
            };
            let b3 = if quartet[3] == 64 {
                0
            } else {
                quartet[3] as u32
            };
            let triple = (b0 << 18) | (b1 << 12) | (b2 << 6) | b3;

            output.push(((triple >> 16) & 0xff) as u8);
            if padding < 2 {
                output.push(((triple >> 8) & 0xff) as u8);
            }
            if padding == 0 {
                output.push((triple & 0xff) as u8);
            }

            quartet_len = 0;
            quartet = [0; 4];
        }
    }

    if quartet_len != 0 {
        return Err("incomplete base64 quartet".to_string());
    }

    Ok(output)
}

#[cfg(test)]
#[path = "../tests/response_tests.rs"]
mod tests;
