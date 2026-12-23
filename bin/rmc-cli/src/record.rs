//! Atomic transcript recorder with recursive secret redaction.

use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use serde_json::{Map, Value, json};

const SECRET_KEYS: &[&str] = &[
    "api_key",
    "authorization",
    "cookie",
    "password",
    "secret",
    "token",
];

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    let benign = lower.ends_with("tokens")
        || matches!(
            lower.as_str(),
            "token_cost" | "token_count" | "token_budget"
        );
    !benign && SECRET_KEYS.iter().any(|s| lower.contains(s))
}

/// Builds a redacted JSON transcript record for one tool invocation.
#[must_use]
pub(crate) fn build_record(
    tool: &str,
    arguments: &Value,
    response: &Value,
    elapsed: Duration,
    is_error: bool,
) -> Value {
    json!({
        "tool": tool,
        "arguments": redact_value(arguments),
        "response": redact_value(response),
        "elapsed_ms": elapsed.as_millis() as u64,
        "is_error": is_error,
    })
}

/// Recursively masks values stored under sensitive key names.
#[must_use]
pub(crate) fn redact_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let val = if is_secret_key(k) {
                        Value::String("[REDACTED]".into())
                    } else {
                        redact_value(v)
                    };
                    (k.clone(), val)
                })
                .collect::<Map<_, _>>(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        other => other.clone(),
    }
}

/// Writes `record` atomically to `path` (creating parent dirs as needed).
pub(crate) fn write_record(path: &Path, record: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = temp_sibling(path);
    let body = serde_json::to_string_pretty(record)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, format!("{body}\n"))?;
    fs::rename(&tmp, path)
}

fn temp_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
#[path = "../tests/record-tests.rs"]
mod tests;
