//! Discover response wire types and shared crate metric rows.

use super::{CompactReadiness, is_false};
use crate::params::{CrateTargetKind, DiscoverScope};
use crate::response::{ListMeta, ReadWorkReport, ReadinessRefusal};
use rmc_graph_model::{ItemKind, NodeId, NodeKind};
use rmc_graph_query::model::CrateMetric;
use rmc_runtime::ReadFreshness;
use rmc_tools_common::wire_shape::{RoleNode, StatusFacts, WirePage, serialize_opt_snake_enum};
use serde::{Serialize, Serializer};
use std::collections::BTreeMap;
use std::time::Instant;

fn round_to(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

/// A crate metric ratio (instability, abstractness) as serialized: 2 decimals.
pub fn round_ratio(value: f64) -> f64 {
    round_to(value, 2)
}

/// A match or similarity score as serialized: 4 decimals, enough to compare with the
/// similarity thresholds (0.93, 0.94, 0.97). Code decisions use the unrounded value.
pub fn round_score(value: f32) -> f64 {
    round_to(f64::from(value), 4)
}

fn serialize_ratio<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(round_ratio(*value))
}

fn serialize_score<S: Serializer>(value: &Option<f32>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.serialize_some(&round_score(*value)),
        None => serializer.serialize_none(),
    }
}

/// `remote = "Self"`: the derive makes the inherent `DiscoverResponse::serialize` (every field
/// but `candidates`); the `Serialize` impl below adds `candidates`, except for a rows-only mode.
#[derive(Debug, Clone, Serialize)]
#[serde(remote = "Self")]
pub struct DiscoverResponse {
    /// The discover mode (`lookup`, `list_contents`, …); internal-only (envelope v2 sends no
    /// `request_kind` echo).
    #[serde(skip)]
    pub request_kind: &'static str,
    /// Envelope-v2 status facts (`answered`, `complete`, `exhaustive`), set by `finalize_response`.
    pub status: StatusFacts,
    /// Internal next-page cursor, projected into `page.next_cursor` by `finalize_response`.
    #[serde(skip)]
    pub next_cursor: Option<String>,
    /// The workspace of the request. Not sent: it only echoes the request's `workspace`
    /// (on-point slice 1, proposal 7.1.5).
    #[serde(skip)]
    pub directory: String,
    /// The request asked for the coverage detail (`include_coverage: true`). Without it,
    /// [`crate::discover::response::finalize_response`] sends the one-line diagnostics and drops
    /// the `work` report of a full scan (on-point slice 1, proposal 7.1).
    #[serde(skip)]
    pub include_coverage: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<DiscoverScope>,
    /// Internal pagination metadata, projected into `page: Option<WirePage>` by `finalize_response`.
    #[serde(skip)]
    pub list_meta: ListMeta,
    /// Native envelope-v2 pagination block, hoisted to top-level `page` by `read_envelope`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<WirePage>,
    /// Not sent for a rows-only mode (`rows_only`) with no candidates.
    #[serde(skip)]
    pub candidates: Vec<DiscoverCandidate>,
    /// The mode returns its results as `summary.structural_aggregate.rows`, with no candidate
    /// list; `list_meta` pages those rows, and the status reads them.
    #[serde(skip)]
    pub rows_only: bool,
    /// Body-stripped Rust AST outline (`list_contents(format="outline")`), lifted to plain-text
    /// content block `outline_block` by `wire_text::extract_source_blocks`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<DiscoverSummary>,
    pub diagnostics: Vec<DiscoverDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<ReadWorkReport>,
    /// The index states; `readiness.hypergraph.fingerprint` is the one copy of the snapshot
    /// fingerprint in a discover response. Preserved verbatim when `include_readiness: true` or
    /// readiness-triggering modes run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readiness: Option<DiscoverReadiness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timings: Option<DiscoverTimings>,
    pub token_cost: usize,
}

impl Serialize for DiscoverResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Fields<'a>(&'a DiscoverResponse);
        impl Serialize for Fields<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                DiscoverResponse::serialize(self.0, serializer)
            }
        }
        #[derive(Serialize)]
        struct Wire<'a> {
            #[serde(flatten)]
            fields: Fields<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            candidates: Option<&'a [DiscoverCandidate]>,
        }
        let unused = self.rows_only && self.candidates.is_empty();
        Wire {
            fields: Fields(self),
            candidates: (!unused).then_some(self.candidates.as_slice()),
        }
        .serialize(serializer)
    }
}

/// One Declarations gap as a `declarations_incomplete` diagnostic shows it: the workspace file,
/// the byte span (`byte_start`/`byte_end`), and the reason. The response adds the 1-based
/// `line_start` and `line_end` (and drops `byte_start`/`byte_end`) when the snapshot's checked
/// line table has the file (`response::json_result_with_lines`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DeclarationGapView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_end: Option<u32>,
    pub reason: String,
}

/// One workspace file of a scope with no Declarations key, as a `declarations_incomplete`
/// diagnostic names it: no proof either way (for example a file that the build parsed with
/// recovery). `compilations` counts the compilations that have no key for the file.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UnavailableFileView {
    pub file: String,
    pub reason: &'static str,
    pub compilations: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// TM-04: the tiny stale answer shared by every discover mode (lookup, workspace_overview, …).
///
/// A stale snapshot yields no candidates, so the full [`DiscoverResponse`] machinery only added
/// bulk: the same cause once under `data.diagnostics` and again in the hoisted envelope list,
/// plus readiness prose restating states that already have structured fields. This response
/// carries the shared refusal (status / workspace_root / setup_action / ONE diagnostic / retry)
/// with the index states as fields, the empty candidate list, and nothing else — no paging
/// metadata for a page that cannot exist, and no readiness prose.
#[derive(Debug)]
pub struct CompactStaleResponse {
    pub request_kind: &'static str,
    pub refusal: ReadinessRefusal,
    pub candidates: [DiscoverCandidate; 0],
    pub readiness: CompactReadiness,
    pub timings: DiscoverTimings,
    pub token_cost: usize,
}

