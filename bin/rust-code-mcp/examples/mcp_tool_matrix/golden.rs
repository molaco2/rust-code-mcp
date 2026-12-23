// rmc-boundary: test-tooling
//! Golden value checks for `mcp_tool_matrix`.
//!
//! A golden file freezes the answer facts of named cases: the value at a JSON pointer, the
//! length of an array, and rows that an array must or must not hold. Golden files live apart
//! from the case files and are merged by case name (`--golden FILE_OR_DIR`).
//!
//! ```json
//! { "version": 1,
//!   "cases": {
//!     "discover/lookup/exact": { "checks": [
//!       { "at": "/data/candidates", "len": 1 },
//!       { "at": "/data/candidates", "has_row": { "qualified_name": "config::paths::data_dir" } } ] },
//!     "observe/show_callers/default": { "known_defect": ["12 I-1"], "checks": [
//!       { "at": "/data/callgraph/callers", "lacks_row": { "caller_target_kind": "test" },
//!         "defect": "12 I-1" } ] },
//!     "discover/structural/pub_use_pub_type": { "golden": "unknown", "reason": "…" } } }
//! ```
//!
//! A check reads the graded document: the tool payload of a result, or `{code, message, data}`
//! of a JSON-RPC rejection. A check that carries `defect` is expected to fail until that defect
//! is fixed; every such id must be listed in the case's `known_defect`. An entry may also carry
//! the correct `expect` of its case (for example a rejection where the case file expects a
//! result); it then replaces the case file's `expect`, and `expect_defect` names the defect that
//! makes it fail today. The outcome of a case:
//!
//! - `fail`: a transport failure, an `expect` failure, or a failing check with no `defect`.
//! - `unexpected_pass`: no plain failure, and a listed known defect no longer fails anywhere.
//!   The fix landed; remove the marker and the `defect` tags.
//! - `known_fail`: no plain failure, and every listed known defect still fails.
//! - `pass`: nothing failed, and no known defect is listed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const GOLDEN_VERSION: u32 = 1;

/// Every golden entry, keyed by case name.
pub type GoldenSet = BTreeMap<String, GoldenEntry>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldenFile {
    version: u32,
    cases: BTreeMap<String, RawEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    /// `"unknown"` when no correct value could be established; the case then has no checks.
    #[serde(default)]
    golden: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    known_defect: Vec<String>,
    /// The known defect that makes the case's own `expect` fail today.
    #[serde(default)]
    expect_defect: Option<String>,
    /// The correct `expect` of the case, when it differs from the case file's (for example a
    /// rejection where the case file expects a result). It replaces the case's own for grading.
    #[serde(default)]
    expect: Option<Value>,
    #[serde(default)]
    checks: Vec<Map<String, Value>>,
}

/// The golden values of one case.
#[derive(Debug, Clone, PartialEq)]
pub struct GoldenEntry {
    pub unknown_reason: Option<String>,
    pub known_defect: Vec<String>,
    pub expect_defect: Option<String>,
    /// Replaces the case file's `expect` for grading; the driver checks its shape on load.
    pub expect: Option<Value>,
    pub checks: Vec<ValueCheck>,
}

/// One value check: an assertion on the value at a JSON pointer.
#[derive(Debug, Clone, PartialEq)]
pub struct ValueCheck {
    pub at: String,
    pub assertion: Assertion,
    pub defect: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Assertion {
    /// The value equals this JSON value; numbers compare by value.
    Equals(Value),
    /// An array (or object) has exactly this many elements (or keys).
    Len(usize),
    MinLen(usize),
    MaxLen(usize),
    /// A number is at least, or at most, this value.
    Min(f64),
    Max(f64),
    /// An array holds an element whose fields equal these; a key that starts with `/` is a
    /// JSON pointer into the element.
    HasRow(Map<String, Value>),
    /// No element of the array matches these fields.
    LacksRow(Map<String, Value>),
    /// The pointer resolves (`true`) or does not (`false`).
    Present(bool),
    /// A string value, or the compact JSON of any other value, contains this text.
    ContainsText(String),
}

const ASSERTION_KEYS: &[&str] = &[
    "equals",
    "len",
    "min_len",
    "max_len",
    "min",
    "max",
    "has_row",
    "lacks_row",
    "present",
    "contains_text",
];

impl ValueCheck {
    fn parse(raw: &Map<String, Value>) -> Result<Self> {
        let mut at = None;
        let mut defect = None;
        let mut assertion = None;
        for (key, value) in raw {
            match key.as_str() {
                "at" => {
                    let pointer = value.as_str().context("`at` must be a string")?;
                    if !pointer.is_empty() && !pointer.starts_with('/') {
                        bail!("`at` must be empty or start with `/`, got `{pointer}`");
                    }
                    at = Some(pointer.to_string());
                }
                "defect" => {
                    defect = Some(
                        value
                            .as_str()
                            .context("`defect` must be a string")?
                            .to_string(),
                    );
                }
                "note" => {}
                other if ASSERTION_KEYS.contains(&other) => {
                    if assertion.is_some() {
                        bail!("a check holds exactly one assertion; found a second: `{other}`");
                    }
                    assertion = Some(parse_assertion(other, value)?);
                }
                other => bail!("unknown check key `{other}`"),
            }
        }
        Ok(Self {
            at: at.context("a check needs `at`")?,
            assertion: assertion
                .with_context(|| format!("a check needs one assertion of {ASSERTION_KEYS:?}"))?,
            defect,
        })
    }

