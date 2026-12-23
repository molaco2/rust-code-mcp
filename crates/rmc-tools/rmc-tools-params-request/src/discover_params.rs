//! `discover` verb parameter structs.

use crate::params::{CrateTargetKind, ListPaginationParams, NavigationTargetParams};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiscoverParams {
    #[schemars(description = "Workspace root directory.")]
    #[serde(alias = "directory")]
    pub workspace: String,
    #[schemars(description = "Typed discover mode request.")]
    pub request: DiscoverRequest,
    #[schemars(
        description = "After a source edit, answer at once from the last published snapshot while the background rebuild runs, instead of waiting up to RMC_AUTO_BUILD_TIMEOUT_SECS (25 s) for it (default false). Every answer read from a snapshot older than the workspace carries a `stale_answer` diagnostic with the changed files and the rebuild state; semantic modes refuse a stale snapshot either way."
    )]
    #[serde(default)]
    pub allow_stale_snapshot: Option<bool>,
    #[schemars(
        description = "Coverage detail (default false): per-row `semantic_facts`, the whole `summary.coverage` block with full fingerprints, the gap samples, file lists and crate names of `declarations_incomplete`, the full `role_filter` counts, and the `work` report of a full scan. Without it each of these is one line or absent."
    )]
    #[serde(default)]
    pub include_coverage: Option<bool>,
    #[serde(flatten, default)]
    pub pagination: ListPaginationParams,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(
    tag = "mode",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiscoverRequest {
    WorkspaceOverview(WorkspaceOverviewParams),
    Lookup(LookupParams),
    ByContent(ByContentParams),
    SimilarTo(SimilarToParams),
    Cluster(ClusterParams),
    BySignature(BySignatureParams),
    ByAttribute(ByAttributeParams),
    Structural(StructuralParams),
    StructuralSummary(StructuralSummaryParams),
    ListContents(ListContentsParams),
}

#[derive(Debug, Default, Clone, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiscoverScope {
    #[schemars(description = "Optional crate name filter.")]
    #[serde(default)]
    pub crate_name: Option<String>,
    #[schemars(description = "Optional module path filter.")]
    #[serde(default)]
    pub module: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceOverviewParams {
    #[schemars(
        description = "Profile: landing (default: the lib targets, then the bin targets) or all (every target kind, by centrality). Lower case; any other value is refused. include_target_kinds overrides it."
    )]
    #[serde(default)]
    pub profile: Option<WorkspaceOverviewProfile>,
    #[schemars(
        description = "Crate target-kind filter (lib, bin, example, test, bench, build, unknown)."
    )]
    #[serde(default)]
    pub include_target_kinds: Option<Vec<CrateTargetKind>>,
    #[schemars(description = "Detail level: compact (default) or full.")]
    #[serde(default)]
    pub detail: Option<WorkspaceOverviewDetail>,
    #[schemars(description = "Attach per-crate dependency metrics (default false).")]
    #[serde(default)]
    pub include_metrics: Option<bool>,
    #[schemars(description = "Always attach index/embedding readiness block (default false).")]
    #[serde(default)]
    pub include_readiness: Option<bool>,
    #[schemars(
        description = "Optional embedding profile for readiness. Attaches readiness unless include_readiness is false."
    )]
    #[serde(default)]
    pub embedding_profile: Option<String>,
    #[schemars(description = "Include test targets/code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench targets/code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
}

/// The crate targets that a workspace overview lists when `include_target_kinds` is absent
/// (on-point slice 1, proposal 7.4.5, defect `01 I-2`): a closed set, so an unknown or
/// differently-cased value (`All`, `bogus`) is refused instead of read as `landing`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceOverviewProfile {
    /// The lib targets, then the bin targets (on-point slice 5b).
    #[default]
    Landing,
    /// Every target kind.
    All,
}

/// How much of the workspace overview to serialize (TM-03).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceOverviewDetail {
    #[default]
    Compact,
    Full,
}

