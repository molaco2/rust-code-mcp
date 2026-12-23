use std::fs;
use std::path::Path;

use clap::Parser;
use tempfile::TempDir;

use super::{BuildCtx, RequestError, build_request};
use crate::cli::Cli;
use crate::config::load_and_resolve;
use crate::policy::MutationPolicy;
use crate::state::{Extracted, PageContinuation, RefTarget, SessionState};

fn test_dir() -> TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-data");
    fs::create_dir_all(&base).expect("create target/test-data");
    tempfile::tempdir_in(&base).expect("tempdir")
}

fn build_with(
    argv: &[&str],
    cwd: &Path,
    st: &SessionState,
) -> Result<super::ToolRequest, RequestError> {
    let parsed = Cli::try_parse_from(argv).expect("clap parse");
    let cfg = load_and_resolve(&parsed.global, cwd, &|_| None).expect("config");
    let cmd = parsed.command.expect("subcommand");
    let pol = if parsed.global.allow_mutations {
        MutationPolicy::AllowMutations
    } else {
        MutationPolicy::ReadOnly
    };
    let bctx = BuildCtx {
        cfg: &cfg,
        state: st,
        artifact_id: "default",
        cwd,
        now_secs: 100,
    };
    build_request(&cmd, &bctx, pol)
}

fn build(argv: &[&str], cwd: &Path) -> Result<super::ToolRequest, RequestError> {
    let st = SessionState::new(cwd, "default");
    build_with(argv, cwd, &st)
}

#[test]
fn workspace_read_and_search_build_expected_payloads() {
    let tmp = test_dir();
    let req = build(
        &[
            "rmc",
            "workspace",
            "read",
            "src/run.rs:10-20",
            "--no-line-numbers",
        ],
        tmp.path(),
    )
    .expect("read");
    assert_eq!(req.tool, "workspace");
    assert_eq!(req.arguments["action"], "read");
    assert_eq!(req.arguments["range"]["mode"], "lines");
    assert_eq!(req.arguments["range"]["start_line"], 10);
    assert_eq!(req.arguments["line_numbers"], false);

    let s = build(
        &[
            "rmc",
            "workspace",
            "search",
            "Server",
            "src",
            "--regex",
            "-i",
            "--ext",
            "rs",
        ],
        tmp.path(),
    )
    .expect("search");
    assert_eq!(s.arguments["mode"], "regex");
    assert_eq!(s.arguments["case_sensitive"], false);
}

#[test]
fn bare_lookup_derives_fuzzy_while_qualified_and_crate_stay_exact() {
    let tmp = test_dir();
    let bare = build(
        &[
            "rmc",
            "discover",
            "lookup",
            "spawn",
            "--kind",
            "assoc-function",
            "--crate",
            "rmc-cli",
        ],
        tmp.path(),
    )
    .expect("bare lookup");
    let p = &bare.arguments["request"]["params"];
    assert_eq!(p["fuzzy"], true);
    assert_eq!(p["kind"], "assoc_function");
    assert_eq!(p["scope"]["crate_name"], "rmc_cli");
    assert!(bare.derived.contains(&"/request/params/fuzzy".to_owned()));

    let qual = build(
        &["rmc", "discover", "lookup", "rmc_cli::run::run"],
        tmp.path(),
    )
    .expect("qual");
    assert!(qual.arguments["request"]["params"].get("fuzzy").is_none());
}

#[test]
fn by_content_defaults_to_text_and_flattens_filters() {
    let tmp = test_dir();
    let text = build(
        &["rmc", "discover", "by-content", "retry logic"],
        tmp.path(),
    )
    .expect("text");
    assert_eq!(text.arguments["request"]["params"]["kind"], "text");
    assert!(
        text.arguments["request"]["params"]
            .get("embedding_profile")
            .is_none()
    );

    let sem = build(
        &[
            "rmc",
            "discover",
            "by-content",
            "validate flags",
            "--mode",
            "semantic",
            "--crate",
            "rmc-cli",
            "--kinds",
            "function,method",
            "--path-contains",
            "src",
        ],
        tmp.path(),
    )
    .expect("semantic");
    let p = &sem.arguments["request"]["params"];
    assert_eq!(p["kind"], "semantic");
    assert_eq!(p["filters"]["item_kinds"][0], "function");
    assert_eq!(p["filters"]["path_contains"], "src");
    assert_eq!(p["embedding_profile"], "openrouter-voyage-code-4");
}