impl Serialize for CompactStaleResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.refusal).map_err(serde::ser::Error::custom)?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "status".to_owned(),
                StatusFacts {
                    answered: false,
                    complete: false,
                    exhaustive: false,
                }
                .to_value(),
            );
            if let Some(serde_json::Value::Array(diagnostics)) = object.get_mut("diagnostics") {
                for diagnostic in diagnostics
                    .iter_mut()
                    .filter_map(serde_json::Value::as_object_mut)
                {
                    diagnostic
                        .entry("field".to_owned())
                        .or_insert_with(|| serde_json::Value::from("workspace"));
                    if let Some(step @ serde_json::Value::Object(_)) =
                        diagnostic.remove("setup_action")
                    {
                        diagnostic.entry("fix".to_owned()).or_insert(step);
                    }
                }
            }
            object.insert("candidates".to_owned(), serde_json::json!([]));
            object.insert(
                "readiness".to_owned(),
                serde_json::to_value(&self.readiness).map_err(serde::ser::Error::custom)?,
            );
            object.insert(
                "timings".to_owned(),
                serde_json::to_value(&self.timings).map_err(serde::ser::Error::custom)?,
            );
            object.insert(
                "token_cost".to_owned(),
                serde_json::Value::from(self.token_cost),
            );
        }
        value.serialize(serializer)
    }
}

impl CompactStaleResponse {
    pub fn new(
        request_kind: &'static str,
        refusal: ReadinessRefusal,
        readiness: &rmc_runtime::readiness::Readiness<'_>,
        started: Instant,
    ) -> Self {
        let mut response = Self {
            request_kind,
            refusal,
            candidates: [],
            readiness: CompactReadiness {
                hypergraph: IndexState::Stale,
                bm25_chunks: match readiness.bm25_state {
                    rmc_runtime::readiness::Bm25State::Fresh => IndexState::Ready,
                    rmc_runtime::readiness::Bm25State::Stale => IndexState::Stale,
                    rmc_runtime::readiness::Bm25State::Missing => IndexState::Missing,
                },
                item_embeddings: IndexState::Stale,
            },
            timings: DiscoverTimings {
                total_ms: started.elapsed().as_millis() as u64,
                syntax_audit_ms: None,
            },
            token_cost: 0,
        };
        // As the wire result sends it (native envelope v2).
        response.token_cost = serde_json::to_value(&response)
            .ok()
            .map(rmc_tools_common::response::v2_envelope_token_cost)
            .unwrap_or(0);
        response
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoverTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_end: Option<u32>,
}

impl DiscoverTarget {
    pub fn is_empty(&self) -> bool {
        self.qualified_name.is_none()
            && self.file.is_none()
            && self.byte_start.is_none()
            && self.byte_end.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct DiscoverCandidate {
    /// Internal graph `NodeId` of the declaring item or module when known at candidate
    /// construction time (excluded from wire serialization). Lets `fill_row_declarations`
    /// resolve exact declarations in O(1) even when `file`/`span` hold an inner hit span
    /// (such as `by_content(exact_literal)` or syntax audits).
    pub declaration_node_id: Option<NodeId>,
    /// The observe target. Not sent when it only repeats the row: then the target is
    /// `{file, byte_start: span[0], byte_end: span[1]}` when the row has `file` and `span`, and
    /// `{qualified_name}` when it does not (see [`Self::drop_repeated_names`]).
    pub target: DiscoverTarget,
    pub qualified_name: Option<String>,
    /// Not sent when it is the last `::` segment of `qualified_name`.
    pub display_name: Option<String>,
    pub kind: Option<NodeKind>,
    pub item_kind: Option<ItemKind>,
    /// Owning Cargo target kind, for candidates whose identity needs it: two
    /// crate targets of one package share a `qualified_name` (TM-03).
    pub target_kind: Option<CrateTargetKind>,
    pub file: Option<String>,
    /// 1-based line range when known directly from the source chunk (e.g. a BM25 fallback row on a
    /// changed file or without a snapshot); graph-backed rows leave these `None` so `LineLocator`
    /// fills them from the snapshot's checked line table.
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
    pub span: Option<(u32, u32)>,
    pub visibility: Option<String>,
    pub signature: Option<serde_json::Value>,
    /// On-point slice 6b (proposal 12, lean rows: "lookup candidate"): the first doc line of a
    /// lookup row, next to its `signature` (they replace the lookup `preview`).
    pub doc: Option<String>,
    /// On-point slice 6b (proposal 12, lean rows: "`list_contents` row"; review 16 I-14): the own
    /// file of an out-of-line module (`x.rs` of `mod x;`); the row's `file` and lines are its
    /// `mod` item.
    pub module_file: Option<String>,
    pub semantic_facts: Option<serde_json::Value>,
    pub details: Option<serde_json::Value>,
    /// Not sent when it carries no information (see [`DiscoverMatch::is_uninformative`]).
    pub match_info: DiscoverMatch,
    pub preview: Option<String>,
}

impl Serialize for DiscoverCandidate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct WireCandidate<'a> {
            #[serde(skip_serializing_if = "DiscoverTarget::is_empty")]
            target: &'a DiscoverTarget,
            #[serde(skip_serializing_if = "Option::is_none")]
            qualified_name: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            display_name: &'a Option<String>,
            #[serde(
                skip_serializing_if = "Option::is_none",
                serialize_with = "serialize_opt_snake_enum"
            )]
            node_kind: Option<NodeKind>,
            #[serde(
                skip_serializing_if = "Option::is_none",
                serialize_with = "serialize_opt_snake_enum"
            )]
            item_kind: &'a Option<ItemKind>,
            #[serde(skip_serializing_if = "Option::is_none")]
            target_kind: &'a Option<CrateTargetKind>,
            #[serde(skip_serializing_if = "Option::is_none")]
            file: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            line_start: &'a Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            line_end: &'a Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            byte_start: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            byte_end: Option<u32>,
            #[serde(skip_serializing_if = "Option::is_none")]
            visibility: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            signature: &'a Option<serde_json::Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            doc: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            module_file: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            semantic_facts: &'a Option<serde_json::Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            details: &'a Option<serde_json::Value>,
            #[serde(
                rename = "match",
                skip_serializing_if = "DiscoverMatch::is_uninformative"
            )]
            match_info: &'a DiscoverMatch,
            #[serde(skip_serializing_if = "Option::is_none")]
            preview: &'a Option<String>,
        }

        let node_kind = match self.kind {
            Some(NodeKind::Item) if self.item_kind.is_some() => None,
            other => other,
        };
        let (byte_start, byte_end) = match self.span {
            Some((start, end)) => (Some(start), Some(end)),
            None => (None, None),
        };
        WireCandidate {
            target: &self.target,
            qualified_name: &self.qualified_name,
            display_name: &self.display_name,
            node_kind,
            item_kind: &self.item_kind,
            target_kind: &self.target_kind,
            file: &self.file,
            line_start: &self.line_start,
            line_end: &self.line_end,
            byte_start,
            byte_end,
            visibility: &self.visibility,
            signature: &self.signature,
            doc: &self.doc,
            module_file: &self.module_file,
            semantic_facts: &self.semantic_facts,
            details: &self.details,
            match_info: &self.match_info,
            preview: &self.preview,
        }
        .serialize(serializer)
    }
}

