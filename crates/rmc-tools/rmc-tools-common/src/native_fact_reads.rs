//! Bounded rendering of published native facts. Never reads live source.
use crate::response_shape::{RenderPolicy, render_node_id};
use anyhow::Result;
use rmc_graph_model::{
    AccountedSite, CoverageKey, CoverageState, GapId, NodeId, ScopeAccountingFact,
};
use rmc_graph_query::semantic_facts::{
    JoinedSourceOrigin, NodeSemanticCoverage, SemanticFactReader, SemanticReadLimits,
};
use rmc_graph_query::{SnapshotCallsExt, SnapshotSemanticFactsExt};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;

fn unavailable(error: &anyhow::Error) -> Option<Value> {
    unavailable_as(error, Shape::Full)
}

fn unavailable_as(error: &anyhow::Error, shape: Shape) -> Option<Value> {
    error
        .downcast_ref::<rmc_graph_query::semantic_facts::SemanticReadBudgetExceeded>()
        .map(|_| match shape {
            Shape::Full => json!({"status":"unavailable","reason":"read_limit","truncated":true,
            "scope_accounting":null,"accounting_available":false}),
            Shape::Row(_) => json!({"status":"unavailable","reason":"read_limit","truncated":true}),
        })
}

/// How a node's facts are written. `Full` is the complete wire form of [`read_node`]. `Row` is the
/// form that a response row keeps with `include_coverage: true` ([`RowFactReader`]): it leaves out
/// the parts that only copy other data of the response. These are the snapshot and source
/// revision (the response coverage summary gives them once), the `node` of a `semantic_node` scope
/// that is the row itself, a null `scope_accounting`, `accounting_available`, a census `scope`
/// that is the scope of its coverage claim, `expected_sites` when they equal the accounted sites,
/// and a site `evidence` that is null or the site itself.
///
/// A `Row` claim also gives at most [`ROW_CLAIM_GAP_CAP`] gaps (the first by file and span), with
/// `gap_count` and `gaps_truncated` when it has more, and a `Row` origin gives its input scope as
/// its short key, so that one row stays a few KB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Full,
    Row(NodeId),
}

/// The gaps that one claim of a row's `semantic_facts` gives ([`Shape::Row`]).
const ROW_CLAIM_GAP_CAP: usize = 10;

struct WireBudget {
    limits: SemanticReadLimits,
    bytes: u64,
    items: usize,
}
impl WireBudget {
    fn new(limits: SemanticReadLimits) -> Self {
        Self {
            limits,
            bytes: 0,
            items: 0,
        }
    }
    fn charge<T: Serialize>(&mut self, value: &T) -> Result<()> {
        self.bytes = self
            .bytes
            .saturating_add(serde_json::to_vec(value)?.len() as u64);
        self.items = self.items.saturating_add(1);
        if self.bytes > self.limits.max_bytes || self.items > self.limits.max_items {
            return Err(rmc_graph_query::semantic_facts::SemanticReadBudgetExceeded(
                "semantic wire join budget exceeded",
            )
            .into());
        }
        Ok(())
    }
}
fn bounded(value: Result<Value>, limits: SemanticReadLimits) -> Result<Value> {
    bounded_as(value, limits, Shape::Full)
}

fn bounded_as(value: Result<Value>, limits: SemanticReadLimits, shape: Shape) -> Result<Value> {
    let value = value.and_then(|value| {
        if serde_json::to_vec(&value)?.len() as u64 > limits.max_bytes {
            return Err(rmc_graph_query::semantic_facts::SemanticReadBudgetExceeded(
                "semantic wire byte budget exceeded",
            )
            .into());
        }
        Ok(value)
    });
    match value {
        Ok(value) => Ok(value),
        Err(error) => unavailable_as(&error, shape).map(Ok).unwrap_or(Err(error)),
    }
}

// Semantic ids are evidence references, not navigable graph ids. Encode them
// as digests; never emit a graph NodeId through generic serialization.
fn wire<T: Serialize>(value: &T) -> Result<Value> {
    Ok(serde_json::to_value(value)?)
}

/// Normalize PascalCase `kind` string fields inside serialized Frontend type/availability records
/// (`DefId.kind`: `"Function"` -> `"function"`, `"Enum"` -> `"enum"`) so `detail: debug` output
/// matches envelope-v2 snake_case without modifying `../rust-frontend`.
fn normalize_kind_strings(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                normalize_kind_strings(item);
            }
        }
        Value::Object(object) => {
            if let Some(Value::String(kind)) = object.get_mut("kind")
                && kind.chars().any(|ch| ch.is_ascii_uppercase())
            {
                *kind = crate::wire_shape::snake_name(kind);
            }
            for member in object.values_mut() {
                normalize_kind_strings(member);
            }
        }
        _ => {}
    }
}
fn fact_ref(value: &rmc_graph_model::SemanticFactId) -> Value {
    json!(
        value
            .chunks(4)
            .map(|chunk| chunk
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>())
            .collect::<Vec<_>>()
            .join("-")
    )
}

fn node(
    txn: &GraphReadTxn<'_>,
    id: NodeId,
    policy: &RenderPolicy,
    budget: &mut WireBudget,
) -> Result<Value> {
    let record = txn.node(id)?;
    let target_kind = match record.as_ref() {
        Some(record) if record.crate_target_kind.is_some() => record.crate_target_kind.clone(),
        Some(record) => record
            .crate_id
            .map(|id| txn.node(id))
            .transpose()?
            .flatten()
            .and_then(|node| node.crate_target_kind),
        None => None,
    };
    let mut out = json!({"qualified_name": record.as_ref().map(|n| &n.qualified_name),
        "target_kind": target_kind});
    budget.charge(&out)?;
    if let Some(id) = render_node_id(&id, policy) {
        out["id"] = json!(id);
    }
    Ok(out)
}

/// The input scopes (unit keys) that the origins of one read name, each written one time. An
/// origin names its scope by [`input_scope_key`]; the read gives the table as `input_scopes`.
#[derive(Default)]
struct InputScopes(std::collections::BTreeMap<String, Value>);

impl InputScopes {
    fn name(&mut self, key: &rmc_graph_model::UnitKey) -> Result<String> {
        let name = input_scope_key(key);
        if !self.0.contains_key(&name) {
            self.0
                .insert(name.clone(), decode_embedded_json(wire(key)?));
        }
        Ok(name)
    }
}

