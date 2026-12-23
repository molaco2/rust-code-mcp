//! Read-only probe of the role-aware workspace aggregates on one published snapshot.
//!
//! `cargo run --release -p rmc-tools-discover-structure --example workspace_roles_probe --
//! WORKSPACE ARTIFACT_ROOT [CONSUMER:PRODUCER...]`
//!
//! It opens the current snapshot of WORKSPACE (nothing is built or written) and prints:
//! - the graph's per-compilation crate edges for the named pairs, with the kind of each
//!   compilation (the cause of the duplicate `crate_edges` rows);
//! - the graph's aggregate counts (crate edges, name collisions, dead pub);
//! - the role-aware counts with the production filter, with `include_tests`, and with every role.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use rmc_graph_model::{BindingKind, NodeId, NodeKind};
use rmc_graph_query::prelude::{SnapshotCratesExt, SnapshotOverlapsExt, SnapshotSurfaceExt};
use rmc_graph_roles::{RoleFilter, RoleMap};
use rmc_graph_store::{open_current, test_graph_store};
use rmc_tools_discover_structure::workspace_roles::{RoleContext, RoleEdges, RoleMetrics};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let workspace = args.next().expect("WORKSPACE");
    let artifact_root = args.next().expect("ARTIFACT_ROOT");
    let mut pairs: Vec<(String, String)> = args
        .map(|pair| {
            let (consumer, producer) = pair.split_once(':').expect("CONSUMER:PRODUCER");
            (consumer.to_owned(), producer.to_owned())
        })
        .collect();
    if pairs.is_empty() {
        for (consumer, producer) in [
            ("agent", "provider"),
            ("coord_tools", "tools"),
            ("coding_agent", "ui_protocol"),
            ("store", "domain"),
        ] {
            pairs.push((consumer.to_owned(), producer.to_owned()));
        }
    }
    let store = test_graph_store(Path::new(&artifact_root), Path::new(&workspace))?;
    let snap = open_current(&store)?.expect("the workspace has a published snapshot");
    println!("snapshot {}", snap.manifest().graph_id);

    let started = Instant::now();
    let roles = RoleMap::for_snapshot(&snap)?;
    println!("role map: {} ms", started.elapsed().as_millis());
    per_compilation_edges(&snap, &roles, &pairs)?;

    // The graph's aggregates, one row for each compilation.
    let raw_edges = snap.crate_edges()?;
    let distinct: HashSet<(&str, &str)> = raw_edges
        .iter()
        .map(|edge| (edge.consumer_crate.as_str(), edge.producer_crate.as_str()))
        .collect();
    println!(
        "\n== graph crate_edges: {} rows, {} distinct name pairs, {} import refs, {} usage refs",
        raw_edges.len(),
        distinct.len(),
        raw_edges.iter().map(|e| e.total_refs_via_imports).sum::<usize>(),
        raw_edges.iter().map(|e| e.total_refs_via_usages).sum::<usize>()
    );
    let raw_overlaps = snap.overlaps()?;
    println!(
        "== graph name_collisions: {} cross-crate, {} module shadows, {} within-crate, {} common fn names",
        raw_overlaps.cross_crate_type_collisions.len(),
        raw_overlaps.module_shadows.len(),
        raw_overlaps.within_crate_type_duplicates.len(),
        raw_overlaps.common_fn_names.len()
    );
    let started = Instant::now();
    let raw_dead = snap.dead_pub_report()?;
    println!(
        "== graph dead_pub_report: {} rows, {} findings ({} ms)",
        raw_dead.len(),
        raw_dead.iter().map(|krate| krate.findings.len()).sum::<usize>(),
        started.elapsed().as_millis()
    );

    unknown_usage_sites(&snap, &roles)?;

    let started = Instant::now();
    let context = RoleContext::new(&snap)?;
    println!(
        "\nrole context: {} crates, {} merged cfg(test) copies ({} ms)",
        context.crates.len(),
        context.test_copies,
        started.elapsed().as_millis()
    );
    for (label, filter) in [
        ("production", RoleFilter::PRODUCTION),
        (
            "include_tests",
            RoleFilter {
                include_tests: true,
                include_examples: false,
            },
        ),
        ("all roles", RoleFilter::ALL),
    ] {
        let started = Instant::now();
        let edges = context.edges(&snap, filter)?;
        let edge_ms = started.elapsed().as_millis();
        let metrics = context.metrics(filter, &edges);
        report_edges(label, &edges, edge_ms);
        report_metrics(&metrics);
        let overlaps = context.overlaps(filter);
        println!(
            "  name_collisions: {} cross-crate, {} module shadows, {} within-crate, {} common fn names; excluded {:?}; unknown {}",
            overlaps.cross_crate_type_collisions.len(),
            overlaps.module_shadows.len(),
            overlaps.within_crate_type_duplicates.len(),
            overlaps.common_fn_names.len(),
            overlaps.excluded_by_role,
            overlaps.unknown_role_items
        );
        let names: Vec<&str> = overlaps
            .cross_crate_type_collisions
            .iter()
            .map(|collision| collision.name.as_str())
            .take(20)
            .collect();
        println!("    first collisions: {names:?}");
        let dead = context.dead_pub(filter, &raw_dead);
        println!(
            "  dead_pub_report: {} crate rows, {} findings; excluded {:?}; unknown {}",
            dead.crates.len(),
            dead.crates.iter().map(|krate| krate.findings.len()).sum::<usize>(),
            dead.excluded_by_role,
            dead.unknown_role_items
        );
    }
    Ok(())
}

