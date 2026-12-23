// rmc-boundary: test-tooling
use super::*;
use rmc_workspace_fs::{ArtifactRel, ArtifactRoot};
use std::sync::{Arc, Barrier};
use tempfile::TempDir;

#[test]
fn test_tantivy_adapter_creation() {
    let temp_dir = TempDir::new().unwrap();
    let config = TantivyConfig::default();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();

    let adapter = TantivyAdapter::new(config, root);
    assert!(
        adapter.is_ok(),
        "Failed to create TantivyAdapter: {:?}",
        adapter.err()
    );
}

#[test]
fn test_config_for_codebase_size() {
    // Small codebase
    let config = TantivyConfig::for_codebase_size(Some(50_000));
    assert_eq!(config.memory_budget_mb, 50);
    assert_eq!(config.num_threads, 2);

    // Medium codebase
    let config = TantivyConfig::for_codebase_size(Some(500_000));
    assert_eq!(config.memory_budget_mb, 100);
    assert_eq!(config.num_threads, 4);

    // Large codebase
    let config = TantivyConfig::for_codebase_size(Some(2_000_000));
    assert_eq!(config.memory_budget_mb, 200);
    assert_eq!(config.num_threads, 8);
}

/// PR-19 / M-052: concurrent index writers refuse on the rebuild lock
/// (one winner holds exclusive; loser gets a stable error).
#[test]
fn concurrent_index_writer_refuses_when_rebuild_lock_held() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let winner = TantivyAdapter::new(TantivyConfig::default(), root.clone())
        .expect("first writer must acquire the rebuild lock");

    let message = match TantivyAdapter::new(TantivyConfig::default(), root.clone()) {
        Ok(_) => panic!("second writer must refuse while rebuild lock is held"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        message.contains(INDEX_REBUILD_LOCK_BUSY),
        "expected stable refuse message, got: {message}"
    );
    assert!(
        message.contains("another writer"),
        "refuse must name another writer: {message}"
    );

    drop(winner);
    assert!(
        TantivyAdapter::new(TantivyConfig::default(), root).is_ok(),
        "writer must open after rebuild lock release"
    );
}

/// PR-19: two parallel adapter opens → one wins, the other clean refuse (no hang).
#[test]
fn parallel_index_writers_force_one_clean_refuse() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let barrier = Arc::new(Barrier::new(2));

    let left_root = root.clone();
    let left_barrier = Arc::clone(&barrier);
    let left = std::thread::spawn(move || {
        left_barrier.wait();
        TantivyAdapter::new(TantivyConfig::default(), left_root)
    });
    let right_root = root;
    let right_barrier = barrier;
    let right = std::thread::spawn(move || {
        right_barrier.wait();
        TantivyAdapter::new(TantivyConfig::default(), right_root)
    });

    let left = left.join().expect("left writer thread");
    let right = right.join().expect("right writer thread");
    let refuse_message = |result: Result<TantivyAdapter>| match result {
        Ok(_) => None,
        Err(error) => Some(format!("{error:#}")),
    };
    match (refuse_message(left), refuse_message(right)) {
        (None, Some(message)) | (Some(message), None) => {
            assert!(message.contains(INDEX_REBUILD_LOCK_BUSY), "{message}");
        }
        (None, None) => panic!("both writers admitted; rebuild lock must serialize"),
        (Some(left), Some(right)) => {
            panic!("both writers refused: left={left} right={right}")
        }
    }
}