#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LookupParams {
    #[schemars(
        description = "Exact qualified name or fuzzy symbol pattern. An exact method path may leave out the impl's generic arguments (`m::Builder::build` finds `m::Builder<P, T>::build`)."
    )]
    pub name: String,
    #[schemars(
        description = "Use fuzzy matching when true (default false = exact). Fuzzy names match across case styles (`SessionId` finds `session_id`, score 0.9); the workspace root is never a row."
    )]
    #[serde(default)]
    pub fuzzy: bool,
    #[schemars(description = "Optional crate/module scope.")]
    #[serde(default)]
    pub scope: Option<DiscoverScope>,
    #[schemars(
        description = "Optional kind filter: crate (finds the crate by its name), module (mod), item, or one item kind (function, method, assoc_function, struct, enum, enum_variant, union, trait, type_alias, foreign_type, const, static, assoc_const, assoc_type, macro_def). `method` has a `self` receiver and `assoc_function` has none; a miss of the other kind names the item's kind. Any other value is refused."
    )]
    #[serde(default)]
    pub kind: Option<String>,
    #[schemars(
        description = "Min fuzzy score in 0.0..=1.0 (default 0.6); a value outside is clamped, with a request_notice. Fuzzy lookups only: an exact lookup does not read it (a request_notice says so)."
    )]
    #[serde(default)]
    pub min_score: Option<f32>,
    #[schemars(description = "Include test code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ByContentParams {
    #[schemars(
        description = "Query string for text (BM25), semantic (graph KNN), hybrid (RRF), or exact_literal search."
    )]
    pub query: String,
    #[schemars(
        description = "Search backend and score: text (BM25 relevance; words are split at every non-alphanumeric character and lower-cased, so an identifier is one word: `TranscriptRecord` does not match `transcript record`, while `session_id` matches `session`; an item scores its best-matching chunk, so pages tile one list), semantic (cosine similarity, hits at or under 0 dropped), hybrid (reciprocal rank fusion k=10 of both legs; details give each leg's score and rank), or exact_literal (boolean case-sensitive match, path then byte order). Higher scores are better; rank is the 1-based list order. `page.total_is_lower_bound` says that the total counts only the matches that the read reached, and `page.has_more` that a next page exists."
    )]
    pub kind: ByContentKind,
    #[schemars(description = "Optional crate/module scope.")]
    #[serde(default)]
    pub scope: Option<DiscoverScope>,
    #[schemars(description = "Optional embedding profile for semantic/hybrid search.")]
    #[serde(default)]
    pub embedding_profile: Option<String>,
    #[schemars(description = "Optional post-retrieval path/kind/target filters.")]
    #[serde(default)]
    pub filters: ByContentFilters,
    #[schemars(description = "Include test code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ByContentFilters {
    #[schemars(description = "Required workspace-relative path substring.")]
    #[serde(default)]
    pub path_contains: Option<String>,
    #[schemars(
        description = "Item-kind allowlist (function, method, struct, enum, trait, const, static)."
    )]
    #[serde(default)]
    pub item_kinds: Vec<String>,
    #[schemars(description = "Cargo target-kind allowlist.")]
    #[serde(default)]
    pub target_kinds: Vec<CrateTargetKind>,
    #[schemars(description = "Deprecated alias for role filter; prefer include_tests.")]
    #[serde(default)]
    pub test: Option<bool>,
}

