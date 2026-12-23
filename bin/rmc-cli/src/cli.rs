//! Declarative `clap` v4 + `serde::Serialize` command tree for all 5 MCP tools
//! and 24 surfaces.

use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum, ValueHint};
use serde::Serialize;

/// Top-level CLI invocation parsed by `clap`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "rmc",
    version,
    about = "Human-first CLI client for rust-code-mcp",
    propagate_version = true
)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) global: GlobalOpts,
    #[command(subcommand)]
    pub(crate) command: Option<ToolCmd>,
}

/// Position-independent global options accepted before or after subcommands.
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct GlobalOpts {
    /// Workspace root directory.
    #[arg(short = 'w', long, global = true, env = "RMC_WORKSPACE", value_hint = ValueHint::DirPath)]
    pub(crate) workspace: Option<PathBuf>,
    /// Path to the `rust-code-mcp` executable.
    #[arg(long, global = true, env = "RMC_SERVER", value_hint = ValueHint::ExecutablePath)]
    pub(crate) server: Option<PathBuf>,
    /// Artifact storage directory passed to the server.
    #[arg(long, global = true, env = "RMC_ARTIFACT_ROOT", value_hint = ValueHint::DirPath)]
    pub(crate) artifact_root: Option<PathBuf>,
    /// Embedding profile name or alias (`voyage`, `local-cpu`, `local-gpu`).
    #[arg(
        long,
        global = true,
        env = "RMC_EMBEDDING_PROFILE",
        conflicts_with = "no_embedding_profile"
    )]
    pub(crate) embedding_profile: Option<String>,
    /// Omit embedding profile and let the server choose its default.
    #[arg(long, global = true, action = ArgAction::SetTrue)]
    pub(crate) no_embedding_profile: bool,
    /// Per-call timeout in seconds.
    #[arg(long, global = true, env = "RMC_TIMEOUT")]
    pub(crate) timeout: Option<u64>,
    /// Print canonical request JSON offline without spawning the server.
    #[arg(long, global = true, conflicts_with = "raw")]
    pub(crate) dry_run: bool,
    /// Print the full MCP `CallToolResult` JSON.
    #[arg(long, global = true, conflicts_with_all = ["dry_run", "plain"])]
    pub(crate) raw: bool,
    /// Print uncolored human-readable text even when piped.
    #[arg(long, global = true, conflicts_with = "raw")]
    pub(crate) plain: bool,
    /// Disable ANSI color escapes.
    #[arg(long, global = true)]
    pub(crate) no_color: bool,
    /// Hide timing footers (errors and warnings remain).
    #[arg(short = 'q', long, global = true)]
    pub(crate) quiet: bool,
    /// Print setting provenance and full diagnostics to stderr.
    #[arg(short = 'v', long, global = true)]
    pub(crate) verbose: bool,
    /// Save numbered redacted JSON records to a directory.
    #[arg(long, global = true, value_hint = ValueHint::DirPath)]
    pub(crate) save: Option<PathBuf>,
    /// Explicit session ID isolating `@ref` and `--next` state.
    #[arg(long, global = true, env = "RMC_SESSION", conflicts_with = "no_state")]
    pub(crate) session: Option<String>,
    /// Disable one-shot state lookup and persistence.
    #[arg(long, global = true, conflicts_with_all = ["session", "persist_queries"])]
    pub(crate) no_state: bool,
    /// Opt in to persisting one-shot `discover` query text for `--next`.
    #[arg(long, global = true)]
    pub(crate) persist_queries: bool,
    /// Allow invoking write-capable MCP tools (`act`, `recover_workspace`).
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) allow_mutations: bool,
}

