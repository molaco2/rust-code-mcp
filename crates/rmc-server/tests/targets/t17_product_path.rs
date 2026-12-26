//! T17 monorepo product-path matrix (RW-04).
//!
//! Entry point is the **public MCP boundary**: an in-process `rmcp` client
//! speaks the real JSON-RPC protocol to `rmc_server::SearchToolRouter` over a
//! duplex pipe, so every axis below runs through tool dispatch, parameter
//! deserialization, the runtime workspace lock, and the canonical response
//! envelope — the same path `rust-code-mcp` serves over stdio. The helper-layer
//! bars from PR-49 are reused as *assertions* only; they are never the entry
//! point.
//!
//! Axes (RW-04), three bounded rounds against this monorepo with the fixed
//! `openrouter-text-embedding-3-large` profile:
//! - **page** — ≥1000 list rows over ≥10 pages; page union equals the unpaged
//!   oracle
//! - **cluster** — pair-work at cap and one step past; truthful cap/refusal
//! - **codemap** — 32 resolved + 32 unresolved seeds at nonzero depth
//! - **lock** — a read request waits behind the held workspace exclusive lock
//!
//! Stays `#[ignore]`d: it needs the monorepo checkout, a stable artifact root,
//! and a native hypergraph build of the whole workspace, so it costs ~1 min in
//! release and several minutes in debug — not a default-suite test.
//!
//! Run (release; a debug run exceeds the bound on this monorepo):
//! ```text
//! nix develop --command timeout 1800 cargo test \
//!   --release -p rmc-server --test t17_product_path \
//!   t17_public_product_path_matrix -- --exact --ignored --test-threads=1 --nocapture
//! ```
//!
//! Overrides: `RMC_T17_WORKSPACE` (default: this monorepo),
//! `RMC_T17_ARTIFACT_ROOT` (default `/tmp/rmc-t17-product-path-artifacts`),
//! `RMC_T17_EVIDENCE` (write the run record as JSON to that path).
//!
//! Last executed 2026-08-20, run `8e41c7d2-20260820`: 3/3 rounds green in 58 s
//! (release). Evidence — snapshot fingerprint, per-step counts and times, and
//! the orphan scan — in `.docs/mcp-tool-matrix/runs/8e41c7d2-20260820/` and
//! `.plans/production-readiness/reports/T17-unprobed-surface.md`.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};

/// Fixed provider profile for the whole matrix (RW-04).
const PROFILE: &str = "openrouter-text-embedding-3-large";
/// Minimum list rows the monorepo page axis must cover.
const LIST_ROWS: usize = 1_000;
/// Pages the row budget is split over.
const LIST_PAGES: usize = 10;
/// Resolved seeds, and (separately) unresolved seeds, for the codemap axis.
const SEEDS: usize = 32;
/// Bounded rounds per RW-04.
const ROUNDS: usize = 3;
/// Scored-pair budget for the admitted cluster scan. Far below the monorepo's
/// candidate-pair population on purpose: the run must report itself capped.
const SCORED_PAIR_BUDGET: usize = 5_000;

fn workspace_root() -> PathBuf {
    match std::env::var_os("RMC_T17_WORKSPACE") {
        Some(path) => PathBuf::from(path),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("rmc-server manifest sits two levels below the workspace root")
            .to_path_buf(),
    }
}

fn artifact_root_path() -> PathBuf {
    match std::env::var_os("RMC_T17_ARTIFACT_ROOT") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from("/tmp/rmc-t17-product-path-artifacts"),
    }
}

/// One measured matrix step, recorded for the durable proof file.
struct Step {
    name: &'static str,
    ms: u128,
    facts: Value,
}

impl Step {
    fn to_json(&self) -> Value {
        json!({ "step": self.name, "ms": self.ms, "facts": self.facts.clone() })
    }

    /// Report as soon as the step lands, so a bounded run is observable while
    /// it is still running.
    fn report(self) -> Self {
        println!("T17-STEP {}", self.to_json());
        self
    }
}

/// The public product path under test: a real MCP client/server pair.
struct ProductServer {
    client: Arc<RunningService<RoleClient, ()>>,
    runtime: rmc_runtime::RuntimeState,
    workspace: String,
    artifacts: PathBuf,
    /// Crate the list axis pages over, chosen from the live snapshot.
    list_scope: String,
}

