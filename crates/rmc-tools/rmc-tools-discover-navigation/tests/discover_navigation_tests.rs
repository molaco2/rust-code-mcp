// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::discover::*;

fn list_page(limit: usize, summary: bool) -> ListPage {
    ListPage {
        offset: 0,
        limit,
        summary,
    }
}

fn row_names(response: &DiscoverResponse) -> Vec<&str> {
    response
        .candidates
        .iter()
        .filter_map(|candidate| candidate.qualified_name.as_deref())
        .collect()
}

fn with_fresh_readiness(
    workspace: &std::path::Path,
    f: impl FnOnce(&std::path::Path, &rmc_runtime::readiness::Readiness<'_>),
) {
    let backend = resolve_embedding_backend_for_mcp(None, workspace).unwrap();
    let paths = ProjectPaths::from_directory(workspace, &backend);
    let guard = test_guard(workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    assert!(readiness.is_fresh());
    f(workspace, &readiness);
}

fn with_cluster_readiness(
    f: impl FnOnce(&std::path::Path, &rmc_runtime::readiness::Readiness<'_>),
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_cluster_snapshot(&workspace);
    with_fresh_readiness(&workspace, f);
}

#[test]
fn fuzzy_lookup_dedupes_duplicate_qualified_names() {
    let a = test_function_node();
    let mut b = test_function_node();
    b.id = synthetic_node_id(99);
    b.span = Some((10, 20));
    let other = test_crate_node(1, "other_crate");
    let mut rows = vec![
        (a.id, a.clone(), 0.92_f32),
        (b.id, b, 0.92_f32),
        (other.id, other, 0.70_f32),
    ];
    rows.sort_by(|x, y| {
        y.2.total_cmp(&x.2)
            .then_with(|| x.1.qualified_name.cmp(&y.1.qualified_name))
    });
    dedupe_lookup_by_qname(&mut rows);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1.qualified_name, "demo::compute");
    assert_eq!(rows[0].0, a.id, "keeps first (best-score-sorted) instance");
    assert_eq!(rows[1].1.qualified_name, "other_crate");
}

#[test]
fn lookup_summary_omits_preview_payload() {
    with_cluster_readiness(|workspace, readiness| {
        let params = || -> crate::params::LookupParams {
            serde_json::from_value(serde_json::json!({ "name": "cluster_fixture::alpha" })).unwrap()
        };
        let full = lookup(
            &workspace.display().to_string(),
            workspace,
            readiness,
            params(),
            list_page(10, false),
            false,
        )
        .expect("full lookup");
        // On-point slice 6b (lean rows): the row gives its signature and first
        // doc line rather than a mixed preview.
        let row = &full.candidates[0];
        assert!(row.preview.is_none(), "{full:#?}");
        assert!(
            row.doc
                .as_deref()
                .is_some_and(|doc| doc.contains("Alpha doc preview")),
            "{full:#?}"
        );
        assert!(
            row.signature
                .as_ref()
                .and_then(|signature| signature.as_str())
                .is_some_and(|signature| signature.contains("pub fn alpha() -> i32")),
            "{full:#?}"
        );

        let summary = lookup(
            &workspace.display().to_string(),
            workspace,
            readiness,
            params(),
            list_page(10, true),
            false,
        )
        .expect("summary lookup");
        assert!(summary.candidates[0].preview.is_none(), "{summary:#?}");
        // `summary: true` drops the doc line and keeps the signature.
        assert!(summary.candidates[0].doc.is_none(), "{summary:#?}");
        assert!(summary.candidates[0].signature.is_some(), "{summary:#?}");
        let coverage_of = |response: &DiscoverResponse| {
            response
                .summary
                .as_ref()
                .and_then(|summary| summary.coverage.clone())
                .expect("summary.coverage")
        };
        for response in [&full, &summary] {
            assert!(
                response.candidates[0].semantic_facts.is_none(),
                "{response:#?}"
            );
            let coverage = coverage_of(response);
            assert!(
                coverage["state"].is_string() && coverage["gap_count"].is_u64(),
                "{coverage:#}"
            );
            assert_eq!(
                coverage.as_object().map(serde_json::Map::len),
                Some(2),
                "one line: {coverage:#}"
            );
        }
        assert_eq!(coverage_of(&full), coverage_of(&summary));

        for summary_mode in [false, true] {
            let without = if summary_mode { &summary } else { &full };
            let with_facts = lookup(
                &workspace.display().to_string(),
                workspace,
                readiness,
                params(),
                list_page(10, summary_mode),
                true,
            )
            .expect("lookup with coverage");
            assert_eq!(with_facts.status, without.status);
            assert_eq!(
                serde_json::to_value(&with_facts.diagnostics).expect("diagnostics"),
                serde_json::to_value(&without.diagnostics).expect("diagnostics"),
            );
            let facts = with_facts.candidates[0]
                .semantic_facts
                .as_ref()
                .expect("the row keeps its facts");
            assert!(facts.get("snapshot").is_none(), "{facts:#}");
            assert!(facts.get("source_revision").is_none(), "{facts:#}");
            let claims = facts["coverage"].as_array().expect("coverage claims");
            assert!(!claims.is_empty(), "{facts:#}");
            for claim in claims
                .iter()
                .chain(facts["source_coverage"].as_array().into_iter().flatten())
            {
                assert!(claim.get("accounting_available").is_none(), "{claim:#}");
                assert!(
                    claim
                        .get("scope_accounting")
                        .is_none_or(|census| census.is_object()),
                    "{claim:#}"
                );
                if claim["scope"]["kind"] == "semantic_node" {
                    assert!(claim["scope"].get("node").is_none(), "{claim:#}");
                }
            }
            let with_coverage = coverage_of(&with_facts);
            assert_eq!(with_coverage["rows"], serde_json::json!(1));
            assert!(with_coverage["rows_read"].is_u64(), "{with_coverage:#}");
            assert_eq!(
                with_coverage["row_claim_gaps"],
                coverage_of(without)["gap_count"]
            );
            assert!(with_coverage.get("detail").is_none(), "{with_coverage:#}");
            assert!(
                with_coverage["snapshot"]
                    .as_str()
                    .is_some_and(|snapshot| snapshot.len() == 16),
                "{with_coverage:#}"
            );
            assert!(
                with_coverage.get("source_revision").is_none(),
                "{with_coverage:#}"
            );
        }
    });
}

#[test]
fn by_signature_summary_trims_signature_to_rendered_line() {
    with_cluster_readiness(|workspace, readiness| {
        let params = || -> BySignatureParams {
            serde_json::from_value(
                serde_json::json!({ "scope": { "crate_name": "cluster_fixture" } }),
            )
            .unwrap()
        };
        let full = by_signature(
            &workspace.display().to_string(),
            readiness,
            params(),
            list_page(10, false),
            false,
        )
        .expect("full by_signature");
        let full_signature = full.candidates[0].signature.as_ref().expect("signature");
        assert_eq!(full_signature, &serde_json::json!("pub fn alpha() -> i32"));

        let summary = by_signature(
            &workspace.display().to_string(),
            readiness,
            params(),
            list_page(10, true),
            false,
        )
        .expect("summary by_signature");
        assert_eq!(
            summary.candidates[0].signature.as_ref().expect("signature"),
            &serde_json::json!("pub fn alpha() -> i32")
        );
    });
}

/// RW-04 (T17 product path): `list_contents` shares the item-kind vocabulary
/// with the rest of `discover` and refuses unknown labels.
#[test]
fn list_contents_item_kinds_share_the_discover_vocabulary_and_refuse_unknown_labels() {
    with_cluster_readiness(|workspace, readiness| {
        let directory = workspace.display().to_string();
        let page = list_page(50, false);
        let params = |kinds: Vec<&str>| -> ListContentsParams {
            serde_json::from_value(serde_json::json!({
                "target": { "qualified_name": "cluster_fixture" },
                "item_kinds": kinds,
                "include_modules": false,
                "recursive": true,
            }))
            .unwrap()
        };

        for label in ["function", "fn", "Function"] {
            let response = list_contents(&directory, readiness, params(vec![label]), page, false)
                .unwrap_or_else(|error| panic!("list_contents(`{label}`): {error}"));
            assert_eq!(
                row_names(&response),
                vec!["cluster_fixture::alpha", "cluster_fixture::beta"],
                "item_kind label `{label}` must select the Function items",
            );
        }

        let summary_page = list_page(50, true);
        for row_page in [page, summary_page] {
            let response = list_contents(
                &directory,
                readiness,
                params(vec!["function"]),
                row_page,
                false,
            )
            .expect("list_contents");
            assert_eq!(response.candidates.len(), 2);
            assert!(
                response
                    .candidates
                    .iter()
                    .all(|candidate| candidate.semantic_facts.is_none()),
                "{response:#?}"
            );
            let coverage = response
                .summary
                .as_ref()
                .and_then(|summary| summary.coverage.as_ref())
                .expect("summary.coverage");
            assert!(
                coverage["state"].is_string() && coverage["gap_count"].is_u64(),
                "{coverage:#}"
            );
        }
        let summary = list_contents(
            &directory,
            readiness,
            params(vec!["function"]),
            summary_page,
            false,
        )
        .expect("summary list_contents");
        if let Some(resolution) = summary
            .summary
            .as_ref()
            .and_then(|summary| summary.mode_metadata.as_ref())
        {
            assert_ne!(resolution["resolution"], "identity", "{resolution:#}");
            assert!(resolution.get("input_target").is_some(), "{resolution:#}");
            assert!(
                resolution.get("resolved_target").is_some(),
                "{resolution:#}"
            );
            assert!(resolution["resolved_kind"].is_string(), "{resolution:#}");
        }

        let error = list_contents(&directory, readiness, params(vec!["funktion"]), page, false)
            .expect_err("an unknown item_kind must be refused, not answered with an empty list");
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(
            error
                .message
                .contains("unknown request.params.item_kinds value `funktion`"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("module, function"),
            "{}",
            error.message
        );
    });
}

/// Step 14: a discover target can be a node id, the full 64-char id or a unique prefix of 8 or
/// more hex chars, and it names the same node as the qualified name. A short, unknown, or
/// mixed target is a request error.
#[test]
fn a_node_id_target_resolves_like_its_qualified_name() {
    with_cluster_readiness(|_workspace, readiness| {
        let snap = readiness.snapshot.expect("published snapshot");

        let by_id = |id: &str| NavigationTargetParams {
            node_id: Some(id.to_owned()),
            ..Default::default()
        };
        let (alpha_id, _) = resolve_navigation_target(
            snap,
            &NavigationTargetParams {
                qualified_name: Some("cluster_fixture::alpha".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let hex = alpha_id.to_hex();
        for node_id in [hex.as_str(), &hex[..8]] {
            let (id, node) = resolve_navigation_target(snap, &by_id(node_id))
                .unwrap_or_else(|error| panic!("{node_id}: {error}"));
            assert_eq!(id, alpha_id, "{node_id}");
            assert_eq!(node.qualified_name, "cluster_fixture::alpha");
        }

        let error = |target: NavigationTargetParams| {
            resolve_navigation_target(snap, &target)
                .expect_err("not one node")
                .message
                .to_string()
        };
        let short = error(by_id(&hex[..7]));
        assert!(short.contains("at least 8 hex digits"), "{short}");
        let mut unknown_hex = hex.clone();
        unknown_hex.replace_range(..1, if hex.starts_with('0') { "1" } else { "0" });
        let unknown = error(by_id(&unknown_hex[..8]));
        assert!(unknown.contains("no node id starts with"), "{unknown}");
        let mixed = error(NavigationTargetParams {
            node_id: Some(hex[..8].to_string()),
            qualified_name: Some("cluster_fixture::alpha".to_string()),
            ..Default::default()
        });
        assert!(mixed.contains("mutually exclusive"), "{mixed}");
    });
}

#[test]
fn recursive_list_contents_walks_past_depth_128_without_false_empty() {
    use rmc_graph_model::{ExtractionModel, workspace_hash};
    use rmc_graph_store::{compute_fingerprint, persist_complete_synthetic_model};

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(workspace.join("src")).expect("create src");
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = \"deep-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    let source = "pub fn deep_leaf() -> i32 { 1 }\n";
    std::fs::write(workspace.join("src/lib.rs"), source).expect("write lib.rs");

    let graph_store = workspace_graph_store(&workspace);
    let _ = rmc_graph_store::clear_workspace_snapshots(&graph_store, false);

    let depth = 140usize;
    let node_id = |index: u32| {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&index.to_le_bytes());
        NodeId::from_raw_bytes(bytes)
    };
    let workspace_id = node_id(1);
    let crate_id = node_id(2);
    let root_module_id = node_id(3);

    let mut nodes = BTreeMap::new();
    let mut contains = Vec::new();
    let mut push = |node: Node| {
        if let Some(p) = node.parent_id {
            contains.push((p, node.id));
        }
        nodes.insert(node.id, node);
    };
    let blank = |id, kind, qualified: &str| Node {
        id,
        kind,
        display_name: qualified.rsplit("::").next().unwrap_or(qualified).into(),
        qualified_name: qualified.into(),
        crate_id: None,
        parent_id: None,
        item_kind: None,
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: Some("pub".to_string()),
        attributes: Vec::new(),
        crate_target_kind: None,
    };
    let full_span = Some((0, source.len() as u32));
    push(Node {
        visibility: None,
        ..blank(workspace_id, NodeKind::Workspace, "deep-fixture-workspace")
    });
    push(Node {
        crate_id: Some(crate_id),
        parent_id: Some(workspace_id),
        crate_target_kind: Some("lib".into()),
        ..blank(crate_id, NodeKind::Crate, "deep_fixture")
    });
    let mk_mod = |id, qualified: &str, parent| Node {
        crate_id: Some(crate_id),
        parent_id: Some(parent),
        file: Some("src/lib.rs".into()),
        span: full_span,
        module_source_file: Some("src/lib.rs".into()),
        module_child_dir: Some("src".into()),
        ..blank(id, NodeKind::Module, qualified)
    };
    push(mk_mod(root_module_id, "deep_fixture", crate_id));

    let mut parent = root_module_id;
    let mut path = "deep_fixture".to_string();
    for level in 0..depth {
        let mod_id = node_id(10 + level as u32);
        path.push_str(&format!("::m{level}"));
        push(mk_mod(mod_id, &path, parent));
        parent = mod_id;
    }

    let leaf_id = node_id(10_000);
    let leaf_qname = format!("{path}::deep_leaf");
    push(Node {
        crate_id: Some(crate_id),
        parent_id: Some(parent),
        item_kind: Some(ItemKind::Function),
        file: Some("src/lib.rs".into()),
        span: full_span,
        ..blank(leaf_id, NodeKind::Item, &leaf_qname)
    });

    let model = ExtractionModel {
        workspace_root: workspace.clone(),
        workspace_hash: workspace_hash(&workspace),
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains,
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let fingerprint = compute_fingerprint(&graph_store.workspace()).expect("compute fingerprint");
    persist_complete_synthetic_model(&graph_store, &fingerprint, &model)
        .expect("persist deep synthetic snapshot");
    let _cleanup = SnapshotCleanup { graph_store };

    with_fresh_readiness(&workspace, |ws, readiness| {
        let dir = ws.display().to_string();
        let deep_params = |max_depth: Option<usize>, include_modules: bool, kind: Option<&str>| {
            serde_json::from_value::<ListContentsParams>(serde_json::json!({
                "target": { "qualified_name": "deep_fixture" },
                "recursive": true,
                "max_depth": max_depth,
                "include_modules": include_modules,
                "item_kinds": kind.map(|k| vec![k]),
            }))
            .unwrap()
        };
        let response = list_contents(
            &dir,
            readiness,
            deep_params(None, false, Some("function")),
            list_page(20, true),
            false,
        )
        .expect("deep recursive list_contents");
        assert_eq!(
            response.status,
            rmc_tools_common::wire_shape::StatusFacts::of_word("ok"),
            "{response:#?}"
        );
        assert_eq!(response.list_meta.total_match_count, 1, "{response:#?}");
        assert_eq!(response.candidates.len(), 1, "{response:#?}");
        assert_eq!(response.candidates[0].qualified_name, Some(leaf_qname));

        // Explicit `max_depth: Some(2)` bounds the tree to `m0` and `m1`.
        let shallow = list_contents(
            &dir,
            readiness,
            deep_params(Some(2), true, Some("module")),
            list_page(20, true),
            false,
        )
        .expect("max_depth=2 list_contents");
        assert_eq!(
            row_names(&shallow),
            vec!["deep_fixture::m0", "deep_fixture::m0::m1"]
        );

        // `max_depth: Some(0)` is refused fail-closed.
        let zero_depth = list_contents(
            &dir,
            readiness,
            deep_params(Some(0), true, None),
            list_page(20, true),
            false,
        )
        .expect_err("max_depth=0 must be refused");
        assert_eq!(zero_depth.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    });
}

/// End-to-end tests on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`). One test per defect of
/// `.docs/on-point-defects.md` whose fix is in the navigation modes; each unfixed defect is
/// ignored with the slice that fixes it.
/// On-point slice 5 (defects `02 I-11`, `0a 15-4`): a name's case-style key, and a qualified name
/// without the generic arguments of its types.
#[test]
fn names_compare_without_case_style_and_generic_arguments() {
    assert_eq!(case_style_key("SessionId"), "sessionid");
    assert_eq!(case_style_key("session_id"), "sessionid");
    assert_eq!(case_style_key("Port<T>"), "port");
    assert_eq!(
        without_generic_arguments("agent::builder::AgentBuilder<P, T>::build"),
        "agent::builder::AgentBuilder::build"
    );
    assert_eq!(
        without_generic_arguments("m::Ctx<'_, T, S>::run"),
        "m::Ctx::run"
    );
    assert_eq!(
        without_generic_arguments("m::<Uuid as From<SessionId>>::from"),
        "m::<Uuid as From>::from"
    );
}

mod on_point {
    use crate::params::{DiscoverParams, DiscoverRequest};
    use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
    use rmc_tools_test_support::on_point_fixture::{on_point, v2_flat_json};
    use serde_json::{Value, json};

    /// One `discover` call on the shared fixture: the wire `request` object, run through the mode
    /// handlers of this crate as `rmc-tools-discover/src/discover.rs` runs them.
    fn discover(request: Value) -> Value {
        discover_args(json!({ "request": request }))
    }

    /// [`discover`] with top-level arguments (`limit`, `offset`, `summary`) next to `request`.
    fn discover_args(mut arguments: Value) -> Value {
        let fixture = on_point();
        arguments["workspace"] = json!(fixture.directory());
        let params: DiscoverParams = match serde_json::from_value(arguments) {
            Ok(params) => params,
            Err(error) => {
                return json!({ "error": { "code": -32602, "message": error.to_string() } });
            }
        };
        let directory = fixture.directory();
        let backend = resolve_embedding_backend_for_mcp(None, fixture.root()).expect("backend");
        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let guard = fixture.guard();
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        let page = crate::response::list_page(&params.pagination);
        let coverage = params.include_coverage.unwrap_or(false);
        let response = match params.request {
            DiscoverRequest::Lookup(params) => super::lookup(
                &directory,
                fixture.root(),
                &readiness,
                params,
                page,
                coverage,
            ),
            DiscoverRequest::ListContents(params) => {
                super::list_contents(&directory, &readiness, params, page, coverage)
            }
            DiscoverRequest::BySignature(params) => {
                super::by_signature(&directory, &readiness, params, page, coverage)
            }
            DiscoverRequest::ByAttribute(params) => {
                super::by_attribute(&directory, &readiness, params, page)
            }
            other => panic!("not a navigation mode: {other:?}"),
        };
        v2_flat_json(response.and_then(|mut response| {
            crate::discover::response::finalize_response(&mut response, std::time::Instant::now());
            crate::response::json_result_with_lines(&response, readiness.snapshot)
        }))
    }

    /// The qualified names of the candidate rows.
    fn names(response: &Value) -> Vec<String> {
        response["candidates"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The diagnostics, without the gap blame of `declarations_incomplete`.
    fn reasons(response: &Value) -> Vec<String> {
        response["diagnostics"]
            .as_array()
            .map(|diagnostics| {
                diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic["kind"] != "declarations_incomplete")
                    .map(|diagnostic| diagnostic.to_string().to_lowercase())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn lookup(params: Value) -> Value {
        discover(json!({ "mode": "lookup", "params": params }))
    }

    fn candidate<'a>(response: &'a Value, qname: &str) -> &'a Value {
        response["candidates"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["qualified_name"] == qname))
            .unwrap_or_else(|| panic!("missing candidate `{qname}`: {response:#}"))
    }

    fn diagnostic<'a>(response: &'a Value, kind: &str) -> &'a Value {
        response["diagnostics"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == kind))
            .unwrap_or_else(|| panic!("missing diagnostic `{kind}`: {response:#}"))
    }

    #[test]
    fn positive_lookup_finds_a_function_by_its_path() {
        let response = lookup(json!({ "name": "config::paths::data_dir" }));
        assert_eq!(
            response["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true }),
            "{response:#}"
        );
        let row = &response["candidates"][0];
        assert_eq!(
            row["qualified_name"], "config::paths::data_dir",
            "{response:#}"
        );
        assert_eq!(row["file"], "crates/config/src/paths.rs", "{response:#}");
        assert_eq!(row["line_end"], 38, "{response:#}");
    }

    #[test]
    fn positive_by_signature_renders_a_plain_function() {
        let response = discover(json!({
            "mode": "by_signature", "params": { "scope": { "crate_name": "config" } }
        }));
        let row = candidate(&response, "config::paths::data_dir");
        assert_eq!(
            row["signature"],
            "pub fn data_dir(kind: DataDir) -> Result<PathBuf, DataDirError>"
        );
        assert_eq!(row["visibility"], "pub", "{row:#}");
    }

    /// On-point slice 4b (`05 I-3`, proposal 10 change 5): a derived `Debug::fmt` row has its real
    /// signature, and it points at its derive in its source file (`generated: true`), never at an
    /// `__rmc_expansion` file; its target is its name.
    #[test]
    fn defect_05_i_3_a_derived_member_row_has_a_real_signature_and_a_source_file() {
        let response = discover_args(json!({
            "request": { "mode": "by_signature", "params": { "scope": { "crate_name": "config" } } },
            "limit": 100,
        }));
        assert!(
            !response.to_string().contains("__rmc_expansion"),
            "{response:#}"
        );
        let row = candidate(
            &response,
            "config::paths::<DataDir as core::fmt::Debug>::fmt",
        );
        assert_eq!(row["file"], "crates/config/src/paths.rs", "{row:#}");
        assert_eq!(row["generated"], true, "{row:#}");
        assert!(row["line_start"].is_u64(), "{row:#}");
        assert!(
            row["signature"].as_str().is_some_and(|signature| {
                signature.contains("&mut ::core::fmt::Formatter<'_>")
                    && signature.ends_with("-> ::core::fmt::Result")
            }),
            "{row:#}"
        );
    }

    #[test]
    fn defect_02_i_2_a_kind_miss_says_the_kind_did_not_match() {
        // `ToolDef::new` is an associated function; `kind: "method"` misses it.
        let response =
            lookup(json!({ "name": "coord_tools::tool::ToolDef::new", "kind": "method" }));
        let found = names(&response)
            .iter()
            .any(|name| name == "coord_tools::tool::ToolDef::new");
        let said = reasons(&response).iter().any(|reason| {
            reason.contains("kind") && (reason.contains("assoc") || reason.contains("match"))
        });
        assert!(
            found || said,
            "the kind filter, not a dropped declaration: {response:#}"
        );
    }

    #[test]
    fn defect_03_i_3_a_true_zero_is_empty() {
        // No `#[async_trait]` exists in `transport`; its only gaps are two thiserror derive lines.
        let response = discover(json!({
            "mode": "by_attribute",
            "params": { "pattern": "async_trait", "scope": { "crate_name": "transport" } }
        }));
        assert!(names(&response).is_empty(), "{response:#}");
        assert_eq!(
            response["status"],
            json!({ "answered": false, "complete": true, "exhaustive": true }),
            "{response:#}"
        );
    }

    #[test]
    fn defect_05_i_1_pub_only_drops_the_private_module_rows() {
        let response = discover(json!({
            "mode": "list_contents",
            "params": { "target": { "qualified_name": "store" }, "pub_only": true }
        }));
        let rows = names(&response);
        for private in [
            "store::db",
            "store::error",
            "store::record",
            "store::transcript",
        ] {
            assert!(
                !rows.iter().any(|row| row == private),
                "{private}: {response:#}"
            );
        }
    }

    #[test]
    fn defect_05_i_6_a_struct_listing_gives_its_fields_or_says_why() {
        let response = discover(json!({
            "mode": "list_contents",
            "params": { "target": { "qualified_name": "store::record::TranscriptRecord" } }
        }));
        let rows = names(&response);
        let fields = ["session_id", "seq", "kind", "text", "turn_id"]
            .iter()
            .all(|field| {
                rows.iter()
                    .any(|row| *row == format!("store::record::TranscriptRecord::{field}"))
            });
        let said = reasons(&response)
            .iter()
            .any(|reason| reason.contains("field"));
        assert!(
            fields || said,
            "the 5 fields, or why they are not listed: {response:#}"
        );
    }

    #[test]
    fn defect_0a_05_2_a_field_lookup_says_fields_are_not_nodes() {
        let response = lookup(json!({ "name": "store::record::TranscriptRecord::session_id" }));
        assert!(
            reasons(&response)
                .iter()
                .any(|reason| reason.contains("field")),
            "the miss says that fields are not nodes: {response:#}"
        );
        assert_ne!(
            response["status"], "incomplete",
            "no gap blame: {response:#}"
        );
    }

    /// On-point slice 1 (proposal 7.4.7, defect `02 I-6`): a clamped `min_score` says so, and an
    /// exact lookup says that it does not read `min_score`.
    #[test]
    fn defect_02_i_6_a_clamped_min_score_gives_a_notice() {
        let clamped_resp = lookup(json!({ "name": "data_dir", "fuzzy": true, "min_score": 5.0 }));
        let clamped = diagnostic(&clamped_resp, "request_notice");
        assert_eq!(clamped["notice"], "clamped", "{clamped:#}");
        assert_eq!(clamped["field"], "request.params.min_score", "{clamped:#}");
        assert_eq!(clamped["applied"], 1.0, "{clamped:#}");
        let neg_resp = lookup(json!({ "name": "data_dir", "fuzzy": true, "min_score": -1.0 }));
        assert_eq!(diagnostic(&neg_resp, "request_notice")["applied"], 0.0);
        let exact_resp = lookup(json!({ "name": "config::paths::data_dir", "min_score": 0.5 }));
        assert_eq!(
            diagnostic(&exact_resp, "request_notice")["notice"],
            "not_applied"
        );
        // An in-range value on a fuzzy lookup gives no notice.
        let quiet = lookup(json!({ "name": "data_dir", "fuzzy": true, "min_score": 0.5 }));
        assert!(!quiet.to_string().contains("request_notice"), "{quiet:#}");
    }

    /// On-point slice 1 (proposal 7.6.4): `summary: true` keeps the signature of a lookup row.
    #[test]
    fn positive_a_summary_lookup_row_keeps_its_signature() {
        let response = discover_args(json!({
            "summary": true,
            "request": { "mode": "lookup", "params": { "name": "config::paths::data_dir" } },
        }));
        let row = &response["candidates"][0];
        assert!(row.get("preview").is_none(), "{response:#}");
        assert!(
            row["signature"]
                .as_str()
                .is_some_and(|signature| signature.contains("fn data_dir(kind: DataDir)")),
            "{response:#}"
        );
    }

    /// On-point slice 1 (proposal 7.7.7): a crate name written with `-` is refused with its `_`
    /// form, and a package name with the crate that it builds.
    #[test]
    fn positive_an_unknown_crate_names_the_crates_it_can_mean() {
        let hyphen = discover(json!({
            "mode": "by_signature", "params": { "scope": { "crate_name": "coord-tools" } }
        }));
        let message = hyphen["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("`coord_tools`"), "{hyphen:#}");
        let package = discover(json!({
            "mode": "by_signature", "params": { "scope": { "crate_name": "cli" } }
        }));
        assert!(
            package["error"].to_string().contains("coding_agent"),
            "{package:#}"
        );
    }

    #[test]
    fn defect_08_i_1_the_kind_error_names_its_field_and_the_lower_case_values() {
        let response = lookup(json!({ "name": "config::paths::data_dir", "kind": "widget" }));
        let message = response["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("an unknown kind is refused: {response:#}"));
        assert!(
            !message.contains("item_kind"),
            "the field is `kind`: {message}"
        );
        assert!(message.contains("kind"), "{message}");
        for value in ["function", "type_alias", "enum_variant", "macro_def"] {
            assert!(message.contains(value), "{value}: {message}");
        }
        assert!(!message.contains("TypeAlias"), "lower case: {message}");
    }

    #[test]
    fn defect_05_i_4_a_derived_method_is_one_row_with_tests() {
        let response = discover(json!({
            "mode": "by_signature",
            "params": { "scope": { "crate_name": "config" }, "include_tests": true }
        }));
        let rows = names(&response);
        assert!(
            rows.iter()
                .any(|row| row == "config::paths::<DataDir as core::fmt::Debug>::fmt")
        );
        let mut unique = rows.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            rows.len(),
            unique.len(),
            "one row per derived method: {rows:#?}"
        );
    }

    #[test]
    fn defect_02_i_4_a_crate_lookup_finds_the_crate() {
        let response = lookup(json!({ "name": "store", "kind": "crate" }));
        assert!(
            response["candidates"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|row| row["qualified_name"] == "store" && row["node_kind"] == "crate")),
            "{response:#}"
        );
    }

    #[test]
    fn defect_03_i_1_by_attribute_matches_a_doc_phrase() {
        let default_resp = discover(json!({
            "mode": "by_attribute",
            "params": { "pattern": "dropped under backpressure", "scope": { "crate_name": "agent" } }
        }));
        assert!(names(&default_resp).is_empty(), "{default_resp:#}");
        let response = discover(json!({
            "mode": "by_attribute",
            "params": {
                "pattern": "dropped under backpressure",
                "scope": { "crate_name": "agent" },
                "include_doc_matches": true
            }
        }));
        let rows = names(&response);
        for name in [
            "is_droppable_under_backpressure",
            "send_event",
            "send_terminal_event",
            "drive_streaming",
        ] {
            let expected = format!("agent::turn::streaming::{name}");
            assert!(rows.contains(&expected), "{expected}: {response:#}");
        }
    }

    #[test]
    fn defect_0a_15_4_a_method_path_without_the_impl_generics_resolves() {
        // The graph prints the name as `agent::builder::AgentBuilder<P, T>::build`.
        let response = lookup(json!({ "name": "agent::builder::AgentBuilder::build" }));
        assert!(
            names(&response)
                .iter()
                .any(|name| name.starts_with("agent::builder::AgentBuilder")
                    && name.ends_with("::build")),
            "{response:#}"
        );
    }

    /// On-point slice 5 (defect `02 I-11`): fuzzy lookup matches across case styles.
    #[test]
    fn defect_02_i_11_fuzzy_lookup_matches_across_case_styles() {
        let response = lookup(json!({ "name": "DataDir", "fuzzy": true }));
        let snake = candidate(&response, "config::paths::data_dir");
        let score = snake["match"]["score"].as_f64().unwrap_or_default();
        assert!((score - 0.9).abs() < 1e-4, "{snake:#}");
    }

    /// On-point slice 5 (defect `0a 02-1`): the workspace root is never a lookup row.
    #[test]
    fn defect_0a_02_1_lookup_never_returns_the_workspace_root() {
        let response = discover_args(json!({
            "limit": 500,
            "request": {
                "mode": "lookup",
                "params": { "name": "DataDir", "fuzzy": true, "min_score": 0 }
            }
        }));
        let rows = response["candidates"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(rows.len() > 10, "{response:#}");
        let root = on_point().directory().to_string();
        assert!(
            rows.iter().all(
                |row| row["node_kind"] != "workspace" && row["qualified_name"] != root.as_str()
            ),
            "{rows:#?}"
        );
    }

    /// On-point slice 5 (defect `02 I-5`): the suggested retry of a miss keeps the request's
    /// filters.
    #[test]
    fn defect_02_i_5_the_retry_of_a_miss_keeps_the_filters() {
        let response = lookup(json!({
            "name": "NoSuchStruct", "kind": "struct", "scope": { "crate_name": "store" },
            "include_tests": true,
        }));
        let miss = diagnostic(&response, "lookup_miss");
        assert_eq!(miss["next_step"]["tool"], "discover", "{miss:#}");
        let params = &miss["next_step"]["arguments"]["request"]["params"];
        assert_eq!(params["fuzzy"], true, "{miss:#}");
        assert_eq!(params["kind"], "struct", "{miss:#}");
        assert_eq!(params["scope"]["crate_name"], "store", "{miss:#}");
        assert_eq!(params["include_tests"], true, "{miss:#}");
    }

    /// On-point slice 5 (defect `05 I-9`): a signature filter that matches nothing reports the
    /// scope's real function count.
    #[test]
    fn defect_05_i_9_scope_population_counts_the_scope() {
        let response = discover(json!({
            "mode": "by_signature",
            "params": {
                "scope": { "crate_name": "coord_tools" },
                "returns_type_pattern": "NoSuchType",
            }
        }));
        let population = &diagnostic(&response, "no_filter_matches")["scope_population"];
        assert!(
            population.as_u64().is_some_and(|count| count > 5),
            "{response:#}"
        );
    }

    /// On-point slice 5 (proposal 11, Search): the `Result` return filter matches `fmt::Result`:
    /// the hand-written `Debug::fmt` of `ApiKey` (`-> fmt::Result`) and a derived `Debug::fmt`
    /// (`-> ::core::fmt::Result`).
    #[test]
    fn positive_the_result_filter_finds_the_fmt_functions() {
        let response = discover_args(json!({
            "limit": 200,
            "request": {
                "mode": "by_signature",
                "params": { "scope": { "crate_name": "coord_tools" }, "returns_type_pattern": "Result" }
            }
        }));
        let rows = names(&response);
        assert!(
            rows.iter()
                .any(|name| name.contains("<ApiKey as") && name.ends_with("Debug>::fmt")),
            "{rows:#?}"
        );
        assert!(
            rows.iter()
                .any(|name| name
                    == "coord_tools::requests::<CoordPauseAgent as core::fmt::Debug>::fmt"),
            "{rows:#?}"
        );
    }

    #[test]
    fn defect_05_i_2_a_signature_keeps_generics_lifetimes_and_where() {
        let response = discover(json!({
            "mode": "by_signature",
            "params": { "scope": { "crate_name": "agent", "module": "agent::builder" } }
        }));
        let signature = response["candidates"]
            .as_array()
            .and_then(|rows| {
                rows.iter().find(|row| {
                    row["qualified_name"]
                        .as_str()
                        .is_some_and(|name| name.ends_with("::check_with"))
                })
            })
            .and_then(|row| row["signature"].as_str())
            .unwrap_or_else(|| panic!("check_with is a row: {response:#}"))
            .to_owned();
        // fn check_with<'a, F>(&'a self, check: F) -> Option<&'a P> where F: Fn(&P) -> bool + 'static
        for part in [
            "<'a, F>",
            "&'a self",
            "where",
            "F: Fn(&P) -> bool + 'static",
        ] {
            assert!(signature.contains(part), "{part}: {signature}");
        }
    }

    #[test]
    fn issue_03_by_attribute_matches_non_first_derive_traits_and_tokio_test_on_point() {
        let attr = |params: Value| {
            discover_args(json!({
                "limit": 200,
                "request": { "mode": "by_attribute", "params": params }
            }))
        };
        let serialize =
            attr(json!({ "pattern": "Serialize", "scope": { "crate_name": "config" } }));
        assert_eq!(
            names(&serialize),
            vec![
                "config::tools::RawSkillsConfig",
                "config::tools::SearchConfig"
            ]
        );
        for row in serialize["candidates"].as_array().expect("candidates") {
            assert_eq!(row["details"]["match_location"], "attr", "{row:#}");
        }
        let tokio_hit = "agent::profile::tests::skills_roots_keep_the_profile_roots";
        let plain_hit = "agent::profile::tests::web_search_needs_an_enabled_profile";
        let tokio_tests = attr(json!({
            "pattern": "tokio::test",
            "scope": { "crate_name": "agent" },
            "include_tests": true
        }));
        assert!(names(&tokio_tests).iter().any(|n| n == tokio_hit));
        let all_tests = names(&attr(json!({
            "pattern": "test",
            "scope": { "crate_name": "agent" },
            "include_tests": true
        })));
        assert!(all_tests.iter().any(|n| n == tokio_hit));
        assert!(all_tests.iter().any(|n| n == plain_hit));
    }
}

#[test]
fn issue_03_by_attribute_matches_derive_traits_paths_and_existing_contracts() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    let fixture = DeclarationsFixture::single_crate(
        "issue-03-by-attribute",
        "demo",
        &[(
            "src/lib.rs",
            concat!(
                "#[derive(Resource)]\npub struct SoloRes;\n",
                "/// Holds a Resource marker.\n#[derive(Debug, Resource, Clone)]\n",
                "pub struct MidRes;\n",
                "#[derive(Debug, bevy::prelude::Resource)]\npub struct QualifiedRes;\n",
                "#[derive(ResourceManager)]\npub struct Manager;\n",
                "#[derive(Component)]\npub struct Comp;\n",
                "/// Mentions Resource in docs only.\n#[derive(Debug)]\npub struct DocOnly;\n",
                "#[allow(dead_code)]\nfn unused_helper() {}\n",
                "#[cfg(test)]\n#[allow(dead_code)]\nfn cfg_test_helper() {}\n",
                "#[test]\nfn unit_case() {}\n",
            ),
        )],
    );
    let directory = fixture.root().display().to_string();
    let run = |pattern: &str, include_tests: Option<bool>, include_doc_matches: Option<bool>| {
        let params: ByAttributeParams = serde_json::from_value(serde_json::json!({
            "pattern": pattern,
            "scope": { "crate_name": "demo" },
            "include_doc_matches": include_doc_matches,
            "include_tests": include_tests,
        }))
        .unwrap();
        by_attribute_in_snapshot(&directory, &fixture.snapshot, params, list_page(50, true))
            .expect("by_attribute")
    };
    let extract_locs = |resp: DiscoverResponse| -> BTreeMap<String, String> {
        resp.candidates
            .into_iter()
            .map(|c| {
                let loc = c
                    .details
                    .as_ref()
                    .and_then(|d| d["match_location"].as_str());
                (
                    c.qualified_name.unwrap_or_default(),
                    loc.unwrap_or("").to_owned(),
                )
            })
            .collect()
    };
    assert_eq!(
        extract_locs(run("Resource", None, None)),
        BTreeMap::from([
            ("demo::MidRes".to_owned(), "attr".to_owned()),
            ("demo::QualifiedRes".to_owned(), "attr".to_owned()),
            ("demo::SoloRes".to_owned(), "attr".to_owned()),
        ])
    );
    assert_eq!(
        extract_locs(run("Resource", None, Some(true))),
        BTreeMap::from([
            ("demo::DocOnly".to_owned(), "doc".to_owned()),
            ("demo::MidRes".to_owned(), "attr".to_owned()),
            ("demo::QualifiedRes".to_owned(), "attr".to_owned()),
            ("demo::SoloRes".to_owned(), "attr".to_owned()),
        ])
    );
    let cases: &[(&str, Option<bool>, &[&str])] = &[
        ("bevy::prelude::Resource", None, &["demo::QualifiedRes"]),
        (
            "derive(Resource)",
            None,
            &["demo::MidRes", "demo::QualifiedRes", "demo::SoloRes"],
        ),
        (
            "#[derive(Resource)]",
            None,
            &["demo::MidRes", "demo::QualifiedRes", "demo::SoloRes"],
        ),
        ("derive(Resource", None, &["demo::Manager", "demo::SoloRes"]),
        ("allow(dead_code)", None, &["demo::unused_helper"]),
        ("test", Some(true), &["demo::unit_case"]),
    ];
    for &(pattern, include_tests, expected) in cases {
        let resp = run(pattern, include_tests, None);
        assert_eq!(row_names(&resp), expected, "pattern `{pattern}`");
    }
}

#[test]
fn issue_07_node_matches_scope_enforces_path_boundaries() {
    let mut node = test_function_node();
    let by_crate = DiscoverScope {
        crate_name: Some("locomotion".to_owned()),
        module: None,
    };
    let by_mod = DiscoverScope {
        crate_name: None,
        module: Some("locomotion::gait".to_owned()),
    };
    node.qualified_name = "locomotion::gait::step".to_owned();
    assert!(node_matches_scope(&node, Some(&by_crate)));
    assert!(node_matches_scope(&node, Some(&by_mod)));
    node.qualified_name = "locomotion_avian::step".to_owned();
    assert!(!node_matches_scope(&node, Some(&by_crate)));
    node.qualified_name = "locomotion::gait_extra::step".to_owned();
    assert!(!node_matches_scope(&node, Some(&by_mod)));
}

#[test]
fn issue_21_list_contents_targets_out_of_line_and_inline_mod_spans() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    use serde_json::json;

    let fixture = DeclarationsFixture::single_crate(
        "issue-21-mod-spans",
        "app",
        &[
            (
                "src/lib.rs",
                "pub mod out_of_line;\npub mod inline_mod {\n    pub fn inner_fn() {}\n}\n",
            ),
            ("src/out_of_line.rs", "use std::fmt;\npub fn sub_fn() {}\n"),
        ],
    );
    let snap = &fixture.snapshot;
    let dir = fixture.root().display().to_string();
    let list = |target: serde_json::Value| {
        let params: ListContentsParams =
            serde_json::from_value(json!({ "target": target })).unwrap();
        list_contents_in_snapshot(&dir, snap, params, list_page(50, false), false)
    };

    // Out-of-line `mod`: bare file resolved_target (bytes) and line span both list sub_fn.
    let by_file = list(json!({ "file": "app/src/out_of_line.rs" })).unwrap();
    let rt = by_file.summary.unwrap().mode_metadata.unwrap()["resolved_target"].clone();
    assert_eq!(rt["file"], "app/src/lib.rs");
    for target in [
        rt,
        json!({ "file": "app/src/lib.rs", "line_start": 1, "line_end": 1 }),
    ] {
        let resp = list(target).unwrap();
        assert_eq!(row_names(&resp), ["app::out_of_line::sub_fn"]);
    }

    // Inline `mod`: header line, full block lines, and byte span all list inner_fn.
    let (_, inline_node) = resolve_navigation_target(
        snap,
        &NavigationTargetParams {
            qualified_name: Some("app::inline_mod".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let (s, e) = inline_node.span.unwrap();
    for target in [
        json!({ "file": "app/src/lib.rs", "line_start": 2, "line_end": 2 }),
        json!({ "file": "app/src/lib.rs", "line_start": 2, "line_end": 4 }),
        json!({ "file": "app/src/lib.rs", "byte_start": s, "byte_end": e }),
    ] {
        let resp = list(target).unwrap();
        assert_eq!(row_names(&resp), ["app::inline_mod::inner_fn"]);
    }

    // Item line inside inline `mod` still resolves to the Item, not the module.
    let (_, fn_node) = resolve_navigation_target(
        snap,
        &NavigationTargetParams {
            file: Some("app/src/lib.rs".into()),
            line_start: Some(3),
            line_end: Some(3),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fn_node.kind, NodeKind::Item);
    assert_eq!(fn_node.qualified_name, "app::inline_mod::inner_fn");

    // Uncovered non-item line in out-of-line file fails closed with updated error wording.
    let err = list(json!({ "file": "app/src/out_of_line.rs", "line_start": 1, "line_end": 1 }))
        .unwrap_err();
    assert_eq!(err.data.unwrap()["kind"], "unresolved_name");
    assert!(
        err.message
            .contains("no graph item or module encloses app/src/out_of_line.rs:")
    );
}

#[test]
fn issue_22_by_signature_and_private_module_rows_emit_visibility() {
    use rmc_tools_discover_model::discover::candidates::fill_row_declarations;
    use rmc_tools_discover_model::discover::response::finalize_response;
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    use serde_json::json;

    let fixture = DeclarationsFixture::single_crate(
        "issue-22-nav-vis",
        "visnav",
        &[
            (
                "src/lib.rs",
                concat!(
                    "mod sub;\n",
                    "mod hidden { pub(super) fn sup_fn() -> u8 { 0 } }\n",
                    "pub mod api {}\n",
                    "pub enum Mode { A }\n",
                    "pub trait T { fn tm(&self); }\n",
                    "pub struct S;\n",
                    "impl T for S { fn tm(&self) {} }\n",
                    "pub fn open_fn() -> u8 { 1 }\n",
                    "pub(crate) fn crate_fn() -> u8 { 2 }\n",
                    "pub(self) fn self_fn() -> u8 { 3 }\n",
                    "pub(in self) fn in_self_fn() -> u8 { 4 }\n",
                    "fn priv_fn() -> u8 { 5 }\n",
                ),
            ),
            ("src/sub.rs", "pub fn sub_fn() -> u8 { 6 }\n"),
        ],
    );
    let snap = &fixture.snapshot;
    let dir = fixture.root().display().to_string();
    let finish = |mut resp: DiscoverResponse| {
        fill_row_declarations(snap, true, &mut resp.candidates);
        finalize_response(&mut resp, std::time::Instant::now());
        resp
    };
    fn row_of<'a>(resp: &'a DiscoverResponse, name: &str) -> &'a DiscoverCandidate {
        resp.candidates
            .iter()
            .find(|c| c.qualified_name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing row `{name}` in {resp:#?}"))
    }

    // `by_signature` preserves visibility across all Rust visibility forms.
    let sig_params: BySignatureParams =
        serde_json::from_value(json!({ "scope": { "crate_name": "visnav" } })).unwrap();
    let sig = finish(
        by_signature_in_snapshot(&dir, snap, sig_params, list_page(50, false), false).unwrap(),
    );
    for (name, expected) in [
        ("visnav::open_fn", "pub"),
        ("visnav::crate_fn", "pub(crate)"),
        ("visnav::hidden::sup_fn", "pub(super)"),
        ("visnav::self_fn", "private"),
        ("visnav::in_self_fn", "private"),
        ("visnav::priv_fn", "private"),
        ("visnav::T::tm", "pub"),
        ("visnav::<S as visnav::T>::tm", "inherited"),
    ] {
        assert_eq!(
            row_of(&sig, name).visibility.as_deref(),
            Some(expected),
            "{name}"
        );
    }

    // `list_contents` emits `"private"` + `"mod <name>"` for private modules.
    let list_params: ListContentsParams =
        serde_json::from_value(json!({ "target": { "qualified_name": "visnav" } })).unwrap();
    let listed = finish(
        list_contents_in_snapshot(&dir, snap, list_params, list_page(50, false), false).unwrap(),
    );
    for (name, vis, sig_str) in [
        ("visnav::sub", "private", "mod sub"),
        ("visnav::hidden", "private", "mod hidden"),
        ("visnav::api", "pub", "pub mod api"),
    ] {
        let row = row_of(&listed, name);
        assert_eq!(row.visibility.as_deref(), Some(vis), "{name}");
        assert_eq!(row.signature, Some(json!(sig_str)), "{name}");
    }

    // `lookup` on an out-of-line private module emits `"private"` + `"mod"`.
    let lookup_params: crate::params::LookupParams =
        serde_json::from_value(json!({ "name": "visnav::sub" })).unwrap();
    let looked = finish(
        lookup_in_snapshot(
            &dir,
            fixture.root(),
            snap,
            true,
            lookup_params,
            list_page(10, false),
            false,
        )
        .unwrap(),
    );
    let sub_row = row_of(&looked, "visnav::sub");
    assert_eq!(sub_row.visibility.as_deref(), Some("private"));
    assert_eq!(sub_row.signature, Some(json!("mod sub")));

    // `pub_only` keeps `pub` variants/trait items and buckets `pub(self)`.
    let pub_params: ListContentsParams = serde_json::from_value(json!({
        "target": { "qualified_name": "visnav" },
        "recursive": true,
        "pub_only": true,
    }))
    .unwrap();
    let pub_only =
        list_contents_in_snapshot(&dir, snap, pub_params, list_page(50, false), false).unwrap();
    let names = row_names(&pub_only);
    assert!(names.contains(&"visnav::Mode::A"), "{names:?}");
    assert!(names.contains(&"visnav::T::tm"), "{names:?}");
    let meta = pub_only.summary.unwrap().mode_metadata.unwrap();
    let removed = &meta["visibility_filter"]["removed_by_visibility"];
    assert_eq!(removed.get("pub(self)"), None, "{removed:#}");
    assert_eq!(removed.get("pub(in self)"), None, "{removed:#}");
    assert_eq!(removed.get("private"), Some(&json!(5)), "{removed:#}");
}
