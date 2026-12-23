//! Compact opt-in MCP edit request parameter types (`simulate` and `act`) over the shared
//! 25-variant [`rmc_edit_driver::EditOp`] wire contract.
//!
//! Lives in `rmc-tools-lifecycle` under `#[cfg(feature = "rust-edit")]` so `rmc-tools-params-request`
//! and `rmc-tools-discover` carry zero `rmc-edit*` dependencies even under `--all-features`.

use std::borrow::Cow;

pub use rmc_edit_driver::PlanToken;
pub use rmc_edit_driver::wire::*;
use rmc_edit_driver::{DeleteCascadeLimits, MAX_DELETE_CASCADE_NODES, VerbTarget};

fn default_allow_rebuild() -> bool {
    true
}

fn default_hunk_limit() -> usize {
    20
}

/// Parameters for `simulate` when projecting a structured edit operation.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SimulateOpParams {
    #[schemars(description = "Workspace root directory.")]
    pub workspace: String,
    #[schemars(description = "Edit operation to project (no files modified).")]
    pub op: EditOp,
    #[serde(default = "default_allow_rebuild")]
    #[schemars(
        description = "true (default): refresh stale snapshot and mint PlanToken; false: strictly read-only dry-check (no rebuild, no token)."
    )]
    pub allow_rebuild: bool,
    #[serde(default)]
    #[schemars(description = "Zero-based diff hunk cursor (default 0).")]
    pub hunk_cursor: usize,
    #[serde(default = "default_hunk_limit")]
    #[schemars(description = "Max unified diff hunks (1-100, default 20).")]
    pub hunk_limit: usize,
    /// Preserved raw JSON of the caller's `op` (captured on deserialization) so stale read-only
    /// refusals can echo directly replayable `simulate` requests without requiring `EditOp: Serialize`.
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) raw_op: Option<serde_json::Value>,
}

/// Parameters for `delete_cascade` discovery under `simulate`.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteCascadeParams {
    #[schemars(
        description = "Root item to delete ({kind: node, hex} or {kind: qualified, path})."
    )]
    pub target: VerbTargetDto,
    #[schemars(description = "Discovery node bound (1..=256, default 256).")]
    #[serde(default)]
    pub max_nodes: Option<usize>,
    #[schemars(description = "Include full `identity.policy_identity` text (default false).")]
    #[serde(default)]
    pub full_policy_identity: Option<bool>,
    #[schemars(
        description = "When true on an executable proposal, also project and mint PlanToken + diff (default false)."
    )]
    #[serde(default)]
    pub mint_token: Option<bool>,
}

impl DeleteCascadeParams {
    /// The root and bound: a parseable, non-empty target and `max_nodes` in
    /// `1..=MAX_DELETE_CASCADE_NODES` (default the maximum).
    pub fn validated(&self) -> Result<(VerbTarget, DeleteCascadeLimits), String> {
        let target = self
            .target
            .clone()
            .into_target()
            .map_err(|error| format!("delete_cascade.target: {error}"))?;
        if target.is_empty() {
            return Err("delete_cascade.target.path must not be empty".into());
        }
        let max_nodes = self.max_nodes.unwrap_or(MAX_DELETE_CASCADE_NODES);
        if !(1..=MAX_DELETE_CASCADE_NODES).contains(&max_nodes) {
            return Err(format!(
                "delete_cascade.max_nodes must be in 1..={MAX_DELETE_CASCADE_NODES}; got {max_nodes}"
            ));
        }
        Ok((target, DeleteCascadeLimits { max_nodes }))
    }
}

/// Parameters for `simulate` when discovering a bounded delete cascade.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SimulateDeleteCascadeParams {
    #[schemars(description = "Workspace root directory.")]
    pub workspace: String,
    #[schemars(description = "Delete-cascade discovery options.")]
    pub delete_cascade: DeleteCascadeParams,
    #[serde(default)]
    #[schemars(description = "Zero-based diff hunk cursor when mint_token is true (default 0).")]
    pub hunk_cursor: usize,
    #[serde(default = "default_hunk_limit")]
    #[schemars(
        description = "Max unified diff hunks when mint_token is true (1-100, default 20)."
    )]
    pub hunk_limit: usize,
}

/// Dispatched mode of the compact `simulate` tool.
#[derive(Debug, Clone)]
pub enum SimulateRequest {
    Edit(SimulateOpParams),
    DeleteCascade(SimulateDeleteCascadeParams),
}

/// Request parameters for the compact opt-in `simulate` MCP tool.
///
/// Accepts either:
/// - **Edit planning / dry-check:** `{ workspace, op, allow_rebuild?, hunk_cursor?, hunk_limit? }`, or
/// - **Delete-cascade discovery:** `{ workspace, delete_cascade: { target, max_nodes?, full_policy_identity?, mint_token? }, hunk_cursor?, hunk_limit? }`.
#[derive(Debug, Clone)]
pub struct SimulateEditParams(pub SimulateRequest);

