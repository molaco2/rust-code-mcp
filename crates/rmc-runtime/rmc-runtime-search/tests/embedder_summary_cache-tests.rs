//! Racy-window soundness, invalidation, and bounded LRU tests for `EmbedderSummaryCache`.

use super::*;
use std::collections::BTreeMap;
use std::path::Path;

fn test_tempdir(prefix: &str) -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|dir| dir.join("Cargo.lock").is_file())
        .expect("workspace root")
        .join("target/test-data");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&base)
        .unwrap()
}

fn sample_key(dir: &std::path::Path, graph_id: &str) -> EmbedderSummaryKey {
    let ws = rmc_workspace_fs::WorkspaceRoot::open(dir).unwrap().handle();
    EmbedderSummaryKey {
        workspace: ws.identity(),
        graph_id: graph_id.to_owned(),
        fingerprint: "fp-1".to_owned(),
    }
}

fn sample_summary(eligible: u64) -> Arc<SnapshotEmbedderSummary> {
    Arc::new(SnapshotEmbedderSummary {
        total_eligible_items: eligible,
        embedders: BTreeMap::new(),
    })
}

fn present_stamp(mtime_ns: i128, size: u64) -> EmbeddingsFileStamp {
    EmbeddingsFileStamp::Present {
        device: 1,
        inode: 42,
        size,
        mtime_ns,
        ctime_ns: mtime_ns,
    }
}

#[test]
fn settled_hits_and_racy_or_changed_stamps_bypass_and_invalidate() {
    let dir = test_tempdir("embedder-summary-hit-");
    let key = sample_key(dir.path(), "graph-a");
    let cache = EmbedderSummaryCache::new(4);
    let mtime = 10_000_000_000i128;
    let settled_now = mtime + RACY_WINDOW_NS + 1_000;
    let racy_now = mtime + RACY_WINDOW_NS - 1;
    let stamp = present_stamp(mtime, 4096);

    // Inside 2s racy window: never cached and never served.
    assert!(!cache.insert_at(key.clone(), stamp, sample_summary(3), racy_now));
    assert!(cache.get_at(&key, stamp, racy_now).is_none());
    assert_eq!(cache.len(), 0);

    // Future mtime (`now < mtime`): bypassed.
    assert!(!cache.insert_at(key.clone(), stamp, sample_summary(3), mtime - 1));

    // Settled stamp caches and returns the exact Arc.
    let v1 = sample_summary(3);
    assert!(cache.insert_at(key.clone(), stamp, Arc::clone(&v1), settled_now));
    let hit = cache.get_at(&key, stamp, settled_now).expect("settled hit");
    assert!(Arc::ptr_eq(&hit, &v1));

    // Any change to size/mtime or Absent<->Present transition invalidates immediately.
    let modified = present_stamp(mtime, 8192);
    assert!(cache.get_at(&key, modified, settled_now + 10_000).is_none());
    assert_eq!(cache.len(), 0);

    // Absent stamp caches cleanly and invalidates as soon as embeddings.redb appears.
    let absent_summary = sample_summary(5);
    assert!(cache.insert_at(
        key.clone(),
        EmbeddingsFileStamp::Absent,
        Arc::clone(&absent_summary),
        settled_now
    ));
    let hit = cache
        .get_at(&key, EmbeddingsFileStamp::Absent, settled_now)
        .expect("absent hit");
    assert!(Arc::ptr_eq(&hit, &absent_summary));
    assert!(cache.get_at(&key, stamp, settled_now).is_none());
    assert_eq!(cache.len(), 0);
}

#[test]
fn lru_evicts_least_recently_used_entry_at_capacity() {
    let dir = test_tempdir("embedder-summary-lru-");
    let cache = EmbedderSummaryCache::new(2);
    let k0 = sample_key(dir.path(), "graph-0");
    let k1 = sample_key(dir.path(), "graph-1");
    let k2 = sample_key(dir.path(), "graph-2");
    let stamp = EmbeddingsFileStamp::Absent;
    let now = 50_000_000_000i128;

    assert!(cache.insert_at(k0.clone(), stamp, sample_summary(1), now));
    assert!(cache.insert_at(k1.clone(), stamp, sample_summary(2), now));
    // Touch k0 so k1 becomes LRU victim.
    assert!(cache.get_at(&k0, stamp, now).is_some());
    assert!(cache.insert_at(k2.clone(), stamp, sample_summary(3), now));

    assert_eq!(cache.len(), 2);
    assert!(cache.get_at(&k1, stamp, now).is_none());
    assert_eq!(
        cache.get_at(&k0, stamp, now).unwrap().total_eligible_items,
        1
    );
    assert_eq!(
        cache.get_at(&k2, stamp, now).unwrap().total_eligible_items,
        3
    );
}
