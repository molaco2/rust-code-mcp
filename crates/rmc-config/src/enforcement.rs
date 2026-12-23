//! Project enforcement policy configuration (PR-20, extended by PR-21).
//!
//! Represents the OPT-IN enforcement policy a workspace can declare — which post-apply checks the
//! coordinator would require, what quality-delta thresholds it would compare an edit against, and a
//! sanctioned [`BoundaryAllowlist`] of gate-finding exceptions — WITHOUT turning any enforcement on.
//! The compile/test flags and quality thresholds remain SHAPE-ONLY previews (nothing compares against
//! them yet). The allowlist gained REAL matching semantics in PR-21 ([`BoundaryAllowlist::matches`]),
//! but it is still AUDIT-ONLY: the runtime uses it to ANNOTATE a gate reason with the exception that
//! excused it (making a sanctioned exception visible + structured), never to change what a gate
//! refuses. Nothing in this module enforces anything or changes default behavior.
//!
//! ## Config location
//!
//! The runtime supplies the optional `<workspace_root>/rmc.toml` bytes through its workspace capability,
//! under a top-level `[enforcement]` table. This mirrors the Rust-ecosystem convention of a
//! workspace-root TOML (`rustfmt.toml`, `clippy.toml`) and keeps room for future top-level tables
//! (e.g. `[indexer]`) in the same file. The workspace root itself must exist and be a directory. An
//! ABSENT config file inside an existing workspace is not an error — it yields the all-off
//! [`EnforcementConfig::default`], so a workspace with no config enforces nothing. A file that exists
//! but does not parse as TOML, or has a mistyped field, IS an error.
//!
//! ## Default-compatibility
//!
//! Every struct derives [`Default`] and every field is `#[serde(default)]`, so a partial
//! `[enforcement]` table is valid and each omitted field takes its default. The default of every
//! field is the "nothing enforced" value (`false` / `None` / empty), so the absence of the file — or
//! of any single key — never turns enforcement on.
//!
//! ## Quality thresholds
//!
//! [`QualityLimits`] mirrors the count fields of the runtime advisory `QualityDeltaReport` (PR-18) as
//! OPTIONAL caps, so a later PR can compare a projected report against a threshold. Every cap is
//! `Option`al; `None` means "no limit on this dimension".

/// A workspace's opt-in enforcement policy (PR-20) — the `[enforcement]` table of `rmc.toml`.
///
/// This is the config SURFACE only: it DESCRIBES what a workspace would like enforced. It never
/// enforces anything, and at its [`Default`] (an absent file, or an empty table) it requires nothing —
/// so adding this type changes no default behavior.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct EnforcementConfig {
    /// Whether a post-apply COMPILE check would be required. Default `false` (not required).
    #[serde(default)]
    pub compile_required: bool,
    /// Whether a post-apply TEST check would be required. Default `false` (not required).
    #[serde(default)]
    pub test_required: bool,
    /// The advisory / hard quality-delta thresholds. Default: all caps unset (no limits).
    #[serde(default)]
    pub quality: QualityThresholds,
    /// Cheap RA-free audits applied to caller-supplied replacement bodies before effects exist.
    #[serde(default)]
    pub body_preflight: BodyPreflightConfig,
    /// The project's sanctioned boundary allowlist (PR-21) — gate-origin / boundary-path exceptions a
    /// gate finding can be annotated against. Replaces the PR-20 `Vec<String>` skeleton with real
    /// matching semantics ([`BoundaryAllowlist::matches`]). AUDIT-ONLY: a match is recorded against a
    /// finding so a caller can SEE it was sanctioned by project policy; this PR changes no gate
    /// refusal. Project config, not a per-call parameter, so it is not an agent-editable bypass.
    /// Default empty (excuses nothing).
    #[serde(default)]
    pub allowlist: BoundaryAllowlist,
}

/// Preserve the host's public name while the Frontend policy crate owns the body-policy schema.
pub use rmc_workspace_policy::BodyPreflightConfig;

impl EnforcementConfig {
    /// Parse an optional caller-supplied `rmc.toml`; absence keeps the all-off policy.
    pub fn from_optional_bytes(contents: Option<&[u8]>) -> anyhow::Result<Self> {
        let Some(contents) = contents else {
            return Ok(Self::default());
        };
        let contents = std::str::from_utf8(contents)
            .map_err(|error| anyhow::anyhow!("enforcement config is not UTF-8: {error}"))?;
        let file: RmcConfigFile = toml::from_str(contents)
            .map_err(|error| anyhow::anyhow!("parsing enforcement config: {error}"))?;
        Ok(file.enforcement)
    }
}