impl ProductServer {
    async fn start() -> Self {
        let artifacts = artifact_root_path();
        std::fs::create_dir_all(&artifacts).expect("create stable artifact root");
        let root = rmc_runtime::ArtifactRoot::open(&artifacts).expect("open artifact root");
        let runtime = rmc_runtime::RuntimeState::standalone_legacy_cargo(root)
            .expect("standalone runtime")
            .with_profile_registry(
                rmc_tools_test_support::on_point_fixture::on_point_profile_registry(),
            );
        let router = rmc_server::SearchToolRouter::with_runtime_state(runtime.clone());

        let (server_transport, client_transport) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let service = router
                .serve(server_transport)
                .await
                .expect("router serves the MCP handshake");
            let _ = service.waiting().await;
        });
        let client = ().serve(client_transport).await.expect("client completes the MCP handshake");

        let workspace = workspace_root();
        assert!(
            workspace.join("Cargo.toml").is_file(),
            "T17 needs a Cargo workspace at {}",
            workspace.display()
        );
        Self {
            client: Arc::new(client),
            runtime,
            workspace: workspace.display().to_string(),
            artifacts,
            list_scope: String::new(),
        }
    }

    async fn call(&self, tool: &'static str, arguments: Value) -> Value {
        let result = self.call_raw(&self.client, tool, arguments).await;
        assert_ne!(
            result.is_error,
            Some(true),
            "tool `{tool}` returned isError=true: {:?}",
            result.content
        );
        payload(&result).unwrap_or_else(|| panic!("tool `{tool}` returned no JSON payload"))
    }

    async fn call_raw(
        &self,
        client: &RunningService<RoleClient, ()>,
        tool: &'static str,
        arguments: Value,
    ) -> CallToolResult {
        let arguments = arguments
            .as_object()
            .expect("tool arguments must be a JSON object")
            .clone();
        client
            .call_tool(CallToolRequestParams::new(Cow::Borrowed(tool)).with_arguments(arguments))
            .await
            .unwrap_or_else(|error| panic!("tool `{tool}` transport error: {error}"))
    }

    /// List every item under `scope`, sliced by the shared list page.
    async fn list_contents(&self, scope: &str, limit: usize, offset: usize, kinds: Value) -> Value {
        // Modules are structural containers, governed by `include_modules`
        // rather than by `item_kinds`: keep them for the page axis, drop them
        // when the codemap axis asks for functions.
        let mut params = json!({
            "target": { "qualified_name": scope },
            "recursive": true,
            "include_modules": kinds.is_null(),
        });
        if !kinds.is_null() {
            params["item_kinds"] = kinds;
        }
        self.call(
            "discover",
            json!({
                "workspace": self.workspace,
                "request": { "mode": "list_contents", "params": params },
                "limit": limit,
                "offset": offset,
            }),
        )
        .await
    }

    /// Pick a crate whose recursive item list clears the row budget. The page
    /// axis needs a real monorepo list, not a hand-picked crate name that a
    /// later refactor could shrink below the budget, so the scope is read out
    /// of the live snapshot: probe crates in overview order and take the first
    /// that clears `LIST_ROWS`, else the largest seen.
    async fn select_list_scope(&self) -> (Step, String, usize) {
        let started = Instant::now();
        let overview = self
            .call(
                "discover",
                json!({
                    "workspace": self.workspace,
                    "request": {
                        "mode": "workspace_overview",
                        "params": { "profile": "all" },
                    },
                    "limit": 500,
                }),
            )
            .await;
        let crates: Vec<String> = overview["data"]["candidates"]
            .as_array()
            .expect("workspace overview candidates")
            .iter()
            .filter_map(|candidate| candidate["qualified_name"].as_str().map(str::to_string))
            .collect();
        assert!(!crates.is_empty(), "workspace overview listed no crates");

        let mut best = (String::new(), 0usize);
        let mut probed = 0usize;
        for name in &crates {
            let probe = self.list_contents(name, 1, 0, Value::Null).await;
            let total = usize_at(&probe, "/page/total");
            probed += 1;
            println!("T17-PROBE {name} rows={total} ({probed}/{})", crates.len());
            if total > best.1 {
                best = (name.clone(), total);
            }
            if best.1 >= LIST_ROWS {
                break;
            }
        }
        assert!(
            best.1 >= LIST_ROWS,
            "no crate offers ≥{LIST_ROWS} list rows; largest was `{}` with {}",
            best.0,
            best.1
        );
        let step = Step {
            name: "setup_list_scope",
            ms: started.elapsed().as_millis(),
            facts: json!({
                "crates_probed": probed,
                "scope": best.0.clone(),
                "scope_rows": best.1,
            }),
        };
        (step, best.0, best.1)
    }

    /// Round 0: publish a snapshot of the monorepo into the stable artifact
    /// root.
    async fn setup_snapshot(&self) -> Step {
        let started = Instant::now();
        let built = self
            .call(
                "workspace",
                json!({
                    "workspace": self.workspace,
                    "action": "prepare",
                    "force_rebuild": false,
                    "embed_items": false,
                    "embedding_profile": PROFILE,
                }),
            )
            .await;
        let node_count = built["node_count"].as_u64().expect("node_count");
        assert!(node_count > 0, "monorepo snapshot must have nodes: {built}");
        Step {
            name: "setup_hypergraph",
            ms: started.elapsed().as_millis(),
            facts: json!({
                "node_count": node_count,
                "binding_count": built["binding_count"],
                "usage_count": built["usage_count"],
                "reused": built["reused"],
                "fingerprint": built["fingerprint"],
            }),
        }
    }
}