/// Top-level subcommands mirroring the 5 MCP tools plus utility modes.
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum ToolCmd {
    /// Files, bounded reads, fast text/regex search, and index lifecycle.
    Workspace(WorkspaceArgs),
    /// Find symbols, search code (BM25/semantic/hybrid), cluster, and audit.
    Discover(DiscoverArgs),
    /// Inspect symbol neighborhoods, bodies, callers/callees, and trails.
    Observe(ObserveArgs),
    /// Build a guided code map from a prompt or symbol seeds.
    #[command(name = "build-codemap", visible_alias = "build_codemap")]
    BuildCodemap(BuildCodemapArgs),
    /// Inspect the live JSON Schema of an MCP tool.
    #[command(name = "tool-schema", visible_alias = "tool_schema")]
    ToolSchema(ToolSchemaArgs),
    /// Send an exact JSON payload to any MCP tool name.
    Raw(RawArgs),
    /// Start an interactive warm-server REPL session.
    Repl,
    /// Generate Zsh completion scripts or list offline `@ref` handles.
    Completion {
        #[command(subcommand)]
        kind: CompletionCmd,
    },
}

/// Shared exact JSON / file-stdin payload bypass flags.
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct JsonBypass {
    #[arg(
        long,
        conflicts_with = "input",
        value_name = "JSON",
        hide_short_help = true
    )]
    pub(crate) json: Option<String>,
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, hide_short_help = true)]
    pub(crate) input: Option<PathBuf>,
}

/// Shared `include_tests` / `include_examples` flags for `discover` modes.
#[derive(Debug, Clone, Default, Args, Serialize)]
pub(crate) struct TestExampleOpts {
    #[arg(long)]
    #[serde(rename = "include_tests")]
    pub(crate) tests: bool,
    #[arg(long)]
    #[serde(rename = "include_examples")]
    pub(crate) examples: bool,
}

/// Shared paged list flags (`-n`, `--offset`, `--cursor`) for `observe` lenses.
#[derive(Debug, Clone, Default, Args, Serialize)]
pub(crate) struct ObservePageOpts {
    #[arg(short = 'n', long)]
    pub(crate) limit: Option<u32>,
    #[arg(long)]
    pub(crate) offset: Option<u32>,
    #[arg(long, hide_short_help = true)]
    pub(crate) cursor: Option<String>,
}

/// Shared path/extension/paging filters for `workspace files` and `workspace
/// search`.
#[derive(Debug, Clone, Default, Args, Serialize)]
pub(crate) struct WorkspaceListOpts {
    #[arg(value_hint = ValueHint::AnyPath)]
    pub(crate) path: Option<String>,
    #[arg(long = "ext", value_delimiter = ',')]
    pub(crate) extensions: Vec<String>,
    #[arg(long)]
    pub(crate) path_contains: Option<String>,
    #[arg(short = 'n', long)]
    pub(crate) limit: Option<usize>,
    #[arg(long)]
    pub(crate) offset: Option<usize>,
}

/// Shared crate/module/test scope flags for `discover` modes.
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct ScopeOpts {
    #[arg(long = "crate")]
    pub(crate) crate_name: Option<String>,
    #[arg(long)]
    pub(crate) module: Option<String>,
    #[arg(long)]
    pub(crate) tests: bool,
    #[arg(long)]
    pub(crate) examples: bool,
}

/// Arguments for `workspace`.
#[derive(Debug, Clone, Args)]
pub(crate) struct WorkspaceArgs {
    #[command(flatten)]
    pub(crate) bypass: JsonBypass,
    #[command(subcommand)]
    pub(crate) action: Option<WorkspaceCmd>,
}