    /// `Ok(())` when the check holds on `document`, else the failure text.
    pub fn evaluate(&self, document: &Value) -> std::result::Result<(), String> {
        let found = document.pointer(&self.at);
        let at = if self.at.is_empty() {
            "/"
        } else {
            self.at.as_str()
        };
        match &self.assertion {
            Assertion::Present(expected) => {
                if found.is_some() == *expected {
                    Ok(())
                } else if *expected {
                    Err(format!("`{at}` is missing"))
                } else {
                    Err(format!("`{at}` must be absent, got {}", brief(found)))
                }
            }
            Assertion::Equals(expected) => match found {
                Some(value) if values_equal(value, expected) => Ok(()),
                other => Err(format!(
                    "`{at}` equals: expected {}, got {}",
                    brief(Some(expected)),
                    brief(other)
                )),
            },
            Assertion::Len(n) | Assertion::MinLen(n) | Assertion::MaxLen(n) => {
                let Some(count) = found.and_then(element_count) else {
                    return Err(format!(
                        "`{at}` is not an array or object: {}",
                        brief(found)
                    ));
                };
                let (holds, word) = match &self.assertion {
                    Assertion::Len(_) => (count == *n, "len"),
                    Assertion::MinLen(_) => (count >= *n, "min_len"),
                    _ => (count <= *n, "max_len"),
                };
                if holds {
                    Ok(())
                } else {
                    Err(format!("`{at}` {word}: expected {n}, got {count}"))
                }
            }
            Assertion::Min(bound) | Assertion::Max(bound) => {
                let Some(number) = found.and_then(Value::as_f64) else {
                    return Err(format!("`{at}` is not a number: {}", brief(found)));
                };
                let (holds, word) = match &self.assertion {
                    Assertion::Min(_) => (number >= *bound, "min"),
                    _ => (number <= *bound, "max"),
                };
                if holds {
                    Ok(())
                } else {
                    Err(format!("`{at}` {word}: expected {bound}, got {number}"))
                }
            }
            Assertion::HasRow(fields) | Assertion::LacksRow(fields) => {
                let Some(rows) = found.and_then(Value::as_array) else {
                    return Err(format!("`{at}` is not an array: {}", brief(found)));
                };
                let matched = rows.iter().any(|row| row_matches(row, fields));
                match (&self.assertion, matched) {
                    (Assertion::HasRow(_), false) => Err(format!(
                        "`{at}` has no row with {}",
                        Value::Object(fields.clone())
                    )),
                    (Assertion::LacksRow(_), true) => Err(format!(
                        "`{at}` has a row with {}",
                        Value::Object(fields.clone())
                    )),
                    _ => Ok(()),
                }
            }
            Assertion::ContainsText(needle) => {
                let Some(value) = found else {
                    return Err(format!("`{at}` is missing"));
                };
                let haystack = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                if haystack.contains(needle.as_str()) {
                    Ok(())
                } else {
                    Err(format!("`{at}` does not contain `{needle}`"))
                }
            }
        }
    }
}

fn parse_assertion(key: &str, value: &Value) -> Result<Assertion> {
    let count = |value: &Value| -> Result<usize> {
        value
            .as_u64()
            .map(|n| n as usize)
            .with_context(|| format!("`{key}` must be a non-negative integer"))
    };
    let fields = |value: &Value| -> Result<Map<String, Value>> {
        let fields = value
            .as_object()
            .with_context(|| format!("`{key}` must be an object of row fields"))?;
        if fields.is_empty() {
            bail!("`{key}` needs at least one field");
        }
        Ok(fields.clone())
    };
    Ok(match key {
        "equals" => Assertion::Equals(value.clone()),
        "len" => Assertion::Len(count(value)?),
        "min_len" => Assertion::MinLen(count(value)?),
        "max_len" => Assertion::MaxLen(count(value)?),
        "min" => Assertion::Min(value.as_f64().context("`min` must be a number")?),
        "max" => Assertion::Max(value.as_f64().context("`max` must be a number")?),
        "has_row" => Assertion::HasRow(fields(value)?),
        "lacks_row" => Assertion::LacksRow(fields(value)?),
        "present" => Assertion::Present(value.as_bool().context("`present` must be a boolean")?),
        "contains_text" => Assertion::ContainsText(
            value
                .as_str()
                .context("`contains_text` must be a string")?
                .to_string(),
        ),
        other => bail!("unknown assertion `{other}`"),
    })
}

fn element_count(value: &Value) -> Option<usize> {
    match value {
        Value::Array(items) => Some(items.len()),
        Value::Object(fields) => Some(fields.len()),
        _ => None,
    }
}

fn row_matches(row: &Value, fields: &Map<String, Value>) -> bool {
    fields.iter().all(|(key, expected)| {
        let found = if key.starts_with('/') {
            row.pointer(key)
        } else {
            row.get(key)
        };
        found.is_some_and(|value| values_equal(value, expected))
    })
}

/// JSON equality where numbers compare by value, so `1` equals `1.0`.
pub fn values_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
            (Some(x), Some(y)) => x == y,
            _ => a.as_f64() == b.as_f64(),
        },
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| values_equal(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, x)| b.get(key).is_some_and(|y| values_equal(x, y)))
        }
        _ => left == right,
    }
}