/// The subset of `rmc.toml` this crate parses: only the `[enforcement]` table (PR-20). This wrapper
/// intentionally does NOT use `deny_unknown_fields`: other top-level tables are ignored so the file
/// can carry unrelated sections. `#[serde(default)]` makes an absent `[enforcement]` table yield the
/// default (all-off) policy.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize)]
struct RmcConfigFile {
    #[serde(default)]
    enforcement: EnforcementConfig,
}

/// Advisory + hard quality-delta thresholds (PR-20). A future gate would treat an edit exceeding an
/// `advisory` cap as a warning and a `hard` cap as a refusal; this PR only REPRESENTS them and
/// reports them, never compares against them.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct QualityThresholds {
    /// The advisory (warn-only) caps. Default: all unset.
    #[serde(default)]
    pub advisory: QualityLimits,
    /// The hard (would-refuse) caps. Default: all unset.
    #[serde(default)]
    pub hard: QualityLimits,
}

/// Optional per-dimension caps mirroring the runtime advisory `QualityDeltaReport` fields (PR-18), so
/// a later PR can compare a projected report against these limits (PR-20).
///
/// Each cap is `Option`al: `None` means "no limit on this dimension" (the default). SHAPE ONLY — this
/// PR neither reads a report nor compares against these caps.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct QualityLimits {
    /// Ceiling on the projected cascade-severity label (e.g. `"signature_or_vis"`), mirroring
    /// `QualityDeltaReport::cascade`. `None` ⇒ no cascade ceiling.
    #[serde(default)]
    pub max_cascade: Option<String>,
    /// Ceiling on the count of projected visibility-widening deltas, mirroring
    /// `QualityDeltaReport::visibility_delta_count`. `None` ⇒ no limit.
    #[serde(default)]
    pub max_visibility_deltas: Option<usize>,
    /// Ceiling on the count of projected complexity-regression deltas, mirroring
    /// `QualityDeltaReport::complexity_delta_count`. `None` ⇒ no limit.
    #[serde(default)]
    pub max_complexity_deltas: Option<usize>,
    /// Ceiling on the count of projected new call-edge deltas, mirroring
    /// `QualityDeltaReport::call_edge_delta_count`. `None` ⇒ no limit.
    #[serde(default)]
    pub max_call_edge_deltas: Option<usize>,
}

/// A project's sanctioned boundary allowlist (PR-21): an ORDERED list of exceptions a workspace has
/// explicitly declared for gate findings. Replaces the PR-20 `Vec<String>` skeleton.
///
/// Each entry names a gate ORIGIN and/or a BOUNDARY path a finding is excused at (see
/// [`BoundaryAllowlistEntry`]). [`Self::matches`] is a PURE decision (no I/O) the runtime uses to
/// ANNOTATE a wire gate reason with the entry that excused it — audit only. It does NOT change what a
/// gate refuses, and because it lives in project config (`rmc.toml`) rather than a per-call parameter,
/// it is not an agent-editable bypass channel.
///
/// `#[serde(transparent)]` so the TOML surface is a plain array-of-tables under the `allowlist` key
/// (`[[enforcement.allowlist]]`), default-empty. This is deliberately NOT a glob / policy DSL —
/// matching is exact-or-simple-prefix only. Entries must spell the emitted gate identifiers exactly:
/// `origin` is the stable gate slug, and `boundary` is the gate producer's emitted qualified path or
/// file/node identifier. This layer intentionally does not trim, case-fold, canonicalize path
/// separators, or otherwise normalize; tests lock that contract so allowlist provenance remains
/// auditable.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct BoundaryAllowlist {
    /// The sanctioned exceptions, tried in order; the first match wins.
    pub entries: Vec<BoundaryAllowlistEntry>,
}

impl BoundaryAllowlist {
    /// Whether the allowlist has no entries (excuses nothing) — the default.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of sanctioned exception entries (the count the enforcement report surfaces).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The FIRST entry that excuses a gate finding of `origin` at `boundary`, or `None` if none does
    /// (PR-21). `origin` is the finding's coarse gate-origin slug (`visibility` / `cycle` / …);
    /// `boundary` is its affected-item identifier (a qualified path / node id), or `None` for a
    /// whole-edit finding. PURE — no I/O; the load-bearing allowlist decision, unit-tested directly.
    pub fn matches(&self, origin: &str, boundary: Option<&str>) -> Option<AllowlistHit> {
        self.entries
            .iter()
            .enumerate()
            .find_map(|(entry_index, entry)| {
                entry
                    .matches(origin, boundary)
                    .map(|match_kind| AllowlistHit {
                        entry_index,
                        origin: entry.origin.clone(),
                        boundary: entry.boundary.clone(),
                        match_kind,
                    })
            })
    }
}