/// K-09 / M-052: real child process holds the rebuild lock; parent second writer
/// refuses busy; after release the winner index remains usable.
#[test]
fn cross_process_index_writers_force_one_clean_refuse() {
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{Duration, Instant};

    if std::env::var("RMC_INDEX_CHILD").as_deref() == Ok("rebuild-winner") {
        let root_path = PathBuf::from(std::env::var_os("RMC_INDEX_ARTIFACT").unwrap());
        let ready = PathBuf::from(std::env::var_os("RMC_INDEX_READY").unwrap());
        let release = PathBuf::from(std::env::var_os("RMC_INDEX_RELEASE").unwrap());
        let root = ArtifactRoot::open(&root_path).unwrap().handle();
        let adapter =
            TantivyAdapter::new(TantivyConfig::default(), root).expect("child must own adapter");
        std::fs::write(&ready, b"locked").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !release.exists() {
            assert!(
                Instant::now() < deadline,
                "parent did not release rebuild-lock child"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(adapter);
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let ready = temp_dir.path().join("rebuild-entered");
    let release = temp_dir.path().join("rebuild-release");
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg("tantivy_adapter::tests::cross_process_index_writers_force_one_clean_refuse")
        .arg("--nocapture")
        .env("RMC_INDEX_CHILD", "rebuild-winner")
        .env("RMC_INDEX_ARTIFACT", temp_dir.path())
        .env("RMC_INDEX_READY", &ready)
        .env("RMC_INDEX_RELEASE", &release);
    let mut child = child.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "child did not acquire rebuild lock"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let message = match TantivyAdapter::new(TantivyConfig::default(), root.clone()) {
        Ok(_) => panic!("second process must refuse while rebuild lock is held"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        message.contains(INDEX_REBUILD_LOCK_BUSY),
        "expected stable refuse message, got: {message}"
    );

    std::fs::write(&release, b"release").unwrap();
    let child_status = child.wait().unwrap();
    assert!(child_status.success(), "winning writer child failed");

    let winner = TantivyAdapter::new(TantivyConfig::default(), root)
        .expect("writer must open after cross-process rebuild lock release");
    winner
        .create_bm25_search()
        .expect("winner index remains usable");
}

#[cfg(unix)]
#[test]
fn delete_file_chunks_refuses_non_utf8_path_before_querying() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let mut adapter = TantivyAdapter::new(TantivyConfig::default(), root).unwrap();
    let path = PathBuf::from(OsString::from_vec(b"src/non-utf-\x80.rs".to_vec()));

    let error = adapter
        .delete_file_chunks(&path)
        .expect_err("non-UTF-8 deletion keys must fail closed");
    assert!(
        error.to_string().contains("non-UTF-8 file path"),
        "unexpected error: {error:#}"
    );
}

/// M-059: low-level adapter writes cannot leave a published freshness marker.
#[test]
fn adapter_writes_invalidate_source_state_marker() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let marker = ArtifactRel::new(SOURCE_STATE_FILE).unwrap();
    root.publish_small_file_atomic(
        &marker,
        br#"{"version":4,"workspace_identity":"0:0","fingerprint":"x","indexed_files":1}"#,
    )
    .unwrap();
    assert!(root.stat_optional(&marker).unwrap().is_some());

    let mut adapter = TantivyAdapter::new(TantivyConfig::default(), root.clone()).unwrap();
    adapter.delete_all().unwrap();
    assert!(
        root.stat_optional(&marker).unwrap().is_none(),
        "delete_all must clear the source-state marker before mutation"
    );

    root.publish_small_file_atomic(&marker, b"{}").unwrap();
    adapter.commit().unwrap();
    assert!(
        root.stat_optional(&marker).unwrap().is_none(),
        "commit must clear the source-state marker (durable write path)"
    );
}

/// TM-06: Tantivy cancels a failed background merge with a log line only.
/// Settling merges must turn any recorded refusal into a hard error so the
/// caller cannot publish a silently degraded BM25 index.
#[test]
fn settling_merges_fails_on_a_recorded_directory_refusal() {
    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let mut adapter = TantivyAdapter::new(TantivyConfig::default(), root).unwrap();
    adapter.commit().expect("clean commit");
    adapter
        .settle_background_merges()
        .expect("a clean writer settles without a fault");

    // Shape of the refusal a cancelled merge raises inside the merge thread.
    adapter.confinement_faults().record(
        "write",
        Path::new("segment.store"),
        &std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            ErrorCode::LimitBytes.as_str(),
        ),
    );
    let error = adapter
        .settle_background_merges()
        .expect_err("a recorded refusal must fail the settle");
    let message = format!("{error:#}");
    assert!(
        message.contains(ErrorCode::LimitBytes.as_str()),
        "{message}"
    );
    assert!(message.contains("degraded"), "{message}");

    adapter
        .settle_background_merges()
        .expect("the refusal is reported once, then the log is clear");
}

/// TM-06 corpus: deterministic, poorly compressible filler. Random-looking
/// text keeps the doc store from shrinking under LZ4, which is what makes a
/// merge stack whole compressed blocks in a single bulk write.
fn incompressible_filler(seed: u64, bytes: usize) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz012345";
    let mut state = seed | 1;
    let mut filler = String::with_capacity(bytes);
    for _ in 0..bytes {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        filler.push(ALPHABET[(state % 32) as usize] as char);
    }
    filler
}