/// All 7 `workspace` actions (serializes directly to MCP wire JSON).
#[derive(Debug, Clone, Subcommand, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum WorkspaceCmd {
    /// List workspace files and directories (index-free).
    Files {
        #[command(flatten)]
        #[serde(flatten)]
        list: WorkspaceListOpts,
        #[arg(long, conflicts_with = "dirs")]
        #[serde(skip)]
        files: bool,
        #[arg(long, conflicts_with = "files")]
        #[serde(skip)]
        dirs: bool,
        #[arg(long = "depth", alias = "max-depth")]
        max_depth: Option<usize>,
        #[arg(long)]
        #[serde(skip)]
        full: bool,
    },
    /// Read a file, `path:start-end` span, or `@ref` (index-free).
    Read {
        #[arg(value_hint = ValueHint::FilePath)]
        #[serde(skip)]
        path: String,
        #[arg(long, conflicts_with = "bytes")]
        #[serde(skip)]
        lines: Option<String>,
        #[arg(long, conflicts_with = "lines")]
        #[serde(skip)]
        bytes: Option<String>,
        #[arg(long)]
        #[serde(skip)]
        no_line_numbers: bool,
        #[arg(long, hide_short_help = true)]
        max_bytes: Option<usize>,
        #[arg(long, hide_short_help = true)]
        utf8: Option<String>,
        #[arg(long)]
        #[serde(skip)]
        full: bool,
    },
    /// Literal or regex file search (index-free).
    Search {
        query: String,
        #[command(flatten)]
        #[serde(flatten)]
        list: WorkspaceListOpts,
        #[arg(long, conflicts_with = "literal")]
        #[serde(skip)]
        regex: bool,
        #[arg(long, conflicts_with = "regex")]
        #[serde(skip)]
        literal: bool,
        #[arg(short = 'i', long)]
        #[serde(skip)]
        ignore_case: bool,
        #[arg(long, hide_short_help = true)]
        preview_bytes: Option<usize>,
        #[arg(long, hide_short_help = true)]
        max_files: Option<usize>,
        #[arg(long, hide_short_help = true)]
        max_total_bytes: Option<u64>,
        #[arg(long, hide_short_help = true)]
        max_file_bytes: Option<u64>,
    },
    /// Resolve root-to-leaf `AGENTS.md` instructions (index-free).
    Instructions {
        #[arg(value_hint = ValueHint::AnyPath)]
        target_path: Option<String>,
    },
    /// Check workspace graph, BM25, and embedding readiness.
    Status {
        #[arg(long)]
        #[serde(skip)]
        full: bool,
    },
    /// Build or refresh hypergraph, BM25, and item embeddings.
    Prepare {
        #[arg(default_value = "all")]
        target: String,
        #[arg(long)]
        #[serde(rename = "force_rebuild")]
        force: bool,
        #[arg(long)]
        #[serde(rename = "embed_items")]
        embed: bool,
        #[arg(long, hide_short_help = true)]
        native_fact_scope: Option<String>,
    },
    /// Clear workspace indexes or caches (`all`, `workspace`, `search-cache`,
    /// `sync-tracking`).
    Reset {
        #[serde(skip)]
        scope: String,
    },
}

/// Shared envelope paging/freshness flags for `discover` (serialized directly).
#[derive(Debug, Clone, Default, Args, Serialize)]
pub(crate) struct DiscoverTopOpts {
    #[arg(short = 'n', long, global = true)]
    pub(crate) limit: Option<usize>,
    #[arg(long, global = true)]
    pub(crate) offset: Option<usize>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) cursor: Option<String>,
    #[arg(long, global = true)]
    pub(crate) summary: bool,
    #[arg(long, global = true, hide_short_help = true)]
    #[serde(rename = "include_coverage")]
    pub(crate) coverage: bool,
    #[arg(long, global = true, hide_short_help = true)]
    #[serde(rename = "allow_stale_snapshot")]
    pub(crate) allow_stale: bool,
}

/// Shared filters for `discover by-content` (serialized under
/// `params.filters`).
#[derive(Debug, Clone, Default, Args, Serialize)]
pub(crate) struct ContentFilters {
    #[arg(long)]
    pub(crate) path_contains: Option<String>,
    #[arg(long = "kinds", value_delimiter = ',')]
    pub(crate) item_kinds: Vec<String>,
    #[arg(long = "targets", value_delimiter = ',')]
    pub(crate) target_kinds: Vec<String>,
}