impl SimulateEditParams {
    /// Standard edit simulation (`allow_rebuild = true`, default diff pagination).
    pub fn edit(workspace: impl Into<String>, op: EditOp) -> Self {
        Self(SimulateRequest::Edit(SimulateOpParams {
            workspace: workspace.into(),
            op,
            allow_rebuild: true,
            hunk_cursor: 0,
            hunk_limit: default_hunk_limit(),
            raw_op: None,
        }))
    }

    /// Strictly read-only dry-check (`allow_rebuild = false`, explicit diff pagination).
    pub fn check(
        workspace: impl Into<String>,
        op: EditOp,
        hunk_cursor: usize,
        hunk_limit: usize,
    ) -> Self {
        Self(SimulateRequest::Edit(SimulateOpParams {
            workspace: workspace.into(),
            op,
            allow_rebuild: false,
            hunk_cursor,
            hunk_limit,
            raw_op: None,
        }))
    }

    /// Read-only bounded delete-cascade discovery (with optional `mint_token`).
    pub fn delete_cascade(
        workspace: impl Into<String>,
        delete_cascade: DeleteCascadeParams,
    ) -> Self {
        Self(SimulateRequest::DeleteCascade(
            SimulateDeleteCascadeParams {
                workspace: workspace.into(),
                delete_cascade,
                hunk_cursor: 0,
                hunk_limit: default_hunk_limit(),
            },
        ))
    }
}

impl<'de> serde::Deserialize<'de> for SimulateEditParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        if map.contains_key("op") && map.contains_key("delete_cascade") {
            return Err(serde::de::Error::custom(
                "simulate accepts either `op` or `delete_cascade`, not both",
            ));
        }
        if map.contains_key("delete_cascade") {
            let params: SimulateDeleteCascadeParams =
                serde_json::from_value(serde_json::Value::Object(map))
                    .map_err(serde::de::Error::custom)?;
            Ok(Self(SimulateRequest::DeleteCascade(params)))
        } else {
            let raw_op = map.get("op").cloned();
            let mut params: SimulateOpParams =
                serde_json::from_value(serde_json::Value::Object(map))
                    .map_err(serde::de::Error::custom)?;
            params.raw_op = raw_op;
            Ok(Self(SimulateRequest::Edit(params)))
        }
    }
}

impl schemars::JsonSchema for SimulateEditParams {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("SimulateEditParams")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let edit_branch = <SimulateOpParams as schemars::JsonSchema>::json_schema(generator);
        let cascade_branch =
            <SimulateDeleteCascadeParams as schemars::JsonSchema>::json_schema(generator);
        let mut properties = serde_json::Map::new();
        for branch in [&edit_branch, &cascade_branch] {
            if let Some(props) = branch
                .as_object()
                .and_then(|o| o.get("properties"))
                .and_then(serde_json::Value::as_object)
            {
                for (key, value) in props {
                    properties
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
        if let Some(op_obj) = properties
            .get_mut("op")
            .and_then(serde_json::Value::as_object_mut)
        {
            op_obj.insert(
                "description".to_string(),
                serde_json::json!(
                    "Edit operation to project (no files modified; mutually exclusive with `delete_cascade`)."
                ),
            );
        }
        if let Some(dc_obj) = properties
            .get_mut("delete_cascade")
            .and_then(serde_json::Value::as_object_mut)
        {
            dc_obj.insert(
                "description".to_string(),
                serde_json::json!(
                    "Delete-cascade discovery options (mutually exclusive with `op` and `allow_rebuild`)."
                ),
            );
        }
        let mut root = serde_json::Map::new();
        root.insert("type".to_string(), serde_json::json!("object"));
        root.insert(
            "description".to_string(),
            serde_json::json!(
                "Dry-run edit planning (`op`, with `allow_rebuild` and diff pagination) or bounded `delete_cascade` discovery (with optional `mint_token`). Supply `workspace` and exactly one of `op` or `delete_cascade`."
            ),
        );
        root.insert(
            "properties".to_string(),
            serde_json::Value::Object(properties),
        );
        root.insert("required".to_string(), serde_json::json!(["workspace"]));
        root.insert(
            "additionalProperties".to_string(),
            serde_json::Value::Bool(false),
        );
        schemars::Schema::from(root)
    }
}

/// Optional explicit action tag for applying an edit with `act`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActApplyAction {
    Apply,
}

/// Explicit action tag for recovering an interrupted workspace transaction with `act`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActRecoverAction {
    Recover,
}

/// Parameters for `act` when committing a structured edit.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActApplyParams {
    #[schemars(description = "Workspace root directory.")]
    pub workspace: String,
    #[serde(default)]
    #[schemars(description = "Optional action tag (`apply`, default when omitted).")]
    pub action: Option<ActApplyAction>,
    #[schemars(description = "Edit operation to apply.")]
    pub op: EditOp,
    #[serde(default)]
    #[schemars(description = "Optional PlanToken from `simulate` for deferred apply.")]
    pub token: Option<PlanToken>,
}

