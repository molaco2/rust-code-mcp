
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn ranked<K, P>(key: K, raw_score: f32, payload: P) -> Ranked<K, P> {
    Ranked {
        key,
        raw_score,
        payload,
    }
}

fn assert_almost_eq(left: f32, right: f32) {
    assert!((left - right).abs() < 1e-6, "left={left}, right={right}");
}

#[test]
fn test_rrf_fuse_basic_ordering_and_scores() {
    let fused = rrf_fuse(
        vec![
            ranked(1, 0.95, "a1"),
            ranked(2, 0.82, "a2"),
            ranked(3, 0.74, "a3"),
        ],
        vec![
            ranked(4, 0.67, "b4"),
            ranked(2, 0.99, "b2"),
            ranked(5, 0.55, "b5"),
        ],
        60.0,
        1.0,
        1.5,
        |left, _| left,
    );

    assert_eq!(
        fused.iter().map(|f| f.key).collect::<Vec<_>>(),
        vec![2, 4, 5, 1, 3]
    );
    assert_almost_eq(fused[0].score, 1.0 / 62.0 + 1.5 / 62.0);
    assert_eq!(fused[0].rank_a, Some(2));
    assert_eq!(fused[0].rank_b, Some(2));
    assert_eq!(fused[0].score_a, Some(0.82));
    assert_eq!(fused[0].score_b, Some(0.99));
}

#[test]
fn test_rrf_fuse_duplicate_key_keeps_rank_and_scores() {
    let fused = rrf_fuse(
        vec![ranked(10, 10.0, "a10"), ranked(20, 20.0, "a20")],
        vec![ranked(20, 12.0, "b20"), ranked(30, 30.0, "b30")],
        60.0,
        1.0,
        1.0,
        |left, _| left,
    );
    let hit = fused.iter().find(|entry| entry.key == 20).unwrap();

    assert_eq!((hit.rank_a, hit.rank_b), (Some(2), Some(1)));
    assert_eq!((hit.score_a, hit.score_b), (Some(20.0), Some(12.0)));
}

#[test]
fn test_rrf_fuse_deterministic_equal_scores() {
    let fused = rrf_fuse(
        vec![
            ranked(1, 0.9, "a1"),
            ranked(2, 0.8, "a2"),
            ranked(3, 0.7, "a3"),
        ],
        vec![
            ranked(2, 0.6, "b2"),
            ranked(1, 0.5, "b1"),
            ranked(3, 0.4, "b3"),
        ],
        2.0,
        1.0,
        1.0,
        |left, _| left,
    );

    assert_almost_eq(fused[0].score, fused[1].score);
    assert_eq!(fused[0].key, 1);
    assert_eq!(fused[1].key, 2);
}

#[test]
fn test_rrf_fuse_payload_merge_once() {
    let merge_calls = AtomicUsize::new(0);
    let fused = rrf_fuse(
        vec![
            ranked(1, 0.7, "a1".to_string()),
            ranked(2, 0.6, "a2".to_string()),
        ],
        vec![
            ranked(1, 0.9, "b1".to_string()),
            ranked(3, 0.8, "b3".to_string()),
        ],
        50.0,
        1.0,
        1.0,
        |vector_payload, bm25_payload| {
            merge_calls.fetch_add(1, Ordering::SeqCst);
            format!("{vector_payload}|{bm25_payload}")
        },
    );

    let merged_key = fused.iter().find(|entry| entry.key == 1).unwrap();
    assert_eq!(merge_calls.load(Ordering::SeqCst), 1);
    assert_eq!(merged_key.payload, "a1|b1");
}