/// TM-06: a real 334-file index logged
/// `Merge of [...] was cancelled: IoError(Custom { kind: InvalidInput, error: "limit_bytes" })`
/// while the index call still returned success. Reproduce the shape that
/// triggers it: several segments whose doc stores are large enough that the
/// merge stacks them with one multi-MiB write through the confined
/// directory. Three forced full indexes, each merged, reopened and searched.
#[test]
fn three_forced_full_indexes_merge_multi_segment_stores() {
    use rmc_engine_chunker::{ChunkContext, ChunkContextSource, ChunkId, CodeChunk};
    use std::path::PathBuf;

    const MARKER: &str = "tm06_merge_marker_unique";
    /// Stays under Tantivy's MAX_TOKEN_LEN for the stored-and-raw chunk JSON.
    const FILLER_BYTES: usize = 48 * 1024;
    /// 40 * 48 KiB ≈ 2 MiB of store per segment, i.e. > MAX_READ_BYTES once
    /// stacked, and far more than the 6 block checkpoints stacking needs.
    const DOCS_PER_SEGMENT: usize = 40;
    const SEGMENTS_PER_ROUND: usize = 2;

    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    let config = TantivyConfig {
        memory_budget_mb: 60,
        num_threads: 1,
    };

    for round in 0..3u64 {
        let mut adapter = TantivyAdapter::new(config.clone(), root.clone())
            .expect("forced full index must open a writer");
        adapter
            .delete_all()
            .expect("forced full index clears the index");
        adapter.commit().expect("clear commit");

        let mut expected_docs = 0usize;
        for segment in 0..SEGMENTS_PER_ROUND {
            for doc in 0..DOCS_PER_SEGMENT {
                let seed = round * 1_000_003 + (segment * 1_009 + doc) as u64;
                let chunk = CodeChunk {
                    id: ChunkId::new(),
                    content: format!("{MARKER} round{round} seg{segment} doc{doc}"),
                    context: ChunkContext {
                        file_path: PathBuf::from(format!("src/tm06_{segment}_{doc}.rs")),
                        module_path: vec!["crate".into(), "tm06".into()],
                        symbol_name: format!("sym_{segment}_{doc}"),
                        symbol_kind: "function".into(),
                        docstring: Some(format!("doc {MARKER} {segment} {doc}")),
                        attributes: vec![],
                        // Bulk lives in a stored-only-shaped field so the doc
                        // store grows without paying for tokenization.
                        imports: vec![incompressible_filler(seed, FILLER_BYTES)],
                        outgoing_calls: vec![],
                        semantic_node_id: None,
                        context_source: ChunkContextSource::SyntaxOnly,
                        parent_symbol_name: None,
                        split_part: None,
                        split_total: None,
                        line_start: 1,
                        line_end: 40,
                    },
                    overlap_prev: None,
                    overlap_next: None,
                };
                adapter.index_chunk(&chunk).expect("index chunk");
                expected_docs += 1;
            }
            // One commit per segment so the merge has real multi-segment work.
            adapter.commit().expect("segment commit");
        }

        let segment_ids = adapter
            .index
            .searchable_segment_ids()
            .expect("list segments before merge");
        assert!(
            segment_ids.len() >= 2,
            "round {round} needs multiple segments to merge, got {}",
            segment_ids.len()
        );

        adapter
            .writer()
            .expect("writer")
            .merge(&segment_ids)
            .wait()
            .unwrap_or_else(|error| panic!("round {round} merge must not be cancelled: {error:?}"));
        adapter.commit().expect("post-merge commit");
        adapter
            .settle_background_merges()
            .unwrap_or_else(|error| panic!("round {round} must record no refusal: {error:#}"));
        drop(adapter);

        let reopened =
            TantivyAdapter::new(config.clone(), root.clone()).expect("reopen after merge");
        let hits = reopened
            .create_bm25_search()
            .expect("BM25 search after reopen")
            .search(MARKER, expected_docs + 8)
            .expect("exact marker search after merge/reopen");
        assert_eq!(
            hits.len(),
            expected_docs,
            "round {round} reopened index must surface every committed document"
        );
    }
}