/// Parameters for `act(action="recover")`: finish an interrupted transaction without applying a
/// new edit or accepting an edit operation or token.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActRecoverParams {
    #[schemars(description = "Workspace root directory.")]
    pub workspace: String,
    #[schemars(
        description = "Set to `recover` to finish an interrupted `.rmc-journal` transaction."
    )]
    pub action: ActRecoverAction,
}

/// Dispatched mode of the compact `act` tool.
#[derive(Debug, Clone)]
pub enum ActRequest {
    Apply(ActApplyParams),
    Recover(ActRecoverParams),
}

/// Request parameters for the sole source-mutating opt-in `act` MCP tool.
///
/// Accepts either:
/// - **Apply edit:** `{ workspace, action?: "apply", op, token? }`, or
/// - **Recover interrupted transaction:** `{ workspace, action: "recover" }` (strictly rejects `op` and `token`).
#[derive(Debug, Clone)]
pub struct ActEditParams(pub ActRequest);

impl ActEditParams {
    /// Apply a structured edit (immediate when `token` is `None`, deferred when `Some`).
    pub fn apply(workspace: impl Into<String>, op: EditOp, token: Option<PlanToken>) -> Self {
        Self(ActRequest::Apply(ActApplyParams {
            workspace: workspace.into(),
            action: None,
            op,
            token,
        }))
    }

    /// Recover an interrupted workspace `.rmc-journal` transaction without applying a new edit.
    pub fn recover(workspace: impl Into<String>) -> Self {
        Self(ActRequest::Recover(ActRecoverParams {
            workspace: workspace.into(),
            action: ActRecoverAction::Recover,
        }))
    }
}

impl<'de> serde::Deserialize<'de> for ActEditParams {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        match map.get("action") {
            Some(serde_json::Value::String(action)) if action == "recover" => {
                let params: ActRecoverParams =
                    serde_json::from_value(serde_json::Value::Object(map))
                        .map_err(serde::de::Error::custom)?;
                Ok(Self(ActRequest::Recover(params)))
            }
            Some(serde_json::Value::String(action)) if action != "apply" => {
                Err(serde::de::Error::custom(format!(
                    "unknown act action `{action}`; expected `apply` or `recover`"
                )))
            }
            Some(other) if !other.is_string() && !other.is_null() => Err(serde::de::Error::custom(
                "act `action` must be `apply` or `recover`",
            )),
            _ => {
                let params: ActApplyParams = serde_json::from_value(serde_json::Value::Object(map))
                    .map_err(serde::de::Error::custom)?;
                Ok(Self(ActRequest::Apply(params)))
            }
        }
    }
}

impl schemars::JsonSchema for ActEditParams {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("ActEditParams")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let apply_branch = <ActApplyParams as schemars::JsonSchema>::json_schema(generator);
        let _recover_branch = <ActRecoverParams as schemars::JsonSchema>::json_schema(generator);
        let mut properties = serde_json::Map::new();
        if let Some(props) = apply_branch
            .as_object()
            .and_then(|o| o.get("properties"))
            .and_then(serde_json::Value::as_object)
        {
            for (key, value) in props {
                properties.insert(key.clone(), value.clone());
            }
        }
        properties.insert(
            "action".to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["apply", "recover"],
                "description": "Action: `apply` (default when omitted; requires `op`) or `recover` (finishes interrupted `.rmc-journal`; rejects `op` and `token`)."
            }),
        );
        if let Some(op_obj) = properties
            .get_mut("op")
            .and_then(serde_json::Value::as_object_mut)
        {
            op_obj.insert(
                "description".to_string(),
                serde_json::json!(
                    "Edit operation to apply (required when `action` is omitted or `apply`; forbidden for `action: \"recover\"`)."
                ),
            );
        }
        if let Some(token_obj) = properties
            .get_mut("token")
            .and_then(serde_json::Value::as_object_mut)
        {
            token_obj.insert(
                "description".to_string(),
                serde_json::json!(
                    "Optional PlanToken from `simulate` for deferred apply (forbidden for `action: \"recover\"`)."
                ),
            );
        }
        let mut root = serde_json::Map::new();
        root.insert("type".to_string(), serde_json::json!("object"));
        root.insert(
            "description".to_string(),
            serde_json::json!(
                "Sole source-mutating edit verb: commit an edit (`op`, optional `token`) or recover an interrupted `.rmc-journal` transaction (`action: \"recover\"`)."
            ),
        );
        root.insert(
            "properties".to_string(),
            serde_json::Value::Object(properties),
        );
        root.insert("required".to_string(), serde_json::json!(["workspace"]));
        root.insert(
            "additionalProperties".to_string(),
            serde_json::Value::Bool(false),
        );
        schemars::Schema::from(root)
    }
}

#[cfg(test)]
#[path = "../tests/edit_params_tests.rs"]
mod tests;