fn payload(result: &CallToolResult) -> Option<Value> {
    let value = serde_json::to_value(result).ok()?;
    if let Some(structured) = value.get("structuredContent")
        && !structured.is_null()
    {
        return Some(structured.clone());
    }
    let text = value.pointer("/content/0/text")?.as_str()?;
    serde_json::from_str(text).ok()
}

fn usize_at(value: &Value, pointer: &str) -> usize {
    value
        .pointer(pointer)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("missing unsigned integer at `{pointer}` in {value}"))
        as usize
}

/// Stable per-row identity for the page axis: the candidate's qualified name,
/// its file/span site, and its target when the target is not only that site.
fn row_identity(row: &Value) -> String {
    format!(
        "{}|{}|{}|{}",
        row["qualified_name"].as_str().unwrap_or(""),
        row["file"].as_str().unwrap_or(""),
        // Envelope v2 (on-point slice 6a): the span is `byte_start`/`byte_end`.
        serde_json::to_string(&(&row["byte_start"], &row["byte_end"])).expect("candidate span"),
        serde_json::to_string(&row["target"]).expect("candidate target"),
    )
}

/// **page** — ≥`rows` monorepo list rows over `pages` pages through the MCP
/// list tool; the page union must equal the unpaged oracle exactly, with no
/// duplicate identity and truthful `total`/`returned` accounting.
async fn assert_page_union(server: &ProductServer, rows: usize, pages: usize) -> Step {
    assert_eq!(rows % pages, 0, "row budget must split evenly over pages");
    let page_size = rows / pages;
    let started = Instant::now();

    let oracle = server
        .list_contents(&server.list_scope, usize::MAX, 0, Value::Null)
        .await;
    let total = usize_at(&oracle, "/page/total");
    assert!(
        total >= rows,
        "monorepo list axis needs ≥{rows} rows, got {total}"
    );
    let oracle_ids: Vec<String> = oracle["data"]["candidates"]
        .as_array()
        .expect("oracle candidates")
        .iter()
        .map(row_identity)
        .collect();
    assert_eq!(
        oracle_ids.len(),
        total,
        "unpaged oracle must return every row"
    );

    let mut union: Vec<String> = Vec::with_capacity(rows);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for page_index in 0..pages {
        let offset = page_index * page_size;
        let page = server
            .list_contents(&server.list_scope, page_size, offset, Value::Null)
            .await;
        assert_eq!(
            usize_at(&page, "/page/total"),
            total,
            "page {page_index} total drifted"
        );
        // On-point slice 6c (changed on purpose): a page leaves out its default
        // `offset: 0`.
        let page_offset = page
            .pointer("/page/offset")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        assert_eq!(page_offset, offset, "{page}");
        // On-point slice 6c (changed on purpose): a page leaves out its default `limit:
        // 50`.
        let page_limit = page
            .pointer("/page/limit")
            .and_then(Value::as_u64)
            .unwrap_or(50) as usize;
        assert_eq!(page_limit, page_size, "{page}");
        assert_eq!(usize_at(&page, "/page/returned"), page_size);
        let candidates = page["data"]["candidates"]
            .as_array()
            .expect("page candidates");
        assert_eq!(candidates.len(), page_size);
        for row in candidates {
            let id = row_identity(row);
            assert!(
                seen.insert(id.clone()),
                "duplicate identity on page {page_index}: {id}"
            );
            union.push(id);
        }
    }
    assert_eq!(
        union,
        oracle_ids[..rows],
        "page union must equal the unpaged oracle prefix"
    );

    // Past the last page: empty slice, total unchanged.
    let tail = server
        .list_contents(&server.list_scope, page_size, total, Value::Null)
        .await;
    assert_eq!(usize_at(&tail, "/page/total"), total);
    assert_eq!(usize_at(&tail, "/page/returned"), 0);
    assert!(
        tail["data"]["candidates"]
            .as_array()
            .expect("tail candidates")
            .is_empty()
    );

    Step {
        name: "page",
        ms: started.elapsed().as_millis(),
        facts: json!({
            "tool": "discover.list_contents",
            "scope": server.list_scope.clone(),
            "total_match_count": total,
            "pages": pages,
            "page_size": page_size,
            "union_rows": union.len(),
            "unique_rows": seen.len(),
        }),
    }
}