fn brief(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return "nothing".to_string();
    };
    let text = value.to_string();
    if text.chars().count() > 160 {
        let cut: String = text.chars().take(160).collect();
        format!("{cut}…")
    } else {
        text
    }
}

impl GoldenEntry {
    fn from_raw(name: &str, raw: RawEntry) -> Result<Self> {
        let unknown_reason = match raw.golden.as_deref() {
            None | Some("checked") => None,
            Some("unknown") => {
                let reason = raw
                    .reason
                    .clone()
                    .filter(|reason| !reason.trim().is_empty())
                    .with_context(|| format!("`{name}`: an unknown golden needs a reason"))?;
                if !raw.checks.is_empty()
                    || !raw.known_defect.is_empty()
                    || raw.expect_defect.is_some()
                    || raw.expect.is_some()
                {
                    bail!("`{name}`: an unknown golden has no checks and no known defect");
                }
                Some(reason)
            }
            Some(other) => bail!("`{name}`: `golden` is `checked` or `unknown`, got `{other}`"),
        };
        let _ = raw.note;
        let checks = raw
            .checks
            .iter()
            .enumerate()
            .map(|(index, check)| {
                ValueCheck::parse(check).with_context(|| format!("`{name}` check {index}"))
            })
            .collect::<Result<Vec<_>>>()?;
        if unknown_reason.is_none() && checks.is_empty() && raw.expect_defect.is_none() {
            bail!("`{name}`: a checked golden needs at least one check");
        }
        let listed: BTreeSet<&str> = raw.known_defect.iter().map(String::as_str).collect();
        if listed.len() != raw.known_defect.len() {
            bail!("`{name}`: `known_defect` lists an id twice");
        }
        let mut used = BTreeSet::new();
        for check in &checks {
            if let Some(id) = &check.defect {
                if !listed.contains(id.as_str()) {
                    bail!("`{name}`: check defect `{id}` is not listed in `known_defect`");
                }
                used.insert(id.as_str());
            }
        }
        if let Some(id) = &raw.expect_defect {
            if !listed.contains(id.as_str()) {
                bail!("`{name}`: `expect_defect` `{id}` is not listed in `known_defect`");
            }
            used.insert(id.as_str());
        }
        if let Some(unused) = listed.difference(&used).next() {
            bail!("`{name}`: known defect `{unused}` tags no check and is not `expect_defect`");
        }
        if raw
            .expect
            .as_ref()
            .is_some_and(|expect| !expect.is_object())
        {
            bail!("`{name}`: `expect` must be an object, as in a case file");
        }
        Ok(Self {
            unknown_reason,
            known_defect: raw.known_defect,
            expect_defect: raw.expect_defect,
            expect: raw.expect,
            checks,
        })
    }
}

