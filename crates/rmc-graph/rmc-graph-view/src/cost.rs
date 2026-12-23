use super::context::{BodySlice, CallSlice, ContextView, MapPane, NeighborSlot, NodePin};
use rmc_graph_query::model::{CallGraphNode, EnrichedBinding};

pub const BUDGET_DEFAULT: usize = 8_000;

const FOCAL_NODE_BASE: usize = 60;
const SIGNATURE_TOKENS: usize = 40;
const ATTRIBUTE_TOKENS: usize = 10;
const NEIGHBOR_SLOT_TOKENS: usize = 12;
const MAP_CRATE_PIN_TOKENS: usize = 8;
const MAP_MODULE_PIN_TOKENS: usize = 14;
const MAP_CLUSTER_PIN_TOKENS: usize = 12;
const EXPORT_BINDING_TOKENS: usize = 20;
pub(crate) const CALL_SITE_TOKENS: usize = 25;
pub(crate) const CALLGRAPH_NODE_TOKENS: usize = 18;

pub(crate) fn estimate(
    focal: &Option<NodePin>,
    neighbors: &[NeighborSlot],
    trail: &[NeighborSlot],
    map: &MapPane,
    body: Option<&BodySlice>,
    calls: Option<&CallSlice>,
    exports: &[EnrichedBinding],
) -> usize {
    let mut total = 0;
    if let Some(focal) = focal {
        total += FOCAL_NODE_BASE;
        if focal.signature().is_some() {
            total += SIGNATURE_TOKENS;
        }
        total += focal.attributes().len() * ATTRIBUTE_TOKENS;
    }
    total += (neighbors.len() + trail.len()) * NEIGHBOR_SLOT_TOKENS;
    total += map.crates().len() * MAP_CRATE_PIN_TOKENS;
    total += map.modules().len() * MAP_MODULE_PIN_TOKENS;
    total += map.clusters().len() * MAP_CLUSTER_PIN_TOKENS;
    total += exports.len() * EXPORT_BINDING_TOKENS;
    if let Some(body) = body {
        total += body_tokens(body);
    }
    if let Some(calls) = calls {
        total += (calls.callers().len() + calls.callees().len()) * CALL_SITE_TOKENS;
        if let Some(tree) = calls.callers_tree() {
            total += callgraph_tokens(tree);
        }
        if let Some(tree) = calls.callees_tree() {
            total += callgraph_tokens(tree);
        }
    }
    total
}

pub(crate) fn ensure_budget(
    view: &ContextView,
    budget: usize,
) -> Result<(), super::navigate::ViewError> {
    if view.token_cost() > budget {
        return Err(super::navigate::ViewError::ViewTooLarge {
            tokens: view.token_cost(),
            budget,
        });
    }
    Ok(())
}

pub(crate) fn body_tokens(body: &BodySlice) -> usize {
    body.text().len().div_ceil(4)
}

pub(crate) fn callgraph_tokens(node: &CallGraphNode) -> usize {
    CALLGRAPH_NODE_TOKENS + node.callees.iter().map(callgraph_tokens).sum::<usize>()
}