/// **cluster** — the pair-work cap is truthful at the cap and one step past it,
/// the seed budget refuses one step past its own cap, and the admitted scan
/// reports its work honestly.
async fn assert_cluster_cap_and_refusal(server: &ProductServer) -> Step {
    let started = Instant::now();
    let cluster = |params: Value| {
        json!({
            "workspace": server.workspace,
            "request": { "mode": "cluster", "params": params },
        })
    };

    // Cost preflight: seed and candidate-pair population of this monorepo.
    let estimate = server
        .call(
            "discover",
            cluster(json!({
                "substrate": "items",
                "estimate_only": true,
                "embedding_profile": PROFILE,
            })),
        )
        .await;
    assert_eq!(estimate["data"]["work"]["scan"], "skipped");
    assert_eq!(estimate["data"]["work"]["reason"], "estimate_only");
    let seed_count = usize_at(&estimate, "/data/work/estimated_scan_items");
    let candidate_pairs = usize_at(&estimate, "/data/work/estimated_candidate_pairs");
    assert!(
        seed_count > 0,
        "cluster preflight found no seeds: {estimate}"
    );
    assert!(
        candidate_pairs > SCORED_PAIR_BUDGET,
        "monorepo must offer more candidate pairs ({candidate_pairs}) than the scored budget"
    );

    let cost_estimate = |response: &Value| -> Value {
        response["diagnostics"]
            .as_array()
            .expect("envelope diagnostics")
            .iter()
            .find(|diagnostic| diagnostic["kind"] == "cost_estimate")
            .expect("cost_estimate diagnostic")
            .clone()
    };

    // At the pair cap: the whole candidate population fits, so nothing truncates.
    let at_cap = server
        .call(
            "discover",
            cluster(json!({
                "substrate": "items",
                "estimate_only": true,
                "embedding_profile": PROFILE,
                "max_scored_pairs": candidate_pairs,
            })),
        )
        .await;
    let at_cap_diag = cost_estimate(&at_cap);
    assert_eq!(at_cap_diag["candidate_pair_count"], candidate_pairs);
    assert_eq!(at_cap_diag["scored_pair_cap"], candidate_pairs);
    assert_eq!(
        at_cap_diag["would_truncate"], false,
        "at the pair cap the scan must not report truncation: {at_cap_diag}"
    );

    // One step past: the same population no longer fits and says so.
    let past_cap = server
        .call(
            "discover",
            cluster(json!({
                "substrate": "items",
                "estimate_only": true,
                "embedding_profile": PROFILE,
                "max_scored_pairs": candidate_pairs - 1,
            })),
        )
        .await;
    let past_cap_diag = cost_estimate(&past_cap);
    assert_eq!(past_cap_diag["scored_pair_cap"], candidate_pairs - 1);
    assert_eq!(
        past_cap_diag["would_truncate"], true,
        "one pair past the cap must report truncation: {past_cap_diag}"
    );

    // Seed budget one step short: the scan is refused, not silently truncated.
    let refused = server
        .call(
            "discover",
            cluster(json!({
                "substrate": "items",
                "embedding_profile": PROFILE,
                "max_scan_items": seed_count - 1,
                "max_scored_pairs": SCORED_PAIR_BUDGET,
            })),
        )
        .await;
    assert_eq!(refused["data"]["work"]["scan"], "skipped");
    assert_eq!(refused["data"]["work"]["reason"], "max_scan_items");
    let warning = refused["diagnostics"]
        .as_array()
        .expect("envelope diagnostics")
        .iter()
        .find(|diagnostic| diagnostic["kind"] == "cost_warning")
        .expect("cost_warning diagnostic")
        .clone();
    assert_eq!(warning["reason"], "scan_skipped_max_scan_items");
    assert_eq!(usize_at(&warning, "/seed_count"), seed_count);
    assert!(
        refused["data"]["candidates"]
            .as_array()
            .expect("candidates")
            .is_empty(),
        "a refused scan must not emit candidates"
    );

    // Exactly at the seed budget: the preflight admits the scan. What happens
    // next depends on cached item embeddings for the fixed profile, and the
    // response says which honestly — a capped scored scan, or a readiness
    // refusal naming the missing embeddings. Both are recorded; neither is a
    // silent partial result.
    let admitted = server
        .call(
            "discover",
            cluster(json!({
                "substrate": "items",
                "embedding_profile": PROFILE,
                "max_scan_items": seed_count,
                "max_scored_pairs": SCORED_PAIR_BUDGET,
            })),
        )
        .await;
    assert_ne!(
        admitted["data"]["work"]["reason"], "max_scan_items",
        "the seed budget must admit a scan at exactly the seed count: {admitted}"
    );
    let scored = admitted["data"]["work"]["scored_pairs"].as_u64();
    let mut embedding_coverage = Value::Null;
    if let Some(scored_pairs) = scored {
        assert!(
            scored_pairs as usize <= SCORED_PAIR_BUDGET,
            "scored pairs {scored_pairs} exceeded the budget {SCORED_PAIR_BUDGET}"
        );
        assert_eq!(
            admitted["data"]["work"]["scan"], "capped",
            "a scan over {candidate_pairs} candidate pairs under a {SCORED_PAIR_BUDGET} budget must report itself capped"
        );
    } else {
        let embeddings = admitted["diagnostics"]
            .as_array()
            .expect("envelope diagnostics")
            .iter()
            .find(|diagnostic| diagnostic["kind"] == "requires_item_embeddings")
            .expect("a cluster that cannot score must name the missing item embeddings")
            .clone();
        assert_eq!(embeddings["embedding_profile"], PROFILE);
        let cached = usize_at(&embeddings, "/cached_count");
        let eligible = usize_at(&embeddings, "/eligible_count");
        assert!(
            cached < eligible,
            "a scored scan was possible: {embeddings}"
        );
        embedding_coverage = json!({ "cached_count": cached, "eligible_count": eligible });
    }

    Step {
        name: "cluster",
        ms: started.elapsed().as_millis(),
        facts: json!({
            "profile": PROFILE,
            "seed_count": seed_count,
            "candidate_pairs": candidate_pairs,
            "at_cap_would_truncate": at_cap_diag["would_truncate"],
            "past_cap_would_truncate": past_cap_diag["would_truncate"],
            "seed_budget_refusal": warning["reason"],
            "admitted_status": admitted["data"]["work"]["scan"].clone(),
            "admitted_scored_pairs": scored,
            "scored_scan_ran": scored.is_some(),
            "embedding_coverage": embedding_coverage,
        }),
    }
}