/// The graph's own crate-edge rule, but keyed by compilation and labeled with its kind.
fn per_compilation_edges(
    snap: &rmc_graph_store::OpenedSnapshot,
    roles: &RoleMap,
    pairs: &[(String, String)],
) -> anyhow::Result<()> {
    let rtxn = snap.read_txn()?;
    let mut crate_of: HashMap<NodeId, NodeId> = HashMap::new();
    let mut name: HashMap<NodeId, String> = HashMap::new();
    for row in rtxn.nodes()? {
        let (id, node) = row?;
        if node.kind == NodeKind::Crate {
            name.insert(id, node.qualified_name.clone());
        }
        if let Some(krate) = node.crate_id {
            crate_of.insert(id, krate);
        }
    }
    // (consumer compilation, producer compilation) → (imports, usages)
    let mut counts: BTreeMap<(NodeId, NodeId), (usize, usize)> = BTreeMap::new();
    for row in rtxn.bindings()? {
        let (_, binding) = row?;
        if binding.kind == BindingKind::Declared {
            continue;
        }
        if let (Some(c), Some(p)) = (crate_of.get(&binding.from_module), crate_of.get(&binding.target))
            && c != p
        {
            counts.entry((*c, *p)).or_default().0 += 1;
        }
    }
    for row in rtxn.usages()? {
        let (_, usage) = row?;
        if let (Some(c), Some(p)) = (crate_of.get(&usage.consumer_module), crate_of.get(&usage.target))
            && c != p
        {
            counts.entry((*c, *p)).or_default().1 += 1;
        }
    }
    println!("\n== per-compilation edges of the named pairs (graph rule)");
    for (consumer, producer) in pairs {
        for ((c, p), (imports, usages)) in &counts {
            if name.get(c) != Some(consumer) || name.get(p) != Some(producer) {
                continue;
            }
            let kind = |id: &NodeId| {
                roles
                    .compilation(*id)
                    .map(|facts| format!("{:?}", facts.kind))
                    .unwrap_or_else(|| "?".to_owned())
            };
            println!(
                "  {consumer} [{}] -> {producer} [{}]: {imports} imports, {usages} usages",
                kind(c),
                kind(p)
            );
        }
    }
    Ok(())
}