/// The name of an input scope: the first 16 hex digits of its unit digest (`rmc.unit.v2`).
fn input_scope_key(key: &rmc_graph_model::UnitKey) -> String {
    key.digest()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The build keeps some unit key values as JSON text: the crate source tuple, each dependency
/// alias, and semantic options such as `rmc.derive_helpers.*`. Send that text as the JSON value it
/// holds, so that a reader does not parse a string inside a string. Text that is not a JSON array
/// or object stays a string.
pub fn decode_embedded_json(mut value: Value) -> Value {
    let mut stack = vec![&mut value];
    while let Some(slot) = stack.pop() {
        if let Value::String(text) = slot
            && (text.starts_with('[') || text.starts_with('{'))
            && let Ok(inner @ (Value::Array(_) | Value::Object(_))) =
                serde_json::from_str::<Value>(text)
        {
            *slot = inner;
        }
        match slot {
            Value::Array(items) => stack.extend(items.iter_mut()),
            Value::Object(map) => stack.extend(map.values_mut()),
            _ => {}
        }
    }
    value
}

/// `scopes` names the input scope by its key in that table; without it the origin carries the
/// whole unit key.
fn origin(
    txn: &GraphReadTxn<'_>,
    joined: &JoinedSourceOrigin,
    policy: &RenderPolicy,
    budget: &mut WireBudget,
    scopes: Option<&mut InputScopes>,
) -> Result<Value> {
    let input_scope = match scopes {
        Some(scopes) => json!(scopes.name(&joined.unit_key)?),
        None => wire(&joined.unit_key)?,
    };
    let kind = if joined.dependency_source.is_some() {
        json!("dependency")
    } else {
        match wire(&joined.origin.kind)? {
            Value::String(text) => json!(crate::wire_shape::snake_name(&text)),
            other => other,
        }
    };
    Ok(json!({
        "kind": kind,
        "file": joined.source_file.path,
        "source_revision": {"fingerprint": joined.source_file.content_hash},
        "byte_start": joined.origin.start,
        "byte_end": joined.origin.end,
        "read_only": joined.dependency_source.is_some()
            || joined.origin.kind != rmc_graph_model::SourceOriginKind::Source
            || matches!(joined.source_file.kind, rmc_graph_model::SourceFileKind::Expansion { .. }),
        "compilation": node(txn, joined.origin.compilation, policy, budget)?,
        "input_scope": input_scope,
    }))
}

/// A row origin ([`Shape::Row`]) names its input scope by its short key: the whole unit key
/// (cfg atoms, features, and options) is several KB, and every row of a compilation repeats it.
fn row_origin(mut value: Value, joined: &JoinedSourceOrigin, shape: Shape) -> Value {
    if let Shape::Row(_) = shape {
        value["input_scope"] = json!(input_scope_key(&joined.unit_key));
    }
    value
}

fn scope(
    txn: &GraphReadTxn<'_>,
    key: &CoverageKey,
    policy: &RenderPolicy,
    budget: &mut WireBudget,
    shape: Shape,
) -> Result<Value> {
    use rmc_graph_model::ResolutionScope;
    Ok(match key.scope {
        // The row's own node: the row already names it.
        ResolutionScope::SemanticNode(id) if shape == Shape::Row(id) => {
            json!({"kind":"semantic_node"})
        }
        ResolutionScope::SemanticNode(id) => {
            json!({"kind":"semantic_node","node":node(txn,id,policy,budget)?})
        }
        ResolutionScope::Workspace(id) => {
            json!({"kind":"workspace","node":node(txn,id,policy,budget)?})
        }
        ResolutionScope::Compilation(id) => {
            json!({"kind":"compilation","node":node(txn,id,policy,budget)?})
        }
        ResolutionScope::SourceFile { file, compilation } => {
            let path = match txn.source_file(file)? {
                Some(file) => file.path,
                None => txn
                    .dependency_source(file)?
                    .ok_or_else(|| anyhow::anyhow!("missing coverage source file"))?
                    .analysis_path(),
            };
            budget.charge(&path)?;
            json!({"kind":"source_file","file":path,"compilation":node(txn,compilation,policy,budget)?})
        }
    })
}

fn coverage(
    txn: &GraphReadTxn<'_>,
    scoped: &rmc_graph_query::semantic_facts::ScopedCoverageFacts,
    policy: &RenderPolicy,
    budget: &mut WireBudget,
    shape: Shape,
) -> Result<Value> {
    let state = match scoped.state.as_ref() {
        Some(CoverageState::Complete) => "complete",
        Some(CoverageState::NotApplicable) => "not_applicable",
        Some(CoverageState::Incomplete { .. }) => "incomplete",
        None => "unavailable",
    };
    let mut gaps = Vec::new();
    if let Some(CoverageState::Incomplete { gaps: ids }) = &scoped.state {
        for id in ids {
            let gap = txn
                .resolution_gap(*id)?
                .ok_or_else(|| anyhow::anyhow!("missing scoped gap"))?;
            let mut row =
                json!({"reason": wire(&gap.reason)?, "candidate_count": gap.candidates.len()});
            if let (Some((start, end)), Some(object)) = (gap.span, row.as_object_mut()) {
                object.insert("byte_start".to_string(), json!(start));
                object.insert("byte_end".to_string(), json!(end));
            }
            gaps.push(gap_row(txn, &gap, &mut row)?);
        }
    }
    let mut gaps = sorted_gaps(gaps);
    let gap_count = gaps.len();
    // A row claim gives its first gaps by file and span; the response summary counts all of them.
    let cut = matches!(shape, Shape::Row(_)) && gap_count > ROW_CLAIM_GAP_CAP;
    if cut {
        gaps.truncate(ROW_CLAIM_GAP_CAP);
    }
    for gap in &gaps {
        budget.charge(gap)?;
    }
    let mut out = json!({"scope":scope(txn,&scoped.key,policy,budget,shape)?,"capability":wire(&scoped.key.capability)?,"state":state,
        "scope_accounting":scoped_census(txn,scoped,policy,budget,shape)?,
        "accounting_available":scoped.accounting.is_some(),"gaps":gaps});
    if cut {
        out["gap_count"] = json!(gap_count);
        out["gaps_page"] = json!({"has_more": true, "returned": gaps.len(), "total": gap_count});
    }
    if let (Shape::Row(_), Some(object)) = (shape, out.as_object_mut()) {
        // `scope_accounting` alone says whether a census exists.
        object.remove("accounting_available");
        if object.get("scope_accounting").is_some_and(Value::is_null) {
            object.remove("scope_accounting");
        }
    }
    Ok(out)
}

/// The workspace-relative path of a source file, or the analysis path of a dependency source.
fn source_path(
    txn: &rmc_graph_store::GraphReadTxn<'_>,
    file: rmc_graph_model::SourceFileId,
) -> Result<Option<String>> {
    Ok(match txn.source_file(file)? {
        Some(fact) => Some(fact.path),
        None => txn
            .dependency_source(file)?
            .map(|dependency| dependency.analysis_path()),
    })
}

/// The sort key of one rendered gap: its file, its span, and its reason.
type GapOrder = (Option<String>, Option<(u32, u32)>, String);

/// Add the gap's `file` to its rendered row (the response gives its lines later, with
/// `source_lines::LineLocator`), and keep the row's sort key.
fn gap_row(
    txn: &rmc_graph_store::GraphReadTxn<'_>,
    gap: &rmc_graph_model::ResolutionGap,
    row: &mut Value,
) -> Result<(GapOrder, Value)> {
    let file = gap
        .file
        .map(|file| source_path(txn, file))
        .transpose()?
        .flatten();
    if let (Some(path), Some(object)) = (&file, row.as_object_mut()) {
        object.insert("file".to_string(), json!(path));
    }
    let reason = wire_label(&wire(&gap.reason)?);
    Ok(((file, gap.span, reason), row.take()))
}

/// Gap rows in a stable order: by file, then span, then reason. The stored gap ids are content
/// digests, so their order changes when the graph is built again.
fn sorted_gaps(mut gaps: Vec<(GapOrder, Value)>) -> Vec<Value> {
    gaps.sort_by(|a, b| a.0.cmp(&b.0));
    gaps.into_iter().map(|(_, row)| row).collect()
}

fn census(
    txn: &GraphReadTxn<'_>,
    accounting: Option<&ScopeAccountingFact>,
    policy: &RenderPolicy,
    budget: &mut WireBudget,
    shape: Shape,
) -> Result<Value> {
    let Some(accounting) = accounting else {
        return Ok(Value::Null);
    };
    // The query already bounds census payloads. Keep stable role references,
    // but use normal node rendering for signature and impl owners.
    let mut sites = Vec::new();
    for (site, record) in &accounting.sites {
        let (role, evidence) = match record {
            AccountedSite::Signature(id) => ("signature", node(txn, *id, policy, budget)?),
            AccountedSite::InherentImpls(id) => ("inherent_impls", node(txn, *id, policy, budget)?),
            AccountedSite::Call(id) => ("call", fact_ref(id)),
            AccountedSite::Implicit(id) => ("implicit", fact_ref(id)),
            AccountedSite::Drop(id) => ("drop", fact_ref(id)),
            AccountedSite::LegacyUsage(_) => ("legacy_usage", Value::Null),
            AccountedSite::Gap(_) => ("gap", Value::Null),
            AccountedSite::Pattern(id) => ("pattern", fact_ref(id)),
            AccountedSite::BindingPattern(_) => ("binding_pattern", Value::Null),
        };
        let site = fact_ref(site);
        // A site keeps its evidence only when it adds a reference: a null evidence, or one that
        // is the site itself, is not sent (in every shape).
        sites.push(if evidence.is_null() || evidence == site {
            json!({"site": site, "role": role})
        } else {
            json!({"site": site, "role": role, "evidence": evidence})
        });
    }
    let sites_match = accounting.expected_sites.iter().eq(accounting.sites.keys());
    let mut out = json!({"version": accounting.version, "scope":scope(txn,&accounting.key,policy,budget,shape)?, "syntax_complete": accounting.syntax_complete,
        "applicability": wire(&accounting.applicability)?,
        "expected_site_count": accounting.expected_sites.len(), "accounted_site_count": accounting.sites.len(),
        "sites_match": sites_match,
        "expected_sites": accounting.expected_sites.iter().map(fact_ref).collect::<Vec<_>>(), "sites": sites,
        "lookup_evidence": accounting.lookup_evidence.iter().map(fact_ref).collect::<Vec<_>>(),
        "compilation": node(txn, accounting.compilation, policy, budget)?});
    if let (Shape::Row(_), true, Some(object)) = (shape, sites_match, out.as_object_mut()) {
        // The expected sites are the keys of `sites`.
        object.remove("expected_sites");
    }
    Ok(out)
}

fn scoped_census(
    txn: &GraphReadTxn<'_>,
    scoped: &rmc_graph_query::semantic_facts::ScopedCoverageFacts,
    policy: &RenderPolicy,
    budget: &mut WireBudget,
    shape: Shape,
) -> Result<Value> {
    let mut value = census(txn, scoped.accounting.as_ref(), policy, budget, shape)?;
    if let (Shape::Row(_), Some(accounting), Some(object)) =
        (shape, scoped.accounting.as_ref(), value.as_object_mut())
        && accounting.key == scoped.key
    {
        // The census of the claim's own scope: the claim names the scope.
        object.remove("scope");
    }
    if value["version"].is_number() {
        value["lookup_complete"] = json!(
            !scoped.lookup_evidence.is_empty()
                && scoped
                    .lookup_evidence
                    .iter()
                    .all(|row| row.completeness.is_complete())
        );
    }
    Ok(value)
}

fn origin_is_read_only(joined: &JoinedSourceOrigin) -> bool {
    joined.dependency_source.is_some()
        || joined.origin.kind != rmc_graph_model::SourceOriginKind::Source
        || matches!(
            joined.source_file.kind,
            rmc_graph_model::SourceFileKind::Expansion { .. }
        )
}

fn wire_label(value: &Value) -> String {
    match value {
        Value::String(label) => label.clone(),
        Value::Object(object) if object.len() == 1 => {
            object.keys().next().cloned().unwrap_or_default()
        }
        other => other.to_string(),
    }
}

/// The identity of one gap in a page summary. A gap with a file and a span is its source
/// site, so one site that the coverage of many rows (or compilations) reports counts once.
/// A gap with no file or no span keeps its `GapId`, so two such gaps are never merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GapKey {
    Site(rmc_graph_model::SourceFileId, (u32, u32)),
    Id(rmc_graph_model::GapId),
}