/// **codemap** — 32 resolved plus 32 unresolved seeds (plus duplicates) at
/// nonzero depth: seeds collapse and survive pruning, every unresolved name
/// gets exactly one diagnostic, and the expansion stays inside `max_nodes`.
async fn assert_codemap_32_resolved_32_unresolved(server: &ProductServer) -> Step {
    let started = Instant::now();
    let candidates = server
        .list_contents(
            &server.list_scope,
            SEEDS * 8,
            0,
            json!(["function", "method"]),
        )
        .await;
    let mut resolved: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for row in candidates["data"]["candidates"]
        .as_array()
        .expect("seed candidates")
    {
        let Some(name) = row["qualified_name"].as_str().map(str::to_string) else {
            continue;
        };
        if seen.insert(name.clone()) {
            resolved.push(name);
        }
        if resolved.len() == SEEDS {
            break;
        }
    }
    assert_eq!(
        resolved.len(),
        SEEDS,
        "need {SEEDS} distinct resolvable seeds"
    );

    let unresolved: Vec<String> = (0..SEEDS)
        .map(|index| format!("rmc_t17_absent_crate::missing_{index:02}"))
        .collect();
    let mut names = resolved.clone();
    names.extend(unresolved.iter().cloned());
    // Duplicate resolved seeds must not inflate seed_count.
    names.push(resolved[0].clone());
    names.push(resolved[0].clone());
    names.push(resolved[1].clone());

    let max_nodes = 200;
    let depth = 2;
    let codemap = server
        .call(
            "build_codemap",
            json!({
                "workspace": server.workspace,
                "seed_qualified_names": names,
                "embedding_profile": PROFILE,
                "embedding_policy": "no_rerank",
                "max_nodes": max_nodes,
                "depth": depth,
                "max_incoming_per_node": 4,
                "format": "json",
                "include_snippets": false,
            }),
        )
        .await;

    assert_eq!(
        usize_at(&codemap, "/stats/seed_count"),
        SEEDS,
        "duplicate resolved seeds must collapse"
    );
    let diagnostics: Vec<&str> = codemap["diagnostics"]
        .as_array()
        .expect("codemap diagnostics")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let unresolved_diagnostics: Vec<&&str> = diagnostics
        .iter()
        .filter(|line| line.starts_with("unresolved seed:"))
        .collect();
    assert_eq!(
        unresolved_diagnostics.len(),
        SEEDS,
        "one diagnostic per unique unresolved name, got {unresolved_diagnostics:?}"
    );
    for name in &unresolved {
        assert_eq!(
            diagnostics
                .iter()
                .filter(|line| line.starts_with(&format!("unresolved seed: {name}")))
                .count(),
            1,
            "unresolved seed `{name}` must be reported exactly once"
        );
    }

    let nodes = codemap["nodes"].as_array().expect("codemap nodes");
    let node_count = usize_at(&codemap, "/stats/node_count");
    let edge_count = usize_at(&codemap, "/stats/edge_count");
    assert_eq!(nodes.len(), node_count);
    assert!(
        node_count <= max_nodes,
        "codemap must stay inside max_nodes: {node_count} > {max_nodes}"
    );
    assert!(
        node_count > SEEDS,
        "depth={depth} must expand past the {SEEDS} seeds, got {node_count} (edges {edge_count})"
    );
    assert!(edge_count > 0, "nonzero depth must retain edges");
    let seed_nodes: BTreeSet<&str> = nodes
        .iter()
        .filter(|node| node["is_seed"] == true)
        .map(|node| {
            node["qualified_name"]
                .as_str()
                .expect("node qualified_name")
        })
        .collect();
    for name in &resolved {
        assert!(
            seed_nodes.contains(name.as_str()),
            "resolved seed `{name}` must survive pruning"
        );
    }

    Step {
        name: "codemap",
        ms: started.elapsed().as_millis(),
        facts: json!({
            "resolved_seeds": SEEDS,
            "unresolved_seeds": SEEDS,
            "duplicate_seeds": 3,
            "depth": depth,
            "max_nodes": max_nodes,
            "seed_count": usize_at(&codemap, "/stats/seed_count"),
            "node_count": node_count,
            "edge_count": edge_count,
            "unresolved_diagnostics": unresolved_diagnostics.len(),
        }),
    }
}

