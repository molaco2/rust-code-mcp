//! Secrets scanner to prevent sensitive data from being indexed
//!
//! Detects common patterns for API keys, passwords, private keys, etc.
//! and prevents them from being indexed into the search system.
//!
//! Two properties matter as much as detection itself:
//!
//! * **Auditable skips.** A hit is reported as a [`SecretFinding`], which can
//!   only carry a stable rule id and a line number. The matched text never
//!   leaves this module, so a skip can be logged and reviewed by a human
//!   without the log itself leaking the credential.
//! * **Source-aware allowances.** Detector sources, doc examples and test
//!   fixtures quote credential-shaped strings on purpose; hiding those files
//!   costs real code and proves nothing. A hit is allowed only when it is
//!   *both* in such a context (comment, `Regex::new(...)` definition, or the
//!   trailing `#[cfg(test)]` module) *and* obviously not a live credential
//!   (placeholder marker, filler run, key header without key material,
//!   placeholder JWT payload). A real-shaped value still excludes the file
//!   wherever it appears.

use regex::{Match, Regex};

/// Rule ids that need value checks beyond the placeholder heuristics.
const RULE_PRIVATE_KEY: &str = "private_key_block";
const RULE_JWT: &str = "jwt_token";

/// Substrings that only ever appear in documentation or fixture values.
const PLACEHOLDER_MARKERS: &[&str] = &[
    "example",
    "placeholder",
    "redacted",
    "dummy",
    "sample",
    "fake",
    "notreal",
    "changeme",
    "your_",
    "your-",
    "xxxx",
];

/// Length of a counting/repeating character run that marks a value as filler.
const MIN_FILLER_RUN: usize = 8;

/// Length of a base64 run that counts as actual private key material.
const MIN_KEY_MATERIAL_RUN: usize = 40;

/// How far past a `BEGIN … PRIVATE KEY` header to look for key material.
const PRIVATE_KEY_BODY_LOOKAHEAD: usize = 12;

/// A redaction-safe record of a detector hit.
///
/// The struct is deliberately limited to a stable rule id plus a 1-based line
/// number: it is structurally incapable of carrying the matched text, so it is
/// always safe to log, return in an error, or assert on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SecretFinding {
    /// Stable identifier of the rule that matched (never the matched text).
    pub(crate) rule_id: &'static str,
    /// 1-based line number of the match.
    pub(crate) line: usize,
}

/// A single detection rule.
struct SecretRule {
    id: &'static str,
    pattern: Regex,
}

/// Scanner for detecting secrets in code
pub(crate) struct SecretsScanner {
    rules: Vec<SecretRule>,
}

impl SecretsScanner {
    /// Create a new secrets scanner with default patterns
    pub(crate) fn new() -> Self {
        let rules = [
            // AWS Access Keys
            ("aws_access_key_id", r"AKIA[0-9A-Z]{16}"),
            // Private Keys
            (
                RULE_PRIVATE_KEY,
                r"-----BEGIN (RSA |EC |DSA |OPENSSH |)PRIVATE KEY-----",
            ),
            // Generic API Keys
            (
                "generic_api_key",
                r#"(?i)(api[_-]?key|apikey|api[_-]?token)[\s:=]+['"]([^'"]{20,})['"]"#,
            ),
            // Generic Secrets
            (
                "generic_secret_assignment",
                r#"(?i)(secret|password|passwd|pwd)[\s:=]+['"]([^'"]{8,})['"]"#,
            ),
            // GitHub Token
            ("github_personal_access_token", r"ghp_[0-9a-zA-Z]{36}"),
            // Slack Token
            ("slack_token", r"xox[baprs]-[0-9a-zA-Z]{10,48}"),
            // Google API Key
            ("google_api_key", r"AIza[0-9A-Za-z\\-_]{35}"),
            // Stripe API Key
            ("stripe_live_secret_key", r"sk_live_[0-9a-zA-Z]{24}"),
            // JWT Token
            (
                RULE_JWT,
                r"eyJ[A-Za-z0-9-_=]+\.eyJ[A-Za-z0-9-_=]+\.?[A-Za-z0-9-_.+/=]*",
            ),
        ]
        .into_iter()
        .map(|(id, pattern)| SecretRule {
            id,
            pattern: Regex::new(pattern).unwrap(),
        })
        .collect();

        Self { rules }
    }

    /// Scan content for potential secrets
    ///
    /// Returns the enforced findings: hits that are documentation or fixture
    /// literals in source context are dropped, so quoting a detector example
    /// does not hide a whole file.
    pub(crate) fn scan(&self, content: &str) -> Vec<SecretFinding> {
        let lines: Vec<&str> = content.lines().collect();
        let test_region = test_region_start(&lines);
        let mut findings = Vec::new();

        for (index, line) in lines.iter().enumerate() {
            for rule in &self.rules {
                let Some(hit) = rule.pattern.find(line) else {
                    continue;
                };
                if is_source_literal(rule, hit, &lines, index, test_region) {
                    continue;
                }
                findings.push(SecretFinding {
                    rule_id: rule.id,
                    line: index + 1,
                });
            }
        }

        findings
    }
}