/// RW-12: force multi-segment commits, merge, reopen, and exact-search a
/// known marker through TantivyAdapter. Commit/merge errors stay visible
/// (no silent limit_bytes cancellation).
#[test]
fn forced_merge_reopen_exact_search_survives_large_segments() {
    use rmc_engine_chunker::{ChunkContext, ChunkContextSource, ChunkId, CodeChunk};
    use std::path::PathBuf;

    let temp_dir = TempDir::new().unwrap();
    let root = ArtifactRoot::open(temp_dir.path()).unwrap().handle();
    // Small memory budget so each commit flushes to its own segment more readily.
    let config = TantivyConfig {
        memory_budget_mb: 15,
        num_threads: 1,
    };
    let mut adapter = TantivyAdapter::new(config, root.clone()).unwrap();

    const MARKER: &str = "rw12_merge_marker_unique";
    // Short spaced tokens stay under MAX_TOKEN_LEN and remain searchable.
    // Volume is enough to create multiple real segments; multi-chunk confined
    // reads of >1 MiB ranges are covered by
    // confined_tantivy_enforces_aggregate_and_chunk_read_budgets.
    let mut expected_docs = 0usize;
    for round in 0..3 {
        for i in 0..6 {
            let filler: String = (0..4_096)
                .map(|n: usize| {
                    format!(
                        "t{:x}_{n} ",
                        n.wrapping_mul(7_919).wrapping_add(round * 1_009 + i * 17)
                    )
                })
                .collect();
            let content = format!("{MARKER} round{round} doc{i} {filler}");
            let chunk = CodeChunk {
                id: ChunkId::new(),
                content: content.clone(),
                context: ChunkContext {
                    file_path: PathBuf::from(format!("src/rw12_{round}_{i}.rs")),
                    module_path: vec!["crate".into(), "rw12".into()],
                    symbol_name: format!("sym_{round}_{i}"),
                    symbol_kind: "function".into(),
                    docstring: Some(format!("doc {MARKER} {round} {i}")),
                    attributes: vec![],
                    imports: vec![],
                    outgoing_calls: vec![],
                    semantic_node_id: None,
                    context_source: ChunkContextSource::SyntaxOnly,
                    parent_symbol_name: None,
                    split_part: None,
                    split_total: None,
                    line_start: 1,
                    line_end: 40,
                },
                overlap_prev: None,
                overlap_next: None,
            };
            adapter.index_chunk(&chunk).expect("index chunk");
            expected_docs += 1;
        }
        adapter
            .commit()
            .expect("commit must stay visible (no hidden merge failure)");
    }

    let segment_ids = adapter
        .index
        .searchable_segment_ids()
        .expect("list segments before merge");
    assert!(
        segment_ids.len() >= 2,
        "expected multiple segments to force a merge, got {}",
        segment_ids.len()
    );

    adapter
        .writer()
        .expect("writer")
        .merge(&segment_ids)
        .wait()
        .expect("merge must not fail with limit_bytes");
    adapter
        .commit()
        .expect("post-merge commit must succeed with visible errors");
    adapter
        .settle_background_merges()
        .expect("settled merges must record no confined refusal");

    drop(adapter);

    // Reopen through the same confined directory path and exact-search the marker.
    let adapter = TantivyAdapter::new(TantivyConfig::default(), root).expect("reopen after merge");
    let search = adapter
        .create_bm25_search()
        .expect("BM25 search after reopen");
    let hits = search
        .search(MARKER, expected_docs + 8)
        .expect("exact marker search after merge/reopen");
    assert_eq!(
        hits.len(),
        expected_docs,
        "reopened index must surface every committed marker document"
    );
    assert!(
        hits.iter()
            .all(|(_, _, chunk)| chunk.content.contains(MARKER)),
        "every hit must carry the RW-12 marker body"
    );
}