/// **lock** — a read request issued over MCP while the workspace exclusive lock
/// is held blocks inside the lock and completes only after the release. The
/// contention barrier is the runtime's own waiter count, so the proof needs no
/// timing sleep.
async fn assert_reader_waits_for_workspace_lock(server: &ProductServer) -> Step {
    let started = Instant::now();
    let locks = server.runtime.workspace_locks().clone();
    assert_eq!(
        locks.waiting_count(),
        0,
        "no acquirer may be pending before the barrier"
    );

    let guard = locks
        .lock_exclusive(Path::new(&server.workspace))
        .await
        .expect("admit the workspace");
    let client = Arc::clone(&server.client);
    let arguments = json!({
        "workspace": server.workspace,
        "request": {
            "mode": "lookup",
            "params": { "name": "rmc_server::SearchToolRouter" },
        },
        "limit": 1,
    })
    .as_object()
    .expect("lookup arguments")
    .clone();
    let reader_started = Instant::now();
    let reader = tokio::spawn(async move {
        client
            .call_tool(
                CallToolRequestParams::new(Cow::Borrowed("discover")).with_arguments(arguments),
            )
            .await
    });

    // Resolves once the reader is provably blocked on the workspace lock.
    locks.await_contention(1).await;
    assert!(
        !reader.is_finished(),
        "the read request completed while the workspace lock was held"
    );
    let blocked_ms = reader_started.elapsed().as_millis();
    drop(guard);

    let result = tokio::time::timeout(Duration::from_secs(120), reader)
        .await
        .expect("the read request must complete after the lock is released")
        .expect("reader task joins")
        .expect("reader tool call succeeds");
    let released_ms = reader_started.elapsed().as_millis();
    assert_ne!(result.is_error, Some(true), "reader returned isError=true");
    let response = payload(&result).expect("reader payload");
    // On-point slice 6c (changed on purpose): the read tools' envelope is `v: 2`,
    // with no `request_kind` echo.
    assert_eq!(response["v"], 2, "{response}");
    assert_eq!(
        locks.waiting_count(),
        0,
        "no acquirer may be left pending after the reader completed"
    );

    Step {
        name: "lock",
        ms: started.elapsed().as_millis(),
        facts: json!({
            "blocked_ms": blocked_ms,
            "completed_ms": released_ms,
            "reader_status": response["status"].clone(),
            "waiting_count_after": locks.waiting_count(),
        }),
    }
}