#[derive(Debug, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ByContentKind {
    Text,
    Semantic,
    Hybrid,
    ExactLiteral,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SimilarToParams {
    #[schemars(description = "Anchor item (qualified_name, file+span, or node_id).")]
    pub anchor: NavigationTargetParams,
    #[schemars(
        description = "Item-kind filter (default: anchor's family — callable or type; `any` disables it)."
    )]
    #[serde(default)]
    pub item_kind: Option<String>,
    #[schemars(description = "Min cosine similarity (default 0.0).")]
    #[serde(default)]
    pub threshold: Option<f32>,
    #[schemars(
        description = "Max neighbors before pagination (default read ranks 50, growing up to 500 for deep pages; setting this fixes the read cap)."
    )]
    #[serde(default)]
    pub max_results: Option<usize>,
    #[schemars(description = "Optional embedding profile.")]
    #[serde(default)]
    pub embedding_profile: Option<String>,
    #[schemars(
        description = "Preflight candidate count only (no scan). The anchor is resolved first: an unknown or empty anchor is refused."
    )]
    #[serde(default)]
    pub estimate_only: Option<bool>,
    #[schemars(
        description = "Refuse scan if cached candidates exceed this cap (after the anchor is resolved); the refusal carries a cost_warning with the actions that let it scan."
    )]
    #[serde(default)]
    pub max_scan_items: Option<usize>,
    #[schemars(description = "Include test code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClusterParams {
    #[schemars(description = "Cluster substrate: items or functions.")]
    pub substrate: ClusterSubstrate,
    #[schemars(
        description = "Optional item-kind filter (overrides substrate when set). It limits the edges too: only pairs of two seeds of this kind are scored, so an item that clusters with substrate items through another kind can stay alone; `summary.mode_metadata.best_below_threshold` gives the best pair under the threshold of a seed with no edge."
    )]
    #[serde(default)]
    pub item_kind: Option<String>,
    #[schemars(
        description = "Include trivial item kinds such as small getters/constructors (default false)."
    )]
    #[serde(default)]
    pub include_trivial_kinds: Option<bool>,
    #[schemars(
        description = "Optional crate scope to reduce the O(n^2) scan: scope.crate_name reads every compilation of that crate (with include_tests, its cfg(test) items too). scope.module is refused."
    )]
    #[serde(default)]
    pub scope: Option<DiscoverScope>,
    #[schemars(description = "Min cosine similarity.")]
    #[serde(default)]
    pub threshold: Option<f32>,
    #[schemars(description = "Drop (not split) every cluster with more members than this cap.")]
    #[serde(default)]
    pub max_cluster_size: Option<usize>,
    #[schemars(
        description = "Output mode: clusters (offset and limit count the member rows of one list, cluster by cluster; cluster_id is the cluster's place in the whole list, and summary.clusters gives each cluster with a row on the page and its member_count) or pairs (they count pairs; match.rank continues across pages)."
    )]
    #[serde(default)]
    pub output_mode: Option<ClusterOutputMode>,
    #[schemars(description = "Preset: duplicate_pairs or families.")]
    #[serde(default)]
    pub purpose: Option<ClusterPurpose>,
    #[schemars(description = "Max similarity edges per item (default 20, 0 disables).")]
    #[serde(default)]
    pub top_k_per_node: Option<usize>,
    #[schemars(description = "Keep cross-crate edges only (default false).")]
    #[serde(default)]
    pub cross_crate_only: Option<bool>,
    #[schemars(description = "Optional embedding profile.")]
    #[serde(default)]
    pub embedding_profile: Option<String>,
    #[schemars(description = "Preflight cost estimate only (no scan).")]
    #[serde(default)]
    pub estimate_only: Option<bool>,
    #[schemars(description = "Skip scan and warn if seed count exceeds this cap.")]
    #[serde(default)]
    pub max_scan_items: Option<usize>,
    #[schemars(description = "Max candidate pairs scored (default 20,000,000).")]
    #[serde(default)]
    pub max_scored_pairs: Option<usize>,
    #[schemars(description = "Max retained edges (default 50,000).")]
    #[serde(default)]
    pub max_emitted_edges: Option<usize>,
    #[schemars(description = "Include test code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
    #[schemars(description = "Include built-in #[derive(...)] members (default false).")]
    #[serde(default)]
    pub include_derived: Option<bool>,
}

#[derive(Debug, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterSubstrate {
    Items,
    Functions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterOutputMode {
    Clusters,
    Pairs,
}