/// The coverage claims of one row's native facts, for a response-level summary.
/// Built from the typed facts, so a row whose wire form is over budget still reports
/// its states, and each gap keeps its identity ([`GapKey`]).
#[derive(Debug, Default, Clone)]
pub struct CoverageDigest {
    entries: Vec<DigestEntry>,
    truncated: bool,
    read_only: bool,
    unavailable: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct DigestEntry {
    section: &'static str,
    capability: String,
    state: &'static str,
    gaps: Vec<(GapKey, String)>,
    census_unmatched: bool,
}

fn digest_entries(
    txn: &GraphReadTxn<'_>,
    section: &'static str,
    scoped: &[rmc_graph_query::semantic_facts::ScopedCoverageFacts],
    census_omitted: &[CoverageKey],
    gap_cache: &mut HashMap<GapId, (GapKey, String)>,
    out: &mut Vec<DigestEntry>,
) -> Result<()> {
    for scoped in scoped {
        let state = match scoped.state.as_ref() {
            Some(CoverageState::Complete) => "complete",
            Some(CoverageState::NotApplicable) => "not_applicable",
            Some(CoverageState::Incomplete { .. }) => "incomplete",
            None => "unavailable",
        };
        let mut gaps = Vec::new();
        if let Some(CoverageState::Incomplete { gaps: ids }) = &scoped.state {
            for id in ids {
                let entry = match gap_cache.get(id) {
                    Some(cached) => cached.clone(),
                    None => {
                        let gap = txn
                            .resolution_gap(*id)?
                            .ok_or_else(|| anyhow::anyhow!("missing scoped gap"))?;
                        let key = match (gap.file, gap.span) {
                            (Some(file), Some(span)) => GapKey::Site(file, span),
                            _ => GapKey::Id(*id),
                        };
                        let resolved = (key, wire_label(&wire(&gap.reason)?));
                        gap_cache.insert(*id, resolved.clone());
                        resolved
                    }
                };
                gaps.push(entry);
            }
        }
        // A census that did not fit its read budget is not proved to match (fail-closed).
        let census_unmatched = census_omitted.contains(&scoped.key)
            || scoped.accounting.as_ref().is_some_and(|accounting| {
                let lookup_complete = !scoped.lookup_evidence.is_empty()
                    && scoped
                        .lookup_evidence
                        .iter()
                        .all(|row| row.completeness.is_complete());
                !accounting.expected_sites.iter().eq(accounting.sites.keys()) || !lookup_complete
            });
        out.push(DigestEntry {
            section,
            capability: wire_label(&wire(&scoped.key.capability)?),
            state,
            gaps,
            census_unmatched,
        });
    }
    Ok(())
}

/// The digest of one row's coverage claims: the claims of its node (section `node`), and the
/// Calls and Declarations claims of its source files (section `source_file`).
fn digest_coverage(
    txn: &GraphReadTxn<'_>,
    claims: &NodeSemanticCoverage,
    gap_cache: &mut HashMap<GapId, (GapKey, String)>,
) -> Result<CoverageDigest> {
    let mut entries = Vec::new();
    let omitted = &claims.census_omitted;
    digest_entries(
        txn,
        "node",
        &claims.coverage,
        omitted,
        gap_cache,
        &mut entries,
    )?;
    digest_entries(
        txn,
        "source_file",
        &claims.source_coverage,
        omitted,
        gap_cache,
        &mut entries,
    )?;
    digest_entries(
        txn,
        "source_file",
        &claims.source_declarations,
        omitted,
        gap_cache,
        &mut entries,
    )?;
    Ok(CoverageDigest {
        entries,
        truncated: !claims.census_omitted.is_empty(),
        read_only: claims.origins.iter().any(origin_is_read_only),
        unavailable: None,
    })
}

#[derive(Debug, Default)]
struct CapabilityStats {
    rows: std::collections::BTreeMap<&'static str, usize>,
    gaps: std::collections::BTreeMap<String, std::collections::BTreeSet<GapKey>>,
    /// Per gap reason: the rows with at least one gap of that reason.
    gap_rows: std::collections::BTreeMap<String, usize>,
    census_unmatched: usize,
}

/// One coverage block for a page of rows (`summary: true`), in place of the per-row
/// `semantic_facts`. Fail-closed: every `incomplete` and `unavailable` claim of every row,
/// every gap reason, every unmatched census, and every row whose facts are truncated,
/// unavailable, or read-only stays visible.
#[derive(Debug, Default)]
pub struct CoverageSummary {
    rows: usize,
    sections: std::collections::BTreeMap<
        &'static str,
        std::collections::BTreeMap<String, CapabilityStats>,
    >,
    truncated_rows: Vec<String>,
    unavailable_rows: Vec<(String, &'static str)>,
    read_only_rows: Vec<String>,
}

impl CoverageSummary {
    pub fn add(&mut self, qualified_name: &str, digest: &CoverageDigest) {
        self.rows += 1;
        if let Some(reason) = digest.unavailable {
            self.unavailable_rows
                .push((qualified_name.to_string(), reason));
        }
        if digest.truncated {
            self.truncated_rows.push(qualified_name.to_string());
        }
        if digest.read_only {
            self.read_only_rows.push(qualified_name.to_string());
        }
        let mut row_reasons = std::collections::BTreeSet::new();
        for entry in &digest.entries {
            let stats = self
                .sections
                .entry(entry.section)
                .or_default()
                .entry(entry.capability.clone())
                .or_default();
            *stats.rows.entry(entry.state).or_insert(0) += 1;
            for (key, reason) in &entry.gaps {
                stats.gaps.entry(reason.clone()).or_default().insert(*key);
                if row_reasons.insert((entry.section, entry.capability.as_str(), reason.as_str())) {
                    *stats.gap_rows.entry(reason.clone()).or_insert(0) += 1;
                }
            }
            stats.census_unmatched += usize::from(entry.census_unmatched);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// The distinct gaps of every claim of every row (see [`GapKey`]): one gap that several
    /// capabilities, sections, or rows report counts once.
    fn distinct_gap_count(&self) -> usize {
        self.sections
            .values()
            .flat_map(|capabilities| capabilities.values())
            .flat_map(|stats| stats.gaps.values())
            .flatten()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    }

    /// The state block of each section (`node`, `source_file`). A capability with one state in
    /// every read row is listed under that state; a capability whose state differs between rows
    /// is under `mixed` with the row count of each state. `incomplete` maps each capability that
    /// is incomplete in any row to its gap reasons, each with `gaps` (distinct gaps, see
    /// [`GapKey`]) and `rows` (the rows that have a gap of that reason). A row that was not read
    /// has no claims at all (`unavailable_rows`), so it does not make every capability look
    /// mixed: the states are counted over the read rows.
    fn section_values(&self) -> serde_json::Map<String, Value> {
        let rows_read = self.rows - self.unavailable_rows.len();
        let mut sections = serde_json::Map::new();
        for (section, capabilities) in &self.sections {
            let mut uniform: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
            let mut incomplete = serde_json::Map::new();
            let mut mixed = serde_json::Map::new();
            let mut census = serde_json::Map::new();
            for (capability, stats) in capabilities {
                let counted = stats.rows.values().sum::<usize>();
                match stats.rows.iter().next() {
                    Some((state, _)) if stats.rows.len() == 1 && counted == rows_read => {
                        uniform.entry(state).or_default().push(capability);
                    }
                    _ => {
                        let mut rows = serde_json::Map::new();
                        for (state, count) in &stats.rows {
                            rows.insert((*state).to_string(), json!(count));
                        }
                        if counted < rows_read {
                            rows.insert("no_fact".to_string(), json!(rows_read - counted));
                        }
                        mixed.insert(capability.clone(), Value::Object(rows));
                    }
                }
                if stats.rows.contains_key("incomplete") {
                    let gaps: serde_json::Map<String, Value> = stats
                        .gaps
                        .iter()
                        .map(|(reason, keys)| {
                            let rows = stats.gap_rows.get(reason).copied().unwrap_or(0);
                            (reason.clone(), json!({"gaps": keys.len(), "rows": rows}))
                        })
                        .collect();
                    incomplete.insert(capability.clone(), Value::Object(gaps));
                }
                if stats.census_unmatched > 0 {
                    census.insert(capability.clone(), json!(stats.census_unmatched));
                }
            }
            let mut out = serde_json::Map::new();
            for state in ["complete", "not_applicable", "unavailable"] {
                if let Some(capabilities) = uniform.get(state) {
                    out.insert(state.to_string(), json!(capabilities));
                }
            }
            if !incomplete.is_empty() {
                out.insert("incomplete".to_string(), Value::Object(incomplete));
            }
            if !mixed.is_empty() {
                out.insert("mixed".to_string(), Value::Object(mixed));
            }
            if !census.is_empty() {
                out.insert("census_unmatched".to_string(), Value::Object(census));
            }
            sections.insert((*section).to_string(), Value::Object(out));
        }
        sections
    }

    /// The one line of the default response (on-point slice 1, proposal 7.1.2): `state` and
    /// `gap_count`, the distinct row-claim gaps of [`Self::to_value`]'s `row_claim_gaps`.
    ///
    /// - `incomplete`: a claim of a read row has a gap.
    /// - `unproved`: no gap, but a claim is `unavailable` or `unknown`, or a row was not read.
    /// - `complete`: every claim of every row is complete or not applicable.
    ///
    /// `include_coverage: true` gives the whole block.
    pub fn to_line(&self) -> Value {
        let gap_count = self.distinct_gap_count();
        let has_state = |wanted: &dyn Fn(&str) -> bool| {
            self.sections
                .values()
                .flat_map(|capabilities| capabilities.values())
                .any(|stats| stats.rows.keys().any(|state| wanted(state)))
        };
        let state = if gap_count > 0 || has_state(&|state| state == "incomplete") {
            "incomplete"
        } else if !self.unavailable_rows.is_empty()
            || has_state(&|state| !matches!(state, "complete" | "not_applicable"))
        {
            "unproved"
        } else {
            "complete"
        };
        json!({"state": state, "gap_count": gap_count})
    }

    /// The summary block: the row counts, the distinct row-claim gaps, the state block of each
    /// section ([`Self::section_values`]), and the rows whose facts are truncated, read-only, or
    /// not read. `rows_keep_facts` (`include_coverage: true`): each row also keeps its own
    /// `semantic_facts`, so the block gives the full fingerprints and every row name.
    pub fn to_value(&self, snapshot: &OpenedSnapshot, rows_keep_facts: bool) -> Value {
        let rows_read = self.rows - self.unavailable_rows.len();
        let sections = self.section_values();
        let mut out = serde_json::Map::new();
        out.insert("rows".to_string(), json!(self.rows));
        out.insert("rows_read".to_string(), json!(rows_read));
        out.insert(
            "row_claim_gaps".to_string(),
            json!(self.distinct_gap_count()),
        );
        // One short graph fingerprint names the snapshot that the block summed (on-point slice
        // 6b, defect `11 I-18`: `snapshot` is this string in both shapes; the full fingerprints
        // were tool evidence, report section 11, cut 13).
        out.insert(
            "snapshot".to_string(),
            json!(short_fingerprint(&snapshot.graph_id())),
        );
        for (section, value) in sections {
            out.insert(section, value);
        }
        insert_row_list(
            &mut out,
            "truncated_rows",
            &self.truncated_rows,
            self.rows,
            rows_keep_facts,
        );
        insert_row_list(
            &mut out,
            "read_only_rows",
            &self.read_only_rows,
            self.rows,
            rows_keep_facts,
        );
        if !self.unavailable_rows.is_empty() {
            let mut by_reason = std::collections::BTreeMap::<&str, usize>::new();
            for (_, reason) in &self.unavailable_rows {
                *by_reason.entry(reason).or_default() += 1;
            }
            // The names only tell something when not every row shares one reason.
            if rows_keep_facts || by_reason.len() > 1 || self.unavailable_rows.len() < self.rows {
                out.insert(
                    "unavailable_rows".to_string(),
                    self.unavailable_rows
                        .iter()
                        .map(|(name, reason)| json!({"qualified_name": name, "reason": reason}))
                        .collect(),
                );
            }
            out.insert("unavailable_by_reason".to_string(), json!(by_reason));
        }
        if let Some(detail) = summary_detail(&self.unavailable_rows) {
            out.insert("detail".to_string(), json!(detail));
        }
        Value::Object(out)
    }
}

/// The first 16 hex characters of a fingerprint: enough to tell two snapshots apart in a
/// response; the full value comes with `include_coverage`.
fn short_fingerprint(fingerprint: &str) -> &str {
    fingerprint.get(..16).unwrap_or(fingerprint)
}

/// A row list of the summary (`truncated_rows`, `read_only_rows`): its count always, and the
/// names only when they tell which rows (not every row is in the list) or with `include_coverage`.
fn insert_row_list(
    out: &mut serde_json::Map<String, Value>,
    key: &str,
    names: &[String],
    rows: usize,
    rows_keep_facts: bool,
) {
    if names.is_empty() {
        return;
    }
    out.insert(format!("{key}_count"), json!(names.len()));
    if rows_keep_facts || names.len() < rows {
        out.insert(key.to_string(), json!(names));
    }
}

/// The one `detail` line of a coverage summary, only for a response with rows whose claims were
/// not read: their gaps are unknown, not 0. What the block counts is in the tool description.
pub(crate) fn summary_detail(unavailable_rows: &[(String, &'static str)]) -> Option<String> {
    if unavailable_rows.is_empty() {
        return None;
    }
    let mut reasons = std::collections::BTreeMap::<&str, usize>::new();
    for (_, reason) in unavailable_rows {
        *reasons.entry(reason).or_default() += 1;
    }
    let reasons = reasons
        .iter()
        .map(|(reason, count)| format!("{count} {reason}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "the claims of {} row(s) were not read ({reasons}), so row_claim_gaps does not count them: their gaps are unknown, not 0",
        unavailable_rows.len()
    ))
}

/// On-point slice 6b (proposal 12, the remaining cuts; report section 11, cut 13): the opt-in
/// `semantic_facts` of a row without their dead weight. A capability claim that is `unavailable`
/// with no gap says only that no fact exists (the summary block lists those capabilities in
/// `unavailable`); the census hash lists (`sites`, `expected_sites`, `lookup_evidence`), the file
/// content fingerprints (`source_revision`) and the read limits (`omitted.limits`) are evidence
/// for a tool, not for a reader. They stay with `detail: debug` or `debug: true`. A claim's
/// `scope` that is only the row itself (`{kind: semantic_node}`) goes too.
///
/// Second round (report section 12, "shorten to item-level facts, with the rest under debug"):
/// - `source_coverage`, the claims of the whole file that holds the row, goes: the row's own
///   claims are in `coverage`;
/// - a claim's census (`scope_accounting`), the counts of the omitted facts
///   (`omitted.whole_facts`) and an origin's input-scope hash (`input_scope`) are accounting;
/// - a gap says `candidate_count` only when it has candidates, and an origin `read_only` only
///   when it is.
fn lean_row_facts(value: &mut Value, policy: &RenderPolicy) {
    if policy.shows_internals() {
        return;
    }
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.remove("source_coverage");
    if let Some(Value::Array(claims)) = object.get_mut("coverage") {
        claims.retain(|claim| {
            let empty = claim["gaps"].as_array().is_none_or(Vec::is_empty);
            !(claim["state"] == "unavailable" && empty && claim.get("see_row").is_none())
        });
        for claim in claims.iter_mut() {
            let Some(claim) = claim.as_object_mut() else {
                continue;
            };
            if claim.get("scope") == Some(&json!({"kind": "semantic_node"})) {
                claim.remove("scope");
            }
            claim.remove("scope_accounting");
            if let Some(Value::Array(gaps)) = claim.get_mut("gaps") {
                for gap in gaps.iter_mut().filter_map(Value::as_object_mut) {
                    if gap.get("candidate_count").and_then(Value::as_u64) == Some(0) {
                        gap.remove("candidate_count");
                    }
                }
            }
        }
    }
    if let Some(Value::Array(origins)) = object.get_mut("origins") {
        for origin in origins.iter_mut().filter_map(Value::as_object_mut) {
            origin.remove("source_revision");
            origin.remove("input_scope");
            if origin.get("read_only") == Some(&Value::Bool(false)) {
                origin.remove("read_only");
            }
        }
    }
    if let Some(Value::Object(omitted)) = object.get_mut("omitted") {
        omitted.remove("limits");
        omitted.remove("whole_facts");
    }
}

/// The native facts of the rows of one response: the discover rows (lookup, by_signature,
/// list_contents) and the observe focal node. The one place that decides what a row carries.
///
/// - Default: a row carries no `semantic_facts`. The coverage claims of every row go into one
///   [`CoverageSummary`] for the response ([`RowFactReader::summary`]), so the fail-closed
///   evidence stays: every `incomplete` and `unavailable` claim, every gap reason with its
///   distinct-gap count, every unmatched census, and every row whose facts are truncated,
///   unavailable, or read-only.
/// - `include_coverage`: each row also keeps its own `semantic_facts`, without the parts that
///   only copy other data of the response (see [`Shape::Row`]).
///
/// The response status and its coverage diagnostics do not come from here, so they are the same
/// with and without `include_coverage`.
///
/// Rows can share a claim: rows of one file share the claims of that file (its gaps and its
/// census of sites), and rows of one compilation share its claims. A claim is given in full once,
/// on the first row that has it. A later row keeps only its scope, capability, and state, and
/// names that row (`see_row`, `qualified_name`), so each gap and each site shows one time.
pub struct RowFactReader<'a> {
    snapshot: &'a OpenedSnapshot,
    /// Shared single-transaction reader with memoized `(file, compilation)` coverage,
    /// initialized lazily on first read so `new` stays infallible.
    reader: Option<SemanticFactReader<'a>>,
    policy: RenderPolicy,
    include_coverage: bool,
    summary: bool,
    coverage: CoverageSummary,
    /// The row (1-based position in the response, and qualified name) that gave each claim.
    given: std::collections::BTreeMap<CoverageKey, (usize, String)>,
    /// Memoized `(GapKey, reason)` per `GapId` across rows sharing file/compilation gaps.
    gap_cache: HashMap<GapId, (GapKey, String)>,
}

impl<'a> RowFactReader<'a> {
    /// `summary`: the page is in summary mode, so a kept typed signature leaves out its params.
    pub fn new(
        snapshot: &'a OpenedSnapshot,
        policy: RenderPolicy,
        include_coverage: bool,
        summary: bool,
    ) -> Self {
        Self {
            snapshot,
            reader: None,
            policy,
            include_coverage,
            summary,
            coverage: CoverageSummary::default(),
            given: Default::default(),
            gap_cache: HashMap::new(),
        }
    }

    fn ensure_reader(&mut self) -> Result<&mut SemanticFactReader<'a>> {
        if self.reader.is_none() {
            self.reader = Some(SemanticFactReader::new(self.snapshot)?);
        }
        Ok(self.reader.as_mut().expect("reader initialized above"))
    }

    /// Read the stored graph [`rmc_graph_model::FunctionSignature`] of `target` through this
    /// reader's shared read transaction.
    pub fn function_signature(
        &mut self,
        target: NodeId,
    ) -> Result<Option<rmc_graph_model::FunctionSignature>> {
        self.ensure_reader()?.txn().signature(target)
    }

    #[cfg(test)]
    pub(crate) fn source_claim_reads(&self) -> usize {
        self.reader
            .as_ref()
            .map_or(0, SemanticFactReader::source_claim_reads)
    }

    /// Add the row `target` to the summary. Returns the row's own `semantic_facts` only with
    /// `include_coverage`. Without it, the facts are read as typed data and never rendered.
    pub fn read(&mut self, target: NodeId, qualified_name: &str) -> Result<Option<Value>> {
        self.read_with_limits(target, qualified_name, SemanticReadLimits::default())
    }

    pub(crate) fn read_with_limits(
        &mut self,
        target: NodeId,
        qualified_name: &str,
        limits: SemanticReadLimits,
    ) -> Result<Option<Value>> {
        let shape = Shape::Row(target);
        // The coverage claims alone: each claim has its own read budget, and the read leaves out
        // the types and proofs. So the summary has the claims of almost every row, also when the
        // row's whole facts do not fit (output-9 step 3). The status and the summary are the same
        // with and without `include_coverage`.
        let claims = match self.ensure_reader()?.node_semantic_coverage(target, limits) {
            Ok(claims) => claims,
            Err(error) => {
                let Some(value) = unavailable_as(&error, shape) else {
                    return Err(error);
                };
                let digest = CoverageDigest {
                    unavailable: Some("read_limit"),
                    ..Default::default()
                };
                self.coverage.add(qualified_name, &digest);
                return Ok(self.include_coverage.then_some(value));
            }
        };
        let txn = self.reader.as_ref().expect("reader initialized").txn();
        let digest = digest_coverage(txn, &claims, &mut self.gap_cache)?;
        let value = if self.include_coverage {
            Some(self.row_facts(target, &claims, qualified_name, limits)?)
        } else {
            None
        };
        self.coverage.add(qualified_name, &digest);
        Ok(value)
    }

    /// The row's own `semantic_facts` (`include_coverage`). The whole facts when they fit the read
    /// limits; else the coverage claims, with `omitted` naming the parts that are left out, the
    /// limit that stopped the read, and the size of the whole facts.
    fn row_facts(
        &mut self,
        target: NodeId,
        claims: &NodeSemanticCoverage,
        qualified_name: &str,
        limits: SemanticReadLimits,
    ) -> Result<Value> {
        let shape = Shape::Row(target);
        let stopped = match self.ensure_reader()?.node_semantic_facts(target, limits) {
            Ok(facts) => {
                let txn = self.reader.as_ref().expect("reader initialized").txn();
                let value = bounded_as(
                    render_node_facts(
                        self.snapshot,
                        txn,
                        &facts,
                        limits,
                        &self.policy,
                        self.summary,
                        shape,
                    ),
                    limits,
                    shape,
                )?;
                if value["status"] != "unavailable" {
                    let mut value = value;
                    let source = [
                        facts.source_coverage.as_slice(),
                        facts.source_declarations.as_slice(),
                    ]
                    .concat();
                    self.refer_to_given_claims(
                        &mut value,
                        &facts.coverage,
                        &source,
                        qualified_name,
                    );
                    lean_row_facts(&mut value, &self.policy);
                    return Ok(value);
                }
                "semantic wire byte budget exceeded".to_string()
            }
            Err(error)
                if error
                    .downcast_ref::<rmc_graph_query::semantic_facts::SemanticReadBudgetExceeded>()
                    .is_some() =>
            {
                error.to_string()
            }
            Err(error) => return Err(error),
        };
        let txn = self.reader.as_ref().expect("reader initialized").txn();
        let mut value = bounded_as(
            render_node_coverage(txn, claims, limits, &self.policy, shape),
            limits,
            shape,
        )?;
        if value["status"] != "unavailable" {
            let include_whole_facts = self.policy.shows_internals();
            let reader = self.reader.as_mut().expect("reader initialized");
            value["omitted"] = omitted_parts(reader, target, &stopped, limits, include_whole_facts);
            // On-point slice 6a (defect `10 I-10`): parts left out for the read limit make the
            // facts truncated; `truncated: false` next to `omitted` said the opposite.
            value["truncated"] = serde_json::Value::Bool(true);
            let source = [
                claims.source_coverage.as_slice(),
                claims.source_declarations.as_slice(),
            ]
            .concat();
            self.refer_to_given_claims(&mut value, &claims.coverage, &source, qualified_name);
        }
        lean_row_facts(&mut value, &self.policy);
        Ok(value)
    }

    /// Replace each claim that an earlier row gave with its scope, capability, and state, and the
    /// row that gave it. The rendered claims are in the order of the typed claims, so the typed
    /// key names each one.
    fn refer_to_given_claims(
        &mut self,
        value: &mut Value,
        coverage: &[rmc_graph_query::semantic_facts::ScopedCoverageFacts],
        source_coverage: &[rmc_graph_query::semantic_facts::ScopedCoverageFacts],
        qualified_name: &str,
    ) {
        let row = self.coverage.rows + 1;
        for (section, typed) in [("coverage", coverage), ("source_coverage", source_coverage)] {
            let Some(claims) = value.get_mut(section).and_then(Value::as_array_mut) else {
                continue;
            };
            for (claim, scoped) in claims.iter_mut().zip(typed) {
                match self.given.entry(scoped.key.clone()) {
                    std::collections::btree_map::Entry::Occupied(given) => {
                        let (row, name) = given.get();
                        let (scope, capability, state) = (
                            claim["scope"].take(),
                            claim["capability"].take(),
                            claim["state"].take(),
                        );
                        *claim = json!({"scope": scope, "capability": capability, "state": state,
                            "see_row": row, "qualified_name": name});
                    }
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert((row, qualified_name.to_string()));
                    }
                }
            }
        }
    }

    /// Whether the reader keeps the coverage detail (`include_coverage`).
    pub fn include_coverage(&self) -> bool {
        self.include_coverage
    }

    /// The coverage summary of the rows read so far, or `None` when no row was read.
    ///
    /// The full block only with `include_coverage` (on-point slice 1, proposal 7.1.2). By default
    /// one line: its state and its distinct gap count ([`CoverageSummary::to_line`]).
    pub fn summary(&self) -> Option<Value> {
        if self.coverage.is_empty() {
            return None;
        }
        Some(if self.include_coverage {
            self.coverage.to_value(self.snapshot, true)
        } else {
            self.coverage.to_line()
        })
    }
}

fn read_node_inner(
    snapshot: &OpenedSnapshot,
    target: NodeId,
    limits: SemanticReadLimits,
    policy: &RenderPolicy,
    summary: bool,
) -> Result<Value> {
    let facts = match snapshot.node_semantic_facts(target, limits) {
        Ok(facts) => facts,
        Err(error) => return unavailable(&error).map(Ok).unwrap_or(Err(error)),
    };
    let txn = snapshot.read_txn()?;
    render_node_facts(snapshot, &txn, &facts, limits, policy, summary, Shape::Full)
}

fn render_node_facts(
    snapshot: &OpenedSnapshot,
    txn: &GraphReadTxn<'_>,
    facts: &rmc_graph_query::semantic_facts::NodeSemanticFacts,
    limits: SemanticReadLimits,
    policy: &RenderPolicy,
    summary: bool,
    shape: Shape,
) -> Result<Value> {
    let mut budget = WireBudget::new(limits);
    let mut origins = Vec::new();
    for record in &facts.origins {
        origins.push(row_origin(
            origin(txn, record, policy, &mut budget, None)?,
            record,
            shape,
        ));
    }
    let mut node_coverage = Vec::new();
    for scoped in &facts.coverage {
        node_coverage.push(coverage(txn, scoped, policy, &mut budget, shape)?);
    }
    let mut source_coverage = Vec::new();
    for scoped in &facts.source_coverage {
        source_coverage.push(coverage(txn, scoped, policy, &mut budget, shape)?);
    }
    if let Shape::Row(_) = shape {
        // A row also gives the Declarations claims of its source files, as its summary does.
        for scoped in &facts.source_declarations {
            source_coverage.push(coverage(txn, scoped, policy, &mut budget, shape)?);
        }
    }
    let typed_signature = facts.typed_signature.as_ref().map(|record| -> Result<Value> {
        let mut val = json!({"type_table": fact_ref(&record.type_table),
            "signature": wire(&record.signature.signature)?, "availability": wire(&record.signature.availability)?,
            "is_async": record.signature.is_async, "is_const": record.signature.is_const,
            "params": if summary { Value::Null } else { wire(&record.signature.params)? }});
        normalize_kind_strings(&mut val);
        Ok(val)
    }).transpose()?;
    let inherent_impls = facts.inherent_impls.as_ref().map(|record| -> Result<Value> {
        let mut members = Vec::new();
        for member in &record.members { members.push(node(txn, *member, policy, &mut budget)?); }
        let mut val = json!({"self_type": wire(&record.self_ty)?, "type_table": fact_ref(&record.type_table),
            "completeness": wire(&record.completeness)?, "members": members,
            "implementation_count": record.implementations.len()});
        normalize_kind_strings(&mut val);
        Ok(val)
    }).transpose()?;
    let types: Vec<Value> = facts
        .types
        .iter()
        .map(|record| {
            let mut val = json!({"type_table": fact_ref(&record.type_table), "ty": record.ty, "kind": record.kind});
            normalize_kind_strings(&mut val);
            val
        })
        .collect();
    let proofs: Vec<Value> = facts
        .proofs
        .iter()
        .map(|proof| {
            json!({"rule": proof.rule,
        "state": wire(&proof.state).unwrap_or(Value::Null),
        "positive_input_count": proof.dependencies.positive_inputs.len(),
        "candidate_bucket_count": proof.dependencies.candidate_buckets.len()})
        })
        .collect();
    let mut out = json!({"snapshot": {"graph_fingerprint": snapshot.graph_id()}, "source_revision": {"fingerprint": snapshot.fingerprint()},
        "typed_signature": typed_signature, "types": types, "inherent_impls": inherent_impls,
        "origins": origins, "proofs": proofs, "coverage": node_coverage,"source_coverage":source_coverage, "truncated": facts.truncated});
    if let (Shape::Row(_), Some(object)) = (shape, out.as_object_mut()) {
        // The response coverage summary gives the snapshot and the source revision once.
        object.remove("snapshot");
        object.remove("source_revision");
        object.retain(|_, value| !value.is_null());
    }
    Ok(out)
}

/// The row form of a node's coverage claims ([`NodeSemanticCoverage`]): its origins, its node
/// claims, and the Calls and Declarations claims of its source files.
fn render_node_coverage(
    txn: &GraphReadTxn<'_>,
    claims: &NodeSemanticCoverage,
    limits: SemanticReadLimits,
    policy: &RenderPolicy,
    shape: Shape,
) -> Result<Value> {
    let mut budget = WireBudget::new(limits);
    let mut origins = Vec::new();
    for record in &claims.origins {
        origins.push(row_origin(
            origin(txn, record, policy, &mut budget, None)?,
            record,
            shape,
        ));
    }
    let mut node_coverage = Vec::new();
    for scoped in &claims.coverage {
        node_coverage.push(coverage(txn, scoped, policy, &mut budget, shape)?);
    }
    let mut source_coverage = Vec::new();
    for scoped in claims
        .source_coverage
        .iter()
        .chain(&claims.source_declarations)
    {
        source_coverage.push(coverage(txn, scoped, policy, &mut budget, shape)?);
    }
    let mut out = json!({"origins": origins, "coverage": node_coverage,
        "source_coverage": source_coverage, "truncated": !claims.census_omitted.is_empty()});
    if !claims.census_omitted.is_empty() {
        out["census_omitted"] = json!(claims.census_omitted.len());
    }
    Ok(out)
}

/// The largest limits that a semantic read accepts (`SemanticReadLimits::validate`).
const LARGEST_READ_LIMITS: SemanticReadLimits = SemanticReadLimits {
    max_rows: 256,
    max_items: 16384,
    max_bytes: 1024 * 1024,
};

/// What a row's `semantic_facts` leave out when its whole facts do not fit `limits`: the parts,
/// the limit that stopped the read, and (when `include_whole_facts` is enabled under debug/internal
/// rendering) the size of the whole facts read under [`LARGEST_READ_LIMITS`].
fn omitted_parts(
    reader: &mut SemanticFactReader<'_>,
    target: NodeId,
    stopped: &str,
    limits: SemanticReadLimits,
    include_whole_facts: bool,
) -> Value {
    if !include_whole_facts {
        return json!({
            "parts": ["typed_signature", "types", "inherent_impls", "proofs"],
            "reason": "read_limit",
            "stopped_by": stopped,
        });
    }
    let size = match reader.node_semantic_facts(target, LARGEST_READ_LIMITS) {
        Ok(facts) => {
            let claims = || {
                facts
                    .coverage
                    .iter()
                    .chain(&facts.source_coverage)
                    .chain(&facts.source_declarations)
            };
            json!({"types": facts.types.len(), "origins": facts.origins.len(),
                "proofs": facts.proofs.len(),
                "census_sites": claims().filter_map(|claim| claim.accounting.as_ref()).map(|census| census.sites.len()).sum::<usize>(),
                "lookup_evidence": claims().map(|claim| claim.lookup_evidence.len()).sum::<usize>()})
        }
        Err(_) => json!(format!(
            "larger than the largest read limits ({} rows, {} items, {} bytes)",
            LARGEST_READ_LIMITS.max_rows,
            LARGEST_READ_LIMITS.max_items,
            LARGEST_READ_LIMITS.max_bytes
        )),
    };
    json!({"parts": ["typed_signature", "types", "inherent_impls", "proofs"],
        "reason": "read_limit", "stopped_by": stopped,
        "limits": {"max_rows": limits.max_rows, "max_items": limits.max_items, "max_bytes": limits.max_bytes},
        "whole_facts": size})
}

fn read_calls_inner(
    snapshot: &OpenedSnapshot,
    caller: NodeId,
    limits: SemanticReadLimits,
    policy: &RenderPolicy,
    incoming: bool,
    site_limit: Option<usize>,
    kinds: (
        Option<&std::collections::BTreeSet<String>>,
        Option<&std::collections::BTreeSet<String>>,
    ),
    caller_crate: Option<&str>,
) -> Result<Value> {
    let facts = match if incoming {
        snapshot.typed_calls_to(caller, limits)
    } else {
        snapshot.typed_calls_from(caller, limits)
    } {
        Ok(facts) => facts,
        Err(error) => return unavailable(&error).map(Ok).unwrap_or(Err(error)),
    };
    let txn = snapshot.read_txn()?;
    let mut budget = WireBudget::new(limits);
    let mut allowed = |id: Option<NodeId>, filter| -> Result<bool> {
        let value = id
            .map(|id| node(&txn, id, policy, &mut budget))
            .transpose()?;
        Ok(crate::audit_filters::target_kind_allowed(
            value.as_ref().and_then(|node| node["target_kind"].as_str()),
            filter,
        ))
    };
    let caller_in_crate = |id: Option<NodeId>| -> Result<bool> {
        let Some(want) = caller_crate else {
            return Ok(true);
        };
        let Some(id) = id else {
            return Ok(false);
        };
        let Some(caller_node) = txn.node(id)? else {
            return Ok(false);
        };
        let Some(crate_id) = caller_node.crate_id else {
            return Ok(false);
        };
        Ok(txn
            .node(crate_id)?
            .is_some_and(|krate| krate.qualified_name == want))
    };
    let mut selected_legacy = Vec::new();
    for record in &facts.legacy_edges {
        if allowed(record.usage.consumer_function, kinds.0)?
            && allowed(Some(record.usage.target), kinds.1)?
            && caller_in_crate(record.usage.consumer_function)?
        {
            selected_legacy.push(record);
        }
    }
    let mut sites = Vec::new();
    let mut selected = Vec::new();
    for record in &facts.typed_calls {
        if allowed(Some(record.call.caller), kinds.0)?
            && allowed(record.call.target, kinds.1)?
            && caller_in_crate(Some(record.call.caller))?
        {
            selected.push(record);
        }
    }
    let total = selected.len();
    drop(allowed);
    let mut scopes = InputScopes::default();
    for record in selected.into_iter().take(site_limit.unwrap_or(usize::MAX)) {
        let mut candidates = Vec::new();
        for id in &record.call.candidates {
            candidates.push(node(&txn, *id, policy, &mut budget)?);
        }
        let mut gaps = Vec::new();
        for id in &record.call.gaps {
            let gap = txn
                .resolution_gap(*id)?
                .ok_or_else(|| anyhow::anyhow!("missing call site gap"))?;
            budget.charge(&gap)?;
            let mut row = json!({"reason": wire(&gap.reason)?});
            if let (Some((start, end)), Some(object)) = (gap.span, row.as_object_mut()) {
                object.insert("byte_start".to_string(), json!(start));
                object.insert("byte_end".to_string(), json!(end));
            }
            gaps.push(gap_row(&txn, &gap, &mut row)?);
        }
        let gaps = sorted_gaps(gaps);
        let roles: Vec<Value> = record
            .roles
            .iter()
            .map(|role| {
                json!({"role": wire(&role.role).unwrap_or(Value::Null),
            "ordinal": role.ordinal, "gap_count": role.gaps.len()})
            })
            .collect();
        // 06.36: the trait method a call names, with its trait-space
        // substitutions, reported apart from the selected target.
        let trait_method = match &record.call.trait_method {
            Some(identity) => {
                json!({"target": node(&txn, identity.target, policy, &mut budget)?, "substitutions": wire(&identity.substitutions)?})
            }
            None => Value::Null,
        };
        let mut site = json!({"dispatch": wire(&record.call.dispatch)?, "confidence": wire(&record.confidence)?, "trait_method": trait_method,
            "target": record.call.target.map(|id| node(&txn, id, policy, &mut budget)).transpose()?,
            "candidates": candidates, "completeness": wire(&record.call.completeness)?,
            "origin": origin(&txn, &record.origin, policy, &mut budget, Some(&mut scopes))?, "roles": roles,
            "type_table": fact_ref(&record.call.type_table), "result_type": wire(&record.call.result_type)?,
            "substitutions": wire(&record.call.substitutions)?, "adjustments": wire(&record.call.adjustments)?,
            "proof": record.proof.as_ref().map(|p| json!({"rule": p.rule,"state": wire(&p.state).unwrap_or(Value::Null)})),
            "gaps": gaps});
        // An incoming site's target is the focus itself: name the function that makes the call.
        if incoming {
            site["caller"] = node(&txn, record.call.caller, policy, &mut budget)?;
        }
        sites.push(site);
    }
    let mut legacy = Vec::new();
    let legacy_total = selected_legacy.len();
    for record in selected_legacy
        .into_iter()
        .take(site_limit.unwrap_or(usize::MAX))
    {
        legacy.push(json!({
            "caller": record.usage.consumer_function.map(|id| node(&txn, id, policy, &mut budget)).transpose()?,
            "target": node(&txn, record.usage.target, policy, &mut budget)?,
            "file": record.usage.file,
            "byte_start": record.usage.start,
            "byte_end": record.usage.end,
            "reference_kind": wire(&record.usage.reference_kind)?,
            "confidence": wire(&record.confidence)?,
            "proof": record.proof.as_ref().map(|p| json!({"rule": p.rule, "state": wire(&p.state).unwrap_or(Value::Null)})),
        }));
    }
    Ok(json!({
        "sites": sites,
        "returned": sites.len(),
        "available_site_count": total,
        "input_scopes": scopes.0,
        "legacy_records": legacy,
        "legacy_record_count": legacy_total,
        "legacy_records_page": {
            "has_more": legacy.len() < legacy_total,
            "returned": legacy.len(),
            "total": legacy_total,
        },
        "direction": if incoming {"incoming"} else {"outgoing"},
        "truncated": facts.truncated || sites.len() < total,
    }))
}

fn read_census_inner(
    snapshot: &OpenedSnapshot,
    key: &CoverageKey,
    policy: &RenderPolicy,
) -> Result<Value> {
    let facts = match snapshot.scoped_semantic_coverage(key, SemanticReadLimits::default()) {
        Ok(facts) => facts,
        Err(error) => return unavailable(&error).map(Ok).unwrap_or(Err(error)),
    };
    let txn = snapshot.read_txn()?;
    scoped_census(
        &txn,
        &facts,
        policy,
        &mut WireBudget::new(SemanticReadLimits::default()),
        Shape::Full,
    )
}

pub fn read_node(
    snapshot: &OpenedSnapshot,
    target: NodeId,
    limits: SemanticReadLimits,
    policy: &RenderPolicy,
    summary: bool,
) -> Result<Value> {
    bounded(
        read_node_inner(snapshot, target, limits, policy, summary),
        limits,
    )
}
/// The typed call sites of `caller` (`incoming`: the sites that call it), up to `site_limit`.
/// Each site's `origin.input_scope` names an entry of the read's `input_scopes` table (the decoded
/// unit key, written once). `legacy_records` are the reference records of the same calls, counted
/// by `legacy_record_count`; `truncated` is about the typed sites only.
pub fn read_calls(
    snapshot: &OpenedSnapshot,
    caller: NodeId,
    limits: SemanticReadLimits,
    policy: &RenderPolicy,
    incoming: bool,
    site_limit: Option<usize>,
    kinds: (
        Option<&std::collections::BTreeSet<String>>,
        Option<&std::collections::BTreeSet<String>>,
    ),
) -> Result<Value> {
    read_calls_in_crate(
        snapshot, caller, limits, policy, incoming, site_limit, kinds, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn read_calls_in_crate(
    snapshot: &OpenedSnapshot,
    caller: NodeId,
    limits: SemanticReadLimits,
    policy: &RenderPolicy,
    incoming: bool,
    site_limit: Option<usize>,
    kinds: (
        Option<&std::collections::BTreeSet<String>>,
        Option<&std::collections::BTreeSet<String>>,
    ),
    caller_crate: Option<&str>,
) -> Result<Value> {
    bounded(
        read_calls_inner(
            snapshot,
            caller,
            limits,
            policy,
            incoming,
            site_limit,
            kinds,
            caller_crate,
        ),
        limits,
    )
}
pub fn read_census(
    snapshot: &OpenedSnapshot,
    key: &CoverageKey,
    policy: &RenderPolicy,
) -> Result<Value> {
    bounded(
        read_census_inner(snapshot, key, policy),
        SemanticReadLimits::default(),
    )
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn wire_for_test<T: Serialize>(value: &T) -> Result<Value> {
    wire(value)
}

#[cfg(test)]
#[path = "../tests/native_fact_reads_summary_tests.rs"]
mod summary_tests;
