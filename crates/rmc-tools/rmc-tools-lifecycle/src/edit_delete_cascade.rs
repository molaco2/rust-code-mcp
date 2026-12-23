//! Session-based bounded `delete_cascade` discovery under `simulate`, with optional direct
//! stateless `PlanToken` minting for 2-call bounded delete (`simulate` -> `act`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;

use rmc_runtime::readiness::{ReadinessEvidence, SessionEvidence, SessionSource};
use rmc_runtime::{ReadFreshness, RuntimeState};

use crate::edit_params::{
    DeleteCascadeParams, DeleteCascadeWitnessDto, SimulateDeleteCascadeParams, VerbTargetDto,
};
use crate::response::{ReadinessRefusal, internal_error, json_result};

/// Request kind label for `delete_cascade` responses.
pub const DELETE_CASCADE: &str = "delete_cascade";

/// Bytes of one `delete_cascade` response as sent (C-BUDGET). Its counts are bounded
/// (`max_nodes`, `MAX_DELETE_CASCADE_SITES`), its names and paths are not: a larger response is
/// refused whole, never cut.
pub(crate) const MAX_DELETE_CASCADE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CascadeStatus {
    Ok,
    Partial,
    Incomplete,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct CascadeTimings {
    pub total_ms: u64,
}

/// The `delete_cascade` response: one bounded proposal (workspace-relative paths), plus optional
/// `gate`, `diff_summary`, paginated `diff`, `token`, and `quality` when `mint_token: true` and
/// the proposal is executable.
#[derive(Debug, Serialize)]
pub(crate) struct DeleteCascadeResponse {
    pub request_kind: &'static str,
    /// `ok` for a complete proposal (executable or not), `incomplete` when a coverage boundary
    /// stops it, `partial` when only a discovery bound stops it.
    pub status: CascadeStatus,
    pub proposal: DeleteCascadeProposalDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<rmc_runtime::GateVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<rmc_runtime::DiffSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<rmc_runtime::ReviewableDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<rmc_runtime::PlanToken>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<rmc_runtime::QualityDeltaReport>,
    pub diagnostics: Vec<serde_json::Value>,
    pub timings: CascadeTimings,
    pub token_cost: usize,
}

/// Execute `simulate` in `delete_cascade` mode:
/// - Validates target and `max_nodes` (`1..=256`) plus `hunk_limit` (`1..=100`).
/// - Refuses pending/interrupted, missing, or stale snapshots without rebuilding anything.
/// - Runs read-only `runtime.discover_delete_cascade(...)`.
/// - When `mint_token: true` and the proposal is `executable`, projects its exact witnessed
///   `bounded_delete` op via `runtime.simulate_edit_page(...)` and attaches `token`, `gate`,
///   `diff_summary`, paginated `diff`, and `quality` for 2-call bounded delete.
pub(crate) async fn simulate_delete_cascade(
    runtime: &RuntimeState,
    params: SimulateDeleteCascadeParams,
    session: SessionSource,
) -> Result<CallToolResult, McpError> {
    let started = Instant::now();
    if !(1..=100).contains(&params.hunk_limit) {
        return Err(McpError::invalid_params(
            "hunk_limit must be between 1 and 100",
            None,
        ));
    }
    let directory = params.workspace;
    let hunk_cursor = params.hunk_cursor;
    let hunk_limit = params.hunk_limit;
    let DeleteCascadeParams {
        target: _,
        max_nodes: _,
        full_policy_identity,
        mint_token,
    } = params.delete_cascade.clone();
    let (target, limits) = params
        .delete_cascade
        .validated()
        .map_err(|message| McpError::invalid_params(message, None))?;

    let refused = |refusal: ReadinessRefusal| {
        json_result(&DeleteCascadeSetupRefusal {
            request_kind: DELETE_CASCADE,
            refusal,
        })
    };
    let dir_path = PathBuf::from(&directory);
    let workspace = match runtime.admit_workspace(&dir_path) {
        Ok(workspace) => workspace,
        Err(_) if matches!(session, SessionSource::Observe) => {
            return refused(ReadinessRefusal::pending_or_interrupted(directory));
        }
        Err(error) => return Err(internal_error("admit_workspace")(error)),
    };

    // Acquire the per-call writer lease and check `.rmc-journal` BEFORE snapshot/pending readiness
    // checks: a live writer always returns `busy`, and a staged journal always returns callable
    // `act(action="recover")` even if the interrupted transaction left sources stale or pending.
    if let Err(error) = runtime.check_edit_lease_and_journal(&dir_path).await {
        if let Some(refusal) =
            crate::runtime::workspace_operation_refusal(runtime, &directory, &error)
        {
            return json_result(&refusal);
        }
        return Err(internal_error("check_edit_lease_and_journal")(error));
    }

    if let SessionSource::Given(given) = &session
        && given.freshness == ReadFreshness::PendingOrInterrupted
    {
        return refused(ReadinessRefusal::pending_or_interrupted(directory));
    }
    let workspace_lock = runtime
        .workspace_locks()
        .lock_shared_root(&workspace, &dir_path)
        .await;
    let (admission_runtime, admission_directory) = (runtime.clone(), directory.clone());
    let (workspace_lock, admission) = workspace_lock
        .run_blocking(
            move |guard| -> Result<(SessionEvidence, Option<ReadinessRefusal>), McpError> {
                let directory = admission_directory;
                let session = match session {
                    SessionSource::Observe => admission_runtime.observe_session(guard),
                    SessionSource::Given(session) => session,
                };
                if session.freshness == ReadFreshness::PendingOrInterrupted {
                    return Ok((
                        session,
                        Some(ReadinessRefusal::pending_or_interrupted(directory)),
                    ));
                }
                let evidence = ReadinessEvidence::observe(
                    &admission_runtime,
                    guard,
                    SessionSource::Given(session),
                    None,
                )
                .map_err(internal_error("workspace_graph_store"))?;
                let session = evidence.session().clone();
                let snapshot = match evidence.snapshot_result() {
                    Ok(Some(snapshot)) => snapshot,
                    Ok(None) => {
                        return Ok((
                            session,
                            Some(ReadinessRefusal::requires_hypergraph(directory)),
                        ));
                    }
                    Err(error) => {
                        return Err(McpError::internal_error(
                            format!("open_current: {error:#}"),
                            None,
                        ));
                    }
                };
                let stale = match evidence.fingerprint() {
                    Some(Ok(current)) if current == snapshot.fingerprint() => None,
                    Some(Ok(current)) => Some(ReadinessRefusal::stale_snapshot(
                        directory.as_str(),
                        snapshot.fingerprint(),
                        current,
                    )),
                    Some(Err(_)) | None => Some(ReadinessRefusal::stale_snapshot_unfingerprinted(
                        directory.as_str(),
                    )),
                };
                Ok((
                    session,
                    stale.map(|mut refusal| {
                        refusal.retry = None;
                        refusal
                    }),
                ))
            },
        )
        .await
        .map_err(|error| {
            McpError::internal_error(
                format!("delete_cascade admission task failed: {error}"),
                None,
            )
        })?;
    drop(workspace_lock);
    let (_session, refusal) = admission?;
    if let Some(refusal) = refusal {
        return refused(refusal);
    }

    let host_roots = [
        directory.clone(),
        workspace.admitted_label().display().to_string(),
    ];
    let raw_proposal = match runtime
        .discover_delete_cascade(&dir_path, &target, limits)
        .await
    {
        Ok(proposal) => proposal,
        Err(error) => {
            if let Some(refusal) =
                crate::runtime::workspace_operation_refusal(runtime, &directory, &error)
            {
                return json_result(&refusal);
            }
            let error = runtime
                .setup_of(&workspace, &error)
                .map_or(error, anyhow::Error::from);
            return delete_cascade_error(&directory, &target, error, &host_roots);
        }
    };
    let proposal = DeleteCascadeProposalDto::of(
        &raw_proposal,
        limits,
        &host_roots,
        CascadeCallContext {
            workspace: &directory,
            full_policy_identity,
            mint_token,
            hunk_cursor,
            hunk_limit,
        },
    )?;
    let status = proposal_status(&proposal);

    let (gate, diff_summary, diff, token, quality) = if mint_token == Some(true)
        && proposal.executable
        && let Some(bounded_verb) = raw_proposal.bounded_delete()
    {
        match runtime
            .simulate_edit_page(&dir_path, &bounded_verb, hunk_cursor, hunk_limit)
            .await
        {
            Ok(simulated) => (
                Some(simulated.gate),
                Some(simulated.diff_summary),
                Some(simulated.diff),
                Some(simulated.token),
                Some(simulated.quality),
            ),
            Err(error) => {
                if let Some(refusal) =
                    crate::runtime::workspace_operation_refusal(runtime, &directory, &error)
                {
                    return json_result(&refusal);
                }
                let error = runtime
                    .setup_of(&workspace, &error)
                    .map_or(error, anyhow::Error::from);
                return delete_cascade_error(&directory, &target, error, &host_roots);
            }
        }
    } else {
        (None, None, None, None, None)
    };

    let mut response = DeleteCascadeResponse {
        request_kind: DELETE_CASCADE,
        status,
        proposal,
        gate,
        diff_summary,
        diff,
        token,
        quality,
        diagnostics: Vec::new(),
        timings: CascadeTimings::default(),
        token_cost: 0,
    };
    response.timings.total_ms = started.elapsed().as_millis() as u64;
    response.token_cost = serde_json::to_string(&response)
        .map(|json| json.len() / 4)
        .unwrap_or(0);
    delete_cascade_result(&response, &target)
}

/// The status of a proposal:
/// - `ok`: complete (every reverse use was found and classified);
/// - `incomplete`: a coverage boundary (`incomplete_coverage`) stops it;
/// - `partial`: only a discovery bound (`budget`) stops it.
pub(crate) fn proposal_status(proposal: &DeleteCascadeProposalDto) -> CascadeStatus {
    if proposal.complete {
        CascadeStatus::Ok
    } else if proposal
        .boundaries
        .iter()
        .any(|boundary| boundary.kind == CascadeBoundaryKindDto::IncompleteCoverage)
    {
        CascadeStatus::Incomplete
    } else {
        CascadeStatus::Partial
    }
}

/// The response, or an `incomplete_coverage` refusal (nothing of the proposal) over
/// [`MAX_DELETE_CASCADE_RESPONSE_BYTES`].
pub(crate) fn delete_cascade_result(
    response: &DeleteCascadeResponse,
    target: &rmc_edit_driver::VerbTarget,
) -> Result<CallToolResult, McpError> {
    let body = serde_json::to_string_pretty(response).map_err(|error| {
        McpError::internal_error(format!("failed to serialize result: {error}"), None)
    })?;
    if body.len() <= MAX_DELETE_CASCADE_RESPONSE_BYTES {
        return Ok(CallToolResult::success(vec![ContentBlock::text(body)]));
    }
    let message = format!(
        "the delete cascade response is {} bytes, over its bound of {MAX_DELETE_CASCADE_RESPONSE_BYTES} bytes \
        (MAX_DELETE_CASCADE_RESPONSE_BYTES); nothing of the proposal is returned: lower max_nodes or discover from another root",
        body.len()
    );
    let refusal = rmc_edit_driver::EditRefusal::new(
        rmc_edit_driver::EditRefusalCode::IncompleteCoverage,
        DELETE_CASCADE,
        rmc_edit_driver::EditRefusalStage::Plan,
        rmc_edit_driver::EditRefusalOperand::Parameter,
        Some(target.label()),
        message,
    );
    json_result(&DeleteCascadeRefused {
        request_kind: DELETE_CASCADE,
        status: "refused",
        refusal,
    })
}

/// Classify a discovery error as structured readiness/edit refusal data without leaking host roots.
pub(crate) fn delete_cascade_error(
    directory: &str,
    target: &rmc_edit_driver::VerbTarget,
    error: anyhow::Error,
    host_roots: &[String],
) -> Result<CallToolResult, McpError> {
    if let Some(setup) = error.downcast_ref::<rmc_runtime::SetupRequired>() {
        return json_result(&DeleteCascadeSetupRefusal {
            request_kind: DELETE_CASCADE,
            refusal: ReadinessRefusal::requires_unit_inputs(directory, setup),
        });
    }
    let readiness = match (
        error.downcast_ref::<rmc_runtime::EditSessionError>(),
        error.downcast_ref::<rmc_edit_driver::EditError>(),
    ) {
        (Some(rmc_runtime::EditSessionError::SnapshotMissing(_)), _) => {
            Some(ReadinessRefusal::requires_hypergraph(directory))
        }
        (Some(rmc_runtime::EditSessionError::StaleSnapshot(_)), _) => {
            let mut refusal = ReadinessRefusal::stale_snapshot_unfingerprinted(directory);
            // No stale retry: delete_cascade never serves a stale snapshot.
            refusal.retry = None;
            Some(refusal)
        }
        (_, Some(rmc_edit_driver::EditError::RefreshNeeded { .. })) => {
            Some(ReadinessRefusal::pending_or_interrupted(directory))
        }
        _ => None,
    };
    if let Some(refusal) = readiness {
        return json_result(&DeleteCascadeSetupRefusal {
            request_kind: DELETE_CASCADE,
            refusal,
        });
    }
    let context = rmc_edit_driver::EditVerb::BoundedDelete {
        root: target.clone(),
        dependents: Vec::new(),
        witness: None,
    };
    if let Some(edit_error) = error.downcast_ref::<rmc_edit_driver::EditError>()
        && let Some(mut refusal) = rmc_edit_driver::EditRefusal::from_error(&context, edit_error)
    {
        refusal.verb = DELETE_CASCADE.to_owned();
        refusal.message = scrub_host_roots(&refusal.message, host_roots);
        return json_result(&DeleteCascadeRefused {
            request_kind: DELETE_CASCADE,
            status: "refused",
            refusal,
        });
    }
    Err(McpError::internal_error(
        scrub_host_roots(
            &format!("delete_cascade discovery failed: {error:#}"),
            host_roots,
        ),
        None,
    ))
}

#[derive(Debug, Serialize)]
struct DeleteCascadeSetupRefusal {
    request_kind: &'static str,
    #[serde(flatten)]
    refusal: ReadinessRefusal,
}

#[derive(Debug, Serialize)]
struct DeleteCascadeRefused {
    request_kind: &'static str,
    status: &'static str,
    refusal: rmc_edit_driver::EditRefusal,
}

/// The typed wire form of [`rmc_edit_driver::DeleteCascadeProposal`]. Bounded: it names at most
/// `limits.max_nodes` visited nodes and `limits.max_sites` sites, and an executable proposal
/// selects at most 32 items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct DeleteCascadeProposalDto {
    pub root: String,
    pub root_qualified_name: Option<String>,
    pub selected: Vec<CascadeNodeDto>,
    pub boundaries: Vec<CascadeBoundaryDto>,
    pub complete: bool,
    pub executable: bool,
    pub identity: CascadeIdentityDto,
    pub digest: String,
    pub limits: CascadeLimitsDto,
    pub witness: Option<DeleteCascadeWitnessDto>,
    pub bounded_delete: Option<CascadeApplyOp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CascadeNodeDto {
    pub node_id: String,
    pub qualified_name: String,
    pub item_kind: String,
    pub file: String,
    pub byte_start: u32,
    pub byte_end: u32,
    pub sites: Vec<CascadeSiteDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CascadeSiteDto {
    pub file: String,
    pub byte_start: u32,
    pub byte_end: u32,
    pub reason: CascadeReasonDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CascadeReasonDto {
    Root,
    Uses { target: String },
    ImportRemoved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CascadeBoundaryDto {
    pub kind: CascadeBoundaryKindDto,
    pub node_id: Option<String>,
    pub qualified_name: Option<String>,
    pub file: Option<String>,
    pub detail: String,
    pub sites: Vec<CascadeSiteDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<CascadeBlockedByDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<CascadeNextStepDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CascadeBlockedByDto {
    pub capability: String,
    pub scope: String,
    pub state: CascadeCoverageStateDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_count: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CascadeCoverageStateDto {
    Incomplete,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CascadeNextStepDto {
    pub reason: String,
    pub tool: String,
    pub request: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CascadeBoundaryKindDto {
    OpenReachability,
    UnknownReachability,
    Visibility,
    EntryRoot,
    NonLeaf,
    UnattributedConsumer,
    UnsupportedRewrite,
    IncompleteCoverage,
    MultipleContexts,
    Attribute,
    Budget,
    ApplyBound,
    ApplyRefused,
}

impl From<rmc_edit_driver::CascadeBoundaryKind> for CascadeBoundaryKindDto {
    fn from(value: rmc_edit_driver::CascadeBoundaryKind) -> Self {
        use rmc_edit_driver::CascadeBoundaryKind as Kind;
        match value {
            Kind::OpenReachability => Self::OpenReachability,
            Kind::UnknownReachability => Self::UnknownReachability,
            Kind::Visibility => Self::Visibility,
            Kind::EntryRoot => Self::EntryRoot,
            Kind::NonLeaf => Self::NonLeaf,
            Kind::UnattributedConsumer => Self::UnattributedConsumer,
            Kind::UnsupportedRewrite => Self::UnsupportedRewrite,
            Kind::IncompleteCoverage => Self::IncompleteCoverage,
            Kind::MultipleContexts => Self::MultipleContexts,
            Kind::Attribute => Self::Attribute,
            Kind::Budget => Self::Budget,
            Kind::ApplyBound => Self::ApplyBound,
            Kind::ApplyRefused => Self::ApplyRefused,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CascadeIdentityDto {
    pub graph_id: String,
    pub policy_identity_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_identity: Option<String>,
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CascadeLimitsDto {
    pub max_nodes: usize,
    pub max_sites: usize,
}

/// The exact witnessed `bounded_delete` of an executable proposal, in the `simulate`/`act` `op`
/// wire form ([`crate::edit_params::EditOp`]): pass it unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum CascadeApplyOp {
    BoundedDelete {
        root: VerbTargetDto,
        dependents: Vec<VerbTargetDto>,
        witness: DeleteCascadeWitnessDto,
    },
}

fn item_kind_label(kind: rmc_graph_model::ItemKind) -> Result<String, McpError> {
    match serde_json::to_value(kind).map_err(|e| {
        McpError::internal_error(format!("failed to serialize item kind: {e}"), None)
    })? {
        serde_json::Value::String(label) => Ok(label),
        other => Err(McpError::internal_error(
            format!("item kind serialized as {other}"),
            None,
        )),
    }
}

/// Caller-supplied request context used only to construct verbatim callable `next_step` tool
/// arguments (never copied into proposal evidence, file paths, detail prose, or witnesses).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CascadeCallContext<'a> {
    pub workspace: &'a str,
    pub full_policy_identity: Option<bool>,
    pub mint_token: Option<bool>,
    pub hunk_cursor: usize,
    pub hunk_limit: usize,
}

impl DeleteCascadeProposalDto {
    pub(crate) fn of(
        proposal: &rmc_edit_driver::DeleteCascadeProposal,
        limits: rmc_edit_driver::DeleteCascadeLimits,
        host_roots: &[String],
        ctx: CascadeCallContext<'_>,
    ) -> Result<Self, McpError> {
        let full_policy_identity = ctx.full_policy_identity == Some(true);
        let site = |site: &rmc_edit_driver::CascadeSite| -> Result<CascadeSiteDto, McpError> {
            let reason = match site.reason {
                rmc_edit_driver::CascadeReason::Root => CascadeReasonDto::Root,
                rmc_edit_driver::CascadeReason::Uses { target } => CascadeReasonDto::Uses {
                    target: target.to_hex(),
                },
                rmc_edit_driver::CascadeReason::ImportRemoved => CascadeReasonDto::ImportRemoved,
            };
            Ok(CascadeSiteDto {
                file: workspace_relative(&site.file)?,
                byte_start: site.start,
                byte_end: site.end,
                reason,
            })
        };
        let sites = |sites: &[rmc_edit_driver::CascadeSite]| {
            sites.iter().map(site).collect::<Result<Vec<_>, _>>()
        };
        let selected = proposal
            .selected
            .iter()
            .map(|node| -> Result<CascadeNodeDto, McpError> {
                Ok(CascadeNodeDto {
                    node_id: node.node.to_hex(),
                    qualified_name: node.qualified_name.clone(),
                    item_kind: item_kind_label(node.item_kind)?,
                    file: workspace_relative(&node.file)?,
                    byte_start: node.start,
                    byte_end: node.end,
                    sites: sites(&node.sites)?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let boundaries = proposal
            .boundaries
            .iter()
            .map(|boundary| -> Result<CascadeBoundaryDto, McpError> {
                Ok(CascadeBoundaryDto {
                    kind: boundary.kind.into(),
                    node_id: boundary.node.map(|node| node.to_hex()),
                    qualified_name: boundary.qualified_name.clone(),
                    file: boundary
                        .file
                        .as_deref()
                        .map(workspace_relative)
                        .transpose()?,
                    detail: scrub_host_roots(&boundary.detail, host_roots),
                    sites: sites(&boundary.sites)?,
                    blocked_by: blocked_by(boundary),
                    next_step: next_step(boundary, proposal.root, limits, ctx),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let files = proposal
            .identity
            .files
            .iter()
            .map(|(path, hash)| Ok::<_, McpError>((workspace_relative(path)?, hash.clone())))
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let root_qualified_name = proposal
            .selected
            .iter()
            .find(|node| node.node == proposal.root)
            .map(|node| node.qualified_name.clone())
            .or_else(|| {
                proposal
                    .boundaries
                    .iter()
                    .find(|boundary| boundary.node == Some(proposal.root))
                    .and_then(|boundary| boundary.qualified_name.clone())
            });
        let bounded_delete = match proposal.bounded_delete() {
            Some(rmc_edit_driver::EditVerb::BoundedDelete {
                root,
                dependents,
                witness: Some(witness),
            }) => Some(CascadeApplyOp::BoundedDelete {
                root: VerbTargetDto::from(&root),
                dependents: dependents.iter().map(VerbTargetDto::from).collect(),
                witness: witness.into(),
            }),
            None => None,
            Some(other) => {
                return Err(McpError::internal_error(
                    format!(
                        "an executable delete cascade proposal lowered to an unexpected verb `{}`",
                        other.label()
                    ),
                    None,
                ));
            }
        };
        let witness = match &bounded_delete {
            Some(CascadeApplyOp::BoundedDelete { witness, .. }) => Some(witness.clone()),
            None => None,
        };
        Ok(Self {
            root: proposal.root.to_hex(),
            root_qualified_name,
            selected,
            boundaries,
            complete: proposal.complete,
            executable: proposal.executable,
            identity: CascadeIdentityDto {
                graph_id: proposal.identity.graph_id.clone(),
                policy_identity_digest: short_sha256(&proposal.identity.policy_identity),
                policy_identity: full_policy_identity
                    .then(|| proposal.identity.policy_identity.clone()),
                files,
            },
            digest: proposal.digest.clone(),
            limits: CascadeLimitsDto {
                max_nodes: limits.max_nodes,
                max_sites: rmc_edit_driver::MAX_DELETE_CASCADE_SITES,
            },
            witness,
            bounded_delete,
        })
    }
}

fn short_sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    rmc_graph_model::hex_encode(&Sha256::digest(text.as_bytes()))[..16].to_owned()
}

fn blocked_by(boundary: &rmc_edit_driver::CascadeBoundary) -> Option<CascadeBlockedByDto> {
    let block = boundary.blocked_by.as_ref()?;
    let capability = serde_json::to_value(block.capability)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| block.capability.words().replace(' ', "_"));
    let scope = match (&boundary.qualified_name, boundary.node) {
        (Some(name), Some(node)) if node == block.scope => name.clone(),
        _ => block.scope.to_hex(),
    };
    Some(CascadeBlockedByDto {
        capability,
        scope,
        state: if block.gap_count.is_some() {
            CascadeCoverageStateDto::Incomplete
        } else {
            CascadeCoverageStateDto::Missing
        },
        gap_count: block.gap_count,
    })
}

fn next_step(
    boundary: &rmc_edit_driver::CascadeBoundary,
    root: rmc_graph_model::NodeId,
    limits: rmc_edit_driver::DeleteCascadeLimits,
    ctx: CascadeCallContext<'_>,
) -> Option<CascadeNextStepDto> {
    use rmc_edit_driver::CascadeBoundaryKind as Kind;
    use rmc_graph_model::SemanticCapability;
    match (
        boundary.kind,
        &boundary.blocked_by,
        &boundary.qualified_name,
    ) {
        (Kind::IncompleteCoverage, Some(block), Some(name)) => match block.capability {
            SemanticCapability::References => Some(CascadeNextStepDto {
                reason: format!(
                    "see the known callers of `{name}` and its call gaps; check the uses that the gaps can hide before you delete it by hand"
                ),
                tool: "observe".to_owned(),
                request: serde_json::json!({
                    "workspace": ctx.workspace,
                    "request": {
                        "lens": "show_callers",
                        "params": {
                            "qualified_name": name,
                            "depth": 1,
                        },
                    },
                }),
            }),
            SemanticCapability::Bindings => Some(CascadeNextStepDto {
                reason: format!(
                    "see the known re-exports of `{name}`; check the bindings that the gaps can hide before you delete it by hand"
                ),
                tool: "observe".to_owned(),
                request: serde_json::json!({
                    "workspace": ctx.workspace,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": name,
                            "steps": [{ "step": "follow_trail", "kind": "re_export_chain" }],
                        },
                    },
                }),
            }),
            _ => None,
        },
        (Kind::Budget, _, _) if limits.max_nodes < rmc_edit_driver::MAX_DELETE_CASCADE_NODES => {
            let mut cascade = serde_json::Map::new();
            cascade.insert(
                "target".to_owned(),
                serde_json::json!({ "kind": "node", "hex": root.to_hex() }),
            );
            cascade.insert(
                "max_nodes".to_owned(),
                serde_json::json!(rmc_edit_driver::MAX_DELETE_CASCADE_NODES),
            );
            if let Some(full) = ctx.full_policy_identity {
                cascade.insert("full_policy_identity".to_owned(), serde_json::json!(full));
            }
            if let Some(mint) = ctx.mint_token {
                cascade.insert("mint_token".to_owned(), serde_json::json!(mint));
            }
            let mut request = serde_json::Map::new();
            request.insert("workspace".to_owned(), serde_json::json!(ctx.workspace));
            request.insert(
                "delete_cascade".to_owned(),
                serde_json::Value::Object(cascade),
            );
            if ctx.hunk_cursor != 0 {
                request.insert("hunk_cursor".to_owned(), serde_json::json!(ctx.hunk_cursor));
            }
            if ctx.hunk_limit != 20 {
                request.insert("hunk_limit".to_owned(), serde_json::json!(ctx.hunk_limit));
            }
            Some(CascadeNextStepDto {
                reason: format!(
                    "discovery stopped at max_nodes {}; run it again with the largest bound, {}",
                    limits.max_nodes,
                    rmc_edit_driver::MAX_DELETE_CASCADE_NODES
                ),
                tool: "simulate".to_owned(),
                request: serde_json::Value::Object(request),
            })
        }
        _ => None,
    }
}

fn workspace_relative(path: &str) -> Result<String, McpError> {
    use std::path::Component;
    let relative = !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if relative {
        Ok(path.to_owned())
    } else {
        Err(McpError::internal_error(
            "a delete cascade proposal names a path that is not workspace-relative",
            None,
        ))
    }
}

pub(crate) fn scrub_host_roots(text: &str, host_roots: &[String]) -> String {
    let delimiter = |c: char| c.is_whitespace() || "'\"`()[]{}<>,;:=|".contains(c);
    let mut text = text.to_owned();
    for root in host_roots
        .iter()
        .map(|root| root.trim_end_matches('/'))
        .filter(|root| !root.is_empty())
    {
        let mut scrubbed = String::with_capacity(text.len());
        let mut kept = 0;
        for (start, _) in text.match_indices(root) {
            let end = start + root.len();
            if start < kept || !text[..start].chars().next_back().is_none_or(delimiter) {
                continue;
            }
            match text[end..].chars().next() {
                Some('/') => {
                    scrubbed.push_str(&text[kept..start]);
                    kept = end + 1;
                }
                None => {
                    scrubbed.push_str(&text[kept..start]);
                    scrubbed.push('.');
                    kept = end;
                }
                Some(next) if delimiter(next) => {
                    scrubbed.push_str(&text[kept..start]);
                    scrubbed.push('.');
                    kept = end;
                }
                Some(_) => {}
            }
        }
        scrubbed.push_str(&text[kept..]);
        text = scrubbed;
    }
    text
}

#[cfg(test)]
#[path = "../tests/delete_cascade_tests.rs"]
mod tests;
