//! Pure parsers for file ranges, navigation targets, trail steps, rules, and
//! percentages.

use serde::Serialize;
use serde_json::{Value, json};

/// Mutually exclusive coordinate range for `workspace read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum ReadRange {
    Lines {
        #[serde(rename = "start_line")]
        start: usize,
        #[serde(rename = "end_line")]
        end: usize,
    },
    Bytes {
        offset: u64,
        length: usize,
    },
}

/// Parsed target for `observe`, `discover similar-to`, and `discover
/// list-contents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NavTarget {
    Ref(String),
    NodeId(String),
    FileSpan {
        file: String,
        line_start: u32,
        line_end: u32,
    },
    File(String),
    QualifiedName(String),
}

/// Typed parsing errors for CLI targets, ranges, and compact DSLs.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TargetError {
    #[error("target cannot be empty")]
    EmptyTarget,
    #[error("invalid line range '{0}': expected 1-based START or START-END")]
    InvalidLineRange(String),
    #[error("invalid byte range '{0}': expected OFFSET:LENGTH")]
    InvalidByteRange(String),
    #[error("invalid percentage or score '{0}': expected 0.0..=1.0 or 0%..=100%")]
    InvalidPercent(String),
    #[error("invalid trail step '{0}'")]
    InvalidTrailStep(String),
    #[error("show-callers:{0} is not supported in trails; use call-tree:{0} for depth > 1")]
    UseCallTree(u32),
    #[error("invalid dependency rule '{0}': expected 'CONSUMER -> PRODUCER'")]
    InvalidRule(String),
}

/// Normalizes a Cargo package name (`rmc-cli`) into a Rust crate name
/// (`rmc_cli`).
#[must_use]
pub(crate) fn normalize_crate_name(raw: &str) -> String {
    raw.trim().replace('-', "_")
}

/// Parses `0.85` or `85%` into a normalized `0.0..=1.0` floating-point score.
pub(crate) fn parse_percent(raw: &str) -> Result<f64, TargetError> {
    let trimmed = raw.trim();
    let err = || TargetError::InvalidPercent(raw.to_owned());
    let value = match trimmed.strip_suffix('%') {
        Some(pct) => pct.parse::<f64>().map_err(|_| err())? / 100.0,
        None => trimmed.parse::<f64>().map_err(|_| err())?,
    };
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(err());
    }
    Ok(value)
}

/// Splits `PATH[:LINE|START-END]` from the right into path and optional line
/// range.
pub(crate) fn parse_read_range(raw: &str) -> Result<(String, Option<ReadRange>), TargetError> {
    if raw.is_empty() {
        return Err(TargetError::EmptyTarget);
    }
    let Some((path, suffix)) = raw.rsplit_once(':') else {
        return Ok((raw.to_owned(), None));
    };
    if path.is_empty() || !suffix.chars().all(|c| c.is_ascii_digit() || c == '-') {
        return Ok((raw.to_owned(), None));
    }
    Ok((path.to_owned(), Some(parse_lines_flag(suffix)?)))
}

/// Parses `--lines START[-END]` (1-based inclusive).
pub(crate) fn parse_lines_flag(raw: &str) -> Result<ReadRange, TargetError> {
    let err = || TargetError::InvalidLineRange(raw.to_owned());
    let (start_s, end_s) = raw.split_once('-').unwrap_or((raw, raw));
    let start: usize = start_s.parse().map_err(|_| err())?;
    let end: usize = end_s.parse().map_err(|_| err())?;
    if start == 0 || end < start {
        return Err(err());
    }
    Ok(ReadRange::Lines { start, end })
}

/// Parses `--bytes OFFSET:LENGTH` (0-based offset, positive length).
pub(crate) fn parse_bytes_flag(raw: &str) -> Result<ReadRange, TargetError> {
    let err = || TargetError::InvalidByteRange(raw.to_owned());
    let (off_s, len_s) = raw.split_once(':').ok_or_else(err)?;
    let offset: u64 = off_s.parse().map_err(|_| err())?;
    let length: usize = len_s.parse().map_err(|_| err())?;
    if length == 0 {
        return Err(err());
    }
    Ok(ReadRange::Bytes { offset, length })
}