impl DiscoverCandidate {
    /// Attach the exact graph `NodeId` of the declaring item or module so post-dispatch
    /// declaration rendering (`fill_row_declarations`) can look it up directly.
    pub fn with_declaration_node(mut self, id: NodeId) -> Self {
        self.declaration_node_id = Some(id);
        self
    }

    /// Remove the fields that only repeat other fields: a `display_name` that is the last
    /// `::` segment of `qualified_name`, a `target` that is only the row's `file` and `span`,
    /// a `target` that is only the row's `qualified_name` on a row with no `file` and `span`,
    /// and a `details.target_kind` that is the candidate's `target_kind`.
    ///
    /// One rule rebuilds a removed `target`: the row's `file` and `span` when it has both,
    /// else its `qualified_name`. So a name target on a row that also has a site (a syntax
    /// finding resolved to its owner) stays.
    pub fn drop_repeated_names(&mut self) {
        if let (Some(display), Some(qualified)) = (&self.display_name, &self.qualified_name)
            && qualified.rsplit("::").next() == Some(display.as_str())
        {
            self.display_name = None;
        }
        let row_site = self.file.is_some() && self.span.is_some();
        if row_site
            && self.target.qualified_name.is_none()
            && self.target.file == self.file
            && self.target.byte_start.zip(self.target.byte_end) == self.span
        {
            self.target.file = None;
            self.target.byte_start = None;
            self.target.byte_end = None;
        } else if !row_site
            && self.target.file.is_none()
            && self.target.byte_start.is_none()
            && self.target.byte_end.is_none()
            && self.target.qualified_name.is_some()
            && self.target.qualified_name == self.qualified_name
        {
            self.target.qualified_name = None;
        }
        if let (Some(kind), Some(serde_json::Value::Object(details))) =
            (self.target_kind, self.details.as_mut())
            && details.get("target_kind").and_then(|value| value.as_str()) == Some(kind.as_str())
        {
            details.remove("target_kind");
        }
    }

    /// Remove a `match.raw_score` that is the same as `match.score` as serialized (4 decimals),
    /// so that the row gives its score one time.
    pub fn drop_repeated_scores(&mut self) {
        let serialized = |score: Option<f32>| score.map(round_score);
        if self.match_info.raw_score.is_some()
            && serialized(self.match_info.raw_score) == serialized(self.match_info.score)
        {
            self.match_info.raw_score = None;
        }
    }
}

/// How a row matched. On-point slice 6b (proposal 12, lean rows: "no row echo"; report section
/// 11, cut 6): the wire form is `score` (and `raw_score` when it differs, `fused_from` for a
/// fused match). `rank` is the list position (`page.offset` + index + 1), and `score_kind`
/// follows from the mode, so neither is sent; `source` is sent only when the rows of the list
/// differ in it (a `hybrid` search: see `tool_schema` for the source and score kind of each
/// mode).
#[derive(Debug, Clone)]
pub struct DiscoverMatch {
    /// EFFECTIVE retrieval source for this match, not the requested mode. For
    /// `by_content(kind=hybrid)` it is derived from `fused_from`: only a match
    /// fused from both legs reports `hybrid`; a single-leg match reports that
    /// leg (see `hybrid_match_provenance`). The requested mode is preserved in
    /// `summary.mode_metadata.requested_mode`.
    pub source: MatchSource,
    pub score: Option<f32>,
    pub raw_score: Option<f32>,
    /// Readable match-strength band (`strong` | `related` | `weak`) for `by_content(semantic)`
    /// and `similar_to` rows alongside the raw `score` (kNN fix 5.4). `None` for other modes.
    pub strength: Option<MatchStrength>,
    pub rank: usize,
    pub fused_from: Vec<MatchSource>,
    pub score_kind: ScoreKind,
    /// The rows of the list differ in `source`, so this row sends it (set by the last pass of
    /// the response, `finalize_response`).
    pub source_shown: bool,
}

