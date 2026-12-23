// rmc-boundary: test-tooling
use super::*;
use rmc_workspace_fs::ArtifactRoot;

const VOYAGE: &str = "emb;v=2;rt=openrouter;model=voyageai/voyage-code-4;dim=1024;max=32000;query=input-type:document:query";
const OTHER_MODEL: &str = "emb;v=2;rt=openrouter;model=openai/text-embedding-3-small;dim=1024;max=8191;query=input-type:document:query";

/// An artifact root below this repository's `target/`, never the system temporary folder; it
/// goes when the guard drops.
fn artifact_root() -> (tempfile::TempDir, ArtifactQueryVectors) {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target/runtime-search-query-vector-tests");
    std::fs::create_dir_all(&base).expect("create the test base folder");
    let dir = tempfile::Builder::new()
        .prefix("qv-")
        .tempdir_in(&base)
        .expect("a fresh test folder");
    let root = ArtifactRoot::open(dir.path()).unwrap().handle();
    (dir, ArtifactQueryVectors::new(root))
}

fn vector(dim: usize, seed: f32) -> Vec<f32> {
    (0..dim).map(|index| seed + index as f32 * 0.001).collect()
}

#[test]
fn encode_then_decode_gives_the_same_vector() {
    let key = query_key(VOYAGE, "score candidates by cosine");
    let original = vector(1024, 0.25);
    let bytes = encode(VOYAGE, &key, &original);
    assert_eq!(decode(&bytes, VOYAGE, &key), Some(original));
}

#[test]
fn decode_refuses_another_identity_or_query() {
    let key = query_key(VOYAGE, "a query");
    let bytes = encode(VOYAGE, &key, &vector(8, 1.0));
    assert_eq!(decode(&bytes, OTHER_MODEL, &key), None, "another model");
    assert_eq!(
        decode(&bytes, VOYAGE, &query_key(VOYAGE, "another query")),
        None,
        "another query text"
    );
}

#[test]
fn decode_refuses_a_short_body_or_a_non_finite_value() {
    let key = query_key(VOYAGE, "a query");
    let mut short = encode(VOYAGE, &key, &vector(8, 1.0));
    short.truncate(short.len() - 1);
    assert_eq!(decode(&short, VOYAGE, &key), None, "short body");
    let mut nan = vector(8, 1.0);
    nan[3] = f32::NAN;
    assert_eq!(decode(&encode(VOYAGE, &key, &nan), VOYAGE, &key), None, "NaN");
}

#[test]
fn a_stored_vector_answers_the_same_embedder_and_text_only() {
    let (_guard, cache) = artifact_root();
    let stored = vector(1024, 0.5);
    assert_eq!(cache.load(VOYAGE, "keep the top k"), None, "empty cache");
    cache.store(VOYAGE, "keep the top k", &stored);

    assert_eq!(cache.load(VOYAGE, "keep the top k"), Some(stored.clone()));
    assert_eq!(
        cache.load(OTHER_MODEL, "keep the top k"),
        None,
        "another model or profile misses"
    );
    assert_eq!(cache.load(VOYAGE, "keep the top K"), None, "the text is exact");
}

#[test]
fn a_second_store_of_the_same_key_keeps_one_readable_file() {
    let (guard, cache) = artifact_root();
    cache.store(VOYAGE, "same", &vector(16, 1.0));
    cache.store(VOYAGE, "same", &vector(16, 1.0));
    assert_eq!(cache.load(VOYAGE, "same"), Some(vector(16, 1.0)));
    let (dir, _) = ArtifactQueryVectors::key_paths(VOYAGE, "same");
    let files: Vec<_> = std::fs::read_dir(guard.path().join(dir))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".f32"))
        .collect();
    assert_eq!(files.len(), 1, "one file per key");
}