impl ClusterOutputMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clusters => "clusters",
            Self::Pairs => "pairs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterPurpose {
    DuplicatePairs,
    Families,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BySignatureSelfKind {
    None,
    Owned,
    Ref,
    RefMut,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BySignatureParams {
    #[schemars(description = "Required scope (`scope.crate_name` required).")]
    pub scope: DiscoverScope,
    #[schemars(description = "Min function parameter count.")]
    #[serde(default)]
    pub min_param_count: Option<usize>,
    #[schemars(description = "Required parameter type substring.")]
    #[serde(default)]
    pub has_param_type: Option<String>,
    #[schemars(
        description = "Required return type substring, case-sensitive (`Result` also matches `fmt::Result` and a derived `fmt`)."
    )]
    #[serde(default)]
    pub returns_type_pattern: Option<String>,
    #[schemars(description = "Filter async functions.")]
    #[serde(default)]
    pub is_async: Option<bool>,
    #[schemars(description = "Receiver filter: none, owned, ref, or ref_mut.")]
    #[serde(default)]
    pub self_kind: Option<BySignatureSelfKind>,
    #[schemars(description = "Include test code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ByAttributeParams {
    #[schemars(
        description = "Matched on real attributes and `#[derive(...)]` traits of items and enum variants (excludes modules): an attribute matches by its path (`derive`, `must_use`, `tokio::test`), a `#[derive(...)]` trait (`Resource`, `bevy::prelude::Resource`, `derive(Resource)`), or its start (`#[cfg(test)]`, `allow(dead_code)`). Doc comments (`///`, `/** */`) are excluded by default; set `include_doc_matches: true` to include case-insensitive doc-comment matches for non-`#[...]` patterns."
    )]
    pub pattern: String,
    #[schemars(description = "Required scope (`scope.crate_name` required).")]
    pub scope: DiscoverScope,
    #[schemars(
        description = "Also match doc comments (`///`, `/** */`) for non-`#[...]` patterns (default false: real attributes and `#[derive(...)]` traits only)."
    )]
    #[serde(default)]
    pub include_doc_matches: Option<bool>,
    #[schemars(description = "Include test code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StructuralParams {
    #[schemars(
        description = "Structural audit role. Rules: dead_pub = `pub` items of scope.crate_name that no consumer of another crate reaches: an item is live when a consumer imports or uses it, or when a live item's signature (parameter, return, generic-bound types; not its body) or declaration (alias target, field, variant, const type) names it, or it holds a live method; `summary.mode_metadata.consumer_filter` says which code counts. missing_docs = `pub` items, and `pub` members of inherent impls, with no doc comment, of the kinds in `kinds_checked`; `withheld_findings` counts the ones an uncertain region covers. missing_required_derive = `pub` structs, enums and unions without a required derive or a hand-written impl of the trait (a marker impl with no member is not seen). mut_static = `static mut` and statics of interior-mutable types. recursion = call cycles up to max_cycle_length. pub_use_pub_type = `pub type` aliases next to a `pub use` of the same name. Syntax scans (unsafe, unbounded_channel, function_body_pattern) read the source of the scope's files, macro arguments included; unbounded_channel reads a callee path through the file's `use` imports; unsafe's has_safety_comment is a SAFETY comment on the line or in the comment block directly above it."
    )]
    pub role: StructuralRole,
    #[schemars(
        description = "Scope (dead_pub requires crate_name, or use structural_summary dead_pub_report). Optional for other roles except pub_use_pub_type (also requires crate_name)."
    )]
    #[serde(default)]
    pub scope: Option<DiscoverScope>,
    #[schemars(
        description = "Optional item-kind filter (missing_docs default: function, method, assoc_function, struct, enum, union, trait, type_alias, const, static)."
    )]
    #[serde(default)]
    pub item_kinds: Option<Vec<String>>,
    #[schemars(
        description = "Required derives for missing_required_derive (default [Debug]); a hand-written impl of the trait counts as the derive."
    )]
    #[serde(default)]
    pub required_derives: Option<Vec<String>>,
    #[schemars(
        description = "Include test code (default false). dead_pub: it keeps the findings that sit in test code; it does not choose the consumers. Consumers are set by consumer_target_kinds only (default: every target kind, test targets included)."
    )]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(
        description = "Deprecated alias for include_tests (skip_tests=false => include_tests=true), with the same meaning: for dead_pub it keeps or drops findings in test code and never changes the consumers."
    )]
    #[serde(default)]
    pub skip_tests: Option<bool>,
    #[schemars(
        description = "Patterns for function_body_pattern only (default all). Scans persisted source with the shared parser facade."
    )]
    #[serde(default)]
    pub patterns: Option<Vec<FunctionBodyPattern>>,
    #[schemars(description = "Include example/bench targets (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
    #[schemars(
        description = "Syntax-scan roles: return source-file count only (the files of scope.crate_name that the role filter reads, or every workspace file)."
    )]
    #[serde(default)]
    pub estimate_only: Option<bool>,
    #[schemars(
        description = "Syntax-scan roles: refuse if that source-file count exceeds cap; the refusal's cost_warning says how to scan."
    )]
    #[serde(default)]
    pub max_scan_items: Option<usize>,
    #[schemars(
        description = "dead_pub only: consumer Cargo target-kind allowlist, the only option that chooses which code counts as a use (default: every target kind, tests included)."
    )]
    #[serde(default)]
    pub consumer_target_kinds: Option<Vec<CrateTargetKind>>,
    #[schemars(description = "unsafe/dead_pub only: owning Cargo target-kind allowlist.")]
    #[serde(default)]
    pub target_kinds: Option<Vec<CrateTargetKind>>,
    #[schemars(
        description = "unsafe/dead_pub only: workspace (default) or local (drops vendor/)."
    )]
    #[serde(default)]
    pub source_scope: Option<crate::params::AuditSourceScope>,
    #[schemars(
        description = "unbounded_channel only: also return bounded channels (default false): tokio mpsc, oneshot, broadcast and watch, std sync_channel, crossbeam and flume bounded."
    )]
    #[serde(default)]
    pub include_bounded: Option<bool>,
    #[schemars(description = "missing_required_derive only: audit pub types only (default true).")]
    #[serde(default)]
    pub pub_only: Option<bool>,
    #[schemars(description = "recursion only: max cycle length (default 5, range 1..=12).")]
    #[serde(default)]
    pub max_cycle_length: Option<usize>,
}

