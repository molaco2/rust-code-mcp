//! Stable embedding identity codec.
//!
//! Owns the v2 (`emb;v=2;...`) identity string format; legacy v1 identities
//! are rejected fail-closed by `EmbeddingBackend::from_identity`.

use super::backend::EmbeddingRuntime;

const PREFIX: &str = "emb";
const SCHEMA_VERSION: &str = "2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EmbeddingIdentity {
    pub(crate) runtime: EmbeddingRuntime,
    pub(crate) endpoint: Option<String>,
    pub(crate) model_id: String,
    pub(crate) dim: usize,
    pub(crate) max_len: usize,
    pub(crate) query: String,
}

impl EmbeddingIdentity {
    pub(crate) fn encode(&self) -> String {
        format!(
            "{PREFIX};v={SCHEMA_VERSION};rt={}{};model={};dim={};max={};query={}",
            encode_runtime(self.runtime),
            format_endpoint(self.endpoint.as_deref(), true),
            percent_encode(&self.model_id),
            self.dim,
            self.max_len,
            percent_encode(&self.query),
        )
    }

    /// The identity for a reader, with one percent-encoding layer: the query tag keeps only its own
    /// encoding (`query=prefix:Represent%20this`, not `query=prefix%3ARepresent%2520this`). `encode`
    /// keeps both layers, because cache records and vector-store metadata compare that text as a key.
    pub(crate) fn display(&self) -> String {
        format!(
            "{PREFIX};v={SCHEMA_VERSION};rt={}{};model={};dim={};max={};query={}",
            encode_runtime(self.runtime),
            format_endpoint(self.endpoint.as_deref(), false),
            self.model_id,
            self.dim,
            self.max_len,
            self.query,
        )
    }

    pub(crate) fn decode(input: &str) -> Result<Self, String> {
        let mut fields = input.split(';');
        match fields.next() {
            Some(PREFIX) => {}
            Some(other) => {
                return Err(format!(
                    "invalid embedding identity prefix `{other}` in `{input}`"
                ));
            }
            None => {
                return Err("empty embedding identity".to_string());
            }
        }

        let mut version = None;
        let mut runtime = None;
        let mut endpoint = None;
        let mut model_id = None;
        let mut dim = None;
        let mut max_len = None;
        let mut query = None;

        for field in fields {
            let (key, value) = field.split_once('=').ok_or_else(|| {
                format!("malformed embedding identity field `{field}` in `{input}`")
            })?;
            match key {
                "v" => set_once(&mut version, value.to_string(), key, input)?,
                "rt" => set_once(&mut runtime, decode_runtime(value)?, key, input)?,
                "endpoint" => set_once(&mut endpoint, percent_decode(value)?, key, input)?,
                "model" => set_once(&mut model_id, percent_decode(value)?, key, input)?,
                "dim" => set_once(&mut dim, parse_usize(value, key, input)?, key, input)?,
                "max" => set_once(&mut max_len, parse_usize(value, key, input)?, key, input)?,
                "query" => set_once(&mut query, percent_decode(value)?, key, input)?,
                _ => {}
            }
        }

        let version = required(version, "v", input)?;
        if version != SCHEMA_VERSION {
            return Err(format!(
                "unsupported embedding identity schema version `{version}` in `{input}`"
            ));
        }

        let runtime = required(runtime, "rt", input)?;
        let endpoint = if runtime == EmbeddingRuntime::OpenAiCompatible {
            Some(required(
                endpoint.filter(|ep| !ep.is_empty()),
                "endpoint",
                input,
            )?)
        } else if endpoint.is_some() {
            let rt = encode_runtime(runtime);
            return Err(format!(
                "unexpected embedding identity field `endpoint` for runtime `{rt}` in `{input}`"
            ));
        } else {
            None
        };

        Ok(Self {
            runtime,
            endpoint,
            model_id: required(model_id, "model", input)?,
            dim: required(dim, "dim", input)?,
            max_len: required(max_len, "max", input)?,
            query: required(query, "query", input)?,
        })
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, key: &str, input: &str) -> Result<(), String> {
    if slot.replace(value).is_some() {
        return Err(format!(
            "duplicate embedding identity field `{key}` in `{input}`"
        ));
    }
    Ok(())
}

fn required<T>(value: Option<T>, key: &str, input: &str) -> Result<T, String> {
    value.ok_or_else(|| format!("missing embedding identity field `{key}` in `{input}`"))
}

fn parse_usize(value: &str, key: &str, input: &str) -> Result<usize, String> {
    value.parse().map_err(|e| {
        format!(
            "failed to parse embedding identity field `{key}` value `{value}` in `{input}`: {e}"
        )
    })
}

fn format_endpoint(endpoint: Option<&str>, escape: bool) -> String {
    match endpoint {
        Some(ep) if escape => format!(";endpoint={}", percent_encode(ep)),
        Some(ep) => format!(";endpoint={ep}"),
        None => String::new(),
    }
}

pub(crate) fn encode_runtime(runtime: EmbeddingRuntime) -> &'static str {
    match runtime {
        EmbeddingRuntime::LocalQwen3CandleCuda => "local-qwen3-candle-cuda",
        EmbeddingRuntime::LocalFastembedOnnxCpu => "local-fastembed-onnx-cpu",
        EmbeddingRuntime::OpenRouter => "openrouter",
        EmbeddingRuntime::OpenAiCompatible => "openai-compat",
    }
}

fn decode_runtime(value: &str) -> Result<EmbeddingRuntime, String> {
    match value {
        "local-qwen3-candle-cuda" => Ok(EmbeddingRuntime::LocalQwen3CandleCuda),
        "local-fastembed-onnx-cpu" => Ok(EmbeddingRuntime::LocalFastembedOnnxCpu),
        "openrouter" => Ok(EmbeddingRuntime::OpenRouter),
        "openai-compat" => Ok(EmbeddingRuntime::OpenAiCompatible),
        other => Err(format!("unknown embedding runtime `{other}`")),
    }
}

pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if is_safe_byte(byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_digit(byte >> 4));
            out.push(hex_digit(byte & 0x0f));
        }
    }
    out
}

pub(crate) fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!("truncated percent escape in `{input}`"));
            }
            let high = from_hex(bytes[i + 1])
                .ok_or_else(|| format!("invalid percent escape in `{input}`"))?;
            let low = from_hex(bytes[i + 2])
                .ok_or_else(|| format!("invalid percent escape in `{input}`"))?;
            out.push((high << 4) | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }

    String::from_utf8(out).map_err(|e| format!("invalid UTF-8 in percent escape: {e}"))
}

fn is_safe_byte(byte: u8) -> bool {
    matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-')
}

fn hex_digit(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        10..=15 => char::from(b'A' + (nibble - 10)),
        _ => unreachable!("nibble is masked to 4 bits"),
    }
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
#[path = "../tests/identity_tests.rs"]
mod tests;