/// Parses a navigation target (`@ref`, `id:HEX`, `file:line`, `a::b`, `path`,
/// or ident).
pub(crate) fn parse_nav_target(raw: &str) -> Result<NavTarget, TargetError> {
    if raw.is_empty() {
        return Err(TargetError::EmptyTarget);
    }
    if raw.starts_with('@') {
        return Ok(NavTarget::Ref(raw.to_owned()));
    }
    if let Some(hex) = raw.strip_prefix("id:") {
        if hex.len() < 8 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(TargetError::InvalidTrailStep(raw.to_owned()));
        }
        return Ok(NavTarget::NodeId(hex.to_owned()));
    }
    if !raw.contains("::")
        && let Some((file, suffix)) = raw.rsplit_once(':')
        && !file.is_empty()
        && suffix.chars().all(|c| c.is_ascii_digit() || c == '-')
    {
        let ReadRange::Lines { start, end } = parse_lines_flag(suffix)? else {
            unreachable!();
        };
        let to_u32 = |n| u32::try_from(n).map_err(|_| TargetError::InvalidLineRange(raw.into()));
        return Ok(NavTarget::FileSpan {
            file: file.to_owned(),
            line_start: to_u32(start)?,
            line_end: to_u32(end)?,
        });
    }
    if !raw.contains("::") && (raw.contains('/') || raw.contains('.')) {
        return Ok(NavTarget::File(raw.to_owned()));
    }
    Ok(NavTarget::QualifiedName(raw.to_owned()))
}

/// Parses one `--step` specification for `observe follow-trail`.
pub(crate) fn parse_trail_step(raw: &str) -> Result<Value, TargetError> {
    let norm = raw.trim();
    let bad = || TargetError::InvalidTrailStep(raw.to_owned());
    match norm {
        "zoom_in" | "zoom-in" => return Ok(json!({ "step": "zoom_in" })),
        "zoom_out" | "zoom-out" => return Ok(json!({ "step": "zoom_out" })),
        "show_body" | "show-body" => return Ok(json!({ "step": "show_body" })),
        "show_callers" | "show-callers" => {
            return Ok(json!({ "step": "show_callers", "depth": 1 }));
        }
        "references:by-module" | "follow_trail:references:by-module" => {
            return Ok(
                json!({ "step": "follow_trail", "kind": "references", "group_by_module": true }),
            );
        }
        _ => {}
    }
    let (head, arg) = norm.split_once(':').ok_or_else(bad)?;
    match head {
        "show_callers" | "show-callers" => match arg.parse::<u32>().map_err(|_| bad())? {
            0 => Err(bad()),
            1 => Ok(json!({ "step": "show_callers", "depth": 1 })),
            d => Err(TargetError::UseCallTree(d)),
        },
        "call_tree" | "call-tree" => {
            let depth = arg.parse::<u32>().map_err(|_| bad())?;
            if !(1..=8).contains(&depth) {
                return Err(bad());
            }
            Ok(json!({ "step": "show_callers", "depth": depth, "include_call_trees": true }))
        }
        "follow_trail" | "follow-trail" => Ok(json!({ "step": "follow_trail", "kind": arg })),
        _ => Err(bad()),
    }
}

/// Parses `'CONSUMER -> PRODUCER'` into a `forbidden_dependencies` JSON rule.
pub(crate) fn parse_rule(raw: &str) -> Result<Value, TargetError> {
    let err = || TargetError::InvalidRule(raw.to_owned());
    let (c, p) = raw.split_once("->").ok_or_else(err)?;
    let (consumer, producer) = (normalize_crate_name(c), normalize_crate_name(p));
    if consumer.is_empty() || producer.is_empty() {
        return Err(err());
    }
    Ok(json!({ "consumer": consumer, "producer": producer }))
}

#[cfg(test)]
#[path = "../tests/target-tests.rs"]
mod tests;