impl StructuralParams {
    /// Whether the request reads test code: `include_tests`, or the deprecated `skip_tests`
    /// (negated) when `include_tests` is absent. Default false, as in every discover mode.
    pub fn include_tests(&self) -> bool {
        self.include_tests
            .unwrap_or_else(|| !self.skip_tests.unwrap_or(true))
    }

    /// The note for the deprecated `skip_tests`, when the request used it.
    pub fn deprecated_skip_tests(&self) -> Option<String> {
        let skip_tests = self.skip_tests?;
        let reading = if self.include_tests.is_some() {
            "ignored, because include_tests is set".to_string()
        } else {
            format!("read as include_tests={}", !skip_tests)
        };
        Some(format!(
            "skip_tests is deprecated; use include_tests (skip_tests={skip_tests} is {reading})"
        ))
    }
}

#[derive(Debug, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StructuralRole {
    DeadPub,
    MutStatic,
    MissingDocs,
    MissingRequiredDerive,
    Recursion,
    PubUsePubType,
    Unsafe,
    UnboundedChannel,
    FunctionBodyPattern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FunctionBodyPattern {
    Unwrap,
    Expect,
    PanicMacros,
    UnwrapUnchecked,
    Transmute,
    AwaitInGuardScope,
    SelfRecursion,
    UnboundedLoop,
}

