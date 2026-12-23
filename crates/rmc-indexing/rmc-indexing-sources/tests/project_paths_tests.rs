use super::*;

#[test]
fn aliases_share_tantivy_namespace() {
    let temp = tempfile::tempdir().unwrap();
    let backend = EmbeddingBackend::default();
    let direct = IndexingProjectPaths::from_directory(temp.path(), &backend);
    let dotted = IndexingProjectPaths::from_directory(&temp.path().join("."), &backend);
    assert_eq!(direct.tantivy_rel, dotted.tantivy_rel);
}

#[cfg(unix)]
#[test]
fn non_utf8_missing_directory_fallbacks_have_distinct_namespaces() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let temp = tempfile::tempdir().unwrap();
    let backend = EmbeddingBackend::default();
    let first = temp
        .path()
        .join(OsString::from_vec(b"missing-\x80".to_vec()));
    let second = temp
        .path()
        .join(OsString::from_vec(b"missing-\x81".to_vec()));

    assert_eq!(
        first.to_string_lossy(),
        second.to_string_lossy(),
        "the old display fallback aliased these distinct paths"
    );

    let first = IndexingProjectPaths::from_directory(&first, &backend);
    let second = IndexingProjectPaths::from_directory(&second, &backend);
    assert_ne!(first.dir_hash, second.dir_hash);
    assert_ne!(first.indexing_identity, second.indexing_identity);
    assert_ne!(first.tantivy_rel, second.tantivy_rel);
}
