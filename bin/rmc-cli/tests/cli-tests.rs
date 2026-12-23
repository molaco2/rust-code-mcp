use std::path::PathBuf;

use clap::{CommandFactory, Parser};

use super::{
    Cli, CodemapFormat, CompletionCmd, DetailLevel, DiscoverCmd, ObserveCmd, SearchMode, ToolCmd,
    WorkspaceCmd,
};

#[test]
fn global_flags_work_before_and_after_subcommands() {
    let before = Cli::try_parse_from([
        "rmc",
        "--dry-run",
        "-w",
        "bin/rmc-cli",
        "discover",
        "lookup",
        "spawn",
    ])
    .expect("global flags before");
    let after = Cli::try_parse_from([
        "rmc",
        "discover",
        "lookup",
        "spawn",
        "--dry-run",
        "-w",
        "bin/rmc-cli",
    ])
    .expect("global flags after");
    assert!(before.global.dry_run && after.global.dry_run);
    assert_eq!(before.global.workspace, Some(PathBuf::from("bin/rmc-cli")));
    assert_eq!(before.global.workspace, after.global.workspace);
}

#[test]
fn snake_case_aliases_and_kebab_case_parse_identically() {
    let k = Cli::try_parse_from(["rmc", "discover", "by-content", "retry", "--mode", "hybrid"])
        .expect("kebab");
    let s = Cli::try_parse_from(["rmc", "discover", "by_content", "retry", "--mode", "hybrid"])
        .expect("snake");
    for parsed in [k, s] {
        match parsed.command {
            Some(ToolCmd::Discover(d)) => match d.mode {
                Some(DiscoverCmd::ByContent { query, mode, .. }) => {
                    assert_eq!(query, "retry");
                    assert_eq!(mode, Some(SearchMode::Hybrid));
                }
                other => panic!("unexpected discover mode: {other:?}"),
            },
            other => panic!("unexpected command: {other:?}"),
        }
    }
}

