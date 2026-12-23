//! Compact opt-in edit tool surface (`simulate` and `act`).
//!
//! Thin adapters over the RA-free runtime seam ([`RuntimeState::simulate_edit_page`],
//! [`RuntimeState::check_edit_page`], [`RuntimeState::discover_delete_cascade`],
//! [`RuntimeState::act_edit`], [`RuntimeState::recover_workspace`]), which holds the workspace
//! exclusive lock and owns the stateless freshness token.
//!
//! - `simulate` unifies dry-run edit planning (`allow_rebuild: true`, default — refreshes stale
//!   snapshot, returns effects, paginated `ReviewableDiff`, `GateVerdict`, `quality`, and stateless
//!   `PlanToken`), strictly read-only dry-check (`allow_rebuild: false` — refuses missing & stale
//!   snapshots without rebuilding or running Cargo, never mints a token), and bounded
//!   `delete_cascade` discovery (with optional `mint_token: true` for 2-call bounded delete).
//! - `act` is the sole source-mutating verb: commits a structured edit (`op`, optional `token`) OR
//!   recovers an interrupted `.rmc-journal` transaction (`action: "recover"`).
//!
//! Refusals are DATA, not errors: gate refusals, stale-token refusals, and caller-actionable
//! [`EditError`] domain refusals are serialized in a SUCCESS [`CallToolResult`].

use std::path::PathBuf;

use rmcp::{
    ErrorData as McpError,
    model::{CallToolResult, ContentBlock},
};

use rmc_edit_driver::{EditError, EditRefusal, EditVerb};
use rmc_runtime::readiness::SessionSource;
use rmc_runtime::{EditSessionError, RuntimeState};

#[path = "edit_delete_cascade.rs"]
pub mod delete_cascade;

use crate::edit_params::{
    ActApplyParams, ActEditParams, ActRequest, SimulateEditParams, SimulateOpParams,
    SimulateRequest,
};
use crate::response::{
    ReadinessRefusal, SnapshotAdmission, admit_workspace_snapshot, unit_inputs_refusal,
};

/// Project an edit (`op` with `allow_rebuild: true|false` + diff pagination) or run bounded
/// `delete_cascade` discovery (with optional `mint_token: true`) without modifying any files.
pub async fn simulate_edit(
    runtime: &RuntimeState,
    params: SimulateEditParams,
) -> Result<CallToolResult, McpError> {
    simulate_edit_with_session(runtime, params, SessionSource::Observe).await
}

/// Internal entry point allowing tests to pass an explicit [`SessionSource`] for `delete_cascade`.
pub async fn simulate_edit_with_session(
    runtime: &RuntimeState,
    params: SimulateEditParams,
    session: SessionSource,
) -> Result<CallToolResult, McpError> {
    match params.0 {
        SimulateRequest::Edit(op_params) => simulate_op(runtime, op_params).await,
        SimulateRequest::DeleteCascade(cascade_params) => {
            delete_cascade::simulate_delete_cascade(runtime, cascade_params, session).await
        }
    }
}

async fn simulate_op(
    runtime: &RuntimeState,
    params: SimulateOpParams,
) -> Result<CallToolResult, McpError> {
    if !(1..=100).contains(&params.hunk_limit) {
        return Err(McpError::invalid_params(
            "hunk_limit must be between 1 and 100",
            None,
        ));
    }
    let caller_workspace = params.workspace;
    let hunk_cursor = params.hunk_cursor;
    let hunk_limit = params.hunk_limit;
    let raw_op = params.raw_op;
    let verb = params
        .op
        .into_verb()
        .map_err(|message| McpError::invalid_params(message, None))?;
    let workspace = PathBuf::from(&caller_workspace);

    if !params.allow_rebuild {
        // Strictly read-only dry-check mode (exact parity with retired `check`): never rebuilds,
        // never creates `Cargo.lock`, never mints a `PlanToken`.
        return match runtime
            .check_edit_page(&workspace, &verb, hunk_cursor, hunk_limit)
            .await
        {
            Ok(checked) => json_result(&checked),
            Err(error) => check_error_to_result(
                runtime,
                &verb,
                &ReadOnlyCheckContext {
                    workspace: &workspace,
                    caller_workspace: &caller_workspace,
                    raw_op: raw_op.as_ref(),
                    hunk_cursor,
                    hunk_limit,
                },
                error,
            ),
        };
    }

    // Check writer lease and unrecovered `.rmc-journal` BEFORE missing-snapshot refusal so a busy
    // writer always returns `busy` and a staged journal always returns callable `act(recover)`.
    if runtime.admit_workspace(&workspace).is_ok()
        && let Err(error) = runtime.check_edit_lease_and_journal(&workspace).await
        && let Some(refusal) =
            crate::runtime::workspace_operation_refusal(runtime, &caller_workspace, &error)
    {
        return json_result(&refusal);
    }

    // TM-05: `simulate` projects against an EXPLICITLY published snapshot, so admit the workspace
    // through the SHARED graph-read admission BEFORE the seam is entered. Without this the seam's
    // `ensure_snapshot_current` starts Cargo planning and a full native graph build for a workspace
    // that has no snapshot at all. A published snapshot keeps the seam's refresh semantics intact.
    match admit_workspace_snapshot(runtime, &caller_workspace)? {
        SnapshotAdmission::Ready(_snapshot) => {}
        SnapshotAdmission::RequiresSetup(refusal) => {
            let setup = match runtime.admit_workspace(std::path::Path::new(&caller_workspace)) {
                Ok(workspace) => runtime
                    .resolve_build_options_read_only(&workspace)
                    .await
                    .err(),
                Err(_) => None,
            };
            let refusal = setup.map_or(refusal, |setup| {
                ReadinessRefusal::requires_unit_inputs(&caller_workspace, &setup)
            });
            return json_result(&SimulateSetupPayload {
                refusal: &refusal,
                simulate_rebuilt_snapshot: false,
                retry_after_prepare: None,
                rebuild_alternative: None,
            });
        }
    }

    match runtime
        .simulate_edit_page(&workspace, &verb, hunk_cursor, hunk_limit)
        .await
    {
        Ok(simulated) => json_result(&simulated_wire_view(&simulated)?),
        Err(error) => seam_error_to_result(runtime, &verb, "simulate", &workspace, error),
    }
}