/// Arguments for `discover`.
#[derive(Debug, Clone, Args)]
pub(crate) struct DiscoverArgs {
    #[command(flatten)]
    pub(crate) bypass: JsonBypass,
    #[arg(long)]
    pub(crate) next: bool,
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub(crate) from_save: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) top: DiscoverTopOpts,
    #[command(subcommand)]
    pub(crate) mode: Option<DiscoverCmd>,
}

/// Search lane for `discover by-content`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SearchMode {
    Text,
    Semantic,
    Hybrid,
    Literal,
}

impl SearchMode {
    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Semantic => "semantic",
            Self::Hybrid => "hybrid",
            Self::Literal => "exact_literal",
        }
    }
}

/// All 10 `discover` modes (serializes directly into `{mode, params}`).
#[derive(Debug, Clone, Subcommand, Serialize)]
#[serde(tag = "mode", content = "params", rename_all = "snake_case")]
pub(crate) enum DiscoverCmd {
    /// Summarize workspace crates, dependency metrics, and readiness.
    #[command(name = "workspace-overview", visible_alias = "workspace_overview")]
    WorkspaceOverview {
        #[arg(long)]
        profile: Option<String>,
        #[arg(long = "targets", value_delimiter = ',')]
        #[serde(rename = "include_target_kinds")]
        target_kinds: Vec<String>,
        #[arg(long)]
        #[serde(skip)]
        full: bool,
        #[arg(long)]
        #[serde(rename = "include_metrics")]
        metrics: bool,
        #[arg(long)]
        #[serde(rename = "include_readiness")]
        readiness: bool,
        #[command(flatten)]
        #[serde(flatten)]
        inc: TestExampleOpts,
    },
    /// Find symbols by exact path or fuzzy bare name.
    Lookup {
        name: String,
        #[arg(long, conflicts_with = "exact")]
        #[serde(skip)]
        fuzzy: bool,
        #[arg(long, conflicts_with = "fuzzy")]
        #[serde(skip)]
        exact: bool,
        #[arg(long)]
        #[serde(skip)]
        kind: Option<String>,
        #[arg(long, hide_short_help = true)]
        #[serde(skip)]
        min_score: Option<String>,
        #[command(flatten)]
        #[serde(skip)]
        scope: ScopeOpts,
    },
    /// Search code by BM25 text, semantic KNN, hybrid RRF, or literal.
    #[command(name = "by-content", visible_alias = "by_content")]
    ByContent {
        query: String,
        #[arg(long, value_enum)]
        #[serde(skip)]
        mode: Option<SearchMode>,
        #[command(flatten)]
        filters: ContentFilters,
        #[command(flatten)]
        #[serde(skip)]
        scope: ScopeOpts,
    },
    /// Find semantically similar items to an anchor or `@ref`.
    #[command(name = "similar-to", visible_alias = "similar_to")]
    SimilarTo {
        #[serde(skip)]
        anchor: String,
        #[arg(long = "kind")]
        item_kind: Option<String>,
        #[arg(long)]
        #[serde(skip)]
        threshold: Option<String>,
        #[arg(long, hide_short_help = true)]
        max_results: Option<usize>,
        #[arg(long)]
        #[serde(rename = "estimate_only")]
        estimate: bool,
        #[arg(long, hide_short_help = true)]
        max_scan_items: Option<usize>,
        #[command(flatten)]
        #[serde(flatten)]
        inc: TestExampleOpts,
    },
    /// Cluster similar items or duplicate function pairs.
    Cluster {
        substrate: String,
        #[arg(long = "kind")]
        item_kind: Option<String>,
        #[arg(long)]
        #[serde(skip)]
        purpose: Option<String>,
        #[arg(long)]
        output_mode: Option<String>,
        #[arg(long)]
        #[serde(skip)]
        threshold: Option<String>,
        #[arg(long)]
        cross_crate_only: bool,
        #[arg(long)]
        #[serde(rename = "estimate_only")]
        estimate: bool,
        #[arg(long, hide_short_help = true)]
        max_scan_items: Option<usize>,
        #[arg(long, hide_short_help = true)]
        max_scored_pairs: Option<usize>,
        #[arg(long, hide_short_help = true)]
        max_emitted_edges: Option<usize>,
        #[arg(long, hide_short_help = true)]
        top_k_per_node: Option<usize>,
        #[arg(long, hide_short_help = true)]
        max_cluster_size: Option<usize>,
        #[arg(long, hide_short_help = true)]
        include_trivial_kinds: bool,
        #[arg(long, hide_short_help = true)]
        include_derived: bool,
        #[command(flatten)]
        #[serde(skip)]
        scope: ScopeOpts,
    },
    /// Find functions and methods by signature shape.
    #[command(name = "by-signature", visible_alias = "by_signature")]
    BySignature {
        #[arg(long)]
        #[serde(rename = "has_param_type")]
        takes: Option<String>,
        #[arg(long)]
        #[serde(rename = "returns_type_pattern")]
        returns: Option<String>,
        #[arg(long)]
        min_param_count: Option<usize>,
        #[arg(long = "async")]
        is_async: bool,
        #[arg(long)]
        self_kind: Option<String>,
        #[command(flatten)]
        #[serde(skip)]
        scope: ScopeOpts,
    },
    /// Find items matching an attribute or derive pattern.
    #[command(name = "by-attribute", visible_alias = "by_attribute")]
    ByAttribute {
        pattern: String,
        #[arg(long)]
        #[serde(rename = "include_doc_matches")]
        include_docs: bool,
        #[command(flatten)]
        #[serde(skip)]
        scope: ScopeOpts,
    },
    /// Run a structural code audit role.
    Structural {
        #[serde(skip)]
        role: String,
        #[arg(long = "kinds", value_delimiter = ',')]
        item_kinds: Vec<String>,
        #[arg(long = "derives", value_delimiter = ',')]
        required_derives: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        patterns: Vec<String>,
        #[arg(long = "consumer-targets", value_delimiter = ',')]
        #[serde(rename = "consumer_target_kinds")]
        consumer_targets: Vec<String>,
        #[arg(long = "targets", value_delimiter = ',')]
        target_kinds: Vec<String>,
        #[arg(long)]
        source_scope: Option<String>,
        #[arg(long)]
        #[serde(rename = "include_bounded")]
        bounded: bool,
        #[arg(long)]
        pub_only: bool,
        #[arg(long, hide_short_help = true)]
        max_cycle_length: Option<usize>,
        #[arg(long)]
        #[serde(rename = "estimate_only")]
        estimate: bool,
        #[arg(long, hide_short_help = true)]
        max_scan_items: Option<usize>,
        #[command(flatten)]
        #[serde(skip)]
        scope: ScopeOpts,
    },
    /// Aggregate crate metrics, edges, collisions, dead-pub, or dependency
    /// rules.
    #[command(name = "structural-summary", visible_alias = "structural_summary")]
    StructuralSummary {
        #[serde(skip)]
        role: String,
        #[arg(long, value_delimiter = ',')]
        #[serde(skip)]
        crates: Vec<String>,
        #[arg(long)]
        sort_by: Option<String>,
        #[arg(long)]
        source_scope: Option<String>,
        #[arg(long)]
        include_symbols: bool,
        #[arg(long, hide_short_help = true)]
        symbol_limit: Option<usize>,
        #[arg(long, hide_short_help = true)]
        symbol_offset: Option<usize>,
        #[arg(long, hide_short_help = true)]
        include_variants: bool,
        #[arg(long = "rule")]
        #[serde(skip)]
        rules: Vec<String>,
        #[command(flatten)]
        #[serde(skip)]
        scope: ScopeOpts,
    },
    /// List items or render a body-stripped AST outline for a
    /// file/module/crate.
    #[command(name = "list-contents", visible_alias = "list_contents")]
    ListContents {
        #[serde(skip)]
        target: Option<String>,
        #[arg(long)]
        #[serde(skip)]
        outline: bool,
        #[arg(long, hide_short_help = true)]
        max_bytes: Option<usize>,
        #[arg(long = "kinds", value_delimiter = ',')]
        item_kinds: Vec<String>,
        #[arg(long)]
        pub_only: bool,
        #[arg(long)]
        include_modules: bool,
        #[arg(long)]
        recursive: bool,
        #[arg(long = "depth")]
        max_depth: Option<usize>,
        #[command(flatten)]
        #[serde(flatten)]
        inc: TestExampleOpts,
    },
}