impl FunctionBodyPattern {
    pub const ALL: [Self; 8] = [
        Self::Unwrap,
        Self::Expect,
        Self::PanicMacros,
        Self::UnwrapUnchecked,
        Self::Transmute,
        Self::AwaitInGuardScope,
        Self::SelfRecursion,
        Self::UnboundedLoop,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Unwrap => "unwrap",
            Self::Expect => "expect",
            Self::PanicMacros => "panic_macros",
            Self::UnwrapUnchecked => "unwrap_unchecked",
            Self::Transmute => "transmute",
            Self::AwaitInGuardScope => "await_in_guard_scope",
            Self::SelfRecursion => "self_recursion",
            Self::UnboundedLoop => "unbounded_loop",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrateMetricSortBy {
    Centrality,
    Afferent,
    Efferent,
    Instability,
    ItemCount,
    Name,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StructuralSummaryParams {
    #[schemars(
        description = "Workspace aggregate role. Rules: crate_edges = one row per consumer and producer crate (default limit 20; a target and its cfg(test) copy are one crate) over the reference sites the role filter admits; an import through a re-export counts for the crate that defines the item, and imports count `use` bindings by namespace (one `use` of a type and its value counts twice). crate_metrics = afferent and efferent: the distinct consumer and producer targets of those edges (a lib, a bin and a test target are three; a cfg(test) copy is its target); centrality = afferent + efferent; instability = efferent / (afferent + efferent); abstractness = (traits + pub type aliases) / items. name_collisions = type names that two crates declare (default limit 12 findings), and module_shadow = a module named like a workspace crate (it hides the crate only where that crate is a dependency). dead_pub_report = dead_pub for every crate, with every target kind as a consumer (default limit 10 candidates; pass summary=true for per-crate counts only or limit for more). forbidden_dependencies = direct edges only."
    )]
    pub role: StructuralAggregateRole,
    #[schemars(description = "Optional crate/module scope.")]
    #[serde(default)]
    pub scope: Option<DiscoverScope>,
    #[schemars(
        description = "crate_edges only: filter to incident edges (`consumer ∈ S || producer ∈ S` for `S = crate_names`); mutually exclusive with `scope.crate_name` and `scope.module`."
    )]
    #[serde(default)]
    pub crate_names: Option<Vec<String>>,
    #[schemars(description = "crate_metrics only: sort order (default centrality).")]
    #[serde(default)]
    pub sort_by: Option<CrateMetricSortBy>,
    #[schemars(
        description = "name_collisions only: overlap scope (`all`, `local`, or `local_no_vendor`)."
    )]
    #[serde(default)]
    pub source_scope: Option<String>,
    #[schemars(description = "Include nested symbol/member lists (default false).")]
    #[serde(default)]
    pub include_symbols: Option<bool>,
    #[schemars(
        description = "crate_edges with include_symbols: max symbols per edge (default 20, 0 = all)."
    )]
    #[serde(default)]
    pub symbol_limit: Option<usize>,
    #[schemars(description = "crate_edges with include_symbols: symbol offset (default 0).")]
    #[serde(default)]
    pub symbol_offset: Option<usize>,
    #[schemars(
        description = "crate_edges with include_symbols: list enum variants as symbols (default false; a variant is reached through its enum, and the row's variants_left_out counts them)."
    )]
    #[serde(default)]
    pub include_variants: Option<bool>,
    #[schemars(description = "Include test targets/code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench targets/code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
    #[schemars(
        description = "forbidden_dependencies only: consumer/producer glob rules over crate names (not package names). `except` is matched against the consumer crate only. A consumer, producer, or except glob that no workspace crate matches gets a request_notice (never_matches)."
    )]
    #[serde(default)]
    pub rules: Option<Vec<rmc_graph_query::model::ForbiddenDependencyRule>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StructuralAggregateRole {
    CrateMetrics,
    CrateEdges,
    NameCollisions,
    DeadPubReport,
    ForbiddenDependencies,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ListContentsFormat {
    #[default]
    Rows,
    Outline,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListContentsParams {
    #[schemars(description = "Crate/module/item target to list.")]
    #[serde(default)]
    pub target: Option<NavigationTargetParams>,
    #[schemars(description = "Legacy alias for target.")]
    #[serde(default)]
    pub scope: Option<NavigationTargetParams>,
    #[schemars(
        description = "Output format (`rows` default, or `outline` body-stripped Rust AST skeleton)."
    )]
    #[serde(default)]
    pub format: Option<ListContentsFormat>,
    #[schemars(description = "outline only: max rendered outline bytes (default 32768).")]
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[schemars(description = "Optional item-kind / `module` allowlist.")]
    #[serde(default)]
    pub item_kinds: Option<Vec<String>>,
    #[schemars(
        description = "List `pub` items and `pub` modules only; summary.mode_metadata.visibility_filter counts the rows it removed."
    )]
    #[serde(default)]
    pub pub_only: Option<bool>,
    #[schemars(description = "Include module rows.")]
    #[serde(default)]
    pub include_modules: Option<bool>,
    #[serde(default)]
    pub recursive: Option<bool>,
    #[schemars(
        description = "Optional recursion depth cap when recursive=true (>=1; omit for full tree)."
    )]
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[schemars(description = "Include test code (default false).")]
    #[serde(default)]
    pub include_tests: Option<bool>,
    #[schemars(description = "Include example/bench code (default false).")]
    #[serde(default)]
    pub include_examples: Option<bool>,
}

#[cfg(test)]
#[path = "../tests/discover_params_tests.rs"]
mod tests;