impl Serialize for DiscoverMatch {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if self.source_shown {
            map.serialize_entry("source", &self.source)?;
        }
        if let Some(score) = self.score {
            map.serialize_entry("score", &round_score(score))?;
        }
        if let Some(raw_score) = self.raw_score {
            map.serialize_entry("raw_score", &round_score(raw_score))?;
        }
        if let Some(strength) = self.strength {
            map.serialize_entry("strength", &strength)?;
        }
        if !self.fused_from.is_empty() {
            map.serialize_entry("fused_from", &self.fused_from)?;
        }
        map.end()
    }
}

impl DiscoverMatch {
    /// A match that would send nothing but a unit score: no score at all (`score_kind: none`),
    /// a boolean match (always 1.0), or an exact name (relevance 1.0). A similarity of 1.0 is
    /// sent: it says the two items are the same.
    pub fn is_uninformative(&self) -> bool {
        let unit = |score: Option<f32>| score.is_none_or(|score| score == 1.0);
        self.fused_from.is_empty()
            && !self.source_shown
            && self.strength.is_none()
            && self.score_kind != ScoreKind::Similarity
            && unit(self.score)
            && unit(self.raw_score)
    }
}

/// Readable match-strength band attached to `by_content(semantic)` and `similar_to` rows
/// alongside the raw `score` (kNN fix 5.4).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchStrength {
    Strong,
    Related,
    Weak,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchSource {
    Exact,
    FuzzyName,
    Bm25,
    VectorItem,
    Attribute,
    Signature,
    Structural,
    Hybrid,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScoreKind {
    Relevance,
    Similarity,
    Boolean,
    None,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DiscoverSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_overview: Option<WorkspaceOverview>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clusters: Option<Vec<ClusterOverview>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structural_aggregate: Option<StructuralAggregate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode_metadata: Option<serde_json::Value>,
    /// A mode with per-row native facts (lookup, by_signature, list_contents): one coverage
    /// block for the page (`native_fact_reads::CoverageSummary`). The rows carry their own
    /// `semantic_facts` only with `include_coverage`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<serde_json::Value>,
}

impl DiscoverSummary {
    /// Whether every optional member of the summary is absent.
    pub fn is_empty(&self) -> bool {
        self.workspace_overview.is_none()
            && self.clusters.is_none()
            && self.structural_aggregate.is_none()
            && self.mode_metadata.is_none()
            && self.coverage.is_none()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceOverview {
    pub ranking: &'static str,
    pub target_kind_filter: Vec<CrateTargetKind>,
    /// Counts of matched crate targets by target kind (post target-kind and role filtering),
    /// summing to `totals.matched_crate_targets`.
    pub filtered_target_counts: BTreeMap<String, usize>,
    /// Headline counters, always present and always small (TM-03). They count the code that the
    /// role filter admits, with one row for each crate (a target and its `cfg(test)` copy are one
    /// crate); the `matched_*` counters count only the crates that match the target-kind filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totals: Option<serde_json::Value>,
    /// The graph's own per-kind node, item, binding, and visibility counts (the `workspace_stats`
    /// tool). They count every compilation with no role filter, so the copies of an item in a
    /// target and its `cfg(test)` copy count two times. Opt-in behind `detail: full`, since the
    /// block is bulky and a landing overview rarely needs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph_stats_all_compilations: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClusterOverview {
    pub cluster_id: usize,
    #[serde(rename = "qualified_name", skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub member_count: usize,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_score"
    )]
    pub max_similarity: Option<f32>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_score"
    )]
    pub avg_similarity: Option<f32>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_score"
    )]
    pub min_similarity: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub representative: Option<RoleNode>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StructuralAggregate {
    pub role: String,
    pub rows: serde_json::Value,
    /// List metadata for the paged `rows` payload, mirroring the candidate
    /// `list_meta` shape, when the rows and the candidates are different lists
    /// (`name_collisions`: one candidate for each location, one row for each
    /// finding; `dead_pub_report`: one candidate for each finding, one row for
    /// each crate). Absent when the rows are the only list (`crate_edges`,
    /// `crate_metrics`: the response `list_meta` pages them), and for the
    /// cluster mode's `semantic_overlaps` aggregate, whose `rows` carry their
    /// own offset/limit/summary fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_meta: Option<ListMeta>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    Ready,
    Missing,
    Empty,
    Partial,
    Stale,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexStatus {
    pub state: IndexState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eligible_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_against: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_action: Option<crate::response::SetupAction>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoverReadiness {
    /// The profile of `item_embeddings`: the request's `embedding_profile`, or the server
    /// default when the request names none (or the mode takes none).
    pub active_embedding_profile: String,
    /// The profile that a request with no `embedding_profile` uses, only when it is not
    /// `active_embedding_profile`. The server default is fixed (`local-cpu-small`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_embedding_profile: Option<String>,
    pub hypergraph: IndexStatus,
    pub bm25_chunks: IndexStatus,
    /// The item embeddings of `active_embedding_profile`.
    pub item_embeddings: IndexStatus,
    /// The item embeddings of every other profile that has rows in the snapshot's embedding
    /// cache, with the same fields (`count` of `eligible_count` items, and `state`). Pass that
    /// profile as `embedding_profile` to use it. Read only for a fresh snapshot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_item_embeddings: Vec<IndexStatus>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DiscoverTimings {
    pub total_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub syntax_audit_ms: Option<u64>,
}

/// The cap that stopped a scan. `request_field`: the request field that sets the cap (`None`: the
/// cap is fixed for the mode). `kept` of `matched`: the rows (pairs or edges) that the cap kept,
/// of the rows that would come back without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CostCap {
    pub name: &'static str,
    pub value: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_field: Option<&'static str>,
    pub kept: usize,
    pub matched: usize,
}

/// Build a runnable envelope-v2 `next_step` (`{tool: "discover", arguments: {workspace?, request}}`)
/// for a `LookupMiss` diagnostic (NOT `fix`, which is reserved for refusals and RPC errors).
pub fn lookup_miss_next_step(
    workspace: Option<&str>,
    suggested_request: serde_json::Value,
) -> serde_json::Value {
    let mut arguments = serde_json::Map::new();
    if let Some(workspace) = workspace.filter(|ws| !ws.is_empty()) {
        arguments.insert("workspace".to_owned(), serde_json::Value::from(workspace));
    }
    arguments.insert("request".to_owned(), suggested_request);
    serde_json::json!({
        "tool": "discover",
        "arguments": arguments,
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(remote = "Self", tag = "kind", rename_all = "snake_case")]
pub enum DiscoverDiagnostic {
    RequiresHypergraph {
        setup_action: crate::response::SetupAction,
        message: String,
    },
    RequiresChunkIndex {
        index: &'static str,
        state: IndexState,
        #[serde(skip_serializing_if = "Option::is_none")]
        embedding_profile: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        setup_action: crate::response::SetupAction,
        message: String,
    },
    RequiresItemEmbeddings {
        index: &'static str,
        state: IndexState,
        #[serde(skip_serializing_if = "Option::is_none")]
        embedding_profile: Option<String>,
        cached_count: usize,
        eligible_count: usize,
        setup_action: crate::response::SetupAction,
        message: String,
    },
    ReadFreshnessRefusal {
        session_freshness: ReadFreshness,
        setup_action: crate::response::SetupAction,
        message: String,
    },
    StaleSnapshot {
        workspace_root: String,
        snapshot_fingerprint: String,
        current_fingerprint: String,
        setup_action: crate::response::SetupAction,
        message: String,
    },
    PartialCoverage {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: String,
        #[serde(rename = "message")]
        reason: String,
    },
    CostEstimate {
        substrate: &'static str,
        seed_count: usize,
        candidate_pair_count: usize,
        scored_pair_cap: usize,
        would_truncate: bool,
        message: String,
    },
    CostWarning {
        reason: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        substrate: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seed_count: Option<usize>,
        candidate_pair_count: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        scored_pair_count: Option<usize>,
        scored_pair_cap: usize,
        /// The cap that stopped the scan, with its value and its counts.
        #[serde(skip_serializing_if = "Option::is_none")]
        cap: Option<CostCap>,
        /// What the caller can change in this request to get more of the result: only request
        /// fields of the mode, and no field that the request already narrows.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        actions: Vec<String>,
        message: String,
    },
    /// ADVISORY: how a source-scan role of `structural` reads the code. The time of the scan is
    /// `timings.syntax_audit_ms` and the finding count is `list_meta.total_match_count`; the note
    /// does not repeat them.
    CostNote {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: &'static str,
        role: &'static str,
        message: String,
    },
    Unsupported {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: String,
        message: String,
    },
    LookupMiss {
        reason: &'static str,
        next_step: serde_json::Value,
        message: String,
    },
    NoFilterMatches {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: &'static str,
        reason: &'static str,
        scope_population: usize,
        message: String,
    },
    /// PR-17 out-of-band enforcement: the workspace has files edited DIRECTLY on disk (outside the edit
    /// surface) since the system last observed them. ADVISORY — it does NOT flip discover's status (a
    /// healthy result stays `ok`); it flags that graph/index results may lag the on-disk source and
    /// carries the shared remediation. `changed_files` is a capped sample (≤ 20), with count/cap
    /// metadata so truncation is explicit.
    ExternalDirty {
        changed_files: Vec<String>,
        changed_files_total_count: usize,
        changed_files_cap: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        changed_files_page: Option<WirePage>,
        remediation: String,
    },
    /// ADVISORY: the role filter of a search-type request (`include_tests`, `include_examples`) and
    /// how many items of the request scope it removed, by role. Like `ExternalDirty`, it does not
    /// change the response status. `unknown_role_items` counts candidates whose role is unknown:
    /// they stay candidates, marked `unknown`. `removed_rows_by_role` counts rows with no item
    /// (keyword-only BM25 chunks, literal matches) that the filter removed; `bm25_window` tells how
    /// the adaptive BM25 window ended; `deprecated_parameter` names an old parameter that the
    /// request used.
    ///
    /// This diagnostic is the one place of the role-filter counts: the totals of an aggregate
    /// (`workspace_overview`, `structural_summary`) do not repeat them. For an aggregate, `unit`
    /// names what `excluded_by_role` and `unknown_role_items` count (items, reference sites, or
    /// findings), and `excluded_crates_by_role` counts the crate targets that the filter removed.
    RoleFilter {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: &'static str,
        include_tests: bool,
        include_examples: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: Option<&'static str>,
        excluded_by_role: rmc_graph_similarity::ExcludedByRole,
        #[serde(skip_serializing_if = "rmc_graph_similarity::ExcludedByRole::is_empty")]
        excluded_crates_by_role: rmc_graph_similarity::ExcludedByRole,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        excluded_crate_targets: Vec<String>,
        unknown_role_items: usize,
        #[serde(skip_serializing_if = "rmc_graph_similarity::ExcludedByRole::is_empty")]
        removed_rows_by_role: rmc_graph_similarity::ExcludedByRole,
        /// For a source scan (the syntax and call roles of `structural`): the source files that
        /// the filter did not read, by role. A file counts when no admitted compilation holds it.
        #[serde(skip_serializing_if = "rmc_graph_similarity::ExcludedByRole::is_empty")]
        skipped_files_by_role: rmc_graph_similarity::ExcludedByRole,
        #[serde(skip_serializing_if = "Option::is_none")]
        bm25_window: Option<rmc_graph_similarity::OverFetch>,
        #[serde(skip_serializing_if = "Option::is_none")]
        deprecated_parameter: Option<String>,
        message: String,
        /// The retrieved rows that the role filter removed, by role label (`production` too,
        /// for the tests-only selection), when the mode counts them (`by_content`). The
        /// one-line form ([`DiscoverDiagnostic::lean`]) reads them.
        #[serde(skip)]
        hidden_hits: Option<BTreeMap<&'static str, usize>>,
    },
    /// The one-line form of `role_filter` (on-point slice 1, proposal 7.1.6): how many rows the
    /// role filter hid, by role, and what `hidden` counts (`unit`): `hits` (rows of this
    /// answer), `items_of_the_scope` (left out of a scan before it ran, every item kind), or the
    /// unit of an aggregate. Sent as `kind: role_filter`.
    #[serde(rename = "role_filter")]
    RoleFilterLine {
        hidden: usize,
        #[serde(skip)]
        hidden_crates: usize,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        by_role: BTreeMap<&'static str, usize>,
        unit: &'static str,
        #[serde(skip_serializing_if = "is_zero")]
        unknown_role_rows: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        deprecated_parameter: Option<String>,
        message: String,
    },
    /// ADVISORY: a part of the source that the mode does not read, because the graph does not
    /// store it (`by_attribute`: the attributes of struct fields). It does not change the
    /// status: the rows of the mode are items, and the part is not an item.
    NotScanned {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: &'static str,
        what: &'static str,
        message: String,
    },
    /// The declarations of the scope that the answer reads are not proved complete
    /// (missing-derive-types F1): the build dropped a declaration it could not prove (with a
    /// Declarations gap), a file of the scope has no Declarations key, or the completeness read
    /// failed. It makes the status `incomplete`, except with `advisory` (a fuzzy hit: the rows
    /// are true, more matches can be missing). `state` is `incomplete` (gaps), `unavailable`
    /// (files with no key), or `unknown` (the read failed). `gaps` shows the first gaps;
    /// `gap_count` counts all of them. For a workspace aggregate, `incomplete_crates` names the
    /// counted crates that are not complete, and the counts are lower bounds.
    ///
    /// On-point slice 1 (proposal 7.1.3): by default the diagnostic is one line
    /// ([`DiscoverDiagnostic::lean`]): its scope, state, counts, and one short message. The gap
    /// sample, the file list, and the crate names come only with `include_coverage`.
    ///
    /// On-point slice 4 removed the derive stopgap of slice 1 (`derive_only`,
    /// `derive_gaps_not_counted`): the build records no Declarations gap for a derive that the
    /// audit proves to bind no module name (serde, thiserror, the modeled built-ins), and every
    /// gap it still records counts.
    DeclarationsIncomplete {
        /// The mode; empty (and not sent) in the one-line form, where `request_kind` names it.
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: &'static str,
        scope: String,
        state: &'static str,
        #[serde(skip_serializing_if = "is_zero")]
        gap_count: usize,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        gaps: Vec<DeclarationGapView>,
        /// The distinct files with no Declarations key. A file that has no key in several
        /// compilations (for example a lib and its `cfg(test)` copy) counts one time.
        #[serde(skip_serializing_if = "is_zero")]
        unavailable_files: usize,
        /// The (file, compilation) pairs with no Declarations key, only when this is not
        /// `unavailable_files`.
        #[serde(skip_serializing_if = "Option::is_none")]
        unavailable_file_compilations: Option<usize>,
        /// True when the read did not list every file, so `unavailable_files` counts only the
        /// listed files and is a lower bound.
        #[serde(skip_serializing_if = "is_false")]
        unavailable_files_lower_bound: bool,
        /// The first files of `unavailable_files` (one entry for each path), up to
        /// `UNAVAILABLE_FILE_CAP`; `unavailable_files` counts all of them.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        unavailable: Vec<UnavailableFileView>,
        #[serde(skip_serializing_if = "is_false")]
        truncated: bool,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        incomplete_crates: Vec<String>,
        #[serde(skip_serializing_if = "is_zero")]
        incomplete_crate_count: usize,
        /// For an exact miss: the state of the module bindings that could re-export the name,
        /// when they are not complete.
        #[serde(skip_serializing_if = "Option::is_none")]
        bindings: Option<&'static str>,
        #[serde(skip_serializing_if = "is_false")]
        advisory: bool,
        message: String,
        /// The message of the one-line form.
        #[serde(skip)]
        lean_message: String,
    },
    /// A `structural` audit role (`mut_static`, `missing_docs`, `missing_required_derive`) read
    /// regions that the build could not prove: graph uncertainties in the compilations that it
    /// read (`scope`). The rows are the findings that no uncertain region covers;
    /// `unproved_findings` counts the others. A miss is not a proof of absence. Like
    /// `partial_coverage`, it makes a miss `incomplete` and a list `partial`. `by_class` counts
    /// the uncertainties by `capability:reason` (for example `declarations:generated_macro`),
    /// `sample_files` names the first files with an uncertainty (workspace files before the
    /// stored macro-expansion files), and `actions` names the request fields that can narrow
    /// the read.
    AuditIncomplete {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: &'static str,
        role: &'static str,
        scope: String,
        uncertainty_count: usize,
        by_class: BTreeMap<String, usize>,
        #[serde(skip_serializing_if = "is_zero")]
        unproved_findings: usize,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        sample_files: Vec<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        actions: Vec<String>,
        message: String,
    },
    /// ADVISORY (output-7 step 17): the request named a target kind that its default role filter
    /// removes (for example `include_target_kinds: ["test"]` with no `include_tests`), so the
    /// response turned on that role for this request only. `enabled` names the parameters that
    /// it turned on, and `because` the request field that asked for the target kind.
    RoleFilterImplied {
        #[serde(skip_serializing_if = "str::is_empty")]
        mode: &'static str,
        because: &'static str,
        target_kinds: Vec<&'static str>,
        enabled: Vec<&'static str>,
        message: String,
    },
    /// ADVISORY: an exact name that several distinct declarations have (resolution does not pick
    /// one). Each row is one declaration.
    AmbiguousName {
        name: String,
        declarations: usize,
        message: String,
    },
    /// ADVISORY (on-point slice 1, proposal 7.4): a request value that the mode did not apply as
    /// it was sent, or a default filter it applied on the caller's behalf. `notice` is `clamped`
    /// (a number moved into its range: `requested` became `applied`), `not_applied` (a parameter
    /// ignored for this request), `never_matches` (a pattern that no crate of the read matches,
    /// so the part of the request that it drives does nothing), or `default_applied` (a mode
    /// narrowed the scope by default, such as `similar_to`'s anchor kind family). It does not
    /// change the status.
    RequestNotice {
        notice: &'static str,
        field: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        requested: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        applied: Option<serde_json::Value>,
        message: String,
    },
    /// ADVISORY (on-point slice 2, proposal 8.1): the answer was read from the last published
    /// snapshot, which is older than the workspace; a background rebuild runs. It names the changed
    /// files and the rebuild state. Like `request_notice`, it does not change the status; it is the
    /// same object in `observe` (`kind: stale_answer`).
    StaleAnswer(rmc_tools_common::stale_answer::StaleAnswer),
}

impl Serialize for DiscoverDiagnostic {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = DiscoverDiagnostic::serialize(self, serde_json::value::Serializer)
            .map_err(serde::ser::Error::custom)?;
        if let Some(object) = value.as_object_mut() {
            let is_refusal = matches!(
                self,
                DiscoverDiagnostic::RequiresHypergraph { .. }
                    | DiscoverDiagnostic::RequiresChunkIndex { .. }
                    | DiscoverDiagnostic::RequiresItemEmbeddings { .. }
                    | DiscoverDiagnostic::ReadFreshnessRefusal { .. }
                    | DiscoverDiagnostic::StaleSnapshot { .. }
            );
            if is_refusal {
                object
                    .entry("field".to_owned())
                    .or_insert_with(|| serde_json::Value::from("workspace"));
                if let Some(step @ serde_json::Value::Object(_)) = object.remove("setup_action") {
                    object.entry("fix".to_owned()).or_insert(step);
                }
            }
            if let Some(serde_json::Value::String(field)) = object.get_mut("field") {
                *field = rmc_tools_common::wire_shape::request_field_path("discover", field);
            }
            if let Some(serde_json::Value::String(unit)) = object.get_mut("unit")
                && unit.contains(' ')
            {
                *unit = unit.replace(' ', "_");
            }
        }
        value.serialize(serializer)
    }
}

impl DiscoverDiagnostic {
    /// The one-line form of a diagnostic (on-point slice 1, proposal 7.1.3). A
    /// `declarations_incomplete` keeps its scope, state, counts, flags, and one short message;
    /// its gap sample, file list, crate names, and mode go (`include_coverage: true` keeps
    /// them). Every other diagnostic stays as it is.
    pub fn lean(&mut self) {
        if let Some(line) = self.role_filter_line() {
            *self = line;
            return;
        }
        if let DiscoverDiagnostic::DeclarationsIncomplete {
            mode,
            gaps,
            unavailable_file_compilations,
            unavailable,
            truncated,
            incomplete_crates,
            message,
            lean_message,
            ..
        } = self
        {
            *mode = "";
            gaps.clear();
            *unavailable_file_compilations = None;
            unavailable.clear();
            *truncated = false;
            incomplete_crates.clear();
            if !lean_message.is_empty() {
                *message = std::mem::take(lean_message);
            }
        }
    }

    /// A one-line `role_filter` that says nothing: no row hidden, none of unknown role, and no
    /// deprecated parameter. The default response leaves it out.
    pub fn is_empty_role_filter_line(&self) -> bool {
        matches!(
            self,
            DiscoverDiagnostic::RoleFilterLine {
                hidden: 0,
                hidden_crates: 0,
                unknown_role_rows: 0,
                deprecated_parameter: None,
                ..
            }
        )
    }

    /// The one-line form of a `role_filter` (proposal 7.1.6): "N hits hidden by role", or
    /// `None` for another diagnostic. What `hidden` counts depends on the mode:
    /// - `lookup`, `list_contents`, and a mode that counts its removed rows (`by_content`):
    ///   the rows of this answer that the filter removed (`hits`);
    /// - a source scan (`structural`): the files that it did not read;
    /// - an aggregate with a `unit`: that unit;
    /// - `similar_to`, `cluster`: the items of the scope (every item kind) that the scan left
    ///   out before it ran, since the scan never sees them.
    fn role_filter_line(&self) -> Option<DiscoverDiagnostic> {
        let DiscoverDiagnostic::RoleFilter {
            mode,
            include_tests,
            include_examples,
            unit,
            excluded_by_role,
            excluded_crates_by_role,
            excluded_crate_targets,
            unknown_role_items,
            removed_rows_by_role,
            skipped_files_by_role,
            deprecated_parameter,
            hidden_hits,
            ..
        } = self
        else {
            return None;
        };
        if *mode == "by_content" && hidden_hits.is_none() {
            // No role map: the role filter was not applied, and the full note says so.
            return None;
        }
        let by_label = |counts: &rmc_graph_similarity::ExcludedByRole| {
            [
                ("test", counts.test),
                ("test_support", counts.test_support),
                ("example_bench", counts.example_bench),
            ]
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .collect::<BTreeMap<_, _>>()
        };
        let (by_role, unit, verb) = if let Some(hits) = hidden_hits {
            (
                hits.iter()
                    .filter(|(_, count)| **count > 0)
                    .map(|(role, count)| (*role, *count))
                    .collect(),
                "hits",
                "hidden by role",
            )
        } else if matches!(*mode, "lookup" | "list_contents") {
            let mut hits = by_label(excluded_by_role);
            for (role, count) in by_label(removed_rows_by_role) {
                *hits.entry(role).or_default() += count;
            }
            (hits, "hits", "hidden by role")
        } else if !skipped_files_by_role.is_empty() {
            (
                by_label(skipped_files_by_role),
                "source_files",
                "not read, by role",
            )
        } else if let Some(unit) = unit {
            (by_label(excluded_by_role), *unit, "left out by role")
        } else {
            (
                by_label(excluded_by_role),
                "items_of_the_scope",
                "(every item kind) left out of the scan by role",
            )
        };
        let hidden = by_role.values().sum::<usize>();
        let breakdown = by_role
            .iter()
            .map(|(role, count)| format!("{count} {role}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut flags = Vec::new();
        if !include_tests
            && (by_role.contains_key("test")
                || by_role.contains_key("test_support")
                || excluded_crates_by_role.test > 0
                || excluded_crates_by_role.test_support > 0)
        {
            flags.push("include_tests=true");
        }
        if !include_examples
            && (by_role.contains_key("example_bench") || excluded_crates_by_role.example_bench > 0)
        {
            flags.push("include_examples=true");
        }
        let unit_text = if hidden == 1 && unit == "hits" {
            "hit"
        } else {
            unit
        };
        // On-point slice 6b (report section 11, the cuts of restating text): `hidden`, `by_role`
        // and `unit` give the counts, so the message gives only what to do and what they do not
        // say. A line with nothing else to say keeps its count sentence.
        let mut parts = Vec::new();
        if !flags.is_empty() {
            parts.push(format!("pass {} to see them", flags.join(" and ")));
        }
        if by_role.contains_key("production") {
            parts.push("the tests-only selection hides production code".to_owned());
        }
        let hidden_crates = excluded_crates_by_role.total();
        if hidden_crates > 0 {
            parts.push(format_excluded_crate_targets(
                hidden_crates,
                excluded_crate_targets,
            ));
        }
        match *unknown_role_items {
            0 => {}
            1 => parts.push("1 row has no known role and is kept".to_owned()),
            rows => parts.push(format!("{rows} rows have no known role and are kept")),
        }
        if parts.is_empty() {
            parts.push(if hidden == 0 {
                format!("{mode}: no {unit} hidden by role")
            } else {
                format!("{mode}: {hidden} {unit_text} {verb} ({breakdown})")
            });
        }
        let message = parts.join("; ");
        Some(DiscoverDiagnostic::RoleFilterLine {
            hidden,
            hidden_crates,
            by_role,
            unit,
            unknown_role_rows: *unknown_role_items,
            deprecated_parameter: deprecated_parameter.clone(),
            message,
        })
    }
}

/// Maximum number of omitted crate target labels listed inline in a `role_filter` message.
pub const EXCLUDED_CRATE_TARGET_NAME_CAP: usize = 5;

/// Format a sorted, bounded inline list of omitted crate targets (e.g. `locomotion_analytic` or
/// `a, b, c, d, e, +2 more`), returning `None` when no names were supplied.
#[must_use]
pub fn format_excluded_crate_target_list(total: usize, names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let mut sorted: Vec<&str> = names.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let shown = sorted.len().min(EXCLUDED_CRATE_TARGET_NAME_CAP);
    let mut list = sorted[..shown].join(", ");
    let remaining = total.max(sorted.len()).saturating_sub(shown);
    if remaining > 0 {
        list.push_str(&format!(", +{remaining} more"));
    }
    Some(list)
}

fn format_excluded_crate_targets(total: usize, names: &[String]) -> String {
    let noun = if total == 1 {
        "crate target"
    } else {
        "crate targets"
    };
    match format_excluded_crate_target_list(total, names) {
        Some(list) => format!("{total} {noun} left out by role ({list})"),
        None => format!("{total} {noun} left out by role"),
    }
}

/// Compact per-crate-TARGET metric row for `structural_summary(crate_metrics)`
/// rows and candidate `details`. ID policy: omits the raw 32-byte `crate_id`
/// that the `CrateMetric` model type serializes (the compat
/// `crate_dependency_metric` tool renders ids as hex; discover simply drops
/// them). TM-03: `crate_name` alone is NOT a handle — one package's lib and
/// test targets share it — so every row also carries its `target_kind`.
/// `role` is the crate's code role when it is not `production`. The row gives the crate first:
/// `crate`, then the `metrics` block (the response writes keys in name order), then `role` and
/// `target_kind`.
#[derive(Debug, Serialize)]
pub struct CrateMetricRow<'a> {
    #[serde(rename = "qualified_name")]
    crate_name: &'a str,
    target_kind: CrateTargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    metrics: CrateMetricValues,
}

/// The dependency metrics of one `crate_metrics` row.
#[derive(Debug, Serialize)]
pub struct CrateMetricValues {
    efferent: u32,
    afferent: u32,
    #[serde(serialize_with = "serialize_ratio")]
    instability: f64,
    #[serde(serialize_with = "serialize_ratio")]
    abstractness: f64,
    item_count: u32,
}

impl CrateMetricRow<'_> {
    /// The row with the crate's code role (`None` for production code).
    pub fn with_role(mut self, role: Option<&'static str>) -> Self {
        self.role = role;
        self
    }
}

pub fn crate_metric_row(metric: &CrateMetric, target_kind: CrateTargetKind) -> CrateMetricRow<'_> {
    CrateMetricRow {
        crate_name: &metric.crate_name,
        target_kind,
        role: None,
        metrics: CrateMetricValues {
            efferent: metric.efferent,
            afferent: metric.afferent,
            instability: metric.instability,
            abstractness: metric.abstractness,
            item_count: metric.item_count,
        },
    }
}

pub fn crate_centrality(metric: &CrateMetric) -> u32 {
    metric.afferent + metric.efferent
}

#[cfg(test)]
#[path = "../tests/discover_model_tests.rs"]
mod tests;