/// The RW-04 product-path matrix. Ignored: monorepo + stable artifact root.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual monorepo/provider-backed T17 proof"]
async fn t17_public_product_path_matrix() {
    let overall = Instant::now();
    let mut server = ProductServer::start().await;
    let setup = server.setup_snapshot().await.report();
    let (scope_step, scope, scope_rows) = server.select_list_scope().await;
    let scope_step = scope_step.report();
    server.list_scope = scope;

    let mut rounds: Vec<Value> = Vec::with_capacity(ROUNDS);
    for round in 1..=ROUNDS {
        let steps = vec![
            assert_page_union(&server, LIST_ROWS, LIST_PAGES)
                .await
                .report(),
            assert_cluster_cap_and_refusal(&server).await.report(),
            assert_codemap_32_resolved_32_unresolved(&server)
                .await
                .report(),
            assert_reader_waits_for_workspace_lock(&server)
                .await
                .report(),
        ];
        let record = json!({
            "round": round,
            "steps": steps.iter().map(Step::to_json).collect::<Vec<_>>(),
        });
        println!("T17-ROUND {record}");
        rounds.push(record);
    }

    // Final orphan scan: the runtime must own no warm edit session, no pending
    // edit, and no pending lock acquirer for this workspace after the matrix.
    let status = server
        .call(
            "workspace",
            json!({ "workspace": server.workspace, "action": "status" }),
        )
        .await;
    let freshness = status
        .pointer("/workspace_freshness")
        .cloned()
        .unwrap_or(Value::Null);
    assert!(
        freshness.get("has_warm_session").is_none(),
        "warm sessions are removed: {freshness}"
    );
    assert_eq!(
        freshness["has_pending_edits"], false,
        "matrix must leave no pending edit: {freshness}"
    );
    assert_eq!(
        server.runtime.workspace_locks().waiting_count(),
        0,
        "matrix must leave no pending lock acquirer"
    );

    let record = json!({
        "test": "t17_public_product_path_matrix",
        "workspace": server.workspace,
        "artifact_root": server.artifacts.display().to_string(),
        "profile": PROFILE,
        "list_scope": server.list_scope.clone(),
        "list_scope_rows": scope_rows,
        "rounds": rounds,
        "setup": [setup.to_json(), scope_step.to_json()],
        "orphan_scan": {
            "workspace_freshness": freshness,
            "pending_lock_acquirers": server.runtime.workspace_locks().waiting_count(),
        },
        "total_ms": overall.elapsed().as_millis(),
    });
    println!("T17-EVIDENCE {record}");
    if let Some(path) = std::env::var_os("RMC_T17_EVIDENCE") {
        std::fs::write(
            PathBuf::from(path),
            serde_json::to_string_pretty(&record).expect("serialize evidence"),
        )
        .expect("write evidence file");
    }
}