/// Detail preset for `observe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DetailLevel {
    Overview,
    Inspect,
    Debug,
}

/// Shared options for all 5 `observe` lenses.
#[derive(Debug, Clone, Default, Args, Serialize)]
pub(crate) struct ObserveShared {
    #[arg(long, global = true, value_enum)]
    pub(crate) detail: Option<DetailLevel>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) ids: Option<String>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) budget: Option<usize>,
    #[arg(long, global = true, hide_short_help = true)]
    #[serde(rename = "include_coverage")]
    pub(crate) coverage: bool,
    #[arg(long, global = true, hide_short_help = true)]
    #[serde(rename = "allow_stale_snapshot")]
    pub(crate) allow_stale: bool,
    #[arg(long, global = true)]
    #[serde(rename = "include_tests")]
    pub(crate) tests: bool,
    #[arg(long, global = true)]
    #[serde(rename = "include_examples")]
    pub(crate) examples: bool,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) include_siblings: bool,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) include_exports: bool,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) include_map_pane: bool,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) known_map_pane_key: Option<String>,
    #[arg(
        long = "targets",
        global = true,
        value_delimiter = ',',
        hide_short_help = true
    )]
    #[serde(rename = "include_target_kinds")]
    pub(crate) target_kinds: Vec<String>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) exports_limit: Option<usize>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) neighbor_limit: Option<usize>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) trail_limit: Option<usize>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) callsite_limit: Option<usize>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) body_line_limit: Option<u32>,
    #[arg(long, global = true, hide_short_help = true)]
    pub(crate) debug: bool,
}

