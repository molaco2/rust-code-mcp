//! Read-only probe (missing-derive-types step 2): the time of a workspace-wide lookup miss with
//! the F1 declaration check, on a published snapshot in a store folder.
//!
//! `declarations_miss_probe <workspace> <store> [exact-name]`

use rmc_graph_query::declaration_completeness::DeclarationScope;
use rmc_graph_query::prelude::SnapshotDeclarationCompletenessExt;
use rmc_graph_query::semantic_facts::SemanticReadLimits;
use rmc_graph_store::{GraphStoreRoot, open_current};
use rmc_tools_common::response::ListPage;
use rmc_tools_discover_navigation::discover::declarations::{DeclarationCheck, compilations};
use rmc_tools_discover_navigation::discover::navigation::lookup_in_snapshot;
use rmc_tools_discover_navigation::discover::response::compute_response_status;
use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};
use std::path::PathBuf;
use std::time::Instant;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let workspace = PathBuf::from(args.next().expect("workspace")).canonicalize()?;
    let store = PathBuf::from(args.next().expect("store")).canonicalize()?;
    let exact = args.next();
    let opened = WorkspaceRoot::open(&workspace)?.handle();
    let artifacts = ArtifactRoot::open(&store)?.handle();
    let graph_store = GraphStoreRoot::new(artifacts)?.for_workspace(&opened)?;
    eprintln!("stage: open");
    let snap = open_current(&graph_store)?.expect("the store has no current snapshot");

    eprintln!("stage: compilations");
    let started = Instant::now();
    let crates = compilations(&snap)?;
    let scopes = crates
        .iter()
        .map(|(id, _)| DeclarationScope::Compilation(*id))
        .collect::<Vec<_>>();
    let listed_ms = started.elapsed().as_millis();
    eprintln!("stage: one read of {} compilations", scopes.len());
    let started = Instant::now();
    let check = DeclarationCheck::read(&snap, &scopes);
    let one_read_ms = started.elapsed().as_millis();
    eprintln!("stage: one call per compilation");
    let started = Instant::now();
    let limits = SemanticReadLimits {
        max_rows: 5,
        ..SemanticReadLimits::default()
    };
    for scope in &scopes {
        snap.declaration_completeness(*scope, limits)?;
    }
    let loop_ms = started.elapsed().as_millis();
    println!(
        "compilations={} incomplete={} list_ms={listed_ms} one_read_ms={one_read_ms} one_call_per_compilation_ms={loop_ms}",
        scopes.len(),
        check.not_proved().len()
    );

    let page = ListPage {
        offset: 0,
        limit: 10,
        summary: true,
    };
    let directory = workspace.display().to_string();
    let mut names = vec![("fuzzy", "zz_no_such_name_zz".to_string())];
    if let Some(exact) = exact {
        names.push(("exact", exact));
    }
    for (kind, name) in names {
        let params = rmc_tools_discover_navigation::params::LookupParams {
            name: name.clone(),
            fuzzy: kind == "fuzzy",
            scope: None,
            kind: None,
            min_score: None,
            include_tests: None,
            include_examples: None,
        };
        let started = Instant::now();
        let response = lookup_in_snapshot(&directory, &workspace, &snap, true, params, page, false)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let elapsed = started.elapsed().as_millis();
        let diagnostic = response
            .diagnostics
            .iter()
            .map(|diagnostic| serde_json::to_string(diagnostic).unwrap_or_default())
            .collect::<Vec<_>>();
        println!(
            "{kind} miss `{name}`: status={:?} rows={} total_ms={elapsed}",
            compute_response_status(&response),
            response.candidates.len()
        );
        for line in diagnostic {
            println!("  {line}");
        }
    }
    Ok(())
}