#[test]
fn observe_depth_enables_call_trees_and_rejects_paging_conflict() {
    let tmp = test_dir();
    let ok = build(
        &[
            "rmc",
            "observe",
            "show-callers",
            "a::b",
            "--depth",
            "2",
            "--crate",
            "rmc-cli",
        ],
        tmp.path(),
    )
    .expect("tree");
    let p = &ok.arguments["request"]["params"];
    assert_eq!(p["depth"], 2);
    assert_eq!(p["include_call_trees"], true);
    assert_eq!(p["caller_crate"], "rmc_cli");

    let err = build(
        &[
            "rmc",
            "observe",
            "show-callers",
            "a::b",
            "--depth",
            "2",
            "-n",
            "5",
        ],
        tmp.path(),
    )
    .unwrap_err();
    assert!(matches!(err, RequestError::InvalidUsage(_)));
}

#[test]
fn cluster_refuses_module_and_codemap_omits_profile_under_no_rerank() {
    let tmp = test_dir();
    let err = build(
        &[
            "rmc",
            "discover",
            "cluster",
            "functions",
            "--module",
            "rmc_cli::run",
        ],
        tmp.path(),
    )
    .unwrap_err();
    assert!(matches!(err, RequestError::InvalidUsage(_)));

    let cm = build(
        &[
            "rmc",
            "build-codemap",
            "how validation works",
            "--outline",
            "-n",
            "20",
        ],
        tmp.path(),
    )
    .expect("codemap");
    assert_eq!(cm.arguments["format"], "outline");
    assert_eq!(cm.arguments["max_nodes"], 20);
    assert!(cm.arguments.get("embedding_profile").is_none());
}