/// Arguments for `observe`.
#[derive(Debug, Clone, Args)]
pub(crate) struct ObserveArgs {
    #[command(flatten)]
    pub(crate) bypass: JsonBypass,
    #[arg(long)]
    pub(crate) next: bool,
    #[command(flatten)]
    pub(crate) shared: ObserveShared,
    #[command(subcommand)]
    pub(crate) lens: Option<ObserveCmd>,
}

/// All 5 `observe` lenses (serializes directly into `{lens, params}`).
#[derive(Debug, Clone, Subcommand, Serialize)]
#[serde(tag = "lens", content = "params", rename_all = "snake_case")]
pub(crate) enum ObserveCmd {
    /// Inspect a symbol or module neighborhood.
    Goto {
        #[serde(skip)]
        target: String,
        #[arg(long, hide_short_help = true)]
        exports_kind: Option<String>,
        #[arg(long, hide_short_help = true)]
        exports_consumer: Option<String>,
    },
    /// Zoom `in` to children or `out` to the enclosing parent.
    Zoom {
        direction: String,
        #[serde(skip)]
        target: String,
    },
    /// Show the full or paged source body of an item.
    #[command(name = "show-body", visible_alias = "show_body")]
    ShowBody {
        #[serde(skip)]
        target: Option<String>,
        #[arg(long)]
        line_offset: Option<u32>,
        #[arg(long)]
        line_limit: Option<u32>,
        #[arg(long, hide_short_help = true)]
        cursor: Option<String>,
    },
    /// Inspect callers, callees, or multi-hop call trees (`--depth > 1`).
    #[command(name = "show-callers", visible_alias = "show_callers")]
    ShowCallers {
        #[serde(skip)]
        target: Option<String>,
        #[arg(long)]
        depth: Option<u32>,
        #[arg(long)]
        list: Option<String>,
        #[command(flatten)]
        #[serde(flatten)]
        page: ObservePageOpts,
        #[arg(long = "crate")]
        #[serde(skip)]
        caller_crate: Option<String>,
        #[arg(long = "caller-targets", value_delimiter = ',', hide_short_help = true)]
        #[serde(rename = "caller_target_kinds")]
        caller_targets: Vec<String>,
        #[arg(long = "callee-targets", value_delimiter = ',', hide_short_help = true)]
        #[serde(rename = "callee_target_kinds")]
        callee_targets: Vec<String>,
        #[arg(long)]
        #[serde(rename = "include_references")]
        include_refs: bool,
    },
    /// Chain navigation and hyperedge steps in one call.
    #[command(name = "follow-trail", visible_alias = "follow_trail")]
    FollowTrail {
        #[serde(skip)]
        target: Option<String>,
        #[arg(long = "step")]
        #[serde(skip)]
        steps: Vec<String>,
        #[command(flatten)]
        #[serde(flatten)]
        page: ObservePageOpts,
    },
}

