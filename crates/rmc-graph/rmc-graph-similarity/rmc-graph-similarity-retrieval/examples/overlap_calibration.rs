//! Read-only calibration of the semantic-overlap thresholds of one embedding profile.
//!
//! `cargo run --release -p rmc-graph-similarity-retrieval --example
//! overlap_calibration -- WORKSPACE ARTIFACT_ROOT [BUILT_IN_LOCAL_PROFILE_OR_V2_IDENTITY...]`
//!
//! Built-in local profiles (`local-cpu-small`, `local-gpu-small`, `local-qwen3-4b`,
//! `local-qwen3-8b`) may be passed by name; host-configured custom profiles should pass their
//! stored `emb;v=2;...` identity string directly. For each embedder it reads the vectors that the
//! current snapshot of WORKSPACE stores (no text is rendered, nothing is embedded or written, no
//! provider is called). It prints the cosine distribution of all seed pairs of the default overlap
//! scope (production code, no trivial kinds, no built-in derive output), sample pairs for each
//! score band, and the result counts of `duplicate_pairs` and `families` at candidate thresholds.

use std::collections::HashMap;
use std::path::Path;

use rmc_engine_embeddings::{EmbeddingBackend, OverlapThresholds};
use rmc_graph_model::NodeId;
use rmc_graph_similarity_embeddings::cache::stored_embeddings_for;
use rmc_graph_similarity_retrieval::model::{Purpose, SemanticOverlapOptions};
use rmc_graph_similarity_retrieval::semantic::{
    SemanticOverlapsRun, run_semantic_overlaps_stored, semantic_overlap_seeds,
};
use rmc_graph_store::{OpenedSnapshot, open_current, test_graph_store};

const BANDS: &[(f32, f32)] = &[
    (0.99, 1.01),
    (0.97, 0.99),
    (0.95, 0.97),
    (0.93, 0.95),
    (0.91, 0.93),
    (0.89, 0.91),
    (0.87, 0.89),
    (0.85, 0.87),
    (0.80, 0.85),
];

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let workspace = args.next().expect("WORKSPACE");
    let artifact_root = args.next().expect("ARTIFACT_ROOT");
    let mut profiles: Vec<String> = args.collect();
    if profiles.is_empty() {
        profiles.push("local-cpu-small".to_owned());
    }
    let store = test_graph_store(Path::new(&artifact_root), Path::new(&workspace))?;
    let snap = open_current(&store)?.expect("the workspace has a published snapshot");
    println!("snapshot {}", snap.manifest().graph_id);
    for profile in profiles {
        calibrate(&snap, Path::new(&workspace), &profile)?;
    }
    Ok(())
}

fn resolve_calibration_backend(spec: &str) -> anyhow::Result<EmbeddingBackend> {
    if spec.starts_with("emb;") {
        return Ok(EmbeddingBackend::from_identity(spec)?);
    }
    Ok(EmbeddingBackend::from_profile_name(spec)?)
}

fn calibrate(snap: &OpenedSnapshot, workspace: &Path, profile: &str) -> anyhow::Result<()> {
    let backend = resolve_calibration_backend(profile)?;
    let seeds = semantic_overlap_seeds(snap, &SemanticOverlapOptions::default())?;
    let ids: Vec<NodeId> = seeds.iter().map(|(id, _)| *id).collect();
    let stored = stored_embeddings_for(snap, &ids, &backend)?;
    println!(
        "\n== profile {profile}: {} seeds, {} with stored vectors",
        seeds.len(),
        stored.len()
    );
    if stored.len() < 2 {
        println!("no stored vectors for this profile; nothing to measure");
        return Ok(());
    }
    let names: HashMap<NodeId, &str> = seeds
        .iter()
        .map(|(id, node)| (*id, node.qualified_name.as_str()))
        .collect();
    let mut units: Vec<(NodeId, Vec<Vec<f32>>)> = stored
        .into_iter()
        .map(|(id, units)| {
            (
                id,
                units
                    .into_iter()
                    .map(|unit| unit_vector(unit.vector))
                    .collect(),
            )
        })
        .collect();
    units.sort_by_key(|(id, _)| *id);

    // Histogram of max-over-units cosine for every pair, with 0.001 bins on [-1, 1].
    let mut histogram = vec![0u64; 2001];
    let mut samples: Vec<Vec<(f32, NodeId, NodeId)>> = vec![Vec::new(); BANDS.len()];
    let mut total = 0u64;
    for i in 0..units.len() {
        for j in (i + 1)..units.len() {
            let score = maxp(&units[i].1, &units[j].1);
            total += 1;
            let bin = (((score.clamp(-1.0, 1.0) + 1.0) * 1000.0).round()) as usize;
            histogram[bin] += 1;
            for (band, (low, high)) in BANDS.iter().enumerate() {
                if score >= *low && score < *high && samples[band].len() < 6 {
                    samples[band].push((score, units[i].0, units[j].0));
                }
            }
        }
    }
    println!("pairs: {total}");
    for p in [0.5, 0.9, 0.99, 0.999, 0.9999, 0.99999] {
        println!(
            "  p{:<8} {:.3}",
            p * 100.0,
            percentile(&histogram, total, p)
        );
    }
    for t in [0.80, 0.85, 0.88, 0.90, 0.92, 0.94, 0.95, 0.96, 0.97, 0.98] {
        let above = pairs_at_or_above(&histogram, t);
        println!(
            "  >= {t:.2}: {above:>9} pairs ({:.4}%)",
            above as f64 * 100.0 / total as f64
        );
    }
    for ((low, high), band) in BANDS.iter().zip(&samples) {
        println!("  band [{low:.2}, {high:.2}):");
        for (score, a, b) in band {
            println!(
                "    {score:.3}  {}  <->  {}",
                names.get(a).copied().unwrap_or("?"),
                names.get(b).copied().unwrap_or("?")
            );
        }
    }

    // Result counts of the two purposes at candidate thresholds, with the scan's own rules.
    for duplicate in [930u16, 940, 950, 960, 970] {
        let cutoffs = (850, duplicate, 800);
        let run = stored_scan(snap, workspace, &backend, Purpose::DuplicatePairs, cutoffs)?;
        println!(
            "duplicate_pairs at {:.2}: {} pairs (truncated {})",
            f32::from(duplicate) / 1000.0,
            run.output.total_pair_count,
            run.output.scan_stats.truncated_by_cap
        );
    }
    for (baseline, family) in [
        (850, 800),
        (880, 850),
        (900, 880),
        (920, 900),
        (930, 910),
        (940, 920),
        (940, 930),
        (950, 930),
        (950, 940),
        (960, 950),
    ] {
        let cutoffs = (baseline, 960, family);
        let run = stored_scan(snap, workspace, &backend, Purpose::Families, cutoffs)?;
        let stats = &run.output.scan_stats;
        println!(
            "families at edge {:.2}, floor {:.2}: {} clusters, {} edges, \
             {} threshold matches (edge cap {})",
            f32::from(family) / 1000.0,
            f32::from(baseline) / 1000.0,
            run.output.total_cluster_count,
            stats.emitted_edge_count,
            stats.threshold_match_count,
            stats.truncated_by_emitted_edge_cap
        );
    }
    show_results(snap, workspace, &backend)?;
    Ok(())
}