/// One sanctioned exception in a [`BoundaryAllowlist`] (PR-21). An entry excuses a finding when BOTH
/// its (optional) constraints hold:
/// - `origin` (e.g. `"visibility"`): the finding's gate-origin slug must equal it EXACTLY; `None`
///   ⇒ the entry does not constrain origin (any gate).
/// - `boundary` (e.g. `"mycrate::legacy"`): the finding's boundary path must equal it EXACTLY, or —
///   when `prefix = true` — have it as a path-COMPONENT prefix (matching only at a `::` or `/`
///   separator, so `mycrate::legacy` excuses `mycrate::legacy::a` but NOT `mycrate::legacy_secret`);
///   `None` ⇒ the entry does not constrain the boundary (any item of the matched origin).
///
/// An entry that constrains NEITHER excuses NOTHING — a fail-safe so an empty/typoed entry can never
/// become a blanket bypass. This is intentionally minimal: no globs, no regex, no policy language.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryAllowlistEntry {
    /// Gate-origin slug this entry excuses (exact match); `None` ⇒ any origin.
    #[serde(default)]
    pub origin: Option<String>,
    /// Boundary path this entry excuses (exact, or a leading prefix when `prefix`); `None` ⇒ any
    /// boundary.
    #[serde(default)]
    pub boundary: Option<String>,
    /// When `true`, `boundary` matches a finding boundary that has it as a path-COMPONENT prefix
    /// (only at a `::`/`/` separator — `crate::a` does not match `crate::ab`); when `false` (default)
    /// the boundary must match exactly.
    #[serde(default)]
    pub prefix: bool,
}

impl BoundaryAllowlistEntry {
    /// Does this entry excuse a finding of `origin` at `boundary`? Returns HOW its boundary matched,
    /// or `None` when the entry does not apply. See the type docs for the exact/prefix/origin-only
    /// rules; an entry constraining nothing returns `None` (fail-safe).
    fn matches(&self, origin: &str, boundary: Option<&str>) -> Option<BoundaryMatch> {
        // Fail-safe: an entry with neither constraint excuses nothing (never a blanket bypass).
        if self.origin.is_none() && self.boundary.is_none() {
            return None;
        }
        // The origin constraint, when present, must match exactly.
        if let Some(want) = self.origin.as_deref()
            && want != origin
        {
            return None;
        }
        match self.boundary.as_deref() {
            // No boundary constraint → any boundary of the matched origin qualifies.
            None => Some(BoundaryMatch::OriginOnly),
            Some(pattern) => {
                // The entry demands a specific boundary, so a finding without one cannot match.
                let found = boundary?;
                if self.prefix {
                    boundary_has_prefix(found, pattern).then_some(BoundaryMatch::Prefix)
                } else if found == pattern {
                    Some(BoundaryMatch::Exact)
                } else {
                    None
                }
            }
        }
    }
}

/// Component-aware path-prefix test for a `prefix = true` allowlist entry: `found` must be `pattern`
/// itself, OR `pattern` followed by a path separator (`::` for a qualified item path, `/` for a file
/// path). So `crate::legacy` matches `crate::legacy` and `crate::legacy::a` but NOT the UNRELATED
/// `crate::legacy_secret` — a raw substring `starts_with` would wrongly excuse the latter, an
/// over-broad match that would defeat the allowlist's auditability. An empty `pattern` never matches
/// (it would otherwise excuse every boundary of the origin).
fn boundary_has_prefix(found: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    if found == pattern {
        return true;
    }
    match found.strip_prefix(pattern) {
        Some(rest) => rest.starts_with("::") || rest.starts_with('/'),
        None => false,
    }
}

/// How a [`BoundaryAllowlistEntry`]'s boundary constraint matched a finding (PR-21) — recorded on the
/// [`AllowlistHit`] so the audit trail shows WHY the exception applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryMatch {
    /// The entry's `boundary` equalled the finding's boundary exactly.
    Exact,
    /// The entry's `boundary` was a leading prefix of the finding's boundary (`prefix = true`).
    Prefix,
    /// The entry constrained only the origin (no `boundary`), so any boundary of that origin matched.
    OriginOnly,
}

/// The record of WHICH allowlist entry excused a gate finding, and WHY (PR-21). The runtime attaches
/// this to a wire gate reason so an allowlisted finding is VISIBLY, structurally distinct from a
/// non-allowlisted one — a sanctioned, auditable exception, never a silent bypass.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct AllowlistHit {
    /// Position of the matched entry in the allowlist — which sanctioned exception applied.
    pub entry_index: usize,
    /// The matched entry's origin constraint (`None` ⇒ the entry did not constrain origin).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The matched entry's boundary constraint (`None` ⇒ the entry did not constrain the boundary).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary: Option<String>,
    /// How the boundary matched.
    pub match_kind: BoundaryMatch,
}

#[cfg(test)]
#[path = "../tests/enforcement_tests.rs"]
mod tests;