/// Output format for `build-codemap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CodemapFormat {
    Json,
    Outline,
    Mermaid,
    All,
}

/// Embedding rerank policy for `build-codemap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EmbeddingPolicy {
    NoRerank,
    CachedOnly,
    ComputeMissing,
}

/// Arguments for `build-codemap`.
#[derive(Debug, Clone, Args, Serialize)]
pub(crate) struct BuildCodemapArgs {
    #[command(flatten)]
    #[serde(skip)]
    pub(crate) bypass: JsonBypass,
    #[serde(rename = "task_prompt")]
    pub(crate) prompt: Option<String>,
    #[arg(long = "seed")]
    #[serde(rename = "seed_qualified_names")]
    pub(crate) seeds: Vec<String>,
    #[arg(long, value_enum)]
    pub(crate) format: Option<CodemapFormat>,
    #[arg(long, conflicts_with = "mermaid")]
    #[serde(skip)]
    pub(crate) outline: bool,
    #[arg(long, conflicts_with = "outline")]
    #[serde(skip)]
    pub(crate) mermaid: bool,
    #[arg(long)]
    #[serde(rename = "include_snippets")]
    pub(crate) snippets: bool,
    #[arg(short = 'n', long)]
    pub(crate) max_nodes: Option<usize>,
    #[arg(long)]
    pub(crate) depth: Option<u8>,
    #[arg(long, hide_short_help = true)]
    #[serde(rename = "max_incoming_per_node")]
    pub(crate) max_incoming: Option<usize>,
    #[arg(long, value_enum, hide_short_help = true)]
    pub(crate) embedding_policy: Option<EmbeddingPolicy>,
    #[arg(long, hide_short_help = true)]
    pub(crate) allow_full_embed: bool,
    #[arg(long)]
    #[serde(rename = "include_tests")]
    pub(crate) tests: bool,
}

/// Arguments for `tool-schema`.
#[derive(Debug, Clone, Args)]
pub(crate) struct ToolSchemaArgs {
    #[arg(value_name = "TOOL")]
    pub(crate) tool: String,
}

/// Arguments for `raw <TOOL>`.
#[derive(Debug, Clone, Args)]
pub(crate) struct RawArgs {
    #[arg(value_name = "TOOL")]
    pub(crate) tool: String,
    #[command(flatten)]
    pub(crate) bypass: JsonBypass,
}

/// Subcommands under `completion`.
#[derive(Debug, Clone, Subcommand)]
pub(crate) enum CompletionCmd {
    /// Print native Zsh `_rmc` completion script.
    Zsh,
    /// Print active `@1`/`@last` handles offline for Zsh completion.
    Refs,
}

#[cfg(test)]
#[path = "../tests/cli-tests.rs"]
mod tests;
