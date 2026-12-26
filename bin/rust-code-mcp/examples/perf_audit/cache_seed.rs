// rmc-boundary: test-tooling
//! Read-only cached embedding seeding (`$0` spend, zero mutations to source cache).
//!
//! Copies only a pre-existing `embeddings.redb` file from `--seed-cache-from`
//! into the throwaway `--artifact-root`, carries matching input-hash vectors into
//! the newly built schema-46 snapshot, and writes a local offline query vector so
//! `similar_to`, `cluster`, `by_content(semantic|hybrid)`, and
//! `build_codemap(cached_only)` run live without any provider network calls.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_similarity::QueryVectorCache;
use rmc_server::mcp::{ArtifactQueryVectors, ArtifactRoot, RuntimeState, load_host_embedding_profiles};

use crate::proc_metrics::SeedSummary;

/// Carry cached embeddings read-only from `seed_dir` into `isolated_root`.
pub fn seed_cached_embeddings(
    seed_dir: &Path,
    isolated_root: &Path,
    workspace: &Path,
    seeded_query: &str,
) -> Result<SeedSummary> {
    let mut summary = SeedSummary {
        enabled: true,
        source_dir: Some(seed_dir.display().to_string()),
        ..SeedSummary::default()
    };

    let Some(ws_key) = detect_single_workspace_key(isolated_root)? else {
        summary.note = Some("no workspace snapshot found under isolated artifact root".to_owned());
        return Ok(summary);
    };
    summary.workspace_key = Some(ws_key.clone());

    let Some((old_graph_id, src_embeddings)) = find_seed_embeddings_db(seed_dir, &ws_key)? else {
        summary.note = Some(format!(
            "no pre-existing embeddings.redb for workspace key {ws_key} in seed cache"
        ));
        return Ok(summary);
    };

    let dst_dir = isolated_root
        .join("graphs")
        .join("v1")
        .join(&ws_key)
        .join("snapshots")
        .join(&old_graph_id);
    fs::create_dir_all(&dst_dir)?;
    let dst_embeddings = dst_dir.join("embeddings.redb");
    if !dst_embeddings.exists() {
        fs::copy(&src_embeddings, &dst_embeddings).with_context(|| {
            format!(
                "copy read-only embeddings cache from {} to {}",
                src_embeddings.display(),
                dst_embeddings.display()
            )
        })?;
    }

    let artifact_root = ArtifactRoot::open(isolated_root)
        .map_err(|err| anyhow::anyhow!("open isolated artifact root for seeding: {err}"))?;
    let registry = load_host_embedding_profiles(None, &|k| env::var(k).ok())
        .map_err(|err| anyhow::anyhow!("load host embedding profiles for seeding: {err}"))?;
    let runtime = RuntimeState::standalone(artifact_root)
        .map_err(|err| anyhow::anyhow!("create standalone runtime for seeding: {err}"))?
        .with_profile_registry(Arc::new(registry));
    let admitted = runtime
        .admit_workspace(workspace)
        .map_err(|err| anyhow::anyhow!("admit workspace for seeding: {err}"))?;

    let mut candidate_identities = BTreeSet::new();
    for profile_name in runtime.profile_registry().accepted_names() {
        if let Ok(profile) = runtime.profile_registry().resolve(profile_name) {
            candidate_identities.insert(EmbeddingBackend::from_profile(profile).identity());
        }
    }

    let reports =
        runtime.carry_embeddings_after_publish(&admitted, &candidate_identities, &|| false);
    let best = reports
        .into_iter()
        .filter(|report| report.carried_over_units + report.cached_units > 0)
        .max_by_key(|report| report.carried_over_units + report.cached_units);

    let Some(report) = best else {
        summary.note = Some(
            "seed embeddings.redb had 0 matching units for configured or built-in profiles"
                .to_owned(),
        );
        return Ok(summary);
    };

    let profile_name = report
        .embedding_profile
        .clone()
        .unwrap_or_else(|| "local-cpu-small".to_owned());
    summary.profile = Some(profile_name.clone());
    summary.carried_units = report.carried_over_units + report.cached_units;
    summary.missing_units = report.missing_units;

    if let Ok(profile) = runtime.profile_registry().resolve(&profile_name) {
        let backend = EmbeddingBackend::from_profile(profile);
        let query_cache = ArtifactQueryVectors::new(runtime.artifact_root().clone());
        let unit_vec = deterministic_unit_vector(backend.dim());
        query_cache.store(&backend.identity(), seeded_query, &unit_vec);
        summary.query_vector_seeded = query_cache
            .load(&backend.identity(), seeded_query)
            .is_some();
    }

    summary.note = Some(format!(
        "carried {} cached item embedding units ({} missing) for `{profile_name}` at $0 spend",
        summary.carried_units, summary.missing_units
    ));
    Ok(summary)
}

fn detect_single_workspace_key(isolated_root: &Path) -> Result<Option<String>> {
    let graphs_v1 = isolated_root.join("graphs").join("v1");
    if !graphs_v1.is_dir() {
        return Ok(None);
    }
    for entry in fs::read_dir(&graphs_v1)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(name) = entry.file_name().to_str()
            && name.len() == 64
        {
            return Ok(Some(name.to_owned()));
        }
    }
    Ok(None)
}

fn find_seed_embeddings_db(seed_dir: &Path, ws_key: &str) -> Result<Option<(String, PathBuf)>> {
    let ws_dir = seed_dir.join("graphs").join("v1").join(ws_key);
    let current_file = ws_dir.join("CURRENT");
    if !current_file.is_file() {
        return Ok(None);
    }
    let current_id = fs::read_to_string(&current_file)?.trim().to_owned();
    let candidate = ws_dir
        .join("snapshots")
        .join(&current_id)
        .join("embeddings.redb");
    if candidate.is_file() && fs::metadata(&candidate)?.len() > 0 {
        return Ok(Some((current_id, candidate)));
    }
    Ok(None)
}

fn deterministic_unit_vector(dim: usize) -> Vec<f32> {
    let dim = dim.max(1);
    let val = 1.0_f32 / (dim as f32).sqrt();
    vec![val; dim]
}

/// Refuse unsafe `--artifact-root` paths before clearing or creating the isolated root.
pub fn validate_artifact_root(
    artifact_root: &Path,
    workspace: &Path,
    seed_cache_from: Option<&Path>,
) -> Result<()> {
    let abs_root = normalize_abs(artifact_root)?;
    if abs_root == Path::new("/") || abs_root.as_os_str().is_empty() {
        bail!(
            "refusing unsafe --artifact-root `{}`",
            artifact_root.display()
        );
    }
    if abs_root == Path::new("/tmp") || abs_root.starts_with(Path::new("/tmp")) {
        bail!(
            "refusing --artifact-root under /tmp (`{}`); use target/test-data/perf-audit-*",
            artifact_root.display()
        );
    }
    let abs_ws = normalize_abs(workspace)?;
    if paths_overlap(&abs_root, &abs_ws) {
        bail!(
            "refusing --artifact-root `{}` that overlaps --workspace `{}`",
            abs_root.display(),
            abs_ws.display()
        );
    }
    if let Some(seed_dir) = seed_cache_from {
        let abs_seed = normalize_abs(seed_dir)?;
        if paths_overlap(&abs_root, &abs_seed) {
            bail!(
                "refusing --artifact-root `{}` that overlaps read-only --seed-cache-from `{}`",
                abs_root.display(),
                abs_seed.display()
            );
        }
    }
    Ok(())
}

fn normalize_abs(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return path
            .canonicalize()
            .with_context(|| format!("canonicalize {}", path.display()));
    }
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}