#[test]
fn input_file_and_raw_policy_work_without_defaults() {
    let tmp = test_dir();
    let file = tmp.path().join("req.json");
    fs::write(&file, r#"{"workspace":".","action":"status"}"#).expect("write json");
    let req = build(&["rmc", "workspace", "--input", "req.json"], tmp.path()).expect("input file");
    assert_eq!(req.arguments["action"], "status");
    assert!(req.derived.is_empty());

    let err = build(&["rmc", "raw", "act", "--json", "{}"], tmp.path()).unwrap_err();
    assert!(matches!(err, RequestError::Policy(_)));
}

#[test]
fn refs_and_next_resolve_across_workspace_observe_codemap_and_discover() {
    let tmp = test_dir();
    let mut st = SessionState::new(tmp.path(), "default");
    let ext = Extracted {
        rows: vec![RefTarget {
            qualified_name: Some("rmc_cli::run::run".into()),
            file: Some("src/run.rs".into()),
            line_start: Some(5),
            line_end: Some(15),
            ..RefTarget::default()
        }],
        next_page: Some(PageContinuation::ObserveCursor {
            lens: "show_callers".into(),
            cursor: "cur-obs".into(),
        }),
        ..Extracted::default()
    };
    st.record_call("discover", &ext, 90);

    let read = build_with(&["rmc", "workspace", "read", "@1"], tmp.path(), &st).expect("read @1");
    assert_eq!(read.arguments["path"], "src/run.rs");
    assert_eq!(read.arguments["range"]["start_line"], 5);

    let obs = build_with(&["rmc", "observe", "show-body", "@1"], tmp.path(), &st).expect("body @1");
    assert_eq!(
        obs.arguments["request"]["params"]["qualified_name"],
        "rmc_cli::run::run"
    );

    let cm =
        build_with(&["rmc", "build-codemap", "--seed", "@1"], tmp.path(), &st).expect("seed @1");
    assert_eq!(cm.arguments["seed_qualified_names"][0], "rmc_cli::run::run");

    let next = build_with(&["rmc", "observe", "--next"], tmp.path(), &st).expect("obs next");
    assert_eq!(next.arguments["request"]["params"]["cursor"], "cur-obs");
}

#[test]
fn remaining_discover_modes_and_workspace_reset_all_serialize_cleanly() {
    let tmp = test_dir();
    let reset = build(&["rmc", "workspace", "reset", "all"], tmp.path()).expect("reset all");
    assert_eq!(reset.arguments["scope"], "all");
    assert!(reset.arguments.get("workspace").is_none());

    let ov = build(
        &[
            "rmc",
            "--embedding-profile",
            "local-cpu",
            "discover",
            "workspace-overview",
            "--profile",
            "all",
            "--targets",
            "lib,bin",
            "--full",
            "--metrics",
            "--readiness",
        ],
        tmp.path(),
    )
    .expect("overview");
    let ovp = &ov.arguments["request"]["params"];
    assert_eq!(ovp["profile"], "all");
    assert_eq!(ovp["detail"], "full");
    assert_eq!(ovp["include_target_kinds"][1], "bin");
    assert_eq!(ovp["embedding_profile"], "local-cpu-small");

    let sim = build(
        &[
            "rmc",
            "discover",
            "similar-to",
            "src/run.rs:10-20",
            "--threshold",
            "88%",
            "-n",
            "10",
            "--max-results",
            "50",
        ],
        tmp.path(),
    )
    .expect("similar-to");
    assert_eq!(sim.arguments["limit"], 10);
    assert_eq!(sim.arguments["request"]["params"]["max_results"], 50);
    assert_eq!(
        sim.arguments["request"]["params"]["anchor"]["line_start"],
        10
    );

    let sum = build(
        &[
            "rmc",
            "discover",
            "structural-summary",
            "forbidden-dependencies",
            "--rule",
            "rmc-tools-* -> rmc-server",
        ],
        tmp.path(),
    )
    .expect("summary");
    assert_eq!(
        sum.arguments["request"]["params"]["role"],
        "forbidden_dependencies"
    );
    assert_eq!(
        sum.arguments["request"]["params"]["rules"][0]["consumer"],
        "rmc_tools_*"
    );

    assert!(
        build(
            &[
                "rmc",
                "discover",
                "structural-summary",
                "crate-edges",
                "--crate",
                "a",
                "--crates",
                "b,c",
            ],
            tmp.path(),
        )
        .is_err()
    );
    assert!(
        build(
            &["rmc", "discover", "by-signature", "--takes", "Path"],
            tmp.path()
        )
        .is_err()
    );

    let lc = build(
        &[
            "rmc",
            "discover",
            "list-contents",
            "src/run.rs",
            "--outline",
            "--pub-only",
            "-n",
            "15",
        ],
        tmp.path(),
    )
    .expect("list-contents");
    assert_eq!(lc.arguments["limit"], 15);
    assert_eq!(lc.arguments["request"]["params"]["format"], "outline");
    assert_eq!(
        lc.arguments["request"]["params"]["target"]["file"],
        "src/run.rs"
    );
}

#[test]
fn observe_follow_trail_and_shared_flags_after_lens_serialize() {
    let tmp = test_dir();
    let req = build(
        &[
            "rmc",
            "observe",
            "follow-trail",
            "id:deadbeef",
            "--step",
            "show-body",
            "--step",
            "references:by-module",
            "--detail",
            "inspect",
            "--trail-limit",
            "12",
            "-n",
            "20",
        ],
        tmp.path(),
    )
    .expect("trail");
    let p = &req.arguments["request"]["params"];
    assert_eq!(p["node_id"], "deadbeef");
    assert_eq!(p["detail"], "inspect");
    assert_eq!(p["trail_limit"], 12);
    assert_eq!(p["limit"], 20);
    assert_eq!(p["steps"][1]["group_by_module"], true);
}
