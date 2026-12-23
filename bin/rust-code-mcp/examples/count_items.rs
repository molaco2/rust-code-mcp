// rmc-boundary: legacy-cargo
use rmc_graph_build::{BuildOptions, build_and_persist};
use rmc_graph_store::{open_current, test_graph_store, test_workspace};

fn main() {
    let workspace = std::env::args().nth(1).unwrap();
    let artifact_root = std::env::args().nth(2).expect("artifact root");
    let store = test_graph_store(
        std::path::Path::new(&artifact_root),
        std::path::Path::new(&workspace),
    )
    .unwrap();
    let t = std::time::Instant::now();
    let r = build_and_persist(
        &test_workspace(std::path::Path::new(&workspace)).unwrap(),
        &store,
        BuildOptions {
            force_rebuild: true,
            ..BuildOptions::legacy_cargo()
        },
    )
    .unwrap();
    let elapsed = t.elapsed();
    println!(
        "build: {:?}  reused={}  nodes={}  bindings={}  usages={}",
        elapsed, r.reused, r.node_count, r.binding_count, r.usage_count
    );

    let snap = open_current(&store).unwrap().unwrap();
    let rtxn = snap.read_txn().unwrap();

    let mut node_counts = std::collections::BTreeMap::new();
    for entry in rtxn.nodes().unwrap() {
        let (_id, node) = entry.unwrap();
        *node_counts
            .entry(format!("{:?}", node.kind))
            .or_insert(0u32) += 1;
    }
    println!("nodes: {:?}", node_counts);

    let mut usage_cat_counts = std::collections::BTreeMap::new();
    for entry in rtxn.usages().unwrap() {
        let (_id, u) = entry.unwrap();
        *usage_cat_counts
            .entry(format!("{:?}", u.category))
            .or_insert(0u32) += 1;
    }
    println!("usages by category: {:?}", usage_cat_counts);
}
