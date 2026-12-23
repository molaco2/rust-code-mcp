
use super::*;
use crate::test_support::open_or_create_index;
use rmc_engine_search::schema::ChunkSchema;
use rmc_workspace_fs::ArtifactRoot;
use tantivy::directory::{Directory, Lock};

fn fixture() -> (tempfile::TempDir, ConfinedTantivyDirectory) {
    let temp = tempfile::tempdir().unwrap();
    let root = ArtifactRoot::open(temp.path()).unwrap().handle();
    (temp, ConfinedTantivyDirectory::new(root))
}

#[test]
fn confined_tantivy_directory_refuses_escape_and_symlink_alias() {
    use std::os::unix::fs::symlink;
    let (temp, directory) = fixture();
    assert!(directory.exists(Path::new("../escape")).is_err());
    std::fs::write(temp.path().join("outside"), b"x").unwrap();
    symlink(temp.path().join("outside"), temp.path().join("alias")).unwrap();
    assert!(directory.open_read(Path::new("alias")).is_err());
}

#[test]
fn confined_tantivy_old_handle_survives_same_name_publication() {
    let (_temp, directory) = fixture();
    directory.atomic_write(Path::new(META), b"old").unwrap();
    let old = directory.open_read(Path::new(META)).unwrap();
    directory.atomic_write(Path::new(META), b"new").unwrap();
    assert_eq!(old.read_bytes().unwrap().as_slice(), b"old");
    assert_eq!(directory.atomic_read(Path::new(META)).unwrap(), b"new");
}

#[test]
fn confined_tantivy_metadata_publication_is_atomic() {
    let (_temp, directory) = fixture();
    directory.atomic_write(Path::new(META), b"one").unwrap();
    directory.atomic_write(Path::new(META), b"two").unwrap();
    assert_eq!(directory.atomic_read(Path::new(META)).unwrap(), b"two");
    assert!(
        directory
            .atomic_write(Path::new("segment"), b"bad")
            .is_err()
    );
}

#[test]
fn confined_tantivy_writer_streams_create_new_files() {
    let (_temp, directory) = fixture();
    let mut writer = directory.open_write(Path::new("segment.fast")).unwrap();
    writer.write_all(b"one").unwrap();
    writer.write_all(b"two").unwrap();
    writer.terminate().unwrap();
    assert_eq!(
        directory
            .open_read(Path::new("segment.fast"))
            .unwrap()
            .read_bytes()
            .unwrap()
            .as_slice(),
        b"onetwo"
    );
}