#[test]
fn comma_delimited_lists_and_bare_booleans_parse_cleanly() {
    let parsed = Cli::try_parse_from([
        "rmc",
        "workspace",
        "files",
        "bin",
        "--ext",
        "rs,toml",
        "--files",
        "--full",
        "-n",
        "20",
    ])
    .expect("workspace files");
    match parsed.command {
        Some(ToolCmd::Workspace(w)) => match w.action {
            Some(WorkspaceCmd::Files {
                list, files, full, ..
            }) => {
                assert_eq!(list.extensions, vec!["rs", "toml"]);
                assert!(files && full);
                assert_eq!(list.limit, Some(20));
            }
            other => panic!("unexpected action: {other:?}"),
        },
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn embedding_profile_does_not_collide_with_overview_profile() {
    let parsed = Cli::try_parse_from([
        "rmc",
        "--embedding-profile",
        "voyage",
        "discover",
        "workspace-overview",
        "--profile",
        "all",
        "--targets",
        "lib,bin",
        "--metrics",
    ])
    .expect("no profile collision");
    assert_eq!(parsed.global.embedding_profile.as_deref(), Some("voyage"));
    match parsed.command {
        Some(ToolCmd::Discover(d)) => match d.mode {
            Some(DiscoverCmd::WorkspaceOverview {
                profile,
                target_kinds,
                metrics,
                ..
            }) => {
                assert_eq!(profile.as_deref(), Some("all"));
                assert_eq!(target_kinds, vec!["lib", "bin"]);
                assert!(metrics);
            }
            other => panic!("unexpected mode: {other:?}"),
        },
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn observe_codemap_raw_and_completion_parse() {
    let obs = Cli::try_parse_from([
        "rmc",
        "observe",
        "--detail",
        "inspect",
        "show-callers",
        "a::b",
        "--depth",
        "2",
    ])
    .expect("observe");
    match obs.command {
        Some(ToolCmd::Observe(o)) => {
            assert_eq!(o.shared.detail, Some(DetailLevel::Inspect));
            assert!(matches!(
                o.lens,
                Some(ObserveCmd::ShowCallers { depth: Some(2), .. })
            ));
        }
        other => panic!("unexpected: {other:?}"),
    }
    let cm = Cli::try_parse_from(["rmc", "build-codemap", "auth flow", "--format", "mermaid"])
        .expect("codemap");
    match cm.command {
        Some(ToolCmd::BuildCodemap(b)) => assert_eq!(b.format, Some(CodemapFormat::Mermaid)),
        other => panic!("unexpected: {other:?}"),
    }
    let comp = Cli::try_parse_from(["rmc", "completion", "zsh"]).expect("completion");
    assert!(matches!(
        comp.command,
        Some(ToolCmd::Completion {
            kind: CompletionCmd::Zsh
        })
    ));
}

#[test]
fn conflicting_flags_and_progressive_short_help_behave_as_designed() {
    assert!(Cli::try_parse_from(["rmc", "--raw", "--dry-run", "repl"]).is_err());
    assert!(Cli::try_parse_from(["rmc", "--raw", "--plain", "repl"]).is_err());
    assert!(Cli::try_parse_from(["rmc", "--no-state", "--session", "s1", "repl"]).is_err());
    let mut cmd = Cli::command();
    let short_help = cmd.render_help().to_string();
    let long_help = cmd.render_long_help().to_string();
    assert!(!short_help.contains("--allow-mutations"));
    assert!(long_help.contains("--allow-mutations"));
}

fn parse_line(cmd: &str) -> Cli {
    Cli::try_parse_from(cmd.split_whitespace()).unwrap_or_else(|e| panic!("{cmd}: {e}"))
}

#[test]
fn all_workspace_actions_and_double_dash_separator_parse() {
    for line in [
        "rmc workspace files src --dirs --depth 2",
        "rmc workspace read Cargo.toml --lines 1-10",
        "rmc workspace read Cargo.toml --bytes 0:64 --utf8 lossy",
        "rmc workspace search -- -h bin/rmc-cli",
        "rmc workspace instructions bin/rmc-cli",
        "rmc workspace status --full",
        "rmc workspace prepare hypergraph --embed --force",
        "rmc workspace reset search-cache",
    ] {
        assert!(matches!(
            parse_line(line).command,
            Some(ToolCmd::Workspace(_))
        ));
    }
    assert!(Cli::try_parse_from(["rmc", "workspace", "files", "--files", "--dirs"]).is_err());
    assert!(
        Cli::try_parse_from([
            "rmc",
            "workspace",
            "read",
            "a.rs",
            "--lines",
            "1",
            "--bytes",
            "0:4"
        ])
        .is_err()
    );
}

#[test]
fn all_ten_discover_modes_and_global_discover_flags_parse() {
    for line in [
        "rmc discover workspace-overview --full --readiness --tests",
        "rmc discover lookup spawn --fuzzy --kind assoc-function -n 5",
        "rmc discover by-content retry --mode literal --crate rmc-cli -n 10",
        "rmc discover similar-to @1 --threshold 85% --estimate -n 10",
        "rmc discover cluster functions --purpose duplicate-pairs --output-mode pairs",
        "rmc discover by-signature --crate rmc-cli --takes Path --returns Result --async",
        "rmc discover by-attribute must_use --crate rmc-cli --include-docs",
        "rmc discover structural dead-pub --crate rmc-cli --pub-only --patterns unwrap,expect",
        "rmc discover structural-summary crate-edges --crates rmc-cli,rmc-server --include-symbols",
        "rmc discover list-contents src/run.rs --outline --recursive --depth 2",
        "rmc discover lookup spawn --summary --coverage --allow-stale --offset 5 -n 10",
        "rmc discover --next --from-save runs/001-discover.json",
    ] {
        assert!(matches!(
            parse_line(line).command,
            Some(ToolCmd::Discover(_))
        ));
    }
    assert!(Cli::try_parse_from(["rmc", "discover", "lookup", "x", "--fuzzy", "--exact"]).is_err());
}

#[test]
fn all_five_observe_lenses_accept_shared_flags_after_lens() {
    for line in [
        "rmc observe goto @1 --detail overview --ids short --budget 8000",
        "rmc observe zoom in rmc_cli::run --body-line-limit 64",
        "rmc observe show-body @last --line-offset 0 --line-limit 40",
        "rmc observe show-callers @last --list callees -n 10 --tests --examples",
        "rmc observe follow-trail a::b --step show-body --step call-tree:2 --trail-limit 12",
        "rmc observe --next",
    ] {
        assert!(matches!(
            parse_line(line).command,
            Some(ToolCmd::Observe(_))
        ));
    }
}

#[test]
fn snake_case_tool_and_lens_aliases_and_codemap_conflicts_work() {
    for line in [
        "rmc build_codemap --seed @1 --snippets -n 25 --depth 2",
        "rmc tool_schema observe",
        "rmc observe show_body a::b",
        "rmc observe show_callers a::b",
        "rmc observe follow_trail a::b --step zoom_out",
        "rmc discover workspace_overview",
        "rmc discover similar_to @1",
        "rmc discover by_signature --crate c",
        "rmc discover by_attribute must_use --crate c",
        "rmc discover structural_summary crate_metrics",
        "rmc discover list_contents src/lib.rs",
        "rmc completion refs",
        "rmc raw workspace --json {}",
    ] {
        let _ = parse_line(line);
    }
    assert!(Cli::try_parse_from(["rmc", "build-codemap", "q", "--outline", "--mermaid"]).is_err());
    assert!(
        Cli::try_parse_from([
            "rmc",
            "--embedding-profile",
            "voyage",
            "--no-embedding-profile",
            "repl",
        ])
        .is_err()
    );
}

#[test]
fn bare_invocation_parses_no_subcommand_and_debug_asserts_cli_tree() {
    let bare = Cli::try_parse_from(["rmc"]).expect("bare invocation");
    assert!(bare.command.is_none());
    Cli::command().debug_assert();
}

#[test]
fn progressive_short_vs_long_help_hides_advanced_flags_across_tools() {
    let root = Cli::command();
    for (sub_name, hidden_flag) in [
        ("workspace", "--json"),
        ("discover", "--cursor"),
        ("observe", "--known-map-pane-key"),
        ("build-codemap", "--allow-full-embed"),
    ] {
        let mut sub = root
            .find_subcommand(sub_name)
            .unwrap_or_else(|| panic!("missing subcommand {sub_name}"))
            .clone();
        let short_h = sub.render_help().to_string();
        let long_h = sub.render_long_help().to_string();
        assert!(
            !short_h.contains(hidden_flag),
            "{sub_name} short help leaked {hidden_flag}"
        );
        assert!(
            long_h.contains(hidden_flag),
            "{sub_name} long help missing {hidden_flag}"
        );
    }
    assert!(
        Cli::try_parse_from(["rmc", "workspace", "--json", "{}", "--input", "req.json",]).is_err()
    );
    assert!(
        Cli::try_parse_from([
            "rmc",
            "--no-state",
            "--persist-queries",
            "workspace",
            "status",
        ])
        .is_err()
    );
}
