//! MCP session-bound edit result types (`SimulatedEdit`, `CheckedEdit`, `ActEdit`) and the
//! boundary-allowlist audit adapter over [`rmc_edit_driver`]'s presentation and gate types.

use std::collections::BTreeMap;

use serde::Serialize;

use rmc_config::config::{BoundaryAllowlist, BoundaryMatch};
use rmc_edit_driver::Effects;
use rmc_runtime_context::SetupRequired;

pub use rmc_edit_driver::{
    DiffSummary, DisplayPosition, EffectGroup, GateAllowlistHit, GateBoundaryMatch, GateReason,
    GateVerdict, MAX_TOKEN_BASE_HASHES, MAX_TOKEN_PROOF_FILES, PlanToken, QualityDeltaReport,
    ReviewableDiff, ReviewableHunk, TokenPreflightDrift, compute_plan_hash, current_token_hashes,
    diff_summary, mint_plan_token, plan_base_hashes, plan_write_target_hashes,
    quality_delta_report, reviewable_diff, token_base_hashes_bound, token_freshness_drift,
    token_identity_drift, token_paths_within_workspace, token_proof_drift, verify_token_on_disk,
};
#[doc(hidden)]
pub use rmc_edit_driver::{act_plan_base_hashes, hash_workspace_file};

#[cfg(test)]
#[doc(hidden)]
pub use rmc_runtime_edit_sessions::edit_sessions::hash_file;

/// Annotate each refusal reason in `verdict` with the sanctioned allowlist hit that excuses it,
/// when the project `allowlist` matches its `(origin, boundary)` provenance (PR-21). Audit-only:
/// never changes `GateVerdict::Refused` into `Pass`.
pub fn annotate_with_allowlist(verdict: &mut GateVerdict, allowlist: &BoundaryAllowlist) {
    verdict.annotate_reasons(|origin, boundary| {
        allowlist
            .matches(origin, boundary)
            .map(|hit| GateAllowlistHit {
                entry_index: hit.entry_index,
                origin: hit.origin,
                boundary: hit.boundary,
                match_kind: match hit.match_kind {
                    BoundaryMatch::Exact => GateBoundaryMatch::Exact,
                    BoundaryMatch::Prefix => GateBoundaryMatch::Prefix,
                    BoundaryMatch::OriginOnly => GateBoundaryMatch::OriginOnly,
                },
            })
    });
}

/// Result of `simulate`: the projected effects, the dry-gate verdict, paginated diff preview, and
/// the freshness token a deferred `act` must present. Nothing is applied; the session is not
/// advanced.
#[derive(Debug, Clone, Serialize)]
pub struct SimulatedEdit {
    pub effects: Effects,
    pub original_content_hashes: BTreeMap<String, String>,
    pub gate: GateVerdict,
    pub diff_summary: DiffSummary,
    pub diff: ReviewableDiff,
    pub token: PlanToken,
    pub quality: QualityDeltaReport,
}

/// Result of `check`: the dry-gate verdict + a diff preview. Never writes, never mints a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedEdit {
    pub gate: GateVerdict,
    pub diff_summary: DiffSummary,
    pub diff: ReviewableDiff,
    pub quality: QualityDeltaReport,
}

/// The freshness outcome of ONE domain after an applied `act` (PR-12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DomainFreshness {
    pub needed: bool,
    pub attempted: bool,
    pub succeeded: bool,
}

impl DomainFreshness {
    pub fn not_needed() -> Self {
        Self {
            needed: false,
            attempted: false,
            succeeded: false,
        }
    }

    pub fn refreshed() -> Self {
        Self {
            needed: true,
            attempted: true,
            succeeded: true,
        }
    }

    pub fn failed() -> Self {
        Self {
            needed: true,
            attempted: true,
            succeeded: false,
        }
    }
}

/// Structural freshness outcomes after an applied `act` (graph/session and BM25 search).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FreshnessReport {
    pub graph: DomainFreshness,
    pub search: DomainFreshness,
}

impl FreshnessReport {
    pub fn all_not_needed() -> Self {
        Self {
            graph: DomainFreshness::not_needed(),
            search: DomainFreshness::not_needed(),
        }
    }
}

/// Typed post-apply refresh setup requirement when unit inputs changed (P11-D13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefreshSetup {
    pub reason: String,
    pub next_step: String,
    pub capture_command: String,
    pub expected_path: String,
    pub message: String,
}

impl From<&SetupRequired> for RefreshSetup {
    fn from(setup: &SetupRequired) -> Self {
        Self {
            reason: setup.reason.code().to_owned(),
            next_step: setup.reason.next_step().to_owned(),
            capture_command: setup.capture_command(),
            expected_path: setup.expected_path.display().to_string(),
            message: setup.to_string(),
        }
    }
}

/// Result of `act`: either the apply outcome, or a refusal naming the drift channel that made a
/// deferred (token-bearing) plan stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum ActEdit {
    Applied {
        applied: bool,
        warnings: Vec<String>,
        edit_seq: Option<u64>,
        recovered_prior_transaction: bool,
        freshness: FreshnessReport,
        quality: QualityDeltaReport,
        #[serde(skip_serializing_if = "Option::is_none")]
        refresh_setup: Option<RefreshSetup>,
    },
    Refused {
        reason: String,
    },
}

impl ActEdit {
    pub fn set_freshness(&mut self, report: FreshnessReport) {
        if let ActEdit::Applied { freshness, .. } = self {
            *freshness = report;
        }
    }
}

#[cfg(test)]
#[path = "../tests/edit_plan_tests.rs"]
mod tests;