/// A hit is an allowed source literal only when its context is documentation
/// or fixture code *and* the value itself cannot be a live credential.
fn is_source_literal(
    rule: &SecretRule,
    hit: Match<'_>,
    lines: &[&str],
    index: usize,
    test_region: Option<usize>,
) -> bool {
    in_non_production_context(lines[index], index, test_region)
        && is_obviously_not_a_credential(rule, hit, lines, index)
}

/// Source contexts where a credential-shaped literal is documentation or
/// fixture data rather than a deployed value.
fn in_non_production_context(line: &str, index: usize, test_region: Option<usize>) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("//")
        || trimmed.starts_with('*')
        || is_pattern_definition(line)
        || test_region.is_some_and(|start| index >= start)
}

/// Lines that define a detector pattern rather than hold a value.
fn is_pattern_definition(line: &str) -> bool {
    line.contains("Regex::new(") || line.contains("RegexBuilder::new(") || line.contains("regex!(")
}

/// Start of the trailing `#[cfg(test)] mod …` region, if the file has one.
///
/// Deliberately narrow: `#[cfg(test)]` on helper items does not open a region,
/// only a test module does, and the region then runs to end of file.
fn test_region_start(lines: &[&str]) -> Option<usize> {
    lines.iter().enumerate().find_map(|(index, line)| {
        let trimmed = line.trim_start();
        let rest = trimmed.strip_prefix("#[cfg(test)]")?;
        let opens_module = declares_module(rest.trim_start())
            || lines[index + 1..]
                .iter()
                .map(|next| next.trim_start())
                .find(|next| !next.is_empty())
                .is_some_and(declares_module);
        opens_module.then_some(index)
    })
}

fn declares_module(line: &str) -> bool {
    let line = line
        .strip_prefix("pub(crate) ")
        .or_else(|| line.strip_prefix("pub "))
        .unwrap_or(line);
    line.starts_with("mod ")
}

/// Whether the matched value is recognisably not a live credential.
fn is_obviously_not_a_credential(
    rule: &SecretRule,
    hit: Match<'_>,
    lines: &[&str],
    index: usize,
) -> bool {
    match rule.id {
        RULE_PRIVATE_KEY => !has_key_material(&lines[index][hit.end()..], lines, index),
        RULE_JWT => is_placeholder_text(hit.as_str()) || decodes_to_placeholder(hit.as_str()),
        _ => is_placeholder_text(hit.as_str()),
    }
}

/// Placeholder markers and generator-implausible filler runs.
fn is_placeholder_text(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    PLACEHOLDER_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
        || longest_filler_run(text) >= MIN_FILLER_RUN
}

/// Longest run of counting ("123456789") or repeating ("AAAAAAAA") characters.
fn longest_filler_run(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut best = usize::from(!bytes.is_empty());
    let mut run = 1usize;

    for pair in bytes.windows(2) {
        let (previous, current) = (pair[0], pair[1]);
        let continues = previous.is_ascii_alphanumeric()
            && (current == previous
                || (current == previous + 1 && same_character_class(previous, current)));
        run = if continues { run + 1 } else { 1 };
        best = best.max(run);
    }

    best
}

fn same_character_class(first: u8, second: u8) -> bool {
    (first.is_ascii_digit() && second.is_ascii_digit())
        || (first.is_ascii_lowercase() && second.is_ascii_lowercase())
        || (first.is_ascii_uppercase() && second.is_ascii_uppercase())
}

/// A `BEGIN … PRIVATE KEY` header only hides a credential when key material
/// follows it; a bare header in a doc example or fixture carries no key.
fn has_key_material(rest_of_line: &str, lines: &[&str], index: usize) -> bool {
    std::iter::once(rest_of_line)
        .chain(
            lines[index + 1..]
                .iter()
                .take(PRIVATE_KEY_BODY_LOOKAHEAD)
                .copied(),
        )
        .any(|line| longest_base64_run(line) >= MIN_KEY_MATERIAL_RUN)
}

fn longest_base64_run(line: &str) -> usize {
    let mut best = 0usize;
    let mut run = 0usize;

    for character in line.chars() {
        if character.is_ascii_alphanumeric()
            || character == '+'
            || character == '/'
            || character == '='
        {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }

    best
}

/// Whether a JWT's header or payload decodes to placeholder content — the
/// documentation token that every JWT library and test suite ships.
fn decodes_to_placeholder(token: &str) -> bool {
    token
        .split('.')
        .take(2)
        .filter_map(decode_base64url)
        .any(|segment| is_placeholder_text(&segment))
}

fn decode_base64url(segment: &str) -> Option<String> {
    let mut bits = 0u32;
    let mut pending = 0u32;
    let mut bytes = Vec::new();

    for character in segment.chars() {
        let value = match character {
            'A'..='Z' => character as u32 - 'A' as u32,
            'a'..='z' => character as u32 - 'a' as u32 + 26,
            '0'..='9' => character as u32 - '0' as u32 + 52,
            '-' | '+' => 62,
            '_' | '/' => 63,
            '=' => break,
            _ => return None,
        };
        bits = (bits << 6) | value;
        pending += 6;
        if pending >= 8 {
            pending -= 8;
            bytes.push(((bits >> pending) & 0xff) as u8);
        }
    }

    Some(String::from_utf8_lossy(&bytes).into_owned())
}

impl Default for SecretsScanner {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "../tests/secrets_tests.rs"]
mod tests;