/// Sole source-mutating edit verb: apply an edit (immediate or deferred via `token`), OR recover
/// an interrupted `.rmc-journal` transaction (`action: "recover"`).
pub async fn act_edit(
    runtime: &RuntimeState,
    params: ActEditParams,
) -> Result<CallToolResult, McpError> {
    match params.0 {
        ActRequest::Recover(recover) => {
            crate::runtime::recover_workspace(runtime, &recover.workspace).await
        }
        ActRequest::Apply(ActApplyParams {
            workspace,
            action: _,
            op,
            token,
        }) => {
            let verb = op
                .into_verb()
                .map_err(|message| McpError::invalid_params(message, None))?;
            let workspace = PathBuf::from(workspace);
            match runtime.act_edit(&workspace, &verb, token).await {
                Ok(acted) => json_result(&acted),
                Err(error) => seam_error_to_result(runtime, &verb, "act", &workspace, error),
            }
        }
    }
}

/// The client view of a simulate result (P08 design §7.2): the effects' edit proof is projected
/// via [`rmc_edit_driver::EditProof::wire_summary`] so only its requirements (with summarized
/// consumer-scope closure), limits, input categories, digest, and read counts reach clients —
/// never per-file hashes or listings. The token keeps its `proof_digest`; `plan_hash` still commits
/// the complete proof.
fn simulated_wire_view(
    simulated: &rmc_runtime::SimulatedEdit,
) -> Result<serde_json::Value, McpError> {
    let encode = |error: serde_json::Error| {
        McpError::internal_error(format!("failed to serialize result: {error}"), None)
    };
    let mut value = serde_json::to_value(simulated).map_err(encode)?;
    if let (Some(proof), Some(effects)) = (simulated.effects.proof(), value.get_mut("effects")) {
        effects["proof"] = serde_json::to_value(proof.wire_summary()).map_err(encode)?;
    }
    Ok(value)
}

/// A structured edit-domain refusal returned as SUCCESS data (F3), NOT an `McpError`.
#[derive(serde::Serialize)]
struct EditRefusalPayload<'a> {
    outcome: &'static str,
    refusal: &'a EditRefusal,
}

fn seam_error_to_result(
    runtime: &RuntimeState,
    verb: &EditVerb,
    context: &str,
    workspace: &std::path::Path,
    error: anyhow::Error,
) -> Result<CallToolResult, McpError> {
    if let Some(refusal) = crate::runtime::workspace_operation_refusal(
        runtime,
        &workspace.display().to_string(),
        &error,
    ) {
        return json_result(&refusal);
    }
    if let Some(refusal) = unit_inputs_refusal(runtime, &workspace.display().to_string(), &error) {
        return match context {
            "simulate" => json_result(&SimulateSetupPayload {
                refusal: &refusal,
                simulate_rebuilt_snapshot: false,
                retry_after_prepare: None,
                rebuild_alternative: None,
            }),
            _ => json_result(&ActSetupPayload {
                refusal: &refusal,
                edit_applied: false,
            }),
        };
    }
    if let Some(edit_error) = error.downcast_ref::<EditError>()
        && let Some(refusal) = EditRefusal::from_error(verb, edit_error)
    {
        return json_result(&EditRefusalPayload {
            outcome: "refused",
            refusal: &refusal,
        });
    }
    Err(McpError::internal_error(
        format!("{context} failed: {error:#}"),
        None,
    ))
}

/// Context captured for strictly read-only (`allow_rebuild: false`) simulation error classification.
struct ReadOnlyCheckContext<'a> {
    workspace: &'a std::path::Path,
    caller_workspace: &'a str,
    raw_op: Option<&'a serde_json::Value>,
    hunk_cursor: usize,
    hunk_limit: usize,
}