#[test]
fn confined_tantivy_enforces_aggregate_and_chunk_read_budgets() {
    let (temp, directory) = fixture();
    let root = ArtifactRoot::open(temp.path()).unwrap().handle();

    // The confined file still refuses one write above MAX_READ_BYTES: the
    // per-write cap is intact.
    let mut raw = root
        .create_new_file(&ArtifactRel::new("raw.bin").unwrap())
        .unwrap();
    let refused = raw.write(&vec![0u8; MAX_READ_BYTES + 1]).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(refused.to_string(), ErrorCode::LimitBytes.as_str());

    // TM-06: the Tantivy writer serves an oversized `write_all` (as issued by
    // a merge stacking a whole doc store) through bounded sub-writes instead.
    let bulk = vec![7u8; MAX_READ_BYTES + 4_096];
    let mut writer = directory.open_write(Path::new("segment.store")).unwrap();
    writer
        .write_all(&bulk)
        .expect("oversized write_all must be served as bounded sub-writes");
    writer.terminate().unwrap();
    let stored = directory.open_read(Path::new("segment.store")).unwrap();
    assert_eq!(stored.len(), bulk.len());
    assert_eq!(stored.read_bytes().unwrap().as_slice(), bulk.as_slice());
    assert!(
        directory.faults().drain().is_none(),
        "bulk write must not be a refusal"
    );

    // Stream a file larger than MAX_READ_BYTES via legal write chunks, then
    // serve a read that crosses the 1 MiB boundary through chunked sub-reads.
    // Pattern: byte at offset o is (o % 256) as u8.
    let file_len = MAX_READ_BYTES + 4_096;
    let mut writer = directory.open_write(Path::new("segment.large")).unwrap();
    let mut remaining = file_len;
    let mut offset = 0usize;
    while remaining > 0 {
        let chunk_len = remaining.min(64 * 1024);
        let chunk: Vec<u8> = (0..chunk_len).map(|i| ((offset + i) % 256) as u8).collect();
        writer.write_all(&chunk).unwrap();
        offset += chunk_len;
        remaining -= chunk_len;
    }
    writer.terminate().unwrap();

    let handle = directory.open_read(Path::new("segment.large")).unwrap();
    assert_eq!(handle.len(), file_len);

    // Force multi-chunk by reading the whole file (file_len > MAX_READ_BYTES).
    // Before RW-12 this failed with limit_bytes because ConfinedFile rejected
    // any single range larger than MAX_READ_BYTES.
    let full = handle
        .read_bytes()
        .expect("full multi-chunk read under aggregate cap must succeed");
    assert_eq!(full.len(), file_len);
    assert_eq!(full.as_slice()[0], 0);
    assert_eq!(
        full.as_slice()[MAX_READ_BYTES],
        (MAX_READ_BYTES % 256) as u8
    );
    assert_eq!(full.as_slice()[file_len - 1], ((file_len - 1) % 256) as u8);

    // Cross-boundary mid-file range (starts before 1 MiB, ends after).
    let start = MAX_READ_BYTES - 100;
    let end = MAX_READ_BYTES + 200;
    let cross = handle
        .read_bytes_slice(start..end)
        .expect("cross-boundary range must succeed via chunked confined reads");
    assert_eq!(cross.len(), end - start);
    let expected: Vec<u8> = (start..end).map(|o| (o % 256) as u8).collect();
    assert_eq!(cross.as_slice(), expected.as_slice());

    // Aggregate still charges the full requested length once (not per sub-
    // chunk): a second full-file read is allowed because 2 * file_len is
    // well under MAX_AGGREGATE_READ_BYTES.
    let second = handle
        .read_bytes()
        .expect("second full read must remain under aggregate cap");
    assert_eq!(second.as_slice(), full.as_slice());
}

/// TM-06: a refusal must reach the writer instead of only a log line, so a
/// background merge cancellation cannot pass as a successful index.
#[test]
fn confined_tantivy_records_refusals_for_the_writer() {
    let (_temp, directory) = fixture();
    let faults = directory.faults();
    assert!(
        faults.drain().is_none(),
        "a fresh directory has no refusals"
    );

    directory
        .atomic_write(Path::new(META), &vec![0u8; MAX_READ_BYTES + 1])
        .expect_err("oversized atomic write stays refused");
    let fault = faults.drain().expect("refusal must be recorded");
    let reported = fault.to_string();
    assert!(
        reported.contains(ErrorCode::LimitBytes.as_str()),
        "{reported}"
    );
    assert!(reported.contains(META), "{reported}");
    assert!(faults.drain().is_none(), "draining clears the refusal log");
}

#[test]
fn confined_tantivy_lock_is_alias_stable() {
    let temp = tempfile::tempdir().unwrap();
    let first = ConfinedTantivyDirectory::new(ArtifactRoot::open(temp.path()).unwrap().handle());
    let alias =
        ConfinedTantivyDirectory::new(ArtifactRoot::open(&temp.path().join(".")).unwrap().handle());
    let lock = Lock {
        filepath: PathBuf::from(WRITER_LOCK),
        is_blocking: false,
    };
    let held = first.acquire_lock(&lock).unwrap();
    assert!(matches!(
        alias.acquire_lock(&lock),
        Err(LockError::LockBusy)
    ));
    drop(held);
    assert!(alias.acquire_lock(&lock).is_ok());
}

#[test]
fn confined_tantivy_read_never_creates_missing_file() {
    let (temp, directory) = fixture();
    assert!(directory.open_read(Path::new("missing")).is_err());
    assert!(!temp.path().join("missing").exists());
}

#[test]
fn confined_tantivy_roundtrip_reopens_without_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = ArtifactRoot::open(temp.path()).unwrap().handle();
    let index = open_or_create_index(root.clone(), ChunkSchema::new().schema().clone()).unwrap();
    drop(index);
    assert!(open_index(root).is_ok());
}