/// Load one golden file, or every `*.json` file of a directory, into one set.
pub fn load_goldens(path: &Path) -> Result<GoldenSet> {
    let files = if path.is_dir() {
        let mut files: Vec<_> = fs::read_dir(path)
            .with_context(|| format!("read golden directory {}", path.display()))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|file| file.extension().is_some_and(|ext| ext == "json"))
            .collect();
        files.sort();
        files
    } else {
        vec![path.to_path_buf()]
    };
    let mut set = GoldenSet::new();
    for file in files {
        let bytes = fs::read(&file).with_context(|| format!("read golden {}", file.display()))?;
        merge_golden_text(&mut set, &bytes)
            .with_context(|| format!("parse golden {}", file.display()))?;
    }
    Ok(set)
}

/// Merge the entries of one golden file into `set`; a name defined twice is an error.
pub fn merge_golden_text(set: &mut GoldenSet, bytes: &[u8]) -> Result<()> {
    let file: GoldenFile = serde_json::from_slice(bytes)?;
    if file.version != GOLDEN_VERSION {
        bail!(
            "golden version {} is unsupported; expected {GOLDEN_VERSION}",
            file.version
        );
    }
    for (name, raw) in file.cases {
        let entry = GoldenEntry::from_raw(&name, raw)?;
        if set.insert(name.clone(), entry).is_some() {
            bail!("golden case `{name}` is defined twice");
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
    KnownFail,
    UnexpectedPass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GoldenState {
    /// The case has golden checks.
    Checked,
    /// The golden file marks the case `unknown`.
    Unknown,
    /// No golden file names the case, or no golden was loaded.
    None,
}

/// The grade of one case, from its `expect` failures and its golden checks.
#[derive(Debug, Clone, PartialEq)]
pub struct Grade {
    pub outcome: Outcome,
    /// Failures that fail the run: transport, `expect`, and untagged checks.
    pub failures: Vec<String>,
    /// Failures of checks that a listed known defect explains, as `[id] text`.
    pub known_failures: Vec<String>,
    /// Listed known defects that no longer fail: their markers must go.
    pub defects_now_passing: Vec<String>,
    pub golden: GoldenState,
    pub checks_run: usize,
}

/// Grade one case. `transport_ok` is false when the call produced no JSON-RPC response; the
/// golden checks then do not run and the case fails.
pub fn grade(
    entry: Option<&GoldenEntry>,
    transport_ok: bool,
    expect_failures: Vec<String>,
    document: &Value,
) -> Grade {
    let golden = match entry {
        None => GoldenState::None,
        Some(entry) if entry.unknown_reason.is_some() => GoldenState::Unknown,
        Some(_) => GoldenState::Checked,
    };
    if !transport_ok {
        let mut failures = expect_failures;
        if failures.is_empty() {
            failures.push("transport failure".to_string());
        }
        return Grade {
            outcome: Outcome::Fail,
            failures,
            known_failures: Vec::new(),
            defects_now_passing: Vec::new(),
            golden,
            checks_run: 0,
        };
    }
    let mut failures = Vec::new();
    let mut known_failures = Vec::new();
    let mut failing_ids = BTreeSet::new();
    match entry.and_then(|entry| entry.expect_defect.as_deref()) {
        Some(id) if !expect_failures.is_empty() => {
            failing_ids.insert(id.to_string());
            known_failures.extend(expect_failures.iter().map(|text| format!("[{id}] {text}")));
        }
        _ => failures.extend(expect_failures),
    }
    let checks: &[ValueCheck] = entry.map_or(&[], |entry| entry.checks.as_slice());
    for check in checks {
        if let Err(text) = check.evaluate(document) {
            match &check.defect {
                Some(id) => {
                    failing_ids.insert(id.clone());
                    known_failures.push(format!("[{id}] golden {text}"));
                }
                None => failures.push(format!("golden {text}")),
            }
        }
    }
    let defects_now_passing: Vec<String> = entry
        .map(|entry| {
            entry
                .known_defect
                .iter()
                .filter(|id| !failing_ids.contains(*id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let outcome = if !failures.is_empty() {
        Outcome::Fail
    } else if !defects_now_passing.is_empty() {
        Outcome::UnexpectedPass
    } else if !known_failures.is_empty() {
        Outcome::KnownFail
    } else {
        Outcome::Pass
    };
    Grade {
        outcome,
        failures,
        known_failures,
        defects_now_passing,
        golden,
        checks_run: checks.len(),
    }
}

/// The document that golden checks read for a JSON-RPC rejection.
pub fn rpc_error_document(code: i32, message: &str, data: Option<&Value>) -> Value {
    let mut document = serde_json::json!({ "code": code, "message": message });
    if let Some(data) = data {
        document["data"] = data.clone();
    }
    document
}
