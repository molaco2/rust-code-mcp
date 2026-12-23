//! Racy-window soundness and bounded LRU tests for `CaptureFileCache`.

use super::*;
use std::fs;
use std::time::{Duration, SystemTime};

fn test_tempdir(prefix: &str) -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|dir| dir.join("Cargo.lock").is_file())
        .expect("workspace root")
        .join("target/test-data");
    fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&base)
        .unwrap()
}

fn write_settled(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    let settled = SystemTime::now() - Duration::from_secs(10);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(settled)
        .unwrap();
}

fn sample_parsed(tag: u8) -> Arc<ParsedCaptureFile> {
    let json = serde_json::json!({
        "schema": 1,
        "producer": { "producer": "test", "compiler": "test", "bridge": "v1" },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [],
        "units": [],
    });
    let inputs: UnitInputSet = serde_json::from_value(json).unwrap();
    Arc::new(ParsedCaptureFile {
        raw_digest: [tag; 32],
        inputs,
        canonical_digest: [tag.wrapping_add(1); 32],
    })
}

#[test]
fn settled_capture_hits_and_edit_or_racy_window_bypasses() {
    let dir = test_tempdir("capture-cache-hit-");
    let path = dir.path().join("units.json");
    write_settled(&path, b"{\"v\":1}");
    let id1 = stat_absolute_file_optional(&path).unwrap();
    let now = id1.mtime_ns() + RACY_WINDOW_NS + 1_000_000;
    let cache = CaptureFileCache::new(4);

    // Inside 2s racy window: never cached, never served.
    let racy = id1.mtime_ns() + RACY_WINDOW_NS - 1;
    assert!(!cache.insert_at(&path, id1, sample_parsed(1), racy));
    assert!(cache.get_at(&path, id1, racy).is_none());
    assert_eq!(cache.len(), 0);

    // Future mtime (`now < mtime`): bypassed.
    assert!(!cache.insert_at(&path, id1, sample_parsed(1), id1.mtime_ns() - 1));

    // Settled file: caches and returns identical Arc without re-parsing.
    let v1 = sample_parsed(1);
    assert!(cache.insert_at(&path, id1, Arc::clone(&v1), now));
    let hit = cache.get_at(&path, id1, now).expect("settled hit");
    assert!(Arc::ptr_eq(&hit, &v1));

    // Rewriting the file invalidates immediately.
    write_settled(&path, b"{\"v\":22}");
    let id2 = stat_absolute_file_optional(&path).unwrap();
    assert!(cache.get_at(&path, id2, now + 10_000_000_000).is_none());
    assert_eq!(cache.len(), 0);
}

#[test]
fn lru_enforces_capacity_and_stat_handles_missing_paths() {
    let dir = test_tempdir("capture-cache-lru-");
    assert!(stat_absolute_file_optional(&dir.path().join("absent/units.json")).is_none());
    let cache = CaptureFileCache::new(2);
    let mut entries = Vec::new();
    for idx in 0..3u8 {
        let p = dir.path().join(format!("u{idx}.json"));
        write_settled(&p, &[b'a' + idx; 8]);
        let id = stat_absolute_file_optional(&p).unwrap();
        entries.push((p, id));
    }
    let now = entries.iter().map(|(_, id)| id.mtime_ns()).max().unwrap() + RACY_WINDOW_NS + 1;

    assert!(cache.insert_at(&entries[0].0, entries[0].1, sample_parsed(0), now));
    assert!(cache.insert_at(&entries[1].0, entries[1].1, sample_parsed(1), now));
    // Touch entry 0 so entry 1 becomes LRU victim.
    assert!(cache.get_at(&entries[0].0, entries[0].1, now).is_some());
    assert!(cache.insert_at(&entries[2].0, entries[2].1, sample_parsed(2), now));

    assert_eq!(cache.len(), 2);
    assert!(cache.get_at(&entries[1].0, entries[1].1, now).is_none());
    assert!(cache.get_at(&entries[0].0, entries[0].1, now).is_some());
    assert!(cache.get_at(&entries[2].0, entries[2].1, now).is_some());
}