/// The members of the chosen cutoffs, so that a reader can judge them.
fn show_results(
    snap: &OpenedSnapshot,
    workspace: &Path,
    backend: &EmbeddingBackend,
) -> anyhow::Result<()> {
    let mut profile = backend.profile.clone();
    profile.overlap_thresholds = Some(OverlapThresholds {
        baseline_milli: 940,
        duplicate_milli: 970,
        family_milli: 955,
        similar_to_strong_milli: 930,
    });
    let chosen = EmbeddingBackend::from_profile(profile);
    for purpose in [Purpose::DuplicatePairs, Purpose::Families] {
        let options = SemanticOverlapOptions {
            purpose: Some(purpose),
            max_pairs: Some(200),
            summary: Some(true),
            ..SemanticOverlapOptions::default()
        };
        let run = run_semantic_overlaps_stored(workspace, snap, &chosen, options)?.run;
        println!("\n-- {purpose:?} at the chosen cutoffs");
        for pair in run.output.pairs.iter().flatten().take(30) {
            println!(
                "  {:.3}  {}  <->  {}",
                pair.similarity, pair.a.qualified_name, pair.b.qualified_name
            );
        }
        for cluster in run.output.clusters.iter().flatten() {
            let names: Vec<&str> = cluster
                .members
                .iter()
                .map(|member| member.qualified_name.as_str())
                .collect();
            println!(
                "  [{} | min {:.3}] {}",
                cluster.size,
                cluster.min_similarity,
                names.join(", ")
            );
        }
    }
    Ok(())
}

/// One stored-vector scan of `purpose` with candidate cutoffs `(baseline, duplicate, family)` in
/// thousandths, on a copy of the profile. The cutoffs are not part of the embedding identity, so
/// the stored vectors still match.
fn stored_scan(
    snap: &OpenedSnapshot,
    workspace: &Path,
    backend: &EmbeddingBackend,
    purpose: Purpose,
    (baseline_milli, duplicate_milli, family_milli): (u16, u16, u16),
) -> anyhow::Result<SemanticOverlapsRun> {
    let mut profile = backend.profile.clone();
    profile.overlap_thresholds = Some(OverlapThresholds {
        baseline_milli,
        duplicate_milli,
        family_milli,
        similar_to_strong_milli: family_milli,
    });
    let candidate = EmbeddingBackend::from_profile(profile);
    let options = SemanticOverlapOptions {
        purpose: Some(purpose),
        max_pairs: Some(1),
        summary: Some(true),
        ..SemanticOverlapOptions::default()
    };
    Ok(run_semantic_overlaps_stored(workspace, snap, &candidate, options)?.run)
}

fn unit_vector(mut vector: Vec<f32>) -> Vec<f32> {
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in &mut vector {
            *value /= norm;
        }
    }
    vector
}

fn maxp(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
    let mut best = f32::NEG_INFINITY;
    for x in a {
        for y in b {
            let score: f32 = x.iter().zip(y).map(|(p, q)| p * q).sum();
            best = best.max(score);
        }
    }
    best
}

fn percentile(histogram: &[u64], total: u64, p: f64) -> f32 {
    let target = (total as f64 * p).ceil() as u64;
    let mut seen = 0u64;
    for (bin, count) in histogram.iter().enumerate() {
        seen += count;
        if seen >= target {
            return bin as f32 / 1000.0 - 1.0;
        }
    }
    1.0
}

fn pairs_at_or_above(histogram: &[u64], threshold: f32) -> u64 {
    let start = ((threshold + 1.0) * 1000.0).round() as usize;
    histogram[start.min(histogram.len())..].iter().sum()
}