/// Strictly read-only (`allow_rebuild: false`) simulation error classification: missing or stale
/// persisted snapshots return a structured readiness refusal without ever rebuilding or emitting
/// `allow_stale_snapshot` (which `simulate` rejects).
fn check_error_to_result(
    runtime: &RuntimeState,
    verb: &EditVerb,
    ctx: &ReadOnlyCheckContext<'_>,
    error: anyhow::Error,
) -> Result<CallToolResult, McpError> {
    let ReadOnlyCheckContext {
        workspace,
        caller_workspace,
        raw_op,
        hunk_cursor,
        hunk_limit,
    } = *ctx;
    if let Some(refusal) = unit_inputs_refusal(runtime, caller_workspace, &error) {
        return json_result(&SimulateSetupPayload {
            refusal: &refusal,
            simulate_rebuilt_snapshot: false,
            retry_after_prepare: None,
            rebuild_alternative: None,
        });
    }
    if let Some(session_error) = error.downcast_ref::<EditSessionError>() {
        match session_error {
            EditSessionError::SnapshotMissing(_) => {
                let refusal = ReadinessRefusal::requires_hypergraph(caller_workspace);
                return json_result(&SimulateSetupPayload {
                    refusal: &refusal,
                    simulate_rebuilt_snapshot: false,
                    retry_after_prepare: None,
                    rebuild_alternative: None,
                });
            }
            EditSessionError::StaleSnapshot(_) => {
                let mut refusal =
                    ReadinessRefusal::stale_snapshot_unfingerprinted(caller_workspace);
                // `simulate` has no `allow_stale_snapshot` parameter; never recommend it.
                refusal.retry = None;
                let (retry_after_prepare, rebuild_alternative) = match raw_op {
                    Some(op_json) => (
                        Some(CallableSimulateRetry {
                            after_setup: true,
                            tool: "simulate",
                            arguments: simulate_replay_arguments(
                                caller_workspace,
                                op_json,
                                false,
                                hunk_cursor,
                                hunk_limit,
                            ),
                        }),
                        Some(CallableSimulateAlternative {
                            note: "Alternative to explicit workspace(action=\"prepare\"): rebuilds the stale snapshot in place and mints a PlanToken instead of staying read-only.",
                            tool: "simulate",
                            arguments: simulate_replay_arguments(
                                caller_workspace,
                                op_json,
                                true,
                                hunk_cursor,
                                hunk_limit,
                            ),
                        }),
                    ),
                    None => (None, None),
                };
                return json_result(&SimulateSetupPayload {
                    refusal: &refusal,
                    simulate_rebuilt_snapshot: false,
                    retry_after_prepare,
                    rebuild_alternative,
                });
            }
            _ => return seam_error_to_result(runtime, verb, "simulate", workspace, error),
        }
    }
    seam_error_to_result(runtime, verb, "simulate", workspace, error)
}

fn simulate_replay_arguments(
    caller_workspace: &str,
    op_json: &serde_json::Value,
    allow_rebuild: bool,
    hunk_cursor: usize,
    hunk_limit: usize,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("workspace".to_owned(), serde_json::json!(caller_workspace));
    map.insert("op".to_owned(), op_json.clone());
    map.insert("allow_rebuild".to_owned(), serde_json::json!(allow_rebuild));
    if hunk_cursor != 0 {
        map.insert("hunk_cursor".to_owned(), serde_json::json!(hunk_cursor));
    }
    if hunk_limit != 20 {
        map.insert("hunk_limit".to_owned(), serde_json::json!(hunk_limit));
    }
    serde_json::Value::Object(map)
}

#[derive(serde::Serialize)]
struct CallableSimulateRetry {
    after_setup: bool,
    tool: &'static str,
    arguments: serde_json::Value,
}

#[derive(serde::Serialize)]
struct CallableSimulateAlternative {
    note: &'static str,
    tool: &'static str,
    arguments: serde_json::Value,
}

#[derive(serde::Serialize)]
struct ActSetupPayload<'a> {
    #[serde(flatten)]
    refusal: &'a ReadinessRefusal,
    edit_applied: bool,
}

#[derive(serde::Serialize)]
struct SimulateSetupPayload<'a> {
    #[serde(flatten)]
    refusal: &'a ReadinessRefusal,
    /// Always false: a refused simulate (including read-only `allow_rebuild: false`) never
    /// publishes or repairs a snapshot.
    simulate_rebuilt_snapshot: bool,
    /// Intent-preserving read-only replay to run after `setup_action` (`workspace(action="prepare")`).
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_prepare: Option<CallableSimulateRetry>,
    /// Explicit non-read-only alternative (`allow_rebuild: true`) that can refresh the snapshot
    /// and mint a `PlanToken`.
    #[serde(skip_serializing_if = "Option::is_none")]
    rebuild_alternative: Option<CallableSimulateAlternative>,
}

fn json_result<T: serde::Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let body = serde_json::to_string_pretty(value)
        .map_err(|e| McpError::internal_error(format!("failed to serialize result: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
}

#[cfg(test)]
#[path = "../tests/edit_tests.rs"]
mod tests;