/// The cross-crate usage sites whose role is unknown, with the facts that decided it.
fn unknown_usage_sites(
    snap: &rmc_graph_store::OpenedSnapshot,
    roles: &RoleMap,
) -> anyhow::Result<()> {
    let rtxn = snap.read_txn()?;
    let mut crate_of: HashMap<NodeId, NodeId> = HashMap::new();
    for row in rtxn.nodes()? {
        let (id, node) = row?;
        if let Some(krate) = node.crate_id {
            crate_of.insert(id, krate);
        }
    }
    let mut sites: BTreeMap<(String, u32, u32, NodeId), Vec<NodeId>> = BTreeMap::new();
    for row in rtxn.usages()? {
        let (_, usage) = row?;
        let (Some(c), Some(p)) = (crate_of.get(&usage.consumer_module), crate_of.get(&usage.target))
        else {
            continue;
        };
        if roles.base_compilation(*c) == roles.base_compilation(*p) {
            continue;
        }
        sites
            .entry((usage.file, usage.start, usage.end, roles.representative(usage.target)))
            .or_default()
            .push(*c);
    }
    let mut gaps = rmc_graph_roles::CfgGaps::new(snap, roles)?;
    println!("\n== usage sites of unknown role (first 15)");
    let mut shown = 0;
    for ((file, start, end, _), copies) in &sites {
        let container = roles.role_of_span(file, (*start, *end));
        let mut covered = false;
        let role = roles.site_role(container, copies.iter().copied(), || {
            covered = gaps.covers(file, Some((*start, *end)));
            covered
        });
        if role != rmc_graph_roles::CodeRole::Unknown {
            continue;
        }
        shown += 1;
        if shown > 15 {
            continue;
        }
        let kinds: Vec<String> = copies
            .iter()
            .map(|c| {
                roles
                    .compilation(*c)
                    .map(|facts| format!("{:?}", facts.kind))
                    .unwrap_or_default()
            })
            .collect();
        println!(
            "  {file}:{start}-{end} container {container:?} copies {kinds:?} cfg gap {covered}"
        );
    }
    println!("  total usage sites of unknown role: {shown}");
    Ok(())
}

fn report_edges(label: &str, edges: &RoleEdges, edge_ms: u128) {
    let imports: usize = edges.edges.iter().map(|e| e.edge.total_refs_via_imports).sum();
    let usages: usize = edges.edges.iter().map(|e| e.edge.total_refs_via_usages).sum();
    println!(
        "\n== {label}: crate_edges {} rows, {imports} import refs, {usages} usage refs, {} symbols; excluded sites {:?}; unknown sites {} ({edge_ms} ms)",
        edges.edges.len(),
        edges.edges.iter().map(|e| e.edge.unique_symbols).sum::<usize>(),
        edges.excluded_by_role,
        edges.unknown_role_refs
    );
    let mut sorted: Vec<_> = edges.edges.iter().collect();
    sorted.sort_by_key(|edge| {
        std::cmp::Reverse(edge.edge.total_refs_via_imports + edge.edge.total_refs_via_usages)
    });
    for edge in sorted.iter().take(8) {
        println!(
            "  {} ({}) -> {}: {} imports, {} usages, {} symbols, roles {:?}",
            edge.consumer.name,
            edge.consumer.target_kind,
            edge.producer.name,
            edge.edge.total_refs_via_imports,
            edge.edge.total_refs_via_usages,
            edge.edge.unique_symbols,
            edge.refs_by_role
        );
    }
    let phantom = edges
        .edges
        .iter()
        .filter(|edge| edge.edge.total_refs_via_usages == 0 && edge.edge.total_refs_via_imports == 1)
        .count();
    println!("  rows with 1 import and 0 usages: {phantom}");
}

fn report_metrics(metrics: &RoleMetrics) {
    let afferent = |name: &str| {
        metrics
            .metrics
            .iter()
            .filter(|row| row.krate.name == name)
            .map(|row| format!("{}:{}", row.krate.target_kind, row.metric.afferent))
            .collect::<Vec<_>>()
            .join(",")
    };
    println!(
        "  crate_metrics: {} rows, {} items, {} modules; afferent domain {} tools {} agent {}; excluded items {:?}; excluded crates {:?}; unknown items {}",
        metrics.metrics.len(),
        metrics.items,
        metrics.modules,
        afferent("domain"),
        afferent("tools"),
        afferent("agent"),
        metrics.excluded_by_role,
        metrics.excluded_crates_by_role,
        metrics.unknown_role_items
    );
    let mut ranked: Vec<_> = metrics.metrics.iter().collect();
    ranked.sort_by_key(|row| {
        (
            std::cmp::Reverse(row.metric.afferent + row.metric.efferent),
            row.krate.name.clone(),
        )
    });
    let ranking: Vec<String> = ranked
        .iter()
        .take(10)
        .map(|row| {
            format!(
                "{}({}+{})",
                row.krate.name, row.metric.afferent, row.metric.efferent
            )
        })
        .collect();
    println!("    centrality: {}", ranking.join(" "));
}
